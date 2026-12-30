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

const READ_BUF_SHRINK_THRESHOLD: usize = 1024 * 1024;
const READ_BUF_SHRUNK_CAPACITY: usize = 64 * 1024;

fn shrink_read_buf_if_oversized(buf: &mut Vec<u8>) {
    if buf.capacity() > READ_BUF_SHRINK_THRESHOLD {
        *buf = Vec::with_capacity(READ_BUF_SHRUNK_CAPACITY);
    }
}

async fn fail_all_pending(alive: &AtomicBool, pending: &PendingRpcMap) {
    alive.store(false, Ordering::SeqCst);
    pending.lock().await.clear();
}

fn spawn_io_tasks(
    stream: UnixStream,
    alive: Arc<AtomicBool>,
    pending: PendingRpcMap,
    page_sinks: Arc<Mutex<HashMap<String, PageEventDispatch>>>,
) -> mpsc::UnboundedSender<Vec<u8>> {
    let (mut rd, mut wr) = stream.into_split();
    let (writer_tx, mut writer_rx) = mpsc::unbounded_channel::<Vec<u8>>();

    let write_alive = Arc::clone(&alive);
    let write_pending = Arc::clone(&pending);
    tokio::spawn(async move {
        const MAX_COALESCE_BYTES: usize = 256 * 1024;
        let mut batch = Vec::with_capacity(4096);
        while let Some(first) = writer_rx.recv().await {
            batch.clear();
            batch.extend_from_slice(&first);
            while batch.len() < MAX_COALESCE_BYTES {
                match writer_rx.try_recv() {
                    Ok(next) => batch.extend_from_slice(&next),
                    Err(_) => break,
                }
            }
            if wr.write_all(&batch).await.is_err() {
                break;
            }
            shrink_read_buf_if_oversized(&mut batch);
        }
        fail_all_pending(&write_alive, &write_pending).await;
    });

    let read_alive = Arc::clone(&alive);
    let read_pending = Arc::clone(&pending);
    let read_sinks = Arc::clone(&page_sinks);
    tokio::spawn(async move {
        let mut buf = Vec::with_capacity(READ_BUF_SHRUNK_CAPACITY);
        loop {
            let mut hdr = [0u8; 4];
            if rd.read_exact(&mut hdr).await.is_err() {
                break;
            }
            let len = u32::from_be_bytes(hdr) as usize;
            if len == 0 || len > 64 * 1024 * 1024 {
                break;
            }
            buf.resize(len, 0);
            if rd.read_exact(&mut buf[..len]).await.is_err() {
                break;
            }
            let parsed = serde_json::from_slice::<Value>(&buf[..len]);
            shrink_read_buf_if_oversized(&mut buf);
            let Ok(mut val) = parsed else {
                continue;
            };
            let id = val.get("id").and_then(Value::as_u64).unwrap_or(0);
            if id > 0 {
                let tx_opt = { read_pending.lock().await.remove(&id) };
                if let Some(tx) = tx_opt {
                    if val.get("ok").and_then(Value::as_bool).unwrap_or(false) {
                        let result = val
                            .as_object_mut()
                            .and_then(|o| o.remove("result"))
                            .unwrap_or(Value::Null);
                        let _ = tx.send(Ok(result));
                    } else {
                        let msg = val
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown WebKit helper error")
                            .to_string();
                        let _ = tx.send(Err(msg));
                    }
                }
            } else if let Some(ev_name) = val.get("event").and_then(Value::as_str) {
                let page_id = val.get("page_id").and_then(Value::as_str).unwrap_or("");
                let payload = val.get("payload").unwrap_or(&Value::Null);
                let sink_opt = { read_sinks.lock().await.get(page_id).cloned() };
                if let Some(sink) = sink_opt {
                    dispatch_push_event(&sink, ev_name, payload).await;
                }
            }
        }

        fail_all_pending(&read_alive, &read_pending).await;
    });

    writer_tx
}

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
        // Never leak daemon or external CDP secrets into spawned WebKit helper processes.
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

        let alive = Arc::new(AtomicBool::new(true));
        let pending: PendingRpcMap = Arc::new(Mutex::new(HashMap::new()));
        let page_sinks: Arc<Mutex<HashMap<String, PageEventDispatch>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let writer_tx = spawn_io_tasks(
            stream,
            Arc::clone(&alive),
            Arc::clone(&pending),
            Arc::clone(&page_sinks),
        );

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

        let playright_bootstrap_js = format!(
            "{}\n;\n{}\n;\n{}",
            playright_engine::dom_js::PLAYRIGHT_WORLD_BOOTSTRAP_JS,
            playright_engine::dom_js::dom_helpers_install_js(),
            playright_engine::locator_js::LOCATOR_RUNTIME_INSTALL_JS
        );
        let _ = transport
            .call(
                "ping",
                json!({
                    "playright_bootstrap_js": playright_bootstrap_js,
                    "main_world_secret_track_js": playright_engine::dom_js::MAIN_WORLD_SECRET_TRACK_JS,
                    "settle_probe_js": playright_engine::dom_js::SETTLE_PROBE_JS,
                }),
            )
            .await?;
        Ok(transport)
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Fast atomic liveness check for per-RPC hot paths (zero syscalls).
    /// Reader/writer EOF or error clears `alive` immediately; call [`Self::health_check`]
    /// for an explicit OS process liveness probe (`try_wait` + `kill(0)`).
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    /// Performs an explicit OS-level process liveness check (`try_wait` + `kill(pid, 0)`),
    /// updating the atomic `alive` flag if the helper process has exited.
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
            let pid = self.pid as i32;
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
        // Coalesce 4-byte BE length prefix + JSON payload into one contiguous buffer so
        // `writer_loop` emits them in a single `write_all` syscall.
        let mut frame = Vec::with_capacity(128);
        frame.extend_from_slice(&[0u8; 4]);
        serde_json::to_writer(&mut frame, &msg)
            .map_err(|e| EngineError::Internal(format!("serialize webkit rpc error: {e}")))?;
        let payload_len = (frame.len() - 4) as u32;
        frame[..4].copy_from_slice(&payload_len.to_be_bytes());

        let (tx, rx) = oneshot::channel();
        {
            let mut pend = self.pending.lock().await;
            if !self.alive.load(Ordering::Acquire) {
                return Err(EngineError::Disconnected(
                    "playright-webkit helper disconnected".into(),
                ));
            }
            pend.insert(id, tx);
        }
        if self.writer_tx.send(frame).is_err() {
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
        fail_all_pending(&self.alive, &self.pending).await;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    impl WebKitTransport {
        fn from_test_stream(stream: UnixStream) -> Arc<Self> {
            let alive = Arc::new(AtomicBool::new(true));
            let pending: PendingRpcMap = Arc::new(Mutex::new(HashMap::new()));
            let page_sinks: Arc<Mutex<HashMap<String, PageEventDispatch>>> =
                Arc::new(Mutex::new(HashMap::new()));
            let writer_tx = spawn_io_tasks(
                stream,
                Arc::clone(&alive),
                Arc::clone(&pending),
                Arc::clone(&page_sinks),
            );
            Arc::new(Self {
                pid: 0,
                socket_path: PathBuf::new(),
                shm_prefix: String::new(),
                child: Mutex::new(None),
                alive,
                next_id: AtomicU64::new(1),
                writer_tx,
                pending,
                page_sinks,
            })
        }
    }

    #[test]
    fn oversized_read_buffer_shrinks_back_to_64_kib() {
        let mut small = Vec::with_capacity(READ_BUF_SHRUNK_CAPACITY);
        small.resize(32 * 1024, 1);
        let cap_before = small.capacity();
        shrink_read_buf_if_oversized(&mut small);
        assert_eq!(small.capacity(), cap_before);

        let mut large = Vec::with_capacity(2 * 1024 * 1024);
        large.resize(1500 * 1024, 2);
        assert!(large.capacity() > READ_BUF_SHRINK_THRESHOLD);
        shrink_read_buf_if_oversized(&mut large);
        assert_eq!(large.capacity(), READ_BUF_SHRUNK_CAPACITY);
        assert!(large.is_empty());
    }

    #[tokio::test]
    async fn pending_caller_fails_immediately_on_reader_eof() {
        let (client, server) = UnixStream::pair().expect("UnixStream::pair");
        let transport = WebKitTransport::from_test_stream(client);

        let started = Instant::now();
        let call_task = {
            let t = Arc::clone(&transport);
            tokio::spawn(async move {
                t.call_with_timeout("ping", json!({}), Duration::from_secs(30))
                    .await
            })
        };

        // Give the request a moment to enter `pending`, then drop the peer to simulate helper crash.
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(server);

        let res = call_task.await.expect("join call task");
        let elapsed = started.elapsed();
        assert!(
            matches!(res, Err(EngineError::Disconnected(_))),
            "expected EngineError::Disconnected, got {res:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "caller hung instead of failing immediately on EOF: {elapsed:?}"
        );
        assert!(!transport.is_alive());
    }

    #[tokio::test]
    async fn pending_caller_fails_immediately_when_writer_fails() {
        use std::os::fd::AsRawFd as _;

        let (client, server) = UnixStream::pair().expect("UnixStream::pair");
        // Shut down only the client's write half so wr.write_all fails immediately with EPIPE
        // while the read half remains open (reader has NOT received EOF).
        unsafe {
            libc::shutdown(client.as_raw_fd(), libc::SHUT_WR);
        }
        let transport = WebKitTransport::from_test_stream(client);

        let started = Instant::now();
        let res = transport
            .call_with_timeout("eval", json!({ "code": "1+1" }), Duration::from_secs(30))
            .await;
        let elapsed = started.elapsed();

        assert!(
            matches!(res, Err(EngineError::Disconnected(_))),
            "expected EngineError::Disconnected on writer exit, got {res:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "caller hung instead of failing immediately on writer error: {elapsed:?}"
        );
        assert!(!transport.is_alive());
        drop(server);
    }
}
