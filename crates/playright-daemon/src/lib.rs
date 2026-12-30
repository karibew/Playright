pub mod auth;
pub mod budget;
pub mod config;
pub mod flight_recorder;
pub mod reaper;
pub mod recorder;
pub mod redact;
pub mod remote;
pub mod retention;
pub mod rpc;
pub mod session;
pub mod settle;
pub mod top;
pub mod video;
pub mod web_server;

use std::sync::Arc;

use tokio::net::{TcpListener, UnixListener};
use tokio::sync::Semaphore;
use tracing::{error, info, warn};

use crate::config::{PlayRightConfig, RuntimePaths};
use crate::rpc::{handle_connection, handle_tcp_connection};
use crate::session::{sweeper_loop, DaemonState};

#[derive(Debug, Clone, Default)]
pub struct DaemonRunOptions {
    pub listen: Option<String>,
    pub allow_remote_bind: bool,
    pub detached: bool,
}

pub async fn run_daemon() -> anyhow::Result<()> {
    run_daemon_with_options(DaemonRunOptions::default()).await
}

pub async fn run_daemon_with_options(opts: DaemonRunOptions) -> anyhow::Result<()> {
    let paths = RuntimePaths::resolve()?;
    run_daemon_with_paths(paths, opts).await
}

async fn run_daemon_with_paths(
    paths: RuntimePaths,
    opts: DaemonRunOptions,
) -> anyhow::Result<()> {
    #[cfg(unix)]
    unsafe {
        // Ensure sockets, vaults, hibernated states, and frame caches are owner-only (0600/0700).
        // Web servers get the previous mask back: it is the user's.
        web_server::set_spawn_umask(libc::umask(0o077) as u32);
    }

    // Validate TCP listen options before taking locks or modifying runtime files.
    let remote_listen =
        remote::resolve_listen_config_from_env(opts.listen.as_deref(), opts.allow_remote_bind)?;

    paths.ensure_dirs()?;
    let config = PlayRightConfig::load(&paths);

    // Prevent a second manual `playright daemon start` from unlinking a live daemon socket.
    // Separate from `paths.lock_path` (which CLI clients hold only during cold-start handoff).
    #[cfg(unix)]
    let _instance_lock = {
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::io::AsRawFd;
        let instance_lock_path = paths.runtime_dir.join("daemon-instance.lock");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .open(&instance_lock_path)?;
        let mut attempts = 0u8;
        loop {
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                break;
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::WouldBlock
                || err.raw_os_error() == Some(libc::EWOULDBLOCK)
            {
                // `retention::sweep` probes liveness with a microsecond try_lock()+drop.
                // Retry briefly before concluding another daemon holds the lock.
                if attempts < 10 {
                    attempts += 1;
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    continue;
                }
                anyhow::bail!("playrightd is already running on {}", paths.socket_path.display());
            }
            return Err(err.into());
        }
        file
    };

    retention::init_downloads(&paths)?;
    if paths.socket_path.exists() {
        let _ = std::fs::remove_file(&paths.socket_path);
    }

    struct StartupCleanupGuard {
        files: Vec<std::path::PathBuf>,
        remote_dir: Option<(std::path::PathBuf, bool)>,
        armed: bool,
    }
    impl StartupCleanupGuard {
        fn new() -> Self {
            Self {
                files: Vec::new(),
                remote_dir: None,
                armed: true,
            }
        }
        fn track_file(&mut self, path: std::path::PathBuf) {
            self.files.push(path);
        }
        fn track_remote(&mut self, runtime_dir: std::path::PathBuf, generated_token: bool) {
            self.remote_dir = Some((runtime_dir, generated_token));
        }
        fn disarm(&mut self) {
            self.armed = false;
        }
    }
    impl Drop for StartupCleanupGuard {
        fn drop(&mut self) {
            if !self.armed {
                return;
            }
            for path in self.files.iter().rev() {
                let _ = std::fs::remove_file(path);
            }
            if let Some((ref dir, gen_tok)) = self.remote_dir {
                remote::cleanup_remote_files(dir, gen_tok);
            }
        }
    }
    let mut startup_cleanup = StartupCleanupGuard::new();

    web_server::recovery::reap(&paths.runtime_dir.join("web-servers"))?;
    // Bind private runner endpoints and optional remote TCP listener BEFORE advertising the
    // daemon as ready via `daemon.version` + `playrightd.sock`.
    let top_socket = paths.runtime_dir.join(top::SOCKET);
    if top_socket.exists() {
        std::fs::remove_file(&top_socket)?;
    }
    let top_listener = UnixListener::bind(&top_socket)?;
    startup_cleanup.track_file(top_socket.clone());

    let worker_socket = paths.runtime_dir.join(budget::SOCKET);
    if worker_socket.exists() {
        std::fs::remove_file(&worker_socket)?;
    }
    let worker_listener = UnixListener::bind(&worker_socket)?;
    startup_cleanup.track_file(worker_socket.clone());

    let web_socket = paths.runtime_dir.join(web_server::SOCKET);
    if web_socket.exists() {
        std::fs::remove_file(&web_socket)?;
    }
    let web_listener = UnixListener::bind(&web_socket)?;
    startup_cleanup.track_file(web_socket.clone());

    let mut tcp_listener: Option<TcpListener> = None;
    let mut tcp_token: Option<Arc<String>> = None;
    let mut tcp_conn_sem: Option<Arc<Semaphore>> = None;
    let mut generated_token = false;

    if let Some(rcfg) = remote_listen {
        // Bind TCP listener BEFORE writing token/addr files, `daemon.version`, or `playrightd.sock`
        // so TCP bind failures leave zero stale files and never open a premature UDS window.
        let bound = TcpListener::bind(rcfg.addr).await?;
        let actual_addr = bound.local_addr()?;
        let (token, was_generated, token_path) =
            remote::resolve_or_create_bearer_token(&paths.runtime_dir)?;
        startup_cleanup.track_remote(paths.runtime_dir.clone(), was_generated);
        remote::write_addr_file(&paths.runtime_dir, actual_addr)?;
        if !opts.detached {
            eprintln!("[playrightd] remote TCP listening on tcp://{actual_addr}");
            if let (true, Some(tp)) = (was_generated, token_path.as_ref()) {
                eprintln!(
                    "[playrightd] remote bearer token (0600 saved to {}): {token}",
                    tp.display()
                );
            }
        }
        info!(
            "playrightd remote TCP listening on tcp://{actual_addr} (auth=bearer, max_conns={})",
            remote::MAX_TCP_CONNECTIONS
        );
        tcp_listener = Some(bound);
        tcp_token = Some(Arc::new(token));
        tcp_conn_sem = Some(Arc::new(Semaphore::new(remote::MAX_TCP_CONNECTIONS)));
        generated_token = was_generated;
    }

    write_daemon_version_marker(&paths)?;
    startup_cleanup.track_file(paths.daemon_version_path.clone());
    std::fs::write(&paths.pid_path, std::process::id().to_string())?;
    startup_cleanup.track_file(paths.pid_path.clone());
    let listener = UnixListener::bind(&paths.socket_path)?;
    startup_cleanup.track_file(paths.socket_path.clone());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&top_socket, std::fs::Permissions::from_mode(0o600))?;
        std::fs::set_permissions(&worker_socket, std::fs::Permissions::from_mode(0o600))?;
        std::fs::set_permissions(&web_socket, std::fs::Permissions::from_mode(0o600))?;
        std::fs::set_permissions(&paths.socket_path, std::fs::Permissions::from_mode(0o600))?;
    }

    // All startup bindings and files succeeded; normal shutdown handles cleanup from here on.
    startup_cleanup.disarm();

    let runtime_dir_for_cleanup = paths.runtime_dir.clone();
    let has_tcp = tcp_listener.is_some();

    info!(
        "playrightd listening on {} (pid={})",
        paths.socket_path.display(),
        std::process::id()
    );

    let state = Arc::new(DaemonState::new(paths, config));
    let sweeper_state = Arc::clone(&state);
    tokio::spawn(async move {
        sweeper_loop(sweeper_state).await;
    });

    let signal_state = Arc::clone(&state);
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            let mut sigterm = signal(SignalKind::terminate()).expect("SIGTERM handler");
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = sigterm.recv() => {}
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
        info!("Received termination signal; shutting down playrightd");
        signal_state.shutdown().await;
    });

    loop {
        let shutdown_notified = state.shutdown_notify.notified();
        tokio::pin!(shutdown_notified);
        shutdown_notified.as_mut().enable();
        if state
            .shutdown_requested
            .load(std::sync::atomic::Ordering::Acquire)
        {
            break;
        }
        tokio::select! {
            top = top_listener.accept() => {
                match top {
                    Ok((stream, _)) => {
                        tokio::spawn(top::serve(stream, Arc::clone(&state)));
                    }
                    Err(e) => {
                        error!("monitor accept error: {e}");
                        break;
                    }
                }
            }
            worker = worker_listener.accept() => {
                match worker {
                    Ok((stream, _)) => {
                        tokio::spawn(budget::serve(stream, Arc::clone(&state)));
                    }
                    Err(e) => {
                        error!("worker budget accept error: {e}");
                        break;
                    }
                }
            }
            web = web_listener.accept() => {
                match web {
                    Ok((stream, _)) => {
                        tokio::spawn(web_server::serve(stream, Arc::clone(&state)));
                    }
                    Err(e) => {
                        error!("webServer accept error: {e}");
                        break;
                    }
                }
            }
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((stream, _)) => {
                        let st = Arc::clone(&state);
                        tokio::spawn(async move {
                            handle_connection(stream, st).await;
                        });
                    }
                    Err(e) => {
                        error!("accept error: {e}");
                        break;
                    }
                }
            }
            tcp_accept = async {
                match tcp_listener.as_ref() {
                    Some(l) => l.accept().await,
                    None => std::future::pending().await,
                }
            } => {
                match tcp_accept {
                    Ok((stream, _peer_addr)) => {
                        if let (Some(tok), Some(sem)) = (tcp_token.as_ref(), tcp_conn_sem.as_ref()) {
                            match Arc::clone(sem).try_acquire_owned() {
                                Ok(permit) => {
                                    let st = Arc::clone(&state);
                                    let tok = Arc::clone(tok);
                                    let readonly_lifecycle = st.config.daemon.tcp_readonly_lifecycle;
                                    tokio::spawn(async move {
                                        let _permit = permit;
                                        handle_tcp_connection(stream, st, tok, readonly_lifecycle).await;
                                    });
                                }
                                Err(_) => {
                                    warn!(
                                        "remote TCP connection cap ({}) reached; dropping incoming connection",
                                        remote::MAX_TCP_CONNECTIONS
                                    );
                                    drop(stream);
                                }
                            }
                        }
                    }
                    Err(e) => {
                        error!("remote TCP accept error: {e}");
                    }
                }
            }
            _ = shutdown_notified => {
                break;
            }
        }
    }

    state.shutdown().await;
    if has_tcp {
        remote::cleanup_remote_files(&runtime_dir_for_cleanup, generated_token);
    }
    Ok(())
}

/// Atomically writes `<runtime_dir>/daemon.version` (`0o600`, `O_NOFOLLOW`, temp file + rename)
/// inside the `0o700` runtime directory after acquiring `daemon-instance.lock` and before binding
/// `playrightd.sock`.
fn write_daemon_version_marker(paths: &RuntimePaths) -> anyhow::Result<()> {
    let version = env!("CARGO_PKG_VERSION");
    let tmp_path = paths
        .runtime_dir
        .join(format!("daemon.version.tmp.{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp_path);

    let write_res = (|| -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let mut file = opts.open(&tmp_path)?;
        use std::io::Write;
        file.write_all(version.as_bytes())?;
        file.flush()?;
        drop(file);
        std::fs::rename(&tmp_path, &paths.daemon_version_path)?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    write_res?;
    Ok(())
}

#[cfg(test)]
mod startup_tests {
    use super::*;

    #[tokio::test]
    async fn tcp_bind_failure_leaves_no_stale_version_pid_or_uds_socket() {
        let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let occupied_addr = occupied.local_addr().unwrap();

        let dir = std::env::temp_dir().join(format!(
            "pr-daemon-s4-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let rt = dir.join("rt");
        let paths = RuntimePaths::from_root(rt.clone());

        let err = run_daemon_with_paths(
            paths.clone(),
            DaemonRunOptions {
                listen: Some(occupied_addr.to_string()),
                allow_remote_bind: false,
                detached: true,
            },
        )
        .await;
        assert!(err.is_err(), "expected EADDRINUSE failure");
        assert!(
            !paths.daemon_version_path.exists(),
            "daemon.version must not remain after TCP bind failure"
        );
        assert!(
            !paths.socket_path.exists(),
            "playrightd.sock must not remain after TCP bind failure"
        );
        assert!(
            !paths.pid_path.exists(),
            "playrightd.pid must not remain after TCP bind failure"
        );
        assert!(
            !rt.join(top::SOCKET).exists(),
            "top socket must be cleaned up on startup error"
        );

        drop(occupied);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
