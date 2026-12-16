use std::collections::HashMap;
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use playright_engine::EngineError;
use playright_protocol::ErrorCode;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::unix::AsyncFd;
use tokio::io::Interest;
use tokio::sync::{broadcast, mpsc, oneshot, Mutex};
use tracing::{debug, warn};

use crate::launcher::{build_chromium_args, ChromiumLaunchConfig};

#[derive(Debug, Clone, Deserialize)]
struct CdpIncoming {
    #[serde(default)]
    id: Option<u64>,
    #[serde(default, rename = "sessionId")]
    session_id: Option<String>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    params: Option<Value>,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    error: Option<CdpErrorObj>,
}

#[derive(Debug, Clone, Deserialize)]
struct CdpErrorObj {
    code: i64,
    message: String,
}

#[derive(Debug, Clone)]
pub struct CdpEvent {
    pub session_id: Option<String>,
    pub method: String,
    pub params: Value,
}

#[derive(Debug, Serialize)]
struct CdpOutgoing<'a> {
    id: u64,
    method: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "sessionId")]
    session_id: Option<&'a str>,
}

pub type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, EngineError>>>>>;

/// Per CDP session: the main frame's id and its URL after the latest navigation, with its
/// `next_url_seq` number. Kept by the reader before any later reply resolves.
#[derive(Default)]
struct MainFrameUrl {
    frame_id: Option<String>,
    url: Option<(String, u64)>,
}

type UrlMap = Arc<std::sync::Mutex<HashMap<String, MainFrameUrl>>>;

fn record_main_frame_url(urls: &UrlMap, session_id: Option<&str>, method: &str, params: &Value) {
    let Some(sid) = session_id else {
        if method == "Target.detachedFromTarget" {
            if let Some(gone) = params["sessionId"].as_str() {
                urls.lock().unwrap_or_else(|e| e.into_inner()).remove(gone);
            }
        }
        return;
    };
    let set = |entry: &mut MainFrameUrl, url: String| {
        if entry.url.as_ref().map(|(u, _)| u.as_str()) != Some(url.as_str()) {
            entry.url = Some((url, playright_engine::next_url_seq()));
        }
    };
    match method {
        "Page.frameNavigated" if params["frame"]["parentId"].is_null() => {
            let url = params["frame"]["url"].as_str().unwrap_or_default();
            let fragment = params["frame"]["urlFragment"].as_str().unwrap_or_default();
            let mut map = urls.lock().unwrap_or_else(|e| e.into_inner());
            let entry = map.entry(sid.to_string()).or_default();
            entry.frame_id = params["frame"]["id"].as_str().map(ToString::to_string);
            set(entry, format!("{url}{fragment}"));
        }
        "Page.navigatedWithinDocument" => {
            let mut map = urls.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = map.get_mut(sid) {
                if entry.frame_id.is_some() && entry.frame_id.as_deref() == params["frameId"].as_str() {
                    if let Some(url) = params["url"].as_str() {
                        set(entry, url.to_string());
                    }
                }
            }
        }
        _ => {}
    }
}

pub struct CdpConnection {
    next_id: AtomicU64,
    write_tx: mpsc::UnboundedSender<Vec<u8>>,
    pending: PendingMap,
    events_tx: broadcast::Sender<CdpEvent>,
    main_frame_urls: UrlMap,
    alive: Arc<AtomicBool>,
    child_pid: u32,
    child: Mutex<Option<Child>>,
}

impl CdpConnection {
    pub fn spawn(cfg: &ChromiumLaunchConfig) -> Result<Arc<Self>, EngineError> {
        std::fs::create_dir_all(&cfg.user_data_dir).map_err(|e| {
            EngineError::Internal(format!(
                "failed to create Chromium user-data-dir {}: {e}",
                cfg.user_data_dir.display()
            ))
        })?;

        let (child_read_fd, parent_write_fd) = create_pipe()?;
        let (parent_read_fd, child_write_fd) = create_pipe()?;

        let mut cmd = Command::new(&cfg.binary_path);
        cmd.args(build_chromium_args(cfg))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for (k, v) in &cfg.env {
            cmd.env(k, v);
        }

        let child_in_raw = child_read_fd.as_raw_fd();
        let child_out_raw = child_write_fd.as_raw_fd();
        let max_fd = unsafe {
            let mut rl: libc::rlimit = std::mem::zeroed();
            if libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) == 0 && rl.rlim_cur > 0 {
                rl.rlim_cur.clamp(256, 4096) as libc::c_int
            } else {
                1024
            }
        };

        // Safety: runs in forked child immediately before exec(). Only uses async-signal-safe syscalls.
        unsafe {
            cmd.pre_exec(move || {
                let mut r_fd = child_in_raw;
                let mut w_fd = child_out_raw;

                // Prevent collision if pipe descriptors happened to land on 3 or 4.
                if r_fd == 3 || r_fd == 4 {
                    r_fd = dup_above_4(r_fd)?;
                }
                if w_fd == 3 || w_fd == 4 {
                    w_fd = dup_above_4(w_fd)?;
                }

                if libc::dup2(r_fd, 3) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::dup2(w_fd, 4) < 0 {
                    return Err(std::io::Error::last_os_error());
                }

                // Clear FD_CLOEXEC on 3 and 4 so Chrome inherits both debugging pipe endpoints.
                if libc::fcntl(3, libc::F_SETFD, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::fcntl(4, libc::F_SETFD, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }

                if r_fd != child_in_raw && r_fd > 4 {
                    libc::close(r_fd);
                }
                if w_fd != child_out_raw && w_fd > 4 {
                    libc::close(w_fd);
                }
                for fd in 5..max_fd {
                    let _ = libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                }
                Ok(())
            });
        }

        let child = cmd.spawn().map_err(|e| {
            EngineError::coded(
                ErrorCode::EngineUnavailable,
                format!("failed to spawn Chromium {}: {e}", cfg.binary_path.display()),
                false,
            )
        })?;
        let child_pid = child.id();

        // Drop child pipe ends in parent immediately.
        drop(child_read_fd);
        drop(child_write_fd);

        set_nonblocking(parent_read_fd.as_raw_fd())?;
        set_nonblocking(parent_write_fd.as_raw_fd())?;

        // Safety: OwnedFd owns the descriptors exclusively until AsyncFd is dropped.
        let read_async =
            unsafe { AsyncFd::register_with_interest(parent_read_fd, Interest::READABLE) }
                .map_err(|e| EngineError::Internal(format!("AsyncFd read setup failed: {e}")))?;
        let write_async =
            unsafe { AsyncFd::register_with_interest(parent_write_fd, Interest::WRITABLE) }
                .map_err(|e| EngineError::Internal(format!("AsyncFd write setup failed: {e}")))?;

        let (write_tx, write_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (events_tx, _) = broadcast::channel::<CdpEvent>(2048);
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let main_frame_urls: UrlMap = Arc::default();
        let alive = Arc::new(AtomicBool::new(true));

        let conn = Arc::new(Self {
            next_id: AtomicU64::new(1),
            write_tx,
            pending: pending.clone(),
            events_tx: events_tx.clone(),
            main_frame_urls: main_frame_urls.clone(),
            alive: alive.clone(),
            child_pid,
            child: Mutex::new(Some(child)),
        });

        tokio::spawn(writer_loop(
            write_async,
            write_rx,
            pending.clone(),
            alive.clone(),
        ));
        tokio::spawn(reader_loop(read_async, pending, events_tx, main_frame_urls, alive));

        Ok(conn)
    }

    pub fn pid(&self) -> u32 {
        self.child_pid
    }

    pub fn is_alive(&self) -> bool {
        if !self.alive.load(Ordering::Relaxed) {
            return false;
        }
        if let Ok(mut guard) = self.child.try_lock() {
            if let Some(child) = guard.as_mut() {
                if let Ok(Some(_)) = child.try_wait() {
                    let _ = guard.take();
                    self.alive.store(false, Ordering::SeqCst);
                    return false;
                }
            }
        }
        #[cfg(unix)]
        {
            let pid = self.child_pid as i32;
            if pid > 1 {
                let rc = unsafe { libc::kill(pid, 0) };
                if rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                    self.alive.store(false, Ordering::SeqCst);
                    return false;
                }
            }
        }
        true
    }

    /// Main-frame URL of the page attached as `session_id`, after its latest navigation.
    pub fn main_frame_url(&self, session_id: &str) -> Option<(String, u64)> {
        self.main_frame_urls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .and_then(|e| e.url.clone())
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<CdpEvent> {
        self.events_tx.subscribe()
    }

    pub async fn call(
        &self,
        session_id: Option<&str>,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, EngineError> {
        self.call_with_timeout(session_id, method, params, Duration::from_secs(30))
            .await
    }

    pub async fn call_with_timeout(
        &self,
        session_id: Option<&str>,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, EngineError> {
        if !self.is_alive() {
            return Err(EngineError::Disconnected(
                "Chromium CDP pipe is closed".to_string(),
            ));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let msg = CdpOutgoing {
            id,
            method,
            params,
            session_id,
        };
        let mut bytes = serde_json::to_vec(&msg)
            .map_err(|e| EngineError::Internal(format!("CDP serialize error: {e}")))?;
        bytes.push(0);

        let (tx, rx) = oneshot::channel();
        {
            self.pending.lock().await.insert(id, tx);
        }

        if self.write_tx.send(bytes).is_err() {
            self.pending.lock().await.remove(&id);
            return Err(EngineError::Disconnected(
                "CDP writer task exited".to_string(),
            ));
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(EngineError::Disconnected(
                "CDP connection dropped while awaiting reply".to_string(),
            )),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                Err(EngineError::Internal(format!("CDP call timed out: {method}")))
            }
        }
    }

    pub async fn shutdown(&self) {
        self.alive.store(false, Ordering::Relaxed);
        if let Some(mut child) = self.child.lock().await.take() {
            let _ = child.kill();
            let _ = tokio::task::spawn_blocking(move || {
                let _ = child.wait();
            })
            .await;
        }
        fail_all_pending(&self.pending).await;
    }
}

impl Drop for CdpConnection {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Relaxed);
        if let Ok(mut guard) = self.child.try_lock() {
            if let Some(mut child) = guard.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

async fn writer_loop(
    write_fd: AsyncFd<OwnedFd>,
    mut rx: mpsc::UnboundedReceiver<Vec<u8>>,
    pending: PendingMap,
    alive: Arc<AtomicBool>,
) {
    while let Some(msg) = rx.recv().await {
        let mut offset = 0usize;
        while offset < msg.len() {
            let mut guard = match write_fd.writable().await {
                Ok(g) => g,
                Err(_) => {
                    alive.store(false, Ordering::Relaxed);
                    fail_all_pending(&pending).await;
                    return;
                }
            };
            let n = unsafe {
                libc::write(
                    guard.get_inner().as_raw_fd(),
                    msg[offset..].as_ptr() as *const libc::c_void,
                    msg.len() - offset,
                )
            };
            if n > 0 {
                offset += n as usize;
            } else {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                if err.kind() == std::io::ErrorKind::WouldBlock {
                    guard.clear_ready();
                } else {
                    warn!("CDP pipe write failed: {err}");
                    alive.store(false, Ordering::Relaxed);
                    fail_all_pending(&pending).await;
                    return;
                }
            }
        }
    }
}

async fn reader_loop(
    read_fd: AsyncFd<OwnedFd>,
    pending: PendingMap,
    events_tx: broadcast::Sender<CdpEvent>,
    main_frame_urls: UrlMap,
    alive: Arc<AtomicBool>,
) {
    let mut buf = Vec::with_capacity(64 * 1024);
    let mut chunk = vec![0u8; 32 * 1024];

    loop {
        let mut guard = match read_fd.readable().await {
            Ok(g) => g,
            Err(_) => break,
        };

        loop {
            let n = unsafe {
                libc::read(
                    guard.get_inner().as_raw_fd(),
                    chunk.as_mut_ptr() as *mut libc::c_void,
                    chunk.len(),
                )
            };
            if n > 0 {
                // Only scan new bytes. A large response can span hundreds of pipe reads.
                let mut unread = &chunk[..n as usize];
                while let Some(end) = unread.iter().position(|&b| b == 0) {
                    buf.extend_from_slice(&unread[..end]);
                    if !buf.is_empty() {
                        dispatch_incoming(&buf, &pending, &events_tx, &main_frame_urls).await;
                        buf.clear();
                    }
                    unread = &unread[end + 1..];
                }
                buf.extend_from_slice(unread);
            } else if n == 0 {
                debug!("CDP pipe reached EOF");
                alive.store(false, Ordering::Relaxed);
                fail_all_pending(&pending).await;
                return;
            } else {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                if err.kind() == std::io::ErrorKind::WouldBlock {
                    guard.clear_ready();
                    break;
                }
                warn!("CDP pipe read error: {err}");
                alive.store(false, Ordering::Relaxed);
                fail_all_pending(&pending).await;
                return;
            }
        }
    }
    alive.store(false, Ordering::Relaxed);
    fail_all_pending(&pending).await;
}

async fn fail_all_pending(pending: &PendingMap) {
    let mut map = pending.lock().await;
    for (_, tx) in map.drain() {
        let _ = tx.send(Err(EngineError::Disconnected(
            "Chromium disconnected".to_string(),
        )));
    }
}

async fn dispatch_incoming(
    slice: &[u8],
    pending: &PendingMap,
    events_tx: &broadcast::Sender<CdpEvent>,
    main_frame_urls: &UrlMap,
) {
    let Ok(msg) = serde_json::from_slice::<CdpIncoming>(slice) else {
        return;
    };

    if let Some(id) = msg.id {
        let tx = pending.lock().await.remove(&id);
        if let Some(tx) = tx {
            let res = if let Some(err) = msg.error {
                Err(map_cdp_error(err.code, err.message))
            } else {
                Ok(msg.result.unwrap_or(Value::Null))
            };
            let _ = tx.send(res);
        }
    } else if let Some(method) = msg.method {
        let params = msg.params.unwrap_or(Value::Null);
        record_main_frame_url(main_frame_urls, msg.session_id.as_deref(), &method, &params);
        let _ = events_tx.send(CdpEvent {
            session_id: msg.session_id,
            method,
            params,
        });
    }
}

fn map_cdp_error(code: i64, message: String) -> EngineError {
    if message.contains("Cannot find context") || message.contains("No node with given id") {
        EngineError::coded(ErrorCode::StaleRef, format!("CDP {code}: {message}"), true)
    } else {
        EngineError::Internal(format!("CDP {code}: {message}"))
    }
}

fn create_pipe() -> Result<(OwnedFd, OwnedFd), EngineError> {
    let mut fds = [0 as RawFd; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(EngineError::Internal(format!(
            "pipe() failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    unsafe {
        libc::fcntl(fds[0], libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(fds[1], libc::F_SETFD, libc::FD_CLOEXEC);
        Ok((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])))
    }
}

fn set_nonblocking(fd: RawFd) -> Result<(), EngineError> {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 {
            return Err(EngineError::Internal(format!(
                "fcntl F_GETFL failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        if libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(EngineError::Internal(format!(
                "fcntl F_SETFL failed: {}",
                std::io::Error::last_os_error()
            )));
        }
    }
    Ok(())
}

unsafe fn dup_above_4(fd: RawFd) -> Result<RawFd, std::io::Error> {
    let new_fd = libc::fcntl(fd, libc::F_DUPFD, 5);
    if new_fd < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(new_fd)
    }
}
