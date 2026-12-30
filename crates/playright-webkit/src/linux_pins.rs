//! Pinned Linux Playwright WebKit build metadata, platform detection, CDN URLs,
//! SHA-256 verification pins, binary discovery, and required apt system packages.
//!
//! Compiled on all platforms so CLI setup/doctor and pin-update scripts share one
//! authoritative source of truth.

use std::path::{Path, PathBuf};

/// Playwright patched WebKit revision pinned by this PlayRight release.
pub const PINNED_WEBKIT_REVISION: &str = "2420";

/// Upstream WebKit browser version corresponding to [`PINNED_WEBKIT_REVISION`].
pub const PINNED_WEBKIT_BROWSER_VERSION: &str = "27.2";

/// Revision that [`PINNED_WEBKIT_SHA256`] was computed for (checked against
/// [`PINNED_WEBKIT_REVISION`] in unit tests and `scripts/webkit-pins.py --check`).
pub const PINNED_WEBKIT_SHA256_REVISION: &str = "2420";

/// Pinned SHA-256 digests of the official Playwright Linux WebKit zip archives.
/// Run `scripts/webkit-pins.py --update <rev>` to refresh these hashes.
pub const PINNED_WEBKIT_SHA256: &[(&str, &str)] = &[
    (
        "ubuntu24.04-x64",
        "1cfaf23d835422842108240a98ce0bc12fe035928f0da8aeb53ce35deb1cfe57",
    ),
    (
        "ubuntu24.04-arm64",
        "c3e08a899e3679dc5450f1860874e8bc2d32c9078d6b99eaae780d11878e2e6d",
    ),
    (
        "ubuntu22.04-x64",
        "f96d310c977f028d5fe0c28f2565d19c85972998592852bb7fc8d0b689970b92",
    ),
    (
        "ubuntu22.04-arm64",
        "cae6426010c28e54f4580704f3ea18afd2d554844690728c717a1e3005e5f56d",
    ),
    (
        "debian12-x64",
        "81e1b5ad84ec4ec1110278ad9e92ce45f2cf49c47ee4e1f090058120a263f672",
    ),
    (
        "debian12-arm64",
        "bef0003b94f15597868303c18cb793a96a02926bc7bb3e8944c28c63ad8ccdb8",
    ),
    (
        "debian13-x64",
        "3491e7661fe00f111748e3ece3fa93e18e70bc35dc6b65d04239405ff88a1433",
    ),
    (
        "debian13-arm64",
        "11652f253d88771a2d25e1e2fcfbaa0379eb00e53452b27575eb48cc8bb5ce03",
    ),
];

/// Marker file under `<browsers_dir>` recording the active managed WebKit directory name
/// (e.g. `webkit-2420`).
pub const ACTIVE_MANAGED_WEBKIT_FILE: &str = ".active-webkit";

/// Directory name prefix under `<browsers_dir>` for managed Linux WebKit builds.
pub const MANAGED_WEBKIT_DIR_PREFIX: &str = "webkit-";

/// Entrypoint script inside each extracted Playwright Linux WebKit directory.
pub const MANAGED_WEBKIT_BIN: &str = "pw_run.sh";

/// Playwright CDN mirrors in upstream fallback order.
const PLAYWRIGHT_CDN_BASES: &[&str] = &[
    "https://cdn.playwright.dev/dbazure/download/playwright",
    "https://playwright.download.prss.microsoft.com/dbazure/download/playwright",
    "https://cdn.playwright.dev",
];

/// Returns the managed WebKit directory `<browsers_dir>/webkit-<revision>`.
pub fn managed_webkit_dir(browsers_dir: &Path, revision: &str) -> PathBuf {
    browsers_dir.join(format!("{MANAGED_WEBKIT_DIR_PREFIX}{revision}"))
}

/// Detects the Linux WebKit platform key (e.g. `"ubuntu24.04-x64"`, `"debian12-arm64"`).
///
/// Honors `PLAYRIGHT_WEBKIT_PLATFORM` when set and non-empty; otherwise parses
/// `/etc/os-release` combined with `std::env::consts::ARCH`.
pub fn detect_linux_webkit_platform() -> Option<String> {
    if let Ok(override_plat) = std::env::var("PLAYRIGHT_WEBKIT_PLATFORM") {
        let trimmed = override_plat.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    let os_release = std::fs::read_to_string("/etc/os-release").ok()?;
    parse_os_release_platform(&os_release, std::env::consts::ARCH)
}

/// Parses `/etc/os-release` content and a Rust `std::env::consts::ARCH` string
/// (`"x86_64"` or `"aarch64"`) into a supported Playwright Linux WebKit platform key.
pub fn parse_os_release_platform(os_release: &str, arch: &str) -> Option<String> {
    let arch_suffix = match arch {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        _ => return None,
    };

    let mut id = String::new();
    let mut version_id = String::new();
    for line in os_release.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((key, raw_val)) = trimmed.split_once('=') else {
            continue;
        };
        let val = raw_val
            .trim()
            .trim_matches('"')
            .trim_matches('\'')
            .to_ascii_lowercase();
        match key.trim() {
            "ID" => id = val,
            "VERSION_ID" => version_id = val,
            _ => {}
        }
    }

    let parse_major = |v: &str| -> Option<u32> {
        let digits: String = v
            .split('.')
            .next()
            .unwrap_or("")
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        digits.parse::<u32>().ok()
    };

    match id.as_str() {
        "ubuntu" | "pop" | "neon" | "tuxedo" => {
            let major = parse_major(&version_id)?;
            if major >= 24 {
                Some(format!("ubuntu24.04-{arch_suffix}"))
            } else if major >= 22 {
                Some(format!("ubuntu22.04-{arch_suffix}"))
            } else {
                None
            }
        }
        "linuxmint" => {
            let major = parse_major(&version_id)?;
            if major >= 22 {
                Some(format!("ubuntu24.04-{arch_suffix}"))
            } else if major == 21 {
                Some(format!("ubuntu22.04-{arch_suffix}"))
            } else {
                None
            }
        }
        "debian" | "raspbian" => {
            if version_id.is_empty() {
                // Debian testing/sid omits VERSION_ID in /etc/os-release; map to Debian 13.
                return Some(format!("debian13-{arch_suffix}"));
            }
            let major = parse_major(&version_id)?;
            if major >= 13 {
                Some(format!("debian13-{arch_suffix}"))
            } else if major == 12 {
                Some(format!("debian12-{arch_suffix}"))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Returns the exact Playwright WebKit zip archive filename for `platform`.
pub fn webkit_archive_filename(platform: &str) -> Option<&'static str> {
    match platform {
        "ubuntu24.04-x64" => Some("webkit-ubuntu-24.04.zip"),
        "ubuntu24.04-arm64" => Some("webkit-ubuntu-24.04-arm64.zip"),
        "ubuntu22.04-x64" => Some("webkit-ubuntu-22.04.zip"),
        "ubuntu22.04-arm64" => Some("webkit-ubuntu-22.04-arm64.zip"),
        "debian12-x64" => Some("webkit-debian-12.zip"),
        "debian12-arm64" => Some("webkit-debian-12-arm64.zip"),
        "debian13-x64" => Some("webkit-debian-13.zip"),
        "debian13-arm64" => Some("webkit-debian-13-arm64.zip"),
        _ => None,
    }
}

/// Returns ordered download URLs for the pinned Linux WebKit archive for `platform`.
///
/// Honors `PLAYRIGHT_WEBKIT_BASE_URL` (e.g. a localhost test mirror) when set and non-empty;
/// otherwise returns the official Playwright HTTPS CDN fallback mirrors.
pub fn webkit_download_urls(platform: &str) -> Option<Vec<String>> {
    let base_override = std::env::var("PLAYRIGHT_WEBKIT_BASE_URL").ok();
    webkit_download_urls_with_base(platform, base_override.as_deref())
}

fn webkit_download_urls_with_base(platform: &str, base_override: Option<&str>) -> Option<Vec<String>> {
    let filename = webkit_archive_filename(platform)?;
    if let Some(base) = base_override.map(str::trim).filter(|s| !s.is_empty()) {
        let base = base.trim_end_matches('/');
        return Some(vec![format!(
            "{base}/builds/webkit/{PINNED_WEBKIT_REVISION}/{filename}"
        )]);
    }
    Some(
        PLAYWRIGHT_CDN_BASES
            .iter()
            .map(|base| format!("{base}/builds/webkit/{PINNED_WEBKIT_REVISION}/{filename}"))
            .collect(),
    )
}

/// Returns the pinned SHA-256 hex digest for `platform`, if supported.
pub fn pinned_webkit_sha256(platform: &str) -> Option<&'static str> {
    PINNED_WEBKIT_SHA256
        .iter()
        .find(|(p, _)| *p == platform)
        .map(|(_, sha)| *sha)
}

/// Owned by the current user and neither group- nor world-writable: safe to run binaries from.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn owned_and_private(dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(dir).is_ok_and(|m| {
        m.is_dir()
            // SAFETY: `geteuid` has no preconditions.
            && m.uid() == unsafe { libc::geteuid() }
            && (m.mode() & 0o022) == 0
    })
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn owned_and_private(dir: &Path) -> bool {
    dir.is_dir()
}

fn shared_browsers_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
    Some(PathBuf::from(home).join(".playright").join("browsers"))
}

fn active_managed_webkit(browsers_dir: &Path) -> Option<PathBuf> {
    let raw = std::fs::read_to_string(browsers_dir.join(ACTIVE_MANAGED_WEBKIT_FILE)).ok()?;
    let name = raw.trim();
    let valid = name.starts_with(MANAGED_WEBKIT_DIR_PREFIX)
        && !name.contains(['/', '\\'])
        && !name.contains("..");
    if !valid {
        return None;
    }
    let candidate = browsers_dir.join(name).join(MANAGED_WEBKIT_BIN);
    candidate.is_file().then_some(candidate)
}

fn parse_webkit_dir_revision(path: &Path) -> Vec<u64> {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let rev_str = name
        .strip_prefix(MANAGED_WEBKIT_DIR_PREFIX)
        .unwrap_or(name);
    rev_str
        .split(['.', '-'])
        .filter_map(|part| part.parse::<u64>().ok())
        .collect()
}

fn find_managed_webkit_in(browsers_dir: &Path) -> Option<PathBuf> {
    if let Some(active) = active_managed_webkit(browsers_dir) {
        return Some(active);
    }
    let pinned = managed_webkit_dir(browsers_dir, PINNED_WEBKIT_REVISION).join(MANAGED_WEBKIT_BIN);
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
                    .is_some_and(|n| n.starts_with(MANAGED_WEBKIT_DIR_PREFIX))
        })
        .collect();
    dirs.sort_by(|a, b| {
        let va = parse_webkit_dir_revision(a);
        let vb = parse_webkit_dir_revision(b);
        vb.cmp(&va).then_with(|| b.cmp(a))
    });
    dirs.into_iter()
        .map(|dir| dir.join(MANAGED_WEBKIT_BIN))
        .find(|candidate| candidate.is_file())
}

/// Discovers the Playwright patched Linux WebKit launcher (`pw_run.sh`).
///
/// Search order:
/// 1. `PLAYRIGHT_WEBKIT_BIN` env var (file path or directory containing `pw_run.sh`)
/// 2. `<runtime_dir>/browsers/.active-webkit` -> pinned `webkit-<rev>` -> newest `webkit-*`
/// 3. `~/.playright/browsers/.active-webkit` -> pinned `webkit-<rev>` -> newest `webkit-*`
///    (only if owned by the current user and not group/world-writable).
pub fn discover_linux_webkit_binary(runtime_dir: &Path) -> Option<PathBuf> {
    let env_bin = std::env::var("PLAYRIGHT_WEBKIT_BIN").ok();
    let shared = shared_browsers_dir();
    discover_linux_webkit_binary_with(runtime_dir, shared.as_deref(), env_bin.as_deref())
}

fn discover_linux_webkit_binary_with(
    runtime_dir: &Path,
    shared_dir: Option<&Path>,
    env_bin: Option<&str>,
) -> Option<PathBuf> {
    if let Some(raw) = env_bin.map(str::trim).filter(|s| !s.is_empty()) {
        let p = PathBuf::from(raw);
        if p.is_file() {
            return Some(p);
        }
        let nested = p.join(MANAGED_WEBKIT_BIN);
        if nested.is_file() {
            return Some(nested);
        }
        return None;
    }

    let own = runtime_dir.join("browsers");
    if let Some(found) = find_managed_webkit_in(&own) {
        return Some(found);
    }

    if let Some(shared) = shared_dir
        .filter(|d| *d != own.as_path())
        .filter(|d| owned_and_private(d))
    {
        if let Some(found) = find_managed_webkit_in(shared) {
            return Some(found);
        }
    }

    None
}

/// Exact apt runtime dependencies from Playwright's `nativeDeps.js` (`webkit` group)
/// for Ubuntu 24.04 (x64 & arm64).
const UBUNTU_24_04_WEBKIT_APT_PACKAGES: &[&str] = &[
    "libsoup-3.0-0",
    "gstreamer1.0-libav",
    "gstreamer1.0-plugins-bad",
    "gstreamer1.0-plugins-base",
    "gstreamer1.0-plugins-good",
    "libicu74",
    "libatomic1",
    "libatk-bridge2.0-0t64",
    "libatk1.0-0t64",
    "libcairo-gobject2",
    "libcairo2",
    "libdbus-1-3",
    "libdrm2",
    "libenchant-2-2",
    "libepoxy0",
    "libevent-2.1-7t64",
    "libflite1",
    "libfontconfig1",
    "libfreetype6",
    "libgbm1",
    "libgdk-pixbuf-2.0-0",
    "libgles2",
    "libglib2.0-0t64",
    "libgstreamer-gl1.0-0",
    "libgstreamer-plugins-bad1.0-0",
    "libgstreamer-plugins-base1.0-0",
    "libgstreamer1.0-0",
    "libgtk-4-1",
    "libharfbuzz-icu0",
    "libharfbuzz0b",
    "libhyphen0",
    "libjpeg-turbo8",
    "liblcms2-2",
    "libmanette-0.2-0",
    "libopus0",
    "libpango-1.0-0",
    "libpangocairo-1.0-0",
    "libpng16-16t64",
    "libsecret-1-0",
    "libvpx9",
    "libwayland-client0",
    "libwayland-egl1",
    "libwayland-server0",
    "libwebp7",
    "libwebpdemux2",
    "libwoff1",
    "libx11-6",
    "libxkbcommon0",
    "libxml2",
    "libxslt1.1",
    "libx264-164",
    "libavif16",
];

/// Exact apt runtime dependencies from Playwright's `nativeDeps.js` (`webkit` group)
/// for Ubuntu 22.04 (x64 & arm64).
const UBUNTU_22_04_WEBKIT_APT_PACKAGES: &[&str] = &[
    "libsoup-3.0-0",
    "libenchant-2-2",
    "gstreamer1.0-libav",
    "gstreamer1.0-plugins-bad",
    "gstreamer1.0-plugins-base",
    "gstreamer1.0-plugins-good",
    "libicu70",
    "libatk-bridge2.0-0",
    "libatk1.0-0",
    "libcairo2",
    "libdbus-1-3",
    "libdrm2",
    "libegl1",
    "libepoxy0",
    "libevdev2",
    "libffi7",
    "libfontconfig1",
    "libfreetype6",
    "libgbm1",
    "libgdk-pixbuf-2.0-0",
    "libgles2",
    "libglib2.0-0",
    "libglx0",
    "libgstreamer-gl1.0-0",
    "libgstreamer-plugins-base1.0-0",
    "libgstreamer1.0-0",
    "libgtk-4-1",
    "libgudev-1.0-0",
    "libharfbuzz-icu0",
    "libharfbuzz0b",
    "libhyphen0",
    "libjpeg-turbo8",
    "liblcms2-2",
    "libmanette-0.2-0",
    "libnotify4",
    "libopengl0",
    "libopenjp2-7",
    "libopus0",
    "libpango-1.0-0",
    "libpng16-16",
    "libproxy1v5",
    "libsecret-1-0",
    "libwayland-client0",
    "libwayland-egl1",
    "libwayland-server0",
    "libwebpdemux2",
    "libwoff1",
    "libx11-6",
    "libxcomposite1",
    "libxdamage1",
    "libxkbcommon0",
    "libxml2",
    "libxslt1.1",
    "libx264-163",
    "libatomic1",
    "libevent-2.1-7",
    "libavif13",
];

/// Exact apt runtime dependencies from Playwright's `nativeDeps.js` (`webkit` group)
/// for Debian 12 (x64 & arm64).
const DEBIAN_12_WEBKIT_APT_PACKAGES: &[&str] = &[
    "libsoup-3.0-0",
    "gstreamer1.0-libav",
    "gstreamer1.0-plugins-bad",
    "gstreamer1.0-plugins-base",
    "gstreamer1.0-plugins-good",
    "libatk-bridge2.0-0",
    "libatk1.0-0",
    "libcairo2",
    "libdbus-1-3",
    "libdrm2",
    "libegl1",
    "libenchant-2-2",
    "libepoxy0",
    "libevdev2",
    "libfontconfig1",
    "libfreetype6",
    "libgbm1",
    "libgdk-pixbuf-2.0-0",
    "libgles2",
    "libglib2.0-0",
    "libglx0",
    "libgstreamer-gl1.0-0",
    "libgstreamer-plugins-base1.0-0",
    "libgstreamer1.0-0",
    "libgtk-4-1",
    "libgudev-1.0-0",
    "libharfbuzz-icu0",
    "libharfbuzz0b",
    "libhyphen0",
    "libicu72",
    "libjpeg62-turbo",
    "liblcms2-2",
    "libmanette-0.2-0",
    "libnotify4",
    "libopengl0",
    "libopenjp2-7",
    "libopus0",
    "libpango-1.0-0",
    "libpng16-16",
    "libproxy1v5",
    "libsecret-1-0",
    "libwayland-client0",
    "libwayland-egl1",
    "libwayland-server0",
    "libwebp7",
    "libwebpdemux2",
    "libwoff1",
    "libx11-6",
    "libxcomposite1",
    "libxdamage1",
    "libxkbcommon0",
    "libxml2",
    "libxslt1.1",
    "libatomic1",
    "libevent-2.1-7",
    "libavif15",
];

/// Exact apt runtime dependencies from Playwright's `nativeDeps.js` (`webkit` group)
/// for Debian 13 (x64 & arm64).
const DEBIAN_13_WEBKIT_APT_PACKAGES: &[&str] = &[
    "libsoup-3.0-0",
    "gstreamer1.0-libav",
    "gstreamer1.0-plugins-bad",
    "gstreamer1.0-plugins-base",
    "gstreamer1.0-plugins-good",
    "libatk-bridge2.0-0t64",
    "libatk1.0-0t64",
    "libcairo2",
    "libdbus-1-3",
    "libdrm2",
    "libegl1",
    "libenchant-2-2",
    "libepoxy0",
    "libevdev2",
    "libfontconfig1",
    "libfreetype6",
    "libgbm1",
    "libgdk-pixbuf-2.0-0",
    "libgles2",
    "libglib2.0-0t64",
    "libglx0",
    "libgstreamer-gl1.0-0",
    "libgstreamer-plugins-base1.0-0",
    "libgstreamer1.0-0",
    "libgtk-4-1",
    "libgudev-1.0-0",
    "libharfbuzz-icu0",
    "libharfbuzz0b",
    "libhyphen0",
    "libicu76",
    "libjpeg62-turbo",
    "liblcms2-2",
    "libmanette-0.2-0",
    "libnotify4",
    "libopengl0",
    "libopenjp2-7",
    "libopus0",
    "libpango-1.0-0",
    "libpng16-16t64",
    "libproxy1v5",
    "libsecret-1-0",
    "libwayland-client0",
    "libwayland-egl1",
    "libwayland-server0",
    "libwebp7",
    "libwebpdemux2",
    "libwoff1",
    "libx11-6",
    "libxcomposite1",
    "libxdamage1",
    "libxkbcommon0",
    "libxml2",
    "libxslt1.1",
    "libatomic1",
    "libevent-2.1-7t64",
    "libavif16",
];

/// Returns the required apt system runtime packages for Playwright Linux WebKit on `platform`.
pub fn linux_webkit_apt_packages(platform: &str) -> &'static [&'static str] {
    match platform {
        "ubuntu24.04-x64" | "ubuntu24.04-arm64" => UBUNTU_24_04_WEBKIT_APT_PACKAGES,
        "ubuntu22.04-x64" | "ubuntu22.04-arm64" => UBUNTU_22_04_WEBKIT_APT_PACKAGES,
        "debian12-x64" | "debian12-arm64" => DEBIAN_12_WEBKIT_APT_PACKAGES,
        "debian13-x64" | "debian13-arm64" => DEBIAN_13_WEBKIT_APT_PACKAGES,
        _ => &[],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_revision_and_sha256_table_are_consistent() {
        assert_eq!(PINNED_WEBKIT_REVISION, PINNED_WEBKIT_SHA256_REVISION);
        assert_eq!(PINNED_WEBKIT_BROWSER_VERSION, "27.2");
        for platform in [
            "ubuntu24.04-x64",
            "ubuntu24.04-arm64",
            "ubuntu22.04-x64",
            "ubuntu22.04-arm64",
            "debian12-x64",
            "debian12-arm64",
            "debian13-x64",
            "debian13-arm64",
        ] {
            let sha = pinned_webkit_sha256(platform).expect(platform);
            assert_eq!(sha.len(), 64, "invalid sha256 length for {platform}");
            assert!(
                sha.bytes().all(|b| b.is_ascii_hexdigit()),
                "non-hex sha256 for {platform}"
            );
            assert!(webkit_archive_filename(platform).is_some());
            assert!(!linux_webkit_apt_packages(platform).is_empty());
        }
        assert!(pinned_webkit_sha256("alpine-x64").is_none());
    }

    #[test]
    fn parse_os_release_platform_handles_ubuntu_debian_and_arches() {
        let u24 = "NAME=\"Ubuntu\"\nID=ubuntu\nVERSION_ID=\"24.04\"\n";
        assert_eq!(
            parse_os_release_platform(u24, "x86_64").as_deref(),
            Some("ubuntu24.04-x64")
        );
        assert_eq!(
            parse_os_release_platform(u24, "aarch64").as_deref(),
            Some("ubuntu24.04-arm64")
        );
        assert_eq!(parse_os_release_platform(u24, "riscv64"), None);

        let u22 = "ID=ubuntu\nVERSION_ID=\"22.04\"\n";
        assert_eq!(
            parse_os_release_platform(u22, "x86_64").as_deref(),
            Some("ubuntu22.04-x64")
        );

        let d12 = "ID=debian\nVERSION_ID=\"12\"\n";
        assert_eq!(
            parse_os_release_platform(d12, "aarch64").as_deref(),
            Some("debian12-arm64")
        );

        let d13 = "ID=debian\nVERSION_ID=\"13\"\n";
        assert_eq!(
            parse_os_release_platform(d13, "x86_64").as_deref(),
            Some("debian13-x64")
        );

        let d_sid = "ID=debian\nPRETTY_NAME=\"Debian GNU/Linux trixie/sid\"\n";
        assert_eq!(
            parse_os_release_platform(d_sid, "x86_64").as_deref(),
            Some("debian13-x64")
        );

        let alpine = "ID=alpine\nVERSION_ID=3.20\n";
        assert_eq!(parse_os_release_platform(alpine, "x86_64"), None);
    }

    #[test]
    fn webkit_archive_filename_matches_playwright_registry() {
        assert_eq!(
            webkit_archive_filename("ubuntu24.04-x64"),
            Some("webkit-ubuntu-24.04.zip")
        );
        assert_eq!(
            webkit_archive_filename("ubuntu24.04-arm64"),
            Some("webkit-ubuntu-24.04-arm64.zip")
        );
        assert_eq!(
            webkit_archive_filename("ubuntu22.04-x64"),
            Some("webkit-ubuntu-22.04.zip")
        );
        assert_eq!(
            webkit_archive_filename("ubuntu22.04-arm64"),
            Some("webkit-ubuntu-22.04-arm64.zip")
        );
        assert_eq!(
            webkit_archive_filename("debian12-x64"),
            Some("webkit-debian-12.zip")
        );
        assert_eq!(
            webkit_archive_filename("debian12-arm64"),
            Some("webkit-debian-12-arm64.zip")
        );
        assert_eq!(
            webkit_archive_filename("debian13-x64"),
            Some("webkit-debian-13.zip")
        );
        assert_eq!(
            webkit_archive_filename("debian13-arm64"),
            Some("webkit-debian-13-arm64.zip")
        );
        assert_eq!(webkit_archive_filename("fedora40-x64"), None);
    }

    #[test]
    fn webkit_download_urls_supports_cdn_mirrors_and_base_override() {
        let urls = webkit_download_urls_with_base("ubuntu24.04-x64", None).unwrap();
        assert_eq!(urls.len(), 3);
        assert_eq!(
            urls[0],
            format!(
                "https://cdn.playwright.dev/dbazure/download/playwright/builds/webkit/{PINNED_WEBKIT_REVISION}/webkit-ubuntu-24.04.zip"
            )
        );
        assert_eq!(
            urls[1],
            format!(
                "https://playwright.download.prss.microsoft.com/dbazure/download/playwright/builds/webkit/{PINNED_WEBKIT_REVISION}/webkit-ubuntu-24.04.zip"
            )
        );
        assert_eq!(
            urls[2],
            format!(
                "https://cdn.playwright.dev/builds/webkit/{PINNED_WEBKIT_REVISION}/webkit-ubuntu-24.04.zip"
            )
        );

        let local = webkit_download_urls_with_base("debian12-arm64", Some("http://127.0.0.1:9999/"))
            .unwrap();
        assert_eq!(
            local,
            vec![format!(
                "http://127.0.0.1:9999/builds/webkit/{PINNED_WEBKIT_REVISION}/webkit-debian-12-arm64.zip"
            )]
        );
        assert!(webkit_download_urls_with_base("unknown-x64", None).is_none());
    }

    #[test]
    fn linux_webkit_apt_packages_covers_all_supported_distros() {
        let u24 = linux_webkit_apt_packages("ubuntu24.04-x64");
        assert!(u24.contains(&"libicu74"));
        assert!(u24.contains(&"libgtk-4-1"));
        assert!(u24.contains(&"libsoup-3.0-0"));
        assert_eq!(u24, linux_webkit_apt_packages("ubuntu24.04-arm64"));

        let u22 = linux_webkit_apt_packages("ubuntu22.04-x64");
        assert!(u22.contains(&"libicu70"));
        assert!(u22.contains(&"libsoup-3.0-0"));

        let d12 = linux_webkit_apt_packages("debian12-x64");
        assert!(d12.contains(&"libicu72"));
        assert!(d12.contains(&"libsoup-3.0-0"));

        let d13 = linux_webkit_apt_packages("debian13-arm64");
        assert!(d13.contains(&"libicu76"));
        assert!(d13.contains(&"libsoup-3.0-0"));

        assert!(linux_webkit_apt_packages("unknown").is_empty());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn owned_and_private_rejects_symlinks_to_private_dirs() {
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::temp_dir().join(format!(
            "pr-wk-owned-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&base);
        let real_dir = base.join("real");
        std::fs::create_dir_all(&real_dir).unwrap();
        std::fs::set_permissions(&real_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let sym_dir = base.join("sym");
        std::os::unix::fs::symlink(&real_dir, &sym_dir).unwrap();

        assert!(owned_and_private(&real_dir));
        assert!(!owned_and_private(&sym_dir));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn discover_linux_webkit_binary_resolves_active_and_newest() {
        let base = std::env::temp_dir().join(format!(
            "pr-wk-pins-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&base);
        let browsers = base.join("browsers");
        let rev_old = browsers.join("webkit-2100");
        let rev_new = browsers.join("webkit-2300");
        std::fs::create_dir_all(&rev_old).unwrap();
        std::fs::create_dir_all(&rev_new).unwrap();
        std::fs::write(rev_old.join(MANAGED_WEBKIT_BIN), b"#!/bin/sh\n").unwrap();
        std::fs::write(rev_new.join(MANAGED_WEBKIT_BIN), b"#!/bin/sh\n").unwrap();

        // Without .active-webkit or pinned revision, chooses highest numeric revision.
        let found = discover_linux_webkit_binary_with(&base, None, None).unwrap();
        assert_eq!(found, rev_new.join(MANAGED_WEBKIT_BIN));

        // .active-webkit overrides newest.
        std::fs::write(browsers.join(ACTIVE_MANAGED_WEBKIT_FILE), "webkit-2100\n").unwrap();
        let active = discover_linux_webkit_binary_with(&base, None, None).unwrap();
        assert_eq!(active, rev_old.join(MANAGED_WEBKIT_BIN));

        // Path traversal in .active-webkit is rejected.
        std::fs::write(browsers.join(ACTIVE_MANAGED_WEBKIT_FILE), "../webkit-2100").unwrap();
        let safe = discover_linux_webkit_binary_with(&base, None, None).unwrap();
        assert_eq!(safe, rev_new.join(MANAGED_WEBKIT_BIN));

        // Explicit env var wins (both file and directory forms).
        let explicit =
            discover_linux_webkit_binary_with(&base, None, Some(&rev_old.to_string_lossy()))
                .unwrap();
        assert_eq!(explicit, rev_old.join(MANAGED_WEBKIT_BIN));

        let _ = std::fs::remove_dir_all(&base);
    }
}
