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

/// A raw CDP session (`newCDPSession` or `newBrowserCDPSession`): its own per-session or
/// browser-level unbounded receiver, split from `queue` / `detached` so an active event-driven
/// `poll` never blocks concurrent `send` calls while waking in 0ms and batch-draining ready events.
pub(super) struct RawCdpSession {
    pub(super) rx: Mutex<mpsc::UnboundedReceiver<CdpEvent>>,
    pub(super) state: Mutex<RawCdpQueue>,
    pub(super) detached: AtomicBool,
}

impl RawCdpSession {
    pub(super) fn new(rx: mpsc::UnboundedReceiver<CdpEvent>) -> Self {
        Self {
            rx: Mutex::new(rx),
            state: Mutex::new(RawCdpQueue {
                queue: VecDeque::new(),
                next_seq: 1,
            }),
            detached: AtomicBool::new(false),
        }
    }

    pub(super) fn ingest_event(&self, state: &mut RawCdpQueue, session_id: Option<&str>, ev: CdpEvent) {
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
                } else if ev.method == "Target.detachedFromTarget"
                    && ev.params["sessionId"].as_str() == Some(id)
                {
                    self.detached.store(true, Ordering::Release);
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
                }
            }
        }
    }

    pub(super) fn drain_ready_locked(
        &self,
        rx: &mut mpsc::UnboundedReceiver<CdpEvent>,
        state: &mut RawCdpQueue,
        session_id: Option<&str>,
    ) {
        loop {
            match rx.try_recv() {
                Ok(ev) => self.ingest_event(state, session_id, ev),
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    self.detached.store(true, Ordering::Release);
                    break;
                }
            }
        }
    }

    pub(super) async fn check_detached(&self, id: &str) -> bool {
        if let Ok(mut rx) = self.rx.try_lock() {
            let mut state = self.state.lock().await;
            self.drain_ready_locked(&mut rx, &mut state, Some(id));
        }
        self.detached.load(Ordering::Acquire)
    }

    pub(super) async fn check_detached_browser(&self) -> bool {
        if let Ok(mut rx) = self.rx.try_lock() {
            let mut state = self.state.lock().await;
            self.drain_ready_locked(&mut rx, &mut state, None);
        }
        self.detached.load(Ordering::Acquire)
    }

    pub(super) async fn poll(
        &self,
        session_id: Option<&str>,
        after_seq: u64,
        timeout_ms: u64,
    ) -> (Vec<Value>, bool) {
        let deadline =
            tokio::time::Instant::now() + Duration::from_millis(timeout_ms).min(RAW_CDP_POLL_MAX);
        let mut rx = self.rx.lock().await;
        loop {
            {
                let mut state = self.state.lock().await;
                self.drain_ready_locked(&mut rx, &mut state, session_id);
                while state.queue.front().is_some_and(|(seq, _)| *seq <= after_seq) {
                    state.queue.pop_front();
                }
                let is_detached = self.detached.load(Ordering::Acquire);
                if !state.queue.is_empty()
                    || is_detached
                    || timeout_ms == 0
                    || tokio::time::Instant::now() >= deadline
                {
                    let events = state.queue.iter().map(|(_, ev)| ev.clone()).collect();
                    return (events, is_detached);
                }
            }
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Some(ev)) => {
                    let mut state = self.state.lock().await;
                    self.ingest_event(&mut state, session_id, ev);
                    self.drain_ready_locked(&mut rx, &mut state, session_id);
                }
                Ok(None) => {
                    self.detached.store(true, Ordering::Release);
                }
                Err(_) => {
                    let mut state = self.state.lock().await;
                    self.drain_ready_locked(&mut rx, &mut state, session_id);
                    while state.queue.front().is_some_and(|(seq, _)| *seq <= after_seq) {
                        state.queue.pop_front();
                    }
                    let events = state.queue.iter().map(|(_, ev)| ev.clone()).collect();
                    return (events, self.detached.load(Ordering::Acquire));
                }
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
        let (cdp_sid, ctx_id, _is_root) = target.ok_or_else(|| {
            EngineError::coded(
                ErrorCode::InvalidRequest,
                format!("frame '{fid}' was detached or not found"),
                false,
            )
        })?;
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

