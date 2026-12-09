use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Instant;

use playright_daemon::config::RuntimePaths;
use playright_protocol::{Command, EngineKind, ResponsePayload};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command as TokioCommand;

use crate::client::{connect, send_command};

#[derive(Debug, Clone)]
pub struct TestCmdOpts {
    pub targets: Vec<String>,
    pub config: Option<String>,
    pub workers: Option<usize>,
    pub grep: Option<String>,
    pub project: Option<String>,
    pub reporter: Option<String>,
    pub update_snapshots: bool,
    pub retries: Option<usize>,
    pub forbid_only: bool,
    pub engine_override: Option<EngineKind>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum LoadedWebServerField {
    Single(LoadedWebServerMeta),
    Multiple(Vec<LoadedWebServerMeta>),
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct LoadedConfigMeta {
    test_dir: Option<String>,
    workers: Option<usize>,
    retries: Option<usize>,
    reporter: Option<serde_json::Value>,
    projects: Option<Vec<LoadedProjectMeta>>,
    web_server: Option<LoadedWebServerField>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LoadedProjectMeta {
    name: String,
    #[serde(default)]
    r#use: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoadedWebServerMeta {
    command: String,
    url: String,
    #[serde(default = "default_true")]
    reuse_existing_server: bool,
    #[serde(default = "default_ws_timeout")]
    timeout: u64,
}

fn default_true() -> bool {
    true
}

fn default_ws_timeout() -> u64 {
    30_000
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkerJobPayload {
    socket_path: String,
    config_path: Option<String>,
    spec_files: Vec<String>,
    grep: Option<String>,
    line_filter: Option<u32>,
    line_filters: HashMap<String, u32>,
    project_name: Option<String>,
    project_use: Option<serde_json::Value>,
    engine_override: Option<EngineKind>,
    update_snapshots: bool,
    retries: usize,
    forbid_only: bool,
    results_dir: String,
}

struct ManagedWebServer {
    #[cfg(unix)]
    pgid: libc::pid_t,
    child: tokio::process::Child,
}

impl ManagedWebServer {
    async fn shutdown(&mut self) {
        #[cfg(unix)]
        if self.pgid > 0 {
            unsafe {
                libc::kill(-self.pgid, libc::SIGKILL);
            }
        }
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
    }
}

impl Drop for ManagedWebServer {
    fn drop(&mut self) {
        #[cfg(unix)]
        if self.pgid > 0 {
            unsafe {
                libc::kill(-self.pgid, libc::SIGKILL);
            }
        }
        let _ = self.child.start_kill();
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TestResultEvent {
    #[serde(rename = "type")]
    event_type: String,
    file: String,
    line: u32,
    title: String,
    title_path: Vec<String>,
    project_name: String,
    engine: String,
    status: String,
    duration_ms: u64,
    error_message: Option<String>,
    locator: Option<String>,
    expected: Option<String>,
    actual: Option<String>,
    near_matches: Option<Vec<NearMatchMeta>>,
    failure_som_path: Option<String>,
    diff_paths: Option<DiffPathsMeta>,
    #[serde(default)]
    telemetry_events: Vec<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct NearMatchMeta {
    ref_id: u32,
    role: String,
    name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DiffPathsMeta {
    expected: String,
    actual: String,
    diff: Option<String>,
}

pub async fn run_test_command(paths: &RuntimePaths, opts: TestCmdOpts) -> anyhow::Result<i32> {
    let suite_started = Instant::now();
    paths.ensure_dirs()?;

    let cwd = std::env::current_dir()?;
    let pkg_dir = resolve_test_package_dir(&cwd, paths)?;
    let node_modules_root = ensure_runtime_symlink(paths, &pkg_dir)?;
    let (runtime_bin, is_bun) = detect_js_runtime()?;

    let config_path = find_config_path(&cwd, opts.config.as_deref())?;
    let cfg_meta = if let Some(ref cp) = config_path {
        load_config_metadata(&runtime_bin, is_bun, cp, &node_modules_root, &pkg_dir).await?
    } else {
        LoadedConfigMeta::default()
    };

    // Ensure warm playrightd is already running before spawning worker processes
    let _ = connect(paths, true).await?;

    // Optional webServer lifecycle with dedicated PGID & RAII cleanup on all exit/error paths
    let mut managed_servers: Vec<ManagedWebServer> = Vec::new();
    let web_servers: Vec<LoadedWebServerMeta> = match cfg_meta.web_server {
        Some(LoadedWebServerField::Single(ws)) => vec![ws],
        Some(LoadedWebServerField::Multiple(list)) => list,
        None => Vec::new(),
    };
    for ws in web_servers {
        let already_up = ws.reuse_existing_server && check_http_reachable(&ws.url).await;
        if !already_up {
            let mut ws_cmd = TokioCommand::new("sh");
            ws_cmd
                .args(["-c", &ws.command])
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            #[cfg(unix)]
            ws_cmd.process_group(0);
            let child = ws_cmd.spawn()?;
            #[cfg(unix)]
            let pgid = child.id().unwrap_or(0) as libc::pid_t;
            managed_servers.push(ManagedWebServer {
                #[cfg(unix)]
                pgid,
                child,
            });
            wait_for_http_ready(&ws.url, ws.timeout).await?;
        }
    }

    let config_dir = config_path
        .as_deref()
        .and_then(|p| p.parent())
        .unwrap_or(&cwd);
    let (spec_files, line_filters) = discover_specs(&cwd, config_dir, &opts.targets, cfg_meta.test_dir.as_deref())?;
    if spec_files.is_empty() {
        eprintln!("No test files found matching *.spec.ts / *.test.ts");
        for mut s in managed_servers.into_iter().rev() {
            s.shutdown().await;
        }
        return Ok(1);
    }

    let reporters = choose_reporters(opts.reporter.as_deref(), cfg_meta.reporter.as_ref());
    let machine_stdout = reporters.iter().any(|r| r == "json" || r == "junit");
    let retries = opts.retries.or(cfg_meta.retries).unwrap_or(0);
    let results_dir = cwd.join("test-results");

    // Determine project executions
    let projects: Vec<(Option<String>, Option<serde_json::Value>)> =
        if let Some(ref proj_list) = cfg_meta.projects {
            let filtered: Vec<_> = proj_list
                .iter()
                .filter(|p| opts.project.as_deref().map(|f| f == p.name).unwrap_or(true))
                .map(|p| (Some(p.name.clone()), Some(p.r#use.clone())))
                .collect();
            if filtered.is_empty() {
                vec![(opts.project.clone(), None)]
            } else {
                filtered
            }
        } else {
            vec![(opts.project.clone(), None)]
        };

    let worker_count = opts
        .workers
        .or(cfg_meta.workers)
        .unwrap_or_else(|| spec_files.len().clamp(1, 4));

    let mut all_results: Vec<TestResultEvent> = Vec::new();
    let mut worker_crashed = false;
    let worker_script = resolve_worker_entrypoint(&pkg_dir, is_bun);

    for (project_name, project_use) in projects {
        let chunk_count = worker_count.min(spec_files.len()).max(1);
        let mut chunks: Vec<Vec<String>> = vec![Vec::new(); chunk_count];
        for (idx, file) in spec_files.iter().enumerate() {
            chunks[idx % chunk_count].push(file.to_string_lossy().to_string());
        }

        let mut join_handles = Vec::new();
        for chunk in chunks {
            if chunk.is_empty() {
                continue;
            }
            let single_line = if line_filters.len() == 1 && chunk.len() == 1 {
                line_filters.get(&chunk[0]).copied()
            } else {
                None
            };
            let job = WorkerJobPayload {
                socket_path: paths.socket_path.to_string_lossy().to_string(),
                config_path: config_path.as_ref().map(|p| p.to_string_lossy().to_string()),
                spec_files: chunk,
                grep: opts.grep.clone(),
                line_filter: single_line,
                line_filters: line_filters.clone(),
                project_name: project_name.clone(),
                project_use: project_use.clone(),
                engine_override: opts.engine_override,
                update_snapshots: opts.update_snapshots,
                retries,
                forbid_only: opts.forbid_only,
                results_dir: results_dir.to_string_lossy().to_string(),
            };
            let rt_bin = runtime_bin.clone();
            let ws_path = worker_script.clone();
            let nm_root = node_modules_root.clone();
            let p_dir = pkg_dir.clone();

            join_handles.push(tokio::spawn(async move {
                run_single_worker(
                    &rt_bin,
                    is_bun,
                    &ws_path,
                    &nm_root,
                    &p_dir,
                    &job,
                    machine_stdout,
                )
                .await
            }));
        }

        for h in join_handles {
            let (chunk_res, crashed_msg) = h.await??;
            all_results.extend(chunk_res);
            if let Some(msg) = crashed_msg {
                worker_crashed = true;
                eprintln!("{msg}");
            }
        }
    }

    for mut s in managed_servers.into_iter().rev() {
        s.shutdown().await;
    }

    let elapsed_ms = suite_started.elapsed().as_millis() as u64;
    let total_rss_mb = match send_command(paths, "default", Command::Status, false).await {
        Ok(resp) => match resp.data {
            Some(ResponsePayload::Status(st)) => Some(st.total_rss_bytes as f64 / (1024.0 * 1024.0)),
            _ => None,
        },
        Err(_) => None,
    };

    for reporter_kind in &reporters {
        render_report(reporter_kind, &all_results, elapsed_ms, total_rss_mb, &results_dir)?;
    }

    let any_failed = worker_crashed || all_results.iter().any(|r| r.status == "failed");
    Ok(if any_failed { 1 } else { 0 })
}

fn build_node_path_env(node_modules_root: &Path) -> std::ffi::OsString {
    let mut entries = vec![node_modules_root.to_path_buf()];
    if let Some(existing) = std::env::var_os("NODE_PATH") {
        entries.extend(std::env::split_paths(&existing));
    }
    std::env::join_paths(entries).unwrap_or_else(|_| node_modules_root.as_os_str().to_os_string())
}

fn build_node_register_hooks_import_arg(pkg_index: &Path) -> String {
    let index_json = serde_json::to_string(&pkg_index.to_string_lossy().to_string())
        .unwrap_or_else(|_| "\"\"".to_string());
    let hook_code = format!(
        r#"import {{ registerHooks }} from 'node:module';
import fs from 'node:fs';
import path from 'node:path';
import {{ fileURLToPath, pathToFileURL }} from 'node:url';
const TARGET_URL = pathToFileURL({index_json}).href;
const PR_SPECS = new Set(['@crewkit/playright', '@crewkit/playright/test', '@playright/test', '@playright/test/test']);
registerHooks({{
  resolve(specifier, ctx, next) {{
    if (PR_SPECS.has(specifier)) {{
      return {{ url: TARGET_URL, shortCircuit: true }};
    }}
    try {{
      return next(specifier, ctx);
    }} catch (err) {{
      if ((specifier.startsWith('./') || specifier.startsWith('../')) && ctx.parentURL?.startsWith('file:')) {{
        const parentDir = path.dirname(fileURLToPath(ctx.parentURL));
        const raw = path.resolve(parentDir, specifier);
        const candidates = [
          raw + '.ts',
          raw + '.tsx',
          raw + '.mts',
          raw + '.cts',
          path.join(raw, 'index.ts'),
          path.join(raw, 'index.tsx'),
          path.join(raw, 'index.mts'),
        ];
        if (raw.endsWith('.js')) candidates.push(raw.slice(0, -3) + '.ts');
        if (raw.endsWith('.mjs')) candidates.push(raw.slice(0, -4) + '.mts');
        if (raw.endsWith('.jsx')) candidates.push(raw.slice(0, -4) + '.tsx');
        for (const c of candidates) {{
          if (fs.existsSync(c)) {{
            return {{ url: pathToFileURL(c).href, shortCircuit: true }};
          }}
        }}
      }}
      throw err;
    }}
  }}
}});"#
    );
    format!(
        "--import=data:text/javascript;base64,{}",
        encode_base64(hook_code.as_bytes())
    )
}

async fn run_single_worker(
    runtime_bin: &str,
    is_bun: bool,
    worker_script: &Path,
    node_modules_root: &Path,
    pkg_dir: &Path,
    job: &WorkerJobPayload,
    machine_stdout: bool,
) -> anyhow::Result<(Vec<TestResultEvent>, Option<String>)> {
    let mut cmd = TokioCommand::new(runtime_bin);
    cmd.env("NODE_PATH", build_node_path_env(node_modules_root));
    cmd.env("PLAYRIGHT_WORKER_JOB", serde_json::to_string(job)?);

    if is_bun {
        cmd.arg("--no-install");
    } else {
        let pkg_index = resolve_index_entrypoint(pkg_dir, false);
        cmd.arg(build_node_register_hooks_import_arg(&pkg_index));
    }

    cmd.arg(worker_script);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    let mut child = cmd.spawn()?;
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();

    let stderr_task = tokio::spawn(async move {
        let mut buf = String::new();
        let mut reader = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = reader.next_line().await {
            buf.push_str(&line);
            buf.push('\n');
        }
        buf
    });

    let mut events = Vec::new();
    let mut lines = BufReader::new(stdout).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if let Some((prefix, json_str)) = line.split_once("__PR_EVENT__:") {
            if !prefix.is_empty() {
                if machine_stdout {
                    eprintln!("{prefix}");
                } else {
                    println!("{prefix}");
                }
            }
            if let Ok(ev) = serde_json::from_str::<TestResultEvent>(json_str) {
                events.push(ev);
            }
        } else if machine_stdout {
            eprintln!("{line}");
        } else {
            println!("{line}");
        }
    }

    let status = child.wait().await?;
    let err_out = stderr_task.await.unwrap_or_default();
    if !status.success() {
        let crash_msg = if err_out.trim().is_empty() {
            format!("test worker exited abnormally ({status})")
        } else {
            format!("test worker failed ({status}):\n{err_out}")
        };
        return Ok((events, Some(crash_msg)));
    }
    Ok((events, None))
}

fn is_inside_node_modules(pkg_dir: &Path) -> bool {
    pkg_dir.components().any(|c| c.as_os_str() == "node_modules")
}

fn resolve_worker_entrypoint(pkg_dir: &Path, is_bun: bool) -> PathBuf {
    let dist_worker = pkg_dir.join("dist").join("worker.js");
    let src_worker = pkg_dir.join("src").join("worker.ts");
    // Node.js rejects TS stripping under node_modules (ERR_UNSUPPORTED_NODE_MODULES_TYPE_STRIPPING)
    // and older Node LTS versions do not support unflagged `.ts` execution.
    if (!is_bun || is_inside_node_modules(pkg_dir)) && dist_worker.exists() {
        return dist_worker;
    }
    if src_worker.exists() {
        src_worker
    } else {
        dist_worker
    }
}

fn resolve_index_entrypoint(pkg_dir: &Path, is_bun: bool) -> PathBuf {
    let dist_index = pkg_dir.join("dist").join("index.js");
    let src_index = pkg_dir.join("src").join("index.ts");
    if (!is_bun || is_inside_node_modules(pkg_dir)) && dist_index.exists() {
        return dist_index;
    }
    if pkg_dir.join("src").join("worker.ts").exists() && src_index.exists() {
        return src_index;
    }
    if dist_index.exists() {
        return dist_index;
    }
    src_index
}

pub(crate) fn resolve_test_package_dir(cwd: &Path, paths: &RuntimePaths) -> anyhow::Result<PathBuf> {
    if let Ok(env_dir) = std::env::var("PLAYRIGHT_TEST_PKG_DIR") {
        let p = PathBuf::from(&env_dir);
        if p.join("package.json").exists() {
            return Ok(p);
        }
    }

    for sub in [
        Path::new("@crewkit").join("playright"),
        Path::new("@playright").join("test"),
    ] {
        for anc in cwd.ancestors() {
            let cand = anc.join("node_modules").join(&sub);
            if cand.join("package.json").exists() {
                return Ok(cand.canonicalize().unwrap_or(cand));
            }
        }
    }

    // Prefer workspace/binary-adjacent packages over stale global ~/.playright/sdk/test during local development
    if let Ok(exe) = std::env::current_exe() {
        for anc in exe.ancestors() {
            let cand = anc.join("packages").join("test");
            if cand.join("package.json").exists() {
                return Ok(cand.canonicalize().unwrap_or(cand));
            }
            let share_sdk = anc.join("share").join("playright").join("sdk").join("test");
            if share_sdk.join("package.json").exists() {
                return Ok(share_sdk.canonicalize().unwrap_or(share_sdk));
            }
        }
    }

    let runtime_sdk = paths.runtime_dir.join("sdk").join("test");
    if runtime_sdk.join("package.json").exists() {
        return Ok(runtime_sdk.canonicalize().unwrap_or(runtime_sdk));
    }

    let compile_time = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../packages/test"));
    if compile_time.join("package.json").exists() {
        return Ok(compile_time.canonicalize().unwrap_or(compile_time));
    }

    for anc in cwd.ancestors() {
        let cand = anc.join("packages").join("test");
        if cand.join("package.json").exists() {
            return Ok(cand.canonicalize().unwrap_or(cand));
        }
    }

    anyhow::bail!("could not locate @crewkit/playright package; run install.sh or set PLAYRIGHT_TEST_PKG_DIR")
}

fn ensure_symlink_alias(link_path: &Path, pkg_dir: &Path) -> anyhow::Result<bool> {
    if link_path.exists() && std::fs::read_link(link_path).is_err() {
        // Real installed package already present; keep untouched
        return Ok(false);
    }
    if let (Ok(cur_canon), Ok(target_canon)) = (link_path.canonicalize(), pkg_dir.canonicalize()) {
        if cur_canon == target_canon {
            // Preserve valid relative symlinks (e.g. pnpm virtual store links).
            return Ok(false);
        }
    }
    if let Some(parent) = link_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let needs_link = match std::fs::read_link(link_path) {
        Ok(cur) => cur != pkg_dir,
        Err(_) => true,
    };
    if needs_link {
        if std::fs::symlink_metadata(link_path).is_ok() {
            let _ = std::fs::remove_file(link_path);
            let _ = std::fs::remove_dir_all(link_path);
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(pkg_dir, link_path)?;
        return Ok(true);
    }
    Ok(false)
}

pub(crate) fn ensure_project_sdk_symlink(
    project_dir: &Path,
    pkg_dir: &Path,
) -> anyhow::Result<Option<PathBuf>> {
    let primary_link = project_dir.join("node_modules").join("@crewkit").join("playright");
    let legacy_link = project_dir.join("node_modules").join("@playright").join("test");
    let created_primary = ensure_symlink_alias(&primary_link, pkg_dir)?;
    let _ = ensure_symlink_alias(&legacy_link, pkg_dir)?;
    if created_primary {
        Ok(Some(primary_link))
    } else {
        Ok(None)
    }
}

fn ensure_runtime_symlink(paths: &RuntimePaths, pkg_dir: &Path) -> anyhow::Result<PathBuf> {
    let nm_root = paths.runtime_dir.join("node_modules");
    let primary_link = nm_root.join("@crewkit").join("playright");
    let legacy_link = nm_root.join("@playright").join("test");
    let _ = ensure_symlink_alias(&primary_link, pkg_dir)?;
    let _ = ensure_symlink_alias(&legacy_link, pkg_dir)?;
    Ok(nm_root)
}

fn node_meets_min_version(node_bin: &str) -> Result<(), String> {
    let out = std::process::Command::new(node_bin)
        .args(["-p", "process.versions.node"])
        .output()
        .map_err(|e| format!("failed checking Node.js version: {e}"))?;
    if !out.status.success() {
        return Err("failed querying Node.js version".to_string());
    }
    let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let mut parts = raw.split('.');
    let maj = parts.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
    let min = parts.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
    let pat = parts.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
    if (maj, min, pat) >= (22, 18, 0) {
        Ok(())
    } else {
        Err(format!(
            "found Node v{raw}, which lacks unflagged TypeScript + registerHooks support (requires Node.js >= 22.18.0 or Bun)"
        ))
    }
}

fn detect_js_runtime() -> anyhow::Result<(String, bool)> {
    let candidates: Vec<String> = match std::env::var("PLAYRIGHT_JS_RUNTIME") {
        Ok(pref) if !pref.trim().is_empty() => vec![pref.trim().to_string()],
        _ => vec!["bun".to_string(), "node".to_string()],
    };
    let mut rejection_notes = Vec::new();
    for bin in candidates {
        let resolved_opt = if Path::new(&bin).is_absolute() && Path::new(&bin).exists() {
            Some(bin.clone())
        } else {
            let path_var = std::env::var_os("PATH").unwrap_or_default();
            std::env::split_paths(&path_var).find_map(|dir| {
                let p = dir.join(&bin);
                p.is_file().then(|| p.to_string_lossy().to_string())
            })
        };
        if let Some(resolved) = resolved_opt {
            let file_name = Path::new(&resolved)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            let is_bun = file_name == "bun" || file_name.starts_with("bun.");
            if !is_bun {
                if let Err(reason) = node_meets_min_version(&resolved) {
                    rejection_notes.push(reason);
                    continue;
                }
            }
            return Ok((resolved, is_bun));
        }
    }
    if !rejection_notes.is_empty() {
        anyhow::bail!("{}", rejection_notes.join("; "));
    }
    anyhow::bail!("neither `bun` nor Node.js >= 22.18.0 found on PATH for running @crewkit/playright specs")
}

fn find_config_path(cwd: &Path, explicit: Option<&str>) -> anyhow::Result<Option<PathBuf>> {
    if let Some(p) = explicit {
        let pb = PathBuf::from(p);
        let abs = if pb.is_absolute() { pb } else { cwd.join(pb) };
        if !abs.exists() {
            anyhow::bail!("config file not found: {}", abs.display());
        }
        return Ok(Some(abs));
    }
    for anc in cwd.ancestors() {
        for name in [
            "playright.config.ts",
            "playright.config.mts",
            "playright.config.cts",
            "playright.config.js",
            "playright.config.mjs",
            "playright.config.cjs",
        ] {
            let cand = anc.join(name);
            if cand.exists() {
                return Ok(Some(cand));
            }
        }
    }
    Ok(None)
}

async fn load_config_metadata(
    runtime_bin: &str,
    is_bun: bool,
    config_path: &Path,
    node_modules_root: &Path,
    pkg_dir: &Path,
) -> anyhow::Result<LoadedConfigMeta> {
    let mut cmd = TokioCommand::new(runtime_bin);
    cmd.env("NODE_PATH", build_node_path_env(node_modules_root));
    if is_bun {
        cmd.arg("--no-install");
    } else {
        let pkg_index = resolve_index_entrypoint(pkg_dir, false);
        cmd.arg(build_node_register_hooks_import_arg(&pkg_index));
    }
    let script = format!(
        "import {{ pathToFileURL }} from 'node:url'; const m = await import(pathToFileURL({:?}).href); console.log('__PR_CONFIG__:' + JSON.stringify(m.default ?? m));",
        config_path.to_string_lossy()
    );
    cmd.args(["-e", &script]);
    let out = cmd.output().await?;
    if !out.status.success() {
        anyhow::bail!(
            "failed to load {}: {}",
            config_path.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let stdout_str = String::from_utf8_lossy(&out.stdout);
    let json_line = stdout_str
        .lines()
        .rev()
        .find_map(|l| l.trim().strip_prefix("__PR_CONFIG__:"))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "config loader did not emit __PR_CONFIG__ marker for {}",
                config_path.display()
            )
        })?;
    let meta: LoadedConfigMeta = serde_json::from_str(json_line).map_err(|e| {
        anyhow::anyhow!("invalid config JSON in {}: {e}", config_path.display())
    })?;
    Ok(meta)
}

fn split_spec_target_line(raw: &str) -> (&str, Option<u32>) {
    if let Some((left, right)) = raw.rsplit_once(':') {
        if !right.is_empty() && right.chars().all(|c| c.is_ascii_digit()) {
            // Support both `file.spec.ts:line` and `file.spec.ts:line:col`
            if let Some((left2, mid)) = left.rsplit_once(':') {
                if !mid.is_empty() && mid.chars().all(|c| c.is_ascii_digit()) {
                    return (left2, mid.parse::<u32>().ok());
                }
            }
            return (left, right.parse::<u32>().ok());
        }
    }
    (raw, None)
}

fn discover_specs(
    cwd: &Path,
    config_dir: &Path,
    targets: &[String],
    config_test_dir: Option<&str>,
) -> anyhow::Result<(Vec<PathBuf>, HashMap<String, u32>)> {
    let mut files = Vec::new();
    let mut line_filters: HashMap<String, u32> = HashMap::new();
    let mut seen = HashSet::new();

    if targets.is_empty() {
        let base_dir = if let Some(td) = config_test_dir {
            let td_path = Path::new(td);
            if td_path.is_absolute() {
                td_path.to_path_buf()
            } else {
                config_dir.join(td_path)
            }
        } else if config_dir.join("tests").exists() {
            config_dir.join("tests")
        } else if config_dir.join("e2e").exists() {
            config_dir.join("e2e")
        } else if cwd.join("tests").exists() {
            cwd.join("tests")
        } else if cwd.join("e2e").exists() {
            cwd.join("e2e")
        } else {
            config_dir.to_path_buf()
        };
        walk_specs(&base_dir, &mut files, &mut seen);
    } else {
        for raw in targets {
            let (path_str, line_opt) = split_spec_target_line(raw);
            let p = PathBuf::from(path_str);
            let abs = if p.is_absolute() { p } else { cwd.join(p) };
            if abs.is_dir() {
                walk_specs(&abs, &mut files, &mut seen);
            } else if abs.exists() {
                let canon = abs.canonicalize().unwrap_or(abs);
                if let Some(ln) = line_opt {
                    line_filters.insert(canon.to_string_lossy().to_string(), ln);
                }
                if seen.insert(canon.clone()) {
                    files.push(canon);
                }
            } else {
                anyhow::bail!("test target not found: {}", abs.display());
            }
        }
    }

    files.sort();
    Ok((files, line_filters))
}

fn walk_specs(dir: &Path, out: &mut Vec<PathBuf>, seen: &mut HashSet<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if matches!(
            name,
            "node_modules" | ".git" | "target" | "dist" | ".playright" | "__screenshots__" | "test-results"
        ) {
            continue;
        }
        if p.is_dir() {
            walk_specs(&p, out, seen);
        } else if is_spec_file(name) {
            let canon = p.canonicalize().unwrap_or(p);
            if seen.insert(canon.clone()) {
                out.push(canon);
            }
        }
    }
}

fn is_spec_file(name: &str) -> bool {
    name.ends_with(".spec.ts")
        || name.ends_with(".test.ts")
        || name.ends_with(".spec.mts")
        || name.ends_with(".test.mts")
        || name.ends_with(".spec.cts")
        || name.ends_with(".test.cts")
        || name.ends_with(".spec.tsx")
        || name.ends_with(".test.tsx")
        || name.ends_with(".spec.js")
        || name.ends_with(".test.js")
        || name.ends_with(".spec.mjs")
        || name.ends_with(".test.mjs")
        || name.ends_with(".spec.cjs")
        || name.ends_with(".test.cjs")
        || name.ends_with(".spec.jsx")
        || name.ends_with(".test.jsx")
}

fn normalize_reporter_name(raw: &str) -> String {
    match raw.to_ascii_lowercase().as_str() {
        "html" | "list" | "line" | "dot" => "terminal".to_string(),
        other => other.to_string(),
    }
}

fn choose_reporters(cli_arg: Option<&str>, cfg_val: Option<&serde_json::Value>) -> Vec<String> {
    if let Some(r) = cli_arg {
        return vec![normalize_reporter_name(r)];
    }
    if let Some(v) = cfg_val {
        if let Some(s) = v.as_str() {
            return vec![normalize_reporter_name(s)];
        }
        if let Some(arr) = v.as_array() {
            let mut list: Vec<String> = Vec::new();
            for x in arr {
                let raw = x.as_str().map(str::to_string).or_else(|| {
                    x.as_array()
                        .and_then(|pair| pair.first())
                        .and_then(|n| n.as_str())
                        .map(str::to_string)
                });
                if let Some(name) = raw {
                    let norm = normalize_reporter_name(&name);
                    if !list.contains(&norm) {
                        list.push(norm);
                    }
                }
            }
            if !list.is_empty() {
                return list;
            }
        }
    }
    vec!["terminal".to_string()]
}

fn render_report(
    reporter: &str,
    results: &[TestResultEvent],
    elapsed_ms: u64,
    total_rss_mb: Option<f64>,
    results_dir: &Path,
) -> anyhow::Result<()> {
    let passed = results.iter().filter(|r| r.status == "passed").count();
    let failed = results.iter().filter(|r| r.status == "failed").count();
    let skipped = results.iter().filter(|r| r.status == "skipped").count();

    match reporter {
        "json" => {
            let payload = serde_json::json!({
                "stats": {
                    "passed": passed,
                    "failed": failed,
                    "skipped": skipped,
                    "durationMs": elapsed_ms,
                    "daemonTotalRssMb": total_rss_mb,
                },
                "tests": results,
            });
            let _ = std::fs::create_dir_all(results_dir);
            let _ = std::fs::write(
                results_dir.join("results.json"),
                serde_json::to_string_pretty(&payload)?,
            );
            println!("{}", serde_json::to_string_pretty(&payload)?);
        }
        "junit" => {
            let mut xml = format!(
                "<testsuite tests=\"{}\" failures=\"{}\" skipped=\"{}\" time=\"{:.3}\">\n",
                results.len(),
                failed,
                skipped,
                elapsed_ms as f64 / 1000.0
            );
            for r in results {
                let name = xml_escape(&r.titlePath_str());
                let cls = xml_escape(&r.file);
                let sec = r.duration_ms as f64 / 1000.0;
                xml.push_str(&format!(
                    "  <testcase classname=\"{cls}\" name=\"{name}\" time=\"{sec:.3}\""
                ));
                if r.status == "failed" {
                    let msg = xml_escape(r.error_message.as_deref().unwrap_or("failed"));
                    xml.push_str(&format!(">\n    <failure message=\"{msg}\" />\n  </testcase>\n"));
                } else if r.status == "skipped" {
                    xml.push_str(">\n    <skipped />\n  </testcase>\n");
                } else {
                    xml.push_str(" />\n");
                }
            }
            xml.push_str("</testsuite>\n");
            let _ = std::fs::create_dir_all(results_dir);
            let _ = std::fs::write(results_dir.join("junit.xml"), &xml);
            println!("{xml}");
        }
        "agent" => {
            for r in results {
                if r.status == "passed" {
                    println!(
                        "PASS  {}:{} > {} [{}] ({}ms)",
                        r.file,
                        r.line,
                        r.titlePath_str(),
                        r.project_name,
                        r.duration_ms
                    );
                } else if r.status == "skipped" {
                    println!("SKIP  {}:{} > {}", r.file, r.line, r.titlePath_str());
                } else {
                    println!(
                        "FAIL  {}:{} > {} [{}] ({}ms)",
                        r.file,
                        r.line,
                        r.titlePath_str(),
                        r.project_name,
                        r.duration_ms
                    );
                    if let Some(ref msg) = r.error_message {
                        println!("  Error: {msg}");
                    }
                    if let Some(ref loc) = r.locator {
                        println!("    Locator: {loc}");
                    }
                    if let Some(ref exp) = r.expected {
                        println!("    Expected: {exp}");
                    }
                    if let Some(ref act) = r.actual {
                        println!("    Received: {act}");
                    }
                    if let Some(ref near) = r.near_matches {
                        if !near.is_empty() {
                            println!("\n  Near Matches on Page:");
                            for (i, m) in near.iter().enumerate() {
                                println!("    {}. [role={}] {:?}", i + 1, m.role, m.name);
                            }
                        }
                    }
                    if r.failure_som_path.is_some() || r.diff_paths.is_some() {
                        println!("\n  Visual Evidence:");
                        if let Some(ref som) = r.failure_som_path {
                            println!("    Failure Snapshot (SoM): {som}");
                        }
                        if let Some(ref dp) = r.diff_paths {
                            println!("    Expected: {}", dp.expected);
                            println!("    Actual:   {}", dp.actual);
                            if let Some(ref d) = dp.diff {
                                println!("    Diff:     {d}");
                            }
                        }
                    }
                    if !r.telemetry_events.is_empty() {
                        println!("\n  Telemetry Window (last {} events before failure):", r.telemetry_events.len());
                        for ev in &r.telemetry_events {
                            let kind = &ev["kind"];
                            match kind["type"].as_str().unwrap_or("") {
                                "http_failure" => {
                                    println!(
                                        "    [network] HTTP {} {} {} -> {}",
                                        kind["status"],
                                        kind["method"].as_str().unwrap_or(""),
                                        kind["url"].as_str().unwrap_or(""),
                                        kind["body_preview"].as_str().unwrap_or("")
                                    );
                                }
                                "console_error" | "uncaught_error" => {
                                    println!(
                                        "    [console.error] {}",
                                        kind["message"].as_str().unwrap_or("")
                                    );
                                }
                                other => {
                                    println!("    [{other}] {}", kind);
                                }
                            }
                        }
                    }
                    println!("\n  Re-run single test:\n    playright test {}:{}\n", r.file, r.line);
                }
            }
            let ram_note = total_rss_mb
                .map(|m| format!(" | playrightd RAM: {m:.1} MB"))
                .unwrap_or_default();
            println!(
                "{passed} passed, {failed} failed, {skipped} skipped in {elapsed_ms}ms{ram_note}"
            );
        }
        _ => {
            for r in results {
                let tag = match r.status.as_str() {
                    "passed" => "PASS",
                    "skipped" => "SKIP",
                    _ => "FAIL",
                };
                println!(
                    "  {tag}  {} [{}] ({}ms)",
                    r.titlePath_str(),
                    r.project_name,
                    r.duration_ms
                );
                if r.status == "failed" {
                    if let Some(ref msg) = r.error_message {
                        println!("        {msg}");
                    }
                    if let Some(ref som) = r.failure_som_path {
                        println!("        frame: {som}");
                    }
                }
            }
            let ram_note = total_rss_mb
                .map(|m| format!(" | playrightd RAM: {m:.1} MB"))
                .unwrap_or_default();
            println!(
                "\n{passed} passed, {failed} failed, {skipped} skipped in {elapsed_ms}ms{ram_note}"
            );
        }
    }

    Ok(())
}

impl TestResultEvent {
    #[allow(non_snake_case)]
    fn titlePath_str(&self) -> String {
        if self.title_path.is_empty() {
            self.title.clone()
        } else {
            self.title_path.join(" > ")
        }
    }
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

fn xml_escape(s: &str) -> String {
    strip_ansi(s)
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

async fn check_http_reachable(url: &str) -> bool {
    let (is_https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        (false, url)
    };

    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let host_port_raw = authority
        .rsplit_once('@')
        .map(|(_, hp)| hp)
        .unwrap_or(authority);
    if host_port_raw.is_empty() {
        return false;
    }

    let default_port = if is_https { 443 } else { 80 };
    let has_port = if host_port_raw.starts_with('[') {
        host_port_raw.contains("]:")
    } else {
        host_port_raw.contains(':')
    };
    let addr = if has_port {
        host_port_raw.to_string()
    } else {
        format!("{host_port_raw}:{default_port}")
    };

    let Ok(mut stream) = tokio::net::TcpStream::connect(&addr).await else {
        return false;
    };
    if is_https {
        return true;
    }
    let req = format!(
        "GET {path} HTTP/1.0\r\nHost: {host_port_raw}\r\nConnection: close\r\n\r\n"
    );
    if stream.write_all(req.as_bytes()).await.is_err() {
        return false;
    }
    let mut buf = [0u8; 64];
    match tokio::time::timeout(
        std::time::Duration::from_millis(500),
        stream.read(&mut buf),
    )
    .await
    {
        Ok(Ok(n)) if n > 0 => {
            let head = String::from_utf8_lossy(&buf[..n]);
            head.starts_with("HTTP/")
        }
        _ => false,
    }
}

async fn wait_for_http_ready(url: &str, timeout_ms: u64) -> anyhow::Result<()> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
    while tokio::time::Instant::now() < deadline {
        if check_http_reachable(url).await {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    anyhow::bail!("webServer did not become reachable at {url} within {timeout_ms}ms")
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}
