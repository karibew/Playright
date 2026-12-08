use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use playright_engine::{EngineError, HibernatedTabState};
use playright_protocol::framing::{read_frame, read_handshake, write_frame};
use playright_protocol::{
    Command, ContextCapsule, ErrorCode, MouseButton, ResponsePayload, ResponseStatus, RpcRequest,
    RpcResponse, ScrollDirection, TabLifecycleState, TelemetryDelta, TelemetryEventKind,
    PROTOCOL_VERSION,
};
use tokio::net::UnixStream;
use tracing::{debug, warn};

use crate::auth::{list_profiles, load_profile, remove_profile};
use crate::session::{CodedAppError, DaemonState};
use crate::settle::wait_for_smart_settle;

pub async fn handle_connection(stream: UnixStream, state: Arc<DaemonState>) {
    let (mut reader, mut writer) = stream.into_split();
    let fmt = match read_handshake(&mut reader).await {
        Ok(f) => f,
        Err(e) => {
            debug!("client handshake error: {e}");
            return;
        }
    };

    loop {
        let req: RpcRequest = match read_frame(&mut reader, fmt).await {
            Ok(Some(r)) => r,
            Ok(None) => break,
            Err(e) => {
                debug!("frame read error ({fmt:?}): {e}");
                break;
            }
        };

        state.touch_activity().await;
        let started = Instant::now();
        let req_id = req.request_id;
        let session_id = req.session_id.clone();

        if req.protocol_version != PROTOCOL_VERSION {
            let resp = RpcResponse {
                protocol_version: PROTOCOL_VERSION,
                request_id: req_id,
                session_id,
                status: ResponseStatus::Error,
                elapsed_ms: started.elapsed().as_millis() as u64,
                data: None,
                telemetry_delta: None,
                error: Some(
                    CodedAppError::simple(
                        ErrorCode::ProtocolVersionMismatch,
                        format!(
                            "client protocol v{} != daemon protocol v{PROTOCOL_VERSION}",
                            req.protocol_version
                        ),
                        false,
                    )
                    .into_rpc(),
                ),
            };
            let _ = write_frame(&mut writer, fmt, &resp).await;
            continue;
        }

        let is_shutdown = matches!(req.command, Command::Shutdown);
        let (result, telemetry_delta) = dispatch_command(&state, req, started).await;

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
            },
        };

        if let Err(e) = write_frame(&mut writer, fmt, &resp).await {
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
}

async fn drain_session_telemetry(state: &DaemonState, session_id: &str) -> Option<TelemetryDelta> {
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let entry_opt = { state.sessions.lock().await.get(session_id).cloned() };
    if let Some(arc) = entry_opt {
        let tel_arc = { arc.lock().await.telemetry.clone() };
        let delta = tel_arc.lock().await.drain_delta();
        if delta.events.is_empty() && delta.total_dropped == 0 {
            None
        } else {
            Some(delta)
        }
    } else {
        None
    }
}

async fn dispatch_command(
    state: &DaemonState,
    req: RpcRequest,
    started: Instant,
) -> (Result<ResponsePayload, CodedAppError>, Option<TelemetryDelta>) {
    let session_id = req.session_id.clone();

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
                let n = state.close_all_sessions().await;
                return (
                    Ok(ResponsePayload::Ack {
                        message: format!("closed {n} session(s)"),
                    }),
                    None,
                );
            }
            let target = target_session.unwrap_or(session_id);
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
            let arc = state.get_or_create_session(&session_id).await;
            let tel_arc = { arc.lock().await.telemetry.clone() };
            let mut tel = tel_arc.lock().await;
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
        } => {
            let arc = state.get_or_create_session(&session_id).await;
            let tel_arc = { arc.lock().await.telemetry.clone() };
            let mut tel = tel_arc.lock().await;
            let mut list: Vec<_> = tel
                .events
                .iter()
                .filter(|ev| match &ev.kind {
                    TelemetryEventKind::HttpFailure { .. }
                    | TelemetryEventKind::RequestFailed { .. } => true,
                    TelemetryEventKind::HttpRequest { .. } => !errors_only,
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
                        TelemetryEventKind::HttpFailure { .. }
                            | TelemetryEventKind::RequestFailed { .. }
                            | TelemetryEventKind::HttpRequest { .. }
                    )
                });
            }
            (Ok(ResponsePayload::TelemetryList(list)), None)
        }
        Command::Open(opts) => {
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;
            let res = async {
                let rehydrated = state
                    .ensure_session_hot(
                        &mut entry,
                        opts.as_profile.as_deref(),
                        opts.viewport.as_ref(),
                        true,
                    )
                    .await?;
                let timeout = opts
                    .timeout_ms
                    .unwrap_or(state.config.settle.default_timeout_ms);
                let (outcome, settle) = {
                    let live = entry.live.as_ref().unwrap();
                    let outcome = live
                        .page
                        .navigate(&opts.url, timeout)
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
                    (outcome, settle)
                };
                entry.url = outcome.final_url;
                entry.title = outcome.title;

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
        Command::Snap(opts) => {
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;

            if opts.cached && entry.state == TabLifecycleState::Cold {
                let cached_res = build_cached_cold_capsule(&entry, started.elapsed().as_millis() as u64);
                drop(entry);
                let delta = drain_session_telemetry(state, &session_id).await;
                return (cached_res.map(ResponsePayload::Capsule), delta);
            }

            let res = async {
                let rehydrated = state.ensure_session_hot(&mut entry, None, None, false).await?;
                let capsule = state
                    .build_capsule(
                        &mut entry,
                        true,
                        opts.full_page,
                        opts.raw_only,
                        opts.out_path.as_deref(),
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
                let rehydrated = state.ensure_session_hot(&mut entry, None, None, false).await?;
                let timeout = opts
                    .timeout_ms
                    .unwrap_or(state.config.settle.default_timeout_ms);
                if opts.target.starts_with('@') && entry.ref_map.is_empty() {
                    state.refresh_refs_for_entry(&mut entry, false).await?;
                }
                let (x, y, _, _) = state
                    .resolve_action_target(&mut entry, &opts.target, opts.force, timeout)
                    .await?;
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
                let rehydrated = state.ensure_session_hot(&mut entry, None, None, false).await?;
                let timeout = opts
                    .timeout_ms
                    .unwrap_or(state.config.settle.default_timeout_ms);
                if opts.target.starts_with('@') && entry.ref_map.is_empty() {
                    state.refresh_refs_for_entry(&mut entry, false).await?;
                }
                let (x, y, bnid, css) = state
                    .resolve_action_target(&mut entry, &opts.target, false, timeout)
                    .await?;
                let live = entry.live.as_ref().unwrap();
                live.page
                    .fill_target(x, y, bnid, css.as_deref(), &opts.value, opts.clear)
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
        Command::Type(opts) => {
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;
            let res = async {
                let rehydrated = state.ensure_session_hot(&mut entry, None, None, false).await?;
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
                    .mouse_click(x, y, MouseButton::Left, 1)
                    .await
                    .map_err(CodedAppError::from_engine)?;
                live.page
                    .type_text(&opts.text, opts.delay_ms)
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
        Command::Press(opts) => {
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;
            let res = async {
                let rehydrated = state.ensure_session_hot(&mut entry, None, None, false).await?;
                let timeout = opts
                    .timeout_ms
                    .unwrap_or(state.config.settle.default_timeout_ms);
                if let Some(ref target) = opts.target {
                    if target.starts_with('@') && entry.ref_map.is_empty() {
                        state.refresh_refs_for_entry(&mut entry, false).await?;
                    }
                    let (x, y, _, _) = state
                        .resolve_action_target(&mut entry, target, false, timeout)
                        .await?;
                    let live = entry.live.as_ref().unwrap();
                    live.page
                        .mouse_click(x, y, MouseButton::Left, 1)
                        .await
                        .map_err(CodedAppError::from_engine)?;
                }
                let live = entry.live.as_ref().unwrap();
                live.page
                    .key_press(&opts.key)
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
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;
            let res = async {
                let rehydrated = state.ensure_session_hot(&mut entry, None, None, false).await?;
                let timeout = opts
                    .timeout_ms
                    .unwrap_or(state.config.settle.default_timeout_ms);
                if opts.target.starts_with('@') && entry.ref_map.is_empty() {
                    state.refresh_refs_for_entry(&mut entry, false).await?;
                }
                let (_, _, bnid, css) = state
                    .resolve_action_target(&mut entry, &opts.target, false, timeout)
                    .await?;
                let live = entry.live.as_ref().unwrap();
                live.page
                    .select_option(bnid, css.as_deref(), &opts.value)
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
        Command::Check(opts) => {
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;
            let res = async {
                let rehydrated = state.ensure_session_hot(&mut entry, None, None, false).await?;
                let timeout = opts
                    .timeout_ms
                    .unwrap_or(state.config.settle.default_timeout_ms);
                if opts.target.starts_with('@') && entry.ref_map.is_empty() {
                    state.refresh_refs_for_entry(&mut entry, false).await?;
                }
                let (x, y, bnid, css) = state
                    .resolve_action_target(&mut entry, &opts.target, false, timeout)
                    .await?;
                let live = entry.live.as_ref().unwrap();
                live.page
                    .set_checked(x, y, bnid, css.as_deref(), opts.checked)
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
        Command::Hover(opts) => {
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;
            let res = async {
                let rehydrated = state.ensure_session_hot(&mut entry, None, None, false).await?;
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
                let rehydrated = state.ensure_session_hot(&mut entry, None, None, false).await?;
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
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;
            let res = async {
                let rehydrated = state.ensure_session_hot(&mut entry, None, None, false).await?;
                let timeout = opts
                    .timeout_ms
                    .unwrap_or(state.config.settle.default_timeout_ms);
                if opts.target.starts_with('@') && entry.ref_map.is_empty() {
                    state.refresh_refs_for_entry(&mut entry, false).await?;
                }
                let (_, _, bnid, css) = state
                    .resolve_action_target(&mut entry, &opts.target, true, timeout)
                    .await?;
                let files: Vec<PathBuf> = opts.files.iter().map(PathBuf::from).collect();
                let live = entry.live.as_ref().unwrap();
                live.page
                    .set_input_files(bnid, css.as_deref(), files)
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
        Command::Wait(opts) => {
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;
            let res = async {
                let rehydrated = state.ensure_session_hot(&mut entry, None, None, false).await?;
                let timeout = opts
                    .timeout_ms
                    .unwrap_or(state.config.settle.default_timeout_ms);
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
                let _ = state.ensure_session_hot(&mut entry, None, None, false).await?;
                let live = entry.live.as_ref().unwrap();
                let val = live
                    .page
                    .eval_json(&opts.expression, true)
                    .await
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
        } => {
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = arc.lock().await;
            let res = async {
                let rehydrated = state.ensure_session_hot(&mut entry, None, None, false).await?;
                let timeout = timeout_ms.unwrap_or(state.config.settle.default_timeout_ms);
                let (settled, warning) = state
                    .navigate_history(&mut entry, direction, timeout, strict_settle)
                    .await?;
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
            let starts_with_open = matches!(
                steps.first(),
                Some(playright_protocol::BatchStep::Open(_))
            );
            let res = async {
                let rehydrated = state
                    .ensure_session_hot(&mut entry, None, None, starts_with_open)
                    .await?;
                let mut settled = true;
                let mut settle_warning = None;
                let mut last_url = entry.url.clone();

                for (idx, step) in steps.iter().enumerate() {
                    if let Some(ref live) = entry.live {
                        if let Ok(cur) = live.page.current_url().await {
                            if cur != last_url {
                                let _ = state.refresh_refs_for_entry(&mut entry, false).await;
                                last_url = cur;
                            }
                        }
                    }

                    match state
                        .execute_batch_step(&mut entry, step, timeout, strict_settle)
                        .await
                    {
                        Ok((s, w)) => {
                            settled = s;
                            settle_warning = w;
                        }
                        Err(mut err) => {
                            // Capture failure screenshot if live
                            let cap = state
                                .build_capsule(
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
                                )
                                .await;
                            if let Ok(c) = cap {
                                err.snapshot_path = c.frame_path;
                            }
                            err.code = ErrorCode::BatchStepFailed;
                            err.failed_step_index = Some(idx);
                            err.message = format!("batch step #{idx} failed: {}", err.message);
                            return Err(err);
                        }
                    }
                }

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
                let _ = state.ensure_session_hot(&mut entry, None, None, false).await?;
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
                    .ensure_session_hot(&mut entry, Some(&name), None, false)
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
    }
}

fn build_cached_cold_capsule(
    entry: &crate::session::SessionEntry,
    elapsed_ms: u64,
) -> Result<ContextCapsule, CodedAppError> {
    let state_opt: Option<HibernatedTabState> = if entry.hibernated_file.exists() {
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

    Ok(ContextCapsule {
        session_id: entry.session_id.clone(),
        engine: entry.engine_kind,
        state: TabLifecycleState::Cold,
        elapsed_ms,
        rehydrated: false,
        dirty_live_state_warning: dirty_warn,
        settled: true,
        settle_warning: None,
        url,
        title,
        frame_path,
        frame_width: entry.last_frame_w,
        frame_height: entry.last_frame_h,
        frame_bytes: entry.last_frame_bytes,
        refs: Vec::new(),
        batch_steps_completed: None,
    })
}

#[allow(dead_code)]
fn _unused_engine_err_marker(_: EngineError) {}
