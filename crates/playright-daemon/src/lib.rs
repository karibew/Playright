pub mod auth;
pub mod config;
pub mod recorder;
pub mod retention;
pub mod rpc;
pub mod session;
pub mod settle;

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
        libc::umask(0o077);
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

    let listener = UnixListener::bind(&paths.socket_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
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
