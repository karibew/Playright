use std::sync::Arc;
use std::time::Instant;

use playright_protocol::{
    Command, ErrorCode, EvalOpts, LeaseContextOpts, ResponsePayload, ServiceWorkersPolicy,
    TelemetryEventKind,
};
use tracing::warn;

use crate::auth::load_profile;
use crate::recorder::RecordedActionKind;
use crate::session::{CaptureOutput, CodedAppError, DaemonState, TouchOnDropGuard};
use crate::settle::wait_for_smart_settle;

use super::helpers::{
    attach_http_status, build_cached_capsule, drain_session_telemetry, is_known_permission,
    validate_geolocation, validate_http_credentials,
};
use super::DispatchResult;

pub(super) async fn handle_eval(
    state: &DaemonState,
    session_id: String,
    opts: EvalOpts,
) -> DispatchResult {
    let arc = state.get_or_create_session(&session_id).await;
    let mut entry = TouchOnDropGuard(arc.lock().await);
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

pub(super) async fn handle_lease_test_context(
    state: &DaemonState,
    mut opts: LeaseContextOpts,
    client_pid: Option<u32>,
    peer_pid: Option<u32>,
) -> DispatchResult {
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
    if let Some(bad) = opts.permissions.iter().find(|p| !is_known_permission(p)) {
        return (
            Err(CodedAppError::simple(
                ErrorCode::InvalidRequest,
                format!("Unknown permission: {bad}"),
                false,
            )),
            None,
        );
    }
    if let Some(ref proxy) = opts.proxy {
        if let Err(msg) = playright_protocol::validate_proxy_spec(proxy) {
            return (
                Err(CodedAppError::simple(ErrorCode::InvalidRequest, msg, false)),
                None,
            );
        }
    }
    if !opts.extra_headers.is_empty() {
        if let Err(msg) = playright_protocol::validate_extra_headers(&opts.extra_headers) {
            return (
                Err(CodedAppError::simple(ErrorCode::InvalidRequest, msg, false)),
                None,
            );
        }
    }
    let service_workers = match opts.service_workers.as_deref() {
        None | Some("allow") => ServiceWorkersPolicy::Allow,
        Some("block") => ServiceWorkersPolicy::Block,
        Some(other) => {
            return (
                Err(CodedAppError::simple(
                    ErrorCode::InvalidRequest,
                    format!(
                        "invalid serviceWorkers policy \"{other}\" (expected \"allow\" or \"block\")"
                    ),
                    false,
                )),
                None,
            );
        }
    };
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
        meta.worker_pid = client_pid;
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
    entry.accept_downloads = opts.accept_downloads;
    entry.offline = opts.offline;
    entry.proxy = opts.proxy.clone();
    entry.bypass_csp = opts.bypass_csp;
    entry.service_workers = service_workers;
    entry.use_default_context = opts.use_default_context;
    entry.no_viewport = opts.no_viewport;
    entry.record_video = opts.record_video.clone();
    entry.sync_meta();
    let effective_viewport = match (opts.viewport.as_ref(), opts.device_scale_factor) {
        (Some(vp), Some(dpr)) => {
            let mut v = vp.clone();
            if (v.device_scale_factor - 1.0).abs() < f64::EPSILON {
                v.device_scale_factor = dpr;
            }
            Some(v)
        }
        (Some(vp), None) => Some(vp.clone()),
        (None, Some(dpr)) => Some(playright_protocol::ViewportConfig {
            width: 1280,
            height: 720,
            device_scale_factor: dpr,
        }),
        (None, None) => None,
    };
    let res = async {
        let _ = state
            .ensure_session_hot(
                &mut entry,
                opts.engine,
                opts.as_profile.as_deref(),
                effective_viewport.as_ref(),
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
        if !opts.permissions.is_empty() {
            live.context
                .grant_permissions(&opts.permissions, None)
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
        if opts.reduced_motion.is_some()
            || opts.forced_colors.is_some()
            || opts.contrast.is_some()
        {
            live.page
                .emulate_media(
                    None,
                    opts.color_scheme.as_deref(),
                    opts.reduced_motion.as_deref(),
                    opts.forced_colors.as_deref(),
                    opts.contrast.as_deref(),
                )
                .await
                .map_err(CodedAppError::from_engine)?;
        }
        let page_arc = Arc::clone(&live.page);
        let vp = entry.viewport.clone();
        entry.test_emulation = Some(crate::session::TestEmulationOpts {
            color_scheme: opts.color_scheme,
            locale: opts.locale,
            timezone_id: opts.timezone_id,
            reduced_motion: opts.reduced_motion,
            forced_colors: opts.forced_colors,
            contrast: opts.contrast,
        });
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
        let browser_version = state.browser_version_for(entry.engine_kind).await;
        Ok(ResponsePayload::LeaseCreated {
            session_id: test_sid.clone(),
            viewport: if opts.no_viewport { None } else { Some(vp) },
            video_path,
            browser_version,
        })
    }
    .await;
    drop(entry);
    if res.is_err() {
        state.close_session(&test_sid).await;
    }
    (res, None)
}

pub(super) async fn handle_release_test_context(
    state: &DaemonState,
    session_id: String,
    cmd: Command,
    visited_routes_out: &mut Vec<String>,
) -> DispatchResult {
    match cmd {
    Command::ReleaseTestContext {
        capture_failure_snap,
        failed,
        flight_output_dir,
        flight_trace_path,
        attempt,
        dump_flight_record,
        title,
        failure_message,
        failure_stack,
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
                        title,
                        attempt: attempt_idx,
                        failure_message,
                        failure_stack,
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
        _ => unreachable!("routed by rpc::dispatch_command"),
    }
}

pub(super) async fn dispatch_other(
    state: &DaemonState,
    session_id: String,
    cmd: Command,
    started: Instant,
    peer_pid: Option<u32>,
) -> DispatchResult {
    match cmd {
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
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
        if let Some(ref referer) = opts.referer {
            if let Err(msg) = playright_protocol::validate_referer_header(referer) {
                return (
                    Err(CodedAppError::simple(ErrorCode::InvalidRequest, msg, false)),
                    None,
                );
            }
        }
        let arc = match state.get_or_create_session_checked(&session_id).await {
            Ok(a) => a,
            Err(e) => return (Err(e), None),
        };
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
                    (
                        live.engine_epoch,
                        live.page
                            .navigate_with_referer(&opts.url, opts.referer.as_deref(), timeout)
                            .await,
                    )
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
                            .navigate_with_referer(&opts.url, opts.referer.as_deref(), timeout)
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
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
    Command::SetContent(opts) => {
        let arc = state.get_or_create_session(&session_id).await;
        let mut entry = TouchOnDropGuard(arc.lock().await);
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

        if opts.cached {
            let mut entry = arc.lock().await;
            // The cached capsule hands the current ref table to the caller.
            entry.refs_unseen = false;
            entry.seen_ref_url = Some(entry.url.clone());
            let cached_res = Ok(build_cached_capsule(&entry, started.elapsed().as_millis() as u64));
            return (cached_res.map(ResponsePayload::Capsule), None);
        }

        let mut entry = TouchOnDropGuard(arc.lock().await);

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
        let mut entry = TouchOnDropGuard(arc.lock().await);
        let res = async {
            let rehydrated = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
            let timeout = timeout_ms.unwrap_or(state.config.settle.default_timeout_ms);
            let url_before = entry.url.clone();
            let (settled, warning, navigated) = state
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
            if navigated {
                attach_http_status(&mut capsule, &entry).await;
                if capsule.http_status.is_none()
                    && (capsule.url.starts_with("http://") || capsule.url.starts_with("https://"))
                {
                    capsule.http_status = Some(200);
                }
            }
            Ok(ResponsePayload::Capsule(capsule))
        }
        .await;
        drop(entry);
        let delta = drain_session_telemetry(state, &session_id).await;
        (res, delta)
    }
    Command::AuthSave { name } => {
        let arc = state.get_or_create_session(&session_id).await;
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
    Command::SetViewport { width, height } => {
        let arc = match state.get_or_create_session_checked(&session_id).await {
            Ok(a) => a,
            Err(e) => return (Err(e), None),
        };
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
        _ => unreachable!("routed by rpc::dispatch_command"),
    }
}
