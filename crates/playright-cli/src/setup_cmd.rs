use std::fs::OpenOptions;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use playright_cdp::discover_chrome_binary_for_mode;
use playright_daemon::config::RuntimePaths;
use playright_protocol::{Command as RpcCommand, ResponsePayload};
use serde::Serialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::client::send_command;
use crate::test_runner::resolve_test_package_dir;

const DEFAULT_CFT_MANIFEST_URL: &str =
    "https://googlechromelabs.github.io/chrome-for-testing/last-known-good-versions-with-downloads.json";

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
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct InstallReport {
    browser: String,
    version: String,
    platform: String,
    url: String,
    install_dir: String,
    binary_path: String,
    already_installed: bool,
    dry_run: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct McpInstallReport {
    command: String,
    args: Vec<&'static str>,
    updated_configs: Vec<String>,
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn run_install_browsers(
    paths: &RuntimePaths,
    browser: &str,
    force: bool,
    dry_run: bool,
    json_out: bool,
) -> anyhow::Result<()> {
    paths.ensure_dirs()?;

    let b_lower = browser.trim().to_ascii_lowercase();
    if b_lower == "webkit" {
        if cfg!(target_os = "macos") {
            let detail = match playright_webkit::resolve_webkit_helper_binary() {
                Ok(p) => format!("built-in macOS WKWebView helper ready at {}", p.display()),
                Err(e) => format!("built-in macOS WKWebView helper not found: {e}"),
            };
            if json_out {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "browser": "webkit",
                        "builtIn": true,
                        "detail": detail,
                    }))?
                );
            } else {
                println!("[playright] webkit: {detail} (0 MB external download required)");
            }
            return Ok(());
        }
        anyhow::bail!("native WebKit engine is macOS-only; use `playright install chromium` on Linux");
    }

    if b_lower != "chromium" && b_lower != "chrome-headless-shell" {
        anyhow::bail!(
            "unsupported browser '{browser}': expected 'chromium' (or 'chrome-headless-shell' / 'webkit')"
        );
    }

    let platform = resolve_cft_platform()?;
    let manifest_url = std::env::var("PLAYRIGHT_CFT_MANIFEST_URL")
        .unwrap_or_else(|_| DEFAULT_CFT_MANIFEST_URL.to_string());

    let manifest_bytes = curl_fetch_bytes(&manifest_url)?;
    let manifest: Value = serde_json::from_slice(&manifest_bytes).map_err(|e| {
        anyhow::anyhow!("failed to parse Chrome for Testing manifest from {manifest_url}: {e}")
    })?;

    let stable = &manifest["channels"]["Stable"];
    let version = stable["version"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("manifest missing channels.Stable.version"))?
        .to_string();

    let downloads = stable["downloads"]["chrome-headless-shell"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("manifest missing channels.Stable.downloads.chrome-headless-shell"))?;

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
    let expected_sha = entry["sha256"].as_str().map(|s| s.trim().to_ascii_lowercase());

    let browsers_root = paths.runtime_dir.join("browsers");
    std::fs::create_dir_all(&browsers_root)?;
    let target_dir = browsers_root.join(format!("chrome-headless-shell-{version}"));
    let target_bin = target_dir.join("chrome-headless-shell");

    if dry_run {
        let rep = InstallReport {
            browser: "chrome-headless-shell".to_string(),
            version,
            platform: platform.to_string(),
            url,
            install_dir: target_dir.to_string_lossy().to_string(),
            binary_path: target_bin.to_string_lossy().to_string(),
            already_installed: target_bin.is_file(),
            dry_run: true,
        };
        if json_out {
            println!("{}", serde_json::to_string_pretty(&rep)?);
        } else {
            println!(
                "[playright] dry-run: would install chrome-headless-shell {} ({}) -> {}",
                rep.version, rep.platform, rep.binary_path
            );
        }
        return Ok(());
    }

    if !force && target_bin.is_file() {
        let rep = InstallReport {
            browser: "chrome-headless-shell".to_string(),
            version,
            platform: platform.to_string(),
            url,
            install_dir: target_dir.to_string_lossy().to_string(),
            binary_path: target_bin.to_string_lossy().to_string(),
            already_installed: true,
            dry_run: false,
        };
        if json_out {
            println!("{}", serde_json::to_string_pretty(&rep)?);
        } else {
            println!(
                "[playright] chrome-headless-shell {} already installed at {}",
                rep.version, rep.binary_path
            );
        }
        return Ok(());
    }

    let tmp_dir = PathBuf::from(format!("/tmp/pr-inst-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir)?;
    let _guard = TempDirGuard(tmp_dir.clone());

    let tmp_zip = tmp_dir.join("chrome-headless-shell.zip");
    if !json_out {
        eprintln!("[playright] Downloading chrome-headless-shell {version} ({platform})...");
    }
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
            anyhow::bail!(
                "SHA-256 mismatch for {url}: expected {exp}, got {actual}"
            );
        }
    }

    let extract_dir = tmp_dir.join("extracted");
    std::fs::create_dir_all(&extract_dir)?;
    extract_zip(&tmp_zip, &extract_dir)?;

    let source_inner_dir = find_dir_containing_bin(&extract_dir, "chrome-headless-shell")
        .ok_or_else(|| {
            anyhow::anyhow!(
                "extracted archive did not contain 'chrome-headless-shell' binary"
            )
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
        let _ = Command::new("xattr")
            .args(["-cr", &target_dir.to_string_lossy()])
            .status();
    }

    let rep = InstallReport {
        browser: "chrome-headless-shell".to_string(),
        version,
        platform: platform.to_string(),
        url,
        install_dir: target_dir.to_string_lossy().to_string(),
        binary_path: target_bin.to_string_lossy().to_string(),
        already_installed: false,
        dry_run: false,
    };
    if json_out {
        println!("{}", serde_json::to_string_pretty(&rep)?);
    } else {
        println!(
            "[playright] installed chrome-headless-shell {} ({}) -> {}",
            rep.version, rep.platform, rep.binary_path
        );
    }
    Ok(())
}

pub async fn run_doctor(paths: &RuntimePaths, json_out: bool) -> anyhow::Result<i32> {
    let mut checks = Vec::new();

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

    // 2. daemon status
    let daemon_check = if paths.socket_path.exists() {
        match send_command(paths, "default", RpcCommand::Status, false).await {
            Ok(resp) => match resp.data {
                Some(ResponsePayload::Status(st)) => DoctorCheck {
                    name: "daemon",
                    ok: true,
                    required: false,
                    detail: format!(
                        "running pid={} mode={} rss={:.1} MB",
                        st.daemon_pid,
                        if st.headed { "headed" } else { "headless" },
                        st.total_rss_bytes as f64 / (1024.0 * 1024.0)
                    ),
                },
                _ => DoctorCheck {
                    name: "daemon",
                    ok: true,
                    required: false,
                    detail: "connected".to_string(),
                },
            },
            Err(e) => DoctorCheck {
                name: "daemon",
                ok: false,
                required: false,
                detail: format!("stale or unreachable socket ({e})"),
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

    // 3. chromium
    let chrom_check = match discover_chrome_binary_for_mode(&paths.runtime_dir, "auto", true) {
        Ok(p) => DoctorCheck {
            name: "chromium",
            ok: true,
            required: true,
            detail: p.to_string_lossy().to_string(),
        },
        Err(e) => DoctorCheck {
            name: "chromium",
            ok: false,
            required: true,
            detail: format!("{e} (run `playright install chromium`)"),
        },
    };
    checks.push(chrom_check);

    // 4. webkit (required on macOS)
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
    } else {
        DoctorCheck {
            name: "webkit",
            ok: true,
            required: false,
            detail: "skipped (native WKWebView is macOS-only)".to_string(),
        }
    };
    checks.push(wk_check);

    // 5. @playright/test SDK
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

    // 7. agent skill + MCP configs (optional informational check)
    let home = std::env::var("HOME").ok().map(PathBuf::from);
    let skill_ok = home
        .as_ref()
        .is_some_and(|h| h.join(".agents/skills/playright/SKILL.md").is_file());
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
            "skill={} | mcp={}",
            if skill_ok { "installed" } else { "absent" },
            if mcp_clients.is_empty() {
                "none (run `playright mcp install`)".to_string()
            } else {
                mcp_clients.join(",")
            }
        ),
    });

    let healthy = checks.iter().all(|c| !c.required || c.ok);
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&DoctorReport { healthy, checks })?
        );
    } else {
        println!("PlayRight Doctor ({})\n", if healthy { "HEALTHY" } else { "ISSUES DETECTED" });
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
    }

    Ok(if healthy { 0 } else { 1 })
}

pub fn run_mcp_install(
    target: &str,
    config_path: Option<&str>,
    print_only: bool,
    json_out: bool,
) -> anyhow::Result<()> {
    let exe = std::env::current_exe()?.to_string_lossy().to_string();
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
            "all" => vec![home.join(".claude.json"), home.join(".cursor/mcp.json")],
            other => anyhow::bail!(
                "unknown MCP target '{other}': expected claude, cursor, windsurf, or all (or pass --config-path)"
            ),
        }
    };

    let mut updated = Vec::new();
    for cfg in targets {
        if let Some(parent) = cfg.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let mut root_obj = if cfg.is_file() {
            let txt = std::fs::read_to_string(&cfg)?;
            if txt.trim().is_empty() {
                Map::new()
            } else {
                let parsed: Value = serde_json::from_str(&txt).map_err(|e| {
                    anyhow::anyhow!("failed to parse existing MCP config {}: {e}", cfg.display())
                })?;
                parsed
                    .as_object()
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("{} is not a JSON object", cfg.display()))?
            }
        } else {
            Map::new()
        };

        let servers = root_obj
            .entry("mcpServers".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        let servers_obj = servers.as_object_mut().ok_or_else(|| {
            anyhow::anyhow!("{} has non-object mcpServers field", cfg.display())
        })?;
        servers_obj.insert("playright".to_string(), entry.clone());

        let serialized = format!("{}\n", serde_json::to_string_pretty(&Value::Object(root_obj))?);
        let tmp_file = cfg.with_extension(format!("tmp.{}", std::process::id()));
        {
            use std::io::Write as _;
            let mut f = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&tmp_file)?;
            f.write_all(serialized.as_bytes())?;
        }
        std::fs::rename(&tmp_file, &cfg)?;
        updated.push(cfg.to_string_lossy().to_string());
    }

    let rep = McpInstallReport {
        command: entry["command"].as_str().unwrap_or_default().to_string(),
        args: vec!["mcp", "--stdio"],
        updated_configs: updated,
    };
    if json_out {
        println!("{}", serde_json::to_string_pretty(&rep)?);
    } else {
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
        ("linux", "aarch64") => anyhow::bail!(
            "Chrome for Testing does not publish linux-arm64 chrome-headless-shell; install Chromium via your distro package manager or set PLAYRIGHT_CHROME_PATH"
        ),
        (os, arch) => anyhow::bail!("unsupported OS/arch for Chrome for Testing: {os}/{arch}"),
    }
}

fn curl_fetch_bytes(url: &str) -> anyhow::Result<Vec<u8>> {
    let out = Command::new("curl")
        .args(["-fsSL", "--max-time", "60", url])
        .output()
        .map_err(|e| anyhow::anyhow!("failed to invoke curl for {url}: {e}"))?;
    if !out.status.success() {
        anyhow::bail!(
            "curl failed fetching {url} ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(out.stdout)
}

fn curl_download_file(url: &str, dest: &Path) -> anyhow::Result<()> {
    let out = Command::new("curl")
        .args([
            "-fsSL",
            "--max-time",
            "300",
            url,
            "-o",
            &dest.to_string_lossy(),
        ])
        .output()
        .map_err(|e| anyhow::anyhow!("failed to invoke curl downloading {url}: {e}"))?;
    if !out.status.success() {
        anyhow::bail!(
            "curl failed downloading {url} ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }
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
    if let Ok(status) = Command::new("unzip")
        .args([
            "-q",
            &zip_path.to_string_lossy(),
            "-d",
            &dest_dir.to_string_lossy(),
        ])
        .status()
    {
        if status.success() {
            return Ok(());
        }
    }
    let py_status = Command::new("python3")
        .args([
            "-m",
            "zipfile",
            "-e",
            &zip_path.to_string_lossy(),
            &dest_dir.to_string_lossy(),
        ])
        .status()
        .map_err(|e| anyhow::anyhow!("neither `unzip` nor `python3` could extract ZIP: {e}"))?;
    if !py_status.success() {
        anyhow::bail!("python3 -m zipfile failed extracting {}", zip_path.display());
    }
    Ok(())
}

fn find_dir_containing_bin(root: &Path, bin_name: &str) -> Option<PathBuf> {
    if root.join(bin_name).is_file() {
        return Some(root.to_path_buf());
    }
    let entries = std::fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if let Some(found) = find_dir_containing_bin(&p, bin_name) {
                return Some(found);
            }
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

fn copy_dir_recursive(src: &Path, dst: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let p = entry.path();
        let target = dst.join(entry.file_name());
        if p.is_dir() {
            copy_dir_recursive(&p, &target)?;
        } else {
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
