use std::collections::{BTreeMap, HashMap, VecDeque};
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
use tokio::sync::{mpsc, oneshot, Mutex, Notify};
use tracing::{debug, warn};

use crate::launcher::{build_chromium_args, ChromiumLaunchConfig};
use crate::ws_client::{WsIncoming, WsReader, WsWriter, OPCODE_PONG, OPCODE_TEXT};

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

pub type PendingMap =
    Arc<Mutex<HashMap<u64, (Option<String>, oneshot::Sender<Result<Value, EngineError>>)>>>;

const MAX_DETACHED_SESSIONS: usize = 512;

pub(crate) const CDP_TARGET_DETACHED_REASON: &str = "CDP target session detached";
pub(crate) const CDP_TARGET_CRASHED_REASON: &str = "CDP target crashed";

#[derive(Default)]
struct DetachedSessionsInner {
    reasons: HashMap<String, &'static str>,
    order: VecDeque<String>,
}

#[derive(Default)]
pub(crate) struct DetachedSessions {
    inner: std::sync::Mutex<DetachedSessionsInner>,
}

impl DetachedSessions {
    fn mark_detached(&self, session_id: &str, reason: &'static str) {
        if session_id.is_empty() {
            return;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = inner.reasons.get_mut(session_id) {
            // Never downgrade a target crash into a benign detach if Target.detachedFromTarget
            // follows Inspector.targetCrashed.
            if reason == CDP_TARGET_CRASHED_REASON {
                *existing = reason;
            }
            return;
        }
        inner.reasons.insert(session_id.to_string(), reason);
        while inner.reasons.len() > MAX_DETACHED_SESSIONS {
            let Some(oldest) = inner.order.pop_front() else {
                break;
            };
            inner.reasons.remove(&oldest);
        }
        inner.order.push_back(session_id.to_string());
        if inner.order.len() > MAX_DETACHED_SESSIONS * 4 {
            let DetachedSessionsInner { reasons, order } = &mut *inner;
            order.retain(|s| reasons.contains_key(s));
        }
    }

    fn clear_detached(&self, session_id: &str) {
        if session_id.is_empty() {
            return;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.reasons.remove(session_id);
    }

    fn is_detached(&self, session_id: &str) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.reasons.contains_key(session_id)
    }

    fn reason(&self, session_id: &str) -> Option<&'static str> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.reasons.get(session_id).copied()
    }
}

/// Per CDP session: the main frame's id and its URL after the latest navigation, with its
/// `next_url_seq` number. Kept by the reader before any later reply resolves.
#[derive(Default)]
struct MainFrameUrl {
    frame_id: Option<String>,
    url: Option<(String, u64)>,
}

type UrlMap = Arc<std::sync::Mutex<HashMap<String, MainFrameUrl>>>;

fn record_main_frame_url(urls: &UrlMap, session_id: Option<&str>, method: &str, params: &Value) {
    if method == "Target.detachedFromTarget" {
        if let Some(gone) = params["sessionId"].as_str() {
            urls.lock().unwrap_or_else(|e| e.into_inner()).remove(gone);
        }
        return;
    }
    let Some(sid) = session_id else {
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

const INITIAL_READ_BUF_CAP: usize = 64 * 1024;
const MAX_RETAINED_READ_BUF_CAP: usize = 1024 * 1024;
const MAX_EARLY_SESSION_EVENTS: usize = 512;
const MAX_UNSUBSCRIBED_SESSIONS: usize = 64;

#[derive(Default)]
struct SessionSubscribers {
    subscribers: Vec<mpsc::UnboundedSender<CdpEvent>>,
    /// Events buffered for a freshly attached session before its first subscriber attaches.
    early_events: VecDeque<CdpEvent>,
    /// Set once at least one subscriber has attached; once all subscribers later drop, the
    /// session bucket is pruned rather than re-accumulating `early_events`.
    ever_subscribed: bool,
}

#[derive(Default)]
struct DemuxInner {
    closed: bool,
    sessions: HashMap<String, SessionSubscribers>,
    unsubscribed_order: VecDeque<String>,
    browser_subscribers: Vec<mpsc::UnboundedSender<CdpEvent>>,
}

/// Per-`sessionId` CDP event demultiplexer with a separate browser-level (`sessionId: None`)
/// stream. Uses `std::sync::Mutex` held strictly for O(1) map lookup + lock-free `mpsc` enqueue,
/// never across `.await`.
#[derive(Default)]
pub(crate) struct CdpEventDemux {
    inner: std::sync::Mutex<DemuxInner>,
}

fn fan_out_event(subscribers: &mut Vec<mpsc::UnboundedSender<CdpEvent>>, ev: CdpEvent) {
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

impl CdpEventDemux {
    fn ensure_pre_registered_locked(inner: &mut DemuxInner, session_id: &str) {
        if inner.closed || session_id.is_empty() || inner.sessions.contains_key(session_id) {
            return;
        }
        while inner.unsubscribed_order.len() >= MAX_UNSUBSCRIBED_SESSIONS {
            let Some(oldest) = inner.unsubscribed_order.pop_front() else {
                break;
            };
            if inner
                .sessions
                .get(&oldest)
                .is_some_and(|b| !b.ever_subscribed && b.subscribers.is_empty())
            {
                inner.sessions.remove(&oldest);
            }
        }
        inner
            .sessions
            .insert(session_id.to_string(), SessionSubscribers::default());
        inner.unsubscribed_order.push_back(session_id.to_string());
    }

    pub(crate) fn pre_register_session(&self, session_id: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::ensure_pre_registered_locked(&mut inner, session_id);
    }

    pub(crate) fn subscribe_session(&self, session_id: &str) -> mpsc::UnboundedReceiver<CdpEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.closed {
            return rx;
        }
        let bucket = inner
            .sessions
            .entry(session_id.to_string())
            .or_default();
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

    pub(crate) fn subscribe_browser(&self) -> mpsc::UnboundedReceiver<CdpEvent> {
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

    pub(crate) fn remove_session(&self, session_id: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.sessions.remove(session_id);
    }

    pub(crate) fn close_all(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.closed = true;
        inner.sessions.clear();
        inner.unsubscribed_order.clear();
        inner.browser_subscribers.clear();
    }

    #[cfg(test)]
    pub(crate) fn tracked_session_count(&self) -> usize {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.sessions.len()
    }

    pub(crate) fn route_event(&self, ev: CdpEvent) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.closed {
            return;
        }

        if ev.method == "Target.attachedToTarget"
            && ev.params["targetInfo"]["type"].as_str() != Some("worker")
        {
            if let Some(new_sid) = ev.params["sessionId"].as_str() {
                Self::ensure_pre_registered_locked(&mut inner, new_sid);
            }
        }

        let detached_child_sid = if ev.method == "Target.detachedFromTarget" {
            ev.params["sessionId"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
        } else {
            None
        };

        match ev.session_id.as_deref() {
            Some(sid) => {
                let sid_owned = sid.to_string();
                let detached_notice = detached_child_sid
                    .as_deref()
                    .filter(|gone| *gone != sid_owned.as_str())
                    .map(|gone| (gone.to_string(), ev.clone()));

                let should_prune = if let Some(bucket) = inner.sessions.get_mut(&sid_owned) {
                    if !bucket.ever_subscribed {
                        if bucket.early_events.len() < MAX_EARLY_SESSION_EVENTS {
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
                    inner.sessions.remove(&sid_owned);
                }

                if let Some((gone_sid, detach_ev)) = detached_notice {
                    if let Some(mut child_bucket) = inner.sessions.remove(&gone_sid) {
                        let browser_form = CdpEvent {
                            session_id: None,
                            method: detach_ev.method,
                            params: detach_ev.params,
                        };
                        fan_out_event(&mut child_bucket.subscribers, browser_form);
                    }
                }
            }
            None => {
                if let Some(ref gone_sid) = detached_child_sid {
                    if let Some(mut gone_bucket) = inner.sessions.remove(gone_sid) {
                        fan_out_event(&mut gone_bucket.subscribers, ev.clone());
                    }
                } else if ev.method == "Browser.downloadWillBegin" {
                    // Navigation barriers (`MainFrameNavigation`) listen on their page session
                    // stream and treat a main-frame download start as ending the pending nav.
                    let mut empty_sids = Vec::new();
                    for (sid, bucket) in inner.sessions.iter_mut() {
                        if bucket.ever_subscribed {
                            fan_out_event(&mut bucket.subscribers, ev.clone());
                            if bucket.subscribers.is_empty() {
                                empty_sids.push(sid.clone());
                            }
                        }
                    }
                    for sid in empty_sids {
                        inner.sessions.remove(&sid);
                    }
                }

                fan_out_event(&mut inner.browser_subscribers, ev);
            }
        }
    }
}

fn reset_frame_buffer(buf: &mut Vec<u8>) {
    buf.clear();
    if buf.capacity() > MAX_RETAINED_READ_BUF_CAP {
        buf.shrink_to(INITIAL_READ_BUF_CAP);
    }
}

enum OutgoingWire {
    Json(Vec<u8>),
    Pong(Vec<u8>),
    Close(Option<oneshot::Sender<()>>),
}

pub struct CdpConnection {
    next_id: AtomicU64,
    write_tx: mpsc::UnboundedSender<OutgoingWire>,
    pending: PendingMap,
    detached_sessions: Arc<DetachedSessions>,
    demux: Arc<CdpEventDemux>,
    main_frame_urls: UrlMap,
    alive: Arc<AtomicBool>,
    disconnect_notify: Arc<Notify>,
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

        let (write_tx, write_rx) = mpsc::unbounded_channel::<OutgoingWire>();
        let demux = Arc::new(CdpEventDemux::default());
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let detached_sessions = Arc::new(DetachedSessions::default());
        let main_frame_urls: UrlMap = Arc::default();
        let alive = Arc::new(AtomicBool::new(true));
        let disconnect_notify = Arc::new(Notify::new());

        let conn = Arc::new(Self {
            next_id: AtomicU64::new(1),
            write_tx,
            pending: pending.clone(),
            detached_sessions: detached_sessions.clone(),
            demux: demux.clone(),
            main_frame_urls: main_frame_urls.clone(),
            alive: alive.clone(),
            disconnect_notify: disconnect_notify.clone(),
            child_pid,
            child: Mutex::new(Some(child)),
        });

        tokio::spawn(writer_loop(
            write_async,
            write_rx,
            pending.clone(),
            demux.clone(),
            alive.clone(),
            disconnect_notify.clone(),
        ));
        tokio::spawn(reader_loop(
            read_async,
            pending,
            detached_sessions,
            demux,
            main_frame_urls,
            alive,
            disconnect_notify,
        ));

        Ok(conn)
    }

    /// Connects to an external Chromium DevTools Protocol WebSocket endpoint (`ws://...`).
    /// Never spawns or terminates a child process (`child_pid == 0`, `child == None`).
    pub async fn connect_ws(
        ws_url: &str,
        headers: &BTreeMap<String, String>,
        timeout: Duration,
    ) -> Result<Arc<Self>, EngineError> {
        let (ws_reader, ws_writer) =
            crate::ws_client::connect_ws(ws_url, headers, timeout).await?;

        let (write_tx, write_rx) = mpsc::unbounded_channel::<OutgoingWire>();
        let demux = Arc::new(CdpEventDemux::default());
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let detached_sessions = Arc::new(DetachedSessions::default());
        let main_frame_urls: UrlMap = Arc::default();
        let alive = Arc::new(AtomicBool::new(true));
        let disconnect_notify = Arc::new(Notify::new());

        let conn = Arc::new(Self {
            next_id: AtomicU64::new(1),
            write_tx: write_tx.clone(),
            pending: pending.clone(),
            detached_sessions: detached_sessions.clone(),
            demux: demux.clone(),
            main_frame_urls: main_frame_urls.clone(),
            alive: alive.clone(),
            disconnect_notify: disconnect_notify.clone(),
            child_pid: 0,
            child: Mutex::new(None),
        });

        tokio::spawn(ws_writer_loop(
            ws_writer,
            write_rx,
            pending.clone(),
            demux.clone(),
            alive.clone(),
            disconnect_notify.clone(),
        ));
        tokio::spawn(ws_reader_loop(
            ws_reader,
            write_tx,
            pending,
            detached_sessions,
            demux,
            main_frame_urls,
            alive,
            disconnect_notify,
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
        let demux = Arc::new(CdpEventDemux::default());
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let detached_sessions = Arc::new(DetachedSessions::default());
        let main_frame_urls: UrlMap = Arc::default();
        let alive = Arc::new(AtomicBool::new(true));
        let disconnect_notify = Arc::new(Notify::new());

        let conn = Arc::new(Self {
            next_id: AtomicU64::new(1),
            write_tx,
            pending: pending.clone(),
            detached_sessions: detached_sessions.clone(),
            demux: demux.clone(),
            main_frame_urls: main_frame_urls.clone(),
            alive: alive.clone(),
            disconnect_notify: disconnect_notify.clone(),
            child_pid: 0,
            child: Mutex::new(None),
        });

        tokio::spawn(writer_loop(
            write_async,
            write_rx,
            pending.clone(),
            demux.clone(),
            alive.clone(),
            disconnect_notify.clone(),
        ));
        tokio::spawn(reader_loop(
            read_async,
            pending,
            detached_sessions,
            demux,
            main_frame_urls,
            alive,
            disconnect_notify,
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

    pub fn pid(&self) -> u32 {
        self.child_pid
    }

    /// Fast atomic liveness check for per-RPC hot paths (zero syscalls).
    /// Reader/writer EOF or error clears `alive` immediately; call [`Self::health_check`]
    /// when an explicit OS process liveness probe (`try_wait` + `kill(0)`) is desired.
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    /// Resolves once the underlying CDP transport has disconnected (EOF, Close, or I/O error).
    pub async fn wait_disconnected(&self) {
        loop {
            let notified = self.disconnect_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !self.alive.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }

    /// Performs an explicit OS-level process liveness check (`try_wait` + `kill(pid, 0)`),
    /// updating the atomic `alive` flag if the child process has exited.
    pub fn health_check(&self) -> bool {
        if !self.alive.load(Ordering::Acquire) {
            return false;
        }
        if let Ok(mut guard) = self.child.try_lock() {
            if let Some(child) = guard.as_mut() {
                if let Ok(Some(_)) = child.try_wait() {
                    let _ = guard.take();
                    self.alive.store(false, Ordering::Release);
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
                    self.alive.store(false, Ordering::Release);
                    return false;
                }
            }
        }
        true
    }

    /// Fire-and-forget CDP command (e.g. `Runtime.releaseObject`) that writes the request
    /// onto the pipe without allocating a reply oneshot or blocking on a round-trip.
    pub fn send_fire_and_forget(
        &self,
        session_id: Option<&str>,
        method: &str,
        params: Option<Value>,
    ) {
        if !self.is_alive() {
            return;
        }
        if session_id.is_some_and(|sid| self.detached_sessions.is_detached(sid)) {
            return;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let msg = CdpOutgoing {
            id,
            method,
            params,
            session_id,
        };
        if let Ok(bytes) = serde_json::to_vec(&msg) {
            let _ = self.write_tx.send(OutgoingWire::Json(bytes));
        }
    }

    /// Main-frame URL of the page attached as `session_id`, after its latest navigation.
    pub fn main_frame_url(&self, session_id: &str) -> Option<(String, u64)> {
        self.main_frame_urls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .and_then(|e| e.url.clone())
    }

    /// Subscribes to CDP events scoped to `session_id` (plus `Target.detachedFromTarget` for
    /// `session_id` and `Browser.downloadWillBegin`). Never drops events under parallel tab bursts.
    pub fn subscribe_session(&self, session_id: &str) -> mpsc::UnboundedReceiver<CdpEvent> {
        if !self.alive.load(Ordering::Acquire) {
            let (_tx, rx) = mpsc::unbounded_channel();
            return rx;
        }
        self.demux.subscribe_session(session_id)
    }

    /// Subscribes to browser-level CDP events (`sessionId: None`).
    pub fn subscribe_browser_events(&self) -> mpsc::UnboundedReceiver<CdpEvent> {
        if !self.alive.load(Ordering::Acquire) {
            let (_tx, rx) = mpsc::unbounded_channel();
            return rx;
        }
        self.demux.subscribe_browser()
    }

    /// Removes `session_id` from the event demultiplexer and closes any receivers for it.
    pub fn remove_session(&self, session_id: &str) {
        self.demux.remove_session(session_id);
        self.main_frame_urls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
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
        if let Some(reason) = session_id.and_then(|sid| self.detached_sessions.reason(sid)) {
            return Err(EngineError::Disconnected(reason.to_string()));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let msg = CdpOutgoing {
            id,
            method,
            params,
            session_id,
        };
        let bytes = serde_json::to_vec(&msg)
            .map_err(|e| EngineError::Internal(format!("CDP serialize error: {e}")))?;

        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.pending.lock().await;
            if !self.alive.load(Ordering::Acquire) {
                return Err(EngineError::Disconnected(
                    "Chromium CDP pipe is closed".to_string(),
                ));
            }
            if let Some(reason) = session_id.and_then(|sid| self.detached_sessions.reason(sid)) {
                return Err(EngineError::Disconnected(reason.to_string()));
            }
            guard.insert(id, (session_id.map(ToString::to_string), tx));
        }

        if self.write_tx.send(OutgoingWire::Json(bytes)).is_err() {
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
        self.shutdown_graceful(Duration::from_millis(500)).await;
    }

    /// Gracefully shuts down the CDP transport:
    /// - For external WebSocket connections (`child` is `None`), sends a WebSocket Close frame
    ///   and drops the stream without ever killing an external browser.
    /// - For spawned Chromium processes, polls `child.try_wait()` every 25ms up to `grace` so
    ///   Chromium flushes profile SQLite/LevelDB state cleanly after `Browser.close`, falling
    ///   back to `SIGTERM` (up to 500ms) and finally `SIGKILL`.
    pub async fn shutdown_graceful(&self, grace: Duration) {
        let child_opt = self.child.lock().await.take();
        if let Some(mut child) = child_opt {
            self.alive.store(false, Ordering::Release);
            let _ = self.write_tx.send(OutgoingWire::Close(None));
            let deadline = tokio::time::Instant::now() + grace;
            let mut exited = false;
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => {
                        exited = true;
                        break;
                    }
                    Ok(None) => {}
                    Err(_) => break,
                }
                if tokio::time::Instant::now() >= deadline {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            if !exited {
                #[cfg(unix)]
                {
                    let pid = child.id() as libc::pid_t;
                    if pid > 1 {
                        unsafe {
                            libc::kill(pid, libc::SIGTERM);
                        }
                    }
                    let term_deadline = tokio::time::Instant::now() + Duration::from_millis(500);
                    loop {
                        match child.try_wait() {
                            Ok(Some(_)) => {
                                exited = true;
                                break;
                            }
                            Ok(None) => {}
                            Err(_) => break,
                        }
                        if tokio::time::Instant::now() >= term_deadline {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                }
            }
            if !exited {
                let _ = child.kill();
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = child.wait();
                })
                .await;
            }
        } else {
            let (done_tx, done_rx) = oneshot::channel();
            let _ = self.write_tx.send(OutgoingWire::Close(Some(done_tx)));
            let _ = tokio::time::timeout(grace.min(Duration::from_millis(250)), done_rx).await;
            self.alive.store(false, Ordering::Release);
        }
        fail_all_pending(&self.pending, &self.demux).await;
        self.disconnect_notify.notify_waiters();
    }
}

impl Drop for CdpConnection {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
        self.disconnect_notify.notify_waiters();
        self.demux.close_all();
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
    mut rx: mpsc::UnboundedReceiver<OutgoingWire>,
    pending: PendingMap,
    demux: Arc<CdpEventDemux>,
    alive: Arc<AtomicBool>,
    disconnect_notify: Arc<Notify>,
) {
    const MAX_COALESCE_BYTES: usize = 256 * 1024;
    let mut batch = Vec::with_capacity(INITIAL_READ_BUF_CAP);

    while let Some(first) = rx.recv().await {
        batch.clear();
        match first {
            OutgoingWire::Json(bytes) => {
                batch.extend_from_slice(&bytes);
                batch.push(0);
            }
            OutgoingWire::Pong(_) => continue,
            OutgoingWire::Close(ack) => {
                if let Some(tx) = ack {
                    let _ = tx.send(());
                }
                return;
            }
        }
        // Drain any immediately queued messages (e.g. `tokio::join!` bursts or fire-and-forget
        // `Runtime.releaseObject` calls) into a single contiguous write syscall.
        let mut close_after: Option<Option<oneshot::Sender<()>>> = None;
        while batch.len() < MAX_COALESCE_BYTES {
            match rx.try_recv() {
                Ok(OutgoingWire::Json(next)) => {
                    batch.extend_from_slice(&next);
                    batch.push(0);
                }
                Ok(OutgoingWire::Pong(_)) => {}
                Ok(OutgoingWire::Close(ack)) => {
                    close_after = Some(ack);
                    break;
                }
                Err(_) => break,
            }
        }

        let mut offset = 0usize;
        while offset < batch.len() {
            let mut guard = match write_fd.writable().await {
                Ok(g) => g,
                Err(_) => {
                    alive.store(false, Ordering::Release);
                    fail_all_pending(&pending, &demux).await;
                    disconnect_notify.notify_waiters();
                    return;
                }
            };
            let n = unsafe {
                libc::write(
                    guard.get_inner().as_raw_fd(),
                    batch[offset..].as_ptr() as *const libc::c_void,
                    batch.len() - offset,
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
                    alive.store(false, Ordering::Release);
                    fail_all_pending(&pending, &demux).await;
                    disconnect_notify.notify_waiters();
                    return;
                }
            }
        }
        reset_frame_buffer(&mut batch);
        if let Some(ack) = close_after {
            if let Some(tx) = ack {
                let _ = tx.send(());
            }
            return;
        }
    }
}

async fn ws_writer_loop(
    mut writer: WsWriter,
    mut rx: mpsc::UnboundedReceiver<OutgoingWire>,
    pending: PendingMap,
    demux: Arc<CdpEventDemux>,
    alive: Arc<AtomicBool>,
    disconnect_notify: Arc<Notify>,
) {
    while let Some(msg) = rx.recv().await {
        match msg {
            OutgoingWire::Json(bytes) => {
                if let Err(err) = writer.write_frame(OPCODE_TEXT, &bytes).await {
                    warn!("CDP WebSocket write failed: {err}");
                    alive.store(false, Ordering::Release);
                    fail_all_pending(&pending, &demux).await;
                    disconnect_notify.notify_waiters();
                    return;
                }
            }
            OutgoingWire::Pong(payload) => {
                if let Err(err) = writer.write_frame(OPCODE_PONG, &payload).await {
                    warn!("CDP WebSocket pong write failed: {err}");
                    alive.store(false, Ordering::Release);
                    fail_all_pending(&pending, &demux).await;
                    disconnect_notify.notify_waiters();
                    return;
                }
            }
            OutgoingWire::Close(ack) => {
                writer.send_close_and_shutdown().await;
                if let Some(tx) = ack {
                    let _ = tx.send(());
                }
                return;
            }
        }
    }
    writer.send_close_and_shutdown().await;
}

#[allow(clippy::too_many_arguments)]
async fn ws_reader_loop(
    mut reader: WsReader,
    write_tx: mpsc::UnboundedSender<OutgoingWire>,
    pending: PendingMap,
    detached_sessions: Arc<DetachedSessions>,
    demux: Arc<CdpEventDemux>,
    main_frame_urls: UrlMap,
    alive: Arc<AtomicBool>,
    disconnect_notify: Arc<Notify>,
) {
    loop {
        match reader.read_message().await {
            Ok(Some(WsIncoming::Text(bytes))) | Ok(Some(WsIncoming::Binary(bytes))) => {
                if !bytes.is_empty() {
                    dispatch_incoming(
                        &bytes,
                        &pending,
                        &detached_sessions,
                        &demux,
                        &main_frame_urls,
                    )
                    .await;
                }
            }
            Ok(Some(WsIncoming::Ping(payload))) => {
                let _ = write_tx.send(OutgoingWire::Pong(payload));
            }
            Ok(Some(WsIncoming::Close)) => {
                debug!("CDP WebSocket received Close frame");
                let _ = write_tx.send(OutgoingWire::Close(None));
                break;
            }
            Ok(None) => {
                debug!("CDP WebSocket reached EOF");
                break;
            }
            Err(err) => {
                if alive.load(Ordering::Acquire) {
                    warn!("CDP WebSocket read error: {err}");
                }
                break;
            }
        }
    }
    alive.store(false, Ordering::Release);
    fail_all_pending(&pending, &demux).await;
    disconnect_notify.notify_waiters();
}

async fn reader_loop(
    read_fd: AsyncFd<OwnedFd>,
    pending: PendingMap,
    detached_sessions: Arc<DetachedSessions>,
    demux: Arc<CdpEventDemux>,
    main_frame_urls: UrlMap,
    alive: Arc<AtomicBool>,
    disconnect_notify: Arc<Notify>,
) {
    let mut buf = Vec::with_capacity(INITIAL_READ_BUF_CAP);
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
                        dispatch_incoming(
                            &buf,
                            &pending,
                            &detached_sessions,
                            &demux,
                            &main_frame_urls,
                        )
                        .await;
                        reset_frame_buffer(&mut buf);
                    }
                    unread = &unread[end + 1..];
                }
                buf.extend_from_slice(unread);
            } else if n == 0 {
                debug!("CDP pipe reached EOF");
                alive.store(false, Ordering::Release);
                fail_all_pending(&pending, &demux).await;
                disconnect_notify.notify_waiters();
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
                alive.store(false, Ordering::Release);
                fail_all_pending(&pending, &demux).await;
                disconnect_notify.notify_waiters();
                return;
            }
        }
    }
    alive.store(false, Ordering::Release);
    fail_all_pending(&pending, &demux).await;
    disconnect_notify.notify_waiters();
}

async fn fail_all_pending(pending: &PendingMap, demux: &CdpEventDemux) {
    demux.close_all();
    let mut map = pending.lock().await;
    for (_, (_, tx)) in map.drain() {
        let _ = tx.send(Err(EngineError::Disconnected(
            "Chromium disconnected".to_string(),
        )));
    }
}

async fn fail_session_pending(
    pending: &PendingMap,
    detached_sessions: &DetachedSessions,
    gone_sid: &str,
    reason: &'static str,
) {
    let mut map = pending.lock().await;
    detached_sessions.mark_detached(gone_sid, reason);
    let gone_ids: Vec<u64> = map
        .iter()
        .filter_map(|(&id, (sid, _))| (sid.as_deref() == Some(gone_sid)).then_some(id))
        .collect();
    for id in gone_ids {
        if let Some((_, tx)) = map.remove(&id) {
            let _ = tx.send(Err(EngineError::Disconnected(reason.to_string())));
        }
    }
}

async fn dispatch_incoming(
    slice: &[u8],
    pending: &PendingMap,
    detached_sessions: &DetachedSessions,
    demux: &CdpEventDemux,
    main_frame_urls: &UrlMap,
) {
    let Ok(msg) = serde_json::from_slice::<CdpIncoming>(slice) else {
        return;
    };

    if let Some(id) = msg.id {
        if msg.error.is_none() {
            if let Some(new_sid) = msg
                .result
                .as_ref()
                .and_then(|r| r.get("sessionId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                detached_sessions.clear_detached(new_sid);
                demux.pre_register_session(new_sid);
            }
        }
        let entry = pending.lock().await.remove(&id);
        if let Some((_, tx)) = entry {
            let res = if let Some(err) = msg.error {
                Err(map_cdp_error(err.code, err.message))
            } else {
                Ok(msg.result.unwrap_or(Value::Null))
            };
            let _ = tx.send(res);
        }
    } else if let Some(method) = msg.method {
        let params = msg.params.unwrap_or(Value::Null);
        if method == "Target.attachedToTarget" {
            if let Some(new_sid) = params["sessionId"].as_str().filter(|s| !s.is_empty()) {
                detached_sessions.clear_detached(new_sid);
            }
        }
        let gone_sid: Option<(String, &'static str)> = match method.as_str() {
            "Target.detachedFromTarget" => params["sessionId"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(|s| (s.to_string(), CDP_TARGET_DETACHED_REASON)),
            "Inspector.detached" => msg
                .session_id
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|s| (s.to_string(), CDP_TARGET_DETACHED_REASON)),
            "Inspector.targetCrashed" => msg
                .session_id
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|s| (s.to_string(), CDP_TARGET_CRASHED_REASON)),
            _ => None,
        };
        record_main_frame_url(main_frame_urls, msg.session_id.as_deref(), &method, &params);
        demux.route_event(CdpEvent {
            session_id: msg.session_id,
            method,
            params,
        });
        if let Some((ref gone, reason)) = gone_sid {
            fail_session_pending(pending, detached_sessions, gone, reason).await;
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn per_session_demux_delivers_all_events_under_heavy_burst_without_lag() {
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let detached = DetachedSessions::default();
        let demux = CdpEventDemux::default();
        let urls: UrlMap = Arc::default();

        const SESSIONS: usize = 8;
        const EVENTS_PER_SESSION: usize = 1024; // 8,192 total (> 4,096 old 2x cap)

        let mut receivers: Vec<(String, mpsc::UnboundedReceiver<CdpEvent>)> = (0..SESSIONS)
            .map(|i| {
                let sid = format!("sess-{i}");
                let rx = demux.subscribe_session(&sid);
                (sid, rx)
            })
            .collect();
        let mut browser_rx = demux.subscribe_browser();

        // Interleave >8,192 events across all 8 sessions + browser-level tracing chunks
        // BEFORE reading a single receiver (which would have overflowed the old 2048 broadcast 4x over).
        for seq in 0..EVENTS_PER_SESSION {
            for i in 0..SESSIONS {
                let raw = serde_json::to_vec(&json!({
                    "sessionId": format!("sess-{i}"),
                    "method": "Fetch.requestPaused",
                    "params": { "requestId": format!("req-{i}-{seq}"), "seq": seq }
                }))
                .unwrap();
                dispatch_incoming(&raw, &pending, &detached, &demux, &urls).await;
            }
            if seq % 4 == 0 {
                let raw_browser = serde_json::to_vec(&json!({
                    "method": "Tracing.dataCollected",
                    "params": { "chunk": seq }
                }))
                .unwrap();
                dispatch_incoming(&raw_browser, &pending, &detached, &demux, &urls).await;
            }
        }

        for (i, (sid, rx)) in receivers.iter_mut().enumerate() {
            let mut count = 0usize;
            while let Ok(ev) = rx.try_recv() {
                assert_eq!(ev.session_id.as_deref(), Some(sid.as_str()));
                assert_eq!(ev.method, "Fetch.requestPaused");
                assert_eq!(ev.params["seq"].as_u64(), Some(count as u64));
                assert_eq!(
                    ev.params["requestId"].as_str(),
                    Some(format!("req-{i}-{count}").as_str())
                );
                count += 1;
            }
            assert_eq!(
                count, EVENTS_PER_SESSION,
                "session {sid} dropped events under burst load"
            );
        }

        let mut browser_count = 0usize;
        while let Ok(ev) = browser_rx.try_recv() {
            assert!(ev.session_id.is_none());
            assert_eq!(ev.method, "Tracing.dataCollected");
            browser_count += 1;
        }
        assert_eq!(browser_count, EVENTS_PER_SESSION / 4);
    }

    #[tokio::test]
    async fn early_oopif_and_attach_events_are_buffered_and_cleaned_up_on_detach() {
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let detached = DetachedSessions::default();
        let demux = CdpEventDemux::default();
        let urls: UrlMap = Arc::default();

        let mut parent_rx = demux.subscribe_session("parent-sid");

        // 1. OOPIF attaches via parent session event, immediately followed by an OOPIF event
        //    BEFORE any task has called `subscribe_session("oopif-sid")`.
        let attached = serde_json::to_vec(&json!({
            "sessionId": "parent-sid",
            "method": "Target.attachedToTarget",
            "params": {
                "sessionId": "oopif-sid",
                "targetInfo": { "type": "iframe", "targetId": "frame-1", "url": "https://b.test/" },
                "waitingForDebugger": true
            }
        }))
        .unwrap();
        dispatch_incoming(&attached, &pending, &detached, &demux, &urls).await;

        let early_dialog = serde_json::to_vec(&json!({
            "sessionId": "oopif-sid",
            "method": "Page.javascriptDialogOpening",
            "params": { "type": "alert", "message": "from-oopif" }
        }))
        .unwrap();
        dispatch_incoming(&early_dialog, &pending, &detached, &demux, &urls).await;

        assert_eq!(parent_rx.try_recv().unwrap().method, "Target.attachedToTarget");

        // First subscriber on `oopif-sid` receives the buffered early event.
        let mut oopif_rx1 = demux.subscribe_session("oopif-sid");
        // Second (late) subscriber only receives events arriving after it subscribed.
        let mut oopif_rx2 = demux.subscribe_session("oopif-sid");

        let ev1 = oopif_rx1.try_recv().expect("early OOPIF event buffered");
        assert_eq!(ev1.method, "Page.javascriptDialogOpening");
        assert_eq!(ev1.params["message"], "from-oopif");
        assert!(oopif_rx2.try_recv().is_err());

        // 2. Detaching `oopif-sid` notifies `oopif_rx*` and removes `oopif-sid` from the demux map.
        let detached_ev = serde_json::to_vec(&json!({
            "sessionId": "parent-sid",
            "method": "Target.detachedFromTarget",
            "params": { "sessionId": "oopif-sid" }
        }))
        .unwrap();
        dispatch_incoming(&detached_ev, &pending, &detached, &demux, &urls).await;

        assert_eq!(parent_rx.try_recv().unwrap().method, "Target.detachedFromTarget");
        assert_eq!(oopif_rx1.try_recv().unwrap().method, "Target.detachedFromTarget");
        assert!(
            matches!(
                oopif_rx1.try_recv(),
                Err(mpsc::error::TryRecvError::Disconnected)
            ),
            "detached session channel must be closed"
        );

        // Dropping the remaining `parent_rx` and sending an event (or calling remove_session)
        // leaves zero tracked sessions in the demux map.
        drop(parent_rx);
        let after_drop = serde_json::to_vec(&json!({
            "sessionId": "parent-sid",
            "method": "Page.loadEventFired",
            "params": {}
        }))
        .unwrap();
        dispatch_incoming(&after_drop, &pending, &detached, &demux, &urls).await;
        assert_eq!(demux.tracked_session_count(), 0);
    }

    #[tokio::test]
    async fn session_detach_and_crash_fail_only_matching_pending_calls_and_track_detached() {
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let detached = DetachedSessions::default();
        let demux = CdpEventDemux::default();
        let urls: UrlMap = Arc::default();

        let (tx_gone_1, rx_gone_1) = oneshot::channel();
        let (tx_keep, mut rx_keep) = oneshot::channel();
        let (tx_crashed, rx_crashed) = oneshot::channel();
        {
            let mut g = pending.lock().await;
            g.insert(1, (Some("popup-sid".to_string()), tx_gone_1));
            g.insert(2, (Some("main-sid".to_string()), tx_keep));
            g.insert(3, (Some("crash-sid".to_string()), tx_crashed));
        }

        // Parent-session-scoped Target.detachedFromTarget fails popup-sid only.
        let detach_msg = serde_json::to_vec(&json!({
            "sessionId": "parent-sid",
            "method": "Target.detachedFromTarget",
            "params": { "sessionId": "popup-sid" }
        }))
        .unwrap();
        dispatch_incoming(&detach_msg, &pending, &detached, &demux, &urls).await;

        assert!(matches!(
            rx_gone_1.await.unwrap(),
            Err(EngineError::Disconnected(ref msg)) if msg == CDP_TARGET_DETACHED_REASON
        ));
        assert!(detached.is_detached("popup-sid"));
        assert_eq!(detached.reason("popup-sid"), Some(CDP_TARGET_DETACHED_REASON));
        assert!(!detached.is_detached("main-sid"));
        assert!(rx_keep.try_recv().is_err());

        // Inspector.targetCrashed fails crash-sid with distinct crash reason.
        let crash_msg = serde_json::to_vec(&json!({
            "sessionId": "crash-sid",
            "method": "Inspector.targetCrashed",
            "params": {}
        }))
        .unwrap();
        dispatch_incoming(&crash_msg, &pending, &detached, &demux, &urls).await;
        assert!(matches!(
            rx_crashed.await.unwrap(),
            Err(EngineError::Disconnected(ref msg)) if msg == CDP_TARGET_CRASHED_REASON
        ));
        assert!(detached.is_detached("crash-sid"));
        assert_eq!(detached.reason("crash-sid"), Some(CDP_TARGET_CRASHED_REASON));
        assert!(rx_keep.try_recv().is_err());

        // A follow-up Target.detachedFromTarget for the crashed session must not downgrade
        // its recorded reason back to benign detach.
        let follow_detach = serde_json::to_vec(&json!({
            "sessionId": "parent-sid",
            "method": "Target.detachedFromTarget",
            "params": { "sessionId": "crash-sid" }
        }))
        .unwrap();
        dispatch_incoming(&follow_detach, &pending, &detached, &demux, &urls).await;
        assert_eq!(detached.reason("crash-sid"), Some(CDP_TARGET_CRASHED_REASON));
    }

    #[test]
    fn oversized_read_buffer_shrinks_back_to_64kib_after_large_frame() {
        let mut buf = Vec::with_capacity(INITIAL_READ_BUF_CAP);
        buf.extend(std::iter::repeat_n(b'x', 4 * 1024 * 1024));
        assert!(buf.capacity() >= 4 * 1024 * 1024);

        reset_frame_buffer(&mut buf);
        assert!(buf.is_empty());
        assert!(
            buf.capacity() <= MAX_RETAINED_READ_BUF_CAP && buf.capacity() >= INITIAL_READ_BUF_CAP,
            "unexpected post-shrink capacity: {}",
            buf.capacity()
        );

        // Normal frames (<= 1 MiB) retain their buffer without reallocating on every message.
        buf.extend(std::iter::repeat_n(b'y', 128 * 1024));
        let cap_before = buf.capacity();
        assert!(cap_before <= MAX_RETAINED_READ_BUF_CAP);
        reset_frame_buffer(&mut buf);
        assert_eq!(buf.capacity(), cap_before);
    }

    #[test]
    fn subscribe_after_close_all_returns_disconnected_without_leaking() {
        let demux = CdpEventDemux::default();
        let mut pre_sess = demux.subscribe_session("s1");
        let mut pre_browser = demux.subscribe_browser();
        assert_eq!(demux.tracked_session_count(), 1);

        demux.close_all();
        assert_eq!(demux.tracked_session_count(), 0);
        assert!(matches!(
            pre_sess.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        ));
        assert!(matches!(
            pre_browser.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        ));

        // Late subscriptions and pre-registrations after `close_all` must immediately
        // return disconnected receivers and insert zero entries into `DemuxInner`.
        demux.pre_register_session("s2");
        let mut late_sess = demux.subscribe_session("s2");
        let mut late_browser = demux.subscribe_browser();
        assert!(matches!(
            late_sess.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        ));
        assert!(matches!(
            late_browser.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        ));
        assert_eq!(demux.tracked_session_count(), 0);
    }
}
