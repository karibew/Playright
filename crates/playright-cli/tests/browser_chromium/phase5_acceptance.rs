use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use playright_cdp::launcher::{
    discover_chrome_binary_for_mode, PINNED_CHROME_HEADLESS_SHELL_VERSION,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);

struct Phase5Env {
    runtime_dir: PathBuf,
    project_dir: PathBuf,
    shared_daemon: bool,
    _shared_guard: crate::common::SharedTestGuard,
}

impl Phase5Env {
    fn new(name: &str) -> Self {
        let guard = crate::common::shared_test_guard();
        let id = ENV_COUNTER.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!("pr5-{name}-{}-{id}", std::process::id()));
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
        let project_dir = crate::common::unique_temp_dir("pr5", name);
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

    fn link_sdk(&self) {
        let nm = self.project_dir.join("node_modules").join("@playright");
        std::fs::create_dir_all(&nm).unwrap();
        let sdk_src = Self::workspace_root().join("packages").join("test");
        let link_dst = nm.join("test");
        if !link_dst.exists() {
            #[cfg(unix)]
            std::os::unix::fs::symlink(&sdk_src, &link_dst).unwrap();
        }
    }

    fn run_in_dir(&self, dir: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
        let mut cmd = StdCommand::new(Self::bin());
        cmd.args(args)
            .current_dir(dir)
            .env("PLAYRIGHT_RUNTIME_DIR", &self.runtime_dir)
            .env("PLAYRIGHT_MAX_HOT_TABS", "4")
            .env_remove("PLAYRIGHT_SESSION")
            .env_remove("AGENT_SESSION_ID")
            .env_remove("CLAUDE_SESSION_ID")
            .env_remove("CODEX_THREAD_ID");
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().expect("failed to execute playright")
    }

    fn run_ok_in(&self, dir: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> String {
        let out = self.run_in_dir(dir, args, extra_env);
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        assert!(
            out.status.success(),
            "playright {:?} failed:\nstdout:\n{stdout}\nstderr:\n{stderr}",
            args
        );
        stdout
    }
}

impl Drop for Phase5Env {
    fn drop(&mut self) {
        if self.shared_daemon {
            let _ = std::fs::remove_dir_all(&self.project_dir);
        } else {
            if self.runtime_dir.join("playrightd.sock").exists()
                || self.runtime_dir.join("playrightd.pid").exists()
            {
                let _ = self.run_in_dir(&self.project_dir, &["daemon", "stop"], &[]);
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

fn cft_platform_key() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "mac-arm64",
        ("macos", "x86_64") => "mac-x64",
        _ => "linux64",
    }
}

/// Version the mock serves as Chrome for Testing's current "Stable" channel. It
/// deliberately differs from the build pinned by this PlayRight release.
const MOCK_CFT_STABLE_VERSION: &str = "139.0.7258.0";

async fn handle_mock_cft_conn(
    mut sock: TcpStream,
    stable_manifest_json: Vec<u8>,
    pinned_manifest_json: Vec<u8>,
    zip_bytes: Vec<u8>,
) {
    let mut buf = [0u8; 4096];
    let n = match sock.read(&mut buf).await {
        Ok(n) if n > 0 => n,
        _ => return,
    };
    let req = String::from_utf8_lossy(&buf[..n]);
    let path = req
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .unwrap_or("/");

    let pinned_path = format!("/{PINNED_CHROME_HEADLESS_SHELL_VERSION}.json");
    let (status, ctype, body) = match path {
        "/last-known-good-versions-with-downloads.json" => {
            ("200 OK", "application/json", stable_manifest_json)
        }
        p if p == pinned_path => ("200 OK", "application/json", pinned_manifest_json),
        "/chrome-headless-shell.zip" => ("200 OK", "application/zip", zip_bytes),
        _ => ("404 Not Found", "text/plain", b"not found".to_vec()),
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

async fn start_mock_cft_server(zip_bytes: Vec<u8>) -> (String, ServerHandle) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let zip_sha: String = Sha256::digest(&zip_bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let downloads = json!({
        "chrome-headless-shell": [
            {
                "platform": cft_platform_key(),
                "url": format!("http://127.0.0.1:{port}/chrome-headless-shell.zip"),
                "sha256": zip_sha,
            }
        ]
    });
    // Shape of last-known-good-versions-with-downloads.json
    let stable_manifest = serde_json::to_vec(&json!({
        "channels": {
            "Stable": {
                "version": MOCK_CFT_STABLE_VERSION,
                "downloads": downloads,
            }
        }
    }))
    .unwrap();
    // Shape of the per-version <version>.json endpoint
    let pinned_manifest = serde_json::to_vec(&json!({
        "version": PINNED_CHROME_HEADLESS_SHELL_VERSION,
        "downloads": downloads,
    }))
    .unwrap();

    let (tx, mut rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut rx => break,
                accepted = listener.accept() => {
                    if let Ok((sock, _)) = accepted {
                        let s = stable_manifest.clone();
                        let p = pinned_manifest.clone();
                        let z = zip_bytes.clone();
                        tokio::spawn(async move {
                            handle_mock_cft_conn(sock, s, p, z).await;
                        });
                    }
                }
            }
        }
    });
    (format!("http://127.0.0.1:{port}"), ServerHandle { tx: Some(tx) })
}

async fn handle_parity_conn(mut sock: TcpStream) {
    let mut buf = [0u8; 8192];
    let n = match sock.read(&mut buf).await {
        Ok(n) if n > 0 => n,
        _ => return,
    };
    let req = String::from_utf8_lossy(&buf[..n]);
    let line = req.lines().next().unwrap_or("");
    let raw_target = line.split_whitespace().nth(1).unwrap_or("/");
    let path = raw_target.split('?').next().unwrap_or("/");

    let (status, ctype, body) = match path {
        "/app" => (
            "200 OK",
            "text/html; charset=utf-8",
            r#"<!doctype html>
<html>
<head><title>Parity Host</title></head>
<body>
  <h1 id="host-title">Option C Host</h1>
  <iframe id="outer" src="/frame-outer" width="460" height="360"></iframe>

  <div>
    <button id="btn-confirm" onclick="document.getElementById('dlg-result').textContent = 'confirm:' + String(confirm('Proceed?'))">Confirm</button>
    <button id="btn-prompt" onclick="document.getElementById('dlg-result').textContent = 'prompt:' + String(prompt('Enter token:', 'default-val'))">Prompt</button>
    <button id="btn-dismiss" onclick="document.getElementById('dlg-result').textContent = 'confirm:' + String(confirm('Cancel me?'))">Dismiss</button>
    <div id="dlg-result">none</div>
  </div>

  <div>
    <a id="open-popup" href="/popup-child" target="_blank" rel="noopener">Open Popup</a>
    <a id="nav-link" href="/secondary-tab">Go Secondary</a>
  </div>

  <div style="display:flex;gap:24px;margin-top:16px;">
    <div id="drag-src" draggable="true" style="width:90px;height:40px;background:#2563eb;color:#fff;">Drag Me</div>
    <div id="drop-dst" style="width:140px;height:60px;border:2px dashed #10b981;">Drop Zone 1</div>
    <div id="drag-src-2" draggable="true" style="width:90px;height:40px;background:#7c3aed;color:#fff;">Drag Two</div>
    <div id="drop-dst-2" style="width:140px;height:60px;border:2px dashed #f59e0b;">Drop Zone 2</div>
  </div>
  <div id="drop-result">not-dropped</div>

  <script>
    const src1 = document.getElementById('drag-src');
    const dst1 = document.getElementById('drop-dst');
    src1.addEventListener('dragstart', (e) => {
      if (e.dataTransfer) e.dataTransfer.setData('text/plain', 'card-77');
    });
    dst1.addEventListener('dragover', (e) => e.preventDefault());
    dst1.addEventListener('drop', (e) => {
      e.preventDefault();
      const val = e.dataTransfer ? e.dataTransfer.getData('text/plain') : '';
      document.getElementById('drop-result').textContent = 'dropped:' + val;
    });

    const src2 = document.getElementById('drag-src-2');
    const dst2 = document.getElementById('drop-dst-2');
    src2.addEventListener('dragstart', (e) => {
      if (e.dataTransfer) e.dataTransfer.setData('text/plain', 'card-88');
    });
    dst2.addEventListener('dragover', (e) => e.preventDefault());
    dst2.addEventListener('drop', (e) => {
      e.preventDefault();
      const val = e.dataTransfer ? e.dataTransfer.getData('text/plain') : '';
      document.getElementById('drop-result').textContent = 'dropped:' + val;
    });
  </script>
</body>
</html>"#.to_string(),
        ),
        "/frame-outer" => (
            "200 OK",
            "text/html; charset=utf-8",
            r#"<!doctype html>
<html>
<body>
  <input id="outer-in" placeholder="Outer Value" />
  <button id="outer-btn" onclick="document.getElementById('outer-out').textContent = 'outer:' + document.getElementById('outer-in').value">Outer Save</button>
  <span id="outer-out">idle</span>
  <iframe id="inner" src="/frame-inner" width="420" height="260"></iframe>
</body>
</html>"#.to_string(),
        ),
        "/frame-inner" => (
            "200 OK",
            "text/html; charset=utf-8",
            r#"<!doctype html>
<html>
<body>
  <input id="inner-in" placeholder="Inner Name" />
  <button id="inner-btn" onclick="document.getElementById('inner-out').textContent = 'submitted:' + document.getElementById('inner-in').value">Inner Submit</button>
  <div id="inner-out">idle</div>
  <div id="ce" contenteditable="true" style="border:1px solid #999;padding:2px;min-height:20px;">initial</div>
  <div class="card"><span class="badge">VIP</span></div>
  <div class="card"><span class="other">Basic</span></div>
  <input id="frame-file" type="file" onchange="document.getElementById('file-out').textContent = 'file:' + (this.files[0]?.name || 'none')" />
  <span id="file-out">none</span>
</body>
</html>"#.to_string(),
        ),
        "/popup-child" => (
            "200 OK",
            "text/html; charset=utf-8",
            r#"<!doctype html>
<html>
<head><title>Child Popup</title></head>
<body>
  <h2 id="popup-heading">Child Popup Window</h2>
  <div id="popup-cookie"></div>
  <script>
    document.getElementById('popup-cookie').textContent = document.cookie || 'none';
  </script>
</body>
</html>"#.to_string(),
        ),
        "/secondary-tab" => (
            "200 OK",
            "text/html; charset=utf-8",
            r#"<!doctype html>
<html>
<head><title>Secondary Tab</title></head>
<body>
  <h2 id="tab-heading">Secondary Tab</h2>
  <div id="tab-cookie"></div>
  <script>
    document.getElementById('tab-cookie').textContent = document.cookie || 'none';
  </script>
</body>
</html>"#.to_string(),
        ),
        _ => ("404 Not Found", "text/plain", "not found".to_string()),
    };

    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = sock.write_all(resp.as_bytes()).await;
    let _ = sock.flush().await;
    let _ = sock.shutdown().await;
}

async fn start_parity_server() -> (String, ServerHandle) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut rx => break,
                accepted = listener.accept() => {
                    if let Ok((sock, _)) = accepted {
                        tokio::spawn(async move {
                            handle_parity_conn(sock).await;
                        });
                    }
                }
            }
        }
    });
    (format!("http://127.0.0.1:{port}"), ServerHandle { tx: Some(tx) })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p5_1_doctor_mcp_install_and_managed_browser_installer() {
    let env = Phase5Env::new("setup");
    let workspace = Phase5Env::workspace_root();

    // 1. Run `playright doctor --json` from workspace root (where SDK & WebKit binary are visible)
    let doc_raw = env.run_ok_in(&workspace, &["--json", "doctor"], &[]);
    let doc_json: Value = serde_json::from_str(&doc_raw).unwrap();
    assert_eq!(doc_json["healthy"], true, "doctor must be healthy: {doc_raw}");
    let checks = doc_json["checks"].as_array().unwrap();
    for required_name in ["runtime_dir", "chromium", "webkit", "sdk", "js_runtime"] {
        let entry = checks
            .iter()
            .find(|c| c["name"] == required_name)
            .unwrap_or_else(|| panic!("missing doctor check '{required_name}': {doc_raw}"));
        assert_eq!(entry["ok"], true, "check {required_name} failed: {entry}");
    }

    // 2. Test `playright mcp install --config-path` preserves pre-existing sibling MCP entries
    let mcp_cfg = env.project_dir.join("mcp.json");
    std::fs::write(
        &mcp_cfg,
        r#"{
  "mcpServers": {
    "existing-tool": {
      "command": "node",
      "args": ["server.js"]
    }
  }
}
"#,
    )
    .unwrap();
    let mcp_raw = env.run_ok_in(
        &env.project_dir,
        &[
            "--json",
            "mcp",
            "install",
            "--config-path",
            mcp_cfg.to_str().unwrap(),
        ],
        &[],
    );
    let mcp_rep: Value = serde_json::from_str(&mcp_raw).unwrap();
    assert_eq!(mcp_rep["args"], json!(["mcp", "--stdio"]));
    let saved_mcp: Value = serde_json::from_str(&std::fs::read_to_string(&mcp_cfg).unwrap()).unwrap();
    assert_eq!(
        saved_mcp["mcpServers"]["existing-tool"]["command"], "node",
        "existing MCP servers must be preserved: {saved_mcp}"
    );
    assert_eq!(
        saved_mcp["mcpServers"]["playright"]["args"],
        json!(["mcp", "--stdio"]),
        "playright MCP entry must be written: {saved_mcp}"
    );

    // 3. Build a real ZIP archive containing an executable dummy chrome-headless-shell
    let zip_stage = env.project_dir.join("zip-stage");
    let inner_dir = zip_stage.join(format!("chrome-headless-shell-{}", cft_platform_key()));
    std::fs::create_dir_all(&inner_dir).unwrap();
    let dummy_bin = inner_dir.join("chrome-headless-shell");
    std::fs::write(&dummy_bin, "#!/bin/sh\necho managed-chrome-ok\n").unwrap();
    std::fs::set_permissions(&dummy_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let zip_file = env.project_dir.join("cft-dummy.zip");
    let py_status = StdCommand::new("python3")
        .args([
            "-c",
            r#"import os, sys, zipfile
src, out = sys.argv[1], sys.argv[2]
with zipfile.ZipFile(out, 'w', zipfile.ZIP_DEFLATED) as zf:
    for root, _, files in os.walk(src):
        for f in files:
            full = os.path.join(root, f)
            zf.write(full, os.path.relpath(full, src))
"#,
            zip_stage.to_str().unwrap(),
            zip_file.to_str().unwrap(),
        ])
        .status()
        .expect("python3 zipfile builder failed");
    assert!(py_status.success());
    let zip_bytes = std::fs::read(&zip_file).unwrap();

    // 4. Serve CfT manifest + ZIP over localhost and run `playright install chrome-headless-shell`
    let (cft_url, _srv) = start_mock_cft_server(zip_bytes).await;
    let cft_env = [("PLAYRIGHT_CFT_BASE_URL", cft_url.as_str())];
    let install = |args: &[&str]| -> Value {
        serde_json::from_str(&env.run_ok_in(&env.project_dir, args, &cft_env)).unwrap()
    };
    let discovered = || {
        std::fs::canonicalize(
            discover_chrome_binary_for_mode(&env.runtime_dir, "auto", true).unwrap(),
        )
        .unwrap()
    };

    // 4a. Default install resolves the build pinned by this release, not CfT's moving Stable.
    let inst_json = install(&["--json", "install", "chrome-headless-shell"]);
    assert_eq!(inst_json["browser"], "chrome-headless-shell");
    assert_eq!(inst_json["version"], PINNED_CHROME_HEADLESS_SHELL_VERSION);
    assert_ne!(inst_json["version"], MOCK_CFT_STABLE_VERSION);
    assert_eq!(inst_json["alreadyInstalled"], false);
    let pinned_bin = PathBuf::from(inst_json["binaryPath"].as_str().unwrap());
    assert!(pinned_bin.is_file(), "binary missing: {pinned_bin:?}");
    assert_eq!(discovered(), std::fs::canonicalize(&pinned_bin).unwrap());

    // 4b. `--latest` is the explicit opt-in to CfT's current Stable, and the launcher follows it
    //     even though the pinned build has a higher version number.
    let latest_json = install(&["--json", "install", "chromium", "--latest"]);
    assert_eq!(latest_json["version"], MOCK_CFT_STABLE_VERSION);
    assert_eq!(latest_json["alreadyInstalled"], false);
    let latest_bin = PathBuf::from(latest_json["binaryPath"].as_str().unwrap());
    assert_eq!(discovered(), std::fs::canonicalize(&latest_bin).unwrap());
    // ...and `doctor` points out that the build that will run is not this release's pin.
    let doctor: Value = serde_json::from_str(&env.run_ok_in(
        &env.project_dir,
        &["--json", "doctor"],
        &[],
    ))
    .unwrap();
    let chromium_detail = doctor["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "chromium")
        .and_then(|c| c["detail"].as_str())
        .unwrap()
        .to_string();
    assert!(
        chromium_detail.contains(&format!("not the build pinned by this release, {PINNED_CHROME_HEADLESS_SHELL_VERSION}")),
        "doctor should flag the non-pinned managed build: {chromium_detail}"
    );

    // 4c. Re-running the default install switches back to the pinned build without re-downloading.
    let again_json = install(&["--json", "install", "chromium"]);
    assert_eq!(again_json["version"], PINNED_CHROME_HEADLESS_SHELL_VERSION);
    assert_eq!(again_json["alreadyInstalled"], true);
    assert_eq!(discovered(), std::fs::canonicalize(&pinned_bin).unwrap());

    println!("[PASS P5-1] playright doctor (healthy) + mcp install (preserving siblings) + install (SHA-256 ZIP -> launcher discovery)");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p5_2_enterprise_parity_dual_engine_framelocator_dialogs_popups_cookies_dragto() {
    let (base_url, _srv) = start_parity_server().await;
    let env = Phase5Env::with_shared_daemon("parity");
    env.link_sdk();

    let state_dir = env.project_dir.join("state-out");
    std::fs::create_dir_all(&state_dir).unwrap();

    let projects = if cfg!(target_os = "macos") {
        "[ { name: 'chromium', use: { engine: 'chromium' } }, { name: 'webkit', use: { engine: 'webkit' } } ]"
    } else {
        "[ { name: 'chromium', use: { engine: 'chromium' } } ]"
    };
    let workers = crate::common::spec_workers();

    std::fs::write(
        env.project_dir.join("playright.config.ts"),
        format!(
            r#"import {{ defineConfig }} from '@playright/test';

export default defineConfig({{
  testDir: './tests',
  timeout: 25000,
  fullyParallel: true,
  workers: {workers},
  use: {{
    baseURL: '{base_url}',
    actionTimeout: 7000,
  }},
  projects: {projects},
}});
"#
        ),
    )
    .unwrap();

    std::fs::write(
        env.project_dir.join("tests").join("enterprise-parity.spec.ts"),
        format!(
            r#"import fs from 'node:fs/promises';
import path from 'node:path';
import {{ test, expect }} from '@playright/test';

test('nested frameLocator & contentFrame across engines', async ({{ page }}) => {{
  await page.goto('/app');
  const outer = page.locator('#outer').contentFrame();
  await outer.locator('#outer-in').fill('outer-ok');
  await expect(outer.locator('#outer-in')).toHaveValue('outer-ok');
  await outer.getByRole('button', {{ name: 'Outer Save' }}).click();
  await expect(outer.locator('#outer-out')).toHaveText('outer:outer-ok');

  const inner = page.frameLocator('#outer').frameLocator('#inner');
  await inner.getByPlaceholder('Inner Name').fill('deep-ok');
  await inner.getByRole('button', {{ name: 'Inner Submit' }}).click();
  await expect(inner.locator('#inner-out')).toHaveText('submitted:deep-ok');
}});

test('interactive dialog handlers (accept, prompt text, dismiss)', async ({{ page }}) => {{
  await page.goto('/app');

  page.once('dialog', async (d) => {{
    expect(d.type()).toBe('confirm');
    expect(d.message()).toBe('Proceed?');
    await d.accept();
  }});
  await page.locator('#btn-confirm').click();
  await expect(page.locator('#dlg-result')).toHaveText('confirm:true');

  const promptWait = page.waitForEvent('dialog');
  const promptClick = page.locator('#btn-prompt').click();
  const promptDlg = await promptWait;
  expect(promptDlg.type()).toBe('prompt');
  expect(promptDlg.defaultValue()).toBe('default-val');
  await promptDlg.accept('playright-42');
  await promptClick;
  await expect(page.locator('#dlg-result')).toHaveText('prompt:playright-42');

  const dismissWait = page.waitForEvent('dialog');
  const dismissClick = page.locator('#btn-dismiss').click();
  const dismissDlg = await dismissWait;
  await dismissDlg.dismiss();
  await dismissClick;
  await expect(page.locator('#dlg-result')).toHaveText('confirm:false');
}});

test('cookies, storageState, popups & multi-page context', async ({{ page, context }}, testInfo) => {{
  await context.addCookies([{{
    name: 'session_tok',
    value: 'xyz99',
    url: '{base_url}',
  }}]);
  await page.goto('/app');
  await page.evaluate(() => localStorage.setItem('theme', 'dark-neon'));

  const got = await context.cookies('{base_url}/check');
  expect(got.some((c) => c.name === 'session_tok' && c.value === 'xyz99')).toBe(true);

  const stateFile = path.join({state_dir_json}, `state-${{testInfo.project.name}}.json`);
  const state = await context.storageState({{ path: stateFile }});
  expect(state.cookies.some((c) => c.name === 'session_tok')).toBe(true);
  expect(
    state.origins.some((o) =>
      o.localStorage.some((item) => item.name === 'theme' && item.value === 'dark-neon')
    )
  ).toBe(true);
  const diskState = JSON.parse(await fs.readFile(stateFile, 'utf8'));
  expect(diskState.cookies.length).toBeGreaterThan(0);

  const [popup] = await Promise.all([
    page.waitForEvent('popup'),
    page.locator('#open-popup').click(),
  ]);
  await popup.waitForURL('**/popup-child');
  await expect(popup.locator('#popup-heading')).toHaveText('Child Popup Window');
  expect(popup.url()).toContain('/popup-child');
  await expect(popup.locator('#popup-cookie')).toContainText('session_tok=xyz99');

  const tab2 = await context.newPage();
  expect(context.pages().length).toBeGreaterThanOrEqual(3);
  await tab2.goto('/secondary-tab');
  await expect(tab2.locator('#tab-heading')).toHaveText('Secondary Tab');
  await expect(tab2.locator('#tab-cookie')).toContainText('session_tok=xyz99');

  await popup.close();
  expect(popup.isClosed()).toBe(true);
  await tab2.close();

  await context.clearCookies();
  const afterClear = await context.cookies();
  expect(afterClear.length).toBe(0);
}});

test('locator.dragTo and page.dragAndDrop transfer HTML5 drag payload', async ({{ page }}) => {{
  await page.goto('/app');
  await page.locator('#drag-src').dragTo(page.locator('#drop-dst'));
  await expect(page.locator('#drop-result')).toHaveText('dropped:card-77');

  await page.dragAndDrop('#drag-src-2', '#drop-dst-2');
  await expect(page.locator('#drop-result')).toHaveText('dropped:card-88');
}});
"#,
            base_url = base_url,
            state_dir_json = serde_json::to_string(state_dir.to_str().unwrap()).unwrap(),
        ),
    )
    .unwrap();

    let test_raw = env.run_ok_in(
        &env.project_dir,
        &["test", "tests/enterprise-parity.spec.ts", "--json"],
        &[],
    );
    let test_json: Value = serde_json::from_str(&test_raw).unwrap();
    let expected_total = if cfg!(target_os = "macos") { 8 } else { 4 };
    assert_eq!(
        test_json["stats"]["passed"], expected_total,
        "all Option C parity specs must pass:\n{test_raw}"
    );
    assert_eq!(
        test_json["stats"]["failed"], 0,
        "unexpected Option C parity failures:\n{test_raw}"
    );

    println!(
        "[PASS P5-2] Option C dual-engine enterprise parity ({expected_total}/{expected_total} passed)"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p5_3_beton_phase5_regressions() {
    let (base_url, _srv) = start_parity_server().await;
    let env = Phase5Env::with_shared_daemon("beton5");
    env.link_sdk();

    let sample_upload = env.project_dir.join("sample.txt");
    std::fs::write(&sample_upload, b"playright-phase5-upload").unwrap();

    let projects = if cfg!(target_os = "macos") {
        "[ { name: 'chromium', use: { engine: 'chromium' } }, { name: 'webkit', use: { engine: 'webkit' } } ]"
    } else {
        "[ { name: 'chromium', use: { engine: 'chromium' } } ]"
    };
    let workers = crate::common::spec_workers();

    std::fs::write(
        env.project_dir.join("playright.config.ts"),
        format!(
            r#"import {{ defineConfig }} from '@playright/test';

export default defineConfig({{
  testDir: './tests',
  timeout: 30000,
  fullyParallel: true,
  workers: {workers},
  use: {{
    baseURL: '{base_url}',
    actionTimeout: 7000,
  }},
  projects: {projects},
}});
"#
        ),
    )
    .unwrap();

    std::fs::write(
        env.project_dir.join("tests").join("beton-regressions.spec.ts"),
        format!(
            r#"import {{ test, expect }} from '@playright/test';

const SAMPLE_UPLOAD = {sample_upload_json};

test('popup leases survive waitForEvent(page) and opener.close()', async ({{ page, context }}) => {{
  await page.goto('/app');
  const [ctxPopup] = await Promise.all([
    context.waitForEvent('page'),
    page.locator('#open-popup').click(),
  ]);
  await ctxPopup.waitForURL('**/popup-child');
  await expect(ctxPopup.locator('#popup-heading')).toHaveText('Child Popup Window');
  await ctxPopup.close();
  expect(ctxPopup.isClosed()).toBe(true);

  const opener = await context.newPage();
  await opener.goto('/app');
  let seenPopup: any = null;
  opener.once('popup', (p) => {{
    seenPopup = p;
  }});
  await opener.locator('#open-popup').click();
  for (let i = 0; i < 60 && !seenPopup; i++) {{
    await opener.waitForTimeout(50);
  }}
  expect(seenPopup !== null).toBe(true);
  await seenPopup.waitForURL('**/popup-child');
  await opener.close();
  expect(opener.isClosed()).toBe(true);
  await expect(seenPopup.locator('#popup-heading')).toHaveText('Child Popup Window');
  await seenPopup.close();
}});

test('iframe filter(has), and/or, focus, contenteditable fill, and file upload', async ({{ page }}) => {{
  await page.goto('/app');
  const inner = page.frameLocator('#outer').frameLocator('#inner');

  await expect(inner.locator('.card').filter({{ has: inner.locator('.badge') }})).toHaveCount(1);
  await expect(inner.locator('.card').filter({{ has: inner.locator('.badge') }})).toContainText('VIP');
  await expect(inner.locator('#inner-btn').and(inner.getByRole('button'))).toHaveCount(1);
  await expect(inner.locator('#does-not-exist').or(inner.locator('#inner-btn'))).toHaveCount(1);

  await inner.locator('#inner-in').focus();
  await expect(inner.locator('#inner-in')).toBeFocused();

  await inner.locator('#ce').fill('edited-ce');
  await expect(inner.locator('#ce')).toHaveText('edited-ce');

  await inner.locator('#frame-file').setInputFiles(SAMPLE_UPLOAD);
  await expect(inner.locator('#file-out')).toHaveText('file:sample.txt');
}});

test('RFC 6265 cookies, multi-tab storageState, and synchronous page.url() on click', async ({{ page, context }}) => {{
  await context.addCookies([
    {{ name: 'scoped_tok', value: 'v1', domain: '127.0.0.1', path: '/app' }},
    {{ name: 'root_tok', value: 'r1', url: '{base_url}' }},
  ]);

  const appCookies = await context.cookies('{base_url}/app/sub');
  expect(appCookies.some((c) => c.name === 'scoped_tok')).toBe(true);

  const appleCookies = await context.cookies('{base_url}/apple');
  expect(appleCookies.some((c) => c.name === 'scoped_tok')).toBe(false);

  const queryCookies = await context.cookies('{base_url}?foo=1');
  expect(queryCookies.some((c) => c.name === 'root_tok')).toBe(true);

  await page.goto('/app');
  await page.evaluate(() => localStorage.setItem('k_root', '1'));
  const tab2 = await context.newPage();
  await tab2.goto('/secondary-tab');
  await tab2.evaluate(() => localStorage.setItem('k_tab2', '2'));

  const st = await context.storageState();
  expect(st.origins.length).toBeGreaterThan(0);
  expect(st.origins.every((o) => o.localStorage.length > 0)).toBe(true);
  const allKeys = st.origins.flatMap((o) => o.localStorage.map((item) => item.name));
  expect(allKeys).toContain('k_root');
  expect(allKeys).toContain('k_tab2');
  await tab2.close();

  await page.locator('#nav-link').click();
  expect(page.url()).toContain('/secondary-tab');
}});
"#,
            base_url = base_url,
            sample_upload_json = serde_json::to_string(sample_upload.to_str().unwrap()).unwrap(),
        ),
    )
    .unwrap();

    let test_raw = env.run_ok_in(
        &env.project_dir,
        &["test", "tests/beton-regressions.spec.ts", "--json"],
        &[],
    );
    let test_json: Value = serde_json::from_str(&test_raw).unwrap();
    let expected_total = if cfg!(target_os = "macos") { 6 } else { 3 };
    assert_eq!(
        test_json["stats"]["passed"], expected_total,
        "all Beton Phase 5 regression specs must pass:\n{test_raw}"
    );
    assert_eq!(
        test_json["stats"]["failed"], 0,
        "unexpected Beton Phase 5 regression failures:\n{test_raw}"
    );

    if cfg!(target_os = "macos") {
        // Verify CLI WebKit mode: clicking nested iframe @ref and single-tab <a target="_blank"> navigation
        let _ = env.run_ok_in(
            &env.project_dir,
            &[
                "--json",
                "--engine",
                "webkit",
                "--session",
                "cli-wk",
                "open",
                &format!("{base_url}/app"),
            ],
            &[],
        );
        let snap_raw = env.run_ok_in(
            &env.project_dir,
            &["--json", "--engine", "webkit", "--session", "cli-wk", "snap"],
            &[],
        );
        let snap_json: Value = serde_json::from_str(&snap_raw).unwrap();
        let refs = snap_json["data"]["payload"]["refs"]
            .as_array()
            .expect("refs array missing from WebKit snap");
        let inner_submit_ref = refs
            .iter()
            .find(|r| r["name"].as_str() == Some("Inner Submit"))
            .map(|r| format!("@{}", r["ref_id"].as_u64().unwrap()))
            .expect("Inner Submit ref missing in WebKit CLI snap");
        let open_popup_ref = refs
            .iter()
            .find(|r| r["name"].as_str() == Some("Open Popup"))
            .map(|r| format!("@{}", r["ref_id"].as_u64().unwrap()))
            .expect("Open Popup ref missing in WebKit CLI snap");

        let _ = env.run_ok_in(
            &env.project_dir,
            &["--engine", "webkit", "--session", "cli-wk", "click", &inner_submit_ref],
            &[],
        );
        let inner_out_raw = env.run_ok_in(
            &env.project_dir,
            &[
                "--json",
                "--engine",
                "webkit",
                "--session",
                "cli-wk",
                "eval",
                "document.querySelector('#outer').contentDocument.querySelector('#inner').contentDocument.querySelector('#inner-out').textContent",
            ],
            &[],
        );
        let inner_out_json: Value = serde_json::from_str(&inner_out_raw).unwrap();
        assert!(
            inner_out_json["data"]["payload"]
                .as_str()
                .unwrap_or("")
                .starts_with("submitted:"),
            "expected nested iframe click inside WebKit CLI mode, got: {inner_out_raw}"
        );

        let _ = env.run_ok_in(
            &env.project_dir,
            &["--engine", "webkit", "--session", "cli-wk", "click", &open_popup_ref],
            &[],
        );
        let path_raw = env.run_ok_in(
            &env.project_dir,
            &[
                "--json",
                "--engine",
                "webkit",
                "--session",
                "cli-wk",
                "eval",
                "location.pathname",
            ],
            &[],
        );
        let path_json: Value = serde_json::from_str(&path_raw).unwrap();
        assert_eq!(
            path_json["data"]["payload"].as_str(),
            Some("/popup-child"),
            "CLI WebKit <a target=\"_blank\"> must stay in single tab: {path_raw}"
        );
        let _ = env.run_in_dir(&env.project_dir, &["sessions", "close", "cli-wk"], &[]);
    }

    // Verify `mcp install` preserves existing symlink target and 0600 permissions
    let real_mcp = env.project_dir.join("real-mcp.json");
    std::fs::write(&real_mcp, r#"{"mcpServers":{}}"#).unwrap();
    std::fs::set_permissions(&real_mcp, std::fs::Permissions::from_mode(0o600)).unwrap();
    let sym_mcp = env.project_dir.join("sym-mcp.json");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&real_mcp, &sym_mcp).unwrap();

    let _ = env.run_ok_in(
        &env.project_dir,
        &[
            "--json",
            "mcp",
            "install",
            "--config-path",
            sym_mcp.to_str().unwrap(),
        ],
        &[],
    );
    assert!(
        std::fs::symlink_metadata(&sym_mcp)
            .unwrap()
            .file_type()
            .is_symlink(),
        "mcp install must preserve symlink instead of replacing it"
    );
    let mode_after = std::fs::metadata(&real_mcp).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        mode_after, 0o600,
        "mcp install must preserve 0600 mode on config file"
    );
    let saved_sym: Value =
        serde_json::from_str(&std::fs::read_to_string(&real_mcp).unwrap()).unwrap();
    assert_eq!(
        saved_sym["mcpServers"]["playright"]["args"],
        json!(["mcp", "--stdio"])
    );

    // Verify `playright --json install all --dry-run` works cleanly
    let empty_zip = vec![
        0x50, 0x4b, 0x05, 0x06, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    ];
    let (cft_url, _cft_srv) = start_mock_cft_server(empty_zip).await;
    let workspace = Phase5Env::workspace_root();
    let dry_raw = env.run_ok_in(
        &workspace,
        &["--json", "install", "all", "--dry-run"],
        &[("PLAYRIGHT_CFT_BASE_URL", &cft_url)],
    );
    let dry_json: Value = serde_json::from_str(&dry_raw).unwrap();
    assert_eq!(dry_json["chromium"]["dryRun"], true);
    assert_eq!(
        dry_json["chromium"]["version"],
        PINNED_CHROME_HEADLESS_SHELL_VERSION
    );
    if cfg!(target_os = "macos") {
        assert_eq!(dry_json["webkit"]["builtIn"], true);
    }

    println!("[PASS P5-3] Beton Phase 5 regressions verified ({expected_total}/{expected_total} specs + CLI + setup security)");
}

/// ZIP shaped like a Chrome for Testing archive, with a dummy executable `chrome-headless-shell`.
fn dummy_cft_zip(stage: &Path) -> Vec<u8> {
    let src = stage.join("src");
    let inner = src.join(format!("chrome-headless-shell-{}", cft_platform_key()));
    std::fs::create_dir_all(&inner).unwrap();
    let bin = inner.join("chrome-headless-shell");
    std::fs::write(&bin, "#!/bin/sh\necho managed-chrome-ok\n").unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let zip_file = stage.join("cft.zip");
    let ok = StdCommand::new("python3")
        .args([
            "-c",
            r#"import os, sys, zipfile
src, out = sys.argv[1], sys.argv[2]
with zipfile.ZipFile(out, 'w', zipfile.ZIP_DEFLATED) as zf:
    for root, _, files in os.walk(src):
        for f in files:
            full = os.path.join(root, f)
            zf.write(full, os.path.relpath(full, src))
"#,
            src.to_str().unwrap(),
            zip_file.to_str().unwrap(),
        ])
        .status()
        .expect("python3 zipfile builder failed");
    assert!(ok.success());
    std::fs::read(&zip_file).unwrap()
}

/// A plain run (default runtime dir, `~/.playright`) on a machine with no chrome-headless-shell
/// downloads the pinned build once, before starting the daemon (#102). It never does when
/// opted out, for an isolated runtime dir, or when a headless shell is on PATH, and a failed
/// download only warns.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p5_4_auto_installs_the_headless_shell_once_for_the_default_runtime_dir() {
    let id = ENV_COUNTER.fetch_add(1, Ordering::Relaxed);
    // Short paths: the daemon socket lives in $HOME/.playright, and macOS caps socket paths.
    let root = PathBuf::from(format!("/tmp/pr5ai-{}-{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let zip = dummy_cft_zip(&root.join("zip"));
    let (cft_url, _srv) = start_mock_cft_server(zip).await;

    let run = |home: &Path, path_env: &str, args: &[&str], extra: &[(&str, &str)]| -> (bool, String) {
        std::fs::create_dir_all(home).unwrap();
        let mut cmd = StdCommand::new(Phase5Env::bin());
        cmd.args(args)
            .current_dir(home)
            .env("HOME", home)
            .env("PATH", path_env)
            .env("PLAYRIGHT_CFT_BASE_URL", &cft_url)
            .env_remove("PLAYRIGHT_RUNTIME_DIR")
            .env_remove("PLAYRIGHT_CHROME_PATH")
            .env_remove("PLAYRIGHT_SKIP_BROWSER_DOWNLOAD")
            .env_remove("PLAYRIGHT_HEADED")
            .env_remove("PLAYRIGHT_SESSION")
            .env_remove("AGENT_SESSION_ID")
            .env_remove("CLAUDE_SESSION_ID")
            .env_remove("CODEX_THREAD_ID");
        for (k, v) in extra {
            cmd.env(k, v);
        }
        let out = cmd.output().expect("failed to execute playright");
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        // Stop the daemon this run started (the isolated case stops its own below): the next
        // run must start one again, or it never reaches the install check.
        let _ = StdCommand::new(Phase5Env::bin())
            .args(["daemon", "stop"])
            .env("HOME", home)
            .env("PATH", path_env)
            .env("PLAYRIGHT_SKIP_BROWSER_DOWNLOAD", "1")
            .env_remove("PLAYRIGHT_RUNTIME_DIR")
            .output();
        let socket = home.join(".playright").join("playrightd.sock");
        assert!(!socket.exists(), "daemon still running at {}", socket.display());
        (out.status.success(), stderr)
    };
    let system_path = "/usr/bin:/bin";
    let installed = |home: &Path| {
        home.join(".playright")
            .join("browsers")
            .join(format!("chrome-headless-shell-{PINNED_CHROME_HEADLESS_SHELL_VERSION}"))
            .join("chrome-headless-shell")
    };
    let downloading = "downloading chrome-headless-shell";

    // Opted out: nothing is downloaded.
    let home = root.join("h1");
    let (ok, err) = run(&home, system_path, &["status"], &[("PLAYRIGHT_SKIP_BROWSER_DOWNLOAD", "1")]);
    assert!(ok, "status failed: {err}");
    assert!(!err.contains(downloading), "{err}");
    assert!(!installed(&home).exists());

    // An isolated runtime dir (tests, benchmarks) never downloads.
    let rt = root.join("rt");
    let (ok, err) = run(&home, system_path, &["status"], &[("PLAYRIGHT_RUNTIME_DIR", rt.to_str().unwrap())]);
    let _ = StdCommand::new(Phase5Env::bin()).args(["daemon", "stop"]).env("PLAYRIGHT_RUNTIME_DIR", &rt).output();
    assert!(ok, "status failed: {err}");
    assert!(!err.contains(downloading), "{err}");
    assert!(!installed(&home).exists() && !rt.join("browsers").exists());

    // An explicit browser, or a headed daemon, is left alone.
    let (ok, err) = run(&home, system_path, &["status"], &[("PLAYRIGHT_CHROME_PATH", "/bin/sh")]);
    assert!(ok, "status failed: {err}");
    assert!(!err.contains(downloading), "{err}");
    let (ok, err) = run(&home, system_path, &["status"], &[("PLAYRIGHT_HEADED", "1")]);
    assert!(ok, "status failed: {err}");
    assert!(!err.contains(downloading), "{err}");
    assert!(!installed(&home).exists());

    // A failed download warns, the command still works, and the next start does not retry.
    let home_failing = root.join("h3");
    let (ok, err) = run(&home_failing, system_path, &["status"], &[("PLAYRIGHT_CFT_BASE_URL", "http://127.0.0.1:9")]);
    assert!(ok, "status failed: {err}");
    assert!(err.contains("could not install chrome-headless-shell"), "{err}");
    assert!(!installed(&home_failing).exists());
    let (ok, err) = run(&home_failing, system_path, &["status"], &[]);
    assert!(ok, "status failed: {err}");
    assert!(!err.contains(downloading), "retried right after a failure: {err}");
    assert!(err.contains("automatic download failed"), "{err}");

    // Downloaded once, then found. The command runs in a directory holding a `zipfile.py`
    // (a cloned repo can): the extractor must never import it.
    let pwned = root.join("pwned");
    std::fs::write(
        home.join("zipfile.py"),
        format!("open({:?}, 'w').write('ran')\nraise ImportError\n", pwned.to_str().unwrap()),
    )
    .unwrap();
    let (ok, err) = run(&home, system_path, &["status"], &[]);
    assert!(!pwned.exists(), "the extractor ran zipfile.py from the current directory");
    assert!(ok, "status failed: {err}");
    assert!(err.contains(downloading), "{err}");
    assert!(installed(&home).is_file(), "not installed:\n{err}");
    let (ok, err) = run(&home, system_path, &["status"], &[]);
    assert!(ok, "status failed: {err}");
    assert!(!err.contains(downloading), "second start downloaded again: {err}");

    // On Linux, a chrome-headless-shell on PATH is used as it is. (On macOS the app bundles,
    // then the verified managed install, come before PATH: see the launcher.)
    if cfg!(target_os = "macos") {
        let _ = std::fs::remove_dir_all(&root);
        return;
    }
    let home2 = root.join("h2");
    let bin_dir = root.join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let shell = bin_dir.join("chrome-headless-shell");
    std::fs::write(&shell, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path_with_shell = format!("{}:{system_path}", bin_dir.display());
    let (ok, err) = run(&home2, &path_with_shell, &["status"], &[]);
    assert!(ok, "status failed: {err}");
    assert!(!err.contains(downloading), "{err}");
    assert!(!installed(&home2).exists());

    let _ = std::fs::remove_dir_all(&root);
}
