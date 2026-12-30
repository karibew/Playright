//! NUL-delimited FD 3 / FD 4 JSON-RPC pipe transport for Playwright's patched Linux WebKit
//! (`--inspector-pipe`), implementing Playwright's 3-tier routing (Browser -> PageProxy -> Target
//! -> Worker) with early-event buffering and in-order main-frame URL stamping.

use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use playright_engine::EngineError;
use playright_protocol::ErrorCode;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::unix::AsyncFd;
use tokio::io::Interest;
use tokio::sync::{mpsc, oneshot, Notify};
use tracing::{debug, warn};

/// Playwright's sentinel message ID for graceful browser shutdown (`wkConnection.js`).
const BROWSER_CLOSE_MESSAGE_ID: i64 = -9999;

const INITIAL_READ_BUF_CAP: usize = 64 * 1024;
const MAX_INSPECTOR_FRAME_BYTES: usize = 64 * 1024 * 1024;
const MAX_EARLY_PROXY_EVENTS: usize = 512;
const MAX_UNSUBSCRIBED_PROXIES: usize = 64;
const MAX_STDERR_BYTES: usize = 8192;
const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub(crate) struct WkEvent {
    pub(crate) page_proxy_id: Option<String>,
    pub(crate) target_id: Option<String>,
    pub(crate) method: String,
    pub(crate) params: Value,
}

#[derive(Debug, Deserialize)]
struct WkIncoming {
    #[serde(default)]
    id: Option<i64>,
    #[serde(default, rename = "pageProxyId")]
    page_proxy_id: Option<String>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    params: Option<Value>,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    error: Option<WkErrorObj>,
}

#[derive(Debug, Deserialize)]
struct WkInnerIncoming {
    #[serde(default)]
    id: Option<i64>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    params: Option<Value>,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    error: Option<WkErrorObj>,
}

#[derive(Debug, Deserialize)]
struct WkErrorObj {
    #[serde(default)]
    code: i64,
    #[serde(default)]
    message: String,
}

#[derive(Debug, Serialize)]
struct WkOutgoing<'a> {
    id: i64,
    method: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "pageProxyId")]
    page_proxy_id: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PendingScope {
    Browser,
    PageProxy(String),
    Target {
        page_proxy_id: String,
        target_id: String,
    },
    Worker {
        page_proxy_id: String,
        target_id: String,
        worker_id: String,
    },
}

struct PendingEntry {
    scope: PendingScope,
    tx: oneshot::Sender<Result<Value, EngineError>>,
}

type PendingMap = Arc<std::sync::Mutex<HashMap<u64, PendingEntry>>>;
type TunnelLinkMap = Arc<std::sync::Mutex<HashMap<u64, u64>>>;

/// RAII cleanup guard ensuring cancelled `call_*` futures never leak `pending` or `tunnel_links`
/// map entries when dropped (for example inside `tokio::select!`).
struct PendingGuard<'a> {
    pending: &'a PendingMap,
    tunnel_links: &'a TunnelLinkMap,
    pending_id: u64,
    tunnel_ids: [Option<u64>; 2],
}

impl<'a> PendingGuard<'a> {
    fn new(
        pending: &'a PendingMap,
        tunnel_links: &'a TunnelLinkMap,
        pending_id: u64,
        tunnel_ids: [Option<u64>; 2],
    ) -> Self {
        Self {
            pending,
            tunnel_links,
            pending_id,
            tunnel_ids,
        }
    }
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.pending_id);
        if self.tunnel_ids.iter().any(Option::is_some) {
            let mut links = self.tunnel_links.lock().unwrap_or_else(|e| e.into_inner());
            for tid in self.tunnel_ids.into_iter().flatten() {
                links.remove(&tid);
            }
        }
    }
}

fn kill_and_reap_child(mut child: Child) {
    let pid = child.id();
    if pid > 1 {
        // SAFETY: `child` was placed in its own process group (`setpgid(0, 0)` in `pre_exec`),
        // so signalling `-pid` targets only the WebKit helper process group.
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

struct ChildSpawnGuard(Option<Child>);

impl Drop for ChildSpawnGuard {
    fn drop(&mut self) {
        if let Some(child) = self.0.take() {
            kill_and_reap_child(child);
        }
    }
}

#[derive(Default)]
struct MainFrameUrl {
    frame_id: Option<String>,
    url: Option<(String, u64)>,
}

type UrlMap = Arc<std::sync::Mutex<HashMap<String, MainFrameUrl>>>;

#[derive(Default)]
struct ProxySubscribers {
    subscribers: Vec<mpsc::UnboundedSender<WkEvent>>,
    early_events: VecDeque<WkEvent>,
    ever_subscribed: bool,
}

#[derive(Default)]
struct DemuxInner {
    closed: bool,
    proxies: HashMap<String, ProxySubscribers>,
    unsubscribed_order: VecDeque<String>,
    browser_subscribers: Vec<mpsc::UnboundedSender<WkEvent>>,
}

#[derive(Default)]
struct WkEventDemux {
    inner: std::sync::Mutex<DemuxInner>,
}

fn fan_out_event(subscribers: &mut Vec<mpsc::UnboundedSender<WkEvent>>, ev: WkEvent) {
    subscribers.retain(|tx| !tx.is_closed());
    match subscribers.as_slice() {
        [] => {}
        [only] => {
            if only.send(ev).is_err() {
                subscribers.clear();
            }
        }
        _ => {
            let last_idx = subscribers.len() - 1;
            let mut idx = 0;
            let mut ev_opt = Some(ev);
            subscribers.retain(|tx| {
                let item = if idx == last_idx {
                    ev_opt.take().expect("last subscriber event")
                } else {
                    ev_opt.as_ref().expect("subscriber event").clone()
                };
                idx += 1;
                tx.send(item).is_ok()
            });
        }
    }
}

impl WkEventDemux {
    fn ensure_pre_registered_locked(inner: &mut DemuxInner, page_proxy_id: &str) {
        if inner.closed || page_proxy_id.is_empty() || inner.proxies.contains_key(page_proxy_id) {
            return;
        }
        while inner.unsubscribed_order.len() >= MAX_UNSUBSCRIBED_PROXIES {
            let Some(oldest) = inner.unsubscribed_order.pop_front() else {
                break;
            };
            if inner
                .proxies
                .get(&oldest)
                .is_some_and(|b| !b.ever_subscribed && b.subscribers.is_empty())
            {
                inner.proxies.remove(&oldest);
            }
        }
        inner
            .proxies
            .insert(page_proxy_id.to_string(), ProxySubscribers::default());
        inner.unsubscribed_order.push_back(page_proxy_id.to_string());
    }

    fn pre_register_page_proxy(&self, page_proxy_id: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::ensure_pre_registered_locked(&mut inner, page_proxy_id);
    }

    fn subscribe_page_proxy(&self, page_proxy_id: &str) -> mpsc::UnboundedReceiver<WkEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.closed {
            return rx;
        }
        let bucket = inner.proxies.entry(page_proxy_id.to_string()).or_default();
        bucket.subscribers.retain(|existing| !existing.is_closed());
        if !bucket.ever_subscribed {
            bucket.ever_subscribed = true;
            for ev in bucket.early_events.drain(..) {
                let _ = tx.send(ev);
            }
        }
        bucket.subscribers.push(tx);
        rx
    }

    fn subscribe_browser(&self) -> mpsc::UnboundedReceiver<WkEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.closed {
            return rx;
        }
        inner
            .browser_subscribers
            .retain(|existing| !existing.is_closed());
        inner.browser_subscribers.push(tx);
        rx
    }

    fn remove_page_proxy(&self, page_proxy_id: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.proxies.remove(page_proxy_id);
    }

    fn close_all(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.closed = true;
        inner.proxies.clear();
        inner.unsubscribed_order.clear();
        inner.browser_subscribers.clear();
    }

    fn route_event(&self, ev: WkEvent) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.closed {
            return;
        }

        if ev.page_proxy_id.is_none() && ev.method == "Playwright.pageProxyCreated" {
            if let Some(ppid) = ev.params["pageProxyId"].as_str() {
                Self::ensure_pre_registered_locked(&mut inner, ppid);
            }
        }

        match ev.page_proxy_id.as_deref() {
            Some(ppid) => {
                let ppid_owned = ppid.to_string();
                let should_prune = if let Some(bucket) = inner.proxies.get_mut(&ppid_owned) {
                    if !bucket.ever_subscribed {
                        if bucket.early_events.len() < MAX_EARLY_PROXY_EVENTS {
                            bucket.early_events.push_back(ev);
                        }
                        false
                    } else {
                        fan_out_event(&mut bucket.subscribers, ev);
                        bucket.subscribers.is_empty()
                    }
                } else {
                    false
                };
                if should_prune {
                    inner.proxies.remove(&ppid_owned);
                }
            }
            None => {
                fan_out_event(&mut inner.browser_subscribers, ev);
            }
        }
    }
}

enum OutgoingWire {
    Json(Vec<u8>),
    Close(Option<oneshot::Sender<()>>),
}

pub(crate) struct WkConnection {
    next_id: AtomicU64,
    write_tx: mpsc::UnboundedSender<OutgoingWire>,
    pending: PendingMap,
    tunnel_links: TunnelLinkMap,
    demux: Arc<WkEventDemux>,
    main_frame_urls: UrlMap,
    alive: Arc<AtomicBool>,
    disconnect_notify: Arc<Notify>,
    recent_stderr: Arc<std::sync::Mutex<String>>,
    child_pid: u32,
    child: std::sync::Mutex<Option<Child>>,
}

impl WkConnection {
    pub(crate) fn spawn(binary_path: &Path, headless: bool) -> Result<Arc<Self>, EngineError> {
        let (child_read_fd, parent_write_fd) = create_pipe()?;
        let (parent_read_fd, child_write_fd) = create_pipe()?;

        let mut args = vec!["--inspector-pipe".to_string()];
        if headless {
            args.push("--headless".to_string());
        }
        args.push("--no-startup-window".to_string());

        let mut cmd = Command::new(binary_path);
        cmd.args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        // Never leak daemon or external CDP secrets into spawned browser subprocesses.
        for var in [
            "PLAYRIGHT_DAEMON_TOKEN",
            "PLAYRIGHT_DAEMON_TOKEN_FILE",
            "PLAYRIGHT_REMOTE_TOKEN",
            "PLAYRIGHT_REMOTE_TOKEN_FILE",
            "PLAYRIGHT_CDP_HEADERS_JSON",
            "PLAYRIGHT_CDP_ENDPOINT",
        ] {
            cmd.env_remove(var);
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

        // Safety: runs in forked child immediately before exec(). Uses only async-signal-safe syscalls.
        unsafe {
            cmd.pre_exec(move || {
                // Place pw_run.sh + MiniBrowser/WPE children in their own process group for clean reaping.
                let _ = libc::setpgid(0, 0);

                let mut r_fd = child_in_raw;
                let mut w_fd = child_out_raw;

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

                // Clear FD_CLOEXEC on 3 and 4 so pw_run.sh and MiniBrowser inherit both pipe ends.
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

        let mut child = cmd.spawn().map_err(|e| {
            EngineError::coded(
                ErrorCode::EngineUnavailable,
                format!(
                    "failed to spawn Linux WebKit {}: {e}",
                    binary_path.display()
                ),
                false,
            )
        })?;
        let child_pid = child.id();

        let recent_stderr = Arc::new(std::sync::Mutex::new(String::new()));
        if let Some(mut stderr) = child.stderr.take() {
            let stderr_buf = Arc::clone(&recent_stderr);
            std::thread::Builder::new()
                .name("wk-stderr".to_string())
                .spawn(move || {
                    let mut chunk = [0u8; 2048];
                    loop {
                        match stderr.read(&mut chunk) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                let text = String::from_utf8_lossy(&chunk[..n]);
                                let mut guard = stderr_buf.lock().unwrap_or_else(|e| e.into_inner());
                                guard.push_str(&text);
                                if guard.len() > MAX_STDERR_BYTES {
                                    let drain_to = guard.len() - MAX_STDERR_BYTES;
                                    let mut cut = drain_to;
                                    while cut < guard.len() && !guard.is_char_boundary(cut) {
                                        cut += 1;
                                    }
                                    guard.drain(..cut);
                                }
                            }
                        }
                    }
                })
                .ok();
        }

        // Drop child pipe ends in parent immediately.
        drop(child_read_fd);
        drop(child_write_fd);

        // Guard `child` so any post-spawn setup error kills and reaps the process group.
        let mut child_guard = ChildSpawnGuard(Some(child));

        set_nonblocking(parent_read_fd.as_raw_fd())?;
        set_nonblocking(parent_write_fd.as_raw_fd())?;

        // Safety: OwnedFd owns the descriptors exclusively until AsyncFd is dropped.
        let read_async =
            unsafe { AsyncFd::register_with_interest(parent_read_fd, Interest::READABLE) }
                .map_err(|e| EngineError::Internal(format!("AsyncFd read setup failed: {e}")))?;
        let write_async =
            unsafe { AsyncFd::register_with_interest(parent_write_fd, Interest::WRITABLE) }
                .map_err(|e| EngineError::Internal(format!("AsyncFd write setup failed: {e}")))?;

        let (write_tx, write_rx) = mpsc::unbounded_channel::<OutgoingWire>();
        let demux = Arc::new(WkEventDemux::default());
        let pending = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let tunnel_links = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let main_frame_urls: UrlMap = Arc::default();
        let alive = Arc::new(AtomicBool::new(true));
        let disconnect_notify = Arc::new(Notify::new());

        let conn = Arc::new(Self {
            next_id: AtomicU64::new(1),
            write_tx,
            pending: Arc::clone(&pending),
            tunnel_links: Arc::clone(&tunnel_links),
            demux: Arc::clone(&demux),
            main_frame_urls: Arc::clone(&main_frame_urls),
            alive: Arc::clone(&alive),
            disconnect_notify: Arc::clone(&disconnect_notify),
            recent_stderr: Arc::clone(&recent_stderr),
            child_pid,
            child: std::sync::Mutex::new(child_guard.0.take()),
        });

        tokio::spawn(writer_loop(
            write_async,
            write_rx,
            Arc::clone(&pending),
            Arc::clone(&demux),
            Arc::clone(&alive),
            Arc::clone(&disconnect_notify),
            Arc::clone(&recent_stderr),
        ));
        tokio::spawn(reader_loop(
            read_async,
            pending,
            tunnel_links,
            demux,
            main_frame_urls,
            alive,
            disconnect_notify,
            recent_stderr,
        ));

        Ok(conn)
    }

    #[cfg(test)]
    pub(crate) fn spawn_mock_for_test() -> (
        Arc<Self>,
        mpsc::UnboundedReceiver<Value>,
        mpsc::UnboundedSender<Value>,
    ) {
        let (client_read_fd, server_write_fd) = create_pipe().expect("pipe 1");
        let (server_read_fd, client_write_fd) = create_pipe().expect("pipe 2");

        set_nonblocking(client_read_fd.as_raw_fd()).expect("nb 1");
        set_nonblocking(client_write_fd.as_raw_fd()).expect("nb 2");
        set_nonblocking(server_read_fd.as_raw_fd()).expect("nb 3");
        set_nonblocking(server_write_fd.as_raw_fd()).expect("nb 4");

        let read_async =
            unsafe { AsyncFd::register_with_interest(client_read_fd, Interest::READABLE) }
                .expect("client read async");
        let write_async =
            unsafe { AsyncFd::register_with_interest(client_write_fd, Interest::WRITABLE) }
                .expect("client write async");
        let srv_read_async =
            unsafe { AsyncFd::register_with_interest(server_read_fd, Interest::READABLE) }
                .expect("server read async");
        let srv_write_async =
            unsafe { AsyncFd::register_with_interest(server_write_fd, Interest::WRITABLE) }
                .expect("server write async");

        let (write_tx, write_rx) = mpsc::unbounded_channel::<OutgoingWire>();
        let demux = Arc::new(WkEventDemux::default());
        let pending = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let tunnel_links = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let main_frame_urls: UrlMap = Arc::default();
        let alive = Arc::new(AtomicBool::new(true));
        let disconnect_notify = Arc::new(Notify::new());
        let recent_stderr = Arc::new(std::sync::Mutex::new(String::new()));

        let conn = Arc::new(Self {
            next_id: AtomicU64::new(1),
            write_tx,
            pending: Arc::clone(&pending),
            tunnel_links: Arc::clone(&tunnel_links),
            demux: Arc::clone(&demux),
            main_frame_urls: Arc::clone(&main_frame_urls),
            alive: Arc::clone(&alive),
            disconnect_notify: Arc::clone(&disconnect_notify),
            recent_stderr: Arc::clone(&recent_stderr),
            child_pid: 0,
            child: std::sync::Mutex::new(None),
        });

        tokio::spawn(writer_loop(
            write_async,
            write_rx,
            Arc::clone(&pending),
            Arc::clone(&demux),
            Arc::clone(&alive),
            Arc::clone(&disconnect_notify),
            Arc::clone(&recent_stderr),
        ));
        tokio::spawn(reader_loop(
            read_async,
            pending,
            tunnel_links,
            demux,
            main_frame_urls,
            alive,
            disconnect_notify,
            recent_stderr,
        ));

        let (incoming_cmd_tx, incoming_cmd_rx) = mpsc::unbounded_channel::<Value>();
        let (outgoing_msg_tx, mut outgoing_msg_rx) = mpsc::unbounded_channel::<Value>();

        tokio::spawn(async move {
            let mut buf = Vec::new();
            let mut chunk = vec![0u8; 16 * 1024];
            loop {
                let Ok(mut guard) = srv_read_async.readable().await else {
                    break;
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
                        let mut unread = &chunk[..n as usize];
                        while let Some(end) = unread.iter().position(|&b| b == 0) {
                            buf.extend_from_slice(&unread[..end]);
                            if let Ok(val) = serde_json::from_slice::<Value>(&buf) {
                                let _ = incoming_cmd_tx.send(val);
                            }
                            buf.clear();
                            unread = &unread[end + 1..];
                        }
                        buf.extend_from_slice(unread);
                    } else if n == 0 {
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
                        return;
                    }
                }
            }
        });

        tokio::spawn(async move {
            while let Some(val) = outgoing_msg_rx.recv().await {
                let Ok(mut bytes) = serde_json::to_vec(&val) else {
                    continue;
                };
                bytes.push(0);
                let mut offset = 0usize;
                while offset < bytes.len() {
                    let Ok(mut guard) = srv_write_async.writable().await else {
                        return;
                    };
                    let n = unsafe {
                        libc::write(
                            guard.get_inner().as_raw_fd(),
                            bytes[offset..].as_ptr() as *const libc::c_void,
                            bytes.len() - offset,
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
                            return;
                        }
                    }
                }
            }
        });

        (conn, incoming_cmd_rx, outgoing_msg_tx)
    }

    pub(crate) fn pid(&self) -> u32 {
        self.child_pid
    }

    pub(crate) fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    pub(crate) fn health_check(&self) -> bool {
        if !self.alive.load(Ordering::Acquire) {
            return false;
        }
        if let Ok(mut guard) = self.child.lock() {
            if let Some(child) = guard.as_mut() {
                match child.try_wait() {
                    Ok(Some(_)) => {
                        self.alive.store(false, Ordering::Release);
                        return false;
                    }
                    Ok(None) => return true,
                    Err(_) => {}
                }
            }
        }
        if self.child_pid == 0 {
            return self.alive.load(Ordering::Acquire);
        }
        // SAFETY: kill with signal 0 only checks process existence.
        unsafe { libc::kill(self.child_pid as libc::pid_t, 0) == 0 }
    }

    pub(crate) fn recent_stderr(&self) -> String {
        self.recent_stderr
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .trim()
            .to_string()
    }

    pub(crate) fn subscribe_browser(&self) -> mpsc::UnboundedReceiver<WkEvent> {
        self.demux.subscribe_browser()
    }

    pub(crate) fn pre_register_page_proxy(&self, page_proxy_id: &str) {
        self.demux.pre_register_page_proxy(page_proxy_id);
    }

    pub(crate) fn subscribe_page_proxy(
        &self,
        page_proxy_id: &str,
    ) -> mpsc::UnboundedReceiver<WkEvent> {
        self.demux.subscribe_page_proxy(page_proxy_id)
    }

    pub(crate) fn remove_page_proxy(&self, page_proxy_id: &str) {
        self.demux.remove_page_proxy(page_proxy_id);
        self.main_frame_urls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(page_proxy_id);
    }

    pub(crate) fn committed_url(&self, page_proxy_id: &str) -> Option<(String, u64)> {
        self.main_frame_urls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(page_proxy_id)
            .and_then(|entry| entry.url.clone())
    }

    pub(crate) fn set_main_frame_id(&self, page_proxy_id: &str, frame_id: &str) {
        let mut map = self
            .main_frame_urls
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(page_proxy_id.to_string()).or_default();
        entry.frame_id = Some(frame_id.to_string());
    }

    fn alloc_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    fn disconnected_error(&self) -> EngineError {
        let stderr = self.recent_stderr();
        if stderr.is_empty() {
            EngineError::Disconnected("Linux WebKit inspector pipe disconnected".to_string())
        } else {
            EngineError::Disconnected(format!(
                "Linux WebKit inspector pipe disconnected (stderr: {stderr})"
            ))
        }
    }

    fn enqueue_wire(&self, payload: &WkOutgoing<'_>) -> Result<(), EngineError> {
        if !self.alive.load(Ordering::Acquire) {
            return Err(self.disconnected_error());
        }
        let mut bytes = serde_json::to_vec(payload)
            .map_err(|e| EngineError::Internal(format!("serialize WebKit message: {e}")))?;
        bytes.push(0);
        self.write_tx
            .send(OutgoingWire::Json(bytes))
            .map_err(|_| self.disconnected_error())
    }

    async fn await_reply(
        &self,
        method: &str,
        rx: oneshot::Receiver<Result<Value, EngineError>>,
        timeout: Duration,
    ) -> Result<Value, EngineError> {
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(self.disconnected_error()),
            Err(_) => Err(EngineError::coded(
                ErrorCode::SettleTimeout,
                format!(
                    "WebKit protocol call '{method}' timed out after {}ms",
                    timeout.as_millis()
                ),
                true,
            )),
        }
    }

    pub(crate) async fn call_browser(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, EngineError> {
        self.call_browser_with_timeout(method, params, DEFAULT_CALL_TIMEOUT)
            .await
    }

    pub(crate) async fn call_browser_with_timeout(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, EngineError> {
        if !self.alive.load(Ordering::Acquire) {
            return Err(self.disconnected_error());
        }
        let id = self.alloc_id();
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                id,
                PendingEntry {
                    scope: PendingScope::Browser,
                    tx,
                },
            );
        let _guard = PendingGuard::new(&self.pending, &self.tunnel_links, id, [None, None]);
        let msg = WkOutgoing {
            id: id as i64,
            method,
            params,
            page_proxy_id: None,
        };
        self.enqueue_wire(&msg)?;
        self.await_reply(method, rx, timeout).await
    }

    pub(crate) async fn call_page_proxy(
        &self,
        page_proxy_id: &str,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, EngineError> {
        self.call_page_proxy_with_timeout(page_proxy_id, method, params, DEFAULT_CALL_TIMEOUT)
            .await
    }

    pub(crate) async fn call_page_proxy_with_timeout(
        &self,
        page_proxy_id: &str,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, EngineError> {
        if !self.alive.load(Ordering::Acquire) {
            return Err(self.disconnected_error());
        }
        let id = self.alloc_id();
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                id,
                PendingEntry {
                    scope: PendingScope::PageProxy(page_proxy_id.to_string()),
                    tx,
                },
            );
        let _guard = PendingGuard::new(&self.pending, &self.tunnel_links, id, [None, None]);
        let msg = WkOutgoing {
            id: id as i64,
            method,
            params,
            page_proxy_id: Some(page_proxy_id),
        };
        self.enqueue_wire(&msg)?;
        self.await_reply(method, rx, timeout).await
    }

    pub(crate) fn send_page_proxy_fire_and_forget(
        &self,
        page_proxy_id: &str,
        method: &str,
        params: Option<Value>,
    ) {
        if !self.alive.load(Ordering::Acquire) {
            return;
        }
        let id = self.alloc_id();
        let msg = WkOutgoing {
            id: id as i64,
            method,
            params,
            page_proxy_id: Some(page_proxy_id),
        };
        let _ = self.enqueue_wire(&msg);
    }

    pub(crate) async fn call_target(
        &self,
        page_proxy_id: &str,
        target_id: &str,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, EngineError> {
        self.call_target_with_timeout(
            page_proxy_id,
            target_id,
            method,
            params,
            DEFAULT_CALL_TIMEOUT,
        )
        .await
    }

    pub(crate) async fn call_target_with_timeout(
        &self,
        page_proxy_id: &str,
        target_id: &str,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, EngineError> {
        if !self.alive.load(Ordering::Acquire) {
            return Err(self.disconnected_error());
        }
        let inner_id = self.alloc_id();
        let outer_id = self.alloc_id();
        let inner_msg = WkOutgoing {
            id: inner_id as i64,
            method,
            params,
            page_proxy_id: None,
        };
        let inner_str = serde_json::to_string(&inner_msg)
            .map_err(|e| EngineError::Internal(format!("serialize target message: {e}")))?;

        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                inner_id,
                PendingEntry {
                    scope: PendingScope::Target {
                        page_proxy_id: page_proxy_id.to_string(),
                        target_id: target_id.to_string(),
                    },
                    tx,
                },
            );
        self.tunnel_links
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(outer_id, inner_id);
        let _guard = PendingGuard::new(
            &self.pending,
            &self.tunnel_links,
            inner_id,
            [Some(outer_id), None],
        );

        let outer_msg = WkOutgoing {
            id: outer_id as i64,
            method: "Target.sendMessageToTarget",
            params: Some(json!({
                "targetId": target_id,
                "message": inner_str,
            })),
            page_proxy_id: Some(page_proxy_id),
        };
        self.enqueue_wire(&outer_msg)?;
        self.await_reply(method, rx, timeout).await
    }

    pub(crate) fn send_target_fire_and_forget(
        &self,
        page_proxy_id: &str,
        target_id: &str,
        method: &str,
        params: Option<Value>,
    ) {
        if !self.alive.load(Ordering::Acquire) {
            return;
        }
        let inner_id = self.alloc_id();
        let outer_id = self.alloc_id();
        let inner_msg = WkOutgoing {
            id: inner_id as i64,
            method,
            params,
            page_proxy_id: None,
        };
        let Ok(inner_str) = serde_json::to_string(&inner_msg) else {
            return;
        };
        let outer_msg = WkOutgoing {
            id: outer_id as i64,
            method: "Target.sendMessageToTarget",
            params: Some(json!({
                "targetId": target_id,
                "message": inner_str,
            })),
            page_proxy_id: Some(page_proxy_id),
        };
        let _ = self.enqueue_wire(&outer_msg);
    }

    pub(crate) async fn call_worker_with_timeout(
        &self,
        page_proxy_id: &str,
        target_id: &str,
        worker_id: &str,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, EngineError> {
        if !self.alive.load(Ordering::Acquire) {
            return Err(self.disconnected_error());
        }
        let worker_msg_id = self.alloc_id();
        let target_msg_id = self.alloc_id();
        let outer_id = self.alloc_id();

        let worker_msg = WkOutgoing {
            id: worker_msg_id as i64,
            method,
            params,
            page_proxy_id: None,
        };
        let worker_str = serde_json::to_string(&worker_msg)
            .map_err(|e| EngineError::Internal(format!("serialize worker message: {e}")))?;

        let target_msg = WkOutgoing {
            id: target_msg_id as i64,
            method: "Worker.sendMessageToWorker",
            params: Some(json!({
                "workerId": worker_id,
                "message": worker_str,
            })),
            page_proxy_id: None,
        };
        let target_str = serde_json::to_string(&target_msg)
            .map_err(|e| EngineError::Internal(format!("serialize worker tunnel: {e}")))?;

        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                worker_msg_id,
                PendingEntry {
                    scope: PendingScope::Worker {
                        page_proxy_id: page_proxy_id.to_string(),
                        target_id: target_id.to_string(),
                        worker_id: worker_id.to_string(),
                    },
                    tx,
                },
            );
        {
            let mut links = self.tunnel_links.lock().unwrap_or_else(|e| e.into_inner());
            links.insert(outer_id, worker_msg_id);
            links.insert(target_msg_id, worker_msg_id);
        }
        let _guard = PendingGuard::new(
            &self.pending,
            &self.tunnel_links,
            worker_msg_id,
            [Some(outer_id), Some(target_msg_id)],
        );

        let outer_msg = WkOutgoing {
            id: outer_id as i64,
            method: "Target.sendMessageToTarget",
            params: Some(json!({
                "targetId": target_id,
                "message": target_str,
            })),
            page_proxy_id: Some(page_proxy_id),
        };
        self.enqueue_wire(&outer_msg)?;
        self.await_reply(method, rx, timeout).await
    }

    pub(crate) fn send_worker_fire_and_forget(
        &self,
        page_proxy_id: &str,
        target_id: &str,
        worker_id: &str,
        method: &str,
        params: Option<Value>,
    ) {
        if !self.alive.load(Ordering::Acquire) {
            return;
        }
        let worker_msg_id = self.alloc_id();
        let worker_msg = WkOutgoing {
            id: worker_msg_id as i64,
            method,
            params,
            page_proxy_id: None,
        };
        let Ok(worker_str) = serde_json::to_string(&worker_msg) else {
            return;
        };
        self.send_target_fire_and_forget(
            page_proxy_id,
            target_id,
            "Worker.sendMessageToWorker",
            Some(json!({
                "workerId": worker_id,
                "message": worker_str,
            })),
        );
    }

    pub(crate) async fn shutdown(&self) -> Result<(), EngineError> {
        if self.alive.load(Ordering::Acquire) {
            let close_msg = WkOutgoing {
                id: BROWSER_CLOSE_MESSAGE_ID,
                method: "Playwright.close",
                params: Some(json!({})),
                page_proxy_id: None,
            };
            let _ = self.enqueue_wire(&close_msg);
        }

        let (done_tx, done_rx) = oneshot::channel();
        let _ = self.write_tx.send(OutgoingWire::Close(Some(done_tx)));
        let _ = tokio::time::timeout(Duration::from_millis(500), done_rx).await;

        let child_opt = self.child.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(mut child) = child_opt {
            let pid = child.id();
            let _ = tokio::task::spawn_blocking(move || {
                let deadline = std::time::Instant::now() + Duration::from_secs(3);
                loop {
                    match child.try_wait() {
                        Ok(Some(_)) => return,
                        Ok(None) if std::time::Instant::now() < deadline => {
                            std::thread::sleep(Duration::from_millis(25));
                        }
                        _ => break,
                    }
                }
                // Graceful close timed out: terminate the entire process group first, then SIGKILL.
                if pid > 1 {
                    unsafe {
                        libc::kill(-(pid as libc::pid_t), libc::SIGTERM);
                    }
                }
                let term_deadline = std::time::Instant::now() + Duration::from_millis(500);
                while std::time::Instant::now() < term_deadline {
                    if matches!(child.try_wait(), Ok(Some(_))) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                kill_and_reap_child(child);
            })
            .await;
        }

        self.alive.store(false, Ordering::Release);
        self.demux.close_all();
        self.disconnect_notify.notify_waiters();
        let mut map = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        for (_, entry) in map.drain() {
            let _ = entry
                .tx
                .send(Err(EngineError::Disconnected("WebKit engine shut down".into())));
        }
        Ok(())
    }
}

impl Drop for WkConnection {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
        self.demux.close_all();
        self.disconnect_notify.notify_waiters();
        if let Some(child) = self.child.lock().unwrap_or_else(|e| e.into_inner()).take() {
            kill_and_reap_child(child);
        }
    }
}

fn record_main_frame_url(urls: &UrlMap, page_proxy_id: &str, method: &str, params: &Value) {
    let set = |entry: &mut MainFrameUrl, url: String| {
        if entry.url.as_ref().map(|(u, _)| u.as_str()) != Some(url.as_str()) {
            entry.url = Some((url, playright_engine::next_url_seq()));
        }
    };
    match method {
        "Page.frameNavigated" if params["frame"]["parentId"].is_null() => {
            let url = params["frame"]["url"].as_str().unwrap_or_default();
            let mut map = urls.lock().unwrap_or_else(|e| e.into_inner());
            let entry = map.entry(page_proxy_id.to_string()).or_default();
            if let Some(fid) = params["frame"]["id"].as_str() {
                entry.frame_id = Some(fid.to_string());
            }
            set(entry, url.to_string());
        }
        "Page.navigatedWithinDocument" => {
            let mut map = urls.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = map.get_mut(page_proxy_id) {
                if entry.frame_id.is_some()
                    && entry.frame_id.as_deref() == params["frameId"].as_str()
                {
                    if let Some(url) = params["url"].as_str() {
                        set(entry, url.to_string());
                    }
                }
            }
        }
        _ => {}
    }
}

fn fail_pending_matching(
    pending: &PendingMap,
    reason: &str,
    predicate: impl Fn(&PendingScope) -> bool,
) {
    let mut map = pending.lock().unwrap_or_else(|e| e.into_inner());
    let to_fail: Vec<u64> = map
        .iter()
        .filter(|(_, entry)| predicate(&entry.scope))
        .map(|(&id, _)| id)
        .collect();
    for id in to_fail {
        if let Some(entry) = map.remove(&id) {
            let _ = entry.tx.send(Err(EngineError::coded(
                ErrorCode::EngineDisconnected,
                reason.to_string(),
                true,
            )));
        }
    }
}

fn resolve_pending_reply(
    pending: &PendingMap,
    tunnel_links: &TunnelLinkMap,
    id: u64,
    result: Option<Value>,
    error: Option<WkErrorObj>,
) {
    // Check if `id` is an outer tunnel wrapper (`Target.sendMessageToTarget` / `Worker.sendMessageToWorker`).
    let linked_child = tunnel_links
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&id);
    if let Some(child_id) = linked_child {
        if let Some(err) = error {
            if let Some(entry) = pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&child_id)
            {
                let _ = entry.tx.send(Err(wk_protocol_error(err)));
            }
        }
        return;
    }

    if let Some(entry) = pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&id)
    {
        let outcome = match error {
            Some(err) => Err(wk_protocol_error(err)),
            None => Ok(result.unwrap_or(Value::Null)),
        };
        let _ = entry.tx.send(outcome);
    }
}

fn wk_protocol_error(err: WkErrorObj) -> EngineError {
    let msg = if err.message.is_empty() {
        format!("WebKit protocol error (code {})", err.code)
    } else {
        err.message
    };
    EngineError::coded(ErrorCode::InvalidRequest, msg, false)
}

fn handle_incoming_frame(
    frame: &[u8],
    pending: &PendingMap,
    tunnel_links: &TunnelLinkMap,
    demux: &WkEventDemux,
    main_frame_urls: &UrlMap,
) {
    if frame.is_empty() {
        return;
    }
    let msg: WkIncoming = match serde_json::from_slice(frame) {
        Ok(m) => m,
        Err(e) => {
            debug!("ignoring malformed WebKit inspector frame: {e}");
            return;
        }
    };

    if let Some(raw_id) = msg.id {
        if raw_id == BROWSER_CLOSE_MESSAGE_ID || raw_id < 0 {
            return;
        }
        resolve_pending_reply(pending, tunnel_links, raw_id as u64, msg.result, msg.error);
        return;
    }

    let Some(method) = msg.method else {
        return;
    };
    let params = msg.params.unwrap_or(Value::Null);

    // Unwrap Target.dispatchMessageFromTarget (Tier 3: Target -> PageProxy).
    if let (Some(ppid), "Target.dispatchMessageFromTarget") =
        (msg.page_proxy_id.as_deref(), method.as_str())
    {
        let Some(target_id) = params["targetId"].as_str() else {
            return;
        };
        let Some(inner_str) = params["message"].as_str() else {
            return;
        };
        let inner: WkInnerIncoming = match serde_json::from_str(inner_str) {
            Ok(m) => m,
            Err(e) => {
                debug!("ignoring malformed target message for {target_id}: {e}");
                return;
            }
        };
        if let Some(inner_id) = inner.id {
            if inner_id >= 0 {
                resolve_pending_reply(
                    pending,
                    tunnel_links,
                    inner_id as u64,
                    inner.result,
                    inner.error,
                );
            }
            return;
        }
        let Some(inner_method) = inner.method else {
            return;
        };
        let inner_params = inner.params.unwrap_or(Value::Null);

        // Unwrap Worker.dispatchMessageFromWorker responses (Tier 4: Worker -> Target).
        if inner_method == "Worker.dispatchMessageFromWorker" {
            if let Some(worker_msg_str) = inner_params["message"].as_str() {
                if let Ok(w_inner) = serde_json::from_str::<WkInnerIncoming>(worker_msg_str) {
                    if let Some(w_id) = w_inner.id {
                        if w_id >= 0 {
                            resolve_pending_reply(
                                pending,
                                tunnel_links,
                                w_id as u64,
                                w_inner.result,
                                w_inner.error,
                            );
                        }
                        return;
                    }
                }
            }
        } else if inner_method == "Worker.workerTerminated" {
            if let Some(wid) = inner_params["workerId"].as_str() {
                fail_pending_matching(pending, "WebKit worker terminated", |scope| {
                    matches!(
                        scope,
                        PendingScope::Worker { page_proxy_id, target_id: tid, worker_id }
                        if page_proxy_id == ppid && tid == target_id && worker_id == wid
                    )
                });
            }
        }

        // Stamp main-frame URL in-order BEFORE subsequent replies resolve.
        record_main_frame_url(main_frame_urls, ppid, &inner_method, &inner_params);

        demux.route_event(WkEvent {
            page_proxy_id: Some(ppid.to_string()),
            target_id: Some(target_id.to_string()),
            method: inner_method,
            params: inner_params,
        });
        return;
    }

    // Fail pending target calls promptly when a target is destroyed or crashes.
    if let (Some(ppid), "Target.targetDestroyed") = (msg.page_proxy_id.as_deref(), method.as_str()) {
        if let Some(tid) = params["targetId"].as_str() {
            let reason = if params["crashed"].as_bool().unwrap_or(false) {
                "WebKit target crashed"
            } else {
                "WebKit target destroyed"
            };
            fail_pending_matching(pending, reason, |scope| match scope {
                PendingScope::Target {
                    page_proxy_id,
                    target_id,
                }
                | PendingScope::Worker {
                    page_proxy_id,
                    target_id,
                    ..
                } => page_proxy_id == ppid && target_id == tid,
                _ => false,
            });
        }
    }

    // Fail pending pageProxy calls promptly when a pageProxy is destroyed.
    if msg.page_proxy_id.is_none() && method == "Playwright.pageProxyDestroyed" {
        if let Some(ppid) = params["pageProxyId"].as_str() {
            main_frame_urls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(ppid);
            fail_pending_matching(pending, "WebKit page closed", |scope| match scope {
                PendingScope::PageProxy(p)
                | PendingScope::Target {
                    page_proxy_id: p, ..
                }
                | PendingScope::Worker {
                    page_proxy_id: p, ..
                } => p == ppid,
                PendingScope::Browser => false,
            });
        }
    }

    demux.route_event(WkEvent {
        page_proxy_id: msg.page_proxy_id,
        target_id: None,
        method,
        params,
    });
}

fn fail_all_on_disconnect(
    pending: &PendingMap,
    demux: &WkEventDemux,
    alive: &AtomicBool,
    disconnect_notify: &Notify,
    recent_stderr: &std::sync::Mutex<String>,
    reason: &str,
) {
    alive.store(false, Ordering::Release);
    demux.close_all();
    disconnect_notify.notify_waiters();
    let stderr = recent_stderr
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .trim()
        .to_string();
    let full = if stderr.is_empty() {
        reason.to_string()
    } else {
        format!("{reason} (stderr: {stderr})")
    };
    let mut map = pending.lock().unwrap_or_else(|e| e.into_inner());
    for (_, entry) in map.drain() {
        let _ = entry.tx.send(Err(EngineError::Disconnected(full.clone())));
    }
}

async fn writer_loop(
    write_fd: AsyncFd<OwnedFd>,
    mut write_rx: mpsc::UnboundedReceiver<OutgoingWire>,
    pending: PendingMap,
    demux: Arc<WkEventDemux>,
    alive: Arc<AtomicBool>,
    disconnect_notify: Arc<Notify>,
    recent_stderr: Arc<std::sync::Mutex<String>>,
) {
    while let Some(item) = write_rx.recv().await {
        match item {
            OutgoingWire::Close(ack) => {
                if let Some(tx) = ack {
                    let _ = tx.send(());
                }
                break;
            }
            OutgoingWire::Json(bytes) => {
                let mut offset = 0usize;
                while offset < bytes.len() {
                    let mut guard = match write_fd.writable().await {
                        Ok(g) => g,
                        Err(e) => {
                            warn!("WebKit pipe writer poll failed: {e}");
                            fail_all_on_disconnect(
                                &pending,
                                &demux,
                                &alive,
                                &disconnect_notify,
                                &recent_stderr,
                                &format!("WebKit pipe write poll error: {e}"),
                            );
                            return;
                        }
                    };
                    let n = unsafe {
                        libc::write(
                            guard.get_inner().as_raw_fd(),
                            bytes[offset..].as_ptr() as *const libc::c_void,
                            bytes.len() - offset,
                        )
                    };
                    if n > 0 {
                        offset += n as usize;
                    } else if n == 0 {
                        fail_all_on_disconnect(
                            &pending,
                            &demux,
                            &alive,
                            &disconnect_notify,
                            &recent_stderr,
                            "WebKit pipe write EOF",
                        );
                        return;
                    } else {
                        let err = std::io::Error::last_os_error();
                        if err.kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        if err.kind() == std::io::ErrorKind::WouldBlock {
                            guard.clear_ready();
                        } else {
                            warn!("WebKit pipe write failed: {err}");
                            fail_all_on_disconnect(
                                &pending,
                                &demux,
                                &alive,
                                &disconnect_notify,
                                &recent_stderr,
                                &format!("WebKit pipe write error: {err}"),
                            );
                            return;
                        }
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn reader_loop(
    read_fd: AsyncFd<OwnedFd>,
    pending: PendingMap,
    tunnel_links: TunnelLinkMap,
    demux: Arc<WkEventDemux>,
    main_frame_urls: UrlMap,
    alive: Arc<AtomicBool>,
    disconnect_notify: Arc<Notify>,
    recent_stderr: Arc<std::sync::Mutex<String>>,
) {
    reader_loop_with_limit(
        read_fd,
        pending,
        tunnel_links,
        demux,
        main_frame_urls,
        alive,
        disconnect_notify,
        recent_stderr,
        MAX_INSPECTOR_FRAME_BYTES,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn reader_loop_with_limit(
    read_fd: AsyncFd<OwnedFd>,
    pending: PendingMap,
    tunnel_links: TunnelLinkMap,
    demux: Arc<WkEventDemux>,
    main_frame_urls: UrlMap,
    alive: Arc<AtomicBool>,
    disconnect_notify: Arc<Notify>,
    recent_stderr: Arc<std::sync::Mutex<String>>,
    max_frame_bytes: usize,
) {
    let mut buf = Vec::with_capacity(INITIAL_READ_BUF_CAP);
    let mut chunk = vec![0u8; 64 * 1024];

    loop {
        let mut guard = match read_fd.readable().await {
            Ok(g) => g,
            Err(e) => {
                warn!("WebKit pipe reader poll failed: {e}");
                fail_all_on_disconnect(
                    &pending,
                    &demux,
                    &alive,
                    &disconnect_notify,
                    &recent_stderr,
                    &format!("WebKit pipe read poll error: {e}"),
                );
                return;
            }
        };

        let mut completed_frames: Vec<Vec<u8>> = Vec::new();
        let mut eof_reason: Option<String> = None;

        loop {
            let n = unsafe {
                libc::read(
                    guard.get_inner().as_raw_fd(),
                    chunk.as_mut_ptr() as *mut libc::c_void,
                    chunk.len(),
                )
            };
            if n > 0 {
                let mut unread = &chunk[..n as usize];
                let mut frame_too_large = false;
                while let Some(end) = unread.iter().position(|&b| b == 0) {
                    if buf.len().saturating_add(end) > max_frame_bytes {
                        eof_reason = Some(format!(
                            "WebKit inspector frame exceeded max size ({max_frame_bytes} bytes)"
                        ));
                        completed_frames.clear();
                        buf.clear();
                        frame_too_large = true;
                        break;
                    }
                    if buf.is_empty() {
                        completed_frames.push(unread[..end].to_vec());
                    } else {
                        buf.extend_from_slice(&unread[..end]);
                        let completed =
                            std::mem::replace(&mut buf, Vec::with_capacity(INITIAL_READ_BUF_CAP));
                        completed_frames.push(completed);
                    }
                    unread = &unread[end + 1..];
                }
                if frame_too_large {
                    break;
                }
                if buf.len().saturating_add(unread.len()) > max_frame_bytes {
                    eof_reason = Some(format!(
                        "WebKit inspector frame exceeded max size ({max_frame_bytes} bytes)"
                    ));
                    completed_frames.clear();
                    buf.clear();
                    break;
                }
                buf.extend_from_slice(unread);
            } else if n == 0 {
                eof_reason = Some("WebKit inspector pipe EOF".to_string());
                break;
            } else {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                if err.kind() == std::io::ErrorKind::WouldBlock {
                    guard.clear_ready();
                    break;
                }
                eof_reason = Some(format!("WebKit inspector pipe read error: {err}"));
                break;
            }
        }
        drop(guard);

        for frame in completed_frames {
            handle_incoming_frame(&frame, &pending, &tunnel_links, &demux, &main_frame_urls);
        }

        if let Some(reason) = eof_reason {
            fail_all_on_disconnect(
                &pending,
                &demux,
                &alive,
                &disconnect_notify,
                &recent_stderr,
                &reason,
            );
            return;
        }
    }
}

fn create_pipe() -> Result<(OwnedFd, OwnedFd), EngineError> {
    let mut fds = [0 as libc::c_int; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(EngineError::Internal(format!(
            "pipe2() failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    Ok((read_fd, write_fd))
}

fn set_nonblocking(fd: RawFd) -> Result<(), EngineError> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(EngineError::Internal(format!(
            "fcntl(F_GETFL) failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(EngineError::Internal(format!(
            "fcntl(F_SETFL, O_NONBLOCK) failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    Ok(())
}

unsafe fn dup_above_4(fd: RawFd) -> Result<RawFd, std::io::Error> {
    let new_fd = libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 5);
    if new_fd < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(new_fd)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn browser_page_proxy_and_target_three_tier_routing_works() {
        let (conn, mut srv_rx, srv_tx) = WkConnection::spawn_mock_for_test();
        let mut browser_ev_rx = conn.subscribe_browser();

        // 1. Browser-level RPC
        let enable_task = tokio::spawn({
            let c = Arc::clone(&conn);
            async move { c.call_browser("Playwright.enable", None).await }
        });
        let req = srv_rx.recv().await.unwrap();
        assert_eq!(req["method"], "Playwright.enable");
        assert!(req.get("pageProxyId").is_none());
        let req_id = req["id"].as_i64().unwrap();
        srv_tx
            .send(json!({ "id": req_id, "result": {} }))
            .unwrap();
        assert!(enable_task.await.unwrap().is_ok());

        // 2. Early event buffering on Playwright.pageProxyCreated -> Target.targetCreated
        srv_tx
            .send(json!({
                "method": "Playwright.pageProxyCreated",
                "params": { "pageProxyId": "pp-1", "browserContextId": "ctx-1" }
            }))
            .unwrap();
        srv_tx
            .send(json!({
                "pageProxyId": "pp-1",
                "method": "Target.targetCreated",
                "params": {
                    "targetInfo": { "targetId": "page-1", "type": "page", "isProvisional": false, "isPaused": true }
                }
            }))
            .unwrap();

        let created_ev = browser_ev_rx.recv().await.unwrap();
        assert_eq!(created_ev.method, "Playwright.pageProxyCreated");

        // Subscribe AFTER Target.targetCreated already arrived -> buffered early event is delivered!
        let mut pp_ev_rx = conn.subscribe_page_proxy("pp-1");
        let target_ev = pp_ev_rx.recv().await.unwrap();
        assert_eq!(target_ev.method, "Target.targetCreated");
        assert_eq!(target_ev.page_proxy_id.as_deref(), Some("pp-1"));

        // 3. PageProxy-level RPC
        let dialog_task = tokio::spawn({
            let c = Arc::clone(&conn);
            async move { c.call_page_proxy("pp-1", "Dialog.enable", None).await }
        });
        let pp_req = srv_rx.recv().await.unwrap();
        assert_eq!(pp_req["method"], "Dialog.enable");
        assert_eq!(pp_req["pageProxyId"], "pp-1");
        srv_tx
            .send(json!({
                "id": pp_req["id"],
                "pageProxyId": "pp-1",
                "result": {}
            }))
            .unwrap();
        assert!(dialog_task.await.unwrap().is_ok());

        // 4. Target-level tunneled RPC + in-order main-frame URL stamping
        let eval_task = tokio::spawn({
            let c = Arc::clone(&conn);
            async move {
                c.call_target(
                    "pp-1",
                    "page-1",
                    "Runtime.evaluate",
                    Some(json!({ "expression": "1+1", "returnByValue": true })),
                )
                .await
            }
        });
        let tunnel_req = srv_rx.recv().await.unwrap();
        assert_eq!(tunnel_req["method"], "Target.sendMessageToTarget");
        assert_eq!(tunnel_req["pageProxyId"], "pp-1");
        assert_eq!(tunnel_req["params"]["targetId"], "page-1");
        let inner: Value =
            serde_json::from_str(tunnel_req["params"]["message"].as_str().unwrap()).unwrap();
        assert_eq!(inner["method"], "Runtime.evaluate");
        let inner_id = inner["id"].as_i64().unwrap();

        // Send Page.frameNavigated before the eval reply; committed_url must already be stamped!
        let nav_str = serde_json::to_string(&json!({
            "method": "Page.frameNavigated",
            "params": { "frame": { "id": "f-main", "url": "https://example.test/page" } }
        }))
        .unwrap();
        srv_tx
            .send(json!({
                "pageProxyId": "pp-1",
                "method": "Target.dispatchMessageFromTarget",
                "params": { "targetId": "page-1", "message": nav_str }
            }))
            .unwrap();

        let reply_str = serde_json::to_string(&json!({
            "id": inner_id,
            "result": { "result": { "type": "number", "value": 2 } }
        }))
        .unwrap();
        srv_tx
            .send(json!({
                "pageProxyId": "pp-1",
                "method": "Target.dispatchMessageFromTarget",
                "params": { "targetId": "page-1", "message": reply_str }
            }))
            .unwrap();

        let eval_res = eval_task.await.unwrap().unwrap();
        assert_eq!(eval_res["result"]["value"], 2);
        let (url, seq) = conn.committed_url("pp-1").unwrap();
        assert_eq!(url, "https://example.test/page");
        assert!(seq > 0);

        conn.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn target_destroyed_fails_inflight_target_calls_immediately() {
        let (conn, mut srv_rx, srv_tx) = WkConnection::spawn_mock_for_test();
        let pending_task = tokio::spawn({
            let c = Arc::clone(&conn);
            async move { c.call_target("pp-2", "page-crash", "Page.reload", None).await }
        });
        let _req = srv_rx.recv().await.unwrap();

        srv_tx
            .send(json!({
                "pageProxyId": "pp-2",
                "method": "Target.targetDestroyed",
                "params": { "targetId": "page-crash", "crashed": true }
            }))
            .unwrap();

        let err = pending_task.await.unwrap().unwrap_err();
        assert_eq!(err.code(), ErrorCode::EngineDisconnected);
        assert!(err.to_string().contains("crashed"));
        conn.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn oversized_inspector_frame_disconnects_fail_closed() {
        assert_eq!(MAX_INSPECTOR_FRAME_BYTES, 64 * 1024 * 1024);

        let (client_read_fd, server_write_fd) = create_pipe().expect("pipe 1");
        let (_server_read_fd, client_write_fd) = create_pipe().expect("pipe 2");
        set_nonblocking(client_read_fd.as_raw_fd()).expect("nb 1");
        set_nonblocking(client_write_fd.as_raw_fd()).expect("nb 2");
        set_nonblocking(server_write_fd.as_raw_fd()).expect("nb 3");

        let read_async =
            unsafe { AsyncFd::register_with_interest(client_read_fd, Interest::READABLE) }
                .expect("read async");
        let write_async =
            unsafe { AsyncFd::register_with_interest(client_write_fd, Interest::WRITABLE) }
                .expect("write async");
        let srv_write_async =
            unsafe { AsyncFd::register_with_interest(server_write_fd, Interest::WRITABLE) }
                .expect("srv write async");

        let (write_tx, write_rx) = mpsc::unbounded_channel::<OutgoingWire>();
        let demux = Arc::new(WkEventDemux::default());
        let pending = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let tunnel_links = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let main_frame_urls: UrlMap = Arc::default();
        let alive = Arc::new(AtomicBool::new(true));
        let disconnect_notify = Arc::new(Notify::new());
        let recent_stderr = Arc::new(std::sync::Mutex::new(String::new()));

        let conn = Arc::new(WkConnection {
            next_id: AtomicU64::new(1),
            write_tx,
            pending: Arc::clone(&pending),
            tunnel_links: Arc::clone(&tunnel_links),
            demux: Arc::clone(&demux),
            main_frame_urls: Arc::clone(&main_frame_urls),
            alive: Arc::clone(&alive),
            disconnect_notify: Arc::clone(&disconnect_notify),
            recent_stderr: Arc::clone(&recent_stderr),
            child_pid: 0,
            child: std::sync::Mutex::new(None),
        });

        tokio::spawn(writer_loop(
            write_async,
            write_rx,
            Arc::clone(&pending),
            Arc::clone(&demux),
            Arc::clone(&alive),
            Arc::clone(&disconnect_notify),
            Arc::clone(&recent_stderr),
        ));
        tokio::spawn(reader_loop_with_limit(
            read_async,
            pending,
            tunnel_links,
            demux,
            main_frame_urls,
            alive,
            disconnect_notify,
            recent_stderr,
            1024,
        ));

        let call_task = tokio::spawn({
            let c = Arc::clone(&conn);
            async move { c.call_browser("Playwright.enable", None).await }
        });
        while conn.pending.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }

        let oversized = vec![b'x'; 2048];
        let mut offset = 0usize;
        while offset < oversized.len() {
            let mut guard = srv_write_async.writable().await.unwrap();
            let n = unsafe {
                libc::write(
                    guard.get_inner().as_raw_fd(),
                    oversized[offset..].as_ptr() as *const libc::c_void,
                    oversized.len() - offset,
                )
            };
            if n > 0 {
                offset += n as usize;
            } else {
                guard.clear_ready();
            }
        }

        let err = call_task.await.unwrap().unwrap_err();
        assert!(matches!(err, EngineError::Disconnected(_)));
        assert!(err.to_string().contains("exceeded max size"));
        assert!(!conn.is_alive());
    }

    #[tokio::test]
    async fn cancelled_call_cleans_up_pending_and_tunnel_links() {
        let (conn, mut srv_rx, _srv_tx) = WkConnection::spawn_mock_for_test();

        {
            let target_fut = conn.call_target("pp-cancel", "t-1", "Runtime.evaluate", None);
            tokio::pin!(target_fut);

            tokio::select! {
                _ = &mut target_fut => panic!("expected cancellation before reply"),
                req = srv_rx.recv() => {
                    assert!(req.is_some());
                }
            }
        }

        assert!(conn.pending.lock().unwrap().is_empty());
        assert!(conn.tunnel_links.lock().unwrap().is_empty());

        {
            let worker_fut = conn.call_worker_with_timeout(
                "pp-cancel",
                "t-1",
                "w-1",
                "Runtime.evaluate",
                None,
                Duration::from_secs(5),
            );
            tokio::pin!(worker_fut);
            tokio::select! {
                _ = &mut worker_fut => panic!("expected cancellation before worker reply"),
                req = srv_rx.recv() => {
                    assert!(req.is_some());
                }
            }
        }

        assert!(conn.pending.lock().unwrap().is_empty());
        assert!(conn.tunnel_links.lock().unwrap().is_empty());

        conn.shutdown().await.unwrap();
    }
}
