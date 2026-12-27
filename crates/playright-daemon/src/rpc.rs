use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use playright_engine::{
    ActionPointResult, CaptureOptions, CookieRecord, EngineError, HibernatedTabState, HitTarget,
    LocatorMode,
};
use playright_protocol::framing::{
    decode_frame_slice, read_handshake, write_frame_with_buf, FrameReader, WireFormat,
};
use playright_protocol::{
    Command, ContextCapsule, CookieInputSpec, ElementRefSummary, EngineKind, ErrorCode,
    LocatorActionKind, MouseButton, PageUrlStamp, ResponsePayload, ResponseStatus, RpcRequest,
    RpcResponse, ScrollDirection, TabLifecycleState, TelemetryDelta, TelemetryEventKind,
    PROTOCOL_VERSION,
};
use playright_vision::{
    diff_webp_images_ex, parse_css_color, prepare_screenshot_frame, prepare_screenshot_webp_frame,
    CropRect, ScreenshotEncoding, DEFAULT_MASK_COLOR,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpStream, UnixStream};
use tracing::{debug, warn};

use crate::auth::{list_profiles, load_profile, remove_profile};
use crate::recorder::{compile_exported_test, RecordedActionKind};
use crate::session::{
    focused_field_is_secret, focused_field_is_secret_after_press, is_character_key,
    locator_near_matches, typed_field_is_secret, CodedAppError, CodedAppErrorDetails, DaemonState,
    CaptureOutput, SessionEntry,
};
use crate::settle::wait_for_smart_settle;
use crate::retention::{self, Kind};

#[derive(serde::Deserialize)]
struct RpcRequestHeader {
    protocol_version: u16,
    request_id: u64,
    session_id: String,
}

async fn send_rpc_decode_error<W: AsyncWrite + Unpin>(
    writer: &mut W,
    fmt: WireFormat,
    write_buf: &mut Vec<u8>,
    request_id: u64,
    session_id: String,
    code: ErrorCode,
    message: String,
) {
    let resp = RpcResponse {
        protocol_version: PROTOCOL_VERSION,
        request_id,
        session_id,
        status: ResponseStatus::Error,
        elapsed_ms: 0,
        data: None,
        telemetry_delta: None,
        error: Some(CodedAppError::simple(code, message, false).into_rpc()),
        telemetry_total_recorded: None,
        page_url: None,
        visited_routes: Vec::new(),
    };
    let _ = write_frame_with_buf(writer, fmt, &resp, write_buf).await;
}

pub async fn handle_connection(stream: UnixStream, state: Arc<DaemonState>) {
    let peer_pid: Option<u32> = stream
        .peer_cred()
        .ok()
        .and_then(|c| c.pid())
        .and_then(|p| u32::try_from(p).ok());
    let (mut reader, writer) = stream.into_split();
    let fmt = match read_handshake(&mut reader).await {
        Ok(f) => f,
        Err(e) => {
            debug!("client handshake error: {e}");
            return;
        }
    };

    Box::pin(handle_rpc_loop(reader, writer, state, peer_pid, fmt)).await;
}

pub async fn handle_tcp_connection(
    stream: TcpStream,
    state: Arc<DaemonState>,
    expected_token: Arc<String>,
) {
    let _ = stream.set_nodelay(true);
    let (mut reader, mut writer) = stream.into_split();
    let fmt = match crate::remote::authenticate_tcp_stream(
        &mut reader,
        &mut writer,
        &expected_token,
    )
    .await
    {
        Ok(f) => f,
        Err(reason) => {
            debug!("rejected remote TCP connection: {reason}");
            return;
        }
    };

    Box::pin(handle_rpc_loop(reader, writer, state, None, fmt)).await;
}

async fn handle_rpc_loop<R, W>(
    mut reader: R,
    mut writer: W,
    state: Arc<DaemonState>,
    peer_pid: Option<u32>,
    fmt: WireFormat,
) where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut leased_test_sessions: HashSet<String> = HashSet::new();
    let mut frame_reader = FrameReader::new();
    let mut write_buf = Vec::with_capacity(1024);

    loop {
        let req: RpcRequest = {
            let raw = match frame_reader.read_raw_frame(&mut reader).await {
                Ok(Some(b)) => b,
                Ok(None) => break,
                Err(e) => {
                    debug!("frame read error ({fmt:?}): {e}");
                    break;
                }
            };

            state.touch_activity();

            // Single-pass decode on the happy path; fall back to header-only decode only on Err.
            match decode_frame_slice::<RpcRequest>(fmt, raw) {
                Ok(r) => r,
                Err(e) => {
                    debug!("request decode error ({fmt:?}): {e}");
                    let hdr_opt = decode_frame_slice::<RpcRequestHeader>(fmt, raw).ok();
                    frame_reader.shrink_if_oversized();
                    if let Some(hdr) = hdr_opt {
                        if hdr.protocol_version != PROTOCOL_VERSION {
                            send_rpc_decode_error(
                                &mut writer,
                                fmt,
                                &mut write_buf,
                                hdr.request_id,
                                hdr.session_id,
                                ErrorCode::ProtocolVersionMismatch,
                                format!(
                                    "client protocol v{} != daemon protocol v{PROTOCOL_VERSION}",
                                    hdr.protocol_version
                                ),
                            )
                            .await;
                            continue;
                        }
                        let err_msg = e.to_string();
                        let code = if err_msg.contains("unknown variant") {
                            ErrorCode::ProtocolVersionMismatch
                        } else {
                            ErrorCode::InvalidRequest
                        };
                        let detail = if code == ErrorCode::ProtocolVersionMismatch {
                            format!(
                                "incompatible client request schema for daemon v{}: {e}",
                                env!("CARGO_PKG_VERSION")
                            )
                        } else {
                            format!("invalid request arguments: {e}")
                        };
                        send_rpc_decode_error(
                            &mut writer,
                            fmt,
                            &mut write_buf,
                            hdr.request_id,
                            hdr.session_id,
                            code,
                            detail,
                        )
                        .await;
                        continue;
                    }
                    break;
                }
            }
        };
        frame_reader.shrink_if_oversized();

        let started = Instant::now();
        let req_id = req.request_id;
        let session_id = req.session_id.clone();

        if req.protocol_version != PROTOCOL_VERSION {
            send_rpc_decode_error(
                &mut writer,
                fmt,
                &mut write_buf,
                req_id,
                session_id,
                ErrorCode::ProtocolVersionMismatch,
                format!(
                    "client protocol v{} != daemon protocol v{PROTOCOL_VERSION}",
                    req.protocol_version
                ),
            )
            .await;
            continue;
        }

        let is_shutdown = matches!(req.command, Command::Shutdown);
        let is_lease = matches!(req.command, Command::LeaseTestContext(_));
        let target_for_access = match &req.command {
            Command::Ping
            | Command::Status
            | Command::Shutdown
            | Command::ListSessions
            | Command::CloseSession { all: true, .. }
            | Command::AuthList
            | Command::AuthRemove { .. }
            | Command::LeaseTestContext(_) => None,
            Command::CloseSession {
                target_session: Some(t),
                all: false,
            } => Some(t.as_str()),
            _ => Some(session_id.as_str()),
        };
        if let Some(target_sid) = target_for_access {
            if let Err(err) = state.check_lease_access(target_sid, peer_pid).await {
                let resp = RpcResponse {
                    protocol_version: PROTOCOL_VERSION,
                    request_id: req_id,
                    session_id,
                    status: ResponseStatus::Error,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    data: None,
                    telemetry_delta: None,
                    error: Some(err.into_rpc()),
                    telemetry_total_recorded: None,
                    page_url: None,
                    visited_routes: Vec::new(),
                };
                if let Err(e) = write_frame_with_buf(&mut writer, fmt, &resp, &mut write_buf).await {
                    warn!("failed to write response frame: {e}");
                    break;
                }
                continue;
            }
        }
        let closed_target = match &req.command {
            Command::ReleaseTestContext { .. } => Some(session_id.clone()),
            Command::CloseSession {
                target_session: Some(t),
                all: false,
            } => Some(t.clone()),
            Command::CloseSession {
                target_session: None,
                all: false,
            } => Some(session_id.clone()),
            _ => None,
        };
        // Counted before dispatch because `--clear` empties the stream while answering.
        let telemetry_total_recorded = match &req.command {
            Command::GetConsole { .. } => {
                count_recorded_telemetry(&state, &session_id, TelemetryStream::Console).await
            }
            Command::GetNetwork { .. } => {
                count_recorded_telemetry(&state, &session_id, TelemetryStream::Network).await
            }
            _ => None,
        };
        let is_ping = matches!(req.command, Command::Ping);
        let has_session_target = target_for_access.is_some();
        let mut visited_routes = Vec::new();
        let (result, telemetry_delta) = Box::pin(dispatch_command_with_flight(
            &state,
            req,
            started,
            peer_pid,
            &mut visited_routes,
        ))
        .await;
        // A released, closed, or session-less command has no page left to report.
        // `Ping` is used by `expect.poll(() => page.url())` to refresh a session's URL stamp;
        // report it only when `peer_pid` is authorized for `session_id` (no cross-PID leak).
        let can_report_page_url = has_session_target
            || (is_ping && state.check_lease_access(&session_id, peer_pid).await.is_ok());
        let page_url = if can_report_page_url && closed_target.is_none() && !is_shutdown {
            session_page_url(&state, &session_id).await
        } else {
            None
        };

        if is_lease {
            if let Ok(ResponsePayload::LeaseCreated {
                session_id: ref leased_sid,
                ..
            }) = result
            {
                leased_test_sessions.insert(leased_sid.clone());
            }
        } else if let Some(ref released_sid) = closed_target {
            leased_test_sessions.remove(released_sid);
        }

        let resp = match result {
            Ok(payload) => RpcResponse {
                protocol_version: PROTOCOL_VERSION,
                request_id: req_id,
                session_id,
                status: ResponseStatus::Ok,
                elapsed_ms: started.elapsed().as_millis() as u64,
                data: Some(payload),
                telemetry_delta,
                error: None,
                telemetry_total_recorded,
                page_url,
                visited_routes,
            },
            Err(err) => RpcResponse {
                protocol_version: PROTOCOL_VERSION,
                request_id: req_id,
                session_id,
                status: ResponseStatus::Error,
                elapsed_ms: started.elapsed().as_millis() as u64,
                data: None,
                telemetry_delta,
                error: Some(err.into_rpc()),
                telemetry_total_recorded: None,
                page_url,
                visited_routes: Vec::new(),
            },
        };

        if let Err(e) = write_frame_with_buf(&mut writer, fmt, &resp, &mut write_buf).await {
            warn!("failed to write response frame: {e}");
            break;
        }

        if is_shutdown {
            let st = Arc::clone(&state);
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                st.shutdown().await;
            });
            break;
        }
    }

    for sid in leased_test_sessions {
        state.close_session(&sid).await;
    }
}

#[derive(Clone, Copy)]
enum TelemetryStream {
    Console,
    Network,
}

/// Names the locator in "matched 0 elements" failures and attaches elements that plausibly
/// are what it meant.
async fn enrich_locator_error<T>(
    res: Result<T, CodedAppError>,
    entry: &SessionEntry,
    locator: &playright_protocol::LocatorChain,
) -> Result<T, CodedAppError> {
    let mut err = match res {
        Ok(v) => return Ok(v),
        Err(e) => e,
    };
    let zero = err.message.contains("matched 0 elements");
    if zero && !err.message.contains(": ") {
        err.message = format!("{}: {}", err.message, locator.describe());
    }
    let wants_near = zero
        || matches!(err.code, ErrorCode::ElementNotFound | ErrorCode::AssertionFailed);
    let has_near = err.details.as_ref().is_some_and(|d| d.near_matches.is_some());
    if wants_near && !has_near {
        if let Some(live) = entry.live.as_ref() {
            let near = locator_near_matches(live.page.as_ref(), locator).await;
            if !near.is_empty() {
                err.details.get_or_insert_with(Default::default).near_matches = Some(near);
            }
        }
    }
    Err(err)
}

/// Console (or network) events currently held for the session, regardless of the caller's
/// `--errors` filter, plus events evicted from the ring buffer since the last response.
async fn count_recorded_telemetry(
    state: &DaemonState,
    session_id: &str,
    stream: TelemetryStream,
) -> Option<usize> {
    let fast = state.get_fast_session(session_id).await?;
    let tel = fast.telemetry.lock().await;
    let (in_buffer, dropped) = match stream {
        TelemetryStream::Console => (
            tel.events.iter().filter(|ev| crate::session::is_console_event(&ev.kind)).count(),
            tel.dropped_console,
        ),
        TelemetryStream::Network => (
            tel.events.iter().filter(|ev| crate::session::is_network_event(&ev.kind)).count(),
            tel.dropped_network,
        ),
    };
    Some(in_buffer + dropped as usize)
}

/// Runs a click-like `act` under Playwright's hit target check: when the page moved the element
/// away between the actionability check and the click, the click is blocked, and `act` runs
/// again at the element's new place, until `deadline`.
async fn act_on_hit_target<F, Fut>(
    page: &dyn playright_engine::EnginePage,
    locator: &playright_protocol::LocatorChain,
    force: bool,
    timeout: u64,
    deadline: tokio::time::Instant,
    mut at: (f64, f64, Option<i64>),
    mut act: F,
) -> Result<(), CodedAppError>
where
    F: FnMut(f64, f64, Option<i64>) -> Fut,
    Fut: std::future::Future<Output = Result<(), EngineError>>,
{
    // Playwright's pauses between retries (`retryWithProgressAndTimeouts`).
    const BACKOFF_MS: [u64; 5] = [0, 20, 100, 100, 500];
    let mut retries = 0usize;
    // A click split by the page moving its element between its events is retried once: a page
    // that keeps doing it gets the click as Playwright gives it (judged on its first event).
    let mut split_retried = false;
    loop {
        let guard = if force {
            None
        } else {
            page.guard_hit_target().await.ok().flatten()
        };
        let outcome = act(at.0, at.1, at.2).await;
        let hit = match guard {
            Some(guard) => guard.finish().await,
            None => HitTarget::Reached,
        };
        let HitTarget::Missed(other) = hit else {
            return match outcome {
                Ok(()) => Ok(()),
                Err(err)
                    if err.code() == ErrorCode::ElementNotFound
                        && err.retryable()
                        && tokio::time::Instant::now() < deadline =>
                {
                    let pause =
                        std::time::Duration::from_millis(BACKOFF_MS[retries.min(BACKOFF_MS.len() - 1)]);
                    retries += 1;
                    tokio::time::sleep(pause).await;
                    let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                    let ap = page
                        .resolve_strict_locator_for_action(locator, LocatorMode::Pointer { force }, left.as_millis() as u64)
                        .await
                        .map_err(CodedAppError::from_engine)?;
                    at = action_point(ap, locator)?;
                    continue;
                }
                Err(err) => Err(CodedAppError::from_engine(err)),
            };
        };
        let split = other.starts_with("split ");
        let pause = std::time::Duration::from_millis(BACKOFF_MS[retries.min(BACKOFF_MS.len() - 1)]);
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        // A split click reached its element first: without a retry (already spent, or no time
        // left for one) it stands, as in Playwright, rather than failing the action.
        if split && (split_retried || left <= pause) {
            return outcome.map_err(CodedAppError::from_engine);
        }
        split_retried |= split;
        retries += 1;
        if left <= pause {
            return Err(CodedAppError::simple(
                ErrorCode::ElementObscured,
                format!(
                    "Timeout {timeout}ms exceeded: {other} kept receiving the clicks aimed at {}",
                    locator.describe()
                ),
                false,
            ));
        }
        tokio::time::sleep(pause).await;
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let ap = page
            .resolve_strict_locator_for_action(locator, LocatorMode::Pointer { force }, left.as_millis() as u64)
            .await
            .map_err(CodedAppError::from_engine)?;
        at = action_point(ap, locator)?;
    }
}

/// The point to act on, or the error that says why there is none.
fn action_point(
    ap: ActionPointResult,
    locator: &playright_protocol::LocatorChain,
) -> Result<(f64, f64, Option<i64>), CodedAppError> {
    match ap {
        ActionPointResult::Ready {
            x,
            y,
            backend_node_id,
        } => Ok((x, y, backend_node_id)),
        ActionPointResult::NotFound => Err(CodedAppError::simple(
            ErrorCode::ElementNotFound,
            format!("locator matched 0 elements: {}", locator.describe()),
            true,
        )),
        ActionPointResult::Ambiguous { count } => Err(CodedAppError::simple(
            ErrorCode::StrictModeViolation,
            format!("locator matched {count} elements: {}", locator.describe()),
            false,
        )),
        ActionPointResult::NotVisible => Err(CodedAppError::simple(
            ErrorCode::ElementNotVisible,
            "locator element is not visible",
            true,
        )),
        ActionPointResult::Disabled => Err(CodedAppError::simple(
            ErrorCode::ElementDisabled,
            "locator element is disabled",
            false,
        )),
        ActionPointResult::NotStable => Err(CodedAppError::simple(
            ErrorCode::ElementNotStable,
            "locator element is not stable",
            true,
        )),
        ActionPointResult::Obscured { blocker } => Err(CodedAppError::simple(
            ErrorCode::ElementObscured,
            format!("locator element obscured by {blocker}"),
            false,
        )),
    }
}

/// URL of the page after an action. After the smart settle (`settled`), the page's own answer,
/// as before. Otherwise a navigation may be pending: the engine's record of the latest commit
/// answers at once, where a question to the page would wait for the new document (Chromium
/// holds page commands meanwhile) or name the pending one (WebKit).
async fn displayed_url(page: &dyn playright_engine::EnginePage, settled: bool) -> Option<String> {
    if !settled {
        if let Some((url, _)) = page.committed_url().await {
            return Some(url);
        }
    }
    page.current_url().await.ok()
}

/// The main-frame URL after the session's latest navigation, if it navigated at all. The
/// engine records it as it reads events, in order with replies: no round-trip to the browser.
async fn session_page_url(state: &DaemonState, session_id: &str) -> Option<PageUrlStamp> {
    if session_id.is_empty() {
        return None;
    }
    let page = state.route_pages.read().await.get(session_id).cloned()?;
    let (url, seq) = page.committed_url().await?;
    Some(PageUrlStamp { url, seq })
}

async fn drain_session_telemetry(state: &DaemonState, session_id: &str) -> Option<TelemetryDelta> {
    if let Some(fast) = state.get_fast_session(session_id).await {
        let mut delta = fast.telemetry.lock().await.drain_delta();
        delta.events = std::mem::take(&mut delta.events)
            .into_iter()
            .map(|ev| ev.without_network_detail())
            .collect();
        if delta.events.is_empty() && delta.total_dropped == 0 {
            None
        } else {
            Some(delta)
        }
    } else {
        None
    }
}

/// The live page of a session for a CDP session command; a closed or frozen page has lost its
/// CDP sessions, which is an error for the caller rather than a silent no-op.
async fn cdp_session_page(
    state: &DaemonState,
    session_id: &str,
) -> Result<Arc<dyn playright_engine::EnginePage>, CodedAppError> {
    state.route_pages.read().await.get(session_id).cloned().ok_or_else(|| {
        CodedAppError::simple(
            ErrorCode::InvalidRequest,
            "CDP session is detached (its page was closed)",
            false,
        )
    })
}

async fn dispatch_command_with_flight(
    state: &DaemonState,
    req: RpcRequest,
    started: Instant,
    peer_pid: Option<u32>,
    visited_routes_out: &mut Vec<String>,
) -> (Result<ResponsePayload, CodedAppError>, Option<TelemetryDelta>) {
    let target_sid = req.session_id.clone();
    // Check `flight_recorder.is_active()` BEFORE classifying & allocating a redacted draft.
    // Commands targeting a non-Hot / new session may activate the recorder during dispatch.
    let pre_fast = state.get_fast_session(&target_sid).await;
    let should_classify = match &pre_fast {
        Some(fast) => {
            fast.flight_recorder.is_active()
                || fast
                    .meta
                    .read()
                    .ok()
                    .is_none_or(|m| m.state != TabLifecycleState::Hot)
        }
        None => true,
    };
    let flight_draft = if should_classify {
        crate::flight_recorder::classify_command_for_flight(&req.command)
    } else {
        None
    };
    let start_mono_ms = if flight_draft.is_some() {
        crate::flight_recorder::flight_monotonic_ms()
    } else {
        0.0
    };
    let url_before = if flight_draft.is_some() {
        pre_fast
            .as_ref()
            .and_then(|f| f.meta.read().ok().map(|m| m.url.clone()))
    } else {
        None
    };

    let (result, telemetry_delta) =
        dispatch_command(state, req, started, peer_pid, visited_routes_out).await;

    if let Some(draft) = flight_draft {
        if let Some(fast) = state.get_fast_session(&target_sid).await {
            if fast.flight_recorder.is_active() {
                let end_mono_ms = crate::flight_recorder::flight_monotonic_ms();
                let url_after = match &result {
                    Ok(ResponsePayload::Capsule(cap)) => Some(cap.url.clone()),
                    _ => fast.meta.read().ok().map(|m| m.url.clone()),
                };
                let err_info = match &result {
                    Err(err) => Some(crate::flight_recorder::error_to_flight_info(err)),
                    Ok(_) => None,
                };
                fast.flight_recorder.record_action(draft.into_record(
                    start_mono_ms,
                    end_mono_ms,
                    url_before,
                    url_after,
                    None,
                    err_info,
                ));
            }
        }
    }

    (result, telemetry_delta)
}

async fn dispatch_command(
    state: &DaemonState,
    req: RpcRequest,
    started: Instant,
    peer_pid: Option<u32>,
    visited_routes_out: &mut Vec<String>,
) -> (Result<ResponsePayload, CodedAppError>, Option<TelemetryDelta>) {
    let session_id = req.session_id.clone();
    let requires_valid_sid = !matches!(
        req.command,
        Command::Ping
            | Command::Status
            | Command::Shutdown
            | Command::ListSessions
            | Command::CloseSession { all: true, .. }
            | Command::AuthList
            | Command::AuthRemove { .. }
            | Command::LeaseTestContext(_)
            | Command::BrowserCdpSessionAttach { .. }
            | Command::BrowserCdpSessionSend { .. }
            | Command::BrowserCdpSessionPoll { .. }
            | Command::BrowserCdpSessionDetach { .. }
            | Command::BrowserStartTracing { .. }
            | Command::BrowserStopTracing { .. }
    );
    if requires_valid_sid {
        if let Err(msg) = playright_protocol::validate_session_id(&session_id) {
            return (
                Err(CodedAppError::simple(ErrorCode::InvalidRequest, msg, false)),
                None,
            );
        }
    }

    match req.command {
        Command::Ping => (Ok(ResponsePayload::Pong), None),
        Command::Status => {
            let st = state.daemon_status().await;
            (Ok(ResponsePayload::Status(st)), None)
        }
        Command::Shutdown => (
            Ok(ResponsePayload::Ack {
                message: "playrightd shutting down".to_string(),
            }),
            None,
        ),
        Command::AuthList => {
            let res = list_profiles(&state.paths.profiles_dir)
                .map(ResponsePayload::AuthList)
                .map_err(CodedAppError::from_engine);
            (res, None)
        }
        Command::AuthRemove { name } => {
            let res = remove_profile(&state.paths.profiles_dir, &name)
                .map(|()| ResponsePayload::Ack {
                    message: format!("removed auth profile '{name}'"),
                })
                .map_err(CodedAppError::from_engine);
            (res, None)
        }
        Command::ListSessions => {
            let list = state.list_sessions().await;
            (Ok(ResponsePayload::Sessions(list)), None)
        }
        Command::CloseSession {
            target_session,
            all,
        } => {
            if all {
                let n = state.close_all_sessions(peer_pid).await;
                return (
                    Ok(ResponsePayload::Ack {
                        message: format!("closed {n} session(s)"),
                    }),
                    None,
                );
            }
            let target = target_session.unwrap_or(session_id);
            if let Err(msg) = playright_protocol::validate_session_id(&target) {
                return (
                    Err(CodedAppError::simple(ErrorCode::InvalidRequest, msg, false)),
                    None,
                );
            }
            let removed = state.close_session(&target).await;
            if removed {
                (
                    Ok(ResponsePayload::Ack {
                        message: format!("closed session '{target}'"),
                    }),
                    None,
                )
            } else {
                (
                    Err(CodedAppError::simple(
                        ErrorCode::SessionNotFound,
                        format!("session '{target}' not found"),
                        false,
                    )),
                    None,
                )
            }
        }
        Command::SetPinned { pinned } => {
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;
            entry.pinned = pinned;
            entry.last_used = Instant::now();
            (
                Ok(ResponsePayload::Ack {
                    message: format!(
                        "session '{}' {}",
                        session_id,
                        if pinned { "pinned" } else { "unpinned" }
                    ),
                }),
                None,
            )
        }
        Command::GetConsole {
            errors_only,
            clear,
            limit,
        } => {
            let Some(fast) = state.get_fast_session(&session_id).await else {
                return (Ok(ResponsePayload::TelemetryList(Vec::new())), None);
            };
            let mut tel = fast.telemetry.lock().await;
            let mut list: Vec<_> = tel
                .events
                .iter()
                .filter(|ev| match &ev.kind {
                    TelemetryEventKind::ConsoleError { .. }
                    | TelemetryEventKind::UncaughtError { .. }
                    | TelemetryEventKind::FrameworkErrorOverlay { .. } => true,
                    TelemetryEventKind::ConsoleWarn { .. }
                    | TelemetryEventKind::ConsoleInfo { .. } => !errors_only,
                    _ => false,
                })
                .cloned()
                .collect();
            if list.len() > limit {
                list = list.split_off(list.len() - limit);
            }
            if clear {
                tel.events.retain(|ev| {
                    !matches!(
                        ev.kind,
                        TelemetryEventKind::ConsoleError { .. }
                            | TelemetryEventKind::ConsoleWarn { .. }
                            | TelemetryEventKind::ConsoleInfo { .. }
                            | TelemetryEventKind::UncaughtError { .. }
                            | TelemetryEventKind::FrameworkErrorOverlay { .. }
                    )
                });
            }
            (Ok(ResponsePayload::TelemetryList(list)), None)
        }
        Command::GetNetwork {
            errors_only,
            clear,
            limit,
            since_seq,
            include_started,
        } => {
            let Some(fast) = state.get_fast_session(&session_id).await else {
                return (Ok(ResponsePayload::TelemetryList(Vec::new())), None);
            };
            let mut tel = fast.telemetry.lock().await;
            let mut list: Vec<_> = tel
                .events
                .iter()
                .filter(|ev| {
                    ev.seq > since_seq
                        && match &ev.kind {
                            TelemetryEventKind::HttpFailure { .. }
                            | TelemetryEventKind::RequestFailed { .. } => true,
                            TelemetryEventKind::HttpRequest { .. } => !errors_only,
                            TelemetryEventKind::RequestStarted { .. } => {
                                include_started && !errors_only
                            }
                            _ => false,
                        }
                })
                .cloned()
                .collect();
            if list.len() > limit {
                list = list.split_off(list.len() - limit);
            }
            if clear {
                tel.events.retain(|ev| {
                    !matches!(
                        ev.kind,
                        TelemetryEventKind::HttpFailure { .. }
                            | TelemetryEventKind::RequestFailed { .. }
                            | TelemetryEventKind::HttpRequest { .. }
                            | TelemetryEventKind::RequestStarted { .. }
                    )
                });
            }
            (Ok(ResponsePayload::TelemetryList(list)), None)
        }
        Command::GetDownloads { since_seq } => {
            let Some(fast) = state.get_fast_session(&session_id).await else {
                return (Ok(ResponsePayload::TelemetryList(Vec::new())), None);
            };
            let tel = fast.telemetry.lock().await;
            let list: Vec<_> = tel
                .events
                .iter()
                .filter(|ev| ev.seq > since_seq && matches!(ev.kind, TelemetryEventKind::Download { .. }))
                .cloned()
                .collect();
            (Ok(ResponsePayload::TelemetryList(list)), None)
        }
        Command::CancelDownload { download_id } => {
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;
            let res = async {
                let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let live = entry.live.as_ref().unwrap();
                live.page
                    .cancel_download(&download_id)
                    .await
                    .map_err(CodedAppError::from_engine)?;
                Ok(ResponsePayload::Ack {
                    message: "download canceled".to_string(),
                })
            }
            .await;
            (res, None)
        }
        Command::Open(opts) => {
            let arc = match state.get_or_create_session_checked(&session_id).await {
                Ok(a) => a,
                Err(e) => return (Err(e), None),
            };
            let mut entry = arc.lock().await;
            let res = async {
                entry.telemetry.lock().await.reset_dropped();
                let mut rehydrated = state
                    .ensure_session_hot(
                        &mut entry,
                        opts.engine,
                        opts.as_profile.as_deref(),
                        opts.viewport.as_ref(),
                        true,
                    )
                    .await?;
                let timeout = opts
                    .timeout_ms
                    .unwrap_or(state.config.settle.default_timeout_ms);
                let url_before = entry.url.clone();
                let outcome = {
                    let (failed_epoch, first) = {
                        let live = entry.live.as_ref().unwrap();
                        (live.engine_epoch, live.page.navigate(&opts.url, timeout).await)
                    };
                    match first {
                        Ok(o) => o,
                        Err(err) if err.code() == ErrorCode::EngineDisconnected => {
                            state.force_restart_engine(entry.engine_kind, failed_epoch).await;
                            rehydrated |= state
                                .ensure_session_hot(
                                    &mut entry,
                                    opts.engine,
                                    opts.as_profile.as_deref(),
                                    opts.viewport.as_ref(),
                                    true,
                                )
                                .await?;
                            let live = entry.live.as_ref().unwrap();
                            live.page
                                .navigate(&opts.url, timeout)
                                .await
                                .map_err(CodedAppError::from_engine)?
                        }
                        Err(err) => return Err(CodedAppError::from_engine(err)),
                    }
                };
                let (outcome, settle) = {
                    let live = entry.live.as_ref().unwrap();
                    let load_only = matches!(
                        opts.wait_until.as_deref(),
                        Some("load" | "domcontentloaded" | "commit")
                    );
                    let settle = if load_only && !opts.strict_settle {
                        // `navigate` returns once the document is interactive; `load` also
                        // waits for subresources.
                        if opts.wait_until.as_deref() == Some("load")
                            && !crate::settle::wait_for_load_event(live.page.as_ref(), timeout).await
                        {
                            return Err(CodedAppError::simple(
                                ErrorCode::NavigationTimeout,
                                format!(
                                    "navigation to {} did not reach the load event within {timeout}ms",
                                    opts.url
                                ),
                                true,
                            ));
                        }
                        crate::settle::SettleOutcome { settled: true, warning: None }
                    } else {
                        wait_for_smart_settle(
                            live.page.as_ref(),
                            &state.config.settle.ignore_url_patterns,
                            state.config.settle.quiet_window_ms,
                            timeout,
                            opts.strict_settle,
                        )
                        .await
                        .map_err(CodedAppError::from_engine)?
                    };
                    (outcome, settle)
                };
                let settled_url = {
                    let live = entry.live.as_ref().unwrap();
                    live.page
                        .current_url()
                        .await
                        .unwrap_or_else(|_| outcome.final_url.clone())
                };
                entry.url = settled_url.clone();
                entry.title = outcome.title;
                entry.record_action(
                    RecordedActionKind::Goto {
                        url: opts.url.clone(),
                    },
                    url_before,
                    settled_url,
                );

                entry.next_ref_reason = Some(format!("open {}", entry.url));
                let capsule = state
                    .build_capsule(
                        &mut entry,
                        opts.snap,
                        false,
                        false,
                        None,
                        rehydrated,
                        settle.settled,
                        settle.warning,
                        started.elapsed().as_millis() as u64,
                        None,
                    )
                    .await?;
                let mut capsule = capsule;
                attach_http_status(&mut capsule, &entry).await;
                Ok(ResponsePayload::Capsule(capsule))
            }
            .await;
            drop(entry);
            let delta = drain_session_telemetry(state, &session_id).await;
            (res, delta)
        }
        Command::ResponseBody { request_id } => {
            let arc = state.get_or_create_session(&session_id).await;
            let entry = arc.lock().await;
            let res = match entry.live.as_ref() {
                Some(live) => live
                    .page
                    .response_body(&request_id)
                    .await
                    .map(|(body, base64)| {
                        ResponsePayload::QueryResult(serde_json::json!({ "body": body, "base64": base64 }))
                    })
                    .map_err(CodedAppError::from_engine),
                None => Err(CodedAppError::simple(
                    ErrorCode::SessionNotFound,
                    "session has no live page to read a response body from",
                    false,
                )),
            };
            drop(entry);
            (res, None)
        }
        Command::WaitForLoadState { state: load_state, timeout_ms } => {
            if !matches!(load_state.as_str(), "load" | "domcontentloaded" | "networkidle") {
                return (
                    Err(CodedAppError::simple(
                        ErrorCode::InvalidRequest,
                        format!(
                            "unknown load state '{load_state}' (expected load, domcontentloaded or networkidle)"
                        ),
                        false,
                    )),
                    None,
                );
            }
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;
            let timeout = timeout_ms.unwrap_or(state.config.settle.default_timeout_ms);
            let res = async {
                let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let live = entry.live.as_ref().unwrap();
                let deadline = Instant::now() + std::time::Duration::from_millis(timeout);
                // Playwright's definition: no network connections for at least 500ms.
                let idle_window = std::time::Duration::from_millis(500);
                let mut idle_since: Option<Instant> = None;
                let mut last_seen = String::new();
                loop {
                    let ready = live
                        .page
                        .eval_internal_json("document.readyState", false)
                        .await
                        .ok()
                        .and_then(|v| v.as_str().map(ToString::to_string))
                        .unwrap_or_default();
                    let dom_ok = match load_state.as_str() {
                        "domcontentloaded" => ready == "interactive" || ready == "complete",
                        _ => ready == "complete",
                    };
                    let done = if load_state == "networkidle" {
                        let probe = live
                            .page
                            .settle_probe(&state.config.settle.ignore_url_patterns)
                            .await
                            .map_err(CodedAppError::from_engine)?;
                        if dom_ok && probe.tracked_in_flight == 0 {
                            let since = *idle_since.get_or_insert_with(Instant::now);
                            since.elapsed() >= idle_window
                        } else {
                            idle_since = None;
                            last_seen = format!(
                                "readyState={ready}, {} request(s) in flight{}",
                                probe.tracked_in_flight,
                                probe
                                    .pending_descriptions
                                    .first()
                                    .map(|d| format!(" (e.g. {d})"))
                                    .unwrap_or_default()
                            );
                            false
                        }
                    } else {
                        last_seen = format!("readyState={ready}");
                        dom_ok
                    };
                    if done {
                        return Ok(ResponsePayload::Ack {
                            message: format!("load state '{load_state}' reached"),
                        });
                    }
                    if Instant::now() >= deadline {
                        return Err(CodedAppError::simple(
                            ErrorCode::NavigationTimeout,
                            format!(
                                "waitForLoadState('{load_state}') timed out after {timeout}ms: {last_seen}"
                            ),
                            true,
                        ));
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                }
            }
            .await;
            drop(entry);
            (res, None)
        }
        Command::EmulateMedia {
            media,
            color_scheme,
            reduced_motion,
            forced_colors,
            contrast,
        } => {
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;
            let res = async {
                let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let live = entry.live.as_ref().unwrap();
                live.page
                    .emulate_media(
                        media.as_deref(),
                        color_scheme.as_deref(),
                        reduced_motion.as_deref(),
                        forced_colors.as_deref(),
                        contrast.as_deref(),
                    )
                    .await
                    .map_err(CodedAppError::from_engine)?;
                Ok(ResponsePayload::Ack {
                    message: "media emulation applied".to_string(),
                })
            }
            .await;
            drop(entry);
            (res, None)
        }
        Command::PagePdf(opts) => {
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;
            let res = async {
                let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let live = entry.live.as_ref().unwrap();
                let bytes = live
                    .page
                    .print_to_pdf(&opts)
                    .await
                    .map_err(CodedAppError::from_engine)?;
                use base64::Engine as _;
                let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                Ok(ResponsePayload::QueryResult(serde_json::json!({
                    "base64": b64,
                })))
            }
            .await;
            drop(entry);
            (res, None)
        }
        Command::StopVideo => {
            let rec_opt = {
                let arc_opt = { state.sessions.read().await.get(&session_id).cloned() };
                if let Some(arc) = arc_opt {
                    let mut entry = arc.lock().await;
                    entry.video_recorder.take()
                } else {
                    None
                }
            };
            let res = if let Some(mut rec) = rec_opt {
                let path = rec.finalize().await;
                Ok(ResponsePayload::QueryResult(serde_json::json!({
                    "path": path.to_string_lossy().to_string(),
                })))
            } else {
                Ok(ResponsePayload::QueryResult(serde_json::Value::Null))
            };
            (res, None)
        }
        Command::SetContent(opts) => {
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;
            let res = async {
                let (engine_wait_until, do_smart_settle) = match opts.wait_until.as_deref() {
                    Some("commit") => ("commit", false),
                    Some("domcontentloaded") => ("domcontentloaded", false),
                    Some("load") => ("load", false),
                    Some("smart" | "networkidle") | None => ("load", true),
                    Some(other) => {
                        return Err(CodedAppError::simple(
                            ErrorCode::InvalidRequest,
                            format!("invalid waitUntil value: {other}"),
                            false,
                        ));
                    }
                };
                let timeout = match opts.timeout_ms {
                    Some(0) => 300_000,
                    Some(ms) => ms,
                    None => state.config.settle.default_timeout_ms,
                };
                let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let set_started = Instant::now();
                {
                    let live = entry.live.as_ref().unwrap();
                    live.page
                        .set_content(&opts.html, engine_wait_until, timeout)
                        .await
                        .map_err(CodedAppError::from_engine)?;
                    if do_smart_settle {
                        let elapsed = set_started.elapsed().as_millis() as u64;
                        let remaining = timeout.saturating_sub(elapsed).max(50);
                        wait_for_smart_settle(
                            live.page.as_ref(),
                            &state.config.settle.ignore_url_patterns,
                            state.config.settle.quiet_window_ms,
                            remaining,
                            false,
                        )
                        .await
                        .map_err(CodedAppError::from_engine)?;
                    }
                }
                let (settled_url, settled_title) = {
                    let live = entry.live.as_ref().unwrap();
                    let url = live
                        .page
                        .current_url()
                        .await
                        .unwrap_or_else(|_| entry.url.clone());
                    let title = live.page.current_title().await.unwrap_or_default();
                    (url, title)
                };
                entry.url = settled_url;
                entry.title = settled_title;
                entry.next_ref_reason = Some("set_content".to_string());
                Ok(ResponsePayload::Ack {
                    message: "content set".to_string(),
                })
            }
            .await;
            drop(entry);
            (res, None)
        }
        Command::Snap(opts) => {
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;

            if opts.cached {
                // The cached capsule hands the current ref table to the caller.
                entry.refs_unseen = false;
                entry.seen_ref_url = Some(entry.url.clone());
                let cached_res = Ok(build_cached_capsule(&entry, started.elapsed().as_millis() as u64));
                return (cached_res.map(ResponsePayload::Capsule), None);
            }

            let res = async {
                let rehydrated = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                entry.next_ref_reason = Some(if opts.full_page { "snap --full" } else { "snap" }.to_string());
                let capsule = state
                    .build_capsule(
                        &mut entry,
                        true,
                        opts.full_page,
                        opts.raw_only,
                        opts.out_path.as_deref().map(CaptureOutput::Export),
                        rehydrated,
                        true,
                        None,
                        started.elapsed().as_millis() as u64,
                        None,
                    )
                    .await?;
                Ok(ResponsePayload::Capsule(capsule))
            }
            .await;
            drop(entry);
            let delta = drain_session_telemetry(state, &session_id).await;
            (res, delta)
        }
        Command::Click(opts) => {
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;
            let res = async {
                let rehydrated = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let timeout = opts
                    .timeout_ms
                    .unwrap_or(state.config.settle.default_timeout_ms);
                if opts.target.starts_with('@') && entry.ref_map.is_empty() {
                    state.refresh_refs_for_entry(&mut entry, false).await?;
                }
                let url_before = entry.url.clone();
                let (x, y, bnid, css) = state
                    .resolve_action_target(&mut entry, &opts.target, opts.force, timeout)
                    .await?;
                let loc_ts = state
                    .compute_ts_locator(&entry, bnid, css.as_deref(), &opts.target)
                    .await;
                let (settle, url_after) = {
                    let live = entry.live.as_ref().unwrap();
                    live.page
                        .mouse_click(x, y, opts.button, opts.click_count)
                        .await
                        .map_err(CodedAppError::from_engine)?;
                    let settle = wait_for_smart_settle(
                        live.page.as_ref(),
                        &state.config.settle.ignore_url_patterns,
                        state.config.settle.quiet_window_ms,
                        timeout,
                        opts.strict_settle,
                    )
                    .await
                    .map_err(CodedAppError::from_engine)?;
                    let url_after = live
                        .page
                        .current_url()
                        .await
                        .unwrap_or_else(|_| url_before.clone());
                    (settle, url_after)
                };
                entry.url = url_after.clone();
                let kind = if opts.click_count >= 2 {
                    RecordedActionKind::DblClick { locator_ts: loc_ts }
                } else {
                    RecordedActionKind::Click { locator_ts: loc_ts }
                };
                entry.record_action(kind, url_before, url_after);
                entry.next_ref_reason = Some(format!("click {}", opts.target));
                let capsule = state
                    .build_capsule(
                        &mut entry,
                        opts.snap,
                        false,
                        false,
                        None,
                        rehydrated,
                        settle.settled,
                        settle.warning,
                        started.elapsed().as_millis() as u64,
                        None,
                    )
                    .await?;
                Ok(ResponsePayload::Capsule(capsule))
            }
            .await;
            drop(entry);
            let delta = drain_session_telemetry(state, &session_id).await;
            (res, delta)
        }
        Command::Fill(opts) => {
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;
            let res = async {
                let rehydrated = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let timeout = opts
                    .timeout_ms
                    .unwrap_or(state.config.settle.default_timeout_ms);
                if opts.target.starts_with('@') && entry.ref_map.is_empty() {
                    state.refresh_refs_for_entry(&mut entry, false).await?;
                }
                let url_before = entry.url.clone();
                let (x, y, bnid, css) = state
                    .resolve_action_target(&mut entry, &opts.target, false, timeout)
                    .await?;
                let loc_ts = state
                    .compute_ts_locator(&entry, bnid, css.as_deref(), &opts.target)
                    .await;
                let live = entry.live.as_ref().unwrap();
                let secret_before =
                    typed_field_is_secret(live.page.as_ref(), Some((bnid, css.as_deref()))).await;
                live.page
                    .fill_target(x, y, bnid, css.as_deref(), &opts.value, opts.clear)
                    .await
                    .map_err(CodedAppError::from_engine)?;
                let secret = secret_before
                    || focused_field_is_secret(live.page.as_ref()).await
                    || crate::recorder::value_looks_secret(&opts.value);
                entry.record_action(
                    RecordedActionKind::Fill {
                        locator_ts: loc_ts,
                        value: if secret { String::new() } else { opts.value.clone() },
                        secret,
                    },
                    url_before.clone(),
                    url_before,
                );
                let capsule = state
                    .build_capsule(
                        &mut entry,
                        opts.snap,
                        false,
                        false,
                        None,
                        rehydrated,
                        true,
                        None,
                        started.elapsed().as_millis() as u64,
                        None,
                    )
                    .await?;
                Ok(ResponsePayload::Capsule(capsule))
            }
            .await;
            drop(entry);
            let delta = drain_session_telemetry(state, &session_id).await;
            (res, delta)
        }
        Command::Type(opts) => {
            let arc = match state.get_or_create_session_checked(&session_id).await {
                Ok(a) => a,
                Err(e) => return (Err(e), None),
            };
            let mut entry = arc.lock().await;
            let res = async {
                let rehydrated = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let timeout = opts
                    .timeout_ms
                    .unwrap_or(state.config.settle.default_timeout_ms);
                if opts.target.starts_with('@') && entry.ref_map.is_empty() {
                    state.refresh_refs_for_entry(&mut entry, false).await?;
                }
                let url_before = entry.url.clone();
                let (x, y, bnid, css) = state
                    .resolve_action_target(&mut entry, &opts.target, false, timeout)
                    .await?;
                let loc_ts = state
                    .compute_ts_locator(&entry, bnid, css.as_deref(), &opts.target)
                    .await;
                let live = entry.live.as_ref().unwrap();
                let secret_before =
                    typed_field_is_secret(live.page.as_ref(), Some((bnid, css.as_deref()))).await;
                live.page
                    .mouse_click(x, y, MouseButton::Left, 1)
                    .await
                    .map_err(CodedAppError::from_engine)?;
                let secret_focused_before = typed_field_is_secret(live.page.as_ref(), None).await;
                live.page
                    .type_text(&opts.text, opts.delay_ms)
                    .await
                    .map_err(CodedAppError::from_engine)?;
                let secret = secret_before
                    || secret_focused_before
                    || focused_field_is_secret(live.page.as_ref()).await
                    || crate::recorder::value_looks_secret(&opts.text);
                entry.record_action(
                    RecordedActionKind::Type {
                        locator_ts: loc_ts,
                        text: if secret { String::new() } else { opts.text.clone() },
                        secret,
                    },
                    url_before.clone(),
                    url_before,
                );
                let capsule = state
                    .build_capsule(
                        &mut entry,
                        opts.snap,
                        false,
                        false,
                        None,
                        rehydrated,
                        true,
                        None,
                        started.elapsed().as_millis() as u64,
                        None,
                    )
                    .await?;
                Ok(ResponsePayload::Capsule(capsule))
            }
            .await;
            drop(entry);
            let delta = drain_session_telemetry(state, &session_id).await;
            (res, delta)
        }
        Command::Press(opts) => {
            let arc = match state.get_or_create_session_checked(&session_id).await {
                Ok(a) => a,
                Err(e) => return (Err(e), None),
            };
            let mut entry = arc.lock().await;
            let res = async {
                let rehydrated = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let timeout = opts
                    .timeout_ms
                    .unwrap_or(state.config.settle.default_timeout_ms);
                let url_before = entry.url.clone();
                let mut loc_ts = None;
                let mut target_secret = false;
                if let Some(ref target) = opts.target {
                    if target.starts_with('@') && entry.ref_map.is_empty() {
                        state.refresh_refs_for_entry(&mut entry, false).await?;
                    }
                    let (x, y, bnid, css) = state
                        .resolve_action_target(&mut entry, target, false, timeout)
                        .await?;
                    loc_ts = Some(
                        state
                            .compute_ts_locator(&entry, bnid, css.as_deref(), target)
                            .await,
                    );
                    let live = entry.live.as_ref().unwrap();
                    target_secret = typed_field_is_secret(live.page.as_ref(), Some((bnid, css.as_deref()))).await;
                    live.page
                        .mouse_click(x, y, MouseButton::Left, 1)
                        .await
                        .map_err(CodedAppError::from_engine)?;
                }
                let live = entry.live.as_ref().unwrap();
                let char_key = is_character_key(&opts.key);
                let mut secret_key = char_key
                    && (target_secret || typed_field_is_secret(live.page.as_ref(), None).await);
                live.page
                    .key_press(&opts.key)
                    .await
                    .map_err(CodedAppError::from_engine)?;
                if char_key && !secret_key {
                    secret_key = focused_field_is_secret_after_press(live.page.as_ref()).await;
                }
                // `page.keyboard.press()` in Playwright waits for nothing after the key.
                let navigation_mode = crate::settle::is_navigation_mode(opts.settle_mode.as_deref());
                if navigation_mode && !opts.snap && opts.target.is_none()
                    && entry.pinned && entry.session_id.starts_with("test-")
                {
                    // The SDK only consumes the URL. Evaluating location, title or overlays
                    // here can block on a provisional navigation started by the key.
                    if let Some((url, _)) = live.page.committed_url().await {
                        entry.url = url;
                        entry.sync_meta();
                    }
                    let mut capsule = build_cached_capsule(&entry, started.elapsed().as_millis() as u64);
                    capsule.rehydrated = rehydrated;
                    capsule.refs.clear();
                    capsule.raw_frame_path = None;
                    return Ok(ResponsePayload::Capsule(capsule));
                }
                let settle = match navigation_mode {
                    true => crate::settle::SettleOutcome { settled: true, warning: None },
                    false => wait_for_smart_settle(
                        live.page.as_ref(),
                        &state.config.settle.ignore_url_patterns,
                        state.config.settle.quiet_window_ms,
                        timeout,
                        opts.strict_settle,
                    )
                    .await
                    .map_err(CodedAppError::from_engine)?,
                };
                let url_after = displayed_url(live.page.as_ref(), !navigation_mode)
                    .await
                    .unwrap_or_else(|| url_before.clone());
                entry.record_action(
                    if secret_key {
                        // A character typed into a credential field: never keep the key.
                        RecordedActionKind::Type {
                            locator_ts: loc_ts.unwrap_or_else(|| crate::recorder::FOCUS_LOCATOR_TS.to_string()),
                            text: String::new(),
                            secret: true,
                        }
                    } else {
                        RecordedActionKind::Press { locator_ts: loc_ts, key: opts.key.clone() }
                    },
                    url_before,
                    url_after,
                );
                let capsule = state
                    .build_capsule(
                        &mut entry,
                        opts.snap,
                        false,
                        false,
                        None,
                        rehydrated,
                        settle.settled,
                        settle.warning,
                        started.elapsed().as_millis() as u64,
                        None,
                    )
                    .await?;
                Ok(ResponsePayload::Capsule(capsule))
            }
            .await;
            drop(entry);
            let delta = drain_session_telemetry(state, &session_id).await;
            (res, delta)
        }
        Command::Select(opts) => {
            let arc = match state.get_or_create_session_checked(&session_id).await {
                Ok(a) => a,
                Err(e) => return (Err(e), None),
            };
            let mut entry = arc.lock().await;
            let res = async {
                let rehydrated = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let timeout = opts
                    .timeout_ms
                    .unwrap_or(state.config.settle.default_timeout_ms);
                if opts.target.starts_with('@') && entry.ref_map.is_empty() {
                    state.refresh_refs_for_entry(&mut entry, false).await?;
                }
                let url_before = entry.url.clone();
                let (_, _, bnid, css) = state
                    .resolve_action_target(&mut entry, &opts.target, false, timeout)
                    .await?;
                let loc_ts = state
                    .compute_ts_locator(&entry, bnid, css.as_deref(), &opts.target)
                    .await;
                let live = entry.live.as_ref().unwrap();
                let secret =
                    typed_field_is_secret(live.page.as_ref(), Some((bnid, css.as_deref()))).await;
                live.page
                    .select_options(bnid, css.as_deref(), &[], std::slice::from_ref(&opts.value))
                    .await
                    .map_err(CodedAppError::from_engine)?;
                entry.record_action(
                    RecordedActionKind::Select {
                        locator_ts: loc_ts,
                        value: if secret { String::new() } else { opts.value.clone() },
                        secret,
                    },
                    url_before.clone(),
                    url_before,
                );
                let capsule = state
                    .build_capsule(
                        &mut entry,
                        opts.snap,
                        false,
                        false,
                        None,
                        rehydrated,
                        true,
                        None,
                        started.elapsed().as_millis() as u64,
                        None,
                    )
                    .await?;
                Ok(ResponsePayload::Capsule(capsule))
            }
            .await;
            drop(entry);
            let delta = drain_session_telemetry(state, &session_id).await;
            (res, delta)
        }
        Command::Check(opts) => {
            let arc = match state.get_or_create_session_checked(&session_id).await {
                Ok(a) => a,
                Err(e) => return (Err(e), None),
            };
            let mut entry = arc.lock().await;
            let res = async {
                let rehydrated = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let timeout = opts
                    .timeout_ms
                    .unwrap_or(state.config.settle.default_timeout_ms);
                if opts.target.starts_with('@') && entry.ref_map.is_empty() {
                    state.refresh_refs_for_entry(&mut entry, false).await?;
                }
                let url_before = entry.url.clone();
                let (x, y, bnid, css) = state
                    .resolve_action_target(&mut entry, &opts.target, false, timeout)
                    .await?;
                let loc_ts = state
                    .compute_ts_locator(&entry, bnid, css.as_deref(), &opts.target)
                    .await;
                let live = entry.live.as_ref().unwrap();
                live.page
                    .set_checked(x, y, bnid, css.as_deref(), opts.checked)
                    .await
                    .map_err(CodedAppError::from_engine)?;
                entry.record_action(
                    RecordedActionKind::Check {
                        locator_ts: loc_ts,
                        checked: opts.checked,
                    },
                    url_before.clone(),
                    url_before,
                );
                let capsule = state
                    .build_capsule(
                        &mut entry,
                        opts.snap,
                        false,
                        false,
                        None,
                        rehydrated,
                        true,
                        None,
                        started.elapsed().as_millis() as u64,
                        None,
                    )
                    .await?;
                Ok(ResponsePayload::Capsule(capsule))
            }
            .await;
            drop(entry);
            let delta = drain_session_telemetry(state, &session_id).await;
            (res, delta)
        }
        Command::Hover(opts) => {
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;
            let res = async {
                let rehydrated = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let timeout = opts
                    .timeout_ms
                    .unwrap_or(state.config.settle.default_timeout_ms);
                if opts.target.starts_with('@') && entry.ref_map.is_empty() {
                    state.refresh_refs_for_entry(&mut entry, false).await?;
                }
                let (x, y, _, _) = state
                    .resolve_action_target(&mut entry, &opts.target, false, timeout)
                    .await?;
                let live = entry.live.as_ref().unwrap();
                live.page
                    .mouse_move(x, y)
                    .await
                    .map_err(CodedAppError::from_engine)?;
                let capsule = state
                    .build_capsule(
                        &mut entry,
                        opts.snap,
                        false,
                        false,
                        None,
                        rehydrated,
                        true,
                        None,
                        started.elapsed().as_millis() as u64,
                        None,
                    )
                    .await?;
                Ok(ResponsePayload::Capsule(capsule))
            }
            .await;
            drop(entry);
            let delta = drain_session_telemetry(state, &session_id).await;
            (res, delta)
        }
        Command::Scroll(opts) => {
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;
            let res = async {
                let rehydrated = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let timeout = opts
                    .timeout_ms
                    .unwrap_or(state.config.settle.default_timeout_ms);
                if let Some(ref target) = opts.to_target {
                    let _ = state
                        .resolve_action_target(&mut entry, target, true, timeout)
                        .await?;
                } else {
                    let (dx, dy) = match opts.direction {
                        ScrollDirection::Down => (0, opts.pixels),
                        ScrollDirection::Up => (0, -opts.pixels),
                        ScrollDirection::Right => (opts.pixels, 0),
                        ScrollDirection::Left => (-opts.pixels, 0),
                    };
                    let live = entry.live.as_ref().unwrap();
                    let _ = live
                        .page
                        .eval_json(&format!("window.scrollBy({dx}, {dy})"), false)
                        .await
                        .map_err(CodedAppError::from_engine)?;
                }
                let capsule = state
                    .build_capsule(
                        &mut entry,
                        opts.snap,
                        false,
                        false,
                        None,
                        rehydrated,
                        true,
                        None,
                        started.elapsed().as_millis() as u64,
                        None,
                    )
                    .await?;
                Ok(ResponsePayload::Capsule(capsule))
            }
            .await;
            drop(entry);
            let delta = drain_session_telemetry(state, &session_id).await;
            (res, delta)
        }
        Command::Upload(opts) => {
            let arc = match state.get_or_create_session_checked(&session_id).await {
                Ok(a) => a,
                Err(e) => return (Err(e), None),
            };
            let mut entry = arc.lock().await;
            let res = async {
                let rehydrated = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let timeout = opts
                    .timeout_ms
                    .unwrap_or(state.config.settle.default_timeout_ms);
                if opts.target.starts_with('@') && entry.ref_map.is_empty() {
                    state.refresh_refs_for_entry(&mut entry, false).await?;
                }
                let url_before = entry.url.clone();
                let (_, _, bnid, css) = state
                    .resolve_action_target(&mut entry, &opts.target, true, timeout)
                    .await?;
                let loc_ts = state
                    .compute_ts_locator(&entry, bnid, css.as_deref(), &opts.target)
                    .await;
                let files: Vec<PathBuf> = opts.files.iter().map(PathBuf::from).collect();
                let live = entry.live.as_ref().unwrap();
                live.page
                    .set_input_files(bnid, css.as_deref(), files)
                    .await
                    .map_err(CodedAppError::from_engine)?;
                entry.record_action(
                    RecordedActionKind::Upload {
                        locator_ts: loc_ts,
                        files: opts.files.clone(),
                    },
                    url_before.clone(),
                    url_before,
                );
                let capsule = state
                    .build_capsule(
                        &mut entry,
                        opts.snap,
                        false,
                        false,
                        None,
                        rehydrated,
                        true,
                        None,
                        started.elapsed().as_millis() as u64,
                        None,
                    )
                    .await?;
                Ok(ResponsePayload::Capsule(capsule))
            }
            .await;
            drop(entry);
            let delta = drain_session_telemetry(state, &session_id).await;
            (res, delta)
        }
        Command::Wait(opts) => {
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;
            let res = async {
                let rehydrated = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let timeout = opts
                    .timeout_ms
                    .unwrap_or(state.config.settle.default_timeout_ms);
                let url_before = entry.url.clone();
                state
                    .run_wait_step(
                        &mut entry,
                        opts.text.as_deref(),
                        opts.url.as_deref(),
                        opts.selector.as_deref(),
                        opts.ms,
                        timeout,
                    )
                    .await?;
                if let Some(ref txt) = opts.text {
                    entry.record_action(
                        RecordedActionKind::WaitText { text: txt.clone() },
                        url_before.clone(),
                        url_before,
                    );
                } else if let Some(ref u) = opts.url {
                    entry.record_action(
                        RecordedActionKind::WaitUrl {
                            url_glob: u.clone(),
                        },
                        url_before.clone(),
                        url_before,
                    );
                }
                let capsule = state
                    .build_capsule(
                        &mut entry,
                        false,
                        false,
                        false,
                        None,
                        rehydrated,
                        true,
                        None,
                        started.elapsed().as_millis() as u64,
                        None,
                    )
                    .await?;
                Ok(ResponsePayload::Capsule(capsule))
            }
            .await;
            drop(entry);
            let delta = drain_session_telemetry(state, &session_id).await;
            (res, delta)
        }
        Command::Eval(opts) => {
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;
            let res = async {
                let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let live = entry.live.as_ref().unwrap();
                let eval = live.page.eval_json(&opts.expression, true);
                let val = match opts.timeout_ms {
                    // Dropping the call frees the session: a promise that never settles in
                    // the page must not keep it locked.
                    Some(ms) => tokio::time::timeout(std::time::Duration::from_millis(ms), eval)
                        .await
                        .map_err(|_| {
                            CodedAppError::simple(
                                ErrorCode::ScriptEvaluationError,
                                format!("evaluation did not finish within {ms}ms"),
                                true,
                            )
                        })?,
                    None => eval.await,
                }
                .map_err(CodedAppError::from_engine)?;
                Ok(ResponsePayload::EvalResult(val))
            }
            .await;
            drop(entry);
            let delta = drain_session_telemetry(state, &session_id).await;
            (res, delta)
        }
        Command::NavigateHistory {
            direction,
            snap,
            strict_settle,
            timeout_ms,
            wait_until,
        } => {
            let arc = match state.get_or_create_session_checked(&session_id).await {
                Ok(a) => a,
                Err(e) => return (Err(e), None),
            };
            let mut entry = arc.lock().await;
            let res = async {
                let rehydrated = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let timeout = timeout_ms.unwrap_or(state.config.settle.default_timeout_ms);
                let url_before = entry.url.clone();
                let (settled, warning) = state
                    .navigate_history(&mut entry, direction, timeout, strict_settle, wait_until.as_deref())
                    .await?;
                let url_after = if let Some(ref live) = entry.live {
                    live.page.current_url().await.unwrap_or_else(|_| url_before.clone())
                } else {
                    url_before.clone()
                };
                let hist_action = match direction {
                    playright_protocol::HistoryDirection::Back => "goBack",
                    playright_protocol::HistoryDirection::Forward => "goForward",
                    playright_protocol::HistoryDirection::Reload => "reload",
                };
                entry.record_action(
                    RecordedActionKind::NavigateHistory {
                        action: hist_action,
                    },
                    url_before,
                    url_after,
                );
                let capsule = state
                    .build_capsule(
                        &mut entry,
                        snap,
                        false,
                        false,
                        None,
                        rehydrated,
                        settled,
                        warning,
                        started.elapsed().as_millis() as u64,
                        None,
                    )
                    .await?;
                let mut capsule = capsule;
                attach_http_status(&mut capsule, &entry).await;
                Ok(ResponsePayload::Capsule(capsule))
            }
            .await;
            drop(entry);
            let delta = drain_session_telemetry(state, &session_id).await;
            (res, delta)
        }
        Command::BatchDo {
            steps,
            snap,
            strict_settle,
            timeout_ms,
        } => {
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;
            let timeout = timeout_ms.unwrap_or(state.config.settle.default_timeout_ms);
            let first_engine = match steps.first() {
                Some(playright_protocol::BatchStep::Open(o)) => o.engine,
                _ => None,
            };
            let starts_with_open = matches!(
                steps.first(),
                Some(playright_protocol::BatchStep::Open(_))
            );
            let res = async {
                let rehydrated = state
                    .ensure_session_hot(&mut entry, first_engine, None, None, starts_with_open)
                    .await?;
                let mut settled = true;
                let mut settle_warning = None;
                let mut last_url = entry.url.clone();
                entry.batch_explicit_nav = false;

                for (idx, step) in steps.iter().enumerate() {
                    let generation_before = entry.last_ref_generation;
                    if let Some(ref live) = entry.live {
                        // Bounded: a page whose main thread never yields cannot answer, and the
                        // step itself then reports what is wrong within its own timeout.
                        let probe = tokio::time::timeout(
                            std::time::Duration::from_millis(1500),
                            live.page.current_url(),
                        )
                        .await;
                        if let Ok(Ok(cur)) = probe {
                            if cur != last_url {
                                entry.url = cur.clone();
                                let reason = format!("batch step #{idx}: page changed to {cur}");
                                let _ = state
                                    .refresh_refs_for_entry_with_reason(&mut entry, false, &reason)
                                    .await;
                                // This page change was not asked for by an `open` step: refs
                                // of the page the caller navigated to are guarded again, and
                                // any earlier seen page's uniqueness cannot validate `@N` on
                                // the new document (#83).
                                entry.prev_ref_url = None;
                                entry.batch_explicit_nav = false;
                                last_url = cur;
                            }
                        }
                    }

                    let step_start_mono = crate::flight_recorder::flight_monotonic_ms();
                    let step_url_before = entry.url.clone();
                    match state
                        .execute_batch_step(&mut entry, step, timeout, strict_settle)
                        .await
                    {
                        Ok((s, w)) => {
                            if entry.flight_recorder.is_active() {
                                let draft =
                                    crate::flight_recorder::classify_batch_step_for_flight(step);
                                entry.flight_recorder.record_action(draft.into_record(
                                    step_start_mono,
                                    crate::flight_recorder::flight_monotonic_ms(),
                                    Some(step_url_before),
                                    Some(entry.url.clone()),
                                    None,
                                    None,
                                ));
                            }
                            settled = s;
                            settle_warning = w;
                            // An `open` step is a page change the caller asked for: the next
                            // step addresses the refs of the page it opened.
                            if matches!(step, playright_protocol::batch::BatchStep::Open(_)) {
                                last_url = match entry.live {
                                    Some(ref live) => live.page.current_url().await.unwrap_or_else(|_| entry.url.clone()),
                                    None => entry.url.clone(),
                                };
                            }
                        }
                        Err(mut err) => {
                            if entry.flight_recorder.is_active() {
                                let draft =
                                    crate::flight_recorder::classify_batch_step_for_flight(step);
                                let err_info =
                                    crate::flight_recorder::error_to_flight_info(&err);
                                entry.flight_recorder.record_action(draft.into_record(
                                    step_start_mono,
                                    crate::flight_recorder::flight_monotonic_ms(),
                                    Some(step_url_before),
                                    Some(entry.url.clone()),
                                    None,
                                    Some(err_info),
                                ));
                            }
                            let saved_prev_ref_url = entry.prev_ref_url.clone();
                            let saved_seen_ref_url = entry.seen_ref_url.clone();
                            // Capture failure screenshot if live
                            entry.next_ref_reason = Some(format!("batch step #{idx} failure snap"));
                            // Bounded: on a page whose main thread is busy (an endless loop) the
                            // capsule never completes, and the step error must still come back.
                            let cap = tokio::time::timeout(
                                std::time::Duration::from_secs(5),
                                state.build_capsule(
                                    &mut entry,
                                    true,
                                    false,
                                    false,
                                    None,
                                    rehydrated,
                                    false,
                                    None,
                                    started.elapsed().as_millis() as u64,
                                    Some(idx),
                                ),
                            )
                            .await
                            .unwrap_or_else(|_| {
                                Err(CodedAppError::simple(
                                    ErrorCode::EngineUnavailable,
                                    "failure capsule timed out",
                                    true,
                                ))
                            });
                            match cap {
                                Ok(c) => err.details_mut().snapshot_path = c.frame_path,
                                // The full capsule (ref extraction, overlays) can itself fail on
                                // a wedged page; still hand back raw pixels of the failure.
                                Err(_) => {
                                    if let Some(p) = state.capture_plain_failure_frame(&mut entry).await {
                                        err.details_mut().snapshot_path = Some(p);
                                    }
                                }
                            }
                            // This error carries no ref table, so the rebuild above stays
                            // invisible to the caller until its next successful command. When
                            // nothing was rebuilt the caller's table is still the current one.
                            entry.prev_ref_url = saved_prev_ref_url;
                            entry.seen_ref_url = saved_seen_ref_url;
                            if entry.last_ref_generation != generation_before {
                                entry.refs_unseen = true;
                            }
                            entry.batch_explicit_nav = false;
                            err.code = ErrorCode::BatchStepFailed;
                            err.details_mut().failed_step_index = Some(idx);
                            err.message = format!("batch step #{idx} failed: {}", err.message);
                            return Err(err);
                        }
                    }
                }

                entry.batch_explicit_nav = false;
                entry.next_ref_reason = Some("do (batch)".to_string());
                let capsule = state
                    .build_capsule(
                        &mut entry,
                        snap,
                        false,
                        false,
                        None,
                        rehydrated,
                        settled,
                        settle_warning,
                        started.elapsed().as_millis() as u64,
                        Some(steps.len()),
                    )
                    .await?;
                Ok(ResponsePayload::Capsule(capsule))
            }
            .await;
            drop(entry);
            let delta = drain_session_telemetry(state, &session_id).await;
            (res, delta)
        }
        Command::AuthSave { name } => {
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;
            let res = async {
                let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let summary = state.save_auth_profile(&mut entry, &name).await?;
                Ok(ResponsePayload::Ack {
                    message: format!(
                        "saved auth profile '{}' ({} cookies, {} origin storage entries)",
                        summary.name, summary.cookie_count, summary.origin_count
                    ),
                })
            }
            .await;
            (res, None)
        }
        Command::AuthUse { name } => {
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;
            let res = async {
                let prof = load_profile(&state.paths.profiles_dir, &name)
                    .map_err(CodedAppError::from_engine)?;
                let _ = state
                    .ensure_session_hot(&mut entry, None, Some(&name), None, false)
                    .await?;
                Ok(ResponsePayload::Ack {
                    message: format!(
                        "applied auth profile '{}' ({} cookies)",
                        prof.name,
                        prof.cookies.len()
                    ),
                })
            }
            .await;
            (res, None)
        }
        Command::LeaseTestContext(mut opts) => {
            if let Some(ref geo) = opts.geolocation {
                if let Err(e) = validate_geolocation(geo) {
                    return (Err(e), None);
                }
            }
            if let Some(ref mut creds) = opts.http_credentials {
                if let Err(e) = validate_http_credentials(creds) {
                    return (Err(e), None);
                }
            }
            let test_sid = match state.allocate_lease_session_id().await {
                Ok(id) => id,
                Err(e) => return (Err(e), None),
            };
            let arc = match state.get_or_create_session_checked(&test_sid).await {
                Ok(a) => a,
                Err(e) => return (Err(e), None),
            };
            let mut entry = arc.lock().await;
            if let Ok(mut meta) = entry.meta.write() {
                meta.worker_pid = req.client_pid;
            }
            entry.lease_owner_pid = peer_pid;
            entry.pinned = true;
            entry.allow_popups = true;
            entry.ignore_https_errors = opts.ignore_https_errors;
            entry.is_mobile = opts.is_mobile;
            entry.has_touch = opts.has_touch;
            entry.user_agent = opts.user_agent.clone();
            entry.http_credentials = opts.http_credentials.clone();
            entry.javascript_enabled = opts.javascript_enabled;
            entry.record_video = opts.record_video.clone();
            entry.sync_meta();
            let res = async {
                let _ = state
                    .ensure_session_hot(
                        &mut entry,
                        opts.engine,
                        opts.as_profile.as_deref(),
                        opts.viewport.as_ref(),
                        true,
                    )
                    .await?;
                let live = entry.live.as_ref().unwrap();
                if !opts.extra_headers.is_empty() {
                    live.context
                        .set_extra_headers(opts.extra_headers)
                        .await
                        .map_err(CodedAppError::from_engine)?;
                }
                if opts.offline {
                    live.context
                        .set_offline(true)
                        .await
                        .map_err(CodedAppError::from_engine)?;
                }
                if let Some(geo) = opts.geolocation {
                    live.context
                        .set_geolocation(Some(geo))
                        .await
                        .map_err(CodedAppError::from_engine)?;
                }
                live.page
                    .apply_emulation(
                        opts.color_scheme.as_deref(),
                        opts.locale.as_deref(),
                        opts.timezone_id.as_deref(),
                    )
                    .await
                    .map_err(CodedAppError::from_engine)?;
                let page_arc = Arc::clone(&live.page);
                let vp = entry.viewport.clone();
                entry.test_emulation = Some((opts.color_scheme, opts.locale, opts.timezone_id));
                let video_path = if let Some(ref rv) = opts.record_video {
                    match crate::video::VideoRecorder::start(page_arc, rv, &vp).await {
                        Ok(rec) => {
                            let p = rec.output_path().to_string_lossy().to_string();
                            entry.video_recorder = Some(rec);
                            Some(p)
                        }
                        Err(e) => {
                            return Err(CodedAppError::simple(
                                ErrorCode::InvalidRequest,
                                format!("failed to start video recording: {e}"),
                                false,
                            ));
                        }
                    }
                } else {
                    None
                };
                Ok(ResponsePayload::LeaseCreated {
                    session_id: test_sid.clone(),
                    viewport: Some(vp),
                    video_path,
                })
            }
            .await;
            drop(entry);
            if res.is_err() {
                state.close_session(&test_sid).await;
            }
            (res, None)
        }
        Command::ReleaseTestContext {
            capture_failure_snap,
            failed,
            flight_output_dir,
            flight_trace_path,
            attempt,
            dump_flight_record,
        } => {
            if let Some(ref snap_path) = capture_failure_snap {
                let arc_opt = { state.sessions.read().await.get(&session_id).cloned() };
                if let Some(arc) = arc_opt {
                    let mut entry = arc.lock().await;
                    let _ = state
                        .build_capsule(
                            &mut entry,
                            true,
                            false,
                            false,
                            Some(CaptureOutput::Failure(snap_path)),
                            false,
                            true,
                            None,
                            0,
                            None,
                        )
                        .await;
                }
            }
            let inferred_failed = failed.unwrap_or_else(|| {
                capture_failure_snap.is_some()
                    || flight_output_dir.is_some()
                    || flight_trace_path.is_some()
            });
            let attempt_idx = attempt.unwrap_or(0);
            let should_dump_flight = match dump_flight_record {
                Some(explicit) => explicit,
                None => inferred_failed && attempt_idx == 0,
            };
            if should_dump_flight {
                let arc_opt = { state.sessions.read().await.get(&session_id).cloned() };
                if let Some(arc) = arc_opt {
                    let snapshot_ctx = {
                        let mut entry = arc.lock().await;
                        if entry.flight_recorder.is_active() {
                            crate::flight_recorder::capture_live_failure_context(
                                &mut entry,
                                capture_failure_snap.is_none(),
                            )
                            .await;
                            Some((
                                entry.flight_recorder.clone(),
                                entry.url.clone(),
                                entry.title.clone(),
                                capture_failure_snap
                                    .clone()
                                    .or_else(|| entry.last_frame_path.clone()),
                            ))
                        } else {
                            None
                        }
                    };
                    if let Some((handle, page_url, page_title, screenshot_path)) = snapshot_ctx {
                        let derived_dir = flight_output_dir.or_else(|| {
                            capture_failure_snap
                                .as_deref()
                                .and_then(|p| std::path::Path::new(p).parent())
                                .filter(|p| !p.as_os_str().is_empty())
                                .map(|p| p.to_string_lossy().to_string())
                        });
                        let export_opts = playright_protocol::ExportFlightRecordOpts {
                            output_dir: derived_dir,
                            trace_path: flight_trace_path,
                            capsule_path: None,
                            title: None,
                            attempt: attempt_idx,
                            failure_message: None,
                            capture_final_state: false,
                        };
                        let paths_clone = state.paths.clone();
                        let mat_res = tokio::task::spawn_blocking(move || {
                            crate::flight_recorder::materialize_flight_record(
                                &paths_clone,
                                &handle,
                                &page_url,
                                &page_title,
                                screenshot_path.as_deref(),
                                &export_opts,
                                "flight-trace.zip",
                            )
                        })
                        .await;
                        match mat_res {
                            Ok(Err(e)) => {
                                warn!(
                                    "failed to materialize Attempt-{attempt_idx} flight record for {session_id}: {}",
                                    e.message
                                );
                            }
                            Err(e) => {
                                warn!(
                                    "flight record materialization task panicked for {session_id}: {e}"
                                );
                            }
                            Ok(Ok(_)) => {}
                        }
                    }
                }
            }
            let recent_events = {
                let arc_opt = { state.sessions.read().await.get(&session_id).cloned() };
                if let Some(arc) = arc_opt {
                    let (tel_arc, final_url) = {
                        let entry = arc.lock().await;
                        (entry.telemetry.clone(), entry.url.clone())
                    };
                    let mut tel = tel_arc.lock().await;
                    if !final_url.is_empty() {
                        tel.record_visited_route(&final_url, true);
                    }
                    *visited_routes_out = std::mem::take(&mut tel.visited_routes);
                    let mut all: Vec<_> = tel
                        .events
                        .iter()
                        .filter(|ev| {
                            matches!(
                                ev.kind,
                                TelemetryEventKind::ConsoleError { .. }
                                    | TelemetryEventKind::UncaughtError { .. }
                                    | TelemetryEventKind::HttpFailure { .. }
                                    | TelemetryEventKind::RequestFailed { .. }
                                    | TelemetryEventKind::FrameworkErrorOverlay { .. }
                            )
                        })
                        .cloned()
                        .map(|ev| ev.without_network_detail())
                        .collect();
                    if all.len() > 10 {
                        all = all.split_off(all.len() - 10);
                    }
                    all
                } else {
                    Vec::new()
                }
            };
            state.close_session(&session_id).await;
            (Ok(ResponsePayload::TelemetryList(recent_events)), None)
        }
        Command::LocatorAction {
            locator,
            action,
            timeout_ms,
            settle_mode,
        } => {
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;
            let timeout = timeout_ms.unwrap_or(state.config.settle.default_timeout_ms);
            let res = async {
                let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                // One timeout for the whole action, its navigation wait included (Playwright's
                // progress).
                let action_deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(timeout);
                let live = entry.live.as_ref().unwrap();
                if matches!(action, LocatorActionKind::Highlight) {
                    let label = locator.describe();
                    let js =
                        playright_engine::locator_js::build_highlight_locator_js(&locator, &label);
                    live.page
                        .eval_internal_json(&js, false)
                        .await
                        .map_err(CodedAppError::from_engine)?;
                    return Ok(ResponsePayload::Ack {
                        message: entry.url.clone(),
                    });
                }
                if matches!(action, LocatorActionKind::Tap { .. }) && !entry.has_touch {
                    return Err(CodedAppError::simple(
                        ErrorCode::InvalidRequest,
                        "The page does not support tap. Use hasTouch context option to enable touch support.",
                        false,
                    ));
                }
                let mode = match action {
                    LocatorActionKind::Press { .. }
                    | LocatorActionKind::PressSequentially { .. } => LocatorMode::Keyboard,
                    LocatorActionKind::SetInputFiles { .. } => LocatorMode::Attached,
                    LocatorActionKind::Hover { force: false, .. } => LocatorMode::Hover,
                    LocatorActionKind::Click { force: true, .. }
                    | LocatorActionKind::Check { force: true }
                    | LocatorActionKind::Uncheck { force: true }
                    | LocatorActionKind::Hover { force: true, .. }
                    | LocatorActionKind::ScrollIntoView
                    | LocatorActionKind::Focus
                    | LocatorActionKind::Blur
                    | LocatorActionKind::Tap { force: true, .. }
                    | LocatorActionKind::SelectText { force: true }
                    | LocatorActionKind::DragTo { force: true, .. } => LocatorMode::Pointer { force: true },
                    _ => LocatorMode::Pointer { force: false },
                };
                let force = matches!(mode, LocatorMode::Pointer { force: true });
                let ap = live
                    .page
                    .resolve_strict_locator_for_action(&locator, mode, timeout)
                    .await
                    .map_err(CodedAppError::from_engine)?;
                let (x, y, bnid) = action_point(ap, &locator)?;

                let navigation_mode = crate::settle::is_navigation_mode(settle_mode.as_deref());
                // Playwright waits after a click and a press only (`waitForSignalsCreatedBy`); not
                // after a dblclick (the SDK sends it with settle mode `none`), a tap, a hover or a
                // check.
                let signals = (navigation_mode
                    && matches!(action, LocatorActionKind::Click { .. } | LocatorActionKind::Press { .. }))
                .then(|| live.page.navigation_signals());
                let mut should_settle = false;
                match action {
                    LocatorActionKind::Click {
                        button,
                        click_count,
                        modifiers,
                        ..
                    } => {
                        act_on_hit_target(
                            live.page.as_ref(),
                            &locator,
                            force,
                            timeout,
                            action_deadline,
                            (x, y, bnid),
                            |x, y, _| {
                                let (page, modifiers) = (&live.page, &modifiers);
                                async move {
                                    with_modifiers(page, modifiers, async {
                                        page.mouse_click(x, y, button, click_count).await
                                    })
                                    .await
                                }
                            },
                        )
                        .await?;
                        should_settle = true;
                    }
                    LocatorActionKind::Fill { value } => {
                        let secret_before = if entry.flight_recorder.is_active() {
                            typed_field_is_secret(live.page.as_ref(), Some((bnid, None))).await
                        } else {
                            false
                        };
                        live.page
                            .fill_target(x, y, bnid, None, &value, true)
                            .await
                            .map_err(CodedAppError::from_engine)?;
                        if entry.flight_recorder.is_active()
                            && (secret_before || focused_field_is_secret(live.page.as_ref()).await)
                        {
                            entry.flight_recorder.mark_current_action_secret();
                        }
                    }
                    LocatorActionKind::Clear => {
                        live.page
                            .fill_target(x, y, bnid, None, "", true)
                            .await
                            .map_err(CodedAppError::from_engine)?;
                    }
                    LocatorActionKind::PressSequentially { text, delay_ms } => {
                        // Focus the target only if it is not already the active element so an
                        // existing text selection (e.g. from `selectText()`) is preserved.
                        let focus_res = live.page
                            .eval_internal_json(
                                r#"(() => {
                                  const el = window.__pr_loc_target;
                                  if (!el?.isConnected) return { focused: false, secret: false };
                                  const frames = [];
                                  let f = el.ownerDocument?.defaultView?.frameElement;
                                  while (f) {
                                    frames.push(f);
                                    f = f.ownerDocument?.defaultView?.frameElement;
                                  }
                                  frames.reverse();
                                  for (const fr of frames) {
                                    try { fr.focus?.(); } catch (_) {}
                                  }
                                  if (el.getRootNode().activeElement !== el) {
                                    el.focus?.();
                                  }
                                  const t = (el.getAttribute?.('type') || el.type || '').toLowerCase();
                                  const ac = (el.getAttribute?.('autocomplete') || '').toLowerCase();
                                  const secret = t === 'password'
                                    || ac.includes('password')
                                    || ac.includes('one-time-code')
                                    || ac.includes('cc-');
                                  return { focused: el.isConnected, secret };
                                })()"#,
                                false,
                            )
                            .await
                            .map_err(CodedAppError::from_engine)?;
                        if focus_res.get("focused").and_then(|v| v.as_bool()) != Some(true) {
                            return Err(CodedAppError::simple(
                                ErrorCode::InvalidRequest,
                                "locator.pressSequentially could not focus the target element",
                                false,
                            ));
                        }
                        let secret_before = focus_res
                            .get("secret")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        live.page
                            .type_text(&text, delay_ms)
                            .await
                            .map_err(CodedAppError::from_engine)?;
                        if entry.flight_recorder.is_active()
                            && (secret_before || focused_field_is_secret(live.page.as_ref()).await)
                        {
                            entry.flight_recorder.mark_current_action_secret();
                        }
                    }
                    LocatorActionKind::SelectOption { values, specs } => {
                        let selected = live
                            .page
                            .select_options(bnid, None, &specs, &values)
                            .await
                            .map_err(CodedAppError::from_engine)?;
                        return Ok(ResponsePayload::QueryResult(serde_json::json!(selected)));
                    }
                    LocatorActionKind::Check { .. } | LocatorActionKind::Uncheck { .. } => {
                        let checked = matches!(action, LocatorActionKind::Check { .. });
                        act_on_hit_target(
                            live.page.as_ref(),
                            &locator,
                            force,
                            timeout,
                            action_deadline,
                            (x, y, bnid),
                            |x, y, bnid| live.page.set_checked(x, y, bnid, None, checked),
                        )
                        .await?;
                    }
                    LocatorActionKind::Hover { modifiers, .. } => {
                        with_modifiers(&live.page, &modifiers, async {
                            live.page.mouse_move(x, y).await
                        })
                        .await
                        .map_err(CodedAppError::from_engine)?;
                    }
                    LocatorActionKind::Focus | LocatorActionKind::Press { .. } => {
                        let focused = live.page
                            .eval_internal_json(
                                r#"(() => {
                                  const el = window.__pr_loc_target;
                                  if (!el?.isConnected) return false;
                                  const frames = [];
                                  let f = el.ownerDocument?.defaultView?.frameElement;
                                  while (f) {
                                    frames.push(f);
                                    f = f.ownerDocument?.defaultView?.frameElement;
                                  }
                                  frames.reverse();
                                  for (const fr of frames) {
                                    try { fr.focus?.(); } catch (_) {}
                                  }
                                  el.focus?.();
                                  return el.isConnected && el.getRootNode().activeElement === el;
                                })()"#,
                                false,
                            )
                            .await
                            .map_err(CodedAppError::from_engine)?;
                        if let LocatorActionKind::Press { key } = action {
                            if focused.as_bool() != Some(true) {
                                return Err(CodedAppError::simple(
                                    ErrorCode::InvalidRequest,
                                    "locator.press could not focus the target element",
                                    false,
                                ));
                            }
                            live.page
                                .key_press(&key)
                                .await
                                .map_err(CodedAppError::from_engine)?;
                            should_settle = true;
                        }
                    }
                    LocatorActionKind::Blur => {
                        live.page
                            .eval_internal_json(
                                r#"(() => {
                                  const el = window.__pr_loc_target;
                                  if (!el) return false;
                                  el.blur?.();
                                  return true;
                                })()"#,
                                false,
                            )
                            .await
                            .map_err(CodedAppError::from_engine)?;
                    }
                    LocatorActionKind::Tap {
                        modifiers, trial, ..
                    } => {
                        if !trial {
                            act_on_hit_target(
                                live.page.as_ref(),
                                &locator,
                                force,
                                timeout,
                                action_deadline,
                                (x, y, bnid),
                                |x, y, _| {
                                    let (page, modifiers) = (&live.page, &modifiers);
                                    async move {
                                        with_modifiers(page, modifiers, async {
                                            page.touchscreen_tap(x, y).await
                                        })
                                        .await
                                    }
                                },
                            )
                            .await?;
                            should_settle = true;
                        }
                    }
                    LocatorActionKind::SelectText { .. } => {
                        live.page
                            .eval_internal_json(
                                r#"(() => {
                                  const el = window.__pr_loc_target;
                                  if (!el) return false;
                                  const tag = (el.nodeName || '').toUpperCase();
                                  if ((tag === 'INPUT' || tag === 'TEXTAREA') && typeof el.select === 'function') {
                                    el.select();
                                    return true;
                                  }
                                  const doc = el.ownerDocument || document;
                                  const range = doc.createRange();
                                  range.selectNodeContents(el);
                                  const selection = doc.defaultView?.getSelection?.();
                                  if (selection) {
                                    selection.removeAllRanges();
                                    selection.addRange(range);
                                  }
                                  return true;
                                })()"#,
                                false,
                            )
                            .await
                            .map_err(CodedAppError::from_engine)?;
                    }
                    LocatorActionKind::Highlight => {
                        unreachable!("Highlight is handled before actionability resolution")
                    }
                    LocatorActionKind::ScrollIntoView => {}
                    LocatorActionKind::SetInputFiles { files } => {
                        let paths: Vec<PathBuf> = files.into_iter().map(PathBuf::from).collect();
                        live.page
                            .set_input_files(bnid, None, paths)
                            .await
                            .map_err(CodedAppError::from_engine)?;
                    }
                    LocatorActionKind::DragTo { target, force } => {
                        let cleanup_js = r#"(() => {
                          try { window.__pr_cleanup_drag_probe?.(); } catch (_) {}
                          const clearAttr = (root, attr) => {
                            if (!root) return;
                            try {
                              if (root.removeAttribute && root.hasAttribute(attr)) root.removeAttribute(attr);
                            } catch (_) {}
                            const kids = root.children || [];
                            for (const c of kids) {
                              clearAttr(c, attr);
                              if (c.shadowRoot) clearAttr(c.shadowRoot, attr);
                              if (c.tagName === 'IFRAME' || c.tagName === 'FRAME') {
                                try { if (c.contentDocument?.documentElement) clearAttr(c.contentDocument.documentElement, attr); } catch (_) {}
                              }
                            }
                          };
                          if (document.documentElement) {
                            clearAttr(document.documentElement, 'data-__pr-drag-src');
                            clearAttr(document.documentElement, 'data-__pr-drag-dst');
                          }
                        })()"#;

                        let _ = live.page.eval_json(cleanup_js, false).await;
                        let _ = live
                            .page
                            .eval_internal_json(
                                r#"(() => {
                                  const src = window.__pr_loc_target;
                                  if (!src) return false;
                                  const el = src.closest ? (src.closest('[draggable="true"]') || src) : src;
                                  el.setAttribute('data-__pr-drag-src', '1');
                                  return true;
                                })()"#,
                                false,
                            )
                            .await;

                        let drag_res: Result<(), CodedAppError> = async {
                            let ap_dst = live
                                .page
                                .resolve_strict_locator_for_action(&target, LocatorMode::Pointer { force }, timeout)
                                .await
                                .map_err(CodedAppError::from_engine)?;
                            let (tx, ty) = match ap_dst {
                                ActionPointResult::Ready { x, y, .. } => (x, y),
                                ActionPointResult::NotFound => {
                                    return Err(CodedAppError::simple(
                                        ErrorCode::ElementNotFound,
                                        format!("drag target matched 0 elements: {}", target.describe()),
                                        true,
                                    ));
                                }
                                ActionPointResult::Ambiguous { count } => {
                                    return Err(CodedAppError::simple(
                                        ErrorCode::StrictModeViolation,
                                        format!("drag target matched {count} elements: {}", target.describe()),
                                        false,
                                    ));
                                }
                                ActionPointResult::NotVisible => {
                                    return Err(CodedAppError::simple(
                                        ErrorCode::ElementNotVisible,
                                        "drag target is not visible",
                                        true,
                                    ));
                                }
                                ActionPointResult::Disabled => {
                                    return Err(CodedAppError::simple(
                                        ErrorCode::ElementDisabled,
                                        "drag target is disabled",
                                        false,
                                    ));
                                }
                                ActionPointResult::NotStable => {
                                    return Err(CodedAppError::simple(
                                        ErrorCode::ElementNotStable,
                                        "drag target is not stable",
                                        true,
                                    ));
                                }
                                ActionPointResult::Obscured { blocker } => {
                                    return Err(CodedAppError::simple(
                                        ErrorCode::ElementObscured,
                                        format!("drag target obscured by {blocker}"),
                                        false,
                                    ));
                                }
                            };

                            let _ = live
                                .page
                                .eval_internal_json(
                                    r#"(() => {
                                      const dst = window.__pr_loc_target;
                                      if (!dst) return false;
                                      dst.setAttribute('data-__pr-drag-dst', '1');
                                      return true;
                                    })()"#,
                                    false,
                                )
                                .await;

                            let _ = live
                                .page
                                .eval_json(
                                    r#"(() => {
                                      const findMarked = (root, attr) => {
                                        if (!root) return null;
                                        if (root.hasAttribute && root.hasAttribute(attr)) return root;
                                        const kids = root.children || [];
                                        for (const c of kids) {
                                          if (c.hasAttribute && c.hasAttribute(attr)) return c;
                                          if (c.shadowRoot) {
                                            const sHit = findMarked(c.shadowRoot, attr);
                                            if (sHit) return sHit;
                                          }
                                          if (c.tagName === 'IFRAME' || c.tagName === 'FRAME') {
                                            try {
                                              if (c.contentDocument?.documentElement) {
                                                const fHit = findMarked(c.contentDocument.documentElement, attr);
                                                if (fHit) return fHit;
                                              }
                                            } catch (_) {}
                                          }
                                          const sub = findMarked(c, attr);
                                          if (sub) return sub;
                                        }
                                        return null;
                                      };
                                      window.__pr_saw_native_drop = false;
                                      const dst = findMarked(document.documentElement, 'data-__pr-drag-dst');
                                      const doc = (dst && dst.ownerDocument) || document;
                                      const onDrop = () => { window.__pr_saw_native_drop = true; };
                                      doc.addEventListener('drop', onDrop, { capture: true, once: true });
                                      window.__pr_cleanup_drag_probe = () => doc.removeEventListener('drop', onDrop, { capture: true });
                                      return true;
                                    })()"#,
                                    false,
                                )
                                .await;

                            live.page
                                .mouse_drag(x, y, tx, ty, 10)
                                .await
                                .map_err(CodedAppError::from_engine)?;

                            let _ = live
                                .page
                                .eval_json(
                                    r#"(() => {
                                      const findMarked = (root, attr) => {
                                        if (!root) return null;
                                        if (root.hasAttribute && root.hasAttribute(attr)) return root;
                                        const kids = root.children || [];
                                        for (const c of kids) {
                                          if (c.hasAttribute && c.hasAttribute(attr)) return c;
                                          if (c.shadowRoot) {
                                            const sHit = findMarked(c.shadowRoot, attr);
                                            if (sHit) return sHit;
                                          }
                                          if (c.tagName === 'IFRAME' || c.tagName === 'FRAME') {
                                            try {
                                              if (c.contentDocument?.documentElement) {
                                                const fHit = findMarked(c.contentDocument.documentElement, attr);
                                                if (fHit) return fHit;
                                              }
                                            } catch (_) {}
                                          }
                                          const sub = findMarked(c, attr);
                                          if (sub) return sub;
                                        }
                                        return null;
                                      };
                                      const dragSrc = findMarked(document.documentElement, 'data-__pr-drag-src');
                                      const dst = findMarked(document.documentElement, 'data-__pr-drag-dst');
                                      try { window.__pr_cleanup_drag_probe?.(); } catch (_) {}
                                      if (window.__pr_saw_native_drop || !dragSrc || !dst) return 'native';
                                      const isDraggable = dragSrc.getAttribute && dragSrc.getAttribute('draggable') === 'true';
                                      if (!isDraggable) return 'no-draggable';
                                      const srcWin = dragSrc.ownerDocument?.defaultView || window;
                                      const dstWin = dst.ownerDocument?.defaultView || window;
                                      let dt = null;
                                      try { dt = new dstWin.DataTransfer(); } catch (_) {
                                        try { dt = new DataTransfer(); } catch (_) {}
                                      }
                                      if (dt) {
                                        const store = new Map();
                                        const origSet = typeof dt.setData === 'function' ? dt.setData.bind(dt) : null;
                                        const origGet = typeof dt.getData === 'function' ? dt.getData.bind(dt) : null;
                                        const origClear = typeof dt.clearData === 'function' ? dt.clearData.bind(dt) : null;
                                        const norm = (f) => (f === 'text' ? 'text/plain' : f === 'url' ? 'text/uri-list' : String(f || ''));
                                        try {
                                          Object.defineProperty(dt, 'setData', {
                                            configurable: true,
                                            value: (fmt, val) => {
                                              const k = norm(fmt);
                                              store.set(k, String(val));
                                              try { origSet?.(k, String(val)); } catch (_) {}
                                            }
                                          });
                                          Object.defineProperty(dt, 'getData', {
                                            configurable: true,
                                            value: (fmt) => {
                                              const k = norm(fmt);
                                              const nativeVal = (() => { try { return origGet?.(k) || ''; } catch (_) { return ''; } })();
                                              return nativeVal || store.get(k) || '';
                                            }
                                          });
                                          Object.defineProperty(dt, 'clearData', {
                                            configurable: true,
                                            value: (fmt) => {
                                              if (fmt === undefined) store.clear();
                                              else store.delete(norm(fmt));
                                              try { origClear?.(fmt); } catch (_) {}
                                            }
                                          });
                                        } catch (_) {}
                                      }
                                      const fire = (el, win, type) => {
                                        const rect = el.getBoundingClientRect();
                                        const cx = rect.left + rect.width * 0.5;
                                        const cy = rect.top + rect.height * 0.5;
                                        const Ev = win.DragEvent || win.Event;
                                        let ev;
                                        try {
                                          ev = new Ev(type, {
                                            bubbles: true,
                                            cancelable: true,
                                            dataTransfer: dt,
                                            clientX: cx,
                                            clientY: cy,
                                          });
                                        } catch (_) {
                                          ev = new win.Event(type, { bubbles: true, cancelable: true });
                                          try { Object.defineProperty(ev, 'dataTransfer', { value: dt }); } catch (_) {}
                                          try { Object.defineProperty(ev, 'clientX', { value: cx }); } catch (_) {}
                                          try { Object.defineProperty(ev, 'clientY', { value: cy }); } catch (_) {}
                                        }
                                        return el.dispatchEvent(ev);
                                      };
                                      fire(dragSrc, srcWin, 'dragstart');
                                      fire(dst, dstWin, 'dragenter');
                                      fire(dst, dstWin, 'dragover');
                                      fire(dst, dstWin, 'drop');
                                      fire(dragSrc, srcWin, 'dragend');
                                      return 'synthetic';
                                    })()"#,
                                    false,
                                )
                                .await;
                            Ok(())
                        }
                        .await;
                        let _ = live.page.eval_json(cleanup_js, false).await;
                        drag_res?;
                        should_settle = true;
                    }
                }

                // Right after a commit, `current_url` could still read the old document.
                let barrier = crate::settle::wait_for_navigation_signals(signals, action_deadline)
                    .await
                    .map_err(|e| {
                        let mut err = CodedAppError::from_engine(e);
                        err.message = format!("Timeout {timeout}ms exceeded: {}", err.message);
                        err
                    })?;
                let committed_url = barrier.clone().flatten();
                if barrier.is_none() && should_settle && !navigation_mode && settle_mode.as_deref() != Some("none") {
                    let _ = wait_for_smart_settle(
                        live.page.as_ref(),
                        &state.config.settle.ignore_url_patterns,
                        state.config.settle.quiet_window_ms,
                        timeout,
                        false,
                    )
                    .await;
                }
                let waited = !navigation_mode && settle_mode.as_deref() != Some("none");
                if let Some(url) = committed_url {
                    entry.url = url;
                } else if let Some(url) = displayed_url(live.page.as_ref(), waited).await {
                    entry.url = url;
                }
                Ok(ResponsePayload::Ack {
                    message: entry.url.clone(),
                })
            }
            .await;
            let res = enrich_locator_error(res, &entry, &locator).await;
            drop(entry);
            let delta = drain_session_telemetry(state, &session_id).await;
            (res, delta)
        }
        Command::LocatorQuery {
            locator,
            query,
            timeout_ms,
        } => {
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;
            let timeout = timeout_ms.unwrap_or(state.config.settle.default_timeout_ms);
            // Hard stop slightly after the query's own timeout: a user function evaluated in
            // the page can return a promise that never settles.
            // `evaluateAll` does not wait for elements (timeout 0) but its function still gets
            // the default budget to run.
            let run_budget = match query {
                playright_protocol::LocatorQueryKind::EvaluateAll { .. } if timeout == 0 => {
                    state.config.settle.default_timeout_ms
                }
                _ => timeout,
            };
            let hard_stop = std::time::Duration::from_millis(run_budget.saturating_add(1_000));
            // Waking the session is outside the hard stop: cutting a browser launch or a
            // rehydration midway would leave the session half-built.
            if let Err(err) = state.ensure_session_hot(&mut entry, None, None, None, false).await {
                drop(entry);
                return (Err(err), None);
            }
            let res = tokio::time::timeout(hard_stop, async {
                let live = entry.live.as_ref().unwrap();
                if let playright_protocol::LocatorQueryKind::Screenshot {
                    full_page,
                    clip,
                    image_type,
                    quality,
                    omit_background,
                    mask,
                    mask_color,
                    animations,
                    caret,
                    scale,
                    trace_frame,
                } = query
                {
                    if quality.is_some()
                        && image_type == playright_protocol::ScreenshotImageType::Png
                    {
                        return Err(CodedAppError::simple(
                            ErrorCode::InvalidRequest,
                            "quality is unsupported for the png screenshots",
                            false,
                        ));
                    }
                    if quality.is_some_and(|q| q > 100) {
                        return Err(CodedAppError::simple(
                            ErrorCode::InvalidRequest,
                            "quality must be between 0 and 100",
                            false,
                        ));
                    }
                    if clip.is_some_and(|c| {
                        !c.x.is_finite()
                            || !c.y.is_finite()
                            || !c.width.is_finite()
                            || !c.height.is_finite()
                            || c.width <= 0.0
                            || c.height <= 0.0
                    }) {
                        return Err(CodedAppError::simple(
                            ErrorCode::InvalidRequest,
                            "Clipped area is either empty or outside the resulting image",
                            false,
                        ));
                    }
                    let jpeg_quality = quality.unwrap_or(80);
                    let parsed_mask_color = match mask_color.as_deref() {
                        Some(color) => parse_css_color(color).map_err(|e| {
                            CodedAppError::simple(ErrorCode::InvalidRequest, e.to_string(), false)
                        })?,
                        None => DEFAULT_MASK_COLOR,
                    };

                    let disable_animations =
                        animations == playright_protocol::ScreenshotAnimations::Disabled;
                    let hide_caret = caret == playright_protocol::ScreenshotCaret::Hide;

                    if disable_animations {
                        let _ = live
                            .page
                            .eval_json(
                                r#"(() => {
                                  if (!document.getElementById('__pr_freeze_anim')) {
                                    const s = document.createElement('style');
                                    s.id = '__pr_freeze_anim';
                                    s.textContent = '*, *::before, *::after { animation-duration: 0s !important; animation-delay: 0s !important; transition-duration: 0s !important; transition-delay: 0s !important; }';
                                    (document.head || document.documentElement).appendChild(s);
                                  }
                                  window.__pr_paused_anims = [];
                                  if (typeof document.getAnimations === 'function') {
                                    for (const a of document.getAnimations()) {
                                      if (a.playState === 'running') {
                                        try { a.pause(); window.__pr_paused_anims.push(a); } catch (_) {}
                                      }
                                    }
                                  }
                                })()"#,
                                false,
                            )
                            .await;
                    }
                    if hide_caret {
                        let _ = live
                            .page
                            .eval_json(
                                r#"(() => {
                                  if (!document.getElementById('__pr_hide_caret')) {
                                    const s = document.createElement('style');
                                    s.id = '__pr_hide_caret';
                                    s.textContent = '*, *::before, *::after { caret-color: transparent !important; }';
                                    (document.head || document.documentElement).appendChild(s);
                                  }
                                })()"#,
                                false,
                            )
                            .await;
                    }

                    enum Capture {
                        TraceJpeg(String),
                        Frame(Option<CropRect>, Vec<CropRect>, playright_engine::CapturedFrame),
                    }
                    let capture_result: Result<Capture, CodedAppError> =
                        async {
                            // Avoid PNG decoding and JPEG re-encoding under the session lock.
                            // Never bypass transformations such as masking or cropping.
                            if trace_frame
                                && image_type == playright_protocol::ScreenshotImageType::Jpeg
                                && !full_page
                                && locator.is_none()
                                && clip.is_none()
                                && mask.is_empty()
                                && scale == playright_protocol::ScreenshotScale::Device
                            {
                                if let Some(data) = live.page
                                    .capture_trace_jpeg(jpeg_quality)
                                    .await
                                    .map_err(CodedAppError::from_engine)?
                                {
                                    return Ok(Capture::TraceJpeg(data));
                                }
                            }
                            let crop = if let Some(ref loc) = locator {
                                let boxes = live
                                    .page
                                    .locator_bounding_boxes(std::slice::from_ref(loc))
                                    .await
                                    .map_err(CodedAppError::from_engine)?;
                                let b = boxes.into_iter().next().flatten().ok_or_else(|| {
                                    CodedAppError::simple(
                                        ErrorCode::ElementNotFound,
                                        "screenshot target not visible",
                                        true,
                                    )
                                })?;
                                Some(CropRect {
                                    x: b.x,
                                    y: b.y,
                                    width: b.width,
                                    height: b.height,
                                })
                            } else {
                                clip.map(|c| CropRect {
                                    x: c.x,
                                    y: c.y,
                                    width: c.width,
                                    height: c.height,
                                })
                            };

                            let masks: Vec<CropRect> = if mask.is_empty() {
                                Vec::new()
                            } else {
                                live.page
                                    .locator_all_bounding_boxes(&mask, full_page)
                                    .await
                                    .unwrap_or_default()
                                    .into_iter()
                                    .map(|b| CropRect {
                                        x: b.x,
                                        y: b.y,
                                        width: b.width,
                                        height: b.height,
                                    })
                                    .collect()
                            };

                            let raw_frame = live
                                .page
                                .capture_frame(CaptureOptions {
                                    full_page,
                                    omit_background: omit_background
                                        && image_type
                                            == playright_protocol::ScreenshotImageType::Png,
                                })
                                .await
                                .map_err(CodedAppError::from_engine)?;

                            Ok(Capture::Frame(crop, masks, raw_frame))
                        }
                        .await;

                    if hide_caret {
                        let _ = live
                            .page
                            .eval_json("document.getElementById('__pr_hide_caret')?.remove()", false)
                            .await;
                    }
                    if disable_animations {
                        let _ = live
                            .page
                            .eval_json(
                                r#"(() => {
                                  document.getElementById('__pr_freeze_anim')?.remove();
                                  if (Array.isArray(window.__pr_paused_anims)) {
                                    for (const a of window.__pr_paused_anims) {
                                      try { a.play(); } catch (_) {}
                                    }
                                    delete window.__pr_paused_anims;
                                  }
                                })()"#,
                                false,
                            )
                            .await;
                    }

                    let (crop, masks, raw_frame) = match capture_result? {
                        Capture::TraceJpeg(data) => {
                            return Ok(ResponsePayload::QueryResult(serde_json::json!({
                                "base64": data,
                            })));
                        }
                        Capture::Frame(crop, masks, frame) => (crop, masks, frame),
                    };
                    let encoding = match image_type {
                        playright_protocol::ScreenshotImageType::Png => ScreenshotEncoding::Png,
                        playright_protocol::ScreenshotImageType::Jpeg => {
                            ScreenshotEncoding::Jpeg {
                                quality: jpeg_quality,
                            }
                        }
                    };
                    let css_scale = scale == playright_protocol::ScreenshotScale::Css;
                    let (b64, width, height) = tokio::task::spawn_blocking(move || {
                        let shot = prepare_screenshot_frame(
                            &raw_frame,
                            crop,
                            &masks,
                            parsed_mask_color,
                            css_scale,
                            encoding,
                        )
                        .map_err(|e| {
                            CodedAppError::simple(
                                ErrorCode::EngineUnavailable,
                                e.to_string(),
                                false,
                            )
                        })?;
                        use base64::Engine as _;
                        let b64 = base64::engine::general_purpose::STANDARD.encode(&shot.bytes);
                        Ok::<(String, u32, u32), CodedAppError>((b64, shot.width, shot.height))
                    })
                    .await
                    .map_err(|e| {
                        CodedAppError::simple(
                            ErrorCode::EngineUnavailable,
                            format!("screenshot task failed: {e}"),
                            false,
                        )
                    })??;
                    return Ok(ResponsePayload::QueryResult(serde_json::json!({
                        "base64": b64,
                        "width": width,
                        "height": height
                    })));
                }
                let val = live
                    .page
                    .query_locator(locator.as_ref(), &query, timeout)
                    .await
                    .map_err(CodedAppError::from_engine)?;
                Ok(ResponsePayload::QueryResult(val))
            })
            .await
            .unwrap_or_else(|_| {
                Err(CodedAppError::simple(
                    ErrorCode::ScriptEvaluationError,
                    format!("locator query did not finish within {}ms", hard_stop.as_millis()),
                    true,
                ))
            });
            let res = match locator.as_ref() {
                Some(chain) => enrich_locator_error(res, &entry, chain).await,
                None => res,
            };
            drop(entry);
            (res, None)
        }
        Command::AssertLocator {
            locator,
            assertion,
            negate,
            timeout_ms,
        } => {
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;
            let res = async {
                let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let live = entry.live.as_ref().unwrap();
                let outcome = live
                    .page
                    .eval_locator_assertion(&locator, &assertion, negate, timeout_ms)
                    .await
                    .map_err(CodedAppError::from_engine)?;
                if outcome.passed {
                    Ok(ResponsePayload::Ack {
                        message: "assertion passed".to_string(),
                    })
                } else {
                    let code = if outcome.strict_violation {
                        ErrorCode::StrictModeViolation
                    } else {
                        ErrorCode::AssertionFailed
                    };
                    Err(CodedAppError::with_details(
                        code,
                        outcome.message,
                        false,
                        CodedAppErrorDetails {
                            expected: outcome.expected,
                            actual: outcome.actual,
                            ..Default::default()
                        },
                    ))
                }
            }
            .await;
            let res = enrich_locator_error(res, &entry, &locator).await;
            drop(entry);
            let delta = drain_session_telemetry(state, &session_id).await;
            (res, delta)
        }
        Command::AssertPage {
            assertion,
            negate,
            timeout_ms,
        } => {
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;
            let res = async {
                let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let live = entry.live.as_ref().unwrap();
                let outcome = live
                    .page
                    .eval_page_assertion(&assertion, negate, timeout_ms)
                    .await
                    .map_err(CodedAppError::from_engine)?;
                if outcome.passed {
                    Ok(ResponsePayload::Ack {
                        message: "assertion passed".to_string(),
                    })
                } else {
                    Err(CodedAppError::with_details(
                        ErrorCode::AssertionFailed,
                        outcome.message,
                        false,
                        CodedAppErrorDetails {
                            expected: outcome.expected,
                            actual: outcome.actual,
                            ..Default::default()
                        },
                    ))
                }
            }
            .await;
            drop(entry);
            let delta = drain_session_telemetry(state, &session_id).await;
            (res, delta)
        }
        Command::MatchScreenshot {
            locator,
            baseline_path,
            playwright_baseline_path,
            artifact_dir,
            update_snapshots,
            threshold,
            max_diff_pixels,
            max_diff_pixel_ratio,
            mask,
            disable_animations,
            full_page,
            negate,
        } => {
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;
            let res = async {
                let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let live = entry.live.as_ref().unwrap();
                let _ = live.page.eval_json("document.fonts.ready", true).await;
                if disable_animations {
                    let _ = live
                        .page
                        .eval_json(
                            r#"(() => {
                              if (!document.getElementById('__pr_freeze_anim')) {
                                const s = document.createElement('style');
                                s.id = '__pr_freeze_anim';
                                s.textContent = '*, *::before, *::after { animation-duration: 0s !important; animation-delay: 0s !important; transition-duration: 0s !important; transition-delay: 0s !important; caret-color: transparent !important; }';
                                document.head.appendChild(s);
                              }
                            })()"#,
                            false,
                        )
                        .await;
                }

                let crop = if let Some(ref loc) = locator {
                    let boxes = live
                        .page
                        .locator_bounding_boxes(std::slice::from_ref(loc))
                        .await
                        .map_err(CodedAppError::from_engine)?;
                    let b = boxes.into_iter().next().flatten().ok_or_else(|| {
                        CodedAppError::simple(
                            ErrorCode::ElementNotFound,
                            "screenshot locator element not visible",
                            true,
                        )
                    })?;
                    Some(CropRect {
                        x: b.x,
                        y: b.y,
                        width: b.width,
                        height: b.height,
                    })
                } else {
                    None
                };

                let mask_boxes = live
                    .page
                    .locator_bounding_boxes(&mask)
                    .await
                    .unwrap_or_default();
                let masks: Vec<CropRect> = mask_boxes
                    .into_iter()
                    .flatten()
                    .map(|b| CropRect {
                        x: b.x,
                        y: b.y,
                        width: b.width,
                        height: b.height,
                    })
                    .collect();

                let raw_frame = live
                    .page
                    .capture_frame(CaptureOptions {
                        full_page,
                        ..Default::default()
                    })
                    .await
                    .map_err(CodedAppError::from_engine)?;

                if disable_animations {
                    let _ = live
                        .page
                        .eval_json("document.getElementById('__pr_freeze_anim')?.remove()", false)
                        .await;
                }

                let paths_clone = state.paths.clone();
                let (match_res, written_bytes) = tokio::task::spawn_blocking(move || {
                    let mut written: u64 = 0;
                    let actual =
                        prepare_screenshot_webp_frame(&raw_frame, crop, &masks).map_err(|e| {
                            CodedAppError::simple(
                                ErrorCode::EngineUnavailable,
                                e.to_string(),
                                false,
                            )
                        })?;

                    let mut baseline_path = baseline_path;
                    // A migrated suite keeps its Playwright baselines: compare against one until
                    // PlayRight has its own (it is never written; --update-snapshots writes ours).
                    let mut playwright_baseline: Option<Vec<u8>> = None;
                    if !update_snapshots && !Path::new(&baseline_path).exists() {
                        if let Some(pw) = playwright_baseline_path
                            .as_deref()
                            .filter(|p| Path::new(p).exists())
                        {
                            let png = std::fs::read(pw).map_err(|e| {
                                CodedAppError::simple(
                                    ErrorCode::InvalidRequest,
                                    format!("failed to read baseline {pw}: {e}"),
                                    false,
                                )
                            })?;
                            let webp = playright_vision::png_to_webp(&png).map_err(|e| {
                                CodedAppError::simple(
                                    ErrorCode::InvalidRequest,
                                    format!("failed to decode baseline {pw}: {e}"),
                                    false,
                                )
                            })?;
                            playwright_baseline = Some(webp);
                            baseline_path = pw.to_string();
                        }
                    }
                    let baseline = Path::new(&baseline_path);
                    let missing = playwright_baseline.is_none() && !baseline.exists();
                    if negate && missing {
                        return Ok((
                            Err(CodedAppError::simple(
                                ErrorCode::VisualDiffFailed,
                                format!(
                                    "no snapshot exists at {baseline_path}: a negated screenshot assertion \
                                     needs a baseline to differ from (create it with --update-snapshots)"
                                ),
                                false,
                            )),
                            written,
                        ));
                    }
                    if !negate && (update_snapshots || missing) {
                        if let Some(p) = baseline.parent() {
                            let _ = std::fs::create_dir_all(p);
                        }
                        std::fs::write(baseline, &actual.webp_bytes).map_err(|e| {
                            CodedAppError::simple(
                                ErrorCode::InvalidRequest,
                                format!("failed to write baseline {baseline_path}: {e}"),
                                false,
                            )
                        })?;
                        written = written.saturating_add(actual.webp_bytes.len() as u64);
                        if update_snapshots {
                            return Ok((
                                Ok(ResponsePayload::Ack {
                                    message: format!("saved snapshot baseline {baseline_path}"),
                                }),
                                written,
                            ));
                        }
                        return Ok((
                            Err(CodedAppError::with_details(
                                ErrorCode::VisualDiffFailed,
                                format!(
                                    "A snapshot doesn't exist at {baseline_path}, writing actual. \
                                     Review it, then re-run (or pass --update-snapshots to accept new baselines)."
                                ),
                                false,
                                CodedAppErrorDetails {
                                    snapshot_path: Some(baseline_path.clone()),
                                    ..Default::default()
                                },
                            )),
                            written,
                        ));
                    }

                    let expected_bytes = match playwright_baseline {
                        Some(bytes) => bytes,
                        None => std::fs::read(baseline).map_err(|e| {
                            CodedAppError::simple(
                                ErrorCode::InvalidRequest,
                                format!("failed to read baseline {baseline_path}: {e}"),
                                false,
                            )
                        })?,
                    };

                    let art_dir = Path::new(&artifact_dir);
                    let mut save = |name: &str, bytes: &[u8]| {
                        written = written.saturating_add(bytes.len() as u64);
                        retention::artifact(&paths_clone, Kind::Results, &art_dir.join(name), bytes)
                            .ok()
                            .map(|p| p.to_string_lossy().into_owned())
                    };

                    let res = match diff_webp_images_ex(
                        &expected_bytes,
                        &actual.webp_bytes,
                        threshold,
                        false,
                        negate,
                    ) {
                        Ok(report) => {
                            let raw_failed = if let Some(max_px) = max_diff_pixels {
                                report.diff_pixels > max_px
                            } else if let Some(max_ratio) = max_diff_pixel_ratio {
                                report.diff_ratio > max_ratio
                            } else {
                                report.diff_pixels > 0
                            };
                            if negate {
                                if !raw_failed {
                                    Err(CodedAppError::with_details(
                                        ErrorCode::VisualDiffFailed,
                                        "Screenshot unexpectedly matched baseline when negated",
                                        false,
                                        CodedAppErrorDetails {
                                            expected: Some(baseline_path),
                                            ..Default::default()
                                        },
                                    ))
                                } else {
                                    Ok(ResponsePayload::Ack {
                                        message: "screenshot differed from baseline as expected (negated)".to_string(),
                                    })
                                }
                            } else if raw_failed {
                                let _ = std::fs::create_dir_all(art_dir);
                                let expected_out = save("expected.webp", &expected_bytes);
                                let actual_out = save("actual.webp", &actual.webp_bytes);
                                let diff_out = save("diff.webp", &report.diff_webp_bytes);
                                Err(CodedAppError::with_details(
                                    ErrorCode::VisualDiffFailed,
                                    format!(
                                        "Screenshot mismatch: {} pixels ({:.3}%) differ from baseline",
                                        report.diff_pixels,
                                        report.diff_ratio * 100.0
                                    ),
                                    false,
                                    CodedAppErrorDetails {
                                        snapshot_path: diff_out,
                                        expected: expected_out,
                                        actual: actual_out,
                                        ..Default::default()
                                    },
                                ))
                            } else {
                                Ok(ResponsePayload::Ack {
                                    message: "screenshot matched baseline".to_string(),
                                })
                            }
                        }
                        Err(e) => {
                            let _ = std::fs::create_dir_all(art_dir);
                            let expected_out = save("expected.webp", &expected_bytes);
                            let actual_out = save("actual.webp", &actual.webp_bytes);
                            Err(CodedAppError::with_details(
                                ErrorCode::VisualDiffFailed,
                                e.to_string(),
                                false,
                                CodedAppErrorDetails {
                                    expected: expected_out,
                                    actual: actual_out,
                                    ..Default::default()
                                },
                            ))
                        }
                    };
                    Ok::<(Result<ResponsePayload, CodedAppError>, u64), CodedAppError>((
                        res, written,
                    ))
                })
                .await
                .map_err(|e| {
                    CodedAppError::simple(
                        ErrorCode::EngineUnavailable,
                        format!("screenshot diff task failed: {e}"),
                        false,
                    )
                })??;
                if written_bytes > 0 {
                    state.note_retention_bytes(written_bytes);
                }
                match_res
            }
            .await;
            (res, None)
        }
        Command::SetNetworkRoutes { patterns } => {
            let page_opt = { state.route_pages.read().await.get(&session_id).cloned() };
            let res = match page_opt {
                Some(page) => page
                    .set_fetch_patterns(patterns)
                    .await
                    .map(|()| ResponsePayload::Ack {
                        message: "routes updated".to_string(),
                    })
                    .map_err(CodedAppError::from_engine),
                None => Err(CodedAppError::simple(
                    ErrorCode::SessionNotFound,
                    "session has no live page for route interception",
                    true,
                )),
            };
            (res, None)
        }
        Command::PollRouteIntercept { timeout_ms } => {
            let page_opt = { state.route_pages.read().await.get(&session_id).cloned() };
            let res = match page_opt {
                Some(page) => page
                    .poll_route_intercept(timeout_ms)
                    .await
                    .map(ResponsePayload::RouteIntercepted)
                    .map_err(CodedAppError::from_engine),
                None => Ok(ResponsePayload::RouteIntercepted(None)),
            };
            (res, None)
        }
        Command::ResolveRouteIntercept {
            intercept_id,
            resolution,
        } => {
            let page_opt = { state.route_pages.read().await.get(&session_id).cloned() };
            let res = match page_opt {
                Some(page) => page
                    .resolve_route_intercept(&intercept_id, resolution)
                    .await
                    .map(|()| ResponsePayload::Ack {
                        message: "intercept resolved".to_string(),
                    })
                    .map_err(CodedAppError::from_engine),
                None => Ok(ResponsePayload::Ack {
                    message: "session already closed".to_string(),
                }),
            };
            (res, None)
        }
        Command::SetDialogInterception { enabled } => {
            let page_opt = { state.route_pages.read().await.get(&session_id).cloned() };
            let res = if let Some(page) = page_opt {
                page.set_dialog_interception(enabled)
                    .await
                    .map(|()| ResponsePayload::Ack {
                        message: format!("dialog interception set to {enabled}"),
                    })
                    .map_err(CodedAppError::from_engine)
            } else {
                let arc = state.get_or_create_session(&session_id).await;
                let mut entry = arc.lock().await;
                async {
                    let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                    let live = entry.live.as_ref().unwrap();
                    live.page
                        .set_dialog_interception(enabled)
                        .await
                        .map(|()| ResponsePayload::Ack {
                            message: format!("dialog interception set to {enabled}"),
                        })
                        .map_err(CodedAppError::from_engine)
                }
                .await
            };
            (res, None)
        }
        Command::PollDialog { timeout_ms } => {
            let page_opt = { state.route_pages.read().await.get(&session_id).cloned() };
            let res = match page_opt {
                Some(page) => page
                    .poll_dialog(timeout_ms)
                    .await
                    .map(ResponsePayload::DialogIntercepted)
                    .map_err(CodedAppError::from_engine),
                None => Ok(ResponsePayload::DialogIntercepted(None)),
            };
            (res, None)
        }
        Command::CdpSessionAttach => {
            let arc = state.get_or_create_session(&session_id).await;
            let res = async {
                let page = {
                    let mut entry = arc.lock().await;
                    let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                    Arc::clone(&entry.live.as_ref().unwrap().page)
                };
                let id = page.cdp_session_attach().await.map_err(CodedAppError::from_engine)?;
                Ok(ResponsePayload::QueryResult(serde_json::json!({ "cdp_session_id": id })))
            }
            .await;
            (res, None)
        }
        // CDP sessions go through `route_pages`, like dialogs: a long poll never holds the session.
        Command::CdpSessionSend {
            cdp_session_id,
            method,
            params,
        } => {
            let res = async {
                let page = cdp_session_page(state, &session_id).await?;
                page.cdp_session_send(&cdp_session_id, &method, params)
                    .await
                    .map(ResponsePayload::QueryResult)
                    .map_err(CodedAppError::from_engine)
            }
            .await;
            (res, None)
        }
        Command::CdpSessionPoll {
            cdp_session_id,
            after_seq,
            timeout_ms,
        } => {
            let res = async {
                let page = cdp_session_page(state, &session_id).await?;
                let (events, detached) = page
                    .cdp_session_poll(&cdp_session_id, after_seq, timeout_ms)
                    .await
                    .map_err(CodedAppError::from_engine)?;
                Ok(ResponsePayload::QueryResult(serde_json::json!({
                    "events": events,
                    "detached": detached,
                })))
            }
            .await;
            (res, None)
        }
        Command::CdpSessionDetach { cdp_session_id } => {
            let page_opt = { state.route_pages.read().await.get(&session_id).cloned() };
            let res = match page_opt {
                Some(page) => page
                    .cdp_session_detach(&cdp_session_id)
                    .await
                    .map(|()| ResponsePayload::Ack {
                        message: "CDP session detached".to_string(),
                    })
                    .map_err(CodedAppError::from_engine),
                // The page is gone, and its sessions with it.
                None => Ok(ResponsePayload::Ack {
                    message: "CDP session detached".to_string(),
                }),
            };
            (res, None)
        }
        Command::BrowserCdpSessionAttach { engine } => {
            let res = async {
                if engine != EngineKind::Chromium {
                    return Err(CodedAppError::simple(
                        ErrorCode::UnsupportedByEngine,
                        "CDP sessions are only available on Chromium",
                        false,
                    ));
                }
                let eng = state.ensure_engine_for(engine).await?;
                let id = eng
                    .browser_cdp_session_attach()
                    .await
                    .map_err(CodedAppError::from_engine)?;
                Ok(ResponsePayload::QueryResult(serde_json::json!({
                    "cdp_session_id": id,
                })))
            }
            .await;
            (res, None)
        }
        Command::BrowserCdpSessionSend {
            engine,
            cdp_session_id,
            method,
            params,
        } => {
            let res = async {
                if engine != EngineKind::Chromium {
                    return Err(CodedAppError::simple(
                        ErrorCode::UnsupportedByEngine,
                        "CDP sessions are only available on Chromium",
                        false,
                    ));
                }
                let eng = state.ensure_engine_for(engine).await?;
                eng.browser_cdp_session_send(&cdp_session_id, &method, params)
                    .await
                    .map(ResponsePayload::QueryResult)
                    .map_err(CodedAppError::from_engine)
            }
            .await;
            (res, None)
        }
        Command::BrowserCdpSessionPoll {
            engine,
            cdp_session_id,
            after_seq,
            timeout_ms,
        } => {
            let res = async {
                if engine != EngineKind::Chromium {
                    return Err(CodedAppError::simple(
                        ErrorCode::UnsupportedByEngine,
                        "CDP sessions are only available on Chromium",
                        false,
                    ));
                }
                let eng = state.ensure_engine_for(engine).await?;
                let (events, detached) = eng
                    .browser_cdp_session_poll(&cdp_session_id, after_seq, timeout_ms)
                    .await
                    .map_err(CodedAppError::from_engine)?;
                Ok(ResponsePayload::QueryResult(serde_json::json!({
                    "events": events,
                    "detached": detached,
                })))
            }
            .await;
            (res, None)
        }
        Command::BrowserCdpSessionDetach {
            engine,
            cdp_session_id,
        } => {
            let res = async {
                if engine != EngineKind::Chromium {
                    return Ok(ResponsePayload::Ack {
                        message: "Browser CDP session detached".to_string(),
                    });
                }
                let eng = state.ensure_engine_for(engine).await?;
                eng.browser_cdp_session_detach(&cdp_session_id)
                    .await
                    .map(|()| ResponsePayload::Ack {
                        message: "Browser CDP session detached".to_string(),
                    })
                    .map_err(CodedAppError::from_engine)
            }
            .await;
            (res, None)
        }
        Command::BrowserStartTracing {
            engine,
            screenshots,
            categories,
        } => {
            let res = async {
                if engine != EngineKind::Chromium {
                    return Err(CodedAppError::simple(
                        ErrorCode::UnsupportedByEngine,
                        "browser tracing (startTracing/stopTracing) is only available on Chromium",
                        false,
                    ));
                }
                let eng = state.ensure_engine_for(engine).await?;
                eng.browser_start_tracing(screenshots, categories)
                    .await
                    .map(|()| ResponsePayload::Ack {
                        message: "Browser tracing started".to_string(),
                    })
                    .map_err(CodedAppError::from_engine)
            }
            .await;
            (res, None)
        }
        Command::BrowserStopTracing { engine } => {
            let res = async {
                if engine != EngineKind::Chromium {
                    return Err(CodedAppError::simple(
                        ErrorCode::UnsupportedByEngine,
                        "browser tracing (startTracing/stopTracing) is only available on Chromium",
                        false,
                    ));
                }
                let eng = state.ensure_engine_for(engine).await?;
                let bytes = eng
                    .browser_stop_tracing()
                    .await
                    .map_err(CodedAppError::from_engine)?;
                use base64::Engine as _;
                let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                Ok(ResponsePayload::QueryResult(serde_json::json!({
                    "base64": b64,
                })))
            }
            .await;
            (res, None)
        }
        Command::ResolveDialog {
            dialog_id,
            accept,
            prompt_text,
        } => {
            let page_opt = { state.route_pages.read().await.get(&session_id).cloned() };
            let res = match page_opt {
                Some(page) => page
                    .resolve_dialog(&dialog_id, accept, prompt_text.as_deref())
                    .await
                    .map(|()| ResponsePayload::Ack {
                        message: "dialog resolved".to_string(),
                    })
                    .map_err(CodedAppError::from_engine),
                None => Ok(ResponsePayload::Ack {
                    message: "session already closed".to_string(),
                }),
            };
            (res, None)
        }
        Command::SetFileChooserInterception { enabled } => {
            let page_opt = { state.route_pages.read().await.get(&session_id).cloned() };
            let res = if let Some(page) = page_opt {
                page.set_file_chooser_interception(enabled)
                    .await
                    .map(|()| ResponsePayload::Ack {
                        message: format!("filechooser interception set to {enabled}"),
                    })
                    .map_err(CodedAppError::from_engine)
            } else {
                let arc = state.get_or_create_session(&session_id).await;
                let mut entry = arc.lock().await;
                async {
                    let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                    let live = entry.live.as_ref().unwrap();
                    live.page
                        .set_file_chooser_interception(enabled)
                        .await
                        .map(|()| ResponsePayload::Ack {
                            message: format!("filechooser interception set to {enabled}"),
                        })
                        .map_err(CodedAppError::from_engine)
                }
                .await
            };
            (res, None)
        }
        Command::PollFileChooser { timeout_ms } => {
            let page_opt = { state.route_pages.read().await.get(&session_id).cloned() };
            let res = match page_opt {
                Some(page) => page
                    .poll_file_chooser(timeout_ms)
                    .await
                    .map(|opt| {
                        ResponsePayload::QueryResult(
                            serde_json::to_value(opt).unwrap_or(serde_json::Value::Null),
                        )
                    })
                    .map_err(CodedAppError::from_engine),
                None => Ok(ResponsePayload::QueryResult(serde_json::Value::Null)),
            };
            (res, None)
        }
        Command::ResolveFileChooser {
            chooser_id,
            files,
            payloads,
        } => {
            let page_opt = { state.route_pages.read().await.get(&session_id).cloned() };
            let res = match page_opt {
                Some(page) => {
                    let paths = files.into_iter().map(std::path::PathBuf::from).collect();
                    page.resolve_file_chooser(&chooser_id, paths, payloads)
                        .await
                        .map(|()| ResponsePayload::Ack {
                            message: "filechooser resolved".to_string(),
                        })
                        .map_err(CodedAppError::from_engine)
                }
                None => Err(CodedAppError::simple(
                    ErrorCode::SessionNotFound,
                    "session already closed",
                    false,
                )),
            };
            (res, None)
        }
        Command::ExposeBinding { name } => {
            let page_opt = { state.route_pages.read().await.get(&session_id).cloned() };
            let res = if let Some(page) = page_opt {
                page.expose_binding(&name)
                    .await
                    .map(|()| ResponsePayload::Ack {
                        message: format!("binding '{name}' exposed"),
                    })
                    .map_err(CodedAppError::from_engine)
            } else {
                let arc = state.get_or_create_session(&session_id).await;
                let page_res = {
                    let mut entry = arc.lock().await;
                    state
                        .ensure_session_hot(&mut entry, None, None, None, false)
                        .await
                        .map(|_| Arc::clone(&entry.live.as_ref().unwrap().page))
                };
                match page_res {
                    Ok(page) => page
                        .expose_binding(&name)
                        .await
                        .map(|()| ResponsePayload::Ack {
                            message: format!("binding '{name}' exposed"),
                        })
                        .map_err(CodedAppError::from_engine),
                    Err(e) => Err(e),
                }
            };
            (res, None)
        }
        Command::PollExposedBinding { timeout_ms } => {
            let page_opt = { state.route_pages.read().await.get(&session_id).cloned() };
            let res = match page_opt {
                Some(page) => page
                    .poll_exposed_binding(timeout_ms)
                    .await
                    .map(|opt| {
                        ResponsePayload::QueryResult(
                            serde_json::to_value(opt).unwrap_or(serde_json::Value::Null),
                        )
                    })
                    .map_err(CodedAppError::from_engine),
                None => Ok(ResponsePayload::QueryResult(serde_json::Value::Null)),
            };
            (res, None)
        }
        Command::ResolveExposedBinding {
            call_id,
            result,
            has_result,
            error,
            error_stack,
        } => {
            let page_opt = { state.route_pages.read().await.get(&session_id).cloned() };
            let res = match page_opt {
                Some(page) => page
                    .resolve_exposed_binding(
                        &call_id,
                        result,
                        has_result,
                        error.as_deref(),
                        error_stack.as_deref(),
                    )
                    .await
                    .map(|()| ResponsePayload::Ack {
                        message: "binding resolved".to_string(),
                    })
                    .map_err(CodedAppError::from_engine),
                None => Ok(ResponsePayload::Ack {
                    message: "session already closed".to_string(),
                }),
            };
            (res, None)
        }
        Command::BringToFront => {
            let arc = state.get_or_create_session(&session_id).await;
            let res = async {
                let page = {
                    let mut entry = arc.lock().await;
                    let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                    Arc::clone(&entry.live.as_ref().unwrap().page)
                };
                page.bring_to_front()
                    .await
                    .map(|()| ResponsePayload::Ack {
                        message: "page brought to front".to_string(),
                    })
                    .map_err(CodedAppError::from_engine)
            }
            .await;
            (res, None)
        }
        Command::ListWorkers => {
            let page_opt = { state.route_pages.read().await.get(&session_id).cloned() };
            let res = match page_opt {
                Some(page) => page
                    .list_workers()
                    .await
                    .map(|workers| {
                        ResponsePayload::QueryResult(
                            serde_json::to_value(workers)
                                .unwrap_or_else(|_| serde_json::json!([])),
                        )
                    })
                    .map_err(CodedAppError::from_engine),
                None => Ok(ResponsePayload::QueryResult(serde_json::json!([]))),
            };
            (res, None)
        }
        Command::ListServiceWorkers => {
            let page_opt = { state.route_pages.read().await.get(&session_id).cloned() };
            let res = match page_opt {
                Some(page) => page
                    .list_service_workers()
                    .await
                    .map(|workers| {
                        ResponsePayload::QueryResult(
                            serde_json::to_value(workers)
                                .unwrap_or_else(|_| serde_json::json!([])),
                        )
                    })
                    .map_err(CodedAppError::from_engine),
                None => Ok(ResponsePayload::QueryResult(serde_json::json!([]))),
            };
            (res, None)
        }
        Command::EvalInWorker {
            worker_id,
            expression,
            await_promise,
        } => {
            let page_opt = { state.route_pages.read().await.get(&session_id).cloned() };
            let res = match page_opt {
                Some(page) => page
                    .eval_in_worker(&worker_id, &expression, await_promise)
                    .await
                    .map(ResponsePayload::EvalResult)
                    .map_err(CodedAppError::from_engine),
                None => Err(CodedAppError::simple(
                    ErrorCode::SessionNotFound,
                    "session is not hot for worker.evaluate()",
                    false,
                )),
            };
            (res, None)
        }
        Command::ListFrames => {
            let page_opt = { state.route_pages.read().await.get(&session_id).cloned() };
            let page_res = if let Some(page) = page_opt {
                Ok(page)
            } else {
                let arc = state.get_or_create_session(&session_id).await;
                let mut entry = arc.lock().await;
                state
                    .ensure_session_hot(&mut entry, None, None, None, false)
                    .await
                    .map(|_| Arc::clone(&entry.live.as_ref().unwrap().page))
            };
            let res = match page_res {
                Ok(page) => page
                    .list_frames()
                    .await
                    .map(|frames| {
                        ResponsePayload::QueryResult(
                            serde_json::to_value(frames)
                                .unwrap_or_else(|_| serde_json::json!([])),
                        )
                    })
                    .map_err(CodedAppError::from_engine),
                Err(e) => Err(e),
            };
            (res, None)
        }
        Command::GetFrameEvents { since_seq } => {
            let Some(fast) = state.get_fast_session(&session_id).await else {
                return (Ok(ResponsePayload::TelemetryList(Vec::new())), None);
            };
            let tel = fast.telemetry.lock().await;
            let list: Vec<_> = tel
                .events
                .iter()
                .filter(|ev| {
                    ev.seq > since_seq
                        && matches!(
                            ev.kind,
                            TelemetryEventKind::FrameAttached { .. }
                                | TelemetryEventKind::FrameNavigated { .. }
                                | TelemetryEventKind::FrameDetached { .. }
                        )
                })
                .cloned()
                .collect();
            (Ok(ResponsePayload::TelemetryList(list)), None)
        }
        Command::EvalInFrame {
            frame_id,
            expression,
            await_promise,
            timeout_ms,
        } => {
            let page_opt = { state.route_pages.read().await.get(&session_id).cloned() };
            let page_res = if let Some(page) = page_opt {
                Ok(page)
            } else {
                let arc = state.get_or_create_session(&session_id).await;
                let mut entry = arc.lock().await;
                state
                    .ensure_session_hot(&mut entry, None, None, None, false)
                    .await
                    .map(|_| Arc::clone(&entry.live.as_ref().unwrap().page))
            };
            let res = match page_res {
                Ok(page) => page
                    .eval_in_frame(&frame_id, &expression, await_promise, timeout_ms)
                    .await
                    .map(ResponsePayload::EvalResult)
                    .map_err(CodedAppError::from_engine),
                Err(e) => Err(e),
            };
            (res, None)
        }
        Command::NavigateFrame {
            frame_id,
            url,
            wait_until,
            timeout_ms,
        } => {
            let page_opt = { state.route_pages.read().await.get(&session_id).cloned() };
            let page_res = if let Some(page) = page_opt {
                Ok(page)
            } else {
                let arc = state.get_or_create_session(&session_id).await;
                let mut entry = arc.lock().await;
                state
                    .ensure_session_hot(&mut entry, None, None, None, false)
                    .await
                    .map(|_| Arc::clone(&entry.live.as_ref().unwrap().page))
            };
            let res = match page_res {
                Ok(page) => page
                    .navigate_frame(&frame_id, &url, wait_until.as_deref(), timeout_ms)
                    .await
                    .map(|final_url| {
                        ResponsePayload::QueryResult(serde_json::json!({ "url": final_url }))
                    })
                    .map_err(CodedAppError::from_engine),
                Err(e) => Err(e),
            };
            (res, None)
        }
        Command::WaitForFrameLoadState {
            frame_id,
            state: load_state,
            timeout_ms,
        } => {
            let page_opt = { state.route_pages.read().await.get(&session_id).cloned() };
            let page_res = if let Some(page) = page_opt {
                Ok(page)
            } else {
                let arc = state.get_or_create_session(&session_id).await;
                let mut entry = arc.lock().await;
                state
                    .ensure_session_hot(&mut entry, None, None, None, false)
                    .await
                    .map(|_| Arc::clone(&entry.live.as_ref().unwrap().page))
            };
            let res = match page_res {
                Ok(page) => page
                    .wait_for_frame_load_state(&frame_id, &load_state, timeout_ms)
                    .await
                    .map(|()| ResponsePayload::Ack {
                        message: "frame load state reached".to_string(),
                    })
                    .map_err(CodedAppError::from_engine),
                Err(e) => Err(e),
            };
            (res, None)
        }
        Command::ContextNewPage => {
            let arc = state.get_or_create_session(&session_id).await;
            let res = async {
                let (engine, vp, prof, ctx) = {
                    let mut entry = arc.lock().await;
                    let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                    let live = entry.live.as_ref().unwrap();
                    (
                        entry.engine_kind,
                        entry.viewport.clone(),
                        entry.auth_profile.clone(),
                        Arc::clone(&live.context),
                    )
                };
                let child_ctx = ctx
                    .new_page_context()
                    .await
                    .map_err(CodedAppError::from_engine)?;
                let child_sid = state
                    .install_child_context(&session_id, engine, vp.clone(), prof, child_ctx)
                    .await?;
                let video_path = {
                    let opt = { state.sessions.read().await.get(&child_sid).cloned() };
                    if let Some(child_arc) = opt {
                        let child_entry = child_arc.lock().await;
                        child_entry
                            .video_recorder
                            .as_ref()
                            .map(|r| r.output_path().to_string_lossy().to_string())
                    } else {
                        None
                    }
                };
                Ok(ResponsePayload::LeaseCreated {
                    session_id: child_sid,
                    viewport: Some(vp),
                    video_path,
                })
            }
            .await;
            (res, None)
        }
        Command::WaitForPopup { timeout_ms } => {
            let ctx_opt = { state.route_contexts.read().await.get(&session_id).cloned() };
            let meta_opt = {
                state
                    .fast_sessions
                    .read()
                    .await
                    .get(&session_id)
                    .and_then(|f| {
                        f.meta
                            .read()
                            .ok()
                            .map(|m| (m.engine, m.viewport.clone(), m.auth_profile.clone()))
                    })
            };
            let res = match ctx_opt {
                Some(ctx) => {
                    let (engine, vp, prof) = meta_opt.unwrap_or((
                        playright_protocol::EngineKind::Chromium,
                        playright_protocol::ViewportConfig::default(),
                        None,
                    ));
                    match ctx.claim_popup_context(timeout_ms).await {
                        Ok(Some(child_ctx)) => {
                            let child_sid = state
                                .install_child_context(&session_id, engine, vp.clone(), prof, child_ctx)
                                .await;
                            match child_sid {
                                Ok(sid) => {
                                    let video_path = {
                                        let opt = { state.sessions.read().await.get(&sid).cloned() };
                                        if let Some(child_arc) = opt {
                                            let child_entry = child_arc.lock().await;
                                            child_entry
                                                .video_recorder
                                                .as_ref()
                                                .map(|r| r.output_path().to_string_lossy().to_string())
                                        } else {
                                            None
                                        }
                                    };
                                    Ok(ResponsePayload::LeaseCreated {
                                        session_id: sid,
                                        viewport: Some(vp),
                                        video_path,
                                    })
                                }
                                Err(e) => Err(e),
                            }
                        }
                        Ok(None) => Ok(ResponsePayload::QueryResult(serde_json::Value::Null)),
                        Err(e) => Err(CodedAppError::from_engine(e)),
                    }
                }
                None => Err(CodedAppError::simple(
                    ErrorCode::SessionNotFound,
                    "parent session is not hot for waitForEvent('popup')",
                    false,
                )),
            };
            (res, None)
        }
        Command::ContextGetCookies { urls } => {
            let fast_ctx = { state.route_contexts.read().await.get(&session_id).cloned() };
            let res = if let Some(ctx) = fast_ctx {
                ctx.get_cookies()
                    .await
                    .map_err(CodedAppError::from_engine)
                    .map(|raw| {
                        let out: Vec<serde_json::Value> = raw
                            .into_iter()
                            .filter(|c| cookie_matches_urls(c, &urls))
                            .map(cookie_to_pw_json)
                            .collect();
                        ResponsePayload::QueryResult(serde_json::Value::Array(out))
                    })
            } else {
                let arc = state.get_or_create_session(&session_id).await;
                let mut entry = arc.lock().await;
                async {
                    let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                    let live = entry.live.as_ref().unwrap();
                    let raw = live
                        .context
                        .get_cookies()
                        .await
                        .map_err(CodedAppError::from_engine)?;
                    let out: Vec<serde_json::Value> = raw
                        .into_iter()
                        .filter(|c| cookie_matches_urls(c, &urls))
                        .map(cookie_to_pw_json)
                        .collect();
                    Ok(ResponsePayload::QueryResult(serde_json::Value::Array(out)))
                }
                .await
            };
            (res, None)
        }
        Command::ContextAddCookies { cookies } => {
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;
            let res = async {
                let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let records = parse_cookie_inputs(cookies).map_err(|e| *e)?;
                let live = entry.live.as_ref().unwrap();
                live.context
                    .set_cookies(records)
                    .await
                    .map_err(CodedAppError::from_engine)?;
                Ok(ResponsePayload::Ack {
                    message: "cookies added".to_string(),
                })
            }
            .await;
            (res, None)
        }
        Command::ContextClearCookies => {
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;
            let res = async {
                let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let live = entry.live.as_ref().unwrap();
                live.context
                    .clear_cookies()
                    .await
                    .map_err(CodedAppError::from_engine)?;
                Ok(ResponsePayload::Ack {
                    message: "cookies cleared".to_string(),
                })
            }
            .await;
            (res, None)
        }
        Command::ContextGrantPermissions { permissions, origin } => {
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;
            let res = async {
                if let Some(bad) = permissions.iter().find(|p| !is_known_permission(p)) {
                    return Err(CodedAppError::from_engine(EngineError::coded(
                        ErrorCode::InvalidRequest,
                        format!("Unknown permission: {bad}"),
                        false,
                    )));
                }
                // Same origin normalisation as Playwright: `new URL(origin).origin`.
                let origin = match origin.as_deref().filter(|o| !o.is_empty()) {
                    None => None,
                    Some(o) => Some(normalize_origin(o).ok_or_else(|| {
                        CodedAppError::from_engine(EngineError::coded(
                            ErrorCode::InvalidRequest,
                            format!("Invalid URL: {o}"),
                            false,
                        ))
                    })?),
                };
                let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let live = entry.live.as_ref().unwrap();
                live.context
                    .grant_permissions(&permissions, origin.as_deref())
                    .await
                    .map_err(CodedAppError::from_engine)?;
                Ok(ResponsePayload::Ack {
                    message: "permissions granted".to_string(),
                })
            }
            .await;
            (res, None)
        }
        Command::ContextClearPermissions => {
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;
            let res = async {
                let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let live = entry.live.as_ref().unwrap();
                live.context
                    .clear_permissions()
                    .await
                    .map_err(CodedAppError::from_engine)?;
                Ok(ResponsePayload::Ack {
                    message: "permissions cleared".to_string(),
                })
            }
            .await;
            (res, None)
        }
        Command::ContextSetOffline { offline } => {
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;
            let res = async {
                let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let live = entry.live.as_ref().unwrap();
                live.context
                    .set_offline(offline)
                    .await
                    .map_err(CodedAppError::from_engine)?;
                Ok(ResponsePayload::Ack {
                    message: if offline { "offline" } else { "online" }.to_string(),
                })
            }
            .await;
            (res, None)
        }
        Command::ContextSetGeolocation { geolocation } => {
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;
            let res = async {
                if let Some(ref geo) = geolocation {
                    validate_geolocation(geo)?;
                }
                let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let live = entry.live.as_ref().unwrap();
                live.context
                    .set_geolocation(geolocation)
                    .await
                    .map_err(CodedAppError::from_engine)?;
                Ok(ResponsePayload::Ack {
                    message: "geolocation updated".to_string(),
                })
            }
            .await;
            (res, None)
        }
        Command::ContextSetExtraHeaders { headers } => {
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;
            let res = async {
                let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let live = entry.live.as_ref().unwrap();
                live.context
                    .set_extra_headers(headers)
                    .await
                    .map_err(CodedAppError::from_engine)?;
                Ok(ResponsePayload::Ack {
                    message: "extra headers updated".to_string(),
                })
            }
            .await;
            (res, None)
        }
        Command::ContextAddInitScript { script, page_only } => {
            let arc = state.get_or_create_session(&session_id).await;
            let (root_sid, ctx, page) = {
                let mut entry = arc.lock().await;
                if let Err(e) = state
                    .ensure_session_hot(&mut entry, None, None, None, false)
                    .await
                {
                    return (Err(e), None);
                }
                let root = entry
                    .parent_session_id
                    .clone()
                    .unwrap_or_else(|| session_id.clone());
                let live = entry.live.as_ref().unwrap();
                (root, Arc::clone(&live.context), Arc::clone(&live.page))
            };
            let res = async {
                if page_only {
                    page.add_page_init_script(&script)
                        .await
                        .map_err(CodedAppError::from_engine)?;
                } else {
                    let target_ctx = if root_sid != session_id {
                        let root_arc_opt = state.sessions.read().await.get(&root_sid).cloned();
                        if let Some(root_arc) = root_arc_opt {
                            let root_entry = root_arc.lock().await;
                            root_entry
                                .live
                                .as_ref()
                                .map(|l| Arc::clone(&l.context))
                                .unwrap_or_else(|| Arc::clone(&ctx))
                        } else {
                            Arc::clone(&ctx)
                        }
                    } else {
                        Arc::clone(&ctx)
                    };
                    target_ctx
                        .add_init_script(&script)
                        .await
                        .map_err(CodedAppError::from_engine)?;
                }
                Ok(ResponsePayload::Ack {
                    message: "init script added".to_string(),
                })
            }
            .await;
            (res, None)
        }
        Command::ContextSeedStorageOrigins { origins } => {
            let arc = state.get_or_create_session(&session_id).await;
            let (root_sid, ctx) = {
                let mut entry = arc.lock().await;
                if let Err(e) = state
                    .ensure_session_hot(&mut entry, None, None, None, false)
                    .await
                {
                    return (Err(e), None);
                }
                let root = entry
                    .parent_session_id
                    .clone()
                    .unwrap_or_else(|| session_id.clone());
                let live = entry.live.as_ref().unwrap();
                (root, Arc::clone(&live.context))
            };
            let res = async {
                let target_ctx = if root_sid != session_id {
                    let root_arc_opt = state.sessions.read().await.get(&root_sid).cloned();
                    if let Some(root_arc) = root_arc_opt {
                        let root_entry = root_arc.lock().await;
                        root_entry
                            .live
                            .as_ref()
                            .map(|l| Arc::clone(&l.context))
                            .unwrap_or_else(|| Arc::clone(&ctx))
                    } else {
                        Arc::clone(&ctx)
                    }
                } else {
                    Arc::clone(&ctx)
                };
                let mut pairs: Vec<(String, Vec<(String, String)>)> = Vec::new();
                let mut idb_origins: Vec<(String, Vec<playright_protocol::IndexedDbDatabaseSpec>)> =
                    Vec::new();
                for o in origins {
                    if !o.indexed_db.is_empty() {
                        idb_origins.push((o.origin.clone(), o.indexed_db));
                    }
                    if !o.local_storage.is_empty() {
                        let kv = o
                            .local_storage
                            .into_iter()
                            .map(|e| (e.name, e.value))
                            .collect();
                        pairs.push((o.origin, kv));
                    }
                }
                if !idb_origins.is_empty() {
                    crate::session::seed_indexeddb_origins(target_ctx.as_ref(), &idb_origins)
                        .await?;
                }
                if !pairs.is_empty() {
                    target_ctx
                        .seed_storage_origins(pairs)
                        .await
                        .map_err(CodedAppError::from_engine)?;
                }
                Ok(ResponsePayload::Ack {
                    message: "storage origins seeded".to_string(),
                })
            }
            .await;
            (res, None)
        }
        Command::ContextStorageState { indexed_db } => {
            let arc = state.get_or_create_session(&session_id).await;
            let (root_sid, ctx, initial_page) = {
                let mut entry = arc.lock().await;
                if let Err(e) = state
                    .ensure_session_hot(&mut entry, None, None, None, false)
                    .await
                {
                    return (Err(e), None);
                }
                let root = entry
                    .parent_session_id
                    .clone()
                    .unwrap_or_else(|| session_id.clone());
                let live = entry.live.as_ref().unwrap();
                (root, Arc::clone(&live.context), Arc::clone(&live.page))
            };
            let res = async {
                let cookies = ctx
                    .get_cookies()
                    .await
                    .map_err(CodedAppError::from_engine)?;
                let mut context_sids = vec![root_sid.clone()];
                let root_arc_opt = state.sessions.read().await.get(&root_sid).cloned();
                if let Some(root_arc) = root_arc_opt {
                    let root_entry = root_arc.lock().await;
                    for child_sid in &root_entry.child_sessions {
                        if !context_sids.contains(child_sid) {
                            context_sids.push(child_sid.clone());
                        }
                    }
                }
                if !context_sids.contains(&session_id) {
                    context_sids.push(session_id.clone());
                }

                let mut origin_ls_map: std::collections::BTreeMap<
                    String,
                    std::collections::BTreeMap<String, String>,
                > = std::collections::BTreeMap::new();
                let mut origin_idb_map: std::collections::BTreeMap<
                    String,
                    std::collections::BTreeMap<String, serde_json::Value>,
                > = std::collections::BTreeMap::new();
                for sid in context_sids {
                    let page_opt = if sid == session_id {
                        Some(Arc::clone(&initial_page))
                    } else {
                        state.route_pages.read().await.get(&sid).cloned()
                    };
                    let Some(page) = page_opt else { continue };
                    if let Ok((origins_raw, _, _, _)) = page.capture_page_state().await {
                        for o in origins_raw {
                            if o.local_storage.is_empty() {
                                continue;
                            }
                            let slot = origin_ls_map.entry(o.origin).or_default();
                            for (k, v) in o.local_storage {
                                slot.insert(k, v);
                            }
                        }
                    }
                    if !indexed_db {
                        continue;
                    }
                    let Ok(val) = page
                        .eval_json(playright_engine::dom_js::CAPTURE_INDEXEDDB_JS, true)
                        .await
                    else {
                        continue;
                    };
                    let (Some(origin), Some(dbs)) = (
                        val.get("origin").and_then(|v| v.as_str()),
                        val.get("indexedDB").and_then(|v| v.as_array()),
                    ) else {
                        continue;
                    };
                    if dbs.is_empty() {
                        continue;
                    }
                    let slot = origin_idb_map.entry(origin.to_string()).or_default();
                    for db in dbs {
                        if let Some(name) = db.get("name").and_then(|v| v.as_str()) {
                            slot.insert(name.to_string(), db.clone());
                        }
                    }
                }

                let mut all_origins: std::collections::BTreeSet<String> =
                    std::collections::BTreeSet::new();
                all_origins.extend(origin_ls_map.keys().cloned());
                all_origins.extend(origin_idb_map.keys().cloned());

                let pw_cookies: Vec<serde_json::Value> =
                    cookies.into_iter().map(cookie_to_pw_json).collect();
                let pw_origins: Vec<serde_json::Value> = all_origins
                    .into_iter()
                    .filter_map(|origin| {
                        let ls_arr: Vec<serde_json::Value> = origin_ls_map
                            .remove(&origin)
                            .unwrap_or_default()
                            .into_iter()
                            .map(|(name, value)| serde_json::json!({ "name": name, "value": value }))
                            .collect();
                        let idb_arr: Vec<serde_json::Value> = origin_idb_map
                            .remove(&origin)
                            .unwrap_or_default()
                            .into_values()
                            .collect();
                        if ls_arr.is_empty() && idb_arr.is_empty() {
                            return None;
                        }
                        if indexed_db && !idb_arr.is_empty() {
                            Some(serde_json::json!({
                                "origin": origin,
                                "localStorage": ls_arr,
                                "indexedDB": idb_arr,
                            }))
                        } else {
                            Some(serde_json::json!({
                                "origin": origin,
                                "localStorage": ls_arr,
                            }))
                        }
                    })
                    .collect();
                Ok(ResponsePayload::QueryResult(serde_json::json!({
                    "cookies": pw_cookies,
                    "origins": pw_origins,
                })))
            }
            .await;
            (res, None)
        }
        Command::ExportTest {
            output_path,
            test_name,
            include_assertions,
        } => {
            let arc = state.get_or_create_session(&session_id).await;
            let entry = arc.lock().await;
            let final_heading = if include_assertions {
                if let Some(ref live) = entry.live {
                    live.page
                        .eval_json(
                            r#"(() => {
                              const els = Array.from(document.querySelectorAll('h1,h2,[role="heading"],[role="status"]'));
                              for (const el of els) {
                                const s = getComputedStyle(el);
                                const r = el.getBoundingClientRect();
                                if (s.display === 'none' || s.visibility === 'hidden' || r.width <= 0 || r.height <= 0) continue;
                                const t = (el.innerText || '').trim();
                                if (t) return t;
                              }
                              return null;
                            })()"#,
                            false,
                        )
                        .await
                        .ok()
                        .and_then(|v| v.as_str().map(ToString::to_string))
                } else {
                    None
                }
            } else {
                None
            };
            let name = test_name.unwrap_or_else(|| format!("{} flow", entry.session_id));
            let (code, step_count) = compile_exported_test(
                &name,
                entry.auth_profile.as_deref(),
                &entry.action_log,
                final_heading.as_deref(),
                include_assertions,
            );
            drop(entry);
            let res = if let Some(ref out_p) = output_path {
                let p = Path::new(out_p);
                if let Some(parent) = p.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                match std::fs::write(p, &code) {
                    Ok(()) => Ok(ResponsePayload::ExportedTest {
                        code,
                        output_path,
                        step_count,
                    }),
                    Err(e) => Err(CodedAppError::simple(
                        ErrorCode::InvalidRequest,
                        format!("failed to write exported test {out_p}: {e}"),
                        false,
                    )),
                }
            } else {
                Ok(ResponsePayload::ExportedTest {
                    code,
                    output_path: None,
                    step_count,
                })
            };
            (res, None)
        }
        Command::DiffEngines(opts) => {
            let res = state
                .run_diff_engines(&session_id, opts)
                .await
                .map(ResponsePayload::EngineDiff);
            (res, None)
        }
        Command::SetViewport { width, height } => {
            let arc = match state.get_or_create_session_checked(&session_id).await {
                Ok(a) => a,
                Err(e) => return (Err(e), None),
            };
            let mut entry = arc.lock().await;
            let res = async {
                let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                entry.viewport.width = width.max(1);
                entry.viewport.height = height.max(1);
                entry.sync_meta();
                let vp = entry.viewport.clone();
                let live = entry.live.as_ref().unwrap();
                live.page
                    .set_viewport(vp)
                    .await
                    .map_err(CodedAppError::from_engine)?;
                Ok(ResponsePayload::Ack {
                    message: "viewport updated".to_string(),
                })
            }
            .await;
            (res, None)
        }
        Command::MouseMove { x, y, steps } => {
            let arc = match state.get_or_create_session_checked(&session_id).await {
                Ok(a) => a,
                Err(e) => return (Err(e), None),
            };
            let mut entry = arc.lock().await;
            let res = async {
                let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let live = entry.live.as_ref().unwrap();
                live.page
                    .mouse_move_steps(x, y, steps.clamp(1, 1000))
                    .await
                    .map_err(CodedAppError::from_engine)?;
                Ok(ResponsePayload::Ack {
                    message: "mouse moved".to_string(),
                })
            }
            .await;
            drop(entry);
            let delta = drain_session_telemetry(state, &session_id).await;
            (res, delta)
        }
        Command::MouseDown { button, click_count } => {
            let arc = match state.get_or_create_session_checked(&session_id).await {
                Ok(a) => a,
                Err(e) => return (Err(e), None),
            };
            let mut entry = arc.lock().await;
            let res = async {
                let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let live = entry.live.as_ref().unwrap();
                live.page
                    .mouse_down(button, click_count.max(1))
                    .await
                    .map_err(CodedAppError::from_engine)?;
                Ok(ResponsePayload::Ack {
                    message: "mouse down".to_string(),
                })
            }
            .await;
            drop(entry);
            let delta = drain_session_telemetry(state, &session_id).await;
            (res, delta)
        }
        Command::MouseUp { button, click_count } => {
            let arc = match state.get_or_create_session_checked(&session_id).await {
                Ok(a) => a,
                Err(e) => return (Err(e), None),
            };
            let mut entry = arc.lock().await;
            let res = async {
                let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let live = entry.live.as_ref().unwrap();
                live.page
                    .mouse_up(button, click_count.max(1))
                    .await
                    .map_err(CodedAppError::from_engine)?;
                Ok(ResponsePayload::Ack {
                    message: "mouse up".to_string(),
                })
            }
            .await;
            drop(entry);
            let delta = drain_session_telemetry(state, &session_id).await;
            (res, delta)
        }
        Command::MouseWheel { delta_x, delta_y } => {
            let arc = match state.get_or_create_session_checked(&session_id).await {
                Ok(a) => a,
                Err(e) => return (Err(e), None),
            };
            let mut entry = arc.lock().await;
            let res = async {
                let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let live = entry.live.as_ref().unwrap();
                live.page
                    .mouse_wheel(delta_x, delta_y)
                    .await
                    .map_err(CodedAppError::from_engine)?;
                Ok(ResponsePayload::Ack {
                    message: "mouse wheel".to_string(),
                })
            }
            .await;
            drop(entry);
            let delta = drain_session_telemetry(state, &session_id).await;
            (res, delta)
        }
        Command::MouseClickAt {
            x,
            y,
            click_count,
            button,
        } => {
            let arc = match state.get_or_create_session_checked(&session_id).await {
                Ok(a) => a,
                Err(e) => return (Err(e), None),
            };
            let mut entry = arc.lock().await;
            let res = async {
                let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let live = entry.live.as_ref().unwrap();
                live.page
                    .mouse_click(x, y, button, click_count.max(1))
                    .await
                    .map_err(CodedAppError::from_engine)?;
                if let Ok(cur_url) = live.page.current_url().await {
                    entry.url = cur_url;
                    entry.sync_meta();
                }
                Ok(ResponsePayload::Ack {
                    message: entry.url.clone(),
                })
            }
            .await;
            drop(entry);
            let delta = drain_session_telemetry(state, &session_id).await;
            (res, delta)
        }
        Command::TouchscreenTap { x, y } => {
            let arc = match state.get_or_create_session_checked(&session_id).await {
                Ok(a) => a,
                Err(e) => return (Err(e), None),
            };
            let mut entry = arc.lock().await;
            let res = async {
                if !entry.has_touch {
                    return Err(CodedAppError::simple(
                        ErrorCode::InvalidRequest,
                        "The page does not support tap. Use hasTouch context option to enable touch support.",
                        false,
                    ));
                }
                let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let live = entry.live.as_ref().unwrap();
                live.page
                    .touchscreen_tap(x, y)
                    .await
                    .map_err(CodedAppError::from_engine)?;
                if let Ok(cur_url) = live.page.current_url().await {
                    entry.url = cur_url;
                    entry.sync_meta();
                }
                Ok(ResponsePayload::Ack {
                    message: entry.url.clone(),
                })
            }
            .await;
            drop(entry);
            let delta = drain_session_telemetry(state, &session_id).await;
            (res, delta)
        }
        Command::KeyboardType { text, delay_ms } => {
            let arc = match state.get_or_create_session_checked(&session_id).await {
                Ok(a) => a,
                Err(e) => return (Err(e), None),
            };
            let mut entry = arc.lock().await;
            let res = async {
                let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let live = entry.live.as_ref().unwrap();
                let secret_before = if entry.flight_recorder.is_active() {
                    focused_field_is_secret(live.page.as_ref()).await
                } else {
                    false
                };
                live.page
                    .type_text(&text, delay_ms)
                    .await
                    .map_err(CodedAppError::from_engine)?;
                if entry.flight_recorder.is_active()
                    && (secret_before || focused_field_is_secret(live.page.as_ref()).await)
                {
                    entry.flight_recorder.mark_current_action_secret();
                }
                if let Ok(cur_url) = live.page.current_url().await {
                    entry.url = cur_url;
                    entry.sync_meta();
                }
                Ok(ResponsePayload::Ack {
                    message: entry.url.clone(),
                })
            }
            .await;
            drop(entry);
            let delta = drain_session_telemetry(state, &session_id).await;
            (res, delta)
        }
        Command::KeyboardDown { key } => {
            let arc = match state.get_or_create_session_checked(&session_id).await {
                Ok(a) => a,
                Err(e) => return (Err(e), None),
            };
            let mut entry = arc.lock().await;
            let res = async {
                let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let live = entry.live.as_ref().unwrap();
                live.page
                    .key_down(&key)
                    .await
                    .map_err(CodedAppError::from_engine)?;
                Ok(ResponsePayload::Ack {
                    message: "ok".to_string(),
                })
            }
            .await;
            drop(entry);
            let delta = drain_session_telemetry(state, &session_id).await;
            (res, delta)
        }
        Command::KeyboardUp { key } => {
            let arc = match state.get_or_create_session_checked(&session_id).await {
                Ok(a) => a,
                Err(e) => return (Err(e), None),
            };
            let mut entry = arc.lock().await;
            let res = async {
                let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let live = entry.live.as_ref().unwrap();
                live.page
                    .key_up(&key)
                    .await
                    .map_err(CodedAppError::from_engine)?;
                Ok(ResponsePayload::Ack {
                    message: "ok".to_string(),
                })
            }
            .await;
            drop(entry);
            let delta = drain_session_telemetry(state, &session_id).await;
            (res, delta)
        }
        Command::KeyboardInsertText { text } => {
            let arc = match state.get_or_create_session_checked(&session_id).await {
                Ok(a) => a,
                Err(e) => return (Err(e), None),
            };
            let mut entry = arc.lock().await;
            let res = async {
                let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let live = entry.live.as_ref().unwrap();
                let secret_before = if entry.flight_recorder.is_active() {
                    focused_field_is_secret(live.page.as_ref()).await
                } else {
                    false
                };
                live.page
                    .insert_text(&text)
                    .await
                    .map_err(CodedAppError::from_engine)?;
                if entry.flight_recorder.is_active()
                    && (secret_before || focused_field_is_secret(live.page.as_ref()).await)
                {
                    entry.flight_recorder.mark_current_action_secret();
                }
                Ok(ResponsePayload::Ack {
                    message: "ok".to_string(),
                })
            }
            .await;
            drop(entry);
            let delta = drain_session_telemetry(state, &session_id).await;
            (res, delta)
        }
        Command::SetEngine { engine } => {
            let arc = match state.get_or_create_session_checked(&session_id).await {
                Ok(a) => a,
                Err(e) => return (Err(e), None),
            };
            let mut entry = arc.lock().await;
            if entry.engine_kind != engine {
                if entry.live.is_some() {
                    state.dehydrate_entry(&mut entry).await;
                }
                entry.engine_kind = engine;
                entry.sync_meta();
            }
            (
                Ok(ResponsePayload::Ack {
                    message: format!("session engine set to {engine}"),
                }),
                None,
            )
        }
        Command::EvalHandle {
            expression,
            args,
            return_by_value,
            await_promise,
            frame_id,
            timeout_ms,
        } => {
            let page_opt = { state.route_pages.read().await.get(&session_id).cloned() };
            let page_res = if let Some(page) = page_opt {
                Ok(page)
            } else {
                match state.get_or_create_session_checked(&session_id).await {
                    Ok(arc) => {
                        let mut entry = arc.lock().await;
                        state
                            .ensure_session_hot(&mut entry, None, None, None, false)
                            .await
                            .map(|_| Arc::clone(&entry.live.as_ref().unwrap().page))
                    }
                    Err(e) => Err(e),
                }
            };
            let res = match page_res {
                Ok(page) => page
                    .eval_handle(
                        &expression,
                        &args,
                        return_by_value,
                        await_promise,
                        frame_id.as_deref(),
                        timeout_ms,
                    )
                    .await
                    .map(ResponsePayload::EvalResult)
                    .map_err(CodedAppError::from_engine),
                Err(e) => Err(e),
            };
            let delta = drain_session_telemetry(state, &session_id).await;
            (res, delta)
        }
        Command::CallOnHandle {
            handle_id,
            function_declaration,
            args,
            return_by_value,
            await_promise,
            timeout_ms,
        } => {
            let page_opt = { state.route_pages.read().await.get(&session_id).cloned() };
            let page_res = if let Some(page) = page_opt {
                Ok(page)
            } else {
                match state.get_or_create_session_checked(&session_id).await {
                    Ok(arc) => {
                        let mut entry = arc.lock().await;
                        state
                            .ensure_session_hot(&mut entry, None, None, None, false)
                            .await
                            .map(|_| Arc::clone(&entry.live.as_ref().unwrap().page))
                    }
                    Err(e) => Err(e),
                }
            };
            let res = match page_res {
                Ok(page) => page
                    .call_on_handle(
                        &handle_id,
                        &function_declaration,
                        &args,
                        return_by_value,
                        await_promise,
                        timeout_ms,
                    )
                    .await
                    .map(ResponsePayload::EvalResult)
                    .map_err(CodedAppError::from_engine),
                Err(e) => Err(e),
            };
            let delta = drain_session_telemetry(state, &session_id).await;
            (res, delta)
        }
        Command::GetHandleProperties { handle_id } => {
            let page_opt = { state.route_pages.read().await.get(&session_id).cloned() };
            let page_res = if let Some(page) = page_opt {
                Ok(page)
            } else {
                match state.get_or_create_session_checked(&session_id).await {
                    Ok(arc) => {
                        let mut entry = arc.lock().await;
                        state
                            .ensure_session_hot(&mut entry, None, None, None, false)
                            .await
                            .map(|_| Arc::clone(&entry.live.as_ref().unwrap().page))
                    }
                    Err(e) => Err(e),
                }
            };
            let res = match page_res {
                Ok(page) => page
                    .get_handle_properties(&handle_id)
                    .await
                    .map_err(CodedAppError::from_engine)
                    .and_then(|props| {
                        serde_json::to_value(props)
                            .map(ResponsePayload::EvalResult)
                            .map_err(|e| {
                                CodedAppError::simple(
                                    ErrorCode::ScriptEvaluationError,
                                    format!("failed to serialize handle properties: {e}"),
                                    false,
                                )
                            })
                    }),
                Err(e) => Err(e),
            };
            (res, None)
        }
        Command::ReleaseHandle { handle_id } => {
            let page_opt = { state.route_pages.read().await.get(&session_id).cloned() };
            let page_opt = if let Some(page) = page_opt {
                Some(page)
            } else {
                match state.get_or_create_session_checked(&session_id).await {
                    Ok(arc) => {
                        let entry = arc.lock().await;
                        entry.live.as_ref().map(|l| Arc::clone(&l.page))
                    }
                    Err(e) => return (Err(e), None),
                }
            };
            let res = match page_opt {
                Some(page) => page
                    .release_handle(&handle_id)
                    .await
                    .map(|_| ResponsePayload::Ack {
                        message: "released".to_string(),
                    })
                    .map_err(CodedAppError::from_engine),
                None => Ok(ResponsePayload::Ack {
                    message: "released".to_string(),
                }),
            };
            (res, None)
        }
        Command::QueryHandle {
            selector,
            parent_handle_id,
            frame_id,
            locator,
        } => {
            let page_opt = { state.route_pages.read().await.get(&session_id).cloned() };
            let page_res = if let Some(page) = page_opt {
                Ok(page)
            } else {
                match state.get_or_create_session_checked(&session_id).await {
                    Ok(arc) => {
                        let mut entry = arc.lock().await;
                        state
                            .ensure_session_hot(&mut entry, None, None, None, false)
                            .await
                            .map(|_| Arc::clone(&entry.live.as_ref().unwrap().page))
                    }
                    Err(e) => Err(e),
                }
            };
            let res = match page_res {
                Ok(page) => page
                    .query_handle(
                        &selector,
                        parent_handle_id.as_deref(),
                        frame_id.as_deref(),
                        locator.as_ref(),
                    )
                    .await
                    .map_err(CodedAppError::from_engine)
                    .and_then(|opt| {
                        serde_json::to_value(opt)
                            .map(ResponsePayload::EvalResult)
                            .map_err(|e| {
                                CodedAppError::simple(
                                    ErrorCode::ScriptEvaluationError,
                                    format!("failed to serialize handle descriptor: {e}"),
                                    false,
                                )
                            })
                    }),
                Err(e) => Err(e),
            };
            (res, None)
        }
        Command::QueryHandles {
            selector,
            parent_handle_id,
            frame_id,
            locator,
        } => {
            let page_opt = { state.route_pages.read().await.get(&session_id).cloned() };
            let page_res = if let Some(page) = page_opt {
                Ok(page)
            } else {
                match state.get_or_create_session_checked(&session_id).await {
                    Ok(arc) => {
                        let mut entry = arc.lock().await;
                        state
                            .ensure_session_hot(&mut entry, None, None, None, false)
                            .await
                            .map(|_| Arc::clone(&entry.live.as_ref().unwrap().page))
                    }
                    Err(e) => Err(e),
                }
            };
            let res = match page_res {
                Ok(page) => page
                    .query_handles(
                        &selector,
                        parent_handle_id.as_deref(),
                        frame_id.as_deref(),
                        locator.as_ref(),
                    )
                    .await
                    .map_err(CodedAppError::from_engine)
                    .and_then(|list| {
                        serde_json::to_value(list)
                            .map(ResponsePayload::EvalResult)
                            .map_err(|e| {
                                CodedAppError::simple(
                                    ErrorCode::ScriptEvaluationError,
                                    format!("failed to serialize handle descriptors: {e}"),
                                    false,
                                )
                            })
                    }),
                Err(e) => Err(e),
            };
            (res, None)
        }
        Command::ExportFlightRecord(opts) => {
            let arc_opt = { state.sessions.read().await.get(&session_id).cloned() };
            let Some(arc) = arc_opt else {
                return (
                    Err(CodedAppError::simple(
                        ErrorCode::SessionNotFound,
                        format!("session '{session_id}' not found"),
                        false,
                    )),
                    None,
                );
            };
            let (handle, page_url, page_title, screenshot_path) = {
                let mut entry = arc.lock().await;
                if opts.capture_final_state && entry.live.is_some() {
                    crate::flight_recorder::capture_live_failure_context(&mut entry, true).await;
                }
                (
                    entry.flight_recorder.clone(),
                    entry.url.clone(),
                    entry.title.clone(),
                    entry.last_frame_path.clone(),
                )
            };
            let paths_clone = state.paths.clone();
            let res = tokio::task::spawn_blocking(move || {
                crate::flight_recorder::materialize_flight_record(
                    &paths_clone,
                    &handle,
                    &page_url,
                    &page_title,
                    screenshot_path.as_deref(),
                    &opts,
                    "trace.zip",
                )
            })
            .await
            .map_err(|e| {
                CodedAppError::simple(
                    ErrorCode::EngineUnavailable,
                    format!("flight record export task failed: {e}"),
                    false,
                )
            })
            .and_then(|r| r)
            .and_then(|exported| {
                serde_json::to_value(exported)
                    .map(ResponsePayload::QueryResult)
                    .map_err(|e| {
                        CodedAppError::simple(
                            ErrorCode::InvalidRequest,
                            format!("failed to serialize flight record export: {e}"),
                            false,
                        )
                    })
            });
            (res, None)
        }
    }
}

fn build_cached_capsule(
    entry: &crate::session::SessionEntry,
    elapsed_ms: u64,
) -> ContextCapsule {
    let state_opt: Option<HibernatedTabState> =
        if entry.state == TabLifecycleState::Cold && entry.hibernated_file.exists() {
            std::fs::read(&entry.hibernated_file)
                .ok()
                .and_then(|b| rmp_serde::from_slice(&b).ok())
        } else {
            None
        };

    let (url, title, frame_path, dirty_warn) = if let Some(st) = state_opt {
        (
            st.url,
            st.title,
            st.last_som_screenshot_path.or_else(|| entry.last_frame_path.clone()),
            st.dirty_live_state_warning,
        )
    } else {
        (
            entry.url.clone(),
            entry.title.clone(),
            entry.last_frame_path.clone(),
            entry.dirty_live_state_warning,
        )
    };

    let refs = entry
        .last_elements
        .iter()
        .enumerate()
        .map(|(idx, item)| ElementRefSummary {
            ref_id: (idx + 1) as u32,
            role: item.role.clone(),
            name: item.name.clone(),
            value: item.value.clone(),
            placeholder: item.placeholder.clone(),
            test_id: crate::session::extract_test_id_from_css(&item.fallback_css),
            disabled: item.disabled,
            checked: item.checked,
            x: item.x,
            y: item.y,
            width: item.width,
            height: item.height,
        })
        .collect();

    ContextCapsule {
        session_id: entry.session_id.clone(),
        engine: entry.engine_kind,
        state: entry.state,
        elapsed_ms,
        rehydrated: false,
        dirty_live_state_warning: dirty_warn,
        settled: true,
        settle_warning: None,
        url,
        title,
        http_status: None,
        frame_path,
        raw_frame_path: entry
            .last_raw_frame_path
            .clone()
            .filter(|p| std::path::Path::new(p).exists()),
        frame_width: entry.last_frame_w,
        frame_height: entry.last_frame_h,
        frame_bytes: entry.last_frame_bytes,
        viewport_width: Some(entry.viewport.width),
        viewport_height: Some(entry.viewport.height),
        refs,
        batch_steps_completed: None,
    }
}

#[allow(dead_code)]
fn _unused_engine_err_marker(_: EngineError) {}

fn split_url_scheme_host_path(raw: &str) -> Option<(String, String, String)> {
    let (scheme, rest) = raw.split_once("://")?;
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let raw_authority = &rest[..auth_end];
    let authority = raw_authority
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(raw_authority);
    let path_and_query = &rest[auth_end..];
    let path_raw = if path_and_query.starts_with('/') {
        path_and_query
    } else {
        "/"
    };
    let host_no_port = if authority.starts_with('[') {
        authority
            .split_once(']')
            .map(|(h, _)| format!("{h}]"))
            .unwrap_or_else(|| authority.to_string())
    } else {
        authority
            .split_once(':')
            .map(|(h, _)| h)
            .unwrap_or(authority)
            .to_string()
    };
    let clean_path = path_raw.split(['?', '#']).next().unwrap_or("/");
    let clean_path = if clean_path.is_empty() { "/" } else { clean_path };
    Some((
        scheme.to_ascii_lowercase(),
        host_no_port.to_ascii_lowercase(),
        clean_path.to_string(),
    ))
}

fn default_cookie_path_from_uri(req_path: &str) -> String {
    if req_path.is_empty() || !req_path.starts_with('/') || req_path == "/" {
        return "/".to_string();
    }
    match req_path.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(idx) => req_path[..idx].to_string(),
    }
}

fn cookie_matches_urls(c: &CookieRecord, urls: &[String]) -> bool {
    if urls.is_empty() {
        return true;
    }
    let ck_domain = c.domain.trim_start_matches('.').to_ascii_lowercase();
    let ck_path = if c.path.is_empty() { "/" } else { c.path.as_str() };
    urls.iter().any(|u| {
        let Some((scheme, host, req_path)) = split_url_scheme_host_path(u) else {
            return false;
        };
        if c.secure && scheme != "https" && scheme != "wss" {
            return false;
        }
        let domain_ok = host == ck_domain
            || (c.domain.starts_with('.') && host.ends_with(&format!(".{ck_domain}")));
        let path_ok = req_path == ck_path
            || (req_path.starts_with(ck_path)
                && (ck_path.ends_with('/')
                    || req_path.as_bytes().get(ck_path.len()) == Some(&b'/')));
        domain_ok && path_ok
    })
}

fn cookie_to_pw_json(c: CookieRecord) -> serde_json::Value {
    let mut obj = serde_json::json!({
        "name": c.name,
        "value": c.value,
        "domain": c.domain,
        "path": c.path,
        "expires": c.expires.unwrap_or(-1.0),
        "httpOnly": c.http_only,
        "secure": c.secure,
    });
    if let Some(ss) = c.same_site {
        obj["sameSite"] = serde_json::Value::String(ss);
    }
    obj
}

fn parse_cookie_inputs(
    inputs: Vec<CookieInputSpec>,
) -> Result<Vec<CookieRecord>, Box<CodedAppError>> {
    let mut out = Vec::with_capacity(inputs.len());
    for spec in inputs {
        let has_url = spec.url.as_ref().is_some_and(|u| !u.is_empty());
        let has_domain = spec.domain.as_ref().is_some_and(|d| !d.is_empty());
        if has_url && (has_domain || spec.path.is_some()) {
            return Err(Box::new(CodedAppError::simple(
                ErrorCode::InvalidRequest,
                format!(
                    "cookie '{}' cannot specify both 'url' and 'domain'/'path'",
                    spec.name
                ),
                false,
            )));
        }
        let (url, domain, path, default_secure) = match (&spec.domain, &spec.url) {
            (Some(d), _) if !d.is_empty() => (
                None,
                d.clone(),
                spec.path.clone().unwrap_or_else(|| "/".to_string()),
                false,
            ),
            (_, Some(u)) if !u.is_empty() => {
                let Some((scheme, host, uri_path)) = split_url_scheme_host_path(u) else {
                    return Err(Box::new(CodedAppError::simple(
                        ErrorCode::InvalidRequest,
                        format!("invalid cookie url '{u}'"),
                        false,
                    )));
                };
                (
                    Some(u.clone()),
                    host,
                    default_cookie_path_from_uri(&uri_path),
                    scheme == "https",
                )
            }
            _ => {
                return Err(Box::new(CodedAppError::simple(
                    ErrorCode::InvalidRequest,
                    format!("cookie '{}' requires either 'domain' or 'url'", spec.name),
                    false,
                )));
            }
        };
        out.push(CookieRecord {
            name: spec.name,
            value: spec.value,
            url,
            domain,
            path,
            expires: spec.expires.filter(|e| *e >= 0.0),
            http_only: spec.http_only.unwrap_or(false),
            secure: spec.secure.unwrap_or(default_secure),
            same_site: spec.same_site,
        });
    }
    Ok(out)
}

/// Sets the main document's HTTP status on a capsule. Only HTTP documents have one (`data:`,
/// `about:` and `file:` do not).
async fn attach_http_status(capsule: &mut playright_protocol::ContextCapsule, entry: &SessionEntry) {
    if !(capsule.url.starts_with("http://") || capsule.url.starts_with("https://")) {
        return;
    }
    if let Some(live) = entry.live.as_ref() {
        capsule.http_status = live.page.document_http_status().await;
    }
}

/// Permission names Playwright 1.65 accepts in `context.grantPermissions`.
const KNOWN_PERMISSIONS: &[&str] = &[
    "geolocation",
    "midi",
    "midi-sysex",
    "notifications",
    "camera",
    "microphone",
    "background-sync",
    "ambient-light-sensor",
    "accelerometer",
    "gyroscope",
    "magnetometer",
    "clipboard-read",
    "clipboard-write",
    "payment-handler",
    "storage-access",
    "local-fonts",
    "local-network-access",
    "screen-wake-lock",
];

fn is_known_permission(name: &str) -> bool {
    KNOWN_PERMISSIONS.contains(&name)
}

/// `new URL(origin).origin` for an http(s) origin or URL: `scheme://host[:port]`, default port dropped.
fn validate_geolocation(geo: &playright_protocol::GeolocationSpec) -> Result<(), CodedAppError> {
    if !geo.latitude.is_finite() || !(-90.0..=90.0).contains(&geo.latitude) {
        return Err(CodedAppError::from_engine(EngineError::coded(
            ErrorCode::InvalidRequest,
            format!(
                "geolocation.latitude: expected a number between -90 and 90, got {}",
                geo.latitude
            ),
            false,
        )));
    }
    if !geo.longitude.is_finite() || !(-180.0..=180.0).contains(&geo.longitude) {
        return Err(CodedAppError::from_engine(EngineError::coded(
            ErrorCode::InvalidRequest,
            format!(
                "geolocation.longitude: expected a number between -180 and 180, got {}",
                geo.longitude
            ),
            false,
        )));
    }
    if let Some(acc) = geo.accuracy {
        if !acc.is_finite() || acc < 0.0 {
            return Err(CodedAppError::from_engine(EngineError::coded(
                ErrorCode::InvalidRequest,
                format!("geolocation.accuracy: expected a non-negative number, got {acc}"),
                false,
            )));
        }
    }
    Ok(())
}

fn validate_http_credentials(
    creds: &mut playright_protocol::HttpCredentialsSpec,
) -> Result<(), CodedAppError> {
    if let Some(ref send) = creds.send {
        if send != "unauthorized" && send != "always" {
            return Err(CodedAppError::from_engine(EngineError::coded(
                ErrorCode::InvalidRequest,
                format!(
                    "httpCredentials.send: expected \"unauthorized\" or \"always\", got \"{send}\""
                ),
                false,
            )));
        }
    }
    if let Some(origin) = creds.origin.as_deref() {
        if origin.trim().is_empty() {
            creds.origin = None;
        } else {
            let normalized = normalize_origin(origin).ok_or_else(|| {
                CodedAppError::from_engine(EngineError::coded(
                    ErrorCode::InvalidRequest,
                    format!("httpCredentials.origin: invalid URL \"{origin}\""),
                    false,
                ))
            })?;
            creds.origin = Some(normalized);
        }
    }
    Ok(())
}

fn normalize_origin(raw: &str) -> Option<String> {
    let (scheme, rest) = raw.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority.rsplit('@').next()?.to_ascii_lowercase();
    if authority.is_empty() {
        return None;
    }
    let default_port = if scheme == "https" { ":443" } else { ":80" };
    let authority = authority.strip_suffix(default_port).unwrap_or(&authority);
    Some(format!("{scheme}://{authority}"))
}

/// Puts the modifier keys back as they were when dropped before it was disarmed (the action
/// future was cancelled): Playwright restores them after the action too.
struct ModifierRestore {
    page: std::sync::Arc<dyn playright_engine::EnginePage>,
    previous: Vec<String>,
    armed: bool,
}

impl Drop for ModifierRestore {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let page = self.page.clone();
        let previous = std::mem::take(&mut self.previous);
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                let _ = page.set_modifiers(&previous).await;
            });
        }
    }
}

/// Run `action` with `modifiers` held (keydown before; afterwards the previously held set is
/// restored, also on failure or cancellation), as Playwright's `ensureModifiers` does.
/// `ControlOrMeta` is resolved by the engine.
async fn with_modifiers<T>(
    page: &std::sync::Arc<dyn playright_engine::EnginePage>,
    modifiers: &[String],
    action: impl std::future::Future<Output = Result<T, EngineError>>,
) -> Result<T, EngineError> {
    if modifiers.is_empty() {
        return action.await;
    }
    // Unknown names fail before any key is pressed.
    playright_engine::resolve_modifiers(modifiers)?;
    let previous = page.held_modifiers().await;
    let mut restore = ModifierRestore { page: page.clone(), previous: previous.clone(), armed: true };
    // A partial press must not stay held: on error the guard puts the previous set back.
    page.set_modifiers(modifiers).await?;
    let result = action.await;
    restore.armed = false;
    let release = page.set_modifiers(&previous).await;
    let value = result?;
    release?;
    Ok(value)
}
