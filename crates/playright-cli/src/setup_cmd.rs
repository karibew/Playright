use std::fs::OpenOptions;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use playright_cdp::discover_chrome_binary_for_mode;
use playright_cdp::launcher::{
    is_headless_shell_binary, managed_browser_dir, pinned_chrome_headless_shell_sha256,
    ACTIVE_MANAGED_BROWSER_FILE, MANAGED_BROWSER_BIN, PINNED_CHROME_HEADLESS_SHELL_VERSION,
};
use playright_daemon::config::{PlayRightConfig, RuntimePaths};
use playright_daemon::retention;
use playright_protocol::{Command as RpcCommand, ResponsePayload, ResponseStatus};
use playright_webkit::linux_pins::{
    detect_linux_webkit_platform, discover_linux_webkit_binary, linux_webkit_apt_packages,
    pinned_webkit_sha256, webkit_download_urls, PINNED_WEBKIT_BROWSER_VERSION,
    PINNED_WEBKIT_REVISION,
};
use serde::Serialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::client::send_command;
use crate::test_runner::resolve_test_package_dir;

const DEFAULT_CFT_BASE_URL: &str = "https://googlechromelabs.github.io/chrome-for-testing";
const DEFAULT_RELEASE_API_URL: &str =
    "https://api.github.com/repos/karibew/Playright/releases/latest";
const DEFAULT_RELEASE_DOWNLOAD_BASE_URL: &str =
    "https://github.com/karibew/Playright/releases/download";

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DoctorCheck {
    name: &'static str,
    ok: bool,
    required: bool,
    detail: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DoctorReport {
    healthy: bool,
    checks: Vec<DoctorCheck>,
    disk: Option<playright_daemon::retention::Report>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct InstallReport {
    browser: String,
    version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    browser_version: Option<String>,
    platform: String,
    url: String,
    install_dir: String,
    binary_path: String,
    already_installed: bool,
    dry_run: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    missing_libs: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    deps_command: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct McpInstallReport {
    command: String,
    args: Vec<&'static str>,
    updated_configs: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct UpgradeReport {
    current_version: String,
    target_version: String,
    target: String,
    update_available: bool,
    upgraded: bool,
    check_only: bool,
    binary_path: String,
    webkit_path: Option<String>,
    sdk_path: String,
    skill_path: String,
}

/// Which `chrome-headless-shell` build `playright install chromium` resolves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChromiumChannel {
    /// The build pinned by this PlayRight release (default; reproducible).
    Pinned,
    /// Chrome for Testing's current Stable channel (explicit `--latest` opt-in).
    LatestStable,
}

const ACTIVE_WEBKIT_BROWSER_FILE: &str = ".active-webkit";
const WEBKIT_DIR_PREFIX: &str = "webkit-";
const WEBKIT_ENTRY_BIN: &str = "pw_run.sh";
const WEBKIT_MAX_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;
const WEBKIT_MAX_EXTRACTED_BYTES: u64 = 1024 * 1024 * 1024;

fn write_atomic_text_file(target: &Path, content: &str) -> anyhow::Result<()> {
    let name = target
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| anyhow::anyhow!("invalid target file {}", target.display()))?;
    let tmp = target.with_file_name(format!(".{name}.tmp-{}", std::process::id()));
    let _tmp_guard = RemoveOnDrop(tmp.clone());
    std::fs::write(&tmp, content)?;
    std::fs::rename(&tmp, target)?;
    Ok(())
}

/// Record `target_dir` as the managed Chromium build the launcher should run, so a
/// `--latest` install takes effect and a later default install switches back.
fn set_active_managed_browser(browsers_root: &Path, target_dir: &Path) -> anyhow::Result<()> {
    let name = target_dir
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| anyhow::anyhow!("invalid managed browser dir {}", target_dir.display()))?;
    let marker = browsers_root.join(ACTIVE_MANAGED_BROWSER_FILE);
    write_atomic_text_file(&marker, &format!("{name}\n"))
}

/// Record `target_dir` as the active Linux WebKit build without touching Chromium's `.active`.
fn set_active_webkit_browser(browsers_root: &Path, target_dir: &Path) -> anyhow::Result<()> {
    let name = target_dir
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| anyhow::anyhow!("invalid managed webkit dir {}", target_dir.display()))?;
    let marker = browsers_root.join(ACTIVE_WEBKIT_BROWSER_FILE);
    write_atomic_text_file(&marker, &format!("{name}\n"))
}

#[cfg(unix)]
fn is_owned_and_private_dir(dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(dir).is_ok_and(|m| {
        m.file_type().is_dir()
            // SAFETY: geteuid has no preconditions.
            && m.uid() == unsafe { libc::geteuid() }
            && (m.mode() & 0o022) == 0
    })
}

fn print_webkit_install_summary(rep: &InstallReport) {
    let ver_str = match &rep.browser_version {
        Some(bv) => format!("WebKit {bv} (rev {})", rep.version),
        None => format!("WebKit rev {}", rep.version),
    };
    if rep.dry_run {
        println!(
            "[playright] dry-run: would install {ver_str} ({}) -> {}",
            rep.platform, rep.binary_path
        );
        if let Some(ref cmd) = rep.deps_command {
            println!("[playright] dry-run: would run `{cmd}`");
        }
    } else if rep.already_installed {
        println!("[playright] {ver_str} already installed at {}", rep.binary_path);
    } else {
        println!(
            "[playright] installed {ver_str} ({}) -> {}",
            rep.platform, rep.binary_path
        );
    }
    if !rep.missing_libs.is_empty() {
        eprintln!(
            "[playright] warning: Linux WebKit is missing shared libraries: {}",
            rep.missing_libs.join(", ")
        );
        if let Some(ref cmd) = rep.deps_command {
            eprintln!("[playright] install them with:\n  {cmd}");
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn run_install_browsers(
    paths: &RuntimePaths,
    browser: &str,
    channel: ChromiumChannel,
    force: bool,
    dry_run: bool,
    with_deps: bool,
    json_out: bool,
    quiet: bool,
) -> anyhow::Result<()> {
    paths.ensure_dirs()?;

    let b_lower = browser.trim().to_ascii_lowercase();
    if b_lower == "all" {
        let chrom_rep = install_chromium_shell(paths, channel, force, dry_run)?;
        let mut linux_wk_rep: Option<InstallReport> = None;
        let wk_val = if cfg!(target_os = "macos") {
            let detail = match playright_webkit::resolve_webkit_helper_binary() {
                Ok(p) => format!("built-in macOS WKWebView helper ready at {}", p.display()),
                Err(e) => anyhow::bail!("built-in macOS WKWebView helper not found: {e}"),
            };
            Some(json!({
                "browser": "webkit",
                "builtIn": true,
                "detail": detail,
            }))
        } else if cfg!(target_os = "linux") {
            let rep = install_linux_webkit(paths, force, dry_run, with_deps, json_out)?;
            let val = serde_json::to_value(&rep)?;
            linux_wk_rep = Some(rep);
            Some(val)
        } else {
            None
        };
        if json_out {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "chromium": chrom_rep,
                    "webkit": wk_val,
                }))?
            );
        } else if !quiet {
            if chrom_rep.dry_run {
                println!(
                    "[playright] dry-run: would install chrome-headless-shell {} ({}) -> {}",
                    chrom_rep.version, chrom_rep.platform, chrom_rep.binary_path
                );
            } else {
                println!(
                    "[playright] chrome-headless-shell {} ({}) -> {}",
                    chrom_rep.version, chrom_rep.platform, chrom_rep.binary_path
                );
            }
            if let Some(ref rep) = linux_wk_rep {
                print_webkit_install_summary(rep);
            } else if let Some(ref wk) = wk_val {
                println!(
                    "[playright] webkit: {} (0 MB external download required)",
                    wk["detail"].as_str().unwrap_or_default()
                );
            }
        }
        return Ok(());
    }

    if b_lower == "webkit" {
        if cfg!(target_os = "macos") {
            let p = playright_webkit::resolve_webkit_helper_binary().map_err(|e| {
                anyhow::anyhow!("built-in macOS WKWebView helper not found: {e}")
            })?;
            let detail = format!("built-in macOS WKWebView helper ready at {}", p.display());
            if json_out {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "browser": "webkit",
                        "builtIn": true,
                        "detail": detail,
                    }))?
                );
            } else if !quiet {
                println!("[playright] webkit: {detail} (0 MB external download required)");
            }
            return Ok(());
        }
        if cfg!(target_os = "linux") {
            let rep = install_linux_webkit(paths, force, dry_run, with_deps, json_out)?;
            if json_out {
                println!("{}", serde_json::to_string_pretty(&rep)?);
            } else if !quiet {
                print_webkit_install_summary(&rep);
            }
            return Ok(());
        }
        anyhow::bail!(
            "WebKit engine is supported on macOS and Linux; use `playright install chromium` on this platform"
        );
    }

    if b_lower != "chromium" && b_lower != "chrome-headless-shell" {
        anyhow::bail!(
            "unsupported browser '{browser}': expected 'chromium', 'chrome-headless-shell', 'webkit', or 'all'"
        );
    }

    let rep = install_chromium_shell(paths, channel, force, dry_run)?;
    if json_out {
        println!("{}", serde_json::to_string_pretty(&rep)?);
    } else if !quiet {
        if rep.dry_run {
            println!(
                "[playright] dry-run: would install chrome-headless-shell {} ({}) -> {}",
                rep.version, rep.platform, rep.binary_path
            );
        } else if rep.already_installed {
            println!(
                "[playright] chrome-headless-shell {} already installed at {}",
                rep.version, rep.binary_path
            );
        } else {
            println!(
                "[playright] installed chrome-headless-shell {} ({}) -> {}",
                rep.version, rep.platform, rep.binary_path
            );
        }
    }
    Ok(())
}

fn validate_cft_version(version: &str) -> anyhow::Result<()> {
    if version.is_empty()
        || version.len() > 64
        || version.contains("..")
        || !version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
    {
        anyhow::bail!("invalid Chrome for Testing version string '{version}'");
    }
    Ok(())
}

fn is_local_http_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') || authority.contains('\\') {
        return false;
    }
    authority.starts_with("127.0.0.1:")
        || authority == "127.0.0.1"
        || authority.starts_with("localhost:")
        || authority == "localhost"
        || authority.starts_with("[::1]:")
        || authority == "[::1]"
}

fn validate_download_url(url: &str, allow_local_http: bool) -> anyhow::Result<()> {
    if url.is_empty()
        || url.starts_with('-')
        || url.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        anyhow::bail!("invalid download URL '{url}'");
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        anyhow::bail!("download URL missing scheme: '{url}'");
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') || authority.contains('\\') {
        anyhow::bail!("invalid authority in download URL '{url}'");
    }
    if scheme.eq_ignore_ascii_case("https") {
        return Ok(());
    }
    if allow_local_http && scheme.eq_ignore_ascii_case("http") && is_local_http_url(url) {
        return Ok(());
    }
    anyhow::bail!("download URL must use https:// scheme: '{url}'")
}

fn parse_semver_tuple(raw: &str) -> Option<(u64, u64, u64)> {
    let clean = raw
        .trim()
        .strip_prefix('v')
        .unwrap_or(raw.trim())
        .split(['-', '+'])
        .next()?;
    let mut parts = clean.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// Runs before the CLI starts a daemon. A headless daemon with no chrome-headless-shell would
/// run the full installed Chrome, 1.6x slower with 3-4x the memory (#102), so the pinned build
/// is downloaded once, with a message on stderr. Never fails the command: on any error it warns
/// and the daemon falls back to the full browser.
///
/// Only for the default runtime dir. A daemon isolated with `PLAYRIGHT_RUNTIME_DIR` (tests,
/// benchmarks, CI) never downloads; it still finds a build in `~/.playright/browsers`.
/// `PLAYRIGHT_SKIP_BROWSER_DOWNLOAD=1` turns it off, and an explicit browser
/// (`PLAYRIGHT_CHROME_PATH`, a configured `binary_path`) is left alone.
pub fn ensure_headless_shell_before_daemon_start(paths: &RuntimePaths) {
    let env_present = |key: &str| std::env::var_os(key).is_some();
    let skip = std::env::var("PLAYRIGHT_SKIP_BROWSER_DOWNLOAD")
        .is_ok_and(|v| !matches!(v.trim(), "" | "0" | "false" | "no" | "off"));
    // Present at all, even empty: `RuntimePaths::resolve` treats an empty value as set too.
    if skip || env_present("PLAYRIGHT_RUNTIME_DIR") || env_present("PLAYRIGHT_CHROME_PATH") {
        return;
    }
    let cfg = PlayRightConfig::load(paths);
    let chromium = &cfg.engines.chromium;
    if !chromium.headless || !(chromium.binary_path.is_empty() || chromium.binary_path == "auto") {
        return;
    }
    let fallback = match discover_chrome_binary_for_mode(&paths.runtime_dir, &chromium.binary_path, true) {
        Ok(bin) if is_headless_shell_binary(&bin) => return,
        Ok(bin) => bin.display().to_string(),
        Err(_) => "no browser".to_string(),
    };
    let quiet = SETUP_QUIET.load(std::sync::atomic::Ordering::Relaxed);
    let browsers_dir = paths.runtime_dir.join("browsers");
    let failed_marker = browsers_dir.join(AUTO_INSTALL_FAILED_FILE);

    // A failed automatic install is not retried for a day: every cold start holds the daemon
    // start lock while it runs, and a blocked or slow network would stall each one.
    if let Some(age) = std::fs::metadata(&failed_marker)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
    {
        if age < AUTO_INSTALL_RETRY_AFTER {
            if !quiet {
                eprintln!(
                    "[playright] warning: using {fallback}, which is slower and heavier than chrome-headless-shell; the automatic download failed {} min ago. Run `playright install chromium` to retry now.",
                    age.as_secs() / 60
                );
            }
            return;
        }
    }

    if !quiet {
        eprintln!(
            "[playright] downloading chrome-headless-shell {PINNED_CHROME_HEADLESS_SHELL_VERSION} (about 110 MB, once) to {}: headless runs are much lighter on it than on {fallback}. Set PLAYRIGHT_SKIP_BROWSER_DOWNLOAD=1 to skip.",
            browsers_dir.display()
        );
    }
    // Marked as failed until it succeeds (the install removes the marker): a download that is
    // interrupted (Ctrl+C on a stalled link) then counts as a failure too.
    if std::fs::create_dir_all(&browsers_dir).is_ok() {
        let _ = std::fs::write(&failed_marker, "interrupted\n");
    }
    match install_chromium_shell(paths, ChromiumChannel::Pinned, false, false) {
        Ok(report) => {
            if !quiet {
                eprintln!("[playright] chrome-headless-shell ready: {}", report.binary_path);
            }
        }
        Err(err) => {
            if std::fs::create_dir_all(&browsers_dir).is_ok() {
                let _ = std::fs::write(&failed_marker, format!("{err:#}\n"));
            }
            eprintln!(
                "[playright] warning: could not install chrome-headless-shell ({err:#}). Using {fallback}, which is slower and heavier; the next automatic try is in a day, or run `playright install chromium`."
            );
        }
    }
}

/// Set by `main` from `--quiet` / `--json`: the automatic install then prints only failures.
pub static SETUP_QUIET: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// In a managed build dir: the archive SHA-256 it was verified against at install time.
const VERIFIED_SHA256_FILE: &str = ".verified-sha256";
/// Under `<runtime>/browsers/`: the last automatic install failed (its mtime says when).
const AUTO_INSTALL_FAILED_FILE: &str = ".auto-install-failed";
const AUTO_INSTALL_RETRY_AFTER: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// SHA-256 the downloaded archive must have. The pinned build's bytes are pinned too, since the
/// CfT manifest publishes no checksum (#102). A local mock (tests) serves other bytes and states
/// their hash in its manifest. `--latest` is a manual opt-in to an unpinned build: HTTPS, plus
/// the manifest's hash if it has one.
fn expected_archive_sha256(
    channel: ChromiumChannel,
    allow_local_http: bool,
    platform: &str,
    manifest_sha: Option<&str>,
) -> anyhow::Result<Option<String>> {
    if allow_local_http {
        // A local mirror (tests) must state the hash of the bytes it serves: never no check.
        return manifest_sha.map(|m| Some(m.to_string())).ok_or_else(|| {
            anyhow::anyhow!("a local Chrome for Testing mirror must give the archive's sha256")
        });
    }
    if channel != ChromiumChannel::Pinned {
        return Ok(manifest_sha.map(str::to_string));
    }
    let pinned = pinned_chrome_headless_shell_sha256(platform)
        .ok_or_else(|| anyhow::anyhow!("no pinned SHA-256 for chrome-headless-shell on {platform}"))?;
    if manifest_sha.is_some_and(|m| m != pinned) {
        anyhow::bail!(
            "the Chrome for Testing manifest gives a SHA-256 for {platform} that differs from the one pinned by this release"
        );
    }
    Ok(Some(pinned.to_string()))
}

/// Exclusive `flock` on `<browsers>/.install.lock`, released when the file is dropped.
fn lock_browsers_dir(browsers_root: &Path) -> anyhow::Result<std::fs::File> {
    use std::os::fd::AsRawFd;
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(browsers_root.join(".install.lock"))?;
    // SAFETY: flock on a file descriptor this function owns.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(file)
}

fn install_chromium_shell(
    paths: &RuntimePaths,
    channel: ChromiumChannel,
    force: bool,
    dry_run: bool,
) -> anyhow::Result<InstallReport> {
    let platform = resolve_cft_platform()?;
    if std::env::var_os("PLAYRIGHT_CFT_MANIFEST_URL").is_some() {
        anyhow::bail!(
            "PLAYRIGHT_CFT_MANIFEST_URL is no longer supported; set PLAYRIGHT_CFT_BASE_URL to the Chrome for Testing JSON base URL instead"
        );
    }
    let env_base = std::env::var("PLAYRIGHT_CFT_BASE_URL").ok();
    let allow_local_http = env_base.as_deref().is_some_and(is_local_http_url);
    let base_url = env_base.unwrap_or_else(|| DEFAULT_CFT_BASE_URL.to_string());
    let base_url = base_url.trim_end_matches('/');
    let manifest_url = match channel {
        ChromiumChannel::Pinned => format!("{base_url}/{PINNED_CHROME_HEADLESS_SHELL_VERSION}.json"),
        ChromiumChannel::LatestStable => {
            format!("{base_url}/last-known-good-versions-with-downloads.json")
        }
    };
    validate_download_url(&manifest_url, allow_local_http)?;

    let manifest_bytes = curl_fetch_bytes(&manifest_url)?;
    let manifest: Value = serde_json::from_slice(&manifest_bytes).map_err(|e| {
        anyhow::anyhow!("failed to parse Chrome for Testing manifest from {manifest_url}: {e}")
    })?;

    // Pinned: per-version manifest `{ version, downloads }`.
    // Latest: `{ channels: { Stable: { version, downloads } } }`.
    let (release, label) = match channel {
        ChromiumChannel::Pinned => (&manifest, "manifest"),
        ChromiumChannel::LatestStable => (&manifest["channels"]["Stable"], "channels.Stable"),
    };
    let version = release["version"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("{label} missing version in {manifest_url}"))?
        .to_string();
    validate_cft_version(&version)?;
    if channel == ChromiumChannel::Pinned && version != PINNED_CHROME_HEADLESS_SHELL_VERSION {
        anyhow::bail!(
            "Chrome for Testing manifest {manifest_url} describes version {version}, expected pinned {PINNED_CHROME_HEADLESS_SHELL_VERSION}"
        );
    }

    let downloads = release["downloads"]["chrome-headless-shell"]
        .as_array()
        .ok_or_else(|| {
            anyhow::anyhow!("{label} missing downloads.chrome-headless-shell in {manifest_url}")
        })?;

    let entry = downloads
        .iter()
        .find(|d| d["platform"].as_str() == Some(platform))
        .ok_or_else(|| {
            anyhow::anyhow!("no chrome-headless-shell download found for platform '{platform}'")
        })?;

    let url = entry["url"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("manifest entry missing download url"))?
        .to_string();
    validate_download_url(&url, allow_local_http)?;
    let manifest_sha = entry["sha256"].as_str().map(|s| s.trim().to_ascii_lowercase());
    let expected_sha =
        expected_archive_sha256(channel, allow_local_http, platform, manifest_sha.as_deref())?;

    let browsers_root = paths.runtime_dir.join("browsers");
    std::fs::create_dir_all(&browsers_root)?;
    // 0700 whatever the umask: daemons isolated with PLAYRIGHT_RUNTIME_DIR use this dir only if
    // nobody else can write it (launcher `owned_and_private`).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&browsers_root, std::fs::Permissions::from_mode(0o700));
    }
    let target_dir = managed_browser_dir(&browsers_root, &version);
    let target_bin = target_dir.join(MANAGED_BROWSER_BIN);

    if dry_run {
        return Ok(InstallReport {
            browser: "chrome-headless-shell".to_string(),
            version,
            browser_version: None,
            platform: platform.to_string(),
            url,
            install_dir: target_dir.to_string_lossy().to_string(),
            binary_path: target_bin.to_string_lossy().to_string(),
            already_installed: target_bin.is_file(),
            dry_run: true,
            missing_libs: Vec::new(),
            deps_command: None,
        });
    }

    // One install at a time per browsers dir, held until this function returns. Agents that
    // start at once each try the automatic install: the next one finds the build already there
    // (checked below, under the lock) instead of downloading it again. A daemon does not take
    // this lock: a reinstall (`--force`, or a build with no matching `.verified-sha256`) still
    // replaces the directory under a daemon that is running it.
    let _install_lock = lock_browsers_dir(&browsers_root)?;
    // A build already on disk is reused only if it was verified against the same hash: an
    // older HTTPS-only install, or one dropped there by hand, is downloaded and checked again.
    let verified_file = target_dir.join(VERIFIED_SHA256_FILE);
    let verified = match &expected_sha {
        Some(exp) => std::fs::read_to_string(&verified_file).is_ok_and(|v| v.trim() == exp),
        None => true,
    };
    if !force && verified && target_bin.is_file() {
        set_active_managed_browser(&browsers_root, &target_dir)?;
        let _ = std::fs::remove_file(browsers_root.join(AUTO_INSTALL_FAILED_FILE));
        return Ok(InstallReport {
            browser: "chrome-headless-shell".to_string(),
            version,
            browser_version: None,
            platform: platform.to_string(),
            url,
            install_dir: target_dir.to_string_lossy().to_string(),
            binary_path: target_bin.to_string_lossy().to_string(),
            already_installed: true,
            dry_run: false,
            missing_libs: Vec::new(),
            deps_command: None,
        });
    }

    let tmp_dir = retention::ScratchDir::new(paths, &browsers_root)?;

    let tmp_zip = tmp_dir.path.join("chrome-headless-shell.zip");
    curl_download_file(&url, &tmp_zip)?;

    let mut header = [0u8; 4];
    {
        let mut f = std::fs::File::open(&tmp_zip)?;
        f.read_exact(&mut header).map_err(|_| {
            anyhow::anyhow!("downloaded file from {url} is too short to be a valid ZIP archive")
        })?;
    }
    if &header != b"PK\x03\x04" {
        anyhow::bail!("downloaded archive from {url} does not start with ZIP magic bytes");
    }

    if let Some(ref exp) = expected_sha {
        let actual = sha256_file_hex(&tmp_zip)?;
        if &actual != exp {
            anyhow::bail!("SHA-256 mismatch for {url}: expected {exp}, got {actual}");
        }
    }

    let extract_dir = tmp_dir.path.join("extracted");
    std::fs::create_dir_all(&extract_dir)?;
    extract_zip(&tmp_zip, &extract_dir)?;

    let source_inner_dir = find_dir_containing_bin(&extract_dir, "chrome-headless-shell")
        .ok_or_else(|| {
            anyhow::anyhow!("extracted archive did not contain 'chrome-headless-shell' binary")
        })?;

    if target_dir.exists() {
        std::fs::remove_dir_all(&target_dir)?;
    }
    move_dir_robust(&source_inner_dir, &target_dir)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&target_bin, std::fs::Permissions::from_mode(0o755))?;
    }
    #[cfg(target_os = "macos")]
    {
        // stdout null: this can run inside `playright mcp --stdio`, whose stdout is JSON-RPC.
        let _ = Command::new("xattr")
            .args(["-cr", &target_dir.to_string_lossy()])
            .stdout(std::process::Stdio::null())
            .status();
    }
    // Only this process writes the marker: an archive could carry its own.
    let _ = std::fs::remove_file(&verified_file);
    if let Some(exp) = &expected_sha {
        std::fs::write(&verified_file, format!("{exp}\n"))?;
    }
    set_active_managed_browser(&browsers_root, &target_dir)?;
    let _ = std::fs::remove_file(browsers_root.join(AUTO_INSTALL_FAILED_FILE));

    Ok(InstallReport {
        browser: "chrome-headless-shell".to_string(),
        version,
        browser_version: None,
        platform: platform.to_string(),
        url,
        install_dir: target_dir.to_string_lossy().to_string(),
        binary_path: target_bin.to_string_lossy().to_string(),
        already_installed: false,
        dry_run: false,
        missing_libs: Vec::new(),
        deps_command: None,
    })
}

fn expected_webkit_archive_sha256(
    platform: &str,
    allow_local_http: bool,
    override_sha: Option<&str>,
) -> anyhow::Result<String> {
    if allow_local_http {
        if let Some(raw) = override_sha {
            let normalized = raw.trim().to_ascii_lowercase();
            if normalized.len() != 64 || !normalized.chars().all(|c| c.is_ascii_hexdigit()) {
                anyhow::bail!(
                    "PLAYRIGHT_WEBKIT_EXPECTED_SHA256 must be a 64-character hex SHA-256 digest"
                );
            }
            return Ok(normalized);
        }
    }
    let pinned = pinned_webkit_sha256(platform).ok_or_else(|| {
        anyhow::anyhow!("no pinned SHA-256 for Linux WebKit on platform '{platform}'")
    })?;
    if pinned.len() != 64
        || !pinned.chars().all(|c| c.is_ascii_hexdigit())
        || pinned.bytes().all(|b| b == b'0')
    {
        anyhow::bail!(
            "Linux WebKit SHA-256 pin for '{platform}' is unpopulated; run `scripts/webkit-pins.py --update {PINNED_WEBKIT_REVISION}`"
        );
    }
    Ok(pinned.to_ascii_lowercase())
}

fn format_linux_webkit_apt_command(platform: &str) -> Option<String> {
    let pkgs = linux_webkit_apt_packages(platform);
    if pkgs.is_empty() {
        return None;
    }
    Some(format!(
        "sudo env DEBIAN_FRONTEND=noninteractive apt-get update && sudo env DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends {}",
        pkgs.join(" ")
    ))
}

fn install_linux_webkit_apt_deps(platform: &str, json_out: bool) -> anyhow::Result<()> {
    let pkgs = linux_webkit_apt_packages(platform);
    if pkgs.is_empty() {
        return Ok(());
    }
    #[cfg(unix)]
    let is_root = unsafe { libc::geteuid() } == 0;
    #[cfg(not(unix))]
    let is_root = false;

    let run_apt = |apt_args: &[&str]| -> anyhow::Result<()> {
        let mut cmd = if is_root {
            let mut c = Command::new("apt-get");
            c.args(apt_args);
            c
        } else {
            let mut c = Command::new("sudo");
            c.args(["env", "DEBIAN_FRONTEND=noninteractive", "apt-get"]);
            c.args(apt_args);
            c
        };
        cmd.env("DEBIAN_FRONTEND", "noninteractive");
        if json_out {
            cmd.stdout(std::process::Stdio::null());
        }
        let status = cmd
            .status()
            .map_err(|e| anyhow::anyhow!("failed to invoke apt-get: {e}"))?;
        if !status.success() {
            anyhow::bail!("apt-get {:?} failed with status {}", apt_args, status);
        }
        Ok(())
    };

    run_apt(&["update"])?;
    let mut install_args = Vec::with_capacity(pkgs.len() + 3);
    install_args.extend_from_slice(&["install", "-y", "--no-install-recommends"]);
    install_args.extend_from_slice(pkgs);
    run_apt(&install_args)?;
    Ok(())
}

fn parse_ldd_missing_libs(stdout: &str) -> Vec<String> {
    let mut missing = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.ends_with("not found") {
            if let Some((lib, _)) = trimmed.split_once("=>") {
                let name = lib.trim();
                if !name.is_empty() && !missing.iter().any(|m| m == name) {
                    missing.push(name.to_string());
                }
            }
        }
    }
    missing
}

fn has_verified_sha256_marker(install_dir: &Path) -> bool {
    let marker = install_dir.join(VERIFIED_SHA256_FILE);
    if !std::fs::symlink_metadata(&marker).is_ok_and(|m| m.file_type().is_file()) {
        return false;
    }
    std::fs::read_to_string(&marker).is_ok_and(|raw| {
        let sha = raw.trim();
        sha.len() == 64
            && sha.bytes().all(|b| b.is_ascii_hexdigit())
            && !sha.bytes().all(|b| b == b'0')
    })
}

fn is_verified_managed_webkit_install(runtime_dir: &Path, install_dir: &Path) -> bool {
    let is_webkit_dir = install_dir
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|n| n.starts_with(WEBKIT_DIR_PREFIX));
    if !is_webkit_dir || !has_verified_sha256_marker(install_dir) {
        return false;
    }
    #[cfg(unix)]
    if !is_owned_and_private_dir(install_dir) {
        return false;
    }
    let Some(parent) = install_dir.parent() else {
        return false;
    };
    #[cfg(unix)]
    if !is_owned_and_private_dir(parent) {
        return false;
    }
    let own_browsers = runtime_dir.join("browsers");
    let shared_browsers = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(|h| PathBuf::from(h).join(".playright").join("browsers"));
    let matches_root = |root: &Path| -> bool {
        if parent == root {
            return true;
        }
        match (std::fs::canonicalize(parent), std::fs::canonicalize(root)) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
    };
    matches_root(&own_browsers) || shared_browsers.as_deref().is_some_and(matches_root)
}

fn check_linux_webkit_missing_libs(install_dir: &Path) -> Vec<String> {
    if !has_verified_sha256_marker(install_dir) {
        return Vec::new();
    }
    let wpe_dir = install_dir.join("minibrowser-wpe");
    let mini_browser = wpe_dir.join("MiniBrowser");
    if !mini_browser.is_file() {
        return Vec::new();
    }
    let mut ld_paths: Vec<PathBuf> = Vec::new();
    for candidate in [wpe_dir.join("sys").join("lib"), wpe_dir.join("lib"), wpe_dir] {
        if candidate.is_dir() {
            ld_paths.push(candidate);
        }
    }
    let mut cmd = Command::new("ldd");
    cmd.arg(&mini_browser);
    if !ld_paths.is_empty() {
        let mut joined = ld_paths
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect::<Vec<_>>()
            .join(":");
        if let Ok(existing) = std::env::var("LD_LIBRARY_PATH") {
            if !existing.is_empty() {
                joined.push(':');
                joined.push_str(&existing);
            }
        }
        cmd.env("LD_LIBRARY_PATH", joined);
    }
    let Ok(out) = cmd.output() else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    parse_ldd_missing_libs(&String::from_utf8_lossy(&out.stdout))
}

fn install_linux_webkit(
    paths: &RuntimePaths,
    force: bool,
    dry_run: bool,
    with_deps: bool,
    json_out: bool,
) -> anyhow::Result<InstallReport> {
    let platform = detect_linux_webkit_platform().ok_or_else(|| {
        anyhow::anyhow!(
            "unsupported Linux distribution/architecture for managed WebKit; supported: ubuntu24.04, ubuntu22.04, debian12, debian13 (x64, arm64). Set PLAYRIGHT_WEBKIT_PLATFORM to override."
        )
    })?;
    let urls = webkit_download_urls(&platform).ok_or_else(|| {
        anyhow::anyhow!("no WebKit download URLs configured for platform '{platform}'")
    })?;
    if urls.is_empty() {
        anyhow::bail!("empty WebKit download URL list for platform '{platform}'");
    }

    let env_base = std::env::var("PLAYRIGHT_WEBKIT_BASE_URL")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let allow_local_http = env_base.as_deref().is_some_and(is_local_http_url);
    for url in &urls {
        validate_download_url(url, allow_local_http)?;
    }

    let env_sha = std::env::var("PLAYRIGHT_WEBKIT_EXPECTED_SHA256")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let expected_sha =
        expected_webkit_archive_sha256(&platform, allow_local_http, env_sha.as_deref())?;

    let browsers_root = paths.runtime_dir.join("browsers");
    std::fs::create_dir_all(&browsers_root)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&browsers_root, std::fs::Permissions::from_mode(0o700));
        if !is_owned_and_private_dir(&browsers_root) {
            anyhow::bail!(
                "browsers directory {} must be a private directory owned by the current user (mode 0700)",
                browsers_root.display()
            );
        }
    }

    let target_dir = browsers_root.join(format!("{WEBKIT_DIR_PREFIX}{PINNED_WEBKIT_REVISION}"));
    let target_bin = target_dir.join(WEBKIT_ENTRY_BIN);
    let apt_cmd = format_linux_webkit_apt_command(&platform);

    if dry_run {
        return Ok(InstallReport {
            browser: "webkit".to_string(),
            version: PINNED_WEBKIT_REVISION.to_string(),
            browser_version: Some(PINNED_WEBKIT_BROWSER_VERSION.to_string()),
            platform,
            url: urls[0].clone(),
            install_dir: target_dir.to_string_lossy().to_string(),
            binary_path: target_bin.to_string_lossy().to_string(),
            already_installed: target_bin.is_file(),
            dry_run: true,
            missing_libs: Vec::new(),
            deps_command: if with_deps { apt_cmd } else { None },
        });
    }

    let _install_lock = lock_browsers_dir(&browsers_root)?;
    let verified_file = target_dir.join(VERIFIED_SHA256_FILE);
    let verified = std::fs::read_to_string(&verified_file)
        .is_ok_and(|v| v.trim().eq_ignore_ascii_case(&expected_sha));
    if !force && verified && target_bin.is_file() {
        set_active_webkit_browser(&browsers_root, &target_dir)?;
        if with_deps {
            install_linux_webkit_apt_deps(&platform, json_out)?;
        }
        let missing_libs = check_linux_webkit_missing_libs(&target_dir);
        let deps_command = if missing_libs.is_empty() {
            None
        } else {
            apt_cmd
        };
        return Ok(InstallReport {
            browser: "webkit".to_string(),
            version: PINNED_WEBKIT_REVISION.to_string(),
            browser_version: Some(PINNED_WEBKIT_BROWSER_VERSION.to_string()),
            platform,
            url: urls[0].clone(),
            install_dir: target_dir.to_string_lossy().to_string(),
            binary_path: target_bin.to_string_lossy().to_string(),
            already_installed: true,
            dry_run: false,
            missing_libs,
            deps_command,
        });
    }

    let tmp_dir = retention::ScratchDir::new(paths, &browsers_root)?;
    let tmp_zip = tmp_dir.path.join("webkit.zip");
    let mut errors: Vec<String> = Vec::new();
    let mut downloaded_url: Option<String> = None;

    for url in &urls {
        let _ = std::fs::remove_file(&tmp_zip);
        match curl_download_file_limited(url, &tmp_zip, WEBKIT_MAX_ARCHIVE_BYTES) {
            Ok(()) => {
                let size = match std::fs::metadata(&tmp_zip) {
                    Ok(m) => m.len(),
                    Err(e) => {
                        errors.push(format!("{url}: failed to stat download: {e}"));
                        continue;
                    }
                };
                if size == 0 || size > WEBKIT_MAX_ARCHIVE_BYTES {
                    errors.push(format!(
                        "{url}: archive size {size} bytes outside allowed limit (1..={WEBKIT_MAX_ARCHIVE_BYTES})"
                    ));
                    continue;
                }
                let mut header = [0u8; 4];
                let magic_ok = std::fs::File::open(&tmp_zip)
                    .and_then(|mut f| f.read_exact(&mut header))
                    .is_ok()
                    && &header == b"PK\x03\x04";
                if !magic_ok {
                    errors.push(format!(
                        "{url}: downloaded file does not start with ZIP magic bytes"
                    ));
                    continue;
                }
                match sha256_file_hex(&tmp_zip) {
                    Ok(actual) if actual == expected_sha => {
                        downloaded_url = Some(url.clone());
                        break;
                    }
                    Ok(actual) => {
                        errors.push(format!(
                            "{url}: SHA-256 mismatch (expected {expected_sha}, got {actual})"
                        ));
                    }
                    Err(e) => {
                        errors.push(format!("{url}: failed to hash download: {e}"));
                    }
                }
            }
            Err(e) => {
                errors.push(format!("{url}: {e}"));
            }
        }
    }

    let used_url = downloaded_url.ok_or_else(|| {
        anyhow::anyhow!(
            "failed to download verified Linux WebKit archive for {platform}:\n  - {}",
            errors.join("\n  - ")
        )
    })?;

    let extract_dir = tmp_dir.path.join("extracted");
    std::fs::create_dir_all(&extract_dir)?;
    extract_webkit_zip(&tmp_zip, &extract_dir)?;

    let source_inner_dir = find_dir_containing_bin(&extract_dir, WEBKIT_ENTRY_BIN).ok_or_else(
        || anyhow::anyhow!("extracted WebKit archive did not contain '{WEBKIT_ENTRY_BIN}'"),
    )?;

    let backup_dir = tmp_dir.path.join("previous-webkit");
    let had_existing = target_dir.exists();
    if had_existing {
        move_dir_preserving_symlinks(&target_dir, &backup_dir)?;
    }
    if let Err(e) = move_dir_preserving_symlinks(&source_inner_dir, &target_dir) {
        let _ = std::fs::remove_dir_all(&target_dir);
        if had_existing && backup_dir.exists() {
            let _ = move_dir_preserving_symlinks(&backup_dir, &target_dir);
        }
        return Err(e);
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&target_bin, std::fs::Permissions::from_mode(0o755))?;
        for rel in ["minibrowser-wpe/MiniBrowser", "minibrowser-gtk/MiniBrowser"] {
            let p = target_dir.join(rel);
            if p.is_file() {
                let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755));
            }
        }
    }

    // Only this process writes the verification marker; never trust one shipped in the archive.
    let _ = std::fs::remove_file(&verified_file);
    write_atomic_text_file(&verified_file, &format!("{expected_sha}\n"))?;
    set_active_webkit_browser(&browsers_root, &target_dir)?;

    if with_deps {
        install_linux_webkit_apt_deps(&platform, json_out)?;
    }
    let missing_libs = check_linux_webkit_missing_libs(&target_dir);
    let deps_command = if missing_libs.is_empty() {
        None
    } else {
        apt_cmd
    };

    Ok(InstallReport {
        browser: "webkit".to_string(),
        version: PINNED_WEBKIT_REVISION.to_string(),
        browser_version: Some(PINNED_WEBKIT_BROWSER_VERSION.to_string()),
        platform,
        url: used_url,
        install_dir: target_dir.to_string_lossy().to_string(),
        binary_path: target_bin.to_string_lossy().to_string(),
        already_installed: false,
        dry_run: false,
        missing_libs,
        deps_command,
    })
}

fn linux_webkit_doctor_check(runtime_dir: &Path) -> DoctorCheck {
    let Some(pw_run) = discover_linux_webkit_binary(runtime_dir) else {
        return DoctorCheck {
            name: "webkit",
            ok: true,
            required: false,
            detail:
                "not installed (optional; run `playright install webkit` to enable Linux WebKit)"
                    .to_string(),
        };
    };

    let install_dir = pw_run.parent().unwrap_or(runtime_dir);
    let installed_rev = install_dir
        .file_name()
        .and_then(|s| s.to_str())
        .and_then(|n| n.strip_prefix(WEBKIT_DIR_PREFIX));
    let rev_label = match installed_rev {
        Some(rev) if rev == PINNED_WEBKIT_REVISION => {
            format!("WebKit {PINNED_WEBKIT_BROWSER_VERSION} rev {rev}")
        }
        Some(rev) => format!(
            "rev {rev}; pinned is {PINNED_WEBKIT_REVISION}, run `playright install webkit` to update"
        ),
        None => format!("custom binary; pinned is rev {PINNED_WEBKIT_REVISION}"),
    };

    let has_env_override = std::env::var("PLAYRIGHT_WEBKIT_BIN")
        .ok()
        .is_some_and(|s| !s.trim().is_empty());
    let missing = if !has_env_override && is_verified_managed_webkit_install(runtime_dir, install_dir)
    {
        check_linux_webkit_missing_libs(install_dir)
    } else {
        Vec::new()
    };
    if missing.is_empty() {
        DoctorCheck {
            name: "webkit",
            ok: true,
            required: false,
            detail: format!("{} ({rev_label})", pw_run.display()),
        }
    } else {
        let apt_hint = detect_linux_webkit_platform()
            .as_deref()
            .and_then(format_linux_webkit_apt_command)
            .map(|cmd| format!("; run `playright install webkit --with-deps` or `{cmd}`"))
            .unwrap_or_else(|| "; run `playright install webkit --with-deps`".to_string());
        DoctorCheck {
            name: "webkit",
            ok: false,
            required: false,
            detail: format!(
                "{} ({rev_label}; missing shared libs: {}{apt_hint})",
                pw_run.display(),
                missing.join(", ")
            ),
        }
    }
}

/// Doctor detail for the resolved Chromium binary; notes when a managed build other
/// than the one pinned by this release is the one that will run, and when a headless
/// daemon would run a full browser instead of chrome-headless-shell (#102).
fn chromium_doctor_detail(runtime_dir: &Path, binary: &Path, headless: bool, configured: &str) -> String {
    let shown = binary.to_string_lossy().to_string();
    let explicit = std::env::var_os("PLAYRIGHT_CHROME_PATH").is_some()
        || !(configured.is_empty() || configured == "auto");
    if headless && !explicit && !is_headless_shell_binary(binary) {
        return format!(
            "{shown} (a full browser: headless runs are about 1.6x slower with 3-4x the memory than on chrome-headless-shell; run `playright install chromium`, then `playright daemon stop` so the next daemon picks it up)"
        );
    }
    let browsers_dir = runtime_dir.join("browsers");
    let pinned_dir = managed_browser_dir(&browsers_dir, PINNED_CHROME_HEADLESS_SHELL_VERSION);
    match binary.parent() {
        Some(dir) if dir.parent() == Some(browsers_dir.as_path()) && dir != pinned_dir => format!(
            "{shown} (not the build pinned by this release, {PINNED_CHROME_HEADLESS_SHELL_VERSION}; run `playright install chromium` to switch)"
        ),
        _ => shown,
    }
}

pub async fn run_doctor(
    paths: &RuntimePaths,
    headed_override: bool,
    json_out: bool,
    quiet: bool,
) -> anyhow::Result<i32> {
    let mut checks = Vec::new();
    let cfg = PlayRightConfig::load(paths);

    // 1. runtime_dir perms & UDS socket path length
    let rt_check = match paths.ensure_dirs() {
        Ok(()) => {
            let sock_len = paths.socket_path.to_string_lossy().len();
            #[cfg(unix)]
            let mode_ok = {
                use std::os::unix::fs::PermissionsExt;
                std::fs::metadata(&paths.runtime_dir)
                    .map(|m| (m.permissions().mode() & 0o077) == 0)
                    .unwrap_or(false)
            };
            #[cfg(not(unix))]
            let mode_ok = true;
            if sock_len > 100 {
                DoctorCheck {
                    name: "runtime_dir",
                    ok: false,
                    required: true,
                    detail: format!(
                        "socket path exceeds 100 bytes ({sock_len}): {}",
                        paths.socket_path.display()
                    ),
                }
            } else if !mode_ok {
                DoctorCheck {
                    name: "runtime_dir",
                    ok: false,
                    required: true,
                    detail: format!("{} is not restricted to mode 0700", paths.runtime_dir.display()),
                }
            } else {
                DoctorCheck {
                    name: "runtime_dir",
                    ok: true,
                    required: true,
                    detail: format!(
                        "{} (mode 0700, sock_len={}B)",
                        paths.runtime_dir.display(),
                        sock_len
                    ),
                }
            }
        }
        Err(e) => DoctorCheck {
            name: "runtime_dir",
            ok: false,
            required: true,
            detail: format!("failed to initialize runtime dir: {e}"),
        },
    };
    checks.push(rt_check);

    // 2. daemon status (stale/wedged socket is a required failure)
    let daemon_check = if paths.socket_path.exists() {
        match tokio::time::timeout(
            std::time::Duration::from_secs(3),
            send_command(paths, "default", RpcCommand::Status, false),
        )
        .await
        {
            Ok(Ok(resp)) if resp.status == ResponseStatus::Error => {
                let err_msg = resp
                    .error
                    .as_ref()
                    .map(|e| format!("{:?}: {}", e.code, e.message))
                    .unwrap_or_else(|| "daemon returned error".to_string());
                DoctorCheck {
                    name: "daemon",
                    ok: false,
                    required: true,
                    detail: format!("{err_msg}; run `playright daemon stop`"),
                }
            }
            Ok(Ok(resp)) => match resp.data {
                Some(ResponsePayload::Status(st)) => {
                    let cli_ver = env!("CARGO_PKG_VERSION");
                    if st.daemon_version == cli_ver {
                        DoctorCheck {
                            name: "daemon",
                            ok: true,
                            required: true,
                            detail: format!(
                                "running v{} pid={} mode={} rss={:.1} MB",
                                st.daemon_version,
                                st.daemon_pid,
                                if st.headed { "headed" } else { "headless" },
                                st.total_rss_bytes as f64 / (1024.0 * 1024.0)
                            ),
                        }
                    } else {
                        let found = if st.daemon_version.is_empty() {
                            "unknown"
                        } else {
                            &st.daemon_version
                        };
                        DoctorCheck {
                            name: "daemon",
                            ok: false,
                            required: true,
                            detail: format!(
                                "daemon version mismatch (daemon={found}, cli={cli_ver}); run `playright daemon stop`"
                            ),
                        }
                    }
                }
                _ => DoctorCheck {
                    name: "daemon",
                    ok: true,
                    required: true,
                    detail: "connected".to_string(),
                },
            },
            Ok(Err(e)) => DoctorCheck {
                name: "daemon",
                ok: false,
                required: true,
                detail: format!("stale or unreachable socket ({e})"),
            },
            Err(_) => DoctorCheck {
                name: "daemon",
                ok: false,
                required: true,
                detail: "daemon status check timed out after 3s (wedged socket); run `playright daemon stop`".to_string(),
            },
        }
    } else {
        DoctorCheck {
            name: "daemon",
            ok: true,
            required: false,
            detail: "idle (auto-spawns on first command)".to_string(),
        }
    };
    checks.push(daemon_check);

    // 3. chromium (respecting config.toml & --headed)
    let headless = if headed_override {
        false
    } else {
        cfg.engines.chromium.headless
    };
    let chrom_check = match discover_chrome_binary_for_mode(
        &paths.runtime_dir,
        &cfg.engines.chromium.binary_path,
        headless,
    ) {
        Ok(p) => DoctorCheck {
            name: "chromium",
            ok: true,
            required: true,
            detail: chromium_doctor_detail(&paths.runtime_dir, &p, headless, &cfg.engines.chromium.binary_path),
        },
        Err(e) => DoctorCheck {
            name: "chromium",
            ok: false,
            required: true,
            detail: format!("{e} (run `playright install chromium`)"),
        },
    };
    checks.push(chrom_check);

    // 4. webkit (required on macOS; optional on Linux)
    let wk_check = if cfg!(target_os = "macos") {
        match playright_webkit::resolve_webkit_helper_binary() {
            Ok(p) => DoctorCheck {
                name: "webkit",
                ok: true,
                required: true,
                detail: p.to_string_lossy().to_string(),
            },
            Err(e) => DoctorCheck {
                name: "webkit",
                ok: false,
                required: true,
                detail: e.to_string(),
            },
        }
    } else if cfg!(target_os = "linux") {
        linux_webkit_doctor_check(&paths.runtime_dir)
    } else {
        DoctorCheck {
            name: "webkit",
            ok: true,
            required: false,
            detail: "skipped (WebKit is supported on macOS and Linux)".to_string(),
        }
    };
    checks.push(wk_check);

    // 5. @crewkit/playright SDK
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let sdk_check = match resolve_test_package_dir(&cwd, paths) {
        Ok(pkg) => {
            let missing: Vec<&str> = ["dist/index.js", "dist/worker.js", "dist/index.d.ts"]
                .into_iter()
                .filter(|rel| !pkg.join(rel).is_file())
                .collect();
            if missing.is_empty() {
                DoctorCheck {
                    name: "sdk",
                    ok: true,
                    required: true,
                    detail: pkg.to_string_lossy().to_string(),
                }
            } else {
                DoctorCheck {
                    name: "sdk",
                    ok: false,
                    required: true,
                    detail: format!(
                        "{} missing built artifacts: {}",
                        pkg.display(),
                        missing.join(", ")
                    ),
                }
            }
        }
        Err(e) => DoctorCheck {
            name: "sdk",
            ok: false,
            required: true,
            detail: e.to_string(),
        },
    };
    checks.push(sdk_check);

    // 6. JS runtime (bun / node)
    let bun_ver = probe_cmd_version("bun", &["--version"]);
    let node_ver = probe_cmd_version("node", &["--version"]);
    let js_ok = bun_ver.is_some() || node_ver.is_some();
    let js_detail = format!(
        "bun={} | node={}",
        bun_ver.as_deref().unwrap_or("none"),
        node_ver.as_deref().unwrap_or("none")
    );
    checks.push(DoctorCheck {
        name: "js_runtime",
        ok: js_ok,
        required: true,
        detail: js_detail,
    });

    // 7. auth vault permissions (0700 dir + 0600 profile files)
    let auth_check = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut insecure = Vec::new();
            let dir_ok = std::fs::metadata(&paths.profiles_dir)
                .map(|m| (m.permissions().mode() & 0o077) == 0)
                .unwrap_or(false);
            let mut profile_count = 0usize;
            if let Ok(entries) = std::fs::read_dir(&paths.profiles_dir) {
                for ent in entries.flatten() {
                    let p = ent.path();
                    if p.extension().and_then(|s| s.to_str()) == Some("json") {
                        profile_count += 1;
                        if let Ok(meta) = std::fs::metadata(&p) {
                            if (meta.permissions().mode() & 0o077) != 0 {
                                insecure.push(p.display().to_string());
                            }
                        }
                    }
                }
            }
            if !dir_ok || !insecure.is_empty() {
                DoctorCheck {
                    name: "auth_vault",
                    ok: false,
                    required: true,
                    detail: format!(
                        "insecure permissions on {} (insecure files: {})",
                        paths.profiles_dir.display(),
                        insecure.len()
                    ),
                }
            } else {
                DoctorCheck {
                    name: "auth_vault",
                    ok: true,
                    required: true,
                    detail: format!("{} ({profile_count} profiles, 0600/0700)", paths.profiles_dir.display()),
                }
            }
        }
        #[cfg(not(unix))]
        DoctorCheck {
            name: "auth_vault",
            ok: true,
            required: true,
            detail: paths.profiles_dir.to_string_lossy().to_string(),
        }
    };
    checks.push(auth_check);

    // 8. agent skill + MCP configs (optional informational check)
    let home = std::env::var("HOME").ok().map(PathBuf::from);
    let brew_skill = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().and_then(|b| b.parent()).map(|p| p.join("share/playright/skills/playright/SKILL.md")));
    let agents_skill = home
        .as_ref()
        .map(|h| h.join(".agents/skills/playright/SKILL.md"));
    let skill_ok = agents_skill.as_ref().is_some_and(|p| p.is_file())
        || brew_skill.as_ref().is_some_and(|p| p.is_file());
    // Claude Code reads its own skills directory; report whether its copy exists and is current.
    // Same target the installer and `upgrade` write to (none with a custom skills directory).
    let claude_skill_state = home.as_ref().and_then(|h| claude_skills_mirror_dir(h)).map(|dir| {
        let claude_skill = dir.join("SKILL.md");
        // Re-running whatever installed PlayRight refreshes the copy; `upgrade --force` is
        // only for standalone installs (it is refused for Homebrew / npm ones).
        // Compared with the primary copy actually in use (a custom skills directory included).
        let primary = std::env::var("PLAYRIGHT_SKILLS_DIR")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(|d| PathBuf::from(d).join("SKILL.md"))
            .or_else(|| agents_skill.clone().filter(|p| p.is_file()))
            .or_else(|| brew_skill.clone().filter(|p| p.is_file()));
        if claude_skill.is_symlink() || dir.is_symlink() {
            return "symlinked (left as is)".to_string();
        }
        // The fix works whatever installed PlayRight (Homebrew and npm do not write there).
        let fix = match &primary {
            Some(src) => format!("copy {} to {}", src.display(), claude_skill.display()),
            None => "re-run the installer".to_string(),
        };
        match (std::fs::read(&claude_skill), primary.and_then(|p| std::fs::read(p).ok())) {
            (Ok(c), Some(a)) if c == a => "in sync".to_string(),
            (Ok(_), Some(_)) => format!("outdated ({fix})"),
            (Ok(_), None) => "installed".to_string(),
            (Err(_), _) => format!("absent ({fix})"),
        }
    });
    let mut mcp_clients = Vec::new();
    if let Some(ref h) = home {
        for (label, rel) in [
            ("claude", ".claude.json"),
            ("cursor", ".cursor/mcp.json"),
            ("windsurf", ".codeium/windsurf/mcp_config.json"),
        ] {
            let p = h.join(rel);
            if p.is_file() {
                if let Ok(txt) = std::fs::read_to_string(&p) {
                    if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                        if v.get("mcpServers").and_then(|m| m.get("playright")).is_some() {
                            mcp_clients.push(label);
                        }
                    }
                }
            }
        }
    }
    checks.push(DoctorCheck {
        name: "agent_skill_mcp",
        ok: true,
        required: false,
        detail: format!(
            "skill={}{} | mcp={}",
            if skill_ok { "installed" } else { "absent" },
            claude_skill_state
                .map(|st| format!(" | claude-skill={st}"))
                .unwrap_or_default(),
            if mcp_clients.is_empty() {
                "none (run `playright mcp install`)".to_string()
            } else {
                mcp_clients.join(",")
            }
        ),
    });

    let disk = match playright_daemon::retention::collect(paths, &cfg, true) {
        Ok(report) => {
            if report.errors > 0 {
                checks.push(DoctorCheck {
                    name: "disk-retention",
                    ok: false,
                    required: false,
                    detail: format!(
                        "{} receipt/file error(s) detected during retention dry run (run `playright gc` or inspect receipts)",
                        report.errors
                    ),
                });
            }
            Some(report)
        }
        Err(e) => {
            checks.push(DoctorCheck {
                name: "disk",
                ok: false,
                required: false,
                detail: e.to_string(),
            });
            None
        }
    };
    let all_ok = checks.iter().all(|c| c.ok);
    let healthy = checks.iter().all(|c| !c.required || c.ok);
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&DoctorReport { healthy, checks, disk })?
        );
    } else if !quiet {
        let banner = if !healthy {
            "ISSUES DETECTED"
        } else if !all_ok {
            "HEALTHY WITH WARNINGS"
        } else {
            "HEALTHY"
        };
        println!("PlayRight Doctor ({banner})\n");
        for c in &checks {
            let mark = if c.ok {
                "[OK]"
            } else if c.required {
                "[FAIL]"
            } else {
                "[WARN]"
            };
            println!("  {:<6} {:<16} {}", mark, c.name, c.detail);
        }
        if let Some(disk) = disk {
            disk.display(true);
        }
    }

    Ok(if healthy { 0 } else { 1 })
}

fn resolve_stable_cli_exe() -> anyhow::Result<String> {
    let exe = std::env::current_exe()?;
    let raw = exe.to_string_lossy().to_string();
    if let Some((prefix, _)) = raw.split_once("/Cellar/playright/") {
        let stable = PathBuf::from(prefix).join("bin").join("playright");
        if stable.exists() {
            if let Ok(canon_stable) = std::fs::canonicalize(&stable) {
                if canon_stable == exe {
                    return Ok(stable.to_string_lossy().to_string());
                }
            }
        }
    }
    Ok(raw)
}

pub fn run_mcp_install(
    target: &str,
    config_path: Option<&str>,
    print_only: bool,
    json_out: bool,
    quiet: bool,
) -> anyhow::Result<()> {
    let exe = resolve_stable_cli_exe()?;
    let entry = json!({
        "command": exe,
        "args": ["mcp", "--stdio"],
    });

    if print_only {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "mcpServers": {
                    "playright": entry
                }
            }))?
        );
        return Ok(());
    }

    let targets: Vec<PathBuf> = if let Some(raw_path) = config_path {
        vec![PathBuf::from(raw_path)]
    } else {
        let home = PathBuf::from(
            std::env::var("HOME").map_err(|_| anyhow::anyhow!("HOME environment variable not set"))?,
        );
        match target.trim().to_ascii_lowercase().as_str() {
            "claude" => vec![home.join(".claude.json")],
            "cursor" => vec![home.join(".cursor/mcp.json")],
            "windsurf" => vec![home.join(".codeium/windsurf/mcp_config.json")],
            "all" => {
                let mut list = vec![home.join(".claude.json"), home.join(".cursor/mcp.json")];
                let windsurf_dir = home.join(".codeium/windsurf");
                if windsurf_dir.is_dir() {
                    list.push(windsurf_dir.join("mcp_config.json"));
                }
                list
            }
            other => anyhow::bail!(
                "unknown MCP target '{other}': expected claude, cursor, windsurf, or all (or pass --config-path)"
            ),
        }
    };

    let mut updated = Vec::new();
    for cfg in targets {
        let write_target = if std::fs::symlink_metadata(&cfg).is_ok() {
            std::fs::canonicalize(&cfg).unwrap_or_else(|_| cfg.clone())
        } else {
            cfg.clone()
        };
        if let Some(parent) = write_target.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        #[cfg(unix)]
        let existing_mode: u32 = {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(&write_target)
                .map(|m| m.permissions().mode() & 0o777)
                .unwrap_or(0o600)
        };
        let mut root_obj = if write_target.is_file() {
            let txt = std::fs::read_to_string(&write_target)?;
            if txt.trim().is_empty() {
                Map::new()
            } else {
                let parsed: Value = serde_json::from_str(&txt).map_err(|e| {
                    anyhow::anyhow!("failed to parse existing MCP config {}: {e}", write_target.display())
                })?;
                parsed
                    .as_object()
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("{} is not a JSON object", write_target.display()))?
            }
        } else {
            Map::new()
        };

        let servers = root_obj
            .entry("mcpServers".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        let servers_obj = servers.as_object_mut().ok_or_else(|| {
            anyhow::anyhow!("{} has non-object mcpServers field", write_target.display())
        })?;
        servers_obj.insert("playright".to_string(), entry.clone());

        let serialized = format!("{}\n", serde_json::to_string_pretty(&Value::Object(root_obj))?);
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let file_name = write_target
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("mcp");
        let tmp_file = write_target.with_file_name(format!(".{file_name}.tmp.{}.{}", std::process::id(), nonce));
        {
            use std::io::Write as _;
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(existing_mode);
            }
            let mut f = opts.open(&tmp_file)?;
            f.write_all(serialized.as_bytes())?;
            f.sync_all()?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp_file, std::fs::Permissions::from_mode(existing_mode));
        }
        std::fs::rename(&tmp_file, &write_target)?;
        updated.push(cfg.to_string_lossy().to_string());
    }

    let rep = McpInstallReport {
        command: entry["command"].as_str().unwrap_or_default().to_string(),
        args: vec!["mcp", "--stdio"],
        updated_configs: updated,
    };
    if json_out {
        println!("{}", serde_json::to_string_pretty(&rep)?);
    } else if !quiet {
        println!("[playright] configured MCP server ({} mcp --stdio):", rep.command);
        for p in &rep.updated_configs {
            println!("  + {p}");
        }
    }
    Ok(())
}

fn resolve_cft_platform() -> anyhow::Result<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Ok("mac-arm64"),
        ("macos", "x86_64") => Ok("mac-x64"),
        ("linux", "x86_64") => Ok("linux64"),
        ("linux", "aarch64") => Ok("linux-arm64"),
        (os, arch) => anyhow::bail!("unsupported OS/arch for Chrome for Testing: {os}/{arch}"),
    }
}

fn url_host(url: &str) -> Option<&str> {
    let (_, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.starts_with('[') {
        authority.split(']').next().map(|h| &h[1..])
    } else {
        authority.split(':').next()
    }
}

fn github_api_token(url: &str) -> Option<String> {
    if !url.starts_with("https://") {
        return None;
    }
    let host = url_host(url)?;
    if !host.eq_ignore_ascii_case("api.github.com") {
        return None;
    }
    for key in ["GITHUB_TOKEN", "GH_TOKEN"] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() && !trimmed.contains(['\r', '\n', '"', '\\']) {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn run_curl_command(
    url: &str,
    extra_args: &[&str],
    accept_header: Option<&str>,
    bearer_token: Option<&str>,
) -> anyhow::Result<Vec<u8>> {
    use std::io::Write as _;
    use std::process::Stdio;

    let mut cmd = Command::new("curl");
    cmd.arg("-q");
    cmd.arg("-fsSL");
    if url
        .as_bytes()
        .get(..8)
        .is_some_and(|b| b.eq_ignore_ascii_case(b"https://"))
    {
        cmd.args(["--proto", "=https", "--proto-redir", "=https", "--tlsv1.2"]);
    } else {
        cmd.args(["--proto", "=http,https", "--proto-redir", "=http,https"]);
    }
    cmd.args(extra_args);
    let accept_val = accept_header.map(|h| format!("Accept: {h}"));
    if let Some(ref hdr) = accept_val {
        cmd.args(["-H", hdr]);
    }
    if bearer_token.is_some() {
        cmd.args(["--config", "-"]);
    }
    cmd.args(["--", url]);

    let out = if let Some(tok) = bearer_token {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| anyhow::anyhow!("failed to invoke curl for {url}: {e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            if let Err(e) = writeln!(stdin, "header = \"Authorization: Bearer {tok}\"") {
                if e.kind() != std::io::ErrorKind::BrokenPipe {
                    return Err(e.into());
                }
            }
        }
        child
            .wait_with_output()
            .map_err(|e| anyhow::anyhow!("failed waiting for curl on {url}: {e}"))?
    } else {
        cmd.output()
            .map_err(|e| anyhow::anyhow!("failed to invoke curl for {url}: {e}"))?
    };

    if !out.status.success() {
        anyhow::bail!(
            "curl failed for {url} ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(out.stdout)
}

fn curl_fetch_bytes(url: &str) -> anyhow::Result<Vec<u8>> {
    if let Some(token) = github_api_token(url) {
        if let Ok(bytes) = run_curl_command(
            url,
            &["--connect-timeout", "20", "--max-time", "60"],
            Some("application/vnd.github+json"),
            Some(&token),
        ) {
            return Ok(bytes);
        }
    }
    run_curl_command(url, &["--connect-timeout", "20", "--max-time", "60"], None, None)
}

fn curl_download_file(url: &str, dest: &Path) -> anyhow::Result<()> {
    let dest_str = dest.to_string_lossy().to_string();
    run_curl_command(url, &["--connect-timeout", "20", "--max-time", "300", "-o", &dest_str], None, None)?;
    Ok(())
}

fn curl_download_file_limited(url: &str, dest: &Path, max_bytes: u64) -> anyhow::Result<()> {
    let dest_str = dest.to_string_lossy().to_string();
    let max_str = max_bytes.to_string();
    run_curl_command(
        url,
        &[
            "--connect-timeout",
            "20",
            "--max-time",
            "300",
            "--max-filesize",
            &max_str,
            "-o",
            &dest_str,
        ],
        None,
        None,
    )?;
    Ok(())
}

fn curl_download_github_api_asset_bytes(asset_url: &str) -> anyhow::Result<Vec<u8>> {
    let token = github_api_token(asset_url).ok_or_else(|| {
        anyhow::anyhow!("GitHub token required for private release asset {asset_url}")
    })?;
    run_curl_command(
        asset_url,
        &["--max-time", "120"],
        Some("application/octet-stream"),
        Some(&token),
    )
}

fn curl_download_github_api_asset(asset_url: &str, dest: &Path) -> anyhow::Result<()> {
    let token = github_api_token(asset_url).ok_or_else(|| {
        anyhow::anyhow!("GitHub token required for private release asset {asset_url}")
    })?;
    let dest_str = dest.to_string_lossy().to_string();
    run_curl_command(
        asset_url,
        &["--max-time", "300", "-o", &dest_str],
        Some("application/octet-stream"),
        Some(&token),
    )?;
    Ok(())
}

fn sha256_file_hex(path: &Path) -> anyhow::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
}

fn extract_zip(zip_path: &Path, dest_dir: &Path) -> anyhow::Result<()> {
    let py_script = r#"import os, stat, sys, zipfile
zip_path, dest = sys.argv[1], os.path.realpath(sys.argv[2])
os.makedirs(dest, exist_ok=True)
with zipfile.ZipFile(zip_path, 'r') as zf:
    for info in zf.infolist():
        unix_mode = (info.external_attr >> 16)
        if stat.S_ISLNK(unix_mode):
            continue
        raw_name = info.filename
        while raw_name.startswith('./'):
            raw_name = raw_name[2:]
        if not raw_name or raw_name == '.':
            continue
        norm = os.path.normpath(raw_name)
        if norm.startswith('..') or os.path.isabs(norm):
            raise RuntimeError(f'unsafe ZIP entry path: {info.filename}')
        target = os.path.realpath(os.path.join(dest, norm))
        if target != dest and not target.startswith(dest + os.sep):
            raise RuntimeError(f'ZIP slip path escaped target: {info.filename}')
        if info.is_dir():
            os.makedirs(target, exist_ok=True)
            continue
        parent = os.path.dirname(target)
        if parent:
            os.makedirs(parent, exist_ok=True)
        with zf.open(info, 'r') as src, open(target, 'wb') as out:
            while True:
                chunk = src.read(65536)
                if not chunk:
                    break
                out.write(chunk)
        perm = unix_mode & 0o755
        if perm:
            os.chmod(target, perm)
"#;
    // `-I` (isolated) and a cwd we own: with `-c`, Python puts the current directory first on
    // sys.path, so a `zipfile.py`/`tarfile.py` in the user's project would run as the user. The
    // automatic install runs this from whatever directory a command was started in (#102).
    let zip_path = std::path::absolute(zip_path)?;
    let dest_dir = std::path::absolute(dest_dir)?;
    std::fs::create_dir_all(&dest_dir)?;
    match Command::new("python3")
        .args([
            "-I",
            "-c",
            py_script,
            &zip_path.to_string_lossy(),
            &dest_dir.to_string_lossy(),
        ])
        .current_dir(&dest_dir)
        .output()
    {
        Ok(out) => {
            if out.status.success() {
                return Ok(());
            }
            anyhow::bail!(
                "ZIP extraction failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            anyhow::bail!("failed to invoke `python3` for ZIP extraction: {e}");
        }
    }

    let status = Command::new("unzip")
        .current_dir(&dest_dir)
        .args([
            "-q",
            &zip_path.to_string_lossy(),
            "-d",
            &dest_dir.to_string_lossy(),
        ])
        // stdout null: this can run inside `playright mcp --stdio`, whose stdout is JSON-RPC.
        .stdout(std::process::Stdio::null())
        .status()
        .map_err(|e| anyhow::anyhow!("neither `python3` nor `unzip` could extract ZIP: {e}"))?;
    if !status.success() {
        anyhow::bail!("unzip failed extracting {}", zip_path.display());
    }
    Ok(())
}

/// Extract a Linux WebKit ZIP archive safely: prevents Zip Slip (`..`, absolute paths,
/// symlinks escaping `dest_dir`, chained symlink escapes), enforces an uncompressed size
/// ceiling, preserves executable bits, and preserves internal shared-library symlinks.
fn extract_webkit_zip(zip_path: &Path, dest_dir: &Path) -> anyhow::Result<()> {
    let py_script = r#"import os, stat, sys, zipfile
zip_path, dest = sys.argv[1], os.path.realpath(sys.argv[2])
max_total = int(sys.argv[3])
os.makedirs(dest, exist_ok=True)
total_written = 0
symlinks = []

def safe_norm(raw_name):
    name = raw_name
    while name.startswith('./'):
        name = name[2:]
    if not name or name == '.':
        return None
    if '\x00' in name or '\\' in name:
        raise RuntimeError(f'unsafe ZIP entry name: {raw_name}')
    if os.path.isabs(name):
        raise RuntimeError(f'absolute ZIP entry path: {raw_name}')
    norm = os.path.normpath(name)
    if norm == '.' or norm == '..' or norm.startswith('..' + os.sep) or os.path.isabs(norm):
        raise RuntimeError(f'unsafe ZIP entry path: {raw_name}')
    return norm

with zipfile.ZipFile(zip_path, 'r') as zf:
    for info in zf.infolist():
        unix_mode = (info.external_attr >> 16)
        norm = safe_norm(info.filename)
        if norm is None:
            continue
        if stat.S_ISLNK(unix_mode):
            if info.file_size > 4096:
                raise RuntimeError(f'symlink entry too large ({info.file_size} bytes): {info.filename}')
            with zf.open(info, 'r') as src:
                raw = src.read(4097)
            if len(raw) > 4096:
                raise RuntimeError(f'symlink entry exceeded 4096 bytes: {info.filename}')
            total_written += len(raw)
            if total_written > max_total:
                raise RuntimeError(f'ZIP extraction exceeded size limit ({max_total} bytes)')
            link_target = raw.decode('utf-8')
            symlinks.append((norm, link_target))
            continue
        target = os.path.join(dest, norm)
        if info.is_dir():
            os.makedirs(target, exist_ok=True)
            real_t = os.path.realpath(target)
            if real_t != dest and not real_t.startswith(dest + os.sep):
                raise RuntimeError(f'ZIP slip dir escaped target: {info.filename}')
            continue
        parent = os.path.dirname(target)
        if parent:
            os.makedirs(parent, exist_ok=True)
            real_p = os.path.realpath(parent)
            if real_p != dest and not real_p.startswith(dest + os.sep):
                raise RuntimeError(f'ZIP slip parent escaped target: {info.filename}')
        real_t = os.path.realpath(target)
        if real_t != dest and not real_t.startswith(dest + os.sep):
            raise RuntimeError(f'ZIP slip path escaped target: {info.filename}')
        with zf.open(info, 'r') as src, open(target, 'wb') as out:
            while True:
                chunk = src.read(65536)
                if not chunk:
                    break
                total_written += len(chunk)
                if total_written > max_total:
                    raise RuntimeError(f'ZIP extraction exceeded size limit ({max_total} bytes)')
                out.write(chunk)
        perm = unix_mode & 0o755
        if perm:
            os.chmod(target, perm | 0o600)

created_links = []
for norm, link_target in symlinks:
    if not link_target or '\x00' in link_target or os.path.isabs(link_target):
        raise RuntimeError(f'unsafe symlink target in ZIP: {norm} -> {link_target!r}')
    link_path = os.path.join(dest, norm)
    parent = os.path.dirname(link_path)
    if parent:
        os.makedirs(parent, exist_ok=True)
    real_p = os.path.realpath(parent)
    if real_p != dest and not real_p.startswith(dest + os.sep):
        raise RuntimeError(f'symlink parent escaped target: {norm}')
    resolved = os.path.normpath(os.path.join(real_p, link_target))
    if resolved != dest and not resolved.startswith(dest + os.sep):
        raise RuntimeError(f'symlink target escaped extract dir: {norm} -> {link_target}')
    if os.path.lexists(link_path):
        os.unlink(link_path)
    os.symlink(link_target, link_path)
    created_links.append((norm, link_path))

for norm, link_path in created_links:
    real_target = os.path.realpath(link_path)
    if real_target != dest and not real_target.startswith(dest + os.sep):
        raise RuntimeError(f'chained symlink escaped extract dir: {norm}')
"#;
    let zip_path = std::path::absolute(zip_path)?;
    let dest_dir = std::path::absolute(dest_dir)?;
    std::fs::create_dir_all(&dest_dir)?;
    let max_bytes_str = WEBKIT_MAX_EXTRACTED_BYTES.to_string();
    match Command::new("python3")
        .args([
            "-I",
            "-c",
            py_script,
            &zip_path.to_string_lossy(),
            &dest_dir.to_string_lossy(),
            &max_bytes_str,
        ])
        .current_dir(&dest_dir)
        .output()
    {
        Ok(out) => {
            if out.status.success() {
                return Ok(());
            }
            anyhow::bail!(
                "WebKit ZIP extraction failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            anyhow::bail!("failed to invoke `python3` for WebKit ZIP extraction: {e}");
        }
    }

    // Fallback when python3 is absent: enforce total size cap and reject symlinks,
    // setuid/setgid entries, special files, and unsafe paths before invoking `unzip`.
    let totals_out = Command::new("unzip")
        .args(["-Zt", &zip_path.to_string_lossy()])
        .output()
        .map_err(|e| anyhow::anyhow!("neither `python3` nor `unzip` could inspect ZIP: {e}"))?;
    if !totals_out.status.success() {
        anyhow::bail!(
            "unzip size inspection failed for {}: {}",
            zip_path.display(),
            String::from_utf8_lossy(&totals_out.stderr)
        );
    }
    let uncompressed_bytes =
        parse_unzip_totals_uncompressed_bytes(&String::from_utf8_lossy(&totals_out.stdout))?;
    if uncompressed_bytes > WEBKIT_MAX_EXTRACTED_BYTES {
        anyhow::bail!(
            "WebKit ZIP uncompressed size ({uncompressed_bytes} bytes) exceeds limit ({WEBKIT_MAX_EXTRACTED_BYTES} bytes)"
        );
    }

    let verbose_out = Command::new("unzip")
        .args(["-Z", &zip_path.to_string_lossy()])
        .output()
        .map_err(|e| anyhow::anyhow!("failed to invoke `unzip -Z`: {e}"))?;
    if !verbose_out.status.success() {
        anyhow::bail!(
            "unzip verbose listing failed for {}: {}",
            zip_path.display(),
            String::from_utf8_lossy(&verbose_out.stderr)
        );
    }
    validate_unzip_verbose_listing(&String::from_utf8_lossy(&verbose_out.stdout))?;

    let list_out = Command::new("unzip")
        .args(["-Z1", &zip_path.to_string_lossy()])
        .output()
        .map_err(|e| anyhow::anyhow!("failed to invoke `unzip -Z1`: {e}"))?;
    if !list_out.status.success() {
        anyhow::bail!(
            "unzip listing failed for {}: {}",
            zip_path.display(),
            String::from_utf8_lossy(&list_out.stderr)
        );
    }
    for entry in String::from_utf8_lossy(&list_out.stdout).lines() {
        let mut cleaned = entry.trim();
        while let Some(stripped) = cleaned.strip_prefix("./") {
            cleaned = stripped;
        }
        if cleaned.contains('\0')
            || cleaned.contains('\\')
            || cleaned.starts_with('/')
            || cleaned.split('/').any(|seg| seg == "..")
        {
            anyhow::bail!("unsafe ZIP entry path '{entry}'");
        }
    }
    let status = Command::new("unzip")
        .current_dir(&dest_dir)
        .args([
            "-q",
            &zip_path.to_string_lossy(),
            "-d",
            &dest_dir.to_string_lossy(),
        ])
        .stdout(std::process::Stdio::null())
        .status()
        .map_err(|e| anyhow::anyhow!("failed to invoke `unzip`: {e}"))?;
    if !status.success() {
        anyhow::bail!("unzip failed extracting {}", zip_path.display());
    }
    Ok(())
}

fn parse_unzip_totals_uncompressed_bytes(stdout: &str) -> anyhow::Result<u64> {
    for line in stdout.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        for segment in trimmed.split(',') {
            let parts: Vec<&str> = segment.split_whitespace().collect();
            if parts.len() == 3
                && matches!(parts[1], "byte" | "bytes")
                && parts[2] == "uncompressed"
            {
                let bytes = parts[0].parse::<u64>().map_err(|e| {
                    anyhow::anyhow!(
                        "invalid uncompressed byte count '{}' in `unzip -Zt` output: {e}",
                        parts[0]
                    )
                })?;
                return Ok(bytes);
            }
        }
    }
    anyhow::bail!(
        "failed to parse uncompressed ZIP size from `unzip -Zt` output; install `python3` for safe Linux WebKit extraction"
    )
}

fn validate_unzip_verbose_listing(stdout: &str) -> anyhow::Result<()> {
    let mut entry_count = 0usize;
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("Archive:")
            || trimmed.starts_with("Zip file size:")
            || (trimmed.starts_with(|c: char| c.is_ascii_digit())
                && trimmed.contains("uncompressed,")
                && trimmed.contains("compressed:"))
        {
            continue;
        }
        let Some(mode) = trimmed.split_whitespace().next() else {
            continue;
        };
        let Some(type_char) = mode.chars().next() else {
            continue;
        };
        if type_char == 'l' {
            anyhow::bail!(
                "ZIP archive contains symlink entry ({trimmed}); install `python3` for safe Linux WebKit symlink extraction"
            );
        }
        if !matches!(type_char, '-' | 'd' | '?') || mode.len() < 7 || mode.len() > 10 {
            anyhow::bail!(
                "ZIP archive contains unsafe or unrecognized entry ({trimmed}); install `python3` for safe Linux WebKit extraction"
            );
        }
        if mode[1..].contains(['s', 'S']) {
            anyhow::bail!(
                "ZIP archive contains setuid/setgid entry ({trimmed}); install `python3` for safe Linux WebKit extraction"
            );
        }
        entry_count += 1;
    }
    if entry_count == 0 {
        anyhow::bail!(
            "failed to inspect ZIP entries from `unzip -Z` output; install `python3` for safe Linux WebKit extraction"
        );
    }
    Ok(())
}

fn resolve_release_target() -> anyhow::Result<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Ok("aarch64-apple-darwin"),
        ("macos", "x86_64") => Ok("x86_64-apple-darwin"),
        ("linux", "x86_64") => Ok("x86_64-unknown-linux-gnu"),
        ("linux", "aarch64") => Ok("aarch64-unknown-linux-gnu"),
        (os, arch) => anyhow::bail!("unsupported platform for PlayRight release binary: {os}/{arch}"),
    }
}

fn validate_release_tag(raw: &str) -> anyhow::Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || trimmed.starts_with('-')
        || trimmed.contains("..")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        anyhow::bail!("invalid PlayRight release tag '{raw}'");
    }
    Ok(trimmed.to_string())
}

fn extract_tar_gz(archive_path: &Path, dest_dir: &Path) -> anyhow::Result<()> {
    let py_script = r#"import os, stat, sys, tarfile
arch_path, dest = sys.argv[1], os.path.realpath(sys.argv[2])
os.makedirs(dest, exist_ok=True)
with tarfile.open(arch_path, 'r:gz') as tf:
    for member in tf.getmembers():
        if member.issym() or member.islnk() or member.isdev() or member.isfifo() or member.ischr() or member.isblk():
            continue
        raw_name = member.name
        while raw_name.startswith('./'):
            raw_name = raw_name[2:]
        if not raw_name or raw_name == '.':
            continue
        norm = os.path.normpath(raw_name)
        if norm.startswith('..') or os.path.isabs(norm):
            raise RuntimeError(f'unsafe tar entry path: {member.name}')
        target = os.path.realpath(os.path.join(dest, norm))
        if target != dest and not target.startswith(dest + os.sep):
            raise RuntimeError(f'tar path escaped target: {member.name}')
        if member.isdir():
            os.makedirs(target, exist_ok=True)
            continue
        if not member.isreg():
            continue
        parent = os.path.dirname(target)
        if parent:
            os.makedirs(parent, exist_ok=True)
        src = tf.extractfile(member)
        if src is None:
            continue
        with src, open(target, 'wb') as out:
            while True:
                chunk = src.read(65536)
                if not chunk:
                    break
                out.write(chunk)
        perm = member.mode & 0o755
        if perm:
            os.chmod(target, perm)
"#;
    // `-I` (isolated) and a cwd we own: with `-c`, Python puts the current directory first on
    // sys.path, so a `zipfile.py`/`tarfile.py` in the user's project would run as the user. The
    // automatic install runs this from whatever directory a command was started in (#102).
    let archive_path = std::path::absolute(archive_path)?;
    let dest_dir = std::path::absolute(dest_dir)?;
    std::fs::create_dir_all(&dest_dir)?;
    match Command::new("python3")
        .args([
            "-I",
            "-c",
            py_script,
            &archive_path.to_string_lossy(),
            &dest_dir.to_string_lossy(),
        ])
        .current_dir(&dest_dir)
        .output()
    {
        Ok(out) => {
            if out.status.success() {
                return Ok(());
            }
            anyhow::bail!(
                "tar extraction failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            anyhow::bail!("failed to invoke `python3` for tar extraction: {e}");
        }
    }

    let type_out = Command::new("tar")
        .args(["-tvzf", &archive_path.to_string_lossy()])
        .output()
        .map_err(|e| anyhow::anyhow!("neither `python3` nor `tar` could inspect archive: {e}"))?;
    if !type_out.status.success() {
        anyhow::bail!(
            "tar verbose listing failed for {}: {}",
            archive_path.display(),
            String::from_utf8_lossy(&type_out.stderr)
        );
    }
    let verbose_listing = String::from_utf8_lossy(&type_out.stdout);
    for line in verbose_listing.lines() {
        let trimmed = line.trim_start();
        if trimmed.is_empty() {
            continue;
        }
        if !trimmed.starts_with('-') && !trimmed.starts_with('d') {
            anyhow::bail!("unsafe non-regular tar entry rejected: '{trimmed}'");
        }
    }

    let list_out = Command::new("tar")
        .args(["-tzf", &archive_path.to_string_lossy()])
        .output()
        .map_err(|e| anyhow::anyhow!("neither `python3` nor `tar` could inspect archive: {e}"))?;
    if !list_out.status.success() {
        anyhow::bail!(
            "tar listing failed for {}: {}",
            archive_path.display(),
            String::from_utf8_lossy(&list_out.stderr)
        );
    }
    let listing = String::from_utf8_lossy(&list_out.stdout);
    for entry in listing.lines() {
        let mut cleaned = entry.trim();
        while let Some(stripped) = cleaned.strip_prefix("./") {
            cleaned = stripped;
        }
        if cleaned.starts_with('/')
            || cleaned
                .split('/')
                .any(|seg| seg == "..")
        {
            anyhow::bail!("unsafe tar entry path '{entry}'");
        }
    }

    std::fs::create_dir_all(&dest_dir)?;
    let status = Command::new("tar")
        .args([
            "-xzf",
            &archive_path.to_string_lossy(),
            "-C",
            &dest_dir.to_string_lossy(),
            "--no-same-owner",
        ])
        .status()?;
    if !status.success() {
        anyhow::bail!("tar failed extracting {}", archive_path.display());
    }
    Ok(())
}

struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

struct DirCleanup(Option<PathBuf>);

impl Drop for DirCleanup {
    fn drop(&mut self) {
        if let Some(ref p) = self.0 {
            let _ = std::fs::remove_dir_all(p);
        }
    }
}

fn stage_file_with_mode(src: &Path, dst: &Path, mode: u32) -> anyhow::Result<PathBuf> {
    let name = dst
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("playright");
    let pid = std::process::id();
    let (mut dst_f, tmp) = (0..16u32)
        .find_map(|attempt| {
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let candidate = dst.with_file_name(format!(".{name}.tmp.{pid}.{nonce}.{attempt}"));
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(mode);
            }
            match opts.open(&candidate) {
                Ok(f) => Some(Ok((f, candidate))),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => None,
                Err(e) => Some(Err(e)),
            }
        })
        .transpose()?
        .ok_or_else(|| {
            anyhow::anyhow!("failed to allocate unique temp file next to {}", dst.display())
        })?;

    let _tmp_guard = RemoveOnDrop(tmp.clone());
    let mut src_f = std::fs::File::open(src)?;
    std::io::copy(&mut src_f, &mut dst_f)?;
    dst_f.sync_all()?;
    drop(dst_f);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))?;
    }
    std::mem::forget(_tmp_guard);
    Ok(tmp)
}

fn commit_staged_file(staged: &Path, dst: &Path, clear_xattr: bool) -> anyhow::Result<()> {
    std::fs::rename(staged, dst)?;
    if clear_xattr {
        #[cfg(target_os = "macos")]
        {
            let _ = Command::new("xattr")
                .args(["-cr", &dst.to_string_lossy()])
                .status();
        }
    }
    Ok(())
}

fn atomic_install_file_with_mode(src: &Path, dst: &Path, mode: u32) -> anyhow::Result<()> {
    let tmp = stage_file_with_mode(src, dst, mode)?;
    let _tmp_guard = RemoveOnDrop(tmp.clone());
    commit_staged_file(&tmp, dst, false)?;
    Ok(())
}

#[allow(dead_code)]
fn atomic_install_bin(src: &Path, dst: &Path) -> anyhow::Result<()> {
    atomic_install_file_with_mode(src, dst, 0o755)?;
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("xattr")
            .args(["-cr", &dst.to_string_lossy()])
            .status();
    }
    Ok(())
}

/// Where the skill is mirrored for Claude Code, if anywhere.
///
/// `PLAYRIGHT_CLAUDE_SKILLS_DIR` wins. Otherwise the mirror targets `skills/playright` in Claude
/// Code's config directory (`CLAUDE_CONFIG_DIR`, else `~/.claude`) when that directory exists —
/// but only for the default layout: an explicit `PLAYRIGHT_SKILLS_DIR` (tests, custom prefixes)
/// must never write into the real home.
fn claude_skills_mirror_dir(home: &Path) -> Option<PathBuf> {
    claude_skills_mirror_dir_for(
        home,
        std::env::var("PLAYRIGHT_CLAUDE_SKILLS_DIR").ok().as_deref(),
        std::env::var("PLAYRIGHT_SKILLS_DIR").ok().as_deref(),
        std::env::var("CLAUDE_CONFIG_DIR").ok().as_deref(),
    )
}

fn claude_skills_mirror_dir_for(
    home: &Path,
    explicit: Option<&str>,
    skills_dir: Option<&str>,
    claude_config_dir: Option<&str>,
) -> Option<PathBuf> {
    if let Some(explicit) = explicit.filter(|s| !s.trim().is_empty()) {
        // Without a trailing slash, so that a symlinked directory is seen as a link.
        let trimmed = explicit.trim_end_matches('/');
        return Some(PathBuf::from(if trimmed.is_empty() { "/" } else { trimmed }));
    }
    if skills_dir.is_some_and(|s| !s.trim().is_empty()) {
        return None;
    }
    let config_dir = match claude_config_dir.filter(|s| !s.trim().is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => home.join(".claude"),
    };
    config_dir.is_dir().then(|| config_dir.join("skills").join("playright"))
}

fn atomic_install_file(src: &Path, dst: &Path) -> anyhow::Result<()> {
    atomic_install_file_with_mode(src, dst, 0o644)
}

fn resolve_release_json_for_tag(
    tag: &str,
    prefetched: Option<&Value>,
    env_api: Option<&str>,
    allow_local_http: bool,
) -> anyhow::Result<Value> {
    if let Some(v) = prefetched {
        return Ok(v.clone());
    }
    let tag_api_url = if let Some(api) = env_api {
        api.to_string()
    } else {
        format!(
            "{}/tags/{tag}",
            DEFAULT_RELEASE_API_URL
                .strip_suffix("/latest")
                .unwrap_or(DEFAULT_RELEASE_API_URL)
        )
    };
    validate_download_url(&tag_api_url, allow_local_http)?;
    let bytes = curl_fetch_bytes(&tag_api_url)?;
    serde_json::from_slice(&bytes).map_err(|e| {
        anyhow::anyhow!("failed to parse GitHub release metadata from {tag_api_url}: {e}")
    })
}

fn find_release_asset_api_url(release_json: &Value, asset_name: &str) -> anyhow::Result<String> {
    release_json["assets"]
        .as_array()
        .and_then(|arr| {
            arr.iter()
                .find(|item| item["name"].as_str() == Some(asset_name))
                .and_then(|item| item["url"].as_str())
                .map(|s| s.to_string())
        })
        .ok_or_else(|| anyhow::anyhow!("GitHub release metadata missing asset '{asset_name}'"))
}

pub async fn run_upgrade(
    paths: &RuntimePaths,
    requested_version: &str,
    force: bool,
    check_only: bool,
    json_out: bool,
    quiet: bool,
) -> anyhow::Result<()> {
    let target = resolve_release_target()?;

    if !force {
        if let Ok(exe) = std::env::current_exe() {
            let exe_str = exe.to_string_lossy().to_string();
            let canon_str = exe
                .canonicalize()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|_| exe_str.clone());
            if exe_str.contains("/Cellar/playright/") || canon_str.contains("/Cellar/playright/") {
                anyhow::bail!(
                    "PlayRight is managed by Homebrew; run `brew upgrade playright` (or pass `--force` to override)"
                );
            }
            if exe_str.contains("/node_modules/")
                || canon_str.contains("/node_modules/")
                || exe_str.contains("\\node_modules\\")
                || canon_str.contains("\\node_modules\\")
            {
                anyhow::bail!(
                    "PlayRight is managed by npm; upgrade via your package manager (`npm i -D @crewkit/playright@latest`, or pass `--force` to override)"
                );
            }
        }
    }

    let home = PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into()));
    let bin_dir = std::env::var("PLAYRIGHT_BIN_DIR")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            resolve_stable_cli_exe()
                .ok()
                .and_then(|s| PathBuf::from(s).parent().map(|d| d.to_path_buf()))
        })
        .unwrap_or_else(|| home.join(".local").join("bin"));
    let sdk_dir = paths.runtime_dir.join("sdk").join("test");
    let skills_dir = std::env::var("PLAYRIGHT_SKILLS_DIR")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".agents").join("skills").join("playright"));
    let claude_skills_dir = claude_skills_mirror_dir(&home);

    let current_version = env!("CARGO_PKG_VERSION").to_string();
    let env_api = std::env::var("PLAYRIGHT_RELEASE_API_URL")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let env_base = std::env::var("PLAYRIGHT_RELEASE_BASE_URL")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let allow_local_http = env_api.as_deref().is_some_and(is_local_http_url)
        || env_base.as_deref().is_some_and(is_local_http_url);

    let (target_version, prefetched_release_json) =
        if requested_version.trim().eq_ignore_ascii_case("latest") {
            let api_url = env_api
                .clone()
                .unwrap_or_else(|| DEFAULT_RELEASE_API_URL.to_string());
            validate_download_url(&api_url, allow_local_http)?;
            let api_bytes = curl_fetch_bytes(&api_url)?;
            let api_json: Value = serde_json::from_slice(&api_bytes).map_err(|e| {
                anyhow::anyhow!("failed to parse GitHub release metadata from {api_url}: {e}")
            })?;
            let tag_raw = api_json["tag_name"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow::anyhow!("release API response missing tag_name"))?;
            let valid_tag = validate_release_tag(tag_raw)?;
            (
                valid_tag.strip_prefix('v').unwrap_or(&valid_tag).to_string(),
                Some(api_json),
            )
        } else {
            let valid = validate_release_tag(requested_version)?;
            (valid.strip_prefix('v').unwrap_or(&valid).to_string(), None)
        };

    let tag = format!("v{target_version}");
    let base_url = if let Some(ref b) = env_base {
        let trimmed = b.trim_end_matches('/');
        if trimmed.ends_with(&format!("/{tag}")) {
            trimmed.to_string()
        } else {
            format!("{trimmed}/{tag}")
        }
    } else {
        format!("{DEFAULT_RELEASE_DOWNLOAD_BASE_URL}/{tag}")
    };

    let (update_available, same_version) = match (
        parse_semver_tuple(&current_version),
        parse_semver_tuple(&target_version),
    ) {
        (Some(cur), Some(tgt)) => (tgt > cur, tgt == cur),
        _ => (current_version != target_version, current_version == target_version),
    };
    let dst_bin = bin_dir.join("playright");
    let dst_webkit = bin_dir.join("playright-webkit");
    let dst_skill = skills_dir.join("SKILL.md");
    let companions_missing = dst_bin.exists()
        && (!sdk_dir.join("package.json").is_file()
            || !sdk_dir.join("dist").join("index.js").is_file()
            || !dst_skill.is_file()
            || (cfg!(target_os = "macos") && !dst_webkit.is_file()));

    let should_install = force || update_available || (same_version && companions_missing);
    if check_only || !should_install {
        let rep = UpgradeReport {
            current_version,
            target_version,
            target: target.to_string(),
            update_available,
            upgraded: false,
            check_only,
            binary_path: dst_bin.to_string_lossy().to_string(),
            webkit_path: dst_webkit
                .exists()
                .then(|| dst_webkit.to_string_lossy().to_string()),
            sdk_path: sdk_dir.to_string_lossy().to_string(),
            skill_path: dst_skill.to_string_lossy().to_string(),
        };
        if json_out {
            println!("{}", serde_json::to_string_pretty(&rep)?);
        } else if !quiet {
            if update_available {
                println!(
                    "[playright] update available: {} -> {} ({})",
                    rep.current_version, rep.target_version, rep.target
                );
            } else {
                println!(
                    "[playright] already up to date ({} on {})",
                    rep.current_version, rep.target
                );
            }
        }
        return Ok(());
    }

    paths.ensure_dirs()?;
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let staging = retention::ScratchDir::new(paths, &paths.runtime_dir)?;

    let sums_url = format!("{base_url}/SHA256SUMS");
    let archive_name = format!("playright-{target}.tar.gz");
    let archive_url = format!("{base_url}/{archive_name}");
    validate_download_url(&sums_url, allow_local_http)?;
    validate_download_url(&archive_url, allow_local_http)?;

    let mut cached_release_json: Option<Value> = None;
    let can_use_github_api_assets =
        env_base.is_none() && github_api_token(DEFAULT_RELEASE_API_URL).is_some();

    let sums_bytes = match curl_fetch_bytes(&sums_url) {
        Ok(b) => b,
        Err(direct_err) => {
            if can_use_github_api_assets {
                let rel_json = resolve_release_json_for_tag(
                    &tag,
                    prefetched_release_json.as_ref(),
                    env_api.as_deref(),
                    allow_local_http,
                )?;
                let asset_url = find_release_asset_api_url(&rel_json, "SHA256SUMS")?;
                validate_download_url(&asset_url, false)?;
                let bytes = curl_download_github_api_asset_bytes(&asset_url)?;
                cached_release_json = Some(rel_json);
                bytes
            } else {
                return Err(direct_err);
            }
        }
    };
    let sums_text = String::from_utf8_lossy(&sums_bytes);
    let expected_sha = sums_text
        .lines()
        .find_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                return None;
            }
            let mut parts = trimmed.split_whitespace();
            let hash = parts.next()?;
            let file = parts.next()?.trim_start_matches('*');
            if file == archive_name {
                Some(hash.to_ascii_lowercase())
            } else {
                None
            }
        })
        .ok_or_else(|| {
            anyhow::anyhow!("SHA256SUMS at {sums_url} missing checksum entry for {archive_name}")
        })?;
    if expected_sha.len() != 64 || !expected_sha.chars().all(|c| c.is_ascii_hexdigit()) {
        anyhow::bail!("invalid SHA-256 checksum format in {sums_url} for {archive_name}");
    }

    let archive_path = staging.path.join(&archive_name);
    if let Err(direct_err) = curl_download_file(&archive_url, &archive_path) {
        if can_use_github_api_assets {
            let rel_json = match cached_release_json.as_ref() {
                Some(v) => v.clone(),
                None => resolve_release_json_for_tag(
                    &tag,
                    prefetched_release_json.as_ref(),
                    env_api.as_deref(),
                    allow_local_http,
                )?,
            };
            let asset_url = find_release_asset_api_url(&rel_json, &archive_name)?;
            validate_download_url(&asset_url, false)?;
            curl_download_github_api_asset(&asset_url, &archive_path)?;
        } else {
            return Err(direct_err);
        }
    }
    let actual_sha = sha256_file_hex(&archive_path)?;
    if actual_sha != expected_sha {
        anyhow::bail!(
            "SHA-256 mismatch for {archive_url}: expected {expected_sha}, got {actual_sha}"
        );
    }

    let extract_dir = staging.path.join("extracted");
    std::fs::create_dir_all(&extract_dir)?;
    extract_tar_gz(&archive_path, &extract_dir)?;

    let extracted_bin = extract_dir.join("bin").join("playright");
    let is_reg_bin = std::fs::symlink_metadata(&extracted_bin)
        .map(|m| m.file_type().is_file())
        .unwrap_or(false);
    if !is_reg_bin {
        anyhow::bail!(
            "release archive {archive_name} missing regular executable bin/playright"
        );
    }

    if paths.socket_path.exists() || paths.pid_path.exists() {
        let _ = crate::stop_daemon_cleanly(paths).await;
    }

    std::fs::create_dir_all(&bin_dir)?;

    // Stage binary replacements inside bin_dir FIRST so write-permission or disk-space errors fail
    // cleanly before mutating companion directories.
    let staged_bin_tmp = stage_file_with_mode(&extracted_bin, &dst_bin, 0o755)?;
    let _staged_bin_guard = RemoveOnDrop(staged_bin_tmp.clone());

    let extracted_webkit = extract_dir.join("bin").join("playright-webkit");
    let has_webkit = std::fs::symlink_metadata(&extracted_webkit)
        .map(|m| m.file_type().is_file())
        .unwrap_or(false);
    let staged_webkit_tmp = if has_webkit {
        Some(stage_file_with_mode(&extracted_webkit, &dst_webkit, 0o755)?)
    } else {
        None
    };
    let _staged_webkit_guard = staged_webkit_tmp.as_ref().map(|p| RemoveOnDrop(p.clone()));

    let extracted_sdk = extract_dir.join("sdk").join("test");
    let mut sdk_backup_path: Option<PathBuf> = None;
    if extracted_sdk.join("package.json").is_file() {
        if let Some(sdk_parent) = sdk_dir.parent() {
            std::fs::create_dir_all(sdk_parent)?;
            let pid = std::process::id();
            let sdk_stage = sdk_parent.join(format!(".test.staging-{pid}-{nonce}"));
            let sdk_backup = sdk_parent.join(format!(".test.backup-{pid}-{nonce}"));
            let mut stage_guard = DirCleanup(Some(sdk_stage.clone()));
            copy_dir_recursive(&extracted_sdk, &sdk_stage)?;
            let had_existing = std::fs::symlink_metadata(&sdk_dir).is_ok();
            if had_existing {
                if std::fs::symlink_metadata(&sdk_backup).is_ok() {
                    let _ = std::fs::remove_dir_all(&sdk_backup);
                    let _ = std::fs::remove_file(&sdk_backup);
                }
                move_dir_robust(&sdk_dir, &sdk_backup)?;
                sdk_backup_path = Some(sdk_backup.clone());
            }
            if let Err(e) = move_dir_robust(&sdk_stage, &sdk_dir) {
                let _ = std::fs::remove_dir_all(&sdk_dir);
                let _ = std::fs::remove_file(&sdk_dir);
                if had_existing && std::fs::symlink_metadata(&sdk_backup).is_ok() {
                    let _ = move_dir_robust(&sdk_backup, &sdk_dir);
                }
                return Err(e);
            }
            stage_guard.0 = None;
        }
    }

    let extracted_skill = extract_dir.join("skills").join("playright").join("SKILL.md");
    if extracted_skill.is_file() {
        std::fs::create_dir_all(&skills_dir)?;
        atomic_install_file(&extracted_skill, &dst_skill)?;
        // Claude Code only reads its own skills directory; mirror the skill there (best-effort).
        if let Some(ref claude_dir) = claude_skills_dir {
            // A symlinked SKILL.md or skill directory (a developer pointing at a checkout) is
            // left alone.
            let target = claude_dir.join("SKILL.md");
            if !target.is_symlink() && !claude_dir.is_symlink() && std::fs::create_dir_all(claude_dir).is_ok() {
                let _ = atomic_install_file(&extracted_skill, &target);
            }
        }
    }

    let webkit_backup_path = if let Some(ref wk_tmp) = staged_webkit_tmp {
        let bak = if std::fs::symlink_metadata(&dst_webkit).is_ok() {
            let p = dst_webkit.with_file_name(format!(".playright-webkit.bak.{}.{nonce}", std::process::id()));
            std::fs::rename(&dst_webkit, &p)?;
            Some(p)
        } else {
            None
        };
        if let Err(e) = commit_staged_file(wk_tmp, &dst_webkit, true) {
            if let Some(ref b) = bak {
                let _ = std::fs::rename(b, &dst_webkit);
            }
            if let Some(ref sdk_bak) = sdk_backup_path {
                let _ = std::fs::remove_dir_all(&sdk_dir);
                let _ = move_dir_robust(sdk_bak, &sdk_dir);
            }
            return Err(e);
        }
        bak
    } else {
        None
    };

    if let Err(e) = commit_staged_file(&staged_bin_tmp, &dst_bin, true) {
        if let Some(ref wk_bak) = webkit_backup_path {
            let _ = std::fs::rename(wk_bak, &dst_webkit);
        }
        if let Some(ref sdk_bak) = sdk_backup_path {
            let _ = std::fs::remove_dir_all(&sdk_dir);
            let _ = move_dir_robust(sdk_bak, &sdk_dir);
        }
        return Err(e);
    }

    if let Some(ref wk_bak) = webkit_backup_path {
        let _ = std::fs::remove_file(wk_bak);
    }
    if let Some(ref sdk_bak) = sdk_backup_path {
        let _ = std::fs::remove_dir_all(sdk_bak);
    }

    let webkit_out = if staged_webkit_tmp.is_some() || dst_webkit.exists() {
        dst_webkit
            .exists()
            .then(|| dst_webkit.to_string_lossy().to_string())
    } else {
        None
    };

    let rep = UpgradeReport {
        current_version,
        target_version,
        target: target.to_string(),
        update_available,
        upgraded: true,
        check_only: false,
        binary_path: dst_bin.to_string_lossy().to_string(),
        webkit_path: webkit_out,
        sdk_path: sdk_dir.to_string_lossy().to_string(),
        skill_path: dst_skill.to_string_lossy().to_string(),
    };
    if json_out {
        println!("{}", serde_json::to_string_pretty(&rep)?);
    } else if !quiet {
        println!(
            "[playright] upgraded {} -> {} ({})",
            rep.current_version, rep.target_version, rep.target
        );
        println!("  binary: {}", rep.binary_path);
        if let Some(ref wk) = rep.webkit_path {
            println!("  webkit: {wk}");
        }
        println!("  sdk:    {}", rep.sdk_path);
        println!("  skill:  {}", rep.skill_path);
    }
    Ok(())
}

fn find_dir_containing_bin(root: &Path, bin_name: &str) -> Option<PathBuf> {
    let bin_path = root.join(bin_name);
    if std::fs::symlink_metadata(&bin_path)
        .map(|m| m.file_type().is_file())
        .unwrap_or(false)
    {
        return Some(root.to_path_buf());
    }
    let entries = std::fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() || !ft.is_dir() {
            continue;
        }
        if let Some(found) = find_dir_containing_bin(&entry.path(), bin_name) {
            return Some(found);
        }
    }
    None
}

fn move_dir_robust(src: &Path, dst: &Path) -> anyhow::Result<()> {
    if std::fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    copy_dir_recursive(src, dst)?;
    std::fs::remove_dir_all(src)?;
    Ok(())
}

fn move_dir_preserving_symlinks(src: &Path, dst: &Path) -> anyhow::Result<()> {
    if std::fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    copy_dir_recursive_preserving_symlinks(src, dst)?;
    std::fs::remove_dir_all(src)?;
    Ok(())
}

fn copy_dir_recursive_preserving_symlinks(src: &Path, dst: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        let p = entry.path();
        let target = dst.join(entry.file_name());
        if ft.is_symlink() {
            #[cfg(unix)]
            {
                let link_target = std::fs::read_link(&p)?;
                std::os::unix::fs::symlink(link_target, &target)?;
            }
        } else if ft.is_dir() {
            copy_dir_recursive_preserving_symlinks(&p, &target)?;
        } else if ft.is_file() {
            std::fs::copy(&p, &target)?;
            #[cfg(unix)]
            {
                let perms = std::fs::metadata(&p)?.permissions();
                let _ = std::fs::set_permissions(&target, perms);
            }
        }
    }
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            continue;
        }
        let p = entry.path();
        let target = dst.join(entry.file_name());
        if ft.is_dir() {
            copy_dir_recursive(&p, &target)?;
        } else if ft.is_file() {
            std::fs::copy(&p, &target)?;
            #[cfg(unix)]
            {
                let perms = std::fs::metadata(&p)?.permissions();
                let _ = std::fs::set_permissions(&target, perms);
            }
        }
    }
    Ok(())
}

fn probe_cmd_version(bin: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(bin).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

#[cfg(test)]
mod skill_mirror_tests {
    use super::claude_skills_mirror_dir_for;
    use std::path::PathBuf;

    #[test]
    fn the_claude_mirror_follows_its_three_rules() {
        let home = std::env::temp_dir().join(format!("pr-mirror-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        // No ~/.claude: no mirror.
        assert_eq!(claude_skills_mirror_dir_for(&home, None, None, None), None);
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        assert_eq!(
            claude_skills_mirror_dir_for(&home, None, Some("  "), None),
            Some(home.join(".claude").join("skills").join("playright"))
        );
        // A custom skills directory never writes into the real home…
        assert_eq!(claude_skills_mirror_dir_for(&home, None, Some("/custom/skills"), None), None);
        // …unless the mirror is named explicitly, which always wins (trailing slash trimmed).
        assert_eq!(
            claude_skills_mirror_dir_for(&home, Some("/elsewhere/claude/"), Some("/custom/skills"), None),
            Some(PathBuf::from("/elsewhere/claude"))
        );
        assert_eq!(claude_skills_mirror_dir_for(&home, Some("/"), None, None), Some(PathBuf::from("/")));
        let _ = std::fs::remove_dir(home.join(".claude"));
        let _ = std::fs::remove_dir(&home);
    }

    #[test]
    fn the_claude_mirror_follows_claude_config_dir() {
        let home = std::env::temp_dir().join(format!("pr-mirror-cfg-{}", std::process::id()));
        let config = home.join("claude-alt");
        let config_str = config.to_str().unwrap().to_string();
        // A config directory that does not exist: no mirror, even when ~/.claude would exist.
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        assert_eq!(claude_skills_mirror_dir_for(&home, None, None, Some(&config_str)), None);
        // It exists: the mirror goes there, not into ~/.claude.
        std::fs::create_dir_all(&config).unwrap();
        assert_eq!(
            claude_skills_mirror_dir_for(&home, None, None, Some(&config_str)),
            Some(config.join("skills").join("playright"))
        );
        // A blank value is ignored.
        assert_eq!(
            claude_skills_mirror_dir_for(&home, None, None, Some(" ")),
            Some(home.join(".claude").join("skills").join("playright"))
        );
        // A custom skills directory and an explicit mirror keep their precedence.
        assert_eq!(claude_skills_mirror_dir_for(&home, None, Some("/custom/skills"), Some(&config_str)), None);
        assert_eq!(
            claude_skills_mirror_dir_for(&home, Some("/elsewhere"), None, Some(&config_str)),
            Some(PathBuf::from("/elsewhere"))
        );
        let _ = std::fs::remove_dir(&config);
        let _ = std::fs::remove_dir(home.join(".claude"));
        let _ = std::fs::remove_dir(&home);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pinned_build_must_match_its_pinned_hash() {
        let pinned = pinned_chrome_headless_shell_sha256("mac-arm64").unwrap();
        // The real CfT manifest has no checksum: the pinned one is required.
        assert_eq!(
            expected_archive_sha256(ChromiumChannel::Pinned, false, "mac-arm64", None).unwrap(),
            Some(pinned.to_string())
        );
        // A manifest that disagrees with the pinned hash is refused.
        assert!(expected_archive_sha256(ChromiumChannel::Pinned, false, "mac-arm64", Some("00")).is_err());
        assert!(expected_archive_sha256(ChromiumChannel::Pinned, false, "plan9", None).is_err());
        // A local mock states the hash of its own bytes, and must.
        assert_eq!(
            expected_archive_sha256(ChromiumChannel::Pinned, true, "mac-arm64", Some("ab")).unwrap(),
            Some("ab".to_string())
        );
        assert!(expected_archive_sha256(ChromiumChannel::Pinned, true, "mac-arm64", None).is_err());
        assert!(expected_archive_sha256(ChromiumChannel::LatestStable, true, "mac-arm64", None).is_err());
        // `--latest` is not pinned.
        assert_eq!(
            expected_archive_sha256(ChromiumChannel::LatestStable, false, "mac-arm64", None).unwrap(),
            None
        );
    }

    #[test]
    fn parse_ldd_missing_libs_extracts_and_deduplicates_missing_entries() {
        let sample = "\
\tlinux-vdso.so.1 (0x00007fff12345000)\n\
\tlibWPEWebKit-2.0.so.1 => /opt/webkit/sys/lib/libWPEWebKit-2.0.so.1 (0x00007f000000)\n\
\tlibgstreamer-gl-1.0.so.0 => not found\n\
\tlibmanette-0.2.so.0 => not found\n\
\tlibgstreamer-gl-1.0.so.0 => not found\n\
\tlibc.so.6 => /lib/x86_64-linux-gnu/libc.so.6 (0x00007f000100)\n";
        assert_eq!(
            parse_ldd_missing_libs(sample),
            vec![
                "libgstreamer-gl-1.0.so.0".to_string(),
                "libmanette-0.2.so.0".to_string(),
            ]
        );
        assert!(parse_ldd_missing_libs("\tlibc.so.6 => /lib/libc.so.6 (0x0)\n").is_empty());
    }

    #[test]
    fn expected_webkit_sha256_enforces_pin_and_local_override_rules() {
        let fake_sha = "a".repeat(64);
        // Local HTTP test mirror accepts a valid 64-hex override.
        assert_eq!(
            expected_webkit_archive_sha256("ubuntu24.04-x64", true, Some(&fake_sha)).unwrap(),
            fake_sha
        );
        // Local HTTP mirror rejects malformed override.
        assert!(expected_webkit_archive_sha256("ubuntu24.04-x64", true, Some("not-hex")).is_err());
        // Unknown platform fails on HTTPS even if an override string is passed.
        assert!(expected_webkit_archive_sha256("plan9-x64", false, Some(&fake_sha)).is_err());
    }

    #[test]
    fn active_webkit_marker_never_touches_chromium_active_marker() {
        let root = std::env::temp_dir().join(format!("pr-wk-active-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let chromium_marker = root.join(ACTIVE_MANAGED_BROWSER_FILE);
        std::fs::write(&chromium_marker, "chrome-headless-shell-160.0.8195.19\n").unwrap();

        let wk_dir = root.join("webkit-2215");
        set_active_webkit_browser(&root, &wk_dir).unwrap();

        assert_eq!(
            std::fs::read_to_string(&chromium_marker).unwrap(),
            "chrome-headless-shell-160.0.8195.19\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join(ACTIVE_WEBKIT_BROWSER_FILE)).unwrap(),
            "webkit-2215\n"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn extract_webkit_zip_preserves_exec_and_internal_symlinks_and_blocks_escapes() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("pr-wk-zip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let good_zip = root.join("good.zip");
        let evil_slip = root.join("slip.zip");
        let evil_symlink = root.join("evil-sym.zip");
        let make_zips = r#"import sys, zipfile
good, slip, esym = sys.argv[1], sys.argv[2], sys.argv[3]
with zipfile.ZipFile(good, 'w') as zf:
    zi = zipfile.ZipInfo('pw_run.sh')
    zi.external_attr = (0o100755 << 16)
    zf.writestr(zi, '#!/bin/sh\necho ok\n')
    lib = zipfile.ZipInfo('minibrowser-wpe/sys/lib/libdemo.so.1.0')
    lib.external_attr = (0o100644 << 16)
    zf.writestr(lib, b'ELF')
    sym = zipfile.ZipInfo('minibrowser-wpe/sys/lib/libdemo.so.1')
    sym.external_attr = (0o120777 << 16)
    zf.writestr(sym, 'libdemo.so.1.0')
with zipfile.ZipFile(slip, 'w') as zf:
    zf.writestr('../escape.txt', 'nope')
with zipfile.ZipFile(esym, 'w') as zf:
    sym = zipfile.ZipInfo('minibrowser-wpe/escape')
    sym.external_attr = (0o120777 << 16)
    zf.writestr(sym, '../../../etc/passwd')
"#;
        let status = Command::new("python3")
            .args([
                "-I",
                "-c",
                make_zips,
                good_zip.to_str().unwrap(),
                evil_slip.to_str().unwrap(),
                evil_symlink.to_str().unwrap(),
            ])
            .status()
            .expect("python3 available for zip test");
        assert!(status.success());

        let good_out = root.join("out-good");
        extract_webkit_zip(&good_zip, &good_out).expect("valid webkit zip extracts");
        let pw_run = good_out.join("pw_run.sh");
        assert!(pw_run.is_file());
        assert_ne!(std::fs::metadata(&pw_run).unwrap().permissions().mode() & 0o111, 0);
        let link = good_out.join("minibrowser-wpe/sys/lib/libdemo.so.1");
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(
            std::fs::read_link(&link).unwrap(),
            PathBuf::from("libdemo.so.1.0")
        );

        let slip_out = root.join("out-slip");
        assert!(extract_webkit_zip(&evil_slip, &slip_out).is_err());

        let esym_out = root.join("out-esym");
        assert!(extract_webkit_zip(&evil_symlink, &esym_out).is_err());

        let huge_symlink = root.join("huge-sym.zip");
        let make_huge_sym = r#"import sys, zipfile
with zipfile.ZipFile(sys.argv[1], 'w') as zf:
    sym = zipfile.ZipInfo('minibrowser-wpe/huge')
    sym.external_attr = (0o120777 << 16)
    zf.writestr(sym, 'a' * 5000)
"#;
        let status = Command::new("python3")
            .args(["-I", "-c", make_huge_sym, huge_symlink.to_str().unwrap()])
            .status()
            .expect("python3 available for huge symlink zip test");
        assert!(status.success());
        assert!(extract_webkit_zip(&huge_symlink, &root.join("out-huge-sym")).is_err());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn unzip_fallback_helpers_enforce_size_and_reject_symlinks_and_setuid() {
        assert_eq!(
            parse_unzip_totals_uncompressed_bytes(
                "5 files, 28 bytes uncompressed, 28 bytes compressed:  0.0%\n"
            )
            .unwrap(),
            28
        );
        assert_eq!(
            parse_unzip_totals_uncompressed_bytes(
                "1 file, 1 byte uncompressed, 1 byte compressed:  0.0%\n"
            )
            .unwrap(),
            1
        );
        assert!(parse_unzip_totals_uncompressed_bytes("Empty zipfile.\n").is_err());
        assert!(parse_unzip_totals_uncompressed_bytes("garbage\n").is_err());

        let safe_listing = "\
Archive:  /tmp/safe.zip\n\
Zip file size: 200 bytes, number of entries: 2\n\
-rwxr-xr-x  2.0 unx       18 b- stor 80-Jan-01 00:00 pw_run.sh\n\
drwxr-xr-x  2.0 unx        0 b- stor 80-Jan-01 00:00 sub/\n\
?rw-------  2.0 unx        2 b- stor 80-Jan-01 00:00 sub/plain.txt\n\
3 files, 20 bytes uncompressed, 20 bytes compressed:  0.0%\n";
        assert!(validate_unzip_verbose_listing(safe_listing).is_ok());

        let symlink_listing = "\
Archive:  /tmp/sym.zip\n\
Zip file size: 200 bytes, number of entries: 1\n\
lrwxrwxrwx  2.0 unx        8 b- stor 80-Jan-01 00:00 sub/lib.so\n\
1 file, 8 bytes uncompressed, 8 bytes compressed:  0.0%\n";
        let err = validate_unzip_verbose_listing(symlink_listing)
            .unwrap_err()
            .to_string();
        assert!(err.contains("symlink"));
        assert!(err.contains("python3"));

        let suid_listing = "\
Archive:  /tmp/suid.zip\n\
Zip file size: 200 bytes, number of entries: 1\n\
-rwsr-xr-x  2.0 unx        1 b- stor 80-Jan-01 00:00 sub/suid\n\
1 file, 1 byte uncompressed, 1 byte compressed:  0.0%\n";
        assert!(validate_unzip_verbose_listing(suid_listing).is_err());

        let sgid_listing = "\
Archive:  /tmp/sgid.zip\n\
Zip file size: 200 bytes, number of entries: 1\n\
-rwxr-Sr-x  2.0 unx        1 b- stor 80-Jan-01 00:00 sub/sgid\n\
1 file, 1 byte uncompressed, 1 byte compressed:  0.0%\n";
        assert!(validate_unzip_verbose_listing(sgid_listing).is_err());

        let fifo_listing = "\
Archive:  /tmp/fifo.zip\n\
Zip file size: 200 bytes, number of entries: 1\n\
prw-r--r--  2.0 unx        0 b- stor 80-Jan-01 00:00 sub/pipe\n\
1 file, 0 bytes uncompressed, 0 bytes compressed:  0.0%\n";
        assert!(validate_unzip_verbose_listing(fifo_listing).is_err());

        assert!(validate_unzip_verbose_listing("").is_err());
    }

    #[test]
    fn format_linux_webkit_apt_command_preserves_noninteractive_and_libsoup() {
        let cmd = format_linux_webkit_apt_command("ubuntu24.04-x64").unwrap();
        assert!(cmd.contains("sudo env DEBIAN_FRONTEND=noninteractive apt-get update"));
        assert!(cmd.contains("sudo env DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends"));
        assert!(cmd.contains("libsoup-3.0-0"));
    }

    #[cfg(unix)]
    #[test]
    fn verified_managed_webkit_install_gates_ldd_on_marker_and_location() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("pr-wk-ldd-gate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let browsers = root.join("browsers");
        let managed = browsers.join("webkit-2420");
        std::fs::create_dir_all(&managed).unwrap();
        std::fs::set_permissions(&browsers, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&managed, std::fs::Permissions::from_mode(0o700)).unwrap();

        // Missing .verified-sha256 marker -> rejected.
        assert!(!has_verified_sha256_marker(&managed));
        assert!(!is_verified_managed_webkit_install(&root, &managed));

        // Valid .verified-sha256 marker inside managed browsers dir -> accepted.
        let sha = "a".repeat(64);
        std::fs::write(managed.join(VERIFIED_SHA256_FILE), format!("{sha}\n")).unwrap();
        assert!(has_verified_sha256_marker(&managed));
        assert!(is_verified_managed_webkit_install(&root, &managed));

        // Arbitrary unverified custom directory outside browsers/ -> rejected even with marker.
        let custom = root.join("custom").join("webkit-2420");
        std::fs::create_dir_all(&custom).unwrap();
        std::fs::set_permissions(custom.parent().unwrap(), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        std::fs::set_permissions(&custom, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(custom.join(VERIFIED_SHA256_FILE), format!("{sha}\n")).unwrap();
        assert!(!is_verified_managed_webkit_install(&root, &custom));

        let _ = std::fs::remove_dir_all(&root);
    }
}
