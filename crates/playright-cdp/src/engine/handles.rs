use super::*;

pub(super) const MAX_TRACKED_HANDLES: usize = 2048;

#[derive(Debug, Clone)]
pub(super) struct TrackedCdpHandle {
    pub(super) cdp_session_id: String,
    pub(super) frame_id: Option<String>,
}

#[derive(Default)]
pub(super) struct CdpHandleRegistry {
    pub(super) handles: HashMap<String, TrackedCdpHandle>,
    pub(super) order: VecDeque<String>,
}

/// Most events a raw CDP session keeps for its reader; older ones are dropped first.
pub(super) const RAW_CDP_QUEUE_CAP: usize = 10_000;
/// Maximum events drained per lock acquisition so bursts never starve `poll()` callers.
const MAX_POLL_BATCH: usize = 2048;
/// Longest a raw CDP session poll waits for an event.
pub(super) const RAW_CDP_POLL_MAX: Duration = Duration::from_secs(30);

pub(super) fn raw_cdp_session_detached(method: Option<&str>) -> EngineError {
    let prefix = method.map(|m| format!("{m}: ")).unwrap_or_default();
    EngineError::coded(
        ErrorCode::InvalidRequest,
        format!("{prefix}CDP session is detached (its page was closed, or it was not attached to this page)"),
        false,
    )
}

pub(super) struct RawCdpQueue {
    /// `(seq, { "seq", "method", "params" })`, oldest first.
    pub(super) queue: VecDeque<(u64, Value)>,
    pub(super) next_seq: u64,
}

struct RawCdpInner {
    state: std::sync::Mutex<RawCdpQueue>,
    detached: AtomicBool,
    notify: Notify,
}

impl RawCdpInner {
    /// Ingests a single event into `state` / `detached`. Returns `true` if a new event was queued
    /// or the session transitioned to detached.
    fn ingest_event(&self, state: &mut RawCdpQueue, session_id: Option<&str>, ev: CdpEvent) -> bool {
        match session_id {
            Some(id) => {
                if ev.session_id.as_deref() == Some(id) {
                    let seq = state.next_seq;
                    state.next_seq += 1;
                    if state.queue.len() >= RAW_CDP_QUEUE_CAP {
                        state.queue.pop_front();
                    }
                    state.queue.push_back((
                        seq,
                        json!({ "seq": seq, "method": ev.method, "params": ev.params }),
                    ));
                    true
                } else if ev.method == "Target.detachedFromTarget"
                    && ev.params["sessionId"].as_str() == Some(id)
                {
                    !self.detached.swap(true, Ordering::AcqRel)
                } else {
                    false
                }
            }
            None => {
                if ev.session_id.is_none() {
                    let seq = state.next_seq;
                    state.next_seq += 1;
                    if state.queue.len() >= RAW_CDP_QUEUE_CAP {
                        state.queue.pop_front();
                    }
                    state.queue.push_back((
                        seq,
                        json!({ "seq": seq, "method": ev.method, "params": ev.params }),
                    ));
                    true
                } else {
                    false
                }
            }
        }
    }

    fn drain_ready_locked(
        &self,
        rx: &mut mpsc::UnboundedReceiver<CdpEvent>,
        state: &mut RawCdpQueue,
        session_id: Option<&str>,
        max_batch: usize,
    ) -> (bool, bool) {
        let mut changed = false;
        let mut drained = 0usize;
        while drained < max_batch {
            match rx.try_recv() {
                Ok(ev) => {
                    drained += 1;
                    if self.ingest_event(state, session_id, ev) {
                        changed = true;
                    }
                }
                Err(mpsc::error::TryRecvError::Empty) => return (changed, false),
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    if !self.detached.swap(true, Ordering::AcqRel) {
                        changed = true;
                    }
                    return (changed, false);
                }
            }
        }
        (changed, true)
    }
}

/// A raw CDP session (`newCDPSession` or `newBrowserCDPSession`): a lightweight background
/// forwarder drains the per-session or browser-level receiver into a bounded queue and wakes
/// waiting pollers via `Notify`, so `poll()` never holds any lock across `.await` and concurrent
/// `timeout_ms == 0` post-command drains complete in microseconds while a long-poll sleeps.
pub(super) struct RawCdpSession {
    inner: Arc<RawCdpInner>,
    forwarder: tokio::task::JoinHandle<()>,
}

impl Drop for RawCdpSession {
    fn drop(&mut self) {
        self.forwarder.abort();
    }
}

impl RawCdpSession {
    pub(super) fn new(
        mut rx: mpsc::UnboundedReceiver<CdpEvent>,
        session_id: Option<String>,
    ) -> Self {
        let inner = Arc::new(RawCdpInner {
            state: std::sync::Mutex::new(RawCdpQueue {
                queue: VecDeque::new(),
                next_seq: 1,
            }),
            detached: AtomicBool::new(false),
            notify: Notify::new(),
        });

        // Synchronously drain any early events already buffered on `rx` so they are visible
        // immediately before the forwarder task is first polled. No `poll()` caller can contend
        // on `inner.state` yet, so drain the full pre-buffered queue before spawning the forwarder.
        {
            let mut state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let _ = inner.drain_ready_locked(&mut rx, &mut state, session_id.as_deref(), usize::MAX);
        }

        let fwd_inner = Arc::clone(&inner);
        let forwarder = tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                let (changed, hit_cap) = {
                    let mut state = fwd_inner.state.lock().unwrap_or_else(|e| e.into_inner());
                    let c1 = fwd_inner.ingest_event(&mut state, session_id.as_deref(), ev);
                    let (c2, hit_cap) = fwd_inner.drain_ready_locked(
                        &mut rx,
                        &mut state,
                        session_id.as_deref(),
                        MAX_POLL_BATCH.saturating_sub(1),
                    );
                    (c1 || c2, hit_cap)
                };
                if changed {
                    fwd_inner.notify.notify_waiters();
                }
                if hit_cap {
                    tokio::task::yield_now().await;
                }
            }
            {
                let _state = fwd_inner.state.lock().unwrap_or_else(|e| e.into_inner());
                fwd_inner.detached.store(true, Ordering::Release);
            }
            fwd_inner.notify.notify_waiters();
        });

        Self { inner, forwarder }
    }

    pub(super) fn is_detached(&self) -> bool {
        self.inner.detached.load(Ordering::Acquire)
    }

    pub(super) fn mark_detached(&self) {
        {
            let _state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            self.inner.detached.store(true, Ordering::Release);
        }
        self.inner.notify.notify_waiters();
    }

    pub(super) async fn poll(&self, after_seq: u64, timeout_ms: u64) -> (Vec<Value>, bool) {
        let deadline =
            tokio::time::Instant::now() + Duration::from_millis(timeout_ms).min(RAW_CDP_POLL_MAX);
        loop {
            let notified = self.inner.notify.notified();
            tokio::pin!(notified);
            // Register before reading state so any notification emitted after releasing the lock
            // wakes `notified` without lost wakeups.
            notified.as_mut().enable();

            {
                let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                while state.queue.front().is_some_and(|(seq, _)| *seq <= after_seq) {
                    state.queue.pop_front();
                }
                let is_detached = self.inner.detached.load(Ordering::Acquire);
                if !state.queue.is_empty()
                    || is_detached
                    || timeout_ms == 0
                    || tokio::time::Instant::now() >= deadline
                {
                    let events = state.queue.iter().map(|(_, ev)| ev.clone()).collect();
                    return (events, is_detached);
                }
            }

            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                while state.queue.front().is_some_and(|(seq, _)| *seq <= after_seq) {
                    state.queue.pop_front();
                }
                let events = state.queue.iter().map(|(_, ev)| ev.clone()).collect();
                return (events, self.inner.detached.load(Ordering::Acquire));
            }
        }
    }
}

impl ChromiumPage {
    pub(super) async fn register_handle(
        &self,
        object_id: String,
        cdp_session_id: String,
        frame_id: Option<String>,
    ) {
        let evicted = {
            let mut reg = self.handles.lock().await;
            let mut to_evict = None;
            if !reg.handles.contains_key(&object_id) {
                while reg.handles.len() >= MAX_TRACKED_HANDLES {
                    let Some(old_id) = reg.order.pop_front() else {
                        break;
                    };
                    if let Some(old_meta) = reg.handles.remove(&old_id) {
                        to_evict = Some((old_id, old_meta.cdp_session_id));
                        break;
                    }
                }
                reg.order.push_back(object_id.clone());
            }
            reg.handles.insert(
                object_id,
                TrackedCdpHandle {
                    cdp_session_id,
                    frame_id,
                },
            );
            to_evict
        };
        if let Some((old_id, old_sid)) = evicted {
            let _ = self
                .conn
                .call(
                    Some(&old_sid),
                    "Runtime.releaseObject",
                    Some(json!({ "objectId": old_id })),
                )
                .await;
        }
    }

    pub(super) async fn release_all_handles(&self) {
        let unique_sessions: Vec<String> = {
            let mut reg = self.handles.lock().await;
            if reg.handles.is_empty() {
                return;
            }
            reg.order.clear();
            let set: HashSet<String> = reg
                .handles
                .drain()
                .map(|(_, meta)| meta.cdp_session_id)
                .collect();
            set.into_iter().collect()
        };
        let release_futs = unique_sessions.iter().map(|sid| {
            self.conn.call(
                Some(sid.as_str()),
                "Runtime.releaseObjectGroup",
                Some(json!({ "objectGroup": PLAYRIGHT_REFS_OBJECT_GROUP })),
            )
        });
        let _ = join_all_futs(release_futs).await;
    }

    pub(super) async fn lookup_handle_owner(&self, handle_id: &str) -> (String, Option<String>) {
        let reg = self.handles.lock().await;
        if let Some(meta) = reg.handles.get(handle_id) {
            (meta.cdp_session_id.clone(), meta.frame_id.clone())
        } else {
            (self.cdp_session_id.clone(), None)
        }
    }

    pub(super) async fn resolve_handle_frame_context(
        &self,
        frame_id: Option<&str>,
    ) -> Result<(String, Option<i64>), EngineError> {
        let Some(fid) = frame_id.filter(|f| !f.is_empty()) else {
            return Ok((self.cdp_session_id.clone(), None));
        };
        let lookup = |guard: &PageTelemetryState| -> Option<(String, Option<i64>, bool)> {
            guard.frame_tree.get(fid).map(|f| {
                let is_session_root = f.frame_id == guard.main_frame_id
                    || guard.oopif_sessions.get(&f.cdp_session_id).map(String::as_str)
                        == Some(fid);
                (f.cdp_session_id.clone(), f.execution_context_id, is_session_root)
            })
        };
        let mut target = {
            let guard = self.telemetry.lock().await;
            if fid == guard.main_frame_id || fid == "main" {
                return Ok((self.cdp_session_id.clone(), None));
            }
            lookup(&guard)
        };
        if target.is_none() {
            let _ = self.list_frames().await;
            let guard = self.telemetry.lock().await;
            if fid == guard.main_frame_id {
                return Ok((self.cdp_session_id.clone(), None));
            }
            target = lookup(&guard);
        }
        let (mut cdp_sid, mut ctx_id, mut is_root) = target.ok_or_else(|| {
            EngineError::coded(
                ErrorCode::InvalidRequest,
                format!("frame '{fid}' was detached or not found"),
                false,
            )
        })?;
        // For a newly attached or navigating in-process iframe whose executionContextCreated
        // hasn't arrived yet, wait briefly before rejecting (mirroring `eval_in_frame_inner`).
        if !is_root && ctx_id.is_none() {
            let wait_deadline = tokio::time::Instant::now() + Duration::from_millis(500);
            while tokio::time::Instant::now() < wait_deadline {
                tokio::time::sleep(Duration::from_millis(25)).await;
                let guard = self.telemetry.lock().await;
                if let Some((sid, cid, root)) = lookup(&guard) {
                    cdp_sid = sid;
                    ctx_id = cid;
                    is_root = root;
                    if ctx_id.is_some() || is_root {
                        break;
                    }
                } else {
                    return Err(EngineError::coded(
                        ErrorCode::InvalidRequest,
                        format!("frame '{fid}' was detached or not found"),
                        false,
                    ));
                }
            }
        }
        if !is_root && ctx_id.is_none() {
            return Err(EngineError::coded(
                ErrorCode::InvalidRequest,
                format!("frame '{fid}' was detached or execution context unavailable"),
                false,
            ));
        }
        Ok((cdp_sid, ctx_id))
    }

    pub(super) async fn remote_object_to_descriptor(
        &self,
        obj: &Value,
        cdp_session_id: &str,
        frame_id: Option<&str>,
    ) -> RemoteHandleDescriptor {
        let js_type = obj["type"].as_str().unwrap_or("undefined").to_string();
        let subtype = obj["subtype"].as_str().map(String::from);
        let description = obj["description"].as_str();
        let unserializable_value = obj["unserializableValue"].as_str().map(String::from);
        let handle_id = obj["objectId"].as_str().map(String::from);
        let is_element = subtype.as_deref() == Some("node")
            && !description.unwrap_or("").starts_with('#');
        let value = if handle_id.is_none() {
            obj.get("value").cloned()
        } else {
            None
        };
        let preview = if is_element {
            format!("JSHandle@{}", description.unwrap_or("node"))
        } else if let Some(u) = unserializable_value.as_deref() {
            format!("JSHandle@{u}")
        } else if let Some(desc) = description {
            format!("JSHandle@{desc}")
        } else if let Some(v) = &value {
            match v {
                Value::Null => "JSHandle@null".to_string(),
                Value::Bool(b) => format!("JSHandle@{b}"),
                Value::Number(n) => format!("JSHandle@{n}"),
                Value::String(s) => format!("JSHandle@{s}"),
                _ => format!("JSHandle@{js_type}"),
            }
        } else {
            format!("JSHandle@{js_type}")
        };
        if let Some(oid) = handle_id.clone() {
            self.register_handle(
                oid,
                cdp_session_id.to_string(),
                frame_id.map(String::from),
            )
            .await;
        }
        RemoteHandleDescriptor {
            handle_id,
            is_element,
            js_type,
            subtype,
            preview,
            value,
            unserializable_value,
            frame_id: frame_id.map(String::from),
        }
    }
}

pub(super) fn cdp_args_from_handle_args(args: &[HandleArg]) -> Vec<Value> {
    args.iter()
        .map(|arg| match arg {
            HandleArg::Value { value } => json!({ "value": value }),
            HandleArg::Handle { handle_id } => json!({ "objectId": handle_id }),
            HandleArg::Undefined => json!({}),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_event(session_id: Option<&str>, method: &str, params: Value) -> CdpEvent {
        CdpEvent {
            session_id: session_id.map(String::from),
            method: method.to_string(),
            params,
        }
    }

    #[tokio::test]
    async fn raw_cdp_session_zero_timeout_poll_does_not_block_behind_long_poll() {
        let (tx, rx) = mpsc::unbounded_channel();
        let session = Arc::new(RawCdpSession::new(rx, Some("sid-1".to_string())));

        let long_session = Arc::clone(&session);
        let long_poll = tokio::spawn(async move { long_session.poll(0, 500).await });

        // Give the long-poll task a moment to park on `Notify::notified()`.
        tokio::time::sleep(Duration::from_millis(15)).await;

        let started = tokio::time::Instant::now();
        let (events, detached) = session.poll(0, 0).await;
        let elapsed = started.elapsed();

        assert!(events.is_empty());
        assert!(!detached);
        assert!(
            elapsed < Duration::from_millis(50),
            "timeout_ms=0 poll stalled for {elapsed:?} behind 500ms long-poll"
        );

        // Sending an event mid-wait immediately wakes the long-poller.
        let wake_start = tokio::time::Instant::now();
        tx.send(make_event(
            Some("sid-1"),
            "Runtime.consoleAPICalled",
            json!({ "type": "log" }),
        ))
        .unwrap();

        let (long_events, long_detached) = long_poll.await.unwrap();
        let wake_elapsed = wake_start.elapsed();
        assert!(!long_detached);
        assert_eq!(long_events.len(), 1);
        assert_eq!(long_events[0]["seq"], 1);
        assert_eq!(long_events[0]["method"], "Runtime.consoleAPICalled");
        assert!(
            wake_elapsed < Duration::from_millis(100),
            "long-poll took {wake_elapsed:?} to wake on incoming event"
        );
    }

    #[tokio::test]
    async fn raw_cdp_session_channel_close_wakes_long_poller_and_reports_detached() {
        let (tx, rx) = mpsc::unbounded_channel();
        let session = Arc::new(RawCdpSession::new(rx, Some("sid-close".to_string())));

        let waiter_session = Arc::clone(&session);
        let waiter = tokio::spawn(async move { waiter_session.poll(0, 500).await });
        tokio::time::sleep(Duration::from_millis(15)).await;

        let close_start = tokio::time::Instant::now();
        drop(tx);

        let (events, detached) = waiter.await.unwrap();
        let wake_elapsed = close_start.elapsed();
        assert!(events.is_empty());
        assert!(detached);
        assert!(session.is_detached());
        assert!(
            wake_elapsed < Duration::from_millis(100),
            "channel close took {wake_elapsed:?} to wake long-poller"
        );
    }

    #[tokio::test]
    async fn raw_cdp_session_detached_event_and_after_seq_and_overflow() {
        let (tx, rx) = mpsc::unbounded_channel();
        // Queue events before constructing RawCdpSession to verify synchronous initial drain.
        for i in 0..(RAW_CDP_QUEUE_CAP + 5) {
            tx.send(make_event(Some("sid-cap"), "Page.tick", json!({ "i": i })))
                .unwrap();
        }
        // Unrelated session event should be ignored.
        tx.send(make_event(Some("other-sid"), "Page.tick", json!({})))
            .unwrap();

        let session = Arc::new(RawCdpSession::new(rx, Some("sid-cap".to_string())));
        let (events, detached) = session.poll(0, 0).await;
        assert!(!detached);
        assert_eq!(events.len(), RAW_CDP_QUEUE_CAP);
        assert_eq!(events.first().unwrap()["seq"], 6);
        assert_eq!(events.last().unwrap()["seq"], (RAW_CDP_QUEUE_CAP + 5) as u64);

        let last_seq = (RAW_CDP_QUEUE_CAP + 5) as u64;
        let (after_events, _) = session.poll(last_seq, 0).await;
        assert!(after_events.is_empty());

        let waiter_session = Arc::clone(&session);
        let waiter = tokio::spawn(async move { waiter_session.poll(last_seq, 500).await });
        tokio::time::sleep(Duration::from_millis(15)).await;

        let detach_start = tokio::time::Instant::now();
        tx.send(make_event(
            None,
            "Target.detachedFromTarget",
            json!({ "sessionId": "sid-cap" }),
        ))
        .unwrap();
        let (detach_events, is_detached) = waiter.await.unwrap();
        assert!(detach_events.is_empty());
        assert!(is_detached);
        assert!(detach_start.elapsed() < Duration::from_millis(100));
    }
}

