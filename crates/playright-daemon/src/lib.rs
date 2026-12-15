pub mod auth;
pub mod budget;
pub mod config;
pub mod reaper;
pub mod recorder;
pub mod retention;
pub mod rpc;
pub mod session;
pub mod settle;
pub mod top;
pub mod video;
pub mod web_server;

use std::sync::Arc;

use tokio::net::UnixListener;
use tracing::{error, info};

use crate::config::{PlayRightConfig, RuntimePaths};
use crate::rpc::handle_connection;
use crate::session::{sweeper_loop, DaemonState};

pub async fn run_daemon() -> anyhow::Result<()> {
    #[cfg(unix)]
    unsafe {
        // Ensure sockets, vaults, hibernated states, and frame caches are owner-only (0600/0700).
        // Web servers get the previous mask back: it is the user's.
        web_server::set_spawn_umask(libc::umask(0o077) as u32);
    }

    let paths = RuntimePaths::resolve()?;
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

    web_server::recovery::reap(&paths.runtime_dir.join("web-servers"))?;
    // Bind this private runner endpoint before advertising the daemon as ready.
    let top_socket = paths.runtime_dir.join(top::SOCKET);
    if top_socket.exists() {
        std::fs::remove_file(&top_socket)?;
    }
    let top_listener = UnixListener::bind(&top_socket)?;
    let worker_socket = paths.runtime_dir.join(budget::SOCKET);
    if worker_socket.exists() {
        std::fs::remove_file(&worker_socket)?;
    }
    let worker_listener = UnixListener::bind(&worker_socket)?;
    let web_socket = paths.runtime_dir.join(web_server::SOCKET);
    if web_socket.exists() {
        std::fs::remove_file(&web_socket)?;
    }
    let web_listener = UnixListener::bind(&web_socket)?;
    let listener = UnixListener::bind(&paths.socket_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&top_socket, std::fs::Permissions::from_mode(0o600))?;
        std::fs::set_permissions(&worker_socket, std::fs::Permissions::from_mode(0o600))?;
        std::fs::set_permissions(&web_socket, std::fs::Permissions::from_mode(0o600))?;
        let _ = std::fs::set_permissions(&paths.socket_path, std::fs::Permissions::from_mode(0o600));
    }

    std::fs::write(&paths.pid_path, std::process::id().to_string())?;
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
            _ = state.shutdown_notify.notified() => {
                break;
            }
        }
    }

    state.shutdown().await;
    Ok(())
}
