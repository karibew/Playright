use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use playright_engine::EngineError;
use playright_protocol::ErrorCode;
use serde::{Deserialize, Serialize};

#[cfg(target_os = "macos")]
use std::time::Duration;

#[cfg(target_os = "macos")]
const SIMCTL_LIST_TIMEOUT: Duration = Duration::from_secs(15);
#[cfg(target_os = "macos")]
const SIMCTL_ACTION_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(target_os = "macos")]
const SIMCTL_DEFAULT_BOOT_TIMEOUT_SECS: u64 = 120;

/// Metadata for an available iOS Simulator device reported by `xcrun simctl list devices available --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IosSimulatorDevice {
    pub udid: String,
    pub name: String,
    pub state: String,
    pub runtime: String,
    pub runtime_id: String,
    pub is_available: bool,
}

impl IosSimulatorDevice {
    pub fn is_booted(&self) -> bool {
        self.state.eq_ignore_ascii_case("booted")
    }

    pub fn is_iphone(&self) -> bool {
        self.name.to_ascii_lowercase().contains("iphone")
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn unsupported_on_non_macos() -> EngineError {
    EngineError::coded(
        ErrorCode::UnsupportedByEngine,
        "ios-safari requires macOS with Xcode iOS Simulator",
        false,
    )
}

/// Validates a simulator UDID or device name before passing it to `xcrun simctl`.
/// Rejects empty values, leading `-` (CLI flag injection), NUL bytes, and control characters.
pub fn validate_simulator_target(udid_or_name: &str) -> Result<&str, EngineError> {
    let trimmed = udid_or_name.trim();
    if trimmed.is_empty() {
        return Err(EngineError::coded(
            ErrorCode::InvalidRequest,
            "iOS Simulator UDID or device name cannot be empty",
            false,
        ));
    }
    if trimmed.starts_with('-') {
        return Err(EngineError::coded(
            ErrorCode::InvalidRequest,
            format!("invalid iOS Simulator target '{trimmed}': cannot start with '-'"),
            false,
        ));
    }
    if trimmed.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f) {
        return Err(EngineError::coded(
            ErrorCode::InvalidRequest,
            "invalid iOS Simulator target: contains NUL or control characters",
            false,
        ));
    }
    Ok(trimmed)
}

/// Validates a URL for `xcrun simctl openurl`, allowing `http://` and `https://` schemes only.
pub fn validate_simulator_url(url: &str) -> Result<&str, EngineError> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err(EngineError::coded(
            ErrorCode::InvalidRequest,
            "URL for iOS Simulator cannot be empty",
            false,
        ));
    }
    if trimmed.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f) {
        return Err(EngineError::coded(
            ErrorCode::InvalidRequest,
            "invalid URL for iOS Simulator: contains NUL or control characters",
            false,
        ));
    }
    let lower = trimmed.to_ascii_lowercase();
    let rest = if let Some(r) = lower.strip_prefix("http://") {
        r
    } else if let Some(r) = lower.strip_prefix("https://") {
        r
    } else {
        return Err(EngineError::coded(
            ErrorCode::InvalidRequest,
            format!(
                "invalid URL '{trimmed}' for iOS Simulator: only http:// and https:// URLs are allowed"
            ),
            false,
        ));
    };
    let host_part = rest.split(['/', '?', '#']).next().unwrap_or("");
    if host_part.is_empty() {
        return Err(EngineError::coded(
            ErrorCode::InvalidRequest,
            format!("invalid URL '{trimmed}' for iOS Simulator: missing host"),
            false,
        ));
    }
    Ok(trimmed)
}

/// Validates a screenshot output path before passing it to `xcrun simctl io`.
pub fn validate_screenshot_path(out_path: &Path) -> Result<(), EngineError> {
    let raw = out_path.to_str().ok_or_else(|| {
        EngineError::coded(
            ErrorCode::InvalidRequest,
            "screenshot output path must be valid UTF-8",
            false,
        )
    })?;
    if raw.trim().is_empty() {
        return Err(EngineError::coded(
            ErrorCode::InvalidRequest,
            "screenshot output path cannot be empty",
            false,
        ));
    }
    if raw.starts_with('-') {
        return Err(EngineError::coded(
            ErrorCode::InvalidRequest,
            format!("invalid screenshot output path '{raw}': cannot start with '-'"),
            false,
        ));
    }
    if raw.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r') {
        return Err(EngineError::coded(
            ErrorCode::InvalidRequest,
            "invalid screenshot output path: contains NUL or newline characters",
            false,
        ));
    }
    Ok(())
}

/// Formats a CoreSimulator runtime identifier like `com.apple.CoreSimulator.SimRuntime.iOS-18-2`
/// into a human-readable label like `"iOS 18.2"`.
pub fn format_runtime_label(runtime_id: &str) -> String {
    let suffix = runtime_id
        .rsplit('.')
        .next()
        .unwrap_or(runtime_id);
    if let Some(version_raw) = suffix.strip_prefix("iOS-") {
        let version = version_raw.replace('-', ".");
        return format!("iOS {version}");
    }
    suffix.replace('-', " ")
}

fn parse_ios_runtime_version(runtime_id: &str) -> Vec<u32> {
    let suffix = runtime_id.rsplit('.').next().unwrap_or("");
    let Some(version_raw) = suffix.strip_prefix("iOS-") else {
        return Vec::new();
    };
    version_raw
        .split('-')
        .filter_map(|part| part.parse::<u32>().ok())
        .collect()
}

fn is_ios_runtime(runtime_id: &str) -> bool {
    let suffix = runtime_id.rsplit('.').next().unwrap_or(runtime_id);
    suffix.starts_with("iOS-")
}

#[derive(Deserialize)]
struct SimctlDeviceListRaw {
    #[serde(default)]
    devices: BTreeMap<String, Vec<SimctlDeviceRaw>>,
}

#[derive(Deserialize)]
struct SimctlDeviceRaw {
    udid: String,
    name: String,
    state: String,
    #[serde(rename = "isAvailable", default = "default_true")]
    is_available: bool,
}

fn default_true() -> bool {
    true
}

/// Parses the JSON output of `xcrun simctl list devices available --json`.
/// Filters to available iOS runtimes and sorts with booted devices first, then newest iOS runtime,
/// iPhones before iPads, and name/UDID ascending.
pub fn parse_simctl_devices_json(raw_json: &str) -> Result<Vec<IosSimulatorDevice>, EngineError> {
    let parsed: SimctlDeviceListRaw = serde_json::from_str(raw_json).map_err(|e| {
        EngineError::coded(
            ErrorCode::EngineUnavailable,
            format!("failed to parse `xcrun simctl list devices --json` output: {e}"),
            false,
        )
    })?;

    let mut out = Vec::new();
    for (runtime_id, list) in parsed.devices {
        if !is_ios_runtime(&runtime_id) {
            continue;
        }
        let runtime = format_runtime_label(&runtime_id);
        for dev in list {
            if !dev.is_available {
                continue;
            }
            out.push(IosSimulatorDevice {
                udid: dev.udid,
                name: dev.name,
                state: dev.state,
                runtime: runtime.clone(),
                runtime_id: runtime_id.clone(),
                is_available: dev.is_available,
            });
        }
    }

    out.sort_by(|a, b| {
        b.is_booted()
            .cmp(&a.is_booted())
            .then_with(|| {
                parse_ios_runtime_version(&b.runtime_id)
                    .cmp(&parse_ios_runtime_version(&a.runtime_id))
            })
            .then_with(|| b.is_iphone().cmp(&a.is_iphone()))
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.udid.cmp(&b.udid))
    });

    Ok(out)
}

/// Selects a target iOS Simulator from `devices` (assumed sorted via [`parse_simctl_devices_json`]).
/// If `preferred_udid_or_name` is `Some`, matches by exact UDID (case-insensitive) then exact name
/// (case-insensitive). Otherwise picks the first booted iPhone, first booted iOS device, first
/// available iPhone, or first available iOS device.
pub fn select_simulator<'a>(
    devices: &'a [IosSimulatorDevice],
    preferred_udid_or_name: Option<&str>,
) -> Result<&'a IosSimulatorDevice, EngineError> {
    if let Some(raw_target) = preferred_udid_or_name {
        let target = validate_simulator_target(raw_target)?;
        if let Some(found) = devices
            .iter()
            .find(|d| d.udid.eq_ignore_ascii_case(target))
        {
            return Ok(found);
        }
        if let Some(found) = devices
            .iter()
            .find(|d| d.name.eq_ignore_ascii_case(target))
        {
            return Ok(found);
        }
        return Err(EngineError::coded(
            ErrorCode::EngineUnavailable,
            format!(
                "iOS Simulator '{target}' not found. Run `playright ios list` to see available simulators."
            ),
            false,
        ));
    }

    if let Some(found) = devices.iter().find(|d| d.is_booted() && d.is_iphone()) {
        return Ok(found);
    }
    if let Some(found) = devices.iter().find(|d| d.is_booted()) {
        return Ok(found);
    }
    if let Some(found) = devices.iter().find(|d| d.is_iphone()) {
        return Ok(found);
    }
    devices.first().ok_or_else(|| {
        EngineError::coded(
            ErrorCode::EngineUnavailable,
            "no available iOS Simulator devices found. Install Xcode and an iOS Simulator runtime \
             (e.g. `xcodebuild -downloadPlatform iOS` or Xcode -> Settings -> Platforms).",
            false,
        )
    })
}

#[cfg(target_os = "macos")]
fn boot_timeout() -> Duration {
    let secs = std::env::var("PLAYRIGHT_IOS_BOOT_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(SIMCTL_DEFAULT_BOOT_TIMEOUT_SECS);
    Duration::from_secs(secs)
}

#[cfg(target_os = "macos")]
async fn run_simctl(args: &[&str], timeout: Duration) -> Result<std::process::Output, EngineError> {
    let mut cmd = tokio::process::Command::new("xcrun");
    cmd.arg("simctl");
    cmd.args(args);
    cmd.stdin(std::process::Stdio::null());
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    cmd.kill_on_drop(true);

    let child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            EngineError::coded(
                ErrorCode::EngineUnavailable,
                "xcrun not found; install Xcode and Xcode Command Line Tools (`xcode-select --install`)",
                false,
            )
        } else {
            EngineError::coded(
                ErrorCode::EngineUnavailable,
                format!("failed to spawn `xcrun simctl`: {e}"),
                false,
            )
        }
    })?;

    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(e)) => Err(EngineError::coded(
            ErrorCode::EngineUnavailable,
            format!("`xcrun simctl` failed to complete: {e}"),
            false,
        )),
        Err(_) => Err(EngineError::coded(
            ErrorCode::NavigationTimeout,
            format!(
                "`xcrun simctl {}` timed out after {}s",
                args.first().copied().unwrap_or(""),
                timeout.as_secs()
            ),
            true,
        )),
    }
}

#[cfg(target_os = "macos")]
fn simctl_error_message(action: &str, output: &std::process::Output) -> EngineError {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let detail = if !stderr.is_empty() { stderr } else { stdout };
    if detail.contains("unable to find utility \"simctl\"")
        || detail.contains("active developer directory")
    {
        return EngineError::coded(
            ErrorCode::EngineUnavailable,
            format!(
                "Xcode iOS Simulator (`simctl`) is not configured: {detail}. \
                 Install Xcode and run `sudo xcode-select -s /Applications/Xcode.app/Contents/Developer`."
            ),
            false,
        );
    }
    EngineError::coded(
        ErrorCode::EngineUnavailable,
        format!("`xcrun simctl {action}` failed (exit {:?}): {detail}", output.status.code()),
        false,
    )
}

/// Lists all available iOS Simulator devices via `xcrun simctl list devices available --json`.
pub async fn list_ios_simulators() -> Result<Vec<IosSimulatorDevice>, EngineError> {
    #[cfg(not(target_os = "macos"))]
    {
        Err(unsupported_on_non_macos())
    }
    #[cfg(target_os = "macos")]
    {
        let output = run_simctl(
            &["list", "devices", "available", "--json"],
            SIMCTL_LIST_TIMEOUT,
        )
        .await?;
        if !output.status.success() {
            return Err(simctl_error_message("list devices available --json", &output));
        }
        let raw = String::from_utf8_lossy(&output.stdout);
        parse_simctl_devices_json(&raw)
    }
}

/// Boots the specified iOS Simulator (by UDID or device name) and waits for `simctl bootstatus -b`.
pub async fn boot_simulator(udid_or_name: &str) -> Result<IosSimulatorDevice, EngineError> {
    let target = validate_simulator_target(udid_or_name)?;
    #[cfg(not(target_os = "macos"))]
    {
        let _ = target;
        Err(unsupported_on_non_macos())
    }
    #[cfg(target_os = "macos")]
    {
        let devices = list_ios_simulators().await?;
        let mut device = select_simulator(&devices, Some(target))?.clone();
        if device.is_booted() {
            return Ok(device);
        }

        let boot_out = run_simctl(&["boot", &device.udid], SIMCTL_ACTION_TIMEOUT).await?;
        if !boot_out.status.success() {
            let stderr = String::from_utf8_lossy(&boot_out.stderr);
            // Exit code 149 or "current state: Booted" means another caller booted it concurrently.
            let already_booted = boot_out.status.code() == Some(149)
                || stderr.contains("current state: Booted");
            if !already_booted {
                return Err(simctl_error_message("boot", &boot_out));
            }
        }

        let status_out = run_simctl(&["bootstatus", &device.udid, "-b"], boot_timeout()).await?;
        if !status_out.status.success() {
            return Err(simctl_error_message("bootstatus", &status_out));
        }

        device.state = "Booted".to_string();
        Ok(device)
    }
}

/// Shuts down the specified iOS Simulator (by UDID or device name).
pub async fn shutdown_simulator(udid_or_name: &str) -> Result<IosSimulatorDevice, EngineError> {
    let target = validate_simulator_target(udid_or_name)?;
    #[cfg(not(target_os = "macos"))]
    {
        let _ = target;
        Err(unsupported_on_non_macos())
    }
    #[cfg(target_os = "macos")]
    {
        let devices = list_ios_simulators().await?;
        let mut device = select_simulator(&devices, Some(target))?.clone();
        if device.state.eq_ignore_ascii_case("shutdown") {
            return Ok(device);
        }

        let out = run_simctl(&["shutdown", &device.udid], SIMCTL_ACTION_TIMEOUT).await?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let already_shutdown = out.status.code() == Some(149)
                || stderr.contains("current state: Shutdown");
            if !already_shutdown {
                return Err(simctl_error_message("shutdown", &out));
            }
        }

        device.state = "Shutdown".to_string();
        Ok(device)
    }
}

/// Opens an `http://` or `https://` URL in Mobile Safari on the target iOS Simulator.
pub async fn open_url_in_simulator(udid: &str, url: &str) -> Result<(), EngineError> {
    let valid_udid = validate_simulator_target(udid)?;
    let valid_url = validate_simulator_url(url)?;
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (valid_udid, valid_url);
        Err(unsupported_on_non_macos())
    }
    #[cfg(target_os = "macos")]
    {
        let out = run_simctl(&["openurl", valid_udid, valid_url], SIMCTL_ACTION_TIMEOUT).await?;
        if !out.status.success() {
            return Err(simctl_error_message("openurl", &out));
        }
        Ok(())
    }
}

/// Captures a PNG screenshot of the booted iOS Simulator screen via `xcrun simctl io`.
pub async fn screenshot_simulator(udid: &str, out_path: &Path) -> Result<PathBuf, EngineError> {
    let valid_udid = validate_simulator_target(udid)?;
    validate_screenshot_path(out_path)?;
    #[cfg(not(target_os = "macos"))]
    {
        let _ = valid_udid;
        Err(unsupported_on_non_macos())
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(parent) = out_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    EngineError::Internal(format!(
                        "failed to create parent directory for simulator screenshot: {e}"
                    ))
                })?;
            }
        }
        let path_str = out_path.to_str().ok_or_else(|| {
            EngineError::coded(
                ErrorCode::InvalidRequest,
                "screenshot output path must be valid UTF-8",
                false,
            )
        })?;
        let out = run_simctl(
            &["io", valid_udid, "screenshot", "--type=png", path_str],
            SIMCTL_ACTION_TIMEOUT,
        )
        .await?;
        if !out.status.success() {
            return Err(simctl_error_message("io screenshot", &out));
        }
        Ok(out_path.to_path_buf())
    }
}

/// Captures a Simulator screenshot as raw PNG bytes using a temporary file inside `runtime_dir`.
#[cfg(target_os = "macos")]
pub(crate) async fn screenshot_simulator_bytes(
    udid: &str,
    runtime_dir: &Path,
) -> Result<Vec<u8>, EngineError> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(1);

    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = runtime_dir.join(format!(
        ".playright-ios-sim-{}-{seq}.png",
        std::process::id()
    ));
    let capture_res = screenshot_simulator(udid, &tmp_path).await;
    if let Err(err) = capture_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    let bytes = std::fs::read(&tmp_path).map_err(|e| {
        EngineError::Internal(format!("failed to read simulator screenshot bytes: {e}"))
    });
    let _ = std::fs::remove_file(&tmp_path);
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_SIMCTL_JSON: &str = r#"{
      "devices": {
        "com.apple.CoreSimulator.SimRuntime.tvOS-18-2": [
          {
            "udid": "TV-0001",
            "name": "Apple TV 4K",
            "state": "Booted",
            "isAvailable": true
          }
        ],
        "com.apple.CoreSimulator.SimRuntime.iOS-17-5": [
          {
            "udid": "IOS17-IPHONE15",
            "name": "iPhone 15",
            "state": "Shutdown",
            "isAvailable": true
          },
          {
            "udid": "IOS17-UNAVAIL",
            "name": "iPhone 14",
            "state": "Shutdown",
            "isAvailable": false
          }
        ],
        "com.apple.CoreSimulator.SimRuntime.iOS-18-2": [
          {
            "udid": "IOS18-IPAD",
            "name": "iPad Pro 13-inch (M4)",
            "state": "Shutdown",
            "isAvailable": true
          },
          {
            "udid": "IOS18-IPHONE16",
            "name": "iPhone 16 Pro",
            "state": "Shutdown",
            "isAvailable": true
          },
          {
            "udid": "IOS18-BOOTED",
            "name": "iPhone 15 Pro",
            "state": "Booted",
            "isAvailable": true
          }
        ]
      }
    }"#;

    #[test]
    fn parses_filters_and_sorts_simctl_devices() {
        let devices = parse_simctl_devices_json(SAMPLE_SIMCTL_JSON).expect("valid JSON");
        // Excludes tvOS and unavailable iOS devices.
        assert_eq!(devices.len(), 4);
        // Booted device always comes first.
        assert_eq!(devices[0].udid, "IOS18-BOOTED");
        assert_eq!(devices[0].runtime, "iOS 18.2");
        assert!(devices[0].is_booted());
        // Next: newer iOS 18.2 iPhone before iOS 18.2 iPad.
        assert_eq!(devices[1].udid, "IOS18-IPHONE16");
        assert_eq!(devices[2].udid, "IOS18-IPAD");
        // Finally: older iOS 17.5 iPhone.
        assert_eq!(devices[3].udid, "IOS17-IPHONE15");
        assert_eq!(devices[3].runtime, "iOS 17.5");
    }

    #[test]
    fn selects_booted_or_explicit_simulator() {
        let devices = parse_simctl_devices_json(SAMPLE_SIMCTL_JSON).expect("valid JSON");

        // Default prefers booted iPhone.
        let default_pick = select_simulator(&devices, None).expect("default pick");
        assert_eq!(default_pick.udid, "IOS18-BOOTED");

        // Explicit UDID match (case-insensitive).
        let by_udid = select_simulator(&devices, Some("ios18-ipad")).expect("udid pick");
        assert_eq!(by_udid.name, "iPad Pro 13-inch (M4)");

        // Explicit name match (case-insensitive).
        let by_name = select_simulator(&devices, Some("iphone 16 pro")).expect("name pick");
        assert_eq!(by_name.udid, "IOS18-IPHONE16");

        // Unknown target returns EngineUnavailable.
        let err = select_simulator(&devices, Some("iPhone 99")).unwrap_err();
        assert_eq!(err.code(), ErrorCode::EngineUnavailable);

        // Empty list returns actionable error.
        let empty_err = select_simulator(&[], None).unwrap_err();
        assert_eq!(empty_err.code(), ErrorCode::EngineUnavailable);
        assert!(empty_err.to_string().contains("Xcode"));
    }

    #[test]
    fn validates_simulator_targets_against_injection() {
        assert_eq!(
            validate_simulator_target("12345678-ABCD-1234-ABCD-1234567890AB").unwrap(),
            "12345678-ABCD-1234-ABCD-1234567890AB"
        );
        assert_eq!(validate_simulator_target("iPhone 15").unwrap(), "iPhone 15");

        for bad in ["", "   ", "-rf", "--all", "iPhone\015", "iPhone\n15"] {
            let err = validate_simulator_target(bad).unwrap_err();
            assert_eq!(err.code(), ErrorCode::InvalidRequest, "expected reject for {bad:?}");
        }
    }

    #[test]
    fn validates_simulator_urls_strictly_http_or_https() {
        assert_eq!(
            validate_simulator_url("https://example.com/path?q=1").unwrap(),
            "https://example.com/path?q=1"
        );
        assert_eq!(
            validate_simulator_url("http://127.0.0.1:3000").unwrap(),
            "http://127.0.0.1:3000"
        );

        for bad in [
            "",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,hi",
            "tel:+15551234567",
            "-https://example.com",
            "http://",
            "https:///no-host",
            "https://example.com/\0bad",
        ] {
            let err = validate_simulator_url(bad).unwrap_err();
            assert_eq!(err.code(), ErrorCode::InvalidRequest, "expected reject for {bad:?}");
        }
    }

    #[test]
    fn validates_screenshot_paths() {
        assert!(validate_screenshot_path(Path::new("/tmp/sim.png")).is_ok());
        assert!(validate_screenshot_path(Path::new("sim.png")).is_ok());
        assert_eq!(
            validate_screenshot_path(Path::new("")).unwrap_err().code(),
            ErrorCode::InvalidRequest
        );
        assert_eq!(
            validate_screenshot_path(Path::new("--type=jpeg")).unwrap_err().code(),
            ErrorCode::InvalidRequest
        );
    }

    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn non_macos_returns_unsupported_by_engine() {
        let err = list_ios_simulators().await.unwrap_err();
        assert_eq!(err.code(), ErrorCode::UnsupportedByEngine);
        assert!(err.to_string().contains("macOS"));

        let err = boot_simulator("iPhone 15").await.unwrap_err();
        assert_eq!(err.code(), ErrorCode::UnsupportedByEngine);
    }
}
