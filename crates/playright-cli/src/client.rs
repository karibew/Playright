use std::fs::OpenOptions;
use std::os::unix::io::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Command as StdCommand, Stdio};
use std::sync::Arc;
use std::time::Duration;

use playright_daemon::config::RuntimePaths;
use playright_protocol::framing::{
    read_frame, send_handshake, write_frame, WireFormat,
};
use playright_protocol::{Command, ErrorCode, ResponseStatus, RpcRequest, RpcResponse, PROTOCOL_VERSION};
use tokio::net::UnixStream;

pub async fn send_command_no_retry(
    paths: &RuntimePaths,
    session_id: &str,
    command: Command,
    auto_spawn: bool,
) -> anyhow::Result<RpcResponse> {
    let mut stream = connect(paths, auto_spawn).await?;
    send_handshake(&mut stream, WireFormat::MsgPack).await?;

    let req = RpcRequest {
        protocol_version: PROTOCOL_VERSION,
        request_id: 1,
        session_id: session_id.to_string(),
        client_pid: Some(std::process::id()),
        command,
    };
    write_frame(&mut stream, WireFormat::MsgPack, &req).await?;
    let resp: Option<RpcResponse> = read_frame(&mut stream, WireFormat::MsgPack).await?;
    resp.ok_or_else(|| anyhow::anyhow!("playrightd closed connection without response"))
}

fn is_idempotent_for_replay(cmd: &Command) -> bool {
    matches!(
        cmd,
        Command::Ping
            | Command::Status
            | Command::Snap(_)
            | Command::AuthList
            | Command::ListSessions
            | Command::GetConsole { clear: false, .. }
            | Command::GetNetwork { clear: false, .. }
            | Command::GetDownloads { .. }
            | Command::ContextGetCookies { .. }
            | Command::ContextStorageState
            | Command::LocatorQuery { .. }
            | Command::AssertPage { .. }
            | Command::AssertLocator { .. }
    )
}

pub async fn send_command(
    paths: &RuntimePaths,
    session_id: &str,
    command: Command,
    auto_spawn: bool,
) -> anyhow::Result<RpcResponse> {
    let first = send_command_no_retry(paths, session_id, command.clone(), auto_spawn).await;
    if auto_spawn {
        let should_restart = match &first {
            Ok(resp) => {
                resp.status == ResponseStatus::Error
                    && resp
                        .error
                        .as_ref()
                        .is_some_and(|e| e.code == ErrorCode::ProtocolVersionMismatch)
            }
            Err(err) => {
                err.to_string()
                    .contains("playrightd closed connection without response")
                    && is_idempotent_for_replay(&command)
            }
        };
        if should_restart {
            let already_upgraded = tokio::time::timeout(
                Duration::from_secs(1),
                send_command_no_retry(paths, "default", Command::Status, false),
            )
            .await
            .ok()
            .and_then(Result::ok)
            .and_then(|r| match r.data {
                Some(playright_protocol::ResponsePayload::Status(st)) => {
                    Some(st.daemon_version == env!("CARGO_PKG_VERSION"))
                }
                _ => None,
            })
            .unwrap_or(false);
            if !already_upgraded {
                let _ = crate::stop_daemon_cleanly(paths).await;
            }
            return send_command_no_retry(paths, session_id, command, true).await;
        }
    }
    first
}

pub async fn connect(paths: &RuntimePaths, auto_spawn: bool) -> anyhow::Result<UnixStream> {
    if let Ok(stream) = UnixStream::connect(&paths.socket_path).await {
        return Ok(stream);
    }
    if !auto_spawn {
        anyhow::bail!(
            "playrightd is not running (no socket at {})",
            paths.socket_path.display()
        );
    }

    paths.ensure_dirs()?;

    // Acquire exclusive flock so 10 concurrent cold starts boot only ONE daemon.
    let lock_file = Arc::new(
        OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&paths.lock_path)?,
    );

    let lock_clone = Arc::clone(&lock_file);
    tokio::task::spawn_blocking(move || unsafe {
        if libc::flock(lock_clone.as_raw_fd(), libc::LOCK_EX) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    })
    .await??;

    // Re-check inside lock in case a sibling just booted playrightd.
    if let Ok(stream) = UnixStream::connect(&paths.socket_path).await {
        return Ok(stream);
    }

    if paths.socket_path.exists() {
        let _ = std::fs::remove_file(&paths.socket_path);
    }

    // Still under the lock: concurrent cold starts install the browser once.
    let install_paths = paths.clone();
    tokio::task::spawn_blocking(move || {
        crate::setup_cmd::ensure_headless_shell_before_daemon_start(&install_paths)
    })
    .await?;

    spawn_detached_daemon(paths)?;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut delay = 10u64;
    while tokio::time::Instant::now() < deadline {
        if let Ok(stream) = UnixStream::connect(&paths.socket_path).await {
            drop(lock_file);
            return Ok(stream);
        }
        tokio::time::sleep(Duration::from_millis(delay)).await;
        delay = (delay * 2).min(50);
    }

    drop(lock_file);
    anyhow::bail!(
        "timed out waiting for playrightd to bind {} (check {})",
        paths.socket_path.display(),
        paths.log_path.display()
    )
}

fn spawn_detached_daemon(paths: &RuntimePaths) -> anyhow::Result<()> {
    let exe = std::env::current_exe()?;
    let log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&paths.log_path)?;
    let log_err = log_file.try_clone()?;

    let mut cmd = StdCommand::new(exe);
    cmd.args(["daemon", "run", "--detached"])
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err));

    let max_fd = unsafe {
        let mut rlim: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut rlim) == 0 && rlim.rlim_cur > 0 {
            rlim.rlim_cur.clamp(256, 4096) as libc::c_int
        } else {
            1024
        }
    };

    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            for fd in 3..max_fd {
                let _ = libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
            Ok(())
        });
    }

    cmd.spawn()?;
    Ok(())
}
