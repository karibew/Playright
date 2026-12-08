use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Output};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);

struct Phase6Env {
    runtime_dir: PathBuf,
    project_dir: PathBuf,
}

impl Phase6Env {
    fn new(name: &str) -> Self {
        let id = ENV_COUNTER.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!("pr6-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let runtime_dir = base.join("r");
        let project_dir = base.join("p");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::create_dir_all(project_dir.join("tests")).unwrap();
        Self {
            runtime_dir,
            project_dir,
        }
    }

    fn bin() -> &'static str {
        env!("CARGO_BIN_EXE_playright")
    }

    fn workspace_root() -> PathBuf {
        PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
    }

    fn run_in_dir(&self, exe: &Path, dir: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
        let mut cmd = StdCommand::new(exe);
        cmd.args(args)
            .current_dir(dir)
            .env("PLAYRIGHT_RUNTIME_DIR", &self.runtime_dir)
            .env("PLAYRIGHT_MAX_HOT_TABS", "4")
            .env_remove("PLAYRIGHT_SESSION")
            .env_remove("AGENT_SESSION_ID")
            .env_remove("CLAUDE_SESSION_ID")
            .env_remove("CODEX_THREAD_ID")
            .env_remove("PLAYRIGHT_TEST_PKG_DIR")
            .env_remove("PLAYRIGHT_BINARY_PATH");
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().expect("failed to execute command")
    }

    fn run_ok_in(&self, exe: &Path, dir: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> String {
        let out = self.run_in_dir(exe, dir, args, extra_env);
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        assert!(
            out.status.success(),
            "{} {:?} failed:\nstdout:\n{stdout}\nstderr:\n{stderr}",
            exe.display(),
            args
        );
        stdout
    }
}

impl Drop for Phase6Env {
    fn drop(&mut self) {
        let _ = self.run_in_dir(Path::new(Self::bin()), &self.project_dir, &["daemon", "stop"], &[]);
        if let Some(parent) = self.runtime_dir.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }
}

struct ServerHandle {
    tx: Option<tokio::sync::oneshot::Sender<()>>,
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(());
        }
    }
}

fn release_target() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "aarch64-apple-darwin",
        ("macos", "x86_64") => "x86_64-apple-darwin",
        ("linux", "x86_64") => "x86_64-unknown-linux-gnu",
        ("linux", "aarch64") => "aarch64-unknown-linux-gnu",
        _ => "x86_64-unknown-linux-gnu",
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn copy_dir_all(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for entry in std::fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let ft = entry.file_type().unwrap();
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if ft.is_dir() {
            copy_dir_all(&from, &to);
        } else if ft.is_file() {
            std::fs::copy(&from, &to).unwrap();
        }
    }
}

async fn handle_mock_release_conn(
    mut sock: TcpStream,
    archive_name: String,
    tag: String,
    tgz_bytes: Vec<u8>,
    tgz_sha: String,
    tamper_sums: Arc<AtomicBool>,
) {
    let mut buf = [0u8; 8192];
    let n = match sock.read(&mut buf).await {
        Ok(n) if n > 0 => n,
        _ => return,
    };
    let req = String::from_utf8_lossy(&buf[..n]);
    let target_path = req
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap_or("/")
        .split('?')
        .next()
        .unwrap_or("/");

    let sums_path_a = format!("/download/{tag}/SHA256SUMS");
    let sums_path_b = format!("/{tag}/SHA256SUMS");
    let arc_path_a = format!("/download/{tag}/{archive_name}");
    let arc_path_b = format!("/{tag}/{archive_name}");

    let (status, ctype, body) = if target_path == "/api/latest" {
        (
            "200 OK",
            "application/json",
            serde_json::to_vec(&serde_json::json!({ "tag_name": tag })).unwrap(),
        )
    } else if target_path == sums_path_a || target_path == sums_path_b {
        let digest = if tamper_sums.load(Ordering::Acquire) {
            "0".repeat(64)
        } else {
            tgz_sha
        };
        (
            "200 OK",
            "text/plain",
            format!("{digest}  {archive_name}\n").into_bytes(),
        )
    } else if target_path == arc_path_a || target_path == arc_path_b {
        ("200 OK", "application/gzip", tgz_bytes)
    } else if target_path == "/app" {
        (
            "200 OK",
            "text/html; charset=utf-8",
            b"<!doctype html><html><body><h1 id=\"npm-title\">NPM Bootstrap Ready</h1></body></html>"
                .to_vec(),
        )
    } else {
        ("404 Not Found", "text/plain", b"not found".to_vec())
    };

    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = sock.write_all(resp.as_bytes()).await;
    let _ = sock.write_all(&body).await;
    let _ = sock.flush().await;
    let _ = sock.shutdown().await;
}

async fn start_mock_release_server(
    archive_name: String,
    tag: String,
    tgz_bytes: Vec<u8>,
    tamper_sums: Arc<AtomicBool>,
) -> (String, ServerHandle) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let tgz_sha = sha256_hex(&tgz_bytes);

    let (tx, mut rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut rx => break,
                accepted = listener.accept() => {
                    if let Ok((sock, _)) = accepted {
                        let a = archive_name.clone();
                        let t = tag.clone();
                        let z = tgz_bytes.clone();
                        let s = tgz_sha.clone();
                        let tm = Arc::clone(&tamper_sums);
                        tokio::spawn(async move {
                            handle_mock_release_conn(sock, a, t, z, s, tm).await;
                        });
                    }
                }
            }
        }
    });
    (format!("http://127.0.0.1:{port}"), ServerHandle { tx: Some(tx) })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p6_1_cli_upgrade_check_tamper_rejection_and_atomic_install() {
    let env = Phase6Env::new("upgrade");
    let target = release_target();
    let archive_name = format!("playright-{target}.tar.gz");

    // 1. Build mock v9.9.9 release tarball
    let stage = env.project_dir.join("mock-rel-999");
    std::fs::create_dir_all(stage.join("bin")).unwrap();
    std::fs::create_dir_all(stage.join("sdk").join("test").join("dist")).unwrap();
    std::fs::create_dir_all(stage.join("skills").join("playright")).unwrap();

    let upgraded_bin = stage.join("bin").join("playright");
    std::fs::write(&upgraded_bin, "#!/bin/sh\necho \"playright 9.9.9\"\n").unwrap();
    std::fs::set_permissions(&upgraded_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    std::fs::write(
        stage.join("sdk").join("test").join("package.json"),
        r#"{"name":"@playright/test","version":"9.9.9"}"#,
    )
    .unwrap();
    std::fs::write(
        stage.join("sdk").join("test").join("dist").join("index.js"),
        "export const upgraded = true;\n",
    )
    .unwrap();
    std::fs::write(
        stage.join("skills").join("playright").join("SKILL.md"),
        "# Upgraded Skill 9.9.9\n",
    )
    .unwrap();

    let tarball = env.project_dir.join(&archive_name);
    let tar_ok = StdCommand::new("tar")
        .args(["-C", stage.to_str().unwrap(), "-czf", tarball.to_str().unwrap(), "."])
        .status()
        .unwrap();
    assert!(tar_ok.success());
    let tgz_bytes = std::fs::read(&tarball).unwrap();

    let tamper = Arc::new(AtomicBool::new(false));
    let (srv_url, _srv) = start_mock_release_server(
        archive_name,
        "v9.9.9".to_string(),
        tgz_bytes,
        Arc::clone(&tamper),
    )
    .await;

    // 2. Copy compiled playright CLI binary into isolated temp bin & skills dirs
    let bin_dir = env.project_dir.join("iso-bin");
    let skills_dir = env.project_dir.join("iso-skills");
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::fs::create_dir_all(&skills_dir).unwrap();
    let iso_cli = bin_dir.join("playright");
    std::fs::copy(Phase6Env::bin(), &iso_cli).unwrap();
    std::fs::set_permissions(&iso_cli, std::fs::Permissions::from_mode(0o755)).unwrap();

    let api_url = format!("{srv_url}/api/latest");
    let base_dl = format!("{srv_url}/download");
    let extra_env = [
        ("PLAYRIGHT_BIN_DIR", bin_dir.to_str().unwrap()),
        ("PLAYRIGHT_SKILLS_DIR", skills_dir.to_str().unwrap()),
        ("PLAYRIGHT_RELEASE_API_URL", api_url.as_str()),
        ("PLAYRIGHT_RELEASE_BASE_URL", base_dl.as_str()),
    ];

    // 3. Verify `upgrade --check` reports available update without modifying binary
    let chk_raw = env.run_ok_in(
        &iso_cli,
        &env.project_dir,
        &["--json", "upgrade", "--check"],
        &extra_env,
    );
    let chk: Value = serde_json::from_str(&chk_raw).unwrap();
    assert_eq!(chk["currentVersion"], env!("CARGO_PKG_VERSION"));
    assert_eq!(chk["targetVersion"], "9.9.9");
    assert_eq!(chk["updateAvailable"], true);
    assert_eq!(chk["upgraded"], false);
    assert_eq!(chk["checkOnly"], true);

    // 4. Verify SHA-256 mismatch aborts upgrade and leaves original binary untouched
    tamper.store(true, Ordering::Release);
    let tamper_out = env.run_in_dir(&iso_cli, &env.project_dir, &["upgrade"], &extra_env);
    assert!(
        !tamper_out.status.success(),
        "tampered SHA256SUMS must fail upgrade"
    );
    let tamper_msg = format!(
        "{}\n{}",
        String::from_utf8_lossy(&tamper_out.stdout),
        String::from_utf8_lossy(&tamper_out.stderr)
    );
    assert!(
        tamper_msg.contains("SHA-256 mismatch"),
        "expected SHA-256 mismatch error, got: {tamper_msg}"
    );
    let ver_before = env.run_ok_in(&iso_cli, &env.project_dir, &["--version"], &[]);
    assert_eq!(
        ver_before.trim(),
        format!("playright {}", env!("CARGO_PKG_VERSION")),
        "binary must remain untouched on checksum failure"
    );

    // 5. Restore valid SHA256SUMS and perform real atomic upgrade
    tamper.store(false, Ordering::Release);
    let up_raw = env.run_ok_in(
        &iso_cli,
        &env.project_dir,
        &["--json", "upgrade"],
        &extra_env,
    );
    let up: Value = serde_json::from_str(&up_raw).unwrap();
    assert_eq!(up["upgraded"], true);
    assert_eq!(up["targetVersion"], "9.9.9");

    let ver_after = env.run_ok_in(&iso_cli, &env.project_dir, &["--version"], &[]);
    assert_eq!(ver_after.trim(), "playright 9.9.9");
    let sdk_pkg = std::fs::read_to_string(env.runtime_dir.join("sdk").join("test").join("package.json")).unwrap();
    assert!(sdk_pkg.contains("9.9.9"), "expected updated SDK package.json: {sdk_pkg}");
    let skill_txt = std::fs::read_to_string(skills_dir.join("SKILL.md")).unwrap();
    assert!(skill_txt.contains("Upgraded Skill 9.9.9"), "expected updated SKILL.md: {skill_txt}");

    println!("[PASS P6-1] `playright upgrade --check` + SHA-256 tamper rejection + atomic upgrade verified");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p6_2_npm_pack_and_bin_wrapper_lazy_sha256_bootstrap_e2e() {
    let env = Phase6Env::new("npm");
    let workspace = Phase6Env::workspace_root();
    let target = release_target();
    let version = env!("CARGO_PKG_VERSION");
    let tag = format!("v{version}");
    let archive_name = format!("playright-{target}.tar.gz");

    // 1. Package real compiled PlayRight binary + SDK into a release tarball
    let artifacts_dir = env.project_dir.join("rel-artifacts");
    let rel_stage = env.project_dir.join("real-rel-stage");
    std::fs::create_dir_all(&artifacts_dir).unwrap();
    std::fs::create_dir_all(rel_stage.join("bin")).unwrap();
    std::fs::create_dir_all(rel_stage.join("sdk").join("test")).unwrap();
    std::fs::create_dir_all(rel_stage.join("skills").join("playright")).unwrap();

    let bin_path = Path::new(Phase6Env::bin());
    let dst_cli = rel_stage.join("bin").join("playright");
    std::fs::copy(bin_path, &dst_cli).unwrap();
    std::fs::set_permissions(&dst_cli, std::fs::Permissions::from_mode(0o755)).unwrap();

    if cfg!(target_os = "macos") {
        let bin_dir = bin_path.parent().unwrap();
        let wk_src = if bin_dir.join("playright-webkit").is_file() {
            bin_dir.join("playright-webkit")
        } else {
            bin_dir.parent().unwrap().join("playright-webkit")
        };
        if wk_src.is_file() {
            let dst_wk = rel_stage.join("bin").join("playright-webkit");
            std::fs::copy(&wk_src, &dst_wk).unwrap();
            std::fs::set_permissions(&dst_wk, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    let pkg_src = workspace.join("packages").join("test");
    std::fs::copy(
        pkg_src.join("package.json"),
        rel_stage.join("sdk").join("test").join("package.json"),
    )
    .unwrap();
    copy_dir_all(&pkg_src.join("dist"), &rel_stage.join("sdk").join("test").join("dist"));
    copy_dir_all(&pkg_src.join("src"), &rel_stage.join("sdk").join("test").join("src"));
    std::fs::copy(
        workspace.join("skills").join("playright").join("SKILL.md"),
        rel_stage.join("skills").join("playright").join("SKILL.md"),
    )
    .unwrap();

    let rel_tarball = artifacts_dir.join(&archive_name);
    let tar_ok = StdCommand::new("tar")
        .args([
            "-C",
            rel_stage.to_str().unwrap(),
            "-czf",
            rel_tarball.to_str().unwrap(),
            ".",
        ])
        .status()
        .unwrap();
    assert!(tar_ok.success());
    let rel_bytes = std::fs::read(&rel_tarball).unwrap();

    // 2. Verify multi-platform `pack-npm.mjs` builds @playright/cli-* + @playright/test tarballs cleanly
    let npm_dist = env.project_dir.join("npm-dist-out");
    let pack_script = pkg_src.join("scripts").join("pack-npm.mjs");
    let _ = env.run_ok_in(
        Path::new("node"),
        &workspace,
        &[
            pack_script.to_str().unwrap(),
            "--artifacts-dir",
            artifacts_dir.to_str().unwrap(),
            "--out-dir",
            npm_dist.to_str().unwrap(),
            "--version",
            version,
        ],
        &[],
    );
    let manifest_txt = std::fs::read_to_string(npm_dist.join("manifest.json")).unwrap();
    let manifest: Value = serde_json::from_str(&manifest_txt).unwrap();
    let pkgs = manifest["packages"].as_array().unwrap();
    assert_eq!(pkgs.len(), 2, "expected 1 platform pkg + 1 @playright/test pkg: {manifest_txt}");
    for item in pkgs {
        let p = npm_dist.join(item.as_str().unwrap());
        assert!(p.is_file(), "missing packed npm tarball: {p:?}");
    }

    // 3. Start local mock HTTP release server + HTML test target, pack raw `@playright/test`, install offline
    let tamper = Arc::new(AtomicBool::new(false));
    let (srv_url, _srv) =
        start_mock_release_server(archive_name, tag.clone(), rel_bytes, tamper).await;

    let raw_tar_dir = env.project_dir.join("raw-npm-pack");
    std::fs::create_dir_all(&raw_tar_dir).unwrap();
    let npm_pack_out = StdCommand::new("npm")
        .args([
            "pack",
            "--pack-destination",
            raw_tar_dir.to_str().unwrap(),
            "--json",
        ])
        .current_dir(&pkg_src)
        .output()
        .unwrap();
    assert!(
        npm_pack_out.status.success(),
        "npm pack failed: {}",
        String::from_utf8_lossy(&npm_pack_out.stderr)
    );
    let pack_json: Value = serde_json::from_slice(&npm_pack_out.stdout).unwrap();
    let tgz_filename = pack_json[0]["filename"].as_str().unwrap();
    let raw_tgz = raw_tar_dir.join(tgz_filename);

    let consumer_dir = env.project_dir.join("consumer");
    std::fs::create_dir_all(consumer_dir.join("tests")).unwrap();
    std::fs::write(
        consumer_dir.join("package.json"),
        r#"{"name":"consumer-e2e","private":true,"type":"module"}"#,
    )
    .unwrap();
    let npm_inst = StdCommand::new("npm")
        .args([
            "install",
            "--no-audit",
            "--no-fund",
            "--ignore-scripts",
            "--offline",
            raw_tgz.to_str().unwrap(),
        ])
        .current_dir(&consumer_dir)
        .output()
        .unwrap();
    assert!(
        npm_inst.status.success(),
        "offline npm install failed: {}",
        String::from_utf8_lossy(&npm_inst.stderr)
    );

    std::fs::write(
        consumer_dir.join("playright.config.ts"),
        format!(
            r#"import {{ defineConfig }} from '@playright/test';

export default defineConfig({{
  testDir: './tests',
  timeout: 25000,
  workers: 1,
  use: {{
    baseURL: '{srv_url}',
    engine: 'chromium',
  }},
}});
"#
        ),
    )
    .unwrap();
    std::fs::write(
        consumer_dir.join("tests").join("npm-e2e.spec.ts"),
        r#"import { test, expect } from '@playright/test';

test('npm bin wrapper downloads native playright binary and runs E2E test', async ({ page }) => {
  await page.goto('/app');
  await expect(page.locator('#npm-title')).toHaveText('NPM Bootstrap Ready');
});
"#,
    )
    .unwrap();

    // 4. Execute `./node_modules/.bin/playright test --json` with forced lazy SHA-256 vendor download
    let bin_wrapper = consumer_dir.join("node_modules").join(".bin").join("playright");
    let test_raw = env.run_ok_in(
        &bin_wrapper,
        &consumer_dir,
        &["test", "tests/npm-e2e.spec.ts", "--json"],
        &[
            ("PLAYRIGHT_FORCE_VENDOR_DOWNLOAD", "1"),
            ("PLAYRIGHT_RELEASE_BASE_URL", &srv_url),
        ],
    );
    let test_json: Value = serde_json::from_str(&test_raw).unwrap();
    assert_eq!(test_json["stats"]["passed"], 1, "{test_raw}");
    assert_eq!(test_json["stats"]["failed"], 0, "{test_raw}");

    let vendored_bin = consumer_dir
        .join("node_modules")
        .join("@playright")
        .join("test")
        .join(".vendor")
        .join(format!("{tag}-{target}"))
        .join("bin")
        .join("playright");
    assert!(
        vendored_bin.is_file(),
        "expected lazy SHA-256 downloaded vendor binary at {vendored_bin:?}"
    );

    let _ = env.run_ok_in(&bin_wrapper, &consumer_dir, &["daemon", "stop"], &[]);
    println!(
        "[PASS P6-2] `pack-npm.mjs` + offline `@playright/test` install + lazy SHA-256 wrapper bootstrap -> 1/1 E2E passed"
    );
}
