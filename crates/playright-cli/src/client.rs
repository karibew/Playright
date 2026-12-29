use std::fs::OpenOptions;
use std::io::Read;
use std::net::Ipv6Addr;
use std::os::unix::io::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::pin::Pin;
use std::process::{Command as StdCommand, Stdio};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use playright_daemon::config::RuntimePaths;
use playright_daemon::remote::REMOTE_TOKEN_FILE;
use playright_protocol::framing::{
    read_frame, send_handshake, write_frame, write_frame_with_buf, AuthHandshake,
    AuthHandshakeResponse, FrameReader, WireFormat,
};
use playright_protocol::{
    Command, ErrorCode, ResponseStatus, RpcRequest, RpcResponse, PROTOCOL_VERSION,
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpStream, UnixStream};

pub const DEFAULT_REMOTE_PORT: u16 = 9444;
const REMOTE_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_DAEMON_VERSION_MARKER_BYTES: usize = 64;
const MAX_DISPLAY_VERSION_CHARS: usize = 64;
const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Reads `<runtime_dir>/daemon.version` without following symlinks (`O_NOFOLLOW`), requiring a
/// regular file owned by the current effective UID and at most 64 bytes of control-free UTF-8.
/// Any missing, symlinked, wrong-owner, oversized, or malformed marker returns `None` so the
/// caller falls back safely to `Command::Status`.
pub(crate) fn read_daemon_version_marker(path: &Path) -> Option<String> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_DAEMON_VERSION_MARKER_BYTES as u64 {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.uid() != unsafe { libc::geteuid() } {
            return None;
        }
    }
    let mut buf = Vec::with_capacity(MAX_DAEMON_VERSION_MARKER_BYTES + 1);
    file.take((MAX_DAEMON_VERSION_MARKER_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > MAX_DAEMON_VERSION_MARKER_BYTES {
        return None;
    }
    let text = std::str::from_utf8(&buf).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control()) {
        return None;
    }
    Some(trimmed.to_string())
}

/// Strips ANSI escape sequences (CSI/OSC/standalone ESC) and all control characters from an
/// untrusted version string returned by a daemon, clamping to at most 64 chars.
pub(crate) fn sanitize_version_for_display(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_DISPLAY_VERSION_CHARS));
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    // CSI: parameter/intermediate bytes 0x20..=0x3F followed by final byte 0x40..=0x7E.
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    // OSC: terminated by BEL (\x07) or ST (\x1b\\).
                    while let Some(next) = chars.next() {
                        if next == '\x07' {
                            break;
                        }
                        if next == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(next) if ('@'..='_').contains(&next) => {
                    chars.next();
                }
                _ => {}
            }
            continue;
        }
        if c.is_control() {
            continue;
        }
        if out.chars().count() >= MAX_DISPLAY_VERSION_CHARS {
            break;
        }
        out.push(c);
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        "unknown".to_string()
    } else {
        trimmed.to_string()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteEndpoint {
    pub host: String,
    pub port: u16,
}

impl RemoteEndpoint {
    pub fn display_url(&self) -> String {
        if self.host.contains(':') {
            format!("tcp://[{}]:{}", self.host, self.port)
        } else {
            format!("tcp://{}:{}", self.host, self.port)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteConfig {
    pub endpoint: RemoteEndpoint,
    pub token: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshDestination {
    pub destination: String,
    pub port: Option<u16>,
}

pub enum ClientStream {
    Unix(UnixStream),
    Tcp(TcpStream),
}

impl AsyncRead for ClientStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Unix(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tcp(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for ClientStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Unix(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tcp(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Unix(s) => Pin::new(s).poll_flush(cx),
            Self::Tcp(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Unix(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tcp(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

/// Parses a `tcp://<host>:<port>` (or `tcp://[<ipv6>]:<port>`) remote daemon endpoint URL.
pub fn parse_remote_endpoint(raw: &str) -> anyhow::Result<RemoteEndpoint> {
    let trimmed = raw.trim();
    let Some(rest) = trimmed.strip_prefix("tcp://") else {
        anyhow::bail!(
            "invalid remote URL '{trimmed}': expected tcp://<host>:<port> (e.g. tcp://127.0.0.1:9444)"
        );
    };
    if rest.is_empty()
        || rest.contains('/')
        || rest.contains('?')
        || rest.contains('#')
        || rest.contains('@')
        || rest.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        anyhow::bail!(
            "invalid remote URL '{trimmed}': expected tcp://<host>:<port> with no path, query, or userinfo"
        );
    }

    let (host, port_str) = if let Some(ipv6_rest) = rest.strip_prefix('[') {
        let Some((addr, after)) = ipv6_rest.split_once("]:") else {
            anyhow::bail!("invalid IPv6 remote URL '{trimmed}': expected tcp://[<ipv6>]:<port>");
        };
        if addr.parse::<Ipv6Addr>().is_err() {
            anyhow::bail!("invalid IPv6 address '{addr}' in remote URL '{trimmed}'");
        }
        (addr.to_string(), after)
    } else {
        let Some((h, p)) = rest.rsplit_once(':') else {
            anyhow::bail!("invalid remote URL '{trimmed}': missing :<port>");
        };
        if h.is_empty() || h.contains(':') {
            anyhow::bail!(
                "invalid host in remote URL '{trimmed}' (wrap IPv6 addresses in brackets, e.g. tcp://[::1]:9444)"
            );
        }
        (h.to_string(), p)
    };

    let port: u16 = port_str
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid port '{port_str}' in remote URL '{trimmed}'"))?;
    if port == 0 {
        anyhow::bail!("invalid port 0 in remote URL '{trimmed}': port must be 1..=65535");
    }

    Ok(RemoteEndpoint { host, port })
}

/// Validates an SSH destination (`ssh://user@host[:port]` or `user@host[:port]`) for
/// `playright daemon connect`, strictly rejecting `-`-prefixed destinations, whitespace,
/// control characters, paths, and shell metacharacters.
pub fn parse_ssh_destination(raw: &str) -> anyhow::Result<SshDestination> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        anyhow::bail!("SSH destination cannot be empty");
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        anyhow::bail!("invalid SSH destination '{trimmed}': whitespace and control characters are not allowed");
    }

    let authority = if let Some(rest) = trimmed.strip_prefix("ssh://") {
        rest
    } else if trimmed.contains("://") {
        anyhow::bail!(
            "invalid SSH destination '{trimmed}': only ssh:// scheme is supported (e.g. ssh://user@host)"
        );
    } else {
        trimmed
    };

    if authority.is_empty()
        || authority.contains('/')
        || authority.contains('?')
        || authority.contains('#')
    {
        anyhow::bail!(
            "invalid SSH destination '{trimmed}': expected ssh://[user@]host[:port]"
        );
    }

    let (user, host_port) = if let Some((u, hp)) = authority.split_once('@') {
        if u.is_empty() || u.starts_with('-') || hp.contains('@') {
            anyhow::bail!("invalid SSH username in '{trimmed}'");
        }
        if !u
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | '+'))
        {
            anyhow::bail!("invalid characters in SSH username '{u}'");
        }
        (Some(u), hp)
    } else {
        (None, authority)
    };

    let (host, port) = if let Some(ipv6_rest) = host_port.strip_prefix('[') {
        if let Some((addr, after)) = ipv6_rest.split_once(']') {
            if addr.parse::<Ipv6Addr>().is_err() {
                anyhow::bail!("invalid IPv6 host '{addr}' in SSH destination '{trimmed}'");
            }
            let parsed_port = if after.is_empty() {
                None
            } else if let Some(p_str) = after.strip_prefix(':') {
                let p: u16 = p_str
                    .parse()
                    .map_err(|_| anyhow::anyhow!("invalid SSH port '{p_str}' in '{trimmed}'"))?;
                if p == 0 {
                    anyhow::bail!("invalid SSH port 0 in '{trimmed}'");
                }
                Some(p)
            } else {
                anyhow::bail!("invalid SSH destination '{trimmed}'");
            };
            (addr.to_string(), parsed_port)
        } else {
            anyhow::bail!("unclosed IPv6 bracket in SSH destination '{trimmed}'");
        }
    } else if let Some((h, p_str)) = host_port.rsplit_once(':') {
        let p: u16 = p_str
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid SSH port '{p_str}' in '{trimmed}'"))?;
        if p == 0 {
            anyhow::bail!("invalid SSH port 0 in '{trimmed}'");
        }
        (h.to_string(), Some(p))
    } else {
        (host_port.to_string(), None)
    };

    if host.is_empty() {
        anyhow::bail!("missing SSH host in '{trimmed}'");
    }
    if host.starts_with('-') {
        anyhow::bail!(
            "invalid SSH host '{host}': destinations starting with '-' are not allowed"
        );
    }
    if !host
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':'))
    {
        anyhow::bail!("invalid characters in SSH host '{host}'");
    }

    let destination = match user {
        Some(u) => format!("{u}@{host}"),
        None => host,
    };
    if destination.starts_with('-') {
        anyhow::bail!("invalid SSH destination '{destination}'");
    }

    Ok(SshDestination { destination, port })
}

/// Returns true if `PLAYRIGHT_REMOTE` is configured in the environment.
pub fn is_remote_configured() -> bool {
    std::env::var("PLAYRIGHT_REMOTE")
        .ok()
        .is_some_and(|v| !v.trim().is_empty())
}

/// Reads a bearer token from a file path, trimming surrounding whitespace.
pub fn read_token_file(path: &std::path::Path) -> anyhow::Result<String> {
    let raw = std::fs::read_to_string(path).map_err(|e| {
        anyhow::anyhow!(
            "failed to read remote token file {}: {e}",
            path.display()
        )
    })?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        anyhow::bail!("remote token file {} is empty", path.display());
    }
    Ok(trimmed.to_string())
}

/// Resolves remote daemon endpoint and bearer token if `PLAYRIGHT_REMOTE` is set.
pub fn resolve_remote_config(paths: &RuntimePaths) -> anyhow::Result<Option<RemoteConfig>> {
    let Ok(raw_remote) = std::env::var("PLAYRIGHT_REMOTE") else {
        return Ok(None);
    };
    let trimmed_remote = raw_remote.trim();
    if trimmed_remote.is_empty() {
        return Ok(None);
    }

    let endpoint = parse_remote_endpoint(trimmed_remote)?;

    let token = if let Ok(token_file) = std::env::var("PLAYRIGHT_REMOTE_TOKEN_FILE") {
        let tf = token_file.trim();
        if !tf.is_empty() {
            read_token_file(std::path::Path::new(tf))?
        } else {
            resolve_env_or_runtime_token(paths)?
        }
    } else {
        resolve_env_or_runtime_token(paths)?
    };

    Ok(Some(RemoteConfig { endpoint, token }))
}

fn resolve_env_or_runtime_token(paths: &RuntimePaths) -> anyhow::Result<String> {
    if let Ok(env_token) = std::env::var("PLAYRIGHT_REMOTE_TOKEN") {
        let trimmed = env_token.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
        anyhow::bail!(
            "PLAYRIGHT_REMOTE_TOKEN is empty; provide a valid bearer token or pass --remote-token-file <path>"
        );
    }
    let default_token_file = paths.runtime_dir.join(REMOTE_TOKEN_FILE);
    if default_token_file.is_file() {
        return read_token_file(&default_token_file);
    }
    anyhow::bail!(
        "remote daemon requires a bearer token: set PLAYRIGHT_REMOTE_TOKEN or pass --remote-token-file <path>"
    )
}

/// Reusable RPC client that keeps a single `ClientStream` + `FrameReader` + write buffer
/// open across sequential daemon commands, reconnecting transparently on disconnect.
pub struct PersistentClient {
    paths: RuntimePaths,
    stream: Option<ClientStream>,
    reader: FrameReader,
    write_buf: Vec<u8>,
    next_request_id: u64,
}

impl PersistentClient {
    pub fn new(paths: RuntimePaths) -> Self {
        Self {
            paths,
            stream: None,
            reader: FrameReader::new(),
            write_buf: Vec::with_capacity(512),
            next_request_id: 1,
        }
    }

    pub async fn send(
        &mut self,
        session_id: &str,
        command: Command,
        auto_spawn: bool,
    ) -> anyhow::Result<RpcResponse> {
        let remote = is_remote_configured();
        let was_reused = self.stream.is_some();
        let first = self.send_once(session_id, &command, auto_spawn).await;
        match first {
            Ok(resp) => {
                // ProtocolVersionMismatch means the daemon rejected the request BEFORE executing it,
                // so restarting an older local daemon and re-sending is safe for all commands.
                if auto_spawn
                    && !remote
                    && resp.status == ResponseStatus::Error
                    && resp
                        .error
                        .as_ref()
                        .is_some_and(|e| e.code == ErrorCode::ProtocolVersionMismatch)
                {
                    self.stream = None;
                    return send_command(&self.paths, session_id, command, true).await;
                }
                Ok(resp)
            }
            Err(SendOnceError::Connect(err)) => {
                // Failed before writing any bytes to the socket.
                self.stream = None;
                Err(err)
            }
            Err(SendOnceError::Transport(err)) => {
                self.stream = None;
                if is_idempotent_for_replay(&command) {
                    if was_reused {
                        if let Ok(resp) = self.send_once(session_id, &command, auto_spawn).await {
                            return Ok(resp);
                        }
                        self.stream = None;
                    }
                    if auto_spawn && !remote {
                        return send_command(&self.paths, session_id, command, true).await;
                    }
                }
                Err(err)
            }
        }
    }

    async fn send_once(
        &mut self,
        session_id: &str,
        command: &Command,
        auto_spawn: bool,
    ) -> Result<RpcResponse, SendOnceError> {
        if self.stream.is_none() {
            let remote = is_remote_configured();
            let s = connect(&self.paths, auto_spawn && !remote)
                .await
                .map_err(SendOnceError::Connect)?;
            self.stream = Some(s);
        }
        let req_id = self.next_request_id;
        self.next_request_id = self.next_request_id.wrapping_add(1).max(1);
        let req = RpcRequest {
            protocol_version: PROTOCOL_VERSION,
            request_id: req_id,
            session_id: session_id.to_string(),
            client_pid: Some(std::process::id()),
            command: command.clone(),
        };
        let stream = self.stream.as_mut().expect("connected client stream");
        write_frame_with_buf(stream, WireFormat::MsgPack, &req, &mut self.write_buf)
            .await
            .map_err(|e| SendOnceError::Transport(e.into()))?;
        let resp: Option<RpcResponse> = self
            .reader
            .read_frame(stream, WireFormat::MsgPack)
            .await
            .map_err(|e| SendOnceError::Transport(e.into()))?;
        resp.ok_or_else(|| {
            SendOnceError::Transport(anyhow::anyhow!(
                "playrightd closed connection without response"
            ))
        })
    }
}

enum SendOnceError {
    Connect(anyhow::Error),
    Transport(anyhow::Error),
}

/// Sends a single RPC directly to the local daemon UDS without checking `PLAYRIGHT_REMOTE`,
/// spawning, or acquiring `paths.lock_path`. Used by `stop_daemon_under_lock`.
pub async fn send_local_uds_command_direct(
    paths: &RuntimePaths,
    session_id: &str,
    command: Command,
) -> anyhow::Result<RpcResponse> {
    let stream = UnixStream::connect(&paths.socket_path).await?;
    let mut client = ClientStream::Unix(stream);
    send_handshake(&mut client, WireFormat::MsgPack).await?;
    let req = RpcRequest {
        protocol_version: PROTOCOL_VERSION,
        request_id: 1,
        session_id: session_id.to_string(),
        client_pid: Some(std::process::id()),
        command,
    };
    write_frame(&mut client, WireFormat::MsgPack, &req).await?;
    let resp: Option<RpcResponse> = read_frame(&mut client, WireFormat::MsgPack).await?;
    resp.ok_or_else(|| anyhow::anyhow!("playrightd closed connection without response"))
}

pub async fn send_command_no_retry(
    paths: &RuntimePaths,
    session_id: &str,
    command: Command,
    auto_spawn: bool,
) -> anyhow::Result<RpcResponse> {
    let mut stream = connect(paths, auto_spawn).await?;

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
            | Command::ContextStorageState { .. }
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
    let remote = is_remote_configured();
    let first = send_command_no_retry(paths, session_id, command.clone(), auto_spawn && !remote).await;
    if auto_spawn && !remote {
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

async fn connect_remote(remote: &RemoteConfig) -> anyhow::Result<ClientStream> {
    let url = remote.endpoint.display_url();
    let stream = tokio::time::timeout(
        REMOTE_CONNECT_TIMEOUT,
        TcpStream::connect((remote.endpoint.host.as_str(), remote.endpoint.port)),
    )
    .await
    .map_err(|_| anyhow::anyhow!("timed out connecting to remote playrightd at {url}"))?
    .map_err(|e| anyhow::anyhow!("failed to connect to remote playrightd at {url}: {e}"))?;

    let _ = stream.set_nodelay(true);
    let mut client = ClientStream::Tcp(stream);
    send_handshake(&mut client, WireFormat::MsgPack)
        .await
        .map_err(|e| anyhow::anyhow!("remote playrightd handshake failed ({url}): {e}"))?;

    let auth = AuthHandshake {
        token: remote.token.clone(),
    };
    write_frame(&mut client, WireFormat::MsgPack, &auth)
        .await
        .map_err(|e| anyhow::anyhow!("failed to send auth handshake to {url}: {e}"))?;

    let reply: Option<AuthHandshakeResponse> = tokio::time::timeout(
        REMOTE_CONNECT_TIMEOUT,
        read_frame(&mut client, WireFormat::MsgPack),
    )
    .await
    .map_err(|_| anyhow::anyhow!("timed out waiting for auth response from remote playrightd at {url}"))?
    .map_err(|e| anyhow::anyhow!("invalid auth response from remote playrightd at {url}: {e}"))?;

    match reply {
        Some(AuthHandshakeResponse { ok: true, .. }) => Ok(client),
        Some(AuthHandshakeResponse {
            ok: false, error, ..
        }) => {
            let detail = error.unwrap_or_else(|| "authentication failed".to_string());
            anyhow::bail!("remote playrightd authentication failed ({url}): {detail}");
        }
        None => {
            anyhow::bail!("remote playrightd ({url}) closed connection during authentication");
        }
    }
}

async fn acquire_cli_op_lock(paths: &RuntimePaths) -> anyhow::Result<Arc<std::fs::File>> {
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
    Ok(lock_file)
}

enum VersionCheckOutcome {
    Reuse,
    StoppedForRestart { old_version: String },
    DeadSocket,
}

async fn probe_status_on_stream(stream: UnixStream) -> anyhow::Result<Option<RpcResponse>> {
    let mut client = ClientStream::Unix(stream);
    tokio::time::timeout(VERSION_PROBE_TIMEOUT, async {
        send_handshake(&mut client, WireFormat::MsgPack).await?;
        let req = RpcRequest {
            protocol_version: PROTOCOL_VERSION,
            request_id: 1,
            session_id: "default".to_string(),
            client_pid: Some(std::process::id()),
            command: Command::Status,
        };
        write_frame(&mut client, WireFormat::MsgPack, &req).await?;
        let resp: Option<RpcResponse> = read_frame(&mut client, WireFormat::MsgPack).await?;
        Ok::<Option<RpcResponse>, anyhow::Error>(resp)
    })
    .await
    .map_err(|_| anyhow::anyhow!("timed out querying running playrightd status"))?
}

/// Verifies the version of a currently listening local daemon while the caller holds
/// `paths.lock_path`. Stops it cleanly via `stop_daemon_under_lock` if stale and idle, refuses
/// with a clear error if stale and busy, or returns `Reuse` if it already matches this binary.
async fn verify_or_restart_under_lock(
    paths: &RuntimePaths,
    stream: UnixStream,
) -> anyhow::Result<VersionCheckOutcome> {
    let probe = probe_status_on_stream(stream).await;
    match probe {
        Ok(Some(resp)) => {
            if resp.status == ResponseStatus::Ok {
                if let Some(playright_protocol::ResponsePayload::Status(st)) = resp.data {
                    if st.daemon_version == env!("CARGO_PKG_VERSION") {
                        return Ok(VersionCheckOutcome::Reuse);
                    }
                    let old_ver = sanitize_version_for_display(&st.daemon_version);
                    let new_ver = env!("CARGO_PKG_VERSION");
                    let is_busy = st.hot_tabs > 0
                        || st.frozen_tabs > 0
                        || st.active_worker_leases > 0
                        || st.active_web_server_leases > 0;
                    if is_busy {
                        anyhow::bail!(
                            "running playrightd version {old_ver} does not match CLI version {new_ver} \
                             and is currently busy (hot_tabs={}, frozen_tabs={}, active_worker_leases={}, active_web_server_leases={}); \
                             refusing to auto-restart while sessions or leases are active. \
                             Wait for them to finish or run `playright daemon stop` to restart manually.",
                            st.hot_tabs,
                            st.frozen_tabs,
                            st.active_worker_leases,
                            st.active_web_server_leases,
                        );
                    }
                    let stopped = crate::stop_daemon_under_lock(paths).await;
                    if crate::is_daemon_instance_locked(paths)
                        || UnixStream::connect(&paths.socket_path).await.is_ok()
                    {
                        let detail = if stopped {
                            ""
                        } else {
                            " (stop did not confirm shutdown)"
                        };
                        anyhow::bail!(
                            "stale playrightd version {old_ver} did not exit after stop request{detail}; \
                             refusing to unlink live socket {}. Stop the process manually and retry.",
                            paths.socket_path.display()
                        );
                    }
                    return Ok(VersionCheckOutcome::StoppedForRestart {
                        old_version: old_ver,
                    });
                }
            }
            if resp.status == ResponseStatus::Error
                && resp
                    .error
                    .as_ref()
                    .is_some_and(|e| e.code == ErrorCode::ProtocolVersionMismatch)
            {
                return Ok(VersionCheckOutcome::Reuse);
            }
            if UnixStream::connect(&paths.socket_path).await.is_err() {
                return Ok(VersionCheckOutcome::DeadSocket);
            }
            let detail = resp
                .error
                .map(|e| e.message)
                .unwrap_or_else(|| "unexpected Status response".to_string());
            anyhow::bail!(
                "failed to verify running playrightd version ({detail}); run `playright daemon stop` if the daemon is unresponsive"
            );
        }
        Ok(None) | Err(_) => {
            if UnixStream::connect(&paths.socket_path).await.is_err() {
                return Ok(VersionCheckOutcome::DeadSocket);
            }
            let detail = match probe {
                Err(e) => e.to_string(),
                Ok(None) => "daemon closed connection during Status probe".to_string(),
                Ok(Some(_)) => unreachable!(),
            };
            anyhow::bail!(
                "failed to verify running playrightd version ({detail}); run `playright daemon stop` if the daemon is unresponsive"
            );
        }
    }
}

async fn spawn_and_connect_under_lock(paths: &RuntimePaths) -> anyhow::Result<ClientStream> {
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
            let mut client = ClientStream::Unix(stream);
            send_handshake(&mut client, WireFormat::MsgPack).await?;
            return Ok(client);
        }
        tokio::time::sleep(Duration::from_millis(delay)).await;
        delay = (delay * 2).min(50);
    }

    anyhow::bail!(
        "timed out waiting for playrightd to bind {} (check {})",
        paths.socket_path.display(),
        playright_daemon::retention::log_path(paths).display()
    )
}

pub async fn connect(paths: &RuntimePaths, auto_spawn: bool) -> anyhow::Result<ClientStream> {
    if let Some(remote) = resolve_remote_config(paths)? {
        // NEVER auto-spawn or auto-restart a local daemon when --remote / PLAYRIGHT_REMOTE is configured.
        return connect_remote(&remote).await;
    }

    // Fast path:
    // - `auto_spawn == false` (`daemon status`, `daemon stop`, `Command::Shutdown`) NEVER restarts.
    // - `auto_spawn == true` with matching `daemon.version` connects with 0 extra Status RPCs.
    let marker_matches = read_daemon_version_marker(&paths.daemon_version_path).as_deref()
        == Some(env!("CARGO_PKG_VERSION"));
    if !auto_spawn || marker_matches {
        if let Ok(stream) = UnixStream::connect(&paths.socket_path).await {
            let mut client = ClientStream::Unix(stream);
            send_handshake(&mut client, WireFormat::MsgPack).await?;
            return Ok(client);
        }
        if !auto_spawn {
            anyhow::bail!(
                "playrightd is not running (no socket at {})",
                paths.socket_path.display()
            );
        }
    }

    paths.ensure_dirs()?;

    // Acquire exclusive flock so concurrent cold starts and stale-daemon upgrades serialize cleanly.
    let lock_file = acquire_cli_op_lock(paths).await?;

    // Re-check inside lock in case a sibling just booted or upgraded playrightd.
    if read_daemon_version_marker(&paths.daemon_version_path).as_deref()
        == Some(env!("CARGO_PKG_VERSION"))
    {
        if let Ok(stream) = UnixStream::connect(&paths.socket_path).await {
            drop(lock_file);
            let mut client = ClientStream::Unix(stream);
            send_handshake(&mut client, WireFormat::MsgPack).await?;
            return Ok(client);
        }
    }

    // If a local daemon is currently listening with a missing, invalid, or mismatched marker,
    // verify its real version via `Command::Status` under the lock.
    if let Ok(stream) = UnixStream::connect(&paths.socket_path).await {
        match verify_or_restart_under_lock(paths, stream).await? {
            VersionCheckOutcome::Reuse => {
                let fresh = UnixStream::connect(&paths.socket_path).await?;
                drop(lock_file);
                let mut client = ClientStream::Unix(fresh);
                send_handshake(&mut client, WireFormat::MsgPack).await?;
                return Ok(client);
            }
            VersionCheckOutcome::StoppedForRestart { old_version } => {
                let client = spawn_and_connect_under_lock(paths).await?;
                drop(lock_file);
                eprintln!(
                    "playright: restarted stale daemon {} -> {}",
                    old_version,
                    env!("CARGO_PKG_VERSION")
                );
                return Ok(client);
            }
            VersionCheckOutcome::DeadSocket => {}
        }
    }

    let client = spawn_and_connect_under_lock(paths).await?;
    drop(lock_file);
    Ok(client)
}

/// Serialized start entry point for `playright daemon start [--listen <addr>]`.
/// When `--listen` is set and a stale idle daemon is already running, atomically restarts it
/// with TCP listen enabled under `paths.lock_path`; refuses cleanly if the running daemon is
/// either current-version or stale-and-busy.
pub async fn connect_for_daemon_start(
    paths: &RuntimePaths,
    listen: Option<&str>,
    allow_remote_bind: bool,
) -> anyhow::Result<ClientStream> {
    let Some(listen_addr) = listen else {
        return connect(paths, true).await;
    };

    paths.ensure_dirs()?;
    let lock_file = acquire_cli_op_lock(paths).await?;

    let mut restarted_from: Option<String> = None;
    if crate::is_daemon_instance_locked(paths) || paths.socket_path.exists() {
        if read_daemon_version_marker(&paths.daemon_version_path).as_deref()
            == Some(env!("CARGO_PKG_VERSION"))
            && (crate::is_daemon_instance_locked(paths)
                || UnixStream::connect(&paths.socket_path).await.is_ok())
        {
            anyhow::bail!(
                "playrightd is already running; run `playright daemon stop` before starting with --listen"
            );
        }
        if let Ok(stream) = UnixStream::connect(&paths.socket_path).await {
            match verify_or_restart_under_lock(paths, stream).await? {
                VersionCheckOutcome::Reuse => {
                    anyhow::bail!(
                        "playrightd is already running; run `playright daemon stop` before starting with --listen"
                    );
                }
                VersionCheckOutcome::StoppedForRestart { old_version } => {
                    restarted_from = Some(old_version);
                }
                VersionCheckOutcome::DeadSocket => {}
            }
        } else if crate::is_daemon_instance_locked(paths) {
            anyhow::bail!(
                "playrightd is already running; run `playright daemon stop` before starting with --listen"
            );
        }
    }

    std::env::set_var("PLAYRIGHT_DAEMON_LISTEN", listen_addr);
    if allow_remote_bind {
        std::env::set_var("PLAYRIGHT_DAEMON_ALLOW_REMOTE_BIND", "1");
    }

    let client = spawn_and_connect_under_lock(paths).await?;
    drop(lock_file);
    if let Some(old_version) = restarted_from {
        eprintln!(
            "playright: restarted stale daemon {} -> {}",
            old_version,
            env!("CARGO_PKG_VERSION")
        );
    }
    Ok(client)
}

fn spawn_detached_daemon(paths: &RuntimePaths) -> anyhow::Result<()> {
    let exe = std::env::current_exe()?;
    let log_file = playright_daemon::retention::open_log(paths)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_remote_endpoint_handles_valid_and_invalid_urls() {
        let v4 = parse_remote_endpoint("tcp://127.0.0.1:9444").unwrap();
        assert_eq!(v4.host, "127.0.0.1");
        assert_eq!(v4.port, 9444);
        assert_eq!(v4.display_url(), "tcp://127.0.0.1:9444");

        let v6 = parse_remote_endpoint("tcp://[::1]:9444").unwrap();
        assert_eq!(v6.host, "::1");
        assert_eq!(v6.port, 9444);
        assert_eq!(v6.display_url(), "tcp://[::1]:9444");

        let host = parse_remote_endpoint("tcp://ci-runner.internal:10443").unwrap();
        assert_eq!(host.host, "ci-runner.internal");
        assert_eq!(host.port, 10443);

        // Reject missing scheme, wrong scheme, port 0, paths, userinfo, whitespace
        assert!(parse_remote_endpoint("127.0.0.1:9444").is_err());
        assert!(parse_remote_endpoint("http://127.0.0.1:9444").is_err());
        assert!(parse_remote_endpoint("tcp://127.0.0.1:0").is_err());
        assert!(parse_remote_endpoint("tcp://127.0.0.1").is_err());
        assert!(parse_remote_endpoint("tcp://user@127.0.0.1:9444").is_err());
        assert!(parse_remote_endpoint("tcp://127.0.0.1:9444/extra").is_err());
        assert!(parse_remote_endpoint("tcp://:9444").is_err());
        assert!(parse_remote_endpoint("tcp://::1:9444").is_err());
    }

    #[test]
    fn parse_ssh_destination_validates_and_rejects_injection() {
        let a = parse_ssh_destination("ssh://ci@build.example.com").unwrap();
        assert_eq!(a.destination, "ci@build.example.com");
        assert_eq!(a.port, None);

        let b = parse_ssh_destination("ssh://ubuntu@10.0.0.5:2222").unwrap();
        assert_eq!(b.destination, "ubuntu@10.0.0.5");
        assert_eq!(b.port, Some(2222));

        let c = parse_ssh_destination("ssh://[::1]:2200").unwrap();
        assert_eq!(c.destination, "::1");
        assert_eq!(c.port, Some(2200));

        let d = parse_ssh_destination("build-host").unwrap();
        assert_eq!(d.destination, "build-host");
        assert_eq!(d.port, None);

        // Strictly reject `-`-prefixed destinations and shell/option injection
        assert!(parse_ssh_destination("-oProxyCommand=id").is_err());
        assert!(parse_ssh_destination("ssh://-oProxyCommand=id").is_err());
        assert!(parse_ssh_destination("ssh://-user@host").is_err());
        assert!(parse_ssh_destination("ssh://user@-host").is_err());
        assert!(parse_ssh_destination("ssh://user@host;id").is_err());
        assert!(parse_ssh_destination("ssh://user@host name").is_err());
        assert!(parse_ssh_destination("http://user@host").is_err());
        assert!(parse_ssh_destination("ssh://user@host:0").is_err());
        assert!(parse_ssh_destination("ssh://user@host/path").is_err());
        assert!(parse_ssh_destination("").is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn persistent_client_never_replays_non_idempotent_commands_after_write() {
        use playright_protocol::framing::read_handshake;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use tokio::net::UnixListener;

        let dir = std::env::temp_dir().join(format!("pr-pc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let paths = RuntimePaths::from_root(dir.clone());
        std::fs::write(&paths.daemon_version_path, env!("CARGO_PKG_VERSION")).unwrap();
        let listener = UnixListener::bind(&paths.socket_path).unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let accepts_bg = Arc::clone(&accepts);

        let server = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let n = accepts_bg.fetch_add(1, Ordering::SeqCst) + 1;
                let Ok(fmt) = read_handshake(&mut sock).await else {
                    continue;
                };
                let mut fr = FrameReader::new();
                let Ok(Some(req)) = fr.read_frame::<_, RpcRequest>(&mut sock, fmt).await else {
                    continue;
                };
                // Connection #1 drops after receiving Click (no response).
                // Connections #2 and #3 answer Ping once and then close, leaving #2 stale for #3 replay.
                if matches!(req.command, Command::Ping) && n >= 2 {
                    let resp = RpcResponse {
                        protocol_version: PROTOCOL_VERSION,
                        request_id: req.request_id,
                        session_id: req.session_id,
                        status: ResponseStatus::Ok,
                        elapsed_ms: 0,
                        data: Some(playright_protocol::ResponsePayload::Ack {
                            message: "pong".to_string(),
                        }),
                        telemetry_delta: None,
                        error: None,
                        telemetry_total_recorded: None,
                        page_url: None,
                        visited_routes: Vec::new(),
                    };
                    let _ = write_frame(&mut sock, fmt, &resp).await;
                }
            }
        });

        let outcome = tokio::time::timeout(Duration::from_secs(5), async {
            let mut client = PersistentClient::new(paths.clone());

            // 1. Non-idempotent Click must NOT be replayed after socket write + EOF (accepts == 1),
            //    even when `auto_spawn` is true.
            let click = Command::Click(playright_protocol::ClickOpts {
                target: "@1".to_string(),
                button: playright_protocol::MouseButton::Left,
                click_count: 1,
                force: false,
                snap: false,
                strict_settle: false,
                timeout_ms: None,
            });
            let err = client.send("s1", click, true).await;
            assert!(err.is_err(), "expected error when server closed after write");
            assert_eq!(
                accepts.load(Ordering::SeqCst),
                1,
                "non-idempotent Click must never be replayed"
            );

            // 2. Establish a warm connection (#2 answers Ping and closes), then verify an
            //    idempotent Ping on the stale reused stream replays transparently on #3.
            let warm = client.send("s1", Command::Ping, false).await;
            assert!(warm.is_ok(), "initial Ping should succeed on connection #2");
            assert_eq!(accepts.load(Ordering::SeqCst), 2);

            let replayed = client.send("s1", Command::Ping, false).await;
            assert!(
                replayed.is_ok(),
                "idempotent Ping should replay cleanly on stale connection"
            );
            assert_eq!(accepts.load(Ordering::SeqCst), 3);
        })
        .await;

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
        outcome.expect("persistent_client test timed out");
    }

    #[test]
    fn sanitize_version_for_display_strips_ansi_controls_and_clamps() {
        assert_eq!(
            sanitize_version_for_display("0.0.1-stale\x1b[31m\n"),
            "0.0.1-stale"
        );
        assert_eq!(
            sanitize_version_for_display("\x1b]0;evil-title\x071.2.3\r\n\x00"),
            "1.2.3"
        );
        assert_eq!(sanitize_version_for_display(""), "unknown");
        assert_eq!(sanitize_version_for_display("\x1b[31m\n\t"), "unknown");
        let long = "a".repeat(100);
        assert_eq!(sanitize_version_for_display(&long).len(), 64);
    }

    #[cfg(unix)]
    #[test]
    fn read_daemon_version_marker_rejects_symlinks_oversized_and_controls() {
        let dir = std::env::temp_dir().join(format!("pr-ver-marker-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let regular = dir.join("daemon.version");
        std::fs::write(&regular, "1.8.0\n").unwrap();
        assert_eq!(read_daemon_version_marker(&regular).as_deref(), Some("1.8.0"));

        // Symlink must be rejected (O_NOFOLLOW).
        let link = dir.join("symlink.version");
        std::os::unix::fs::symlink(&regular, &link).unwrap();
        assert_eq!(read_daemon_version_marker(&link), None);

        // Oversized (> 64 bytes) must be rejected.
        let big = dir.join("big.version");
        std::fs::write(&big, "1".repeat(65)).unwrap();
        assert_eq!(read_daemon_version_marker(&big), None);

        // Embedded control characters must be rejected.
        let ctrl = dir.join("ctrl.version");
        std::fs::write(&ctrl, "1.8.0\x1b[31m").unwrap();
        assert_eq!(read_daemon_version_marker(&ctrl), None);

        // Missing file returns None.
        assert_eq!(read_daemon_version_marker(&dir.join("missing")), None);

        // FIFO (named pipe) must return None immediately without blocking (O_NONBLOCK).
        let fifo = dir.join("fifo.version");
        let fifo_c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        let rc = unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed");
        assert_eq!(read_daemon_version_marker(&fifo), None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
