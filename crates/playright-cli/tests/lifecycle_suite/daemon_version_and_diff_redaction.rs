//! Track 1 (`T1-1` & `T1-2`) acceptance tests:
//! - Proactive local daemon version handshake & safe auto-restart (cases a–f + `--listen`)
//! - `EngineDiffCapsule` complete secret redaction (`diff-engines --json`)

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
#[cfg(target_os = "macos")]
use std::time::Instant;

use playright_daemon::config::RuntimePaths;
use playright_protocol::framing::{read_frame, read_handshake, write_frame};
use playright_protocol::{
    Command, DaemonStatus, ResponsePayload, ResponseStatus, RpcRequest, RpcResponse,
    PROTOCOL_VERSION,
};
use tokio::net::UnixListener;

#[cfg(target_os = "macos")]
use crate::common::{respond_extra, start_http_server};
use crate::common::{playright_bin, unique_temp_dir};

struct MockDaemonConfig {
    daemon_version: String,
    daemon_pid: u32,
    hot_tabs: usize,
    frozen_tabs: usize,
    active_worker_leases: u32,
    active_web_server_leases: u32,
}

struct MockDaemonHandle {
    status_calls: Arc<AtomicUsize>,
    shutdown_calls: Arc<AtomicUsize>,
    auth_list_calls: Arc<AtomicUsize>,
    stopped: Arc<AtomicBool>,
    socket_path: PathBuf,
    task: tokio::task::JoinHandle<()>,
}

impl MockDaemonHandle {
    async fn stop(self) {
        let already_stopped = self.stopped.load(Ordering::SeqCst);
        self.task.abort();
        let _ = self.task.await;
        if !already_stopped {
            let _ = fs::remove_file(&self.socket_path);
        }
    }
}

async fn start_mock_daemon(paths: &RuntimePaths, cfg: MockDaemonConfig) -> MockDaemonHandle {
    paths.ensure_dirs().unwrap();
    let _ = fs::remove_file(&paths.socket_path);
    let listener = UnixListener::bind(&paths.socket_path).unwrap();

    // Hold `daemon-instance.lock` just like real `playrightd`.
    #[cfg(unix)]
    let instance_lock = {
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::io::AsRawFd;
        let lock_path = paths.runtime_dir.join("daemon-instance.lock");
        let file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .open(&lock_path)
            .unwrap();
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(rc, 0, "mock daemon failed to acquire daemon-instance.lock");
        file
    };

    let status_calls = Arc::new(AtomicUsize::new(0));
    let shutdown_calls = Arc::new(AtomicUsize::new(0));
    let auth_list_calls = Arc::new(AtomicUsize::new(0));
    let stopped = Arc::new(AtomicBool::new(false));

    let st_calls = Arc::clone(&status_calls);
    let sd_calls = Arc::clone(&shutdown_calls);
    let al_calls = Arc::clone(&auth_list_calls);
    let stopped_flag = Arc::clone(&stopped);
    let sock_path = paths.socket_path.clone();
    let ver_path = paths.daemon_version_path.clone();

    let task = tokio::spawn(async move {
        #[cfg(unix)]
        let _lock_guard = instance_lock;

        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let Ok(fmt) = read_handshake(&mut sock).await else {
                continue;
            };
            let mut should_exit = false;
            loop {
                let Ok(Some(req)) = read_frame::<_, RpcRequest>(&mut sock, fmt).await else {
                    break;
                };
                let (data, exit_now) = match req.command {
                    Command::Status => {
                        st_calls.fetch_add(1, Ordering::SeqCst);
                        (
                            Some(ResponsePayload::Status(DaemonStatus {
                                daemon_pid: cfg.daemon_pid,
                                uptime_secs: 10,
                                daemon_rss_bytes: 1024 * 1024,
                                chromium_pid: None,
                                chromium_tree_rss_bytes: 0,
                                webkit_pid: None,
                                webkit_tree_rss_bytes: 0,
                                total_rss_bytes: 1024 * 1024,
                                hot_tabs: cfg.hot_tabs,
                                frozen_tabs: cfg.frozen_tabs,
                                cold_tabs: 0,
                                prewarmed_contexts: 0,
                                max_hot_tabs: 4,
                                active_worker_leases: cfg.active_worker_leases,
                                active_web_server_leases: cfg.active_web_server_leases,
                                headed: false,
                                daemon_version: cfg.daemon_version.clone(),
                                launch_info: None,
                            })),
                            false,
                        )
                    }
                    Command::AuthList => {
                        al_calls.fetch_add(1, Ordering::SeqCst);
                        (Some(ResponsePayload::AuthList(Vec::new())), false)
                    }
                    Command::Ping => (Some(ResponsePayload::Pong), false),
                    Command::Shutdown => {
                        sd_calls.fetch_add(1, Ordering::SeqCst);
                        (
                            Some(ResponsePayload::Ack {
                                message: "shutting down".to_string(),
                            }),
                            true,
                        )
                    }
                    _ => (
                        Some(ResponsePayload::Ack {
                            message: "ok".to_string(),
                        }),
                        false,
                    ),
                };
                let resp = RpcResponse {
                    protocol_version: PROTOCOL_VERSION,
                    request_id: req.request_id,
                    session_id: req.session_id,
                    status: ResponseStatus::Ok,
                    elapsed_ms: 0,
                    data,
                    telemetry_delta: None,
                    error: None,
                    telemetry_total_recorded: None,
                    page_url: None,
                    visited_routes: Vec::new(),
                };
                let _ = write_frame(&mut sock, fmt, &resp).await;
                if exit_now {
                    should_exit = true;
                    break;
                }
            }
            if should_exit {
                break;
            }
        }
        drop(listener);
        let _ = fs::remove_file(&sock_path);
        let _ = fs::remove_file(&ver_path);
        stopped_flag.store(true, Ordering::SeqCst);
    });

    MockDaemonHandle {
        status_calls,
        shutdown_calls,
        auth_list_calls,
        stopped,
        socket_path: paths.socket_path.clone(),
        task,
    }
}

fn run_cli(runtime_dir: &Path, args: &[&str]) -> Output {
    StdCommand::new(playright_bin())
        .args(args)
        .env("PLAYRIGHT_RUNTIME_DIR", runtime_dir)
        .env("PLAYRIGHT_SKIP_BROWSER_DOWNLOAD", "1")
        .env_remove("PLAYRIGHT_REMOTE")
        .env_remove("PLAYRIGHT_REMOTE_TOKEN")
        .env_remove("PLAYRIGHT_REMOTE_TOKEN_FILE")
        .stdin(Stdio::null())
        .output()
        .expect("failed to execute playright CLI")
}

struct RuntimeCleanup(PathBuf);

impl Drop for RuntimeCleanup {
    fn drop(&mut self) {
        if self.0.join("playrightd.sock").exists() || self.0.join("playrightd.pid").exists() {
            let _ = run_cli(&self.0, &["daemon", "stop"]);
        }
        if let Some(parent) = self.0.parent() {
            let _ = fs::remove_dir_all(parent);
        } else {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

/// Case (a): Matching `daemon.version` connects directly with 0 extra `Command::Status` RPCs.
#[tokio::test]
async fn t1_1_a_matching_marker_makes_zero_extra_status_rpcs() {
    let dir = unique_temp_dir("t1", "match");
    let rt = dir.join("rt");
    let _cleanup = RuntimeCleanup(rt.clone());
    let paths = RuntimePaths::from_root(rt.clone());

    let mock = start_mock_daemon(
        &paths,
        MockDaemonConfig {
            daemon_version: env!("CARGO_PKG_VERSION").to_string(),
            daemon_pid: 999_990,
            hot_tabs: 0,
            frozen_tabs: 0,
            active_worker_leases: 0,
            active_web_server_leases: 0,
        },
    )
    .await;
    fs::write(&paths.daemon_version_path, env!("CARGO_PKG_VERSION")).unwrap();

    let out = tokio::task::spawn_blocking({
        let rt = rt.clone();
        move || run_cli(&rt, &["auth", "list"])
    })
    .await
    .unwrap();
    assert!(
        out.status.success(),
        "auth list failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(mock.auth_list_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        mock.status_calls.load(Ordering::SeqCst),
        0,
        "matching daemon.version fast path MUST make 0 extra Command::Status RPCs"
    );
    assert_eq!(mock.shutdown_calls.load(Ordering::SeqCst), 0);

    mock.stop().await;
}

/// Case (b): Stale idle daemon auto-restarts, PID changes, sanitized stderr notice is printed,
/// `daemon.version` has mode 0o600 and is removed cleanly on `daemon stop`.
#[tokio::test]
async fn t1_1_b_stale_idle_daemon_auto_restarts_with_sanitized_stderr() {
    let dir = unique_temp_dir("t1", "idle");
    let rt = dir.join("rt");
    let _cleanup = RuntimeCleanup(rt.clone());
    let paths = RuntimePaths::from_root(rt.clone());

    let stale_pid = 999_991u32;
    let mock = start_mock_daemon(
        &paths,
        MockDaemonConfig {
            daemon_version: "0.0.1-stale\x1b[31m\n".to_string(),
            daemon_pid: stale_pid,
            hot_tabs: 0,
            frozen_tabs: 0,
            active_worker_leases: 0,
            active_web_server_leases: 0,
        },
    )
    .await;
    fs::write(&paths.daemon_version_path, "0.0.1-stale").unwrap();

    let out = tokio::task::spawn_blocking({
        let rt = rt.clone();
        move || run_cli(&rt, &["auth", "list"])
    })
    .await
    .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "auth list failed: stderr={stderr}");
    assert_eq!(
        mock.shutdown_calls.load(Ordering::SeqCst),
        1,
        "stale idle mock must receive Command::Shutdown"
    );
    assert!(
        mock.stopped.load(Ordering::SeqCst),
        "stale idle mock must have stopped"
    );
    assert!(
        stderr.contains(&format!(
            "playright: restarted stale daemon 0.0.1-stale -> {}",
            env!("CARGO_PKG_VERSION")
        )),
        "expected sanitized restart notice in stderr, got: {stderr:?}"
    );
    assert!(
        !stderr.contains('\x1b'),
        "ANSI escape sequences must be stripped from stderr: {stderr:?}"
    );

    // Verify new real daemon is running with a different PID and 0600 current version marker.
    let status_out = tokio::task::spawn_blocking({
        let rt = rt.clone();
        move || run_cli(&rt, &["daemon", "status", "--json"])
    })
    .await
    .unwrap();
    assert!(status_out.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&status_out.stdout).unwrap();
    let new_pid = parsed["data"]["payload"]["daemon_pid"].as_u64().unwrap() as u32;
    assert_ne!(new_pid, stale_pid, "daemon PID must change after restart");
    assert_eq!(
        parsed["data"]["payload"]["daemon_version"].as_str(),
        Some(env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(
        fs::read_to_string(&paths.daemon_version_path)
            .unwrap()
            .trim(),
        env!("CARGO_PKG_VERSION")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&paths.daemon_version_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "daemon.version must be 0600");
    }

    // Stopping the real daemon cleanly must unlink daemon.version.
    let stop_out = tokio::task::spawn_blocking({
        let rt = rt.clone();
        move || run_cli(&rt, &["daemon", "stop"])
    })
    .await
    .unwrap();
    assert!(stop_out.status.success());
    assert!(
        !paths.daemon_version_path.exists(),
        "daemon.version must be removed on clean shutdown"
    );

    mock.stop().await;
}

/// Case (c): Stale busy daemon (`hot_tabs=1`, `active_worker_leases=1`, `active_web_server_leases=1`)
/// is refused cleanly without killing the mock.
#[tokio::test]
async fn t1_1_c_stale_busy_daemon_refused_for_tabs_and_leases() {
    let cases = [
        ("hot", 1usize, 0usize, 0u32, 0u32, "hot_tabs=1"),
        ("wrk", 0, 0, 1, 0, "active_worker_leases=1"),
        ("web", 0, 0, 0, 1, "active_web_server_leases=1"),
    ];

    for (tag, hot_tabs, frozen_tabs, active_worker_leases, active_web_server_leases, expected_field) in
        cases
    {
        let dir = unique_temp_dir("t1", tag);
        let rt = dir.join("rt");
        let _cleanup = RuntimeCleanup(rt.clone());
        let paths = RuntimePaths::from_root(rt.clone());

        let mock = start_mock_daemon(
            &paths,
            MockDaemonConfig {
                daemon_version: "0.0.1-stale\x1b[31m\n".to_string(),
                daemon_pid: 999_992,
                hot_tabs,
                frozen_tabs,
                active_worker_leases,
                active_web_server_leases,
            },
        )
        .await;
        fs::write(&paths.daemon_version_path, "0.0.1-stale").unwrap();

        let out = tokio::task::spawn_blocking({
            let rt = rt.clone();
            move || run_cli(&rt, &["auth", "list"])
        })
        .await
        .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success(),
            "case {tag}: stale busy daemon must cause non-zero exit"
        );
        assert_eq!(
            mock.shutdown_calls.load(Ordering::SeqCst),
            0,
            "case {tag}: stale busy mock must NOT be shut down"
        );
        assert!(
            !mock.stopped.load(Ordering::SeqCst),
            "case {tag}: stale busy mock must remain alive"
        );
        assert!(
            stderr.contains("0.0.1-stale")
                && stderr.contains(env!("CARGO_PKG_VERSION"))
                && stderr.contains(expected_field)
                && stderr.contains("playright daemon stop"),
            "case {tag}: error must name old/new versions, {expected_field}, and remediation: {stderr:?}"
        );
        assert!(
            !stderr.contains('\x1b'),
            "case {tag}: ANSI must be stripped: {stderr:?}"
        );

        mock.stop().await;
    }
}

/// Case (d): Symlinked or oversized `daemon.version` is ignored safely and falls back to
/// `Command::Status`.
#[cfg(unix)]
#[tokio::test]
async fn t1_1_d_symlinked_and_oversized_marker_falls_back_to_status() {
    // 1. Symlink pointing to current version on a stale idle mock must NOT trust the symlink;
    //    it must fall back to Command::Status, detect the stale daemon, and restart it.
    {
        let dir = unique_temp_dir("t1", "symlnk");
        let rt = dir.join("rt");
        let _cleanup = RuntimeCleanup(rt.clone());
        let paths = RuntimePaths::from_root(rt.clone());

        let mock = start_mock_daemon(
            &paths,
            MockDaemonConfig {
                daemon_version: "0.0.1-stale".to_string(),
                daemon_pid: 999_993,
                hot_tabs: 0,
                frozen_tabs: 0,
                active_worker_leases: 0,
                active_web_server_leases: 0,
            },
        )
        .await;
        let decoy = dir.join("decoy.version");
        fs::write(&decoy, env!("CARGO_PKG_VERSION")).unwrap();
        std::os::unix::fs::symlink(&decoy, &paths.daemon_version_path).unwrap();

        let out = tokio::task::spawn_blocking({
            let rt = rt.clone();
            move || run_cli(&rt, &["auth", "list"])
        })
        .await
        .unwrap();
        assert!(
            out.status.success(),
            "symlink fallback failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            mock.status_calls.load(Ordering::SeqCst) >= 1,
            "symlinked daemon.version must fall back to Command::Status"
        );
        assert_eq!(
            mock.shutdown_calls.load(Ordering::SeqCst),
            1,
            "stale idle daemon behind symlinked marker must be restarted"
        );
        mock.stop().await;
    }

    // 2. Oversized (> 64 bytes) marker on a current-version mock must fall back to
    //    Command::Status and reuse the daemon without restarting it.
    {
        let dir = unique_temp_dir("t1", "bigmrk");
        let rt = dir.join("rt");
        let _cleanup = RuntimeCleanup(rt.clone());
        let paths = RuntimePaths::from_root(rt.clone());

        let mock = start_mock_daemon(
            &paths,
            MockDaemonConfig {
                daemon_version: env!("CARGO_PKG_VERSION").to_string(),
                daemon_pid: 999_994,
                hot_tabs: 0,
                frozen_tabs: 0,
                active_worker_leases: 0,
                active_web_server_leases: 0,
            },
        )
        .await;
        fs::write(&paths.daemon_version_path, "x".repeat(128)).unwrap();

        let out = tokio::task::spawn_blocking({
            let rt = rt.clone();
            move || run_cli(&rt, &["auth", "list"])
        })
        .await
        .unwrap();
        assert!(
            out.status.success(),
            "oversized fallback failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            mock.status_calls.load(Ordering::SeqCst),
            1,
            "oversized daemon.version must fall back to Command::Status"
        );
        assert_eq!(
            mock.shutdown_calls.load(Ordering::SeqCst),
            0,
            "current-version daemon must not be restarted after oversized marker fallback"
        );
        assert_eq!(mock.auth_list_calls.load(Ordering::SeqCst), 1);
        mock.stop().await;
    }
}

/// Case (e): `daemon status` and `daemon stop` (`auto_spawn == false`) NEVER auto-restart.
#[tokio::test]
async fn t1_1_e_auto_spawn_false_never_restarts() {
    let dir = unique_temp_dir("t1", "nospwn");
    let rt = dir.join("rt");
    let _cleanup = RuntimeCleanup(rt.clone());
    let paths = RuntimePaths::from_root(rt.clone());

    let mock = start_mock_daemon(
        &paths,
        MockDaemonConfig {
            daemon_version: "0.0.1-stale".to_string(),
            daemon_pid: 999_995,
            hot_tabs: 0,
            frozen_tabs: 0,
            active_worker_leases: 0,
            active_web_server_leases: 0,
        },
    )
    .await;
    fs::write(&paths.daemon_version_path, "0.0.1-stale").unwrap();

    // `daemon status` must report mock status without restarting it.
    let status_out = tokio::task::spawn_blocking({
        let rt = rt.clone();
        move || run_cli(&rt, &["daemon", "status", "--json"])
    })
    .await
    .unwrap();
    assert!(status_out.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&status_out.stdout).unwrap();
    assert_eq!(
        parsed["data"]["payload"]["daemon_version"].as_str(),
        Some("0.0.1-stale")
    );
    assert_eq!(mock.shutdown_calls.load(Ordering::SeqCst), 0);
    assert!(!mock.stopped.load(Ordering::SeqCst));

    // `daemon stop` must shut down mock cleanly and NEVER respawn a new daemon.
    let stop_out = tokio::task::spawn_blocking({
        let rt = rt.clone();
        move || run_cli(&rt, &["daemon", "stop"])
    })
    .await
    .unwrap();
    assert!(stop_out.status.success());
    assert_eq!(mock.shutdown_calls.load(Ordering::SeqCst), 1);
    assert!(mock.stopped.load(Ordering::SeqCst));
    assert!(
        !paths.socket_path.exists(),
        "daemon stop must NOT respawn a new daemon"
    );

    mock.stop().await;
}

/// Case (f): Two concurrent `connect(paths, true)` callers hitting a stale idle daemon serialize
/// cleanly under `paths.lock_path` without deadlock or killing the newly spawned daemon.
#[tokio::test]
async fn t1_1_f_concurrent_callers_serialize_without_deadlock_or_double_restart() {
    let dir = unique_temp_dir("t1", "conc");
    let rt = dir.join("rt");
    let _cleanup = RuntimeCleanup(rt.clone());
    let paths = RuntimePaths::from_root(rt.clone());

    let mock = start_mock_daemon(
        &paths,
        MockDaemonConfig {
            daemon_version: "0.0.1-stale".to_string(),
            daemon_pid: 999_996,
            hot_tabs: 0,
            frozen_tabs: 0,
            active_worker_leases: 0,
            active_web_server_leases: 0,
        },
    )
    .await;
    fs::write(&paths.daemon_version_path, "0.0.1-stale").unwrap();

    let h1 = tokio::task::spawn_blocking({
        let rt = rt.clone();
        move || run_cli(&rt, &["auth", "list"])
    });
    let h2 = tokio::task::spawn_blocking({
        let rt = rt.clone();
        move || run_cli(&rt, &["auth", "list"])
    });

    let (r1, r2) = tokio::join!(h1, h2);
    let o1 = r1.unwrap();
    let o2 = r2.unwrap();
    assert!(
        o1.status.success(),
        "caller 1 failed: {}",
        String::from_utf8_lossy(&o1.stderr)
    );
    assert!(
        o2.status.success(),
        "caller 2 failed: {}",
        String::from_utf8_lossy(&o2.stderr)
    );

    // Exactly one caller restarted the stale mock.
    assert_eq!(mock.shutdown_calls.load(Ordering::SeqCst), 1);
    assert!(mock.stopped.load(Ordering::SeqCst));
    let combined_stderr = format!(
        "{}\n{}",
        String::from_utf8_lossy(&o1.stderr),
        String::from_utf8_lossy(&o2.stderr)
    );
    let notice_count = combined_stderr
        .matches("playright: restarted stale daemon 0.0.1-stale ->")
        .count();
    assert_eq!(
        notice_count, 1,
        "exactly one concurrent caller should perform the restart, got stderr:\n{combined_stderr}"
    );

    // Newly spawned real daemon must still be alive and responsive with current version.
    let status_out = tokio::task::spawn_blocking({
        let rt = rt.clone();
        move || run_cli(&rt, &["daemon", "status", "--json"])
    })
    .await
    .unwrap();
    assert!(status_out.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&status_out.stdout).unwrap();
    let new_pid = parsed["data"]["payload"]["daemon_pid"].as_u64().unwrap() as u32;
    assert_ne!(new_pid, 999_996);
    assert_eq!(
        parsed["data"]["payload"]["daemon_version"].as_str(),
        Some(env!("CARGO_PKG_VERSION"))
    );

    mock.stop().await;
}

/// `playright daemon start --listen` handles a stale idle daemon cleanly via the serialized
/// restart path and refuses cleanly when a stale daemon is busy.
#[tokio::test]
async fn t1_1_daemon_start_listen_restarts_stale_idle_and_refuses_stale_busy() {
    // 1. Stale idle daemon -> restarted cleanly with TCP listen enabled.
    {
        let dir = unique_temp_dir("t1", "lstni");
        let rt = dir.join("rt");
        let _cleanup = RuntimeCleanup(rt.clone());
        let paths = RuntimePaths::from_root(rt.clone());

        let mock = start_mock_daemon(
            &paths,
            MockDaemonConfig {
                daemon_version: "0.0.1-stale".to_string(),
                daemon_pid: 999_997,
                hot_tabs: 0,
                frozen_tabs: 0,
                active_worker_leases: 0,
                active_web_server_leases: 0,
            },
        )
        .await;
        fs::write(&paths.daemon_version_path, "0.0.1-stale").unwrap();

        let out = tokio::task::spawn_blocking({
            let rt = rt.clone();
            move || run_cli(&rt, &["daemon", "start", "--listen", "127.0.0.1:0"])
        })
        .await
        .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "daemon start --listen failed on stale idle daemon: {stderr}"
        );
        assert_eq!(mock.shutdown_calls.load(Ordering::SeqCst), 1);
        assert!(
            stderr.contains("playright: restarted stale daemon 0.0.1-stale ->"),
            "expected restart notice in stderr: {stderr:?}"
        );
        assert!(
            stderr.contains("remote TCP listening on tcp://127.0.0.1:"),
            "expected TCP listen confirmation in stderr: {stderr:?}"
        );
        mock.stop().await;
    }

    // 2. Stale busy daemon -> refused cleanly without stopping mock.
    {
        let dir = unique_temp_dir("t1", "lstnb");
        let rt = dir.join("rt");
        let _cleanup = RuntimeCleanup(rt.clone());
        let paths = RuntimePaths::from_root(rt.clone());

        let mock = start_mock_daemon(
            &paths,
            MockDaemonConfig {
                daemon_version: "0.0.1-stale".to_string(),
                daemon_pid: 999_998,
                hot_tabs: 1,
                frozen_tabs: 0,
                active_worker_leases: 0,
                active_web_server_leases: 0,
            },
        )
        .await;
        fs::write(&paths.daemon_version_path, "0.0.1-stale").unwrap();

        let out = tokio::task::spawn_blocking({
            let rt = rt.clone();
            move || run_cli(&rt, &["daemon", "start", "--listen", "127.0.0.1:0"])
        })
        .await
        .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success(),
            "daemon start --listen must refuse stale busy daemon"
        );
        assert_eq!(mock.shutdown_calls.load(Ordering::SeqCst), 0);
        assert!(
            stderr.contains("hot_tabs=1") && stderr.contains("playright daemon stop"),
            "expected busy refusal message: {stderr:?}"
        );
        mock.stop().await;
    }
}

#[cfg(target_os = "macos")]
#[test]
fn t1_2_diff_engines_json_redacts_all_secrets() {
    let base_url = start_http_server(|sock, req| {
        if req.path == "/secret-401" {
            let auth = req
                .headers
                .get("authorization")
                .cloned()
                .unwrap_or_default();
            let cookie = req.headers.get("cookie").cloned().unwrap_or_default();
            let body = format!(
                "{{\"error\":\"denied\",\"auth\":\"{auth}\",\"cookie\":\"{cookie}\",\"jwt\":\"JWT123\"}}"
            );
            respond_extra(
                sock,
                "401 Unauthorized",
                "application/json",
                "Set-Cookie: sid=COOKIE999; Path=/\r\n",
                &body,
            );
            return;
        }
        let html = r#"<!doctype html>
<html>
<head><title>Secret Diff</title></head>
<body>
  <h1>Diff Redaction Test</h1>
  <div id="status">loading</div>
  <script>
    document.cookie = 'sess=TOPSECRET; path=/';
    fetch('/secret-401?token=URLSECRET', {
      method: 'POST',
      credentials: 'include',
      headers: {
        'Authorization': 'Bearer JWT123',
        'Content-Type': 'text/plain'
      },
      body: 'password=POSTSECRET'
    }).then(r => {
      document.getElementById('status').textContent = 'done:' + r.status;
    });
  </script>
</body>
</html>"#;
        respond_extra(
            sock,
            "200 OK",
            "text/html",
            "Set-Cookie: sess=TOPSECRET; Path=/\r\n",
            html,
        );
    });

    let dir = unique_temp_dir("t1", "diff");
    let rt = dir.join("rt");
    let _cleanup = RuntimeCleanup(rt.clone());
    let target = format!("{base_url}/?token=URLSECRET");

    let start = Instant::now();
    let out = run_cli(
        &rt,
        &[
            "diff-engines",
            "--url",
            &target,
            "--timeout",
            "8000",
            "--json",
        ],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "diff-engines failed after {:?}: stdout={stdout} stderr={stderr}",
        start.elapsed()
    );

    let parsed: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("invalid JSON: {e}\nstdout={stdout}"));
    let payload = &parsed["data"]["payload"];
    let chrom_errors = payload["chromium_errors"]
        .as_array()
        .expect("chromium_errors array");
    assert!(
        chrom_errors
            .iter()
            .any(|e| e["type"] == "http_failure" && e["status"] == 401),
        "false-pass guard: expected at least one 401 http_failure in chromium_errors, got: {chrom_errors:?}"
    );

    for secret in [
        "TOPSECRET",
        "JWT123",
        "COOKIE999",
        "URLSECRET",
        "POSTSECRET",
    ] {
        assert!(
            !stdout.contains(secret),
            "EngineDiffCapsule JSON leaked secret '{secret}'!\n{stdout}"
        );
    }
    for forbidden_key in ["\"request_headers\"", "\"response_headers\"", "\"post_data\""] {
        assert!(
            !stdout.contains(forbidden_key),
            "EngineDiffCapsule JSON must omit {forbidden_key}!\n{stdout}"
        );
    }
    for err_list in [
        payload["chromium_errors"].as_array().unwrap(),
        payload["webkit_errors"].as_array().unwrap(),
    ] {
        for ev in err_list {
            if ev["type"] == "http_failure" {
                assert!(
                    ev["body_preview"].is_null(),
                    "http_failure.body_preview must be cleared in EngineDiffCapsule, got: {ev}"
                );
            }
        }
    }
}
