pub mod auth;
pub mod config;
pub mod recorder;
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
    let paths = RuntimePaths::resolve()?;
    paths.ensure_dirs()?;
    let config = PlayRightConfig::load(&paths);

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
