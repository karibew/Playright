//! One private runner connection per webServer lease. EOF releases the lease even
//! when a runner is killed. Never log a request: it carries the runner's environment.
pub(crate) mod recovery;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use playright_protocol::framing::{read_frame, write_frame, WireFormat::MsgPack};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UnixStream};
use tokio::process::{Child, Command};
use tokio::time::timeout;

use crate::{config::DaemonConfig, reaper, session::DaemonState};

pub const SOCKET: &str = "servers.sock";

#[derive(Clone, Serialize, Deserialize)]
pub struct Request {
    pub cwd: PathBuf,
    pub command: String,
    pub env: BTreeMap<OsString, OsString>,
    pub url: String,
    pub reuse_existing: bool,
    pub timeout_ms: u64,
}

#[derive(Serialize, Deserialize)]
pub struct Address {
    pub origin: String,
    pub port: u16,
    pub dynamic: bool,
}

pub type Reply = Result<Address, String>;

struct Endpoint {
    host: String,
    port: u16,
    https: bool,
    path: String,
}

impl Endpoint {
    fn parse(url: &str) -> anyhow::Result<Self> {
        let https = url.starts_with("https://");
        let rest = url
            .strip_prefix("https://")
            .or_else(|| url.strip_prefix("http://"))
            .unwrap_or(url);
        let (authority, path) = match rest.find(['/', '?', '#']) {
            Some(idx) => {
                let tail = &rest[idx..];
                let path = match tail.split_once('#') {
                    Some((before_hash, _)) => before_hash,
                    None => tail,
                };
                let path = if path.starts_with('/') {
                    path.to_string()
                } else {
                    format!("/{path}")
                };
                (&rest[..idx], path)
            }
            None => (rest, "/".to_string()),
        };
        let authority = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) if !authority.ends_with(']') => (host, port.parse::<u16>()?),
            _ => (authority, if https { 443 } else { 80 }),
        };
        anyhow::ensure!(
            !host.is_empty() && !url.contains(['\r', '\n']),
            "invalid webServer URL"
        );
        if port == 0 {
            anyhow::ensure!(
                matches!(host, "localhost" | "127.0.0.1" | "[::1]"),
                "webServer port 0 requires a loopback URL"
            );
        }
        Ok(Self {
            host: host.into(),
            port,
            https,
            path,
        })
    }

    fn address(&self, port: u16) -> Address {
        let scheme = if self.https { "https" } else { "http" };
        Address {
            origin: format!("{scheme}://{}:{port}", self.host),
            port,
            dynamic: self.port == 0,
        }
    }

    async fn connect(&self, port: u16) -> std::io::Result<TcpStream> {
        TcpStream::connect(format!("{}:{port}", self.host)).await
    }

    async fn ready(&self, port: u16) -> bool {
        if self.https {
            let url = format!("{}{}", self.address(port).origin, self.path);
            let output = Command::new("/usr/bin/curl")
                .env_clear()
                .kill_on_drop(true)
                .args([
                    "-q",
                    "--noproxy",
                    "*",
                    "--max-time",
                    "2",
                    "--silent",
                    "--globoff",
                    "--output",
                    "/dev/null",
                    "--write-out",
                    "%{http_code}",
                    "--",
                    &url,
                ])
                .output()
                .await;
            return output.is_ok_and(|out| out.status.success() && valid_status(&out.stdout));
        }
        let Ok(mut stream) = self.connect(port).await else {
            return false;
        };
        let req = format!(
            "GET {} HTTP/1.0\r\nHost: {}:{port}\r\nConnection: close\r\n\r\n",
            self.path, self.host
        );
        let mut head = [0; 13];
        stream.write_all(req.as_bytes()).await.is_ok()
            && stream.read_exact(&mut head).await.is_ok()
            && head.starts_with(b"HTTP/1.")
            && head[8] == b' '
            && head[12].is_ascii_whitespace()
            && valid_status(&head[9..12])
    }
}

fn valid_status(code: &[u8]) -> bool {
    matches!(
        code,
        [b'2'..=b'3', b'0'..=b'9', b'0'..=b'9'] | b"400" | b"401" | b"402" | b"403"
    )
}

struct Server {
    id: u64,
    key: [u8; 32],
    _marker: Option<recovery::Marker>,
    port: u16,
    pgid: i32,
    child: Child,
    leases: usize,
    idle_since: Option<Instant>,
}

impl Server {
    fn spawn(
        dir: &std::path::Path,
        id: u64,
        request: Request,
        key: [u8; 32],
        endpoint: &Endpoint,
        port: u16,
    ) -> anyhow::Result<Self> {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", &request.command])
            .current_dir(&request.cwd)
            .env_clear()
            .envs(&request.env)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .kill_on_drop(true);
        if endpoint.port == 0 {
            command.env("PORT", port.to_string());
        }
        {
            let max_fd = unsafe {
                let mut rlim: libc::rlimit = std::mem::zeroed();
                if libc::getrlimit(libc::RLIMIT_NOFILE, &mut rlim) == 0 && rlim.rlim_cur > 0 {
                    rlim.rlim_cur.clamp(256, 4096) as libc::c_int
                } else {
                    1024
                }
            };
            unsafe {
                command.pre_exec(move || {
                    for fd in 3..max_fd {
                        let _ = libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                    }
                    Ok(())
                });
            }
        }
        let child = command.spawn()?;
        let pgid = child.id().expect("just spawned") as i32;
        reaper::track(reaper::Target::Group(pgid));
        Ok(Self {
            id,
            key,
            port,
            pgid,
            _marker: recovery::Marker::create(dir, pgid),
            child,
            leases: 1,
            idle_since: None,
        })
    }

    fn kill_group(&mut self) {
        if self.pgid > 1 {
            unsafe {
                libc::kill(-self.pgid, libc::SIGKILL);
            }
            reaper::untrack(reaper::Target::Group(self.pgid));
            self.pgid = 0;
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.kill_group();
    }
}

pub(crate) struct Pool {
    servers: Vec<Server>,
    dir: PathBuf,
    next_id: u64,
    mutation_epoch: u64,
    limit: usize,
    idle: Duration,
    closed: bool,
}

enum AcquireDecision {
    Granted {
        id: Option<u64>,
        address: Address,
        reused_idle: bool,
    },
    NeedsFixedPortProbe {
        epoch: u64,
    },
}

impl Pool {
    pub(crate) fn new(config: &DaemonConfig, dir: PathBuf) -> Self {
        Self {
            servers: Vec::new(),
            dir,
            next_id: 0,
            mutation_epoch: 0,
            limit: config.max_web_servers,
            idle: Duration::from_secs(config.web_server_idle_secs),
            closed: false,
        }
    }

    async fn remove(&mut self, index: usize) {
        self.mutation_epoch += 1;
        let mut server = self.servers.swap_remove(index);
        server.kill_group();
        let _ = server.child.wait().await;
    }

    pub(crate) fn snapshot(&self) -> Vec<crate::top::Server> {
        self.servers.iter().map(|s| crate::top::Server {
            pid: s.pgid as u32,
            port: s.port,
            leases: s.leases,
            idle_secs: s.idle_since.map(|t| t.elapsed().as_secs()),
        }).collect()
    }

    pub(crate) async fn shutdown(&mut self) {
        self.closed = true;
        while !self.servers.is_empty() {
            self.remove(0).await;
        }
    }

    pub(crate) async fn sweep(&mut self) -> bool {
        for i in (0..self.servers.len()).rev() {
            let server = &mut self.servers[i];
            if server.idle_since.is_some_and(|t| t.elapsed() >= self.idle)
                || matches!(server.child.try_wait(), Ok(Some(_)))
            {
                self.remove(i).await;
            }
        }
        !self.servers.is_empty()
    }

    fn allocate(&self, endpoint: &Endpoint) -> anyhow::Result<u16> {
        // A server can be starting and not listening yet. Reserve its number in the pool too.
        let host = if endpoint.host == "[::1]" {
            "::1"
        } else {
            "127.0.0.1"
        };
        for _ in 0..16 {
            let listener = std::net::TcpListener::bind((host, 0))?;
            let port = listener.local_addr()?.port();
            if endpoint.host == "localhost" {
                match std::net::TcpListener::bind(("::1", port)) {
                    Ok(_v6) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => continue,
                    Err(_) => {}
                }
            }
            drop(listener);
            if !self.servers.iter().any(|s| s.port == port) {
                return Ok(port);
            }
        }
        anyhow::bail!("could not allocate a free webServer port")
    }

    async fn acquire(
        &mut self,
        request: Request,
        endpoint: &Endpoint,
        probed: Option<(u64, bool)>,
    ) -> anyhow::Result<AcquireDecision> {
        anyhow::ensure!(!self.closed, "daemon shutting down");
        self.sweep().await;
        // Keep only a fingerprint, never a second long-lived copy of the runner's
        // environment. The BTreeMap gives stable ordering. Each run probes its own path.
        let key: [u8; 32] = Sha256::digest(rmp_serde::to_vec(&(
            &request.cwd,
            &request.command,
            &request.env,
            endpoint.address(endpoint.port).origin,
        ))?)
        .into();
        if let Some(server) = self.servers.iter_mut().find(|s| s.key == key) {
            let reused_idle = server.idle_since.is_some();
            server.leases += 1;
            server.idle_since = None;
            return Ok(AcquireDecision::Granted {
                id: Some(server.id),
                address: endpoint.address(server.port),
                reused_idle,
            });
        }
        if endpoint.port != 0 {
            anyhow::ensure!(
                !self.servers.iter().any(|s| s.port == endpoint.port),
                "webServer port {} belongs to a different managed server. Use port 0 for automatic allocation",
                endpoint.port
            );
            let Some((epoch, occupied)) = probed.filter(|(ep, _)| *ep == self.mutation_epoch)
            else {
                return Ok(AcquireDecision::NeedsFixedPortProbe {
                    epoch: self.mutation_epoch,
                });
            };
            let _ = epoch;
            if occupied {
                anyhow::ensure!(
                    request.reuse_existing,
                    "webServer port {} is already in use",
                    endpoint.port
                );
                return Ok(AcquireDecision::Granted {
                    id: None,
                    address: endpoint.address(endpoint.port),
                    reused_idle: false,
                });
            }
        }
        if self.servers.len() >= self.limit {
            let oldest = self
                .servers
                .iter()
                .enumerate()
                .filter_map(|(i, s)| Some((s.idle_since?, i)))
                .min();
            let Some((_, i)) = oldest else {
                anyhow::bail!(
                    "all {} webServer slots are busy (daemon.max_web_servers)",
                    self.limit
                );
            };
            self.remove(i).await;
        }
        let port = if endpoint.port == 0 {
            self.allocate(endpoint)?
        } else {
            endpoint.port
        };
        self.next_id += 1;
        self.mutation_epoch += 1;
        self.servers.push(Server::spawn(
            &self.dir,
            self.next_id,
            request,
            key,
            endpoint,
            port,
        )?);
        Ok(AcquireDecision::Granted {
            id: Some(self.next_id),
            address: endpoint.address(port),
            reused_idle: false,
        })
    }

    async fn release(&mut self, id: u64, keep_warm: bool) {
        let Some(i) = self.servers.iter().position(|s| s.id == id) else {
            return;
        };
        let server = &mut self.servers[i];
        server.leases -= 1;
        if server.leases == 0 {
            if keep_warm && !self.idle.is_zero() {
                server.idle_since = Some(Instant::now());
            } else {
                self.remove(i).await;
            }
        }
    }
}

async fn acquire(
    state: &DaemonState,
    mut req: Request,
) -> anyhow::Result<(Endpoint, Option<u64>, Address, bool)> {
    let endpoint = Endpoint::parse(&req.url)?;
    if endpoint.port == 0 {
        req.env.remove(std::ffi::OsStr::new("PORT"));
    }
    // Check managed entries under the lock first so a releasing managed server on a
    // fixed port cannot race with an unlocked TCP occupancy probe.
    let mut probed: Option<(u64, bool)> = None;
    for _ in 0..4 {
        let decision = state
            .web_servers
            .lock()
            .await
            .acquire(req.clone(), &endpoint, probed)
            .await?;
        match decision {
            AcquireDecision::Granted {
                id,
                address,
                reused_idle,
            } => return Ok((endpoint, id, address, reused_idle)),
            AcquireDecision::NeedsFixedPortProbe { epoch } => {
                let occupied = matches!(
                    timeout(Duration::from_millis(500), endpoint.connect(endpoint.port)).await,
                    Ok(Ok(_))
                );
                probed = Some((epoch, occupied));
            }
        }
    }
    anyhow::bail!("webServer port {} state kept changing during startup", endpoint.port)
}

async fn wait_ready(
    state: &DaemonState,
    id: Option<u64>,
    endpoint: &Endpoint,
    port: u16,
) -> anyhow::Result<()> {
    let mut ready = false;
    loop {
        if let Some(id) = id {
            let mut pool = state.web_servers.lock().await;
            let Some(i) = pool.servers.iter().position(|s| s.id == id) else {
                anyhow::bail!("webServer exited before it was ready");
            };
            if let Some(status) = pool.servers[i].child.try_wait()? {
                pool.remove(i).await;
                anyhow::bail!("webServer exited before it was ready ({status})");
            }
        }
        if ready {
            return Ok(());
        }
        if timeout(Duration::from_secs(2), endpoint.ready(port))
            .await
            .unwrap_or(false)
        {
            // A competing listener can answer while the child is still exiting
            // with EADDRINUSE. Recheck the group leader before granting the lease.
            ready = true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

pub(crate) async fn serve(mut stream: UnixStream, state: Arc<DaemonState>) {
    if !stream
        .peer_cred()
        .is_ok_and(|p| p.uid() == unsafe { libc::geteuid() })
    {
        return;
    }
    let Ok(Ok(Some(req))) = timeout(
        Duration::from_secs(10),
        read_frame::<_, Request>(&mut stream, MsgPack),
    )
    .await
    else {
        return;
    };
    state.touch_activity().await;
    let started = Instant::now();
    for attempt in 0..3 {
        let ms = req
            .timeout_ms
            .saturating_sub(started.elapsed().as_millis() as u64);
        let mut byte = [0];
        let (endpoint, id, address, reused_idle) = match acquire(&state, req.clone()).await {
            Ok(acquired) => acquired,
            Err(err) => {
                let _ = write_frame(&mut stream, MsgPack, &Reply::Err(err.to_string())).await;
                return;
            }
        };
        let dynamic = address.dynamic;
        let port = address.port;
        let ready = tokio::select! {
            _ = stream.read(&mut byte) => None,
            res = timeout(Duration::from_millis(ms), wait_ready(&state, id, &endpoint, address.port)) => {
                Some(match res {
                    Ok(Ok(())) => Ok(address),
                    Ok(Err(err)) => Err(err.to_string()),
                    Err(_) => Err(format!("webServer did not become reachable at {} within {ms}ms", address.origin)),
                })
            }
        };
        // Retry if a warm-idle server died right as we reused it, or if a dynamic launch lost
        // its port to another listener. Concurrent waiters rejoin through normal pool lookup.
        if attempt < 2
            && matches!(&ready, Some(Err(_)))
            && started.elapsed() < Duration::from_millis(req.timeout_ms)
            && (reused_idle
                || (dynamic
                    && matches!(
                        timeout(Duration::from_millis(100), endpoint.connect(port)).await,
                        Ok(Ok(_))
                    )))
        {
            if let Some(id) = id {
                state.web_servers.lock().await.release(id, false).await;
            }
            continue;
        }
        let mut keep_warm = false;
        if let Some(reply) = ready {
            if write_frame(&mut stream, MsgPack, &reply).await.is_ok() && reply.is_ok() {
                keep_warm = dynamic;
                let _ = stream.read(&mut byte).await;
            }
        }
        if let Some(id) = id {
            state.web_servers.lock().await.release(id, keep_warm).await;
        }
        state.touch_activity().await;
        break;
    }
}
