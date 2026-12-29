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
    shared_daemon: bool,
    _shared_guard: crate::common::SharedTestGuard,
}

impl Phase6Env {
    fn new(name: &str) -> Self {
        let guard = crate::common::shared_test_guard();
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
            shared_daemon: false,
            _shared_guard: guard,
        }
    }

    #[cfg(unix)]
    fn with_shared_daemon(name: &str) -> Self {
        let (runtime_dir, guard) = crate::common::acquire_shared_daemon_runtime_dir();
        let project_dir = crate::common::unique_temp_dir("pr6", name);
        std::fs::create_dir_all(project_dir.join("tests")).unwrap();
        Self {
            runtime_dir,
            project_dir,
            shared_daemon: true,
            _shared_guard: guard,
        }
    }

    #[cfg(not(unix))]
    fn with_shared_daemon(name: &str) -> Self {
        Self::new(name)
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
            .env_remove("PLAYRIGHT_BINARY_PATH")
            .env_remove("PLAYRIGHT_JS_RUNTIME");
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
        if self.shared_daemon {
            let _ = std::fs::remove_dir_all(&self.project_dir);
        } else {
            if self.runtime_dir.join("playrightd.sock").exists()
                || self.runtime_dir.join("playrightd.pid").exists()
            {
                let _ = self.run_in_dir(
                    Path::new(Self::bin()),
                    &self.project_dir,
                    &["daemon", "stop"],
                    &[],
                );
            }
            if let Some(parent) = self.runtime_dir.parent() {
                let _ = std::fs::remove_dir_all(parent);
            }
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
            format!("# generated checksums\n{digest}  {archive_name}\n").into_bytes(),
        )
    } else if target_path == arc_path_a || target_path == arc_path_b {
        ("200 OK", "application/gzip", tgz_bytes)
    } else if target_path == "/app" {
        let cookie_line = req
            .lines()
            .find(|l| l.len() > 7 && l[..7].eq_ignore_ascii_case("cookie:"))
            .map(|l| l[7..].trim())
            .unwrap_or("");
        let has_auth = cookie_line.contains("auth_sess=seeded42");
        (
            "200 OK",
            "text/html; charset=utf-8",
            format!(
                r#"<!doctype html>
<html>
<head><title>App</title></head>
<body>
  <h1 id="npm-title">NPM Bootstrap Ready</h1>
  <div id="auth-state">{auth_state}</div>
  <div id="ls-state"></div>
  <input id="file-in" type="file" />
  <div id="file-out">none</div>
  <script>
    document.getElementById('ls-state').textContent = localStorage.getItem('user_pref') || 'empty';
    document.getElementById('file-in').addEventListener('change', (e) => {{
      const f = e.target.files && e.target.files[0];
      document.getElementById('file-out').textContent = f ? ('uploaded:' + f.name) : 'none';
    }});
  </script>
</body>
</html>"#,
                auth_state = if has_auth { "authed" } else { "anon" }
            )
            .into_bytes(),
        )
    } else if target_path == "/delayed-dom" {
        (
            "200 OK",
            "text/html; charset=utf-8",
            br#"<!doctype html>
<html>
<head><title>Delayed DOM</title></head>
<body>
  <div id="root">loading</div>
  <script>
    setTimeout(() => {
      const btn = document.createElement('button');
      btn.id = 'delayed-btn';
      btn.textContent = 'Ready After 1800ms';
      document.getElementById('root').appendChild(btn);
    }, 1800);
  </script>
</body>
</html>"#
                .to_vec(),
        )
    } else if target_path == "/no-title-slow-img" {
        (
            "200 OK",
            "text/html; charset=utf-8",
            br#"<!doctype html>
<html>
<body>
  <h1 id="ready-h1">Parsed With No Title</h1>
  <img src="/slow-img" alt="pending" />
</body>
</html>"#
                .to_vec(),
        )
    } else if target_path == "/slow-img" {
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        ("200 OK", "image/gif", b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff!\xf9\x04\x01\x00\x00\x00\x00,\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02D\x01\x00;".to_vec())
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
        r#"{"name":"@crewkit/playright","version":"9.9.9"}"#,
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

    // 4. Verify `upgrade` refuses downgrade when `latest` returns an older version (0.0.1)
    let older_tamper = Arc::new(AtomicBool::new(false));
    let (older_srv, _older_handle) = start_mock_release_server(
        format!("playright-{target}.tar.gz"),
        "v0.0.1".to_string(),
        Vec::new(),
        older_tamper,
    )
    .await;
    let older_api = format!("{older_srv}/api/latest");
    let older_raw = env.run_ok_in(
        &iso_cli,
        &env.project_dir,
        &["--json", "upgrade", "--check"],
        &[
            ("PLAYRIGHT_BIN_DIR", bin_dir.to_str().unwrap()),
            ("PLAYRIGHT_SKILLS_DIR", skills_dir.to_str().unwrap()),
            ("PLAYRIGHT_RELEASE_API_URL", older_api.as_str()),
            ("PLAYRIGHT_RELEASE_BASE_URL", older_srv.as_str()),
        ],
    );
    let older_chk: Value = serde_json::from_str(&older_raw).unwrap();
    assert_eq!(
        older_chk["updateAvailable"], false,
        "older release v0.0.1 must not trigger downgrade: {older_raw}"
    );

    // 5. Verify SHA-256 mismatch aborts upgrade and leaves original binary untouched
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

    // 6. Verify unsafe @ URL authority rejection
    let bad_url_out = env.run_in_dir(
        &iso_cli,
        &env.project_dir,
        &["upgrade"],
        &[
            ("PLAYRIGHT_BIN_DIR", bin_dir.to_str().unwrap()),
            ("PLAYRIGHT_SKILLS_DIR", skills_dir.to_str().unwrap()),
            ("PLAYRIGHT_RELEASE_API_URL", "http://127.0.0.1:80@evil.example/api"),
            ("PLAYRIGHT_RELEASE_BASE_URL", base_dl.as_str()),
        ],
    );
    assert!(!bad_url_out.status.success());

    // 7. Restore valid SHA256SUMS and perform real atomic upgrade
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
    let sdk_pkg =
        std::fs::read_to_string(env.runtime_dir.join("sdk").join("test").join("package.json"))
            .unwrap();
    assert!(sdk_pkg.contains("9.9.9"), "expected updated SDK package.json: {sdk_pkg}");
    let skill_txt = std::fs::read_to_string(skills_dir.join("SKILL.md")).unwrap();
    assert!(
        skill_txt.contains("Upgraded Skill 9.9.9"),
        "expected updated SKILL.md: {skill_txt}"
    );

    println!("[PASS P6-1] `playright upgrade --check`, no-downgrade, URL/SHA-256 tamper rejection, and atomic install verified");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p6_2_crewkit_npm_pack_soft_resolve_pure_node_and_vendor_bootstrap_e2e() {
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

    // Stage thin regular-file executable wrappers that exec the real compiled binaries so we
    // exercise the exact compiled CLI end-to-end without 7x gzip/ungzip of the ~150 MB debug binary.
    let sh_single_quote = |p: &Path| -> String {
        format!("'{}'", p.to_string_lossy().replace('\'', "'\\''"))
    };
    let bin_path = Path::new(Phase6Env::bin());
    let dst_cli = rel_stage.join("bin").join("playright");
    std::fs::write(
        &dst_cli,
        format!("#!/bin/sh\nexec {} \"$@\"\n", sh_single_quote(bin_path)),
    )
    .unwrap();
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
            std::fs::write(
                &dst_wk,
                format!("#!/bin/sh\nexec {} \"$@\"\n", sh_single_quote(&wk_src)),
            )
            .unwrap();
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

    // 2. Verify multi-platform `pack-npm.mjs` builds `@crewkit/playright-*` + `@crewkit/playright` tarballs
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
    assert_eq!(
        pkgs.len(),
        2,
        "expected 1 @crewkit/playright-* pkg + 1 @crewkit/playright pkg: {manifest_txt}"
    );
    let mut plat_tgz: Option<PathBuf> = None;
    let mut main_tgz: Option<PathBuf> = None;
    for item in pkgs {
        let name = item.as_str().unwrap();
        let p = npm_dist.join(name);
        assert!(p.is_file(), "missing packed npm tarball: {p:?}");
        if name.contains("darwin-") || name.contains("linux-") {
            plat_tgz = Some(p);
        } else {
            main_tgz = Some(p);
        }
    }
    let plat_tgz = plat_tgz.unwrap();
    let main_tgz = main_tgz.unwrap();

    let main_tgz_list = StdCommand::new("tar")
        .args(["-tzf", main_tgz.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(main_tgz_list.status.success());
    let main_tgz_entries = String::from_utf8_lossy(&main_tgz_list.stdout);
    for required_member in [
        "package/README.md",
        "package/LICENSE",
        "package/test.js",
        "package/test.d.ts",
        "package/bin/playright.mjs",
    ] {
        assert!(
            main_tgz_entries.lines().any(|l| l.trim() == required_member),
            "main npm tarball missing {required_member}:\n{main_tgz_entries}"
        );
    }

    let tamper = Arc::new(AtomicBool::new(false));
    let (srv_url, _srv) =
        start_mock_release_server(archive_name, tag.clone(), rel_bytes, Arc::clone(&tamper)).await;

    // 3. Consumer A: offline install of BOTH `@crewkit/playright` AND `@crewkit/playright-<platform>`
    //    Verifies soft-resolve works with ZERO downloads AND runs under pure Node.js inside node_modules/!
    let soft_consumer = env.project_dir.join("consumer-soft");
    std::fs::create_dir_all(soft_consumer.join("tests")).unwrap();
    std::fs::write(
        soft_consumer.join("package.json"),
        r#"{"name":"consumer-soft","private":true,"type":"module"}"#,
    )
    .unwrap();
    let soft_inst = StdCommand::new("npm")
        .args([
            "install",
            "--no-audit",
            "--no-fund",
            "--ignore-scripts",
            "--offline",
            plat_tgz.to_str().unwrap(),
            main_tgz.to_str().unwrap(),
        ])
        .current_dir(&soft_consumer)
        .output()
        .unwrap();
    assert!(
        soft_inst.status.success(),
        "offline @crewkit/playright + platform pkg install failed: {}",
        String::from_utf8_lossy(&soft_inst.stderr)
    );
    let installed_main_pkg: Value = serde_json::from_str(
        &std::fs::read_to_string(
            soft_consumer
                .join("node_modules")
                .join("@crewkit")
                .join("playright")
                .join("package.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(installed_main_pkg["publishConfig"]["access"], "public");

    std::fs::write(
        soft_consumer.join("playright.config.ts"),
        format!(
            r#"import {{ defineConfig }} from '@crewkit/playright';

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
        soft_consumer.join("tests").join("helper.ts"),
        "export const EXPECTED_TITLE = 'NPM Bootstrap Ready';\n",
    )
    .unwrap();
    std::fs::write(
        soft_consumer.join("tests").join("pure-node.spec.ts"),
        r#"import { test, expect } from '@crewkit/playright/test';
import { EXPECTED_TITLE } from './helper';

test('pure Node.js executes @crewkit/playright/test + extensionless helper + toThrow', async ({ page }) => {
  process.stdout.write('unterminated-prefix-');
  expect(() => {
    throw new TypeError('bad arg');
  }).toThrow(TypeError);
  expect(() => {
    throw new Error('plain');
  }).not.toThrow(TypeError);
  expect(new Set(['alpha', 'beta'])).toContain('alpha');
  await page.goto('/app');
  await expect(page.locator('#npm-title')).toHaveText(EXPECTED_TITLE);
});
"#,
    )
    .unwrap();

    // Add a pnpm-style non-symlink shell shim directory on PATH to prove zero fork-bomb recursion
    let pnpm_shim_dir = env.project_dir.join("pnpm-shim-bin");
    std::fs::create_dir_all(&pnpm_shim_dir).unwrap();
    let soft_bin = soft_consumer.join("node_modules").join(".bin").join("playright");
    let node_path_env = format!(
        "{}:{}",
        pnpm_shim_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    std::fs::write(
        pnpm_shim_dir.join("playright"),
        format!("#!/bin/sh\nexec \"{}\" \"$@\"\n", soft_bin.display()),
    )
    .unwrap();
    std::fs::set_permissions(
        pnpm_shim_dir.join("playright"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();

    // Pure Node.js run inside node_modules/@crewkit/playright + zero network download URL set!
    let soft_raw = env.run_ok_in(
        &soft_bin,
        &soft_consumer,
        &["test", "tests/pure-node.spec.ts", "--json"],
        &[
            ("PLAYRIGHT_JS_RUNTIME", "node"),
            ("PATH", &node_path_env),
        ],
    );
    let soft_json: Value = serde_json::from_str(&soft_raw).unwrap();
    assert_eq!(soft_json["stats"]["passed"], 1, "{soft_raw}");
    assert_eq!(soft_json["stats"]["failed"], 0, "{soft_raw}");
    let _ = env.run_ok_in(&soft_bin, &soft_consumer, &["daemon", "stop"], &[]);

    // Also test `@crewkit/playright upgrade` refuses in-place mutation under node_modules.
    // Place the real binary at the installed optional package path (hard link when same FS,
    // copy fallback) so `std::env::current_exe()` resolves inside `node_modules/`.
    let plat_pkg_short = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "playright-darwin-arm64",
        ("macos", "x86_64") => "playright-darwin-x64",
        ("linux", "aarch64") => "playright-linux-arm64",
        _ => "playright-linux-x64",
    };
    let installed_plat_bin = soft_consumer
        .join("node_modules")
        .join("@crewkit")
        .join(plat_pkg_short)
        .join("bin")
        .join("playright");
    let _ = std::fs::remove_file(&installed_plat_bin);
    if std::fs::hard_link(bin_path, &installed_plat_bin).is_err() {
        std::fs::copy(bin_path, &installed_plat_bin).unwrap();
        std::fs::set_permissions(&installed_plat_bin, std::fs::Permissions::from_mode(0o755))
            .unwrap();
    }
    let upg_refused = env.run_in_dir(&soft_bin, &soft_consumer, &["upgrade"], &[]);
    assert!(
        !upg_refused.status.success(),
        "npx playright upgrade must refuse mutating node_modules in-place"
    );

    // 4. Consumer B: `@crewkit/playright` WITHOUT platform optional package -> tests tamper rejection + lazy SHA-256 vendor bootstrap
    let vendor_consumer = env.project_dir.join("consumer-vendor");
    std::fs::create_dir_all(vendor_consumer.join("tests")).unwrap();
    std::fs::write(
        vendor_consumer.join("package.json"),
        r#"{"name":"consumer-vendor","private":true,"type":"module"}"#,
    )
    .unwrap();
    let vend_inst = StdCommand::new("npm")
        .args([
            "install",
            "--no-audit",
            "--no-fund",
            "--ignore-scripts",
            "--offline",
            "--omit=optional",
            main_tgz.to_str().unwrap(),
        ])
        .current_dir(&vendor_consumer)
        .output()
        .unwrap();
    assert!(
        vend_inst.status.success(),
        "offline @crewkit/playright install (--omit=optional) failed: {}",
        String::from_utf8_lossy(&vend_inst.stderr)
    );
    let vend_bin = vendor_consumer.join("node_modules").join(".bin").join("playright");

    tamper.store(true, Ordering::Release);
    let js_tamper_out = env.run_in_dir(
        &vend_bin,
        &vendor_consumer,
        &["--version"],
        &[
            ("PLAYRIGHT_FORCE_VENDOR_DOWNLOAD", "1"),
            ("PLAYRIGHT_RELEASE_BASE_URL", &srv_url),
        ],
    );
    assert!(
        !js_tamper_out.status.success(),
        "playright.mjs vendor bootstrap must reject tampered SHA256SUMS"
    );

    tamper.store(false, Ordering::Release);
    // Also prove non-node_modules wrapper shim on PATH alongside `--omit=optional` cannot fork-bomb!
    let vend_shim_dir = env.project_dir.join("vend-shim-bin");
    std::fs::create_dir_all(&vend_shim_dir).unwrap();
    std::fs::write(
        vend_shim_dir.join("playright"),
        format!("#!/bin/sh\nexec \"{}\" \"$@\"\n", vend_bin.display()),
    )
    .unwrap();
    std::fs::set_permissions(
        vend_shim_dir.join("playright"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let vend_path_env = format!(
        "{}:{}",
        vend_shim_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let shim_probe = env.run_in_dir(
        &vend_bin,
        &vendor_consumer,
        &["--version"],
        &[("PLAYRIGHT_RESOLVING_SYSTEM_BIN", "1")],
    );
    assert_eq!(
        shim_probe.status.code(),
        Some(2),
        "playright.mjs must abort immediately with exit 2 on PLAYRIGHT_RESOLVING_SYSTEM_BIN=1"
    );

    let vend_ver = env.run_ok_in(
        &vend_bin,
        &vendor_consumer,
        &["--version"],
        &[
            ("PLAYRIGHT_FORCE_VENDOR_DOWNLOAD", "1"),
            ("PLAYRIGHT_RELEASE_BASE_URL", &srv_url),
            ("PATH", &vend_path_env),
        ],
    );
    assert_eq!(vend_ver.trim(), format!("playright {version}"));

    // Without PLAYRIGHT_FORCE_VENDOR_DOWNLOAD, `vend-shim-bin` on PATH triggers `tryResolveSystemBinary()` first
    let no_force_ver = env.run_ok_in(
        &vend_bin,
        &vendor_consumer,
        &["--version"],
        &[
            ("PLAYRIGHT_RELEASE_BASE_URL", &srv_url),
            ("PATH", &vend_path_env),
        ],
    );
    assert_eq!(no_force_ver.trim(), format!("playright {version}"));

    let vendored_bin = vendor_consumer
        .join("node_modules")
        .join("@crewkit")
        .join("playright")
        .join(".vendor")
        .join(format!("{tag}-{target}"))
        .join("bin")
        .join("playright");
    assert!(
        vendored_bin.is_file(),
        "expected lazy SHA-256 downloaded vendor binary at {vendored_bin:?}"
    );

    println!(
        "[PASS P6-2] `pack-npm.mjs` (@crewkit/playright*), soft-resolve + pure Node.js node_modules execution + tamper-checked lazy SHA-256 fallback passed"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p6_3_codemod_full_playwright_project_migration_storage_state_and_relative_upload() {
    let env = Phase6Env::with_shared_daemon("codemod");
    let archive_name = format!("playright-{}.tar.gz", release_target());
    let (base_url, _srv) =
        start_mock_release_server(archive_name, "v0.0.0".into(), Vec::new(), Arc::new(AtomicBool::new(false))).await;

    let legacy = env.project_dir.join("pw-app");
    std::fs::create_dir_all(legacy.join("tests")).unwrap();
    std::fs::create_dir_all(legacy.join("fixtures")).unwrap();
    std::fs::create_dir_all(legacy.join(".github").join("workflows")).unwrap();
    std::fs::write(legacy.join("fixtures").join("hello.txt"), "hello crewkit").unwrap();

    std::fs::write(
        legacy.join("package.json"),
        r#"{
  "name": "pw-app",
  "private": true,
  "type": "module",
  "exports": {
    ".": {
      "types": "./dist/index.d.ts",
      "import": "./dist/index.js",
      "default": "./dist/index.js"
    }
  },
  "scripts": {
    "test:e2e": "npx playwright test --reporter=list",
    "test:install": "npx playwright install --with-deps webkit && echo ready"
  },
  "devDependencies": {
    "@playwright/test": "^1.49.0"
  }
}
"#,
    )
    .unwrap();

    std::fs::write(
        legacy.join(".github").join("workflows").join("e2e.yml"),
        r#"name: E2E
on: [push]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - run: "npx playwright install --with-deps && npx playwright test"
"#,
    )
    .unwrap();

    std::fs::write(legacy.join(".gitignore"), "node_modules/\n/test-results/\n").unwrap();

    let state_file = legacy.join("auth-state.json");
    std::fs::write(
        &state_file,
        serde_json::to_string_pretty(&serde_json::json!({
            "cookies": [{
                "name": "auth_sess",
                "value": "seeded42",
                "domain": "127.0.0.1",
                "path": "/",
                "httpOnly": false,
                "secure": false,
                "sameSite": "Lax"
            }],
            "origins": [{
                "origin": base_url,
                "localStorage": [{ "name": "user_pref", "value": "compact-dark" }]
            }]
        }))
        .unwrap(),
    )
    .unwrap();

    std::fs::write(
        legacy.join("playwright.config.ts"),
        format!(
            r#"import {{ defineConfig, devices }} from '@playwright/test';

export default defineConfig({{
  testDir: './tests',
  workers: 1,
  use: {{
    baseURL: '{base_url}',
    storageState: '{}',
  }},
  projects: [
    {{ name: 'chromium', use: {{ ...devices['Desktop Chrome'] }} }},
  ],
}});
"#,
            state_file.display()
        ),
    )
    .unwrap();

    std::fs::write(
        legacy.join("tests").join("migrated.spec.ts"),
        r#"import { test, expect } from '@playwright/test';

test('codemod repo honors one-shot storageState, multi-tab addInitScript & relative upload', async ({ context, page }) => {
  await page.goto('/app');
  await expect(page).not.toHaveTitle('Login Failed');
  await expect(page.locator('#auth-state')).toHaveText('authed');
  await expect(page.locator('#ls-state')).toHaveText('compact-dark');

  // Verify storageState seeding did NOT pollute window.sessionStorage and stays cleared after logout
  expect(await page.evaluate(() => window.sessionStorage.length)).toBe(0);
  await page.evaluate(() => {
    window.localStorage.clear();
    window.sessionStorage.clear();
  });
  await page.reload();
  await expect(page.locator('#ls-state')).toHaveText('empty');

  const p2 = await context.newPage();
  await p2.goto('/app');
  await expect(p2.locator('#ls-state')).toHaveText('empty');

  // Verify page-scoped async(arg)=>... initScript + context-scoped propagation to open tab
  await page.addInitScript(async(v) => {
    (window as unknown as Record<string, string>).__prPageOnly = v;
  }, 'p1-only');
  await context.addInitScript((v) => {
    (window as unknown as Record<string, string>).__prCtxWide = v;
  }, 'ctx-all');
  await page.reload();
  await p2.reload();
  expect(await page.evaluate(() => (window as unknown as Record<string, string>).__prPageOnly)).toBe('p1-only');
  expect(await page.evaluate(() => (window as unknown as Record<string, string>).__prCtxWide)).toBe('ctx-all');
  expect(await p2.evaluate(() => (window as unknown as Record<string, string>).__prPageOnly ?? null)).toBeNull();
  expect(await p2.evaluate(() => (window as unknown as Record<string, string>).__prCtxWide)).toBe('ctx-all');

  await page.locator('#file-in').setInputFiles('./fixtures/hello.txt');
  await expect(page.locator('#file-out')).toHaveText('uploaded:hello.txt');
});
"#,
    )
    .unwrap();

    // Dry-run first must leave files untouched
    let dry_raw = env.run_ok_in(
        Path::new(Phase6Env::bin()),
        &env.project_dir,
        &["codemod", legacy.to_str().unwrap(), "--dry-run", "--json"],
        &[],
    );
    let dry: Value = serde_json::from_str(&dry_raw).unwrap();
    assert_eq!(dry["dryRun"], true);
    assert!(!legacy.join("playright.config.ts").exists());

    // Real codemod execution (`playright codemod <dir> --json`)
    let res_raw = env.run_ok_in(
        Path::new(Phase6Env::bin()),
        &env.project_dir,
        &["codemod", legacy.to_str().unwrap(), "--json"],
        &[],
    );
    let res: Value = serde_json::from_str(&res_raw).unwrap();
    assert_eq!(res["transform"], "playwright-to-playright");
    assert!(res["createdConfig"].as_str().is_some());
    assert!(res["updatedPackageJson"].as_str().is_some());
    assert_eq!(res["updatedWorkflows"].as_array().unwrap().len(), 1);
    assert!(res["updatedGitignore"].as_str().is_some());

    let pkg_raw_after = std::fs::read_to_string(legacy.join("package.json")).unwrap();
    let pkg_after: Value = serde_json::from_str(&pkg_raw_after).unwrap();
    assert!(pkg_after["devDependencies"].get("@crewkit/playright").is_some());
    assert!(pkg_after["devDependencies"].get("@playwright/test").is_none());
    assert_eq!(pkg_after["scripts"]["test:e2e"], "playright test --reporter=list");
    assert_eq!(pkg_after["scripts"]["test:install"], "playright install webkit && echo ready");
    // Preserve exact `"exports"` condition order (`types` -> `import` -> `default`)!
    let idx_types = pkg_raw_after.find("\"types\"").unwrap();
    let idx_import = pkg_raw_after.find("\"import\"").unwrap();
    let idx_default = pkg_raw_after.find("\"default\"").unwrap();
    assert!(idx_types < idx_import && idx_import < idx_default, "{pkg_raw_after}");
    assert!(
        !legacy.join("playwright.config.ts").exists(),
        "codemod without --keep-playwright must remove legacy playwright.config.ts"
    );

    let wf_after =
        std::fs::read_to_string(legacy.join(".github").join("workflows").join("e2e.yml")).unwrap();
    assert!(
        wf_after.contains("- run: \"npx @crewkit/playright install chromium && npx @crewkit/playright test\""),
        "workflow rewrite truncated chained command or quote:\n{wf_after}"
    );

    let gi_after = std::fs::read_to_string(legacy.join(".gitignore")).unwrap();
    assert!(gi_after.contains(".playright/"));
    assert_eq!(gi_after.matches("test-results/").count(), 1);

    // Run `playright test --json` on the freshly codemodded project under pure Node.js
    let test_raw = env.run_ok_in(
        Path::new(Phase6Env::bin()),
        &legacy,
        &["test", "--json"],
        &[("PLAYRIGHT_JS_RUNTIME", "node")],
    );
    let test_json: Value = serde_json::from_str(&test_raw).unwrap();
    assert_eq!(test_json["stats"]["passed"], 1, "{test_raw}");
    assert_eq!(test_json["stats"]["failed"], 0, "{test_raw}");

    // Also test CommonJS `playwright.config.cjs` translation (`module.exports`, `const { a: b }`, `__dirname`)
    let cjs_repo = env.project_dir.join("pw-cjs");
    std::fs::create_dir_all(&cjs_repo).unwrap();
    std::fs::write(
        cjs_repo.join("playwright.config.cjs"),
        r#"const path = require('path');
const { defineConfig: pwDefine } = require('@playwright/test');
module.exports = pwDefine({
  testDir: path.join(__dirname, 'tests'),
});
"#,
    )
    .unwrap();
    let _ = env.run_ok_in(
        Path::new(Phase6Env::bin()),
        &env.project_dir,
        &["codemod", "config", cjs_repo.to_str().unwrap()],
        &[],
    );
    let cjs_migrated = std::fs::read_to_string(cjs_repo.join("playright.config.ts")).unwrap();
    assert!(cjs_migrated.contains("defineConfig as pwDefine"));
    assert!(cjs_migrated.contains("createRequire as __prCreateRequire"));
    assert!(cjs_migrated.contains("export default pwDefine"));

    println!(
        "[PASS P6-3] `playright codemod` (preserve_order, CJS, workflows, config cleanup) & one-shot storageState + multi-tab addInitScript E2E passed"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p6_4_daemon_rpc_resilience_pid_safety_and_webkit_long_wait() {
    use playright_protocol::framing::{read_frame, send_handshake, WireFormat};
    use playright_protocol::{Command, ErrorCode, ResponseStatus, RpcRequest, RpcResponse, PROTOCOL_VERSION};
    use tokio::io::AsyncWriteExt;

    async fn write_raw_frame<W: tokio::io::AsyncWrite + Unpin>(
        writer: &mut W,
        payload: &[u8],
    ) -> std::io::Result<()> {
        writer.write_all(&(payload.len() as u32).to_le_bytes()).await?;
        writer.write_all(payload).await?;
        writer.flush().await
    }

    let env = Phase6Env::new("resilience");
    let cli = Path::new(Phase6Env::bin());
    let archive_name = format!("playright-{}.tar.gz", release_target());
    let (base_url, _srv) =
        start_mock_release_server(archive_name, "v0.0.0".into(), Vec::new(), Arc::new(AtomicBool::new(false))).await;

    // 1. Safe `stop_daemon_cleanly`: stale PID pointing to a live unrelated process MUST NOT be killed
    //    when daemon-instance.lock is NOT held!
    let mut unrelated = StdCommand::new("cat")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let unrelated_pid = unrelated.id();
    let pid_file = env.runtime_dir.join("playrightd.pid");
    std::fs::write(&pid_file, unrelated_pid.to_string()).unwrap();

    let _ = env.run_in_dir(cli, &env.project_dir, &["daemon", "stop"], &[]);
    assert!(
        unrelated.try_wait().unwrap().is_none(),
        "playright daemon stop MUST NOT kill unrelated process matching stale PID!"
    );
    assert!(!pid_file.exists(), "stale pid file should be removed");
    let _ = unrelated.kill();
    let _ = unrelated.wait();

    // 2. Persistent UDS socket stays open on `InvalidRequest` AND `ProtocolVersionMismatch`
    let _ = env.run_ok_in(cli, &env.project_dir, &["daemon", "start"], &[]);
    let sock_path = env.runtime_dir.join("playrightd.sock");
    let mut stream = tokio::net::UnixStream::connect(&sock_path).await.unwrap();
    send_handshake(&mut stream, WireFormat::Json).await.unwrap();

    let bad_args = br#"{"protocol_version":1,"request_id":10,"session_id":"default","command":{"type":"click","args":{"x":"bad"}}}"#;
    write_raw_frame(&mut stream, bad_args).await.unwrap();
    let r1: RpcResponse = read_frame(&mut stream, WireFormat::Json).await.unwrap().unwrap();
    assert_eq!(r1.status, ResponseStatus::Error);
    assert_eq!(r1.error.unwrap().code, ErrorCode::InvalidRequest);

    let bad_ver = br#"{"protocol_version":999,"request_id":11,"session_id":"default","command":{"type":"status"}}"#;
    write_raw_frame(&mut stream, bad_ver).await.unwrap();
    let r2: RpcResponse = read_frame(&mut stream, WireFormat::Json).await.unwrap().unwrap();
    assert_eq!(r2.status, ResponseStatus::Error);
    assert_eq!(r2.error.unwrap().code, ErrorCode::ProtocolVersionMismatch);

    // Same persistent socket must still serve Status cleanly!
    let status_req = serde_json::to_vec(&RpcRequest {
        protocol_version: PROTOCOL_VERSION,
        request_id: 12,
        session_id: "default".to_string(),
        client_pid: None,
        command: Command::Status,
    })
    .unwrap();
    write_raw_frame(&mut stream, &status_req).await.unwrap();
    let r3: RpcResponse = read_frame(&mut stream, WireFormat::Json).await.unwrap().unwrap();
    assert_eq!(r3.status, ResponseStatus::Ok, "socket dropped on decode error!");
    drop(stream);

    // 3. CLI `--forbid-only` rejects `describe.only` even when empty
    let forbid_proj = env.project_dir.join("forbid-proj");
    std::fs::create_dir_all(forbid_proj.join("tests")).unwrap();
    std::fs::write(
        forbid_proj.join("tests").join("only.spec.ts"),
        "import { test } from '@crewkit/playright';\ntest.describe.only('empty', () => {});\n",
    )
    .unwrap();
    let forbid_out = env.run_in_dir(cli, &forbid_proj, &["test", "--forbid-only"], &[]);
    assert!(!forbid_out.status.success(), "--forbid-only must reject empty describe.only");

    // 4. Dual-OS (WebKit on macOS, Chromium on Linux): `> 1,500ms` delayed element wait + `not.toHaveTitle` with no `<title>` & slow image
    let target_engine = if cfg!(target_os = "macos") {
        "webkit"
    } else {
        "chromium"
    };
    {
        let wk_proj = env.project_dir.join("wk-long");
        std::fs::create_dir_all(wk_proj.join("tests")).unwrap();
        std::fs::write(
            wk_proj.join("playright.config.ts"),
            format!(
                "import {{ defineConfig }} from '@crewkit/playright';\nexport default defineConfig({{ testDir: './tests', workers: 1, use: {{ baseURL: '{base_url}', engine: '{target_engine}' }} }});\n"
            ),
        )
        .unwrap();
        std::fs::write(
            wk_proj.join("tests").join("wk-wait.spec.ts"),
            r#"import { test, expect } from '@crewkit/playright';

test('Engine waits past 1500ms and handles empty-title slow subresources', async ({ page }) => {
  await page.goto('/delayed-dom');
  await expect(page.locator('#delayed-btn')).toBeVisible({ timeout: 5000 });
  await page.goto('/no-title-slow-img');
  await expect(page).not.toHaveTitle('Login Failed', { timeout: 1000 });
});
"#,
        )
        .unwrap();
        let wk_raw = env.run_ok_in(
            cli,
            &wk_proj,
            &["test", "--engine", target_engine, "--json"],
            &[],
        );
        let wk_json: Value = serde_json::from_str(&wk_raw).unwrap();
        assert_eq!(wk_json["stats"]["passed"], 1, "{wk_raw}");
        assert_eq!(wk_json["stats"]["failed"], 0, "{wk_raw}");
    }

    let _ = env.run_ok_in(cli, &env.project_dir, &["daemon", "stop"], &[]);
    println!("[PASS P6-4] PID-safe stop, persistent RPC errors, --forbid-only, and WebKit >1500ms wait verified");
}
