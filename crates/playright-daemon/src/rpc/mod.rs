mod action_cmds;
mod helpers;
mod locator_cmds;
mod media_cmds;
mod network_cmds;
mod session_cmds;

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

use playright_protocol::framing::{
    decode_frame_slice, read_handshake, write_frame_with_buf, FrameReader, WireFormat,
};
use playright_protocol::{
    Command, ErrorCode, ResponsePayload, ResponseStatus, RpcRequest, RpcResponse,
    TabLifecycleState, TelemetryDelta, PROTOCOL_VERSION,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpStream, UnixStream};
use tracing::{debug, warn};

use crate::auth::{list_profiles, remove_profile};
use crate::session::{CodedAppError, DaemonState};

use self::helpers::{count_recorded_telemetry, session_page_url, TelemetryStream};

pub(super) type DispatchResult = (Result<ResponsePayload, CodedAppError>, Option<TelemetryDelta>);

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

    Box::pin(handle_rpc_loop(reader, writer, state, peer_pid, fmt, false)).await;
}

pub async fn handle_tcp_connection(
    stream: TcpStream,
    state: Arc<DaemonState>,
    expected_token: Arc<String>,
    readonly_lifecycle: bool,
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

    Box::pin(handle_rpc_loop(
        reader,
        writer,
        state,
        None,
        fmt,
        readonly_lifecycle,
    ))
    .await;
}

async fn handle_rpc_loop<R, W>(
    mut reader: R,
    mut writer: W,
    state: Arc<DaemonState>,
    peer_pid: Option<u32>,
    fmt: WireFormat,
    readonly_lifecycle: bool,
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
        if readonly_lifecycle {
            let blocked_msg: Option<String> = match &req.command {
                Command::Shutdown => Some(
                    "shutdown is disabled over remote TCP connections (PLAYRIGHT_TCP_READONLY_LIFECYCLE=1)"
                        .to_string(),
                ),
                Command::DiscoverCdpContexts => Some(
                    "discover_cdp_contexts is disabled over remote TCP connections (PLAYRIGHT_TCP_READONLY_LIFECYCLE=1)"
                        .to_string(),
                ),
                Command::BrowserCdpSessionSend { method, .. }
                | Command::CdpSessionSend { method, .. }
                    if matches!(
                        method.as_str(),
                        "Browser.close" | "Browser.crash" | "Browser.crashGpuProcess"
                    ) =>
                {
                    Some(format!(
                        "CDP method '{method}' is disabled over remote TCP connections (PLAYRIGHT_TCP_READONLY_LIFECYCLE=1)"
                    ))
                }
                _ => None,
            };
            if let Some(msg) = blocked_msg {
                send_rpc_decode_error(
                    &mut writer,
                    fmt,
                    &mut write_buf,
                    req_id,
                    session_id,
                    ErrorCode::InvalidRequest,
                    msg,
                )
                .await;
                continue;
            }
        }
        let is_lease = matches!(req.command, Command::LeaseTestContext(_));
        let target_for_access = match &req.command {
            Command::Ping
            | Command::Status
            | Command::Shutdown
            | Command::ListSessions
            | Command::CloseSession { all: true, .. }
            | Command::AuthList
            | Command::AuthRemove { .. }
            | Command::LeaseTestContext(_)
            | Command::DiscoverCdpContexts => None,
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
) -> DispatchResult {
    let session_id = req.session_id;
    let client_pid = req.client_pid;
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
            | Command::DiscoverCdpContexts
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
        Command::DiscoverCdpContexts => {
            let res = state
                .discover_cdp_contexts(client_pid, peer_pid)
                .await
                .map(ResponsePayload::QueryResult);
            (res, None)
        }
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
        // Hot-path RPCs kept unboxed to avoid per-call allocation while keeping future small.
        Command::Eval(opts) => session_cmds::handle_eval(state, session_id, opts).await,
        Command::Click(opts) => action_cmds::handle_click(state, session_id, opts, started).await,
        Command::Fill(opts) => action_cmds::handle_fill(state, session_id, opts, started).await,
        cmd @ Command::LocatorQuery { .. } => {
            locator_cmds::handle_locator_query(state, session_id, cmd).await
        }
        Command::LeaseTestContext(opts) => {
            session_cmds::handle_lease_test_context(state, *opts, client_pid, peer_pid).await
        }
        cmd @ Command::ReleaseTestContext { .. } => {
            session_cmds::handle_release_test_context(state, session_id, cmd, visited_routes_out)
                .await
        }
        // Cold / heavy RPC groups are `Box::pin(...)`d so hot-path futures stay compact.
        cmd @ (Command::EmulateMedia { .. }
            | Command::PagePdf(_)
            | Command::StopVideo
            | Command::MatchScreenshot { .. }
            | Command::ExportTest { .. }
            | Command::DiffEngines(_)
            | Command::ExportFlightRecord(_)) => {
            Box::pin(media_cmds::dispatch(state, session_id, cmd)).await
        }
        cmd @ (Command::LocatorAction { .. }
            | Command::AssertLocator { .. }
            | Command::AssertPage { .. }
            | Command::EvalHandle { .. }
            | Command::CallOnHandle { .. }
            | Command::GetHandleProperties { .. }
            | Command::ReleaseHandle { .. }
            | Command::QueryHandle { .. }
            | Command::QueryHandles { .. }) => {
            Box::pin(locator_cmds::dispatch_other(state, session_id, cmd)).await
        }
        cmd @ (Command::Type(_)
            | Command::Press(_)
            | Command::Select(_)
            | Command::Check(_)
            | Command::Hover(_)
            | Command::Scroll(_)
            | Command::Upload(_)
            | Command::Wait(_)
            | Command::BatchDo { .. }
            | Command::MouseMove { .. }
            | Command::MouseDown { .. }
            | Command::MouseUp { .. }
            | Command::MouseWheel { .. }
            | Command::MouseClickAt { .. }
            | Command::TouchscreenTap { .. }
            | Command::KeyboardType { .. }
            | Command::KeyboardDown { .. }
            | Command::KeyboardUp { .. }
            | Command::KeyboardInsertText { .. }) => {
            Box::pin(action_cmds::dispatch_other(state, session_id, cmd, started)).await
        }
        cmd @ (Command::CloseSession { .. }
            | Command::GetConsole { .. }
            | Command::GetNetwork { .. }
            | Command::GetDownloads { .. }
            | Command::CancelDownload { .. }
            | Command::Open(_)
            | Command::ResponseBody { .. }
            | Command::WaitForLoadState { .. }
            | Command::SetContent(_)
            | Command::Snap(_)
            | Command::NavigateHistory { .. }
            | Command::AuthSave { .. }
            | Command::AuthUse { .. }
            | Command::SetViewport { .. }
            | Command::SetEngine { .. }) => {
            Box::pin(session_cmds::dispatch_other(
                state, session_id, cmd, started, peer_pid,
            ))
            .await
        }
        cmd @ (Command::SetNetworkRoutes { .. }
            | Command::PollRouteIntercept { .. }
            | Command::ResolveRouteIntercept { .. }
            | Command::SetDialogInterception { .. }
            | Command::PollDialog { .. }
            | Command::ResolveDialog { .. }
            | Command::CdpSessionAttach
            | Command::CdpSessionSend { .. }
            | Command::CdpSessionPoll { .. }
            | Command::CdpSessionDetach { .. }
            | Command::BrowserCdpSessionAttach { .. }
            | Command::BrowserCdpSessionSend { .. }
            | Command::BrowserCdpSessionPoll { .. }
            | Command::BrowserCdpSessionDetach { .. }
            | Command::BrowserStartTracing { .. }
            | Command::BrowserStopTracing { .. }
            | Command::SetFileChooserInterception { .. }
            | Command::PollFileChooser { .. }
            | Command::ResolveFileChooser { .. }
            | Command::ExposeBinding { .. }
            | Command::PollExposedBinding { .. }
            | Command::ResolveExposedBinding { .. }
            | Command::BringToFront
            | Command::ListWorkers
            | Command::ListServiceWorkers
            | Command::EvalInWorker { .. }
            | Command::ListFrames
            | Command::GetFrameEvents { .. }
            | Command::EvalInFrame { .. }
            | Command::NavigateFrame { .. }
            | Command::WaitForFrameLoadState { .. }
            | Command::ContextNewPage
            | Command::WaitForPopup { .. }
            | Command::ContextGetCookies { .. }
            | Command::ContextAddCookies { .. }
            | Command::ContextClearCookies
            | Command::ContextDeleteCookies { .. }
            | Command::ContextGrantPermissions { .. }
            | Command::ContextClearPermissions
            | Command::ContextSetOffline { .. }
            | Command::ContextSetGeolocation { .. }
            | Command::ContextSetHttpCredentials { .. }
            | Command::ContextSetExtraHeaders { .. }
            | Command::PageSetExtraHeaders { .. }
            | Command::ContextAddInitScript { .. }
            | Command::ContextSeedStorageOrigins { .. }
            | Command::ContextStorageState { .. }) => {
            Box::pin(network_cmds::dispatch(state, session_id, cmd)).await
        }
    }
}

#[cfg(test)]
mod tcp_readonly_tests {
    use super::*;
    use playright_protocol::framing::{
        read_frame, send_handshake, write_frame, AuthHandshake, AuthHandshakeResponse,
    };
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn tcp_readonly_lifecycle_rejects_shutdown_and_allows_ping_status() {
        let dir = std::env::temp_dir().join(format!(
            "pr-tcp-ro-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let paths = crate::config::RuntimePaths::from_root(dir.clone());
        paths.ensure_dirs().unwrap();
        let mut cfg = crate::config::PlayRightConfig::default();
        cfg.daemon.tcp_readonly_lifecycle = true;
        let state = Arc::new(DaemonState::new(paths, cfg));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let token = Arc::new("0123456789abcdef".repeat(4));

        let srv_state = Arc::clone(&state);
        let srv_token = Arc::clone(&token);
        let srv = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            handle_tcp_connection(stream, srv_state, srv_token, true).await;
        });

        let mut client = TcpStream::connect(addr).await.unwrap();
        send_handshake(&mut client, WireFormat::MsgPack)
            .await
            .unwrap();
        write_frame(
            &mut client,
            WireFormat::MsgPack,
            &AuthHandshake {
                token: (*token).clone(),
            },
        )
        .await
        .unwrap();
        let auth_resp: AuthHandshakeResponse = read_frame(&mut client, WireFormat::MsgPack)
            .await
            .unwrap()
            .unwrap();
        assert!(auth_resp.ok);

        // 1. Command::Shutdown must be rejected with InvalidRequest
        write_frame(
            &mut client,
            WireFormat::MsgPack,
            &RpcRequest {
                protocol_version: PROTOCOL_VERSION,
                request_id: 1,
                session_id: "default".to_string(),
                client_pid: None,
                command: Command::Shutdown,
            },
        )
        .await
        .unwrap();
        let shutdown_resp: RpcResponse = read_frame(&mut client, WireFormat::MsgPack)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(shutdown_resp.status, ResponseStatus::Error);
        assert_eq!(
            shutdown_resp.error.as_ref().map(|e| e.code),
            Some(ErrorCode::InvalidRequest)
        );

        // 2. Command::DiscoverCdpContexts must be rejected with InvalidRequest
        write_frame(
            &mut client,
            WireFormat::MsgPack,
            &RpcRequest {
                protocol_version: PROTOCOL_VERSION,
                request_id: 2,
                session_id: "default".to_string(),
                client_pid: None,
                command: Command::DiscoverCdpContexts,
            },
        )
        .await
        .unwrap();
        let discover_resp: RpcResponse = read_frame(&mut client, WireFormat::MsgPack)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(discover_resp.status, ResponseStatus::Error);
        assert_eq!(
            discover_resp.error.as_ref().map(|e| e.code),
            Some(ErrorCode::InvalidRequest)
        );

        // 3. Browser-terminating CDP methods via BrowserCdpSessionSend must be rejected
        for (idx, bad_method) in [
            "Browser.close",
            "Browser.crash",
            "Browser.crashGpuProcess",
        ]
        .iter()
        .enumerate()
        {
            write_frame(
                &mut client,
                WireFormat::MsgPack,
                &RpcRequest {
                    protocol_version: PROTOCOL_VERSION,
                    request_id: 10 + idx as u64,
                    session_id: "default".to_string(),
                    client_pid: None,
                    command: Command::BrowserCdpSessionSend {
                        engine: playright_protocol::EngineKind::Chromium,
                        cdp_session_id: "browser-cdp-1".to_string(),
                        method: (*bad_method).to_string(),
                        params: None,
                    },
                },
            )
            .await
            .unwrap();
            let cdp_resp: RpcResponse = read_frame(&mut client, WireFormat::MsgPack)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                cdp_resp.status,
                ResponseStatus::Error,
                "{bad_method} must be rejected over readonly_lifecycle TCP"
            );
            assert_eq!(
                cdp_resp.error.as_ref().map(|e| e.code),
                Some(ErrorCode::InvalidRequest)
            );
        }

        // 4. Command::Ping and Command::Status still succeed on the same connection
        write_frame(
            &mut client,
            WireFormat::MsgPack,
            &RpcRequest {
                protocol_version: PROTOCOL_VERSION,
                request_id: 20,
                session_id: "default".to_string(),
                client_pid: None,
                command: Command::Ping,
            },
        )
        .await
        .unwrap();
        let ping_resp: RpcResponse = read_frame(&mut client, WireFormat::MsgPack)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ping_resp.status, ResponseStatus::Ok);
        assert!(matches!(ping_resp.data, Some(ResponsePayload::Pong)));

        write_frame(
            &mut client,
            WireFormat::MsgPack,
            &RpcRequest {
                protocol_version: PROTOCOL_VERSION,
                request_id: 21,
                session_id: "default".to_string(),
                client_pid: None,
                command: Command::Status,
            },
        )
        .await
        .unwrap();
        let status_resp: RpcResponse = read_frame(&mut client, WireFormat::MsgPack)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status_resp.status, ResponseStatus::Ok);
        assert!(matches!(status_resp.data, Some(ResponsePayload::Status(_))));

        drop(client);
        srv.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
