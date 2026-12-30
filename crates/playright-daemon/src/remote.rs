//! Authenticated remote TCP transport helpers for `playrightd` (#133).

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use playright_protocol::framing::{
    read_frame, read_handshake, write_frame, AuthHandshake, AuthHandshakeResponse, WireFormat,
};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncWrite};

pub const REMOTE_TOKEN_FILE: &str = "remote.token";
pub const REMOTE_ADDR_FILE: &str = "remote.addr";
pub const TCP_AUTH_TIMEOUT: Duration = Duration::from_secs(5);
pub const MAX_TCP_CONNECTIONS: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteListenConfig {
    pub addr: SocketAddr,
    pub allow_remote_bind: bool,
}

/// Validates a `<host:port>` TCP bind address and enforces the loopback-only guard
/// unless `allow_remote_bind` is explicitly true.
pub fn validate_tcp_bind_addr(raw: &str, allow_remote_bind: bool) -> anyhow::Result<SocketAddr> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        anyhow::bail!("--listen address cannot be empty");
    }

    let addr: SocketAddr = if let Some(port_str) = trimmed
        .strip_prefix("localhost:")
        .or_else(|| trimmed.strip_prefix("LOCALHOST:"))
    {
        let port: u16 = port_str.parse().map_err(|_| {
            anyhow::anyhow!("invalid --listen port in '{trimmed}': expected host:port")
        })?;
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
    } else {
        trimmed.parse::<SocketAddr>().map_err(|_| {
            anyhow::anyhow!(
                "invalid --listen address '{trimmed}': expected IP:port (e.g. 127.0.0.1:9444 or [::1]:9444)"
            )
        })?
    };

    if !addr.ip().is_loopback() && !allow_remote_bind {
        anyhow::bail!(
            "refusing to bind TCP listener on non-loopback address {addr} without --allow-remote-bind \
             (bind to 127.0.0.1:<port> and use `playright daemon connect ssh://...`, or pass --allow-remote-bind explicitly)"
        );
    }

    Ok(addr)
}

/// Resolves remote TCP listen configuration from CLI flags and `PLAYRIGHT_DAEMON_LISTEN` /
/// `PLAYRIGHT_DAEMON_ALLOW_REMOTE_BIND` environment variables.
pub fn resolve_listen_config_from_env(
    cli_listen: Option<&str>,
    cli_allow_remote_bind: bool,
) -> anyhow::Result<Option<RemoteListenConfig>> {
    let env_listen = std::env::var("PLAYRIGHT_DAEMON_LISTEN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let raw = cli_listen
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or(env_listen);

    let Some(raw_addr) = raw else {
        return Ok(None);
    };

    let allow_remote_bind = cli_allow_remote_bind
        || matches!(
            std::env::var("PLAYRIGHT_DAEMON_ALLOW_REMOTE_BIND").as_deref(),
            Ok("1") | Ok("true") | Ok("TRUE")
        );

    let addr = validate_tcp_bind_addr(&raw_addr, allow_remote_bind)?;
    Ok(Some(RemoteListenConfig {
        addr,
        allow_remote_bind,
    }))
}

/// Constant-time equality comparison for bearer tokens.
/// Hashes both inputs to fixed 32-byte digests to avoid length-oracle timing leaks,
/// then XOR-folds every byte behind `std::hint::black_box`.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    let da = Sha256::digest(a);
    let db = Sha256::digest(b);
    let mut diff = 0u8;
    for (&x, &y) in da.iter().zip(db.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0 && a.len() == b.len()
}

/// Generates a cryptographically random 256-bit (64 lowercase hex char) bearer token.
pub fn generate_bearer_token() -> anyhow::Result<String> {
    let mut bytes = [0u8; 32];
    #[cfg(unix)]
    {
        use std::io::Read;
        let mut urandom = std::fs::File::open("/dev/urandom")?;
        urandom.read_exact(&mut bytes)?;
    }
    #[cfg(not(unix))]
    {
        anyhow::bail!("random token generation requires a Unix OS (/dev/urandom)");
    }
    let mut hex = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(hex)
}

/// Writes `token` to `runtime_dir/remote.token` with strict `0600` owner-only permissions.
pub fn write_token_file(runtime_dir: &Path, token: &str) -> anyhow::Result<PathBuf> {
    write_private_file(&runtime_dir.join(REMOTE_TOKEN_FILE), token)
}

/// Writes the actual bound TCP address to `runtime_dir/remote.addr` with `0600` permissions.
pub fn write_addr_file(runtime_dir: &Path, addr: SocketAddr) -> anyhow::Result<PathBuf> {
    write_private_file(&runtime_dir.join(REMOTE_ADDR_FILE), &addr.to_string())
}

fn write_private_file(path: &Path, content: &str) -> anyhow::Result<PathBuf> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        // Remove any pre-existing file (including symlinks or loose-perm files) before creating
        // exclusively with 0600 + O_NOFOLLOW so secrets are never written with loose permissions.
        let _ = std::fs::remove_file(path);
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)?;
        file.write_all(content.as_bytes())?;
        file.write_all(b"\n")?;
        file.flush()?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, format!("{content}\n"))?;
    }
    Ok(path.to_path_buf())
}

/// Reads a bearer token from a file configured via `PLAYRIGHT_DAEMON_TOKEN_FILE`.
/// Enforces that `path` is a non-symlink regular file owned by the current effective UID
/// with strict `0600` permissions (opened with `O_NOFOLLOW` to avoid TOCTOU races).
pub fn read_daemon_token_file(path: &Path) -> anyhow::Result<String> {
    use std::io::Read;

    const MAX_TOKEN_FILE_BYTES: u64 = 4096;

    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

        if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
            anyhow::bail!(
                "PLAYRIGHT_DAEMON_TOKEN_FILE {} must not be a symlink",
                path.display()
            );
        }
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .map_err(|e| {
                anyhow::anyhow!(
                    "failed to open PLAYRIGHT_DAEMON_TOKEN_FILE {}: {e}",
                    path.display()
                )
            })?;
        let meta = file.metadata().map_err(|e| {
            anyhow::anyhow!(
                "failed to stat PLAYRIGHT_DAEMON_TOKEN_FILE {}: {e}",
                path.display()
            )
        })?;
        if !meta.is_file() {
            anyhow::bail!(
                "PLAYRIGHT_DAEMON_TOKEN_FILE {} must be a regular file",
                path.display()
            );
        }
        let euid = unsafe { libc::geteuid() };
        if meta.uid() != euid {
            anyhow::bail!(
                "PLAYRIGHT_DAEMON_TOKEN_FILE {} must be owned by current user (uid={euid}, got={})",
                path.display(),
                meta.uid()
            );
        }
        let mode = meta.mode() & 0o777;
        if mode != 0o600 {
            anyhow::bail!(
                "PLAYRIGHT_DAEMON_TOKEN_FILE {} must have 0600 permissions (got {mode:04o})",
                path.display()
            );
        }
        if meta.len() > MAX_TOKEN_FILE_BYTES {
            anyhow::bail!(
                "PLAYRIGHT_DAEMON_TOKEN_FILE {} exceeds {MAX_TOKEN_FILE_BYTES} bytes",
                path.display()
            );
        }
        file
    };

    #[cfg(not(unix))]
    let file = {
        let file = std::fs::File::open(path).map_err(|e| {
            anyhow::anyhow!(
                "failed to open PLAYRIGHT_DAEMON_TOKEN_FILE {}: {e}",
                path.display()
            )
        })?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            anyhow::bail!(
                "PLAYRIGHT_DAEMON_TOKEN_FILE {} must be a regular file",
                path.display()
            );
        }
        if meta.len() > MAX_TOKEN_FILE_BYTES {
            anyhow::bail!(
                "PLAYRIGHT_DAEMON_TOKEN_FILE {} exceeds {MAX_TOKEN_FILE_BYTES} bytes",
                path.display()
            );
        }
        file
    };

    let mut raw = String::new();
    file.take(MAX_TOKEN_FILE_BYTES + 1)
        .read_to_string(&mut raw)
        .map_err(|e| {
            anyhow::anyhow!(
                "failed to read PLAYRIGHT_DAEMON_TOKEN_FILE {}: {e}",
                path.display()
            )
        })?;
    if raw.len() as u64 > MAX_TOKEN_FILE_BYTES {
        anyhow::bail!(
            "PLAYRIGHT_DAEMON_TOKEN_FILE {} exceeds {MAX_TOKEN_FILE_BYTES} bytes",
            path.display()
        );
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        anyhow::bail!("PLAYRIGHT_DAEMON_TOKEN_FILE {} is empty", path.display());
    }
    Ok(trimmed.to_string())
}

/// Resolves the TCP bearer token from `PLAYRIGHT_DAEMON_TOKEN_FILE` or `PLAYRIGHT_DAEMON_TOKEN`,
/// or auto-generates a random 256-bit hex token and writes it to `runtime_dir/remote.token`
/// (`0600`). Returns `(token, was_generated, token_file_path)`.
pub fn resolve_or_create_bearer_token(
    runtime_dir: &Path,
) -> anyhow::Result<(String, bool, Option<PathBuf>)> {
    let env_token_file = std::env::var("PLAYRIGHT_DAEMON_TOKEN_FILE").ok();
    let env_token = std::env::var("PLAYRIGHT_DAEMON_TOKEN").ok();
    resolve_or_create_bearer_token_with(
        runtime_dir,
        env_token_file.as_deref(),
        env_token.as_deref(),
    )
}

fn resolve_or_create_bearer_token_with(
    runtime_dir: &Path,
    env_token_file: Option<&str>,
    env_token: Option<&str>,
) -> anyhow::Result<(String, bool, Option<PathBuf>)> {
    if let Some(tf) = env_token_file.map(str::trim).filter(|s| !s.is_empty()) {
        let token = read_daemon_token_file(Path::new(tf))?;
        return Ok((token, false, None));
    }
    if let Some(tok) = env_token.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok((tok.to_string(), false, None));
    }
    let token = generate_bearer_token()?;
    let path = write_token_file(runtime_dir, &token)?;
    Ok((token, true, Some(path)))
}

/// Removes runtime files written for the TCP listener on clean shutdown.
pub fn cleanup_remote_files(runtime_dir: &Path, remove_token: bool) {
    let _ = std::fs::remove_file(runtime_dir.join(REMOTE_ADDR_FILE));
    if remove_token {
        let _ = std::fs::remove_file(runtime_dir.join(REMOTE_TOKEN_FILE));
    }
}

/// Performs the wire-format + bearer-token authentication handshake on an incoming
/// TCP stream with a strict 5-second timeout. Returns the negotiated [`WireFormat`]
/// only when authentication succeeds.
pub async fn authenticate_tcp_stream<R, W>(
    reader: &mut R,
    writer: &mut W,
    expected_token: &str,
) -> Result<WireFormat, String>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let handshake = tokio::time::timeout(TCP_AUTH_TIMEOUT, async {
        let fmt = read_handshake(reader)
            .await
            .map_err(|e| format!("handshake error: {e}"))?;
        let auth: AuthHandshake = match read_frame(reader, fmt).await {
            Ok(Some(frame)) => frame,
            Ok(None) => return Err("EOF before auth handshake".to_string()),
            Err(e) => return Err(format!("invalid auth frame: {e}")),
        };
        if !ct_eq(auth.token.as_bytes(), expected_token.as_bytes()) {
            let reply = AuthHandshakeResponse {
                ok: false,
                error: Some("authentication failed".to_string()),
            };
            let _ = write_frame(writer, fmt, &reply).await;
            return Err("authentication failed".to_string());
        }
        let reply = AuthHandshakeResponse {
            ok: true,
            error: None,
        };
        write_frame(writer, fmt, &reply)
            .await
            .map_err(|e| format!("failed to write auth response: {e}"))?;
        Ok(fmt)
    })
    .await;

    match handshake {
        Ok(res) => res,
        Err(_) => Err("authentication timed out".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use playright_protocol::framing::send_handshake;

    #[test]
    fn ct_eq_matches_identical_and_rejects_different_tokens() {
        let tok = "0123456789abcdef".repeat(4);
        assert!(ct_eq(tok.as_bytes(), tok.as_bytes()));
        assert!(!ct_eq(tok.as_bytes(), b"wrong"));
        let mut flipped = tok.clone().into_bytes();
        flipped[63] ^= 1;
        assert!(!ct_eq(tok.as_bytes(), &flipped));
        assert!(!ct_eq(b"", tok.as_bytes()));
        assert!(ct_eq(b"", b""));
    }

    #[test]
    fn validate_tcp_bind_addr_enforces_loopback_guard() {
        assert_eq!(
            validate_tcp_bind_addr("127.0.0.1:9444", false).unwrap(),
            "127.0.0.1:9444".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(
            validate_tcp_bind_addr("127.0.0.1:0", false).unwrap(),
            "127.0.0.1:0".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(
            validate_tcp_bind_addr("[::1]:9444", false).unwrap(),
            "[::1]:9444".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(
            validate_tcp_bind_addr("localhost:9444", false).unwrap(),
            "127.0.0.1:9444".parse::<SocketAddr>().unwrap()
        );

        // Non-loopback binds MUST be refused unless --allow-remote-bind is set.
        assert!(validate_tcp_bind_addr("0.0.0.0:9444", false).is_err());
        assert!(validate_tcp_bind_addr("[::]:9444", false).is_err());
        assert!(validate_tcp_bind_addr("192.168.1.10:9444", false).is_err());

        // Allowed when explicitly opted in.
        assert_eq!(
            validate_tcp_bind_addr("0.0.0.0:9444", true).unwrap(),
            "0.0.0.0:9444".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(
            validate_tcp_bind_addr("192.168.1.10:9444", true).unwrap(),
            "192.168.1.10:9444".parse::<SocketAddr>().unwrap()
        );

        // Invalid addresses always fail.
        assert!(validate_tcp_bind_addr("", true).is_err());
        assert!(validate_tcp_bind_addr("not-an-addr", true).is_err());
    }

    #[test]
    fn generate_bearer_token_is_256_bit_hex_and_unique() {
        let t1 = generate_bearer_token().unwrap();
        let t2 = generate_bearer_token().unwrap();
        assert_eq!(t1.len(), 64);
        assert_eq!(t2.len(), 64);
        assert!(t1.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert_ne!(t1, t2);
    }

    #[tokio::test]
    async fn authenticate_tcp_stream_accepts_valid_and_rejects_invalid() {
        let secret = generate_bearer_token().unwrap();

        for fmt in [WireFormat::MsgPack, WireFormat::Json] {
            // Valid token succeeds
            let (client, server) = tokio::io::duplex(4096);
            let (mut cr, mut cw) = tokio::io::split(client);
            let (mut sr, mut sw) = tokio::io::split(server);

            let sec = secret.clone();
            let server_task = tokio::spawn(async move {
                authenticate_tcp_stream(&mut sr, &mut sw, &sec).await
            });

            send_handshake(&mut cw, fmt).await.unwrap();
            write_frame(&mut cw, fmt, &AuthHandshake { token: secret.clone() })
                .await
                .unwrap();
            let reply: AuthHandshakeResponse = read_frame(&mut cr, fmt)
                .await
                .unwrap()
                .expect("auth reply");
            assert!(reply.ok);
            assert!(reply.error.is_none());
            assert_eq!(server_task.await.unwrap().unwrap(), fmt);

            // Invalid token fails and receives ok: false
            let (client, server) = tokio::io::duplex(4096);
            let (mut cr, mut cw) = tokio::io::split(client);
            let (mut sr, mut sw) = tokio::io::split(server);

            let sec = secret.clone();
            let server_task = tokio::spawn(async move {
                authenticate_tcp_stream(&mut sr, &mut sw, &sec).await
            });

            send_handshake(&mut cw, fmt).await.unwrap();
            write_frame(
                &mut cw,
                fmt,
                &AuthHandshake {
                    token: "bad-token".to_string(),
                },
            )
            .await
            .unwrap();
            let reply: AuthHandshakeResponse = read_frame(&mut cr, fmt)
                .await
                .unwrap()
                .expect("auth rejection reply");
            assert!(!reply.ok);
            assert!(reply.error.is_some());
            assert!(server_task.await.unwrap().is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn daemon_token_file_enforces_0600_non_symlink_and_precedence() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "pr-daemon-tokfile-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let good_path = dir.join("secret.token");
        write_private_file(&good_path, "tok-from-file-0123456789").unwrap();

        // Valid 0600 regular file takes precedence over PLAYRIGHT_DAEMON_TOKEN and auto-gen.
        let (tok, generated, out_path) = resolve_or_create_bearer_token_with(
            &dir,
            Some(good_path.to_str().unwrap()),
            Some("tok-from-env"),
        )
        .unwrap();
        assert_eq!(tok, "tok-from-file-0123456789");
        assert!(!generated);
        assert!(out_path.is_none());
        assert!(!dir.join(REMOTE_TOKEN_FILE).exists());

        // Symlink to a valid 0600 file MUST be rejected.
        let link_path = dir.join("secret.link");
        std::os::unix::fs::symlink(&good_path, &link_path).unwrap();
        let link_err = resolve_or_create_bearer_token_with(
            &dir,
            Some(link_path.to_str().unwrap()),
            Some("tok-from-env"),
        )
        .unwrap_err();
        assert!(
            link_err.to_string().contains("symlink"),
            "unexpected symlink error: {link_err}"
        );

        // Loose permissions (0644) MUST be rejected.
        let loose_path = dir.join("loose.token");
        write_private_file(&loose_path, "tok-loose").unwrap();
        std::fs::set_permissions(&loose_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let perm_err = resolve_or_create_bearer_token_with(
            &dir,
            Some(loose_path.to_str().unwrap()),
            None,
        )
        .unwrap_err();
        assert!(
            perm_err.to_string().contains("0600"),
            "unexpected permissions error: {perm_err}"
        );

        // Empty 0600 file MUST be rejected.
        let empty_path = dir.join("empty.token");
        write_private_file(&empty_path, "   ").unwrap();
        assert!(read_daemon_token_file(&empty_path).is_err());

        // Fallback to PLAYRIGHT_DAEMON_TOKEN when token file is unset.
        let (env_tok, env_gen, env_path) =
            resolve_or_create_bearer_token_with(&dir, None, Some("  env-tok-abc  ")).unwrap();
        assert_eq!(env_tok, "env-tok-abc");
        assert!(!env_gen);
        assert!(env_path.is_none());

        // Fallback to auto-gen when both are unset.
        let (auto_tok, auto_gen, auto_path) =
            resolve_or_create_bearer_token_with(&dir, None, None).unwrap();
        assert_eq!(auto_tok.len(), 64);
        assert!(auto_gen);
        assert_eq!(auto_path, Some(dir.join(REMOTE_TOKEN_FILE)));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
