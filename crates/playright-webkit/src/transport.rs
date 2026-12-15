use std::collections::{HashMap, VecDeque};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use playright_engine::{EngineError, EngineRawEvent};
use playright_protocol::{
    ErrorCode, ExposedBindingCallPayload, InterceptedDialogPayload, InterceptedRequestPayload,
    TelemetryEventKind,
};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::{broadcast, mpsc, oneshot, Mutex, Notify};
use tracing::warn;

#[derive(Debug)]
pub struct PageRouteSink {
    pub intercept_queue: VecDeque<InterceptedRequestPayload>,
    pub intercept_notify: Arc<Notify>,
    pub dialog_queue: VecDeque<InterceptedDialogPayload>,
    pub dialog_notify: Arc<Notify>,
    pub binding_queue: VecDeque<ExposedBindingCallPayload>,
    pub binding_notify: Arc<Notify>,
    /// Main-frame URL after the latest navigation, numbered (`EnginePage::committed_url`).
    /// Set by the reader before any later reply resolves.
    pub committed_url: Option<(String, u64)>,
}

impl PageRouteSink {
    pub fn new() -> Self {
        Self {
            intercept_queue: VecDeque::new(),
            intercept_notify: Arc::new(Notify::new()),
            dialog_queue: VecDeque::new(),
            dialog_notify: Arc::new(Notify::new()),
            binding_queue: VecDeque::new(),
            binding_notify: Arc::new(Notify::new()),
            committed_url: None,
        }
    }
}

#[derive(Clone)]
pub struct PageEventDispatch {
    pub events_tx: broadcast::Sender<EngineRawEvent>,
    pub routes: Arc<Mutex<PageRouteSink>>,
}

type PendingRpcMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

pub struct WebKitTransport {
    pid: u32,
    socket_path: PathBuf,
    shm_prefix: String,
    child: Mutex<Option<Child>>,
    alive: Arc<AtomicBool>,
    next_id: AtomicU64,
    writer_tx: mpsc::UnboundedSender<Vec<u8>>,
    pending: PendingRpcMap,
    page_sinks: Arc<Mutex<HashMap<String, PageEventDispatch>>>,
}

static NEXT_WK_INSTANCE: AtomicU64 = AtomicU64::new(1);

impl WebKitTransport {
    pub async fn spawn(binary: &Path, runtime_dir: &Path) -> Result<Arc<Self>, EngineError> {
        let daemon_pid = std::process::id();
        let instance_id = NEXT_WK_INSTANCE.fetch_add(1, Ordering::Relaxed);
        let socket_path = runtime_dir.join(format!("wk-{daemon_pid}-{instance_id}.sock"));
        let _ = std::fs::remove_file(&socket_path);
        let shm_prefix = format!("/prwk_{daemon_pid}_{instance_id}");

        let mut cmd = Command::new(binary);
        if let Some(root) = playright_engine::DOWNLOAD_ROOT.get() {
            cmd.env("PLAYRIGHT_DOWNLOAD_ROOT", root.join("webkit"));
        }
        cmd.args([
            "--socket",
            &socket_path.to_string_lossy(),
            "--parent-pid",
            &daemon_pid.to_string(),
            "--shm-prefix",
            &shm_prefix,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

        #[cfg(unix)]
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
                cmd.pre_exec(move || {
                    for fd in 3..max_fd {
                        let _ = libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                    }
                    Ok(())
                });
            }
        }

        let mut child = cmd.spawn().map_err(|e| {
            EngineError::coded(
                ErrorCode::EngineUnavailable,
                format!("failed to spawn playright-webkit {}: {e}", binary.display()),
                false,
            )
        })?;
        let pid = child.id();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
        let stream = loop {
            if socket_path.exists() {
                if let Ok(s) = UnixStream::connect(&socket_path).await {
                    break s;
                }
            }
            if let Ok(Some(status)) = child.try_wait() {
                let mut err_txt = String::new();
                if let Some(mut se) = child.stderr.take() {
                    use std::io::Read as _;
                    let _ = se.read_to_string(&mut err_txt);
                }
                return Err(EngineError::coded(
                    ErrorCode::EngineUnavailable,
                    format!("playright-webkit exited early ({status}): {err_txt}"),
                    false,
                ));
            }
            if tokio::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(EngineError::coded(
                    ErrorCode::EngineUnavailable,
                    "timed out waiting for playright-webkit Unix socket",
                    true,
                ));
            }
            tokio::time::sleep(Duration::from_millis(8)).await;
        };

        let (mut rd, mut wr) = stream.into_split();
        let (writer_tx, mut writer_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let alive = Arc::new(AtomicBool::new(true));
        let pending: PendingRpcMap = Arc::new(Mutex::new(HashMap::new()));
        let page_sinks: Arc<Mutex<HashMap<String, PageEventDispatch>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let write_alive = Arc::clone(&alive);
        tokio::spawn(async move {
            while let Some(frame) = writer_rx.recv().await {
                let len = (frame.len() as u32).to_be_bytes();
                if wr.write_all(&len).await.is_err() || wr.write_all(&frame).await.is_err() {
                    write_alive.store(false, Ordering::SeqCst);
                    break;
                }
            }
        });

        let read_alive = Arc::clone(&alive);
        let read_pending = Arc::clone(&pending);
        let read_sinks = Arc::clone(&page_sinks);
        tokio::spawn(async move {
            loop {
                let mut hdr = [0u8; 4];
                if rd.read_exact(&mut hdr).await.is_err() {
                    break;
                }
                let len = u32::from_be_bytes(hdr) as usize;
                if len == 0 || len > 64 * 1024 * 1024 {
                    break;
                }
                let mut buf = vec![0u8; len];
                if rd.read_exact(&mut buf).await.is_err() {
                    break;
                }
                let Ok(val) = serde_json::from_slice::<Value>(&buf) else {
                    continue;
                };
                let id = val["id"].as_u64().unwrap_or(0);
                if id > 0 {
                    let tx_opt = { read_pending.lock().await.remove(&id) };
                    if let Some(tx) = tx_opt {
                        if val["ok"].as_bool().unwrap_or(false) {
                            let _ = tx.send(Ok(val["result"].clone()));
                        } else {
                            let msg = val["error"]
                                .as_str()
                                .unwrap_or("unknown WebKit helper error")
                                .to_string();
                            let _ = tx.send(Err(msg));
                        }
                    }
                } else if let Some(ev_name) = val["event"].as_str() {
                    let page_id = val["page_id"].as_str().unwrap_or("");
                    let payload = &val["payload"];
                    let sink_opt = { read_sinks.lock().await.get(page_id).cloned() };
                    if let Some(sink) = sink_opt {
                        dispatch_push_event(&sink, ev_name, payload).await;
                    }
                }
            }

            read_alive.store(false, Ordering::SeqCst);
            let mut pend = read_pending.lock().await;
            pend.clear();
        });

        let transport = Arc::new(Self {
            pid,
            socket_path,
            shm_prefix,
            child: Mutex::new(Some(child)),
            alive,
            next_id: AtomicU64::new(1),
            writer_tx,
            pending,
            page_sinks,
        });

        let _ = transport.call("ping", json!({})).await?;
        Ok(transport)
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn is_alive(&self) -> bool {
        if !self.alive.load(Ordering::SeqCst) {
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
            let pid = self.pid as i32;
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

    pub async fn register_page(&self, page_id: &str, dispatch: PageEventDispatch) {
        self.page_sinks
            .lock()
            .await
            .insert(page_id.to_string(), dispatch);
    }

    pub async fn unregister_page(&self, page_id: &str) {
        self.page_sinks.lock().await.remove(page_id);
    }

    pub async fn call(&self, op: &str, params: Value) -> Result<Value, EngineError> {
        self.call_with_timeout(op, params, Duration::from_secs(30))
            .await
    }

    pub async fn call_with_timeout(
        &self,
        op: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, EngineError> {
        if !self.is_alive() {
            return Err(EngineError::Disconnected(
                "playright-webkit helper disconnected".into(),
            ));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let msg = json!({
            "id": id,
            "op": op,
            "params": params,
        });
        let bytes = serde_json::to_vec(&msg)
            .map_err(|e| EngineError::Internal(format!("serialize webkit rpc error: {e}")))?;

        let (tx, rx) = oneshot::channel();
        {
            self.pending.lock().await.insert(id, tx);
        }
        if self.writer_tx.send(bytes).is_err() {
            self.pending.lock().await.remove(&id);
            return Err(EngineError::Disconnected(
                "playright-webkit write channel closed".into(),
            ));
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(val))) => Ok(val),
            Ok(Ok(Err(msg))) => {
                let code = if msg.contains("navigation timed out") {
                    ErrorCode::NavigationTimeout
                } else {
                    ErrorCode::ScriptEvaluationError
                };
                Err(EngineError::coded(code, msg, false))
            }
            Ok(Err(_)) => Err(EngineError::Disconnected(
                "playright-webkit response channel dropped".into(),
            )),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                Err(EngineError::coded(
                    ErrorCode::NavigationTimeout,
                    format!("playright-webkit RPC '{op}' timed out"),
                    true,
                ))
            }
        }
    }

    pub async fn shutdown(&self) {
        if self.is_alive() {
            let _ = tokio::time::timeout(
                Duration::from_millis(500),
                self.call("shutdown", json!({})),
            )
            .await;
        }
        self.alive.store(false, Ordering::SeqCst);
        let mut guard = self.child.lock().await;
        if let Some(mut c) = guard.take() {
            for _ in 0..10 {
                if let Ok(Some(_)) = c.try_wait() {
                    let _ = std::fs::remove_file(&self.socket_path);
                    self.unlink_shm_slots();
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let _ = c.kill();
            let _ = c.wait();
        }
        let _ = std::fs::remove_file(&self.socket_path);
        self.unlink_shm_slots();
    }
}

impl WebKitTransport {
    fn unlink_shm_slots(&self) {
        #[cfg(unix)]
        for i in 0..crate::shm::SHM_SLOT_COUNT {
            if let Ok(cname) = std::ffi::CString::new(format!("{}_{i}", self.shm_prefix)) {
                unsafe {
                    libc::shm_unlink(cname.as_ptr());
                }
            }
        }
    }
}

impl Drop for WebKitTransport {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.child.try_lock() {
            if let Some(mut c) = guard.take() {
                if let Ok(None) = c.try_wait() {
                    warn!("killing playright-webkit pid={} on Drop", c.id());
                    let _ = c.kill();
                    let _ = c.wait();
                }
            }
        }
        let _ = std::fs::remove_file(&self.socket_path);
        self.unlink_shm_slots();
    }
}

async fn dispatch_push_event(sink: &PageEventDispatch, event: &str, payload: &Value) {
    if matches!(event, "frame_navigated" | "url_changed" | "navigation_committed") {
        if let Some(url) = payload["url"].as_str().filter(|u| !u.is_empty()) {
            let mut guard = sink.routes.lock().await;
            if guard.committed_url.as_ref().map(|(u, _)| u.as_str()) != Some(url) {
                guard.committed_url = Some((url.to_string(), playright_engine::next_url_seq()));
            }
        }
    }
    match event {
        // `url_changed`: a same-document change (History API, fragment) of the main frame.
        "frame_navigated" | "url_changed" => {
            if let Some(url) = payload["url"].as_str() {
                let _ = sink.events_tx.send(EngineRawEvent::FrameNavigated {
                    url: url.to_string(),
                });
            }
        }
        "navigation_requested" => {
            let _ = sink.events_tx.send(EngineRawEvent::MainFrameNavigationRequested);
        }
        "navigation_committed" => {
            let url = payload["url"].as_str().unwrap_or_default().to_string();
            let _ = sink.events_tx.send(EngineRawEvent::MainFrameNavigationCommitted { url });
        }
        "navigation_ended" => {
            let _ = sink.events_tx.send(EngineRawEvent::MainFrameNavigationEnded);
        }
        "telemetry" => {
            if let Ok(kind) = serde_json::from_value::<TelemetryEventKind>(payload["kind"].clone()) {
                let _ = sink.events_tx.send(EngineRawEvent::Telemetry(kind));
            }
        }
        "route_intercepted" => {
            if let Ok(item) = serde_json::from_value::<InterceptedRequestPayload>(payload.clone()) {
                let mut guard = sink.routes.lock().await;
                // Bounded: a page flooding requests cannot grow the queue without limit.
                if guard.intercept_queue.len() >= 2048 {
                    guard.intercept_queue.pop_front();
                }
                guard.intercept_queue.push_back(item);
                guard.intercept_notify.notify_one();
            }
        }
        "dialog_opened" => {
            if let Ok(item) = serde_json::from_value::<InterceptedDialogPayload>(payload.clone()) {
                let mut guard = sink.routes.lock().await;
                guard.dialog_queue.push_back(item);
                guard.dialog_notify.notify_one();
            }
        }
        "binding_called" => {
            if let Ok(item) = serde_json::from_value::<ExposedBindingCallPayload>(payload.clone()) {
                let mut guard = sink.routes.lock().await;
                if guard.binding_queue.len() >= 2048 {
                    guard.binding_queue.pop_front();
                }
                guard.binding_queue.push_back(item);
                guard.binding_notify.notify_one();
            }
        }
        "target_crashed" => {
            let reason = payload["reason"]
                .as_str()
                .unwrap_or("WebContent process terminated")
                .to_string();
            let _ = sink
                .events_tx
                .send(EngineRawEvent::TargetCrashed { reason });
        }
        _ => {}
    }
}
