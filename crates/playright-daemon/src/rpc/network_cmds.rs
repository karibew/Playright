use std::sync::Arc;

use playright_engine::EngineError;
use playright_protocol::{Command, EngineKind, ErrorCode, ResponsePayload, TelemetryEventKind};

use crate::session::{CodedAppError, DaemonState, TouchOnDropGuard};

use super::helpers::{
    cdp_session_page, cookie_matches_urls, cookie_to_pw_json, is_known_permission,
    normalize_origin, parse_cookie_inputs, validate_geolocation, validate_http_credentials,
};
use super::DispatchResult;

pub(super) async fn dispatch(
    state: &DaemonState,
    session_id: String,
    cmd: Command,
) -> DispatchResult {
    match cmd {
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
            let mut entry = TouchOnDropGuard(arc.lock().await);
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
    Command::CdpSessionAttach => {
        let arc = state.get_or_create_session(&session_id).await;
        let res = async {
            let page = {
                let mut entry = TouchOnDropGuard(arc.lock().await);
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
            let mut entry = TouchOnDropGuard(arc.lock().await);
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
                let mut entry = TouchOnDropGuard(arc.lock().await);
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
                let mut entry = TouchOnDropGuard(arc.lock().await);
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
            let mut entry = TouchOnDropGuard(arc.lock().await);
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
        main_world,
    } => {
        let page_opt = { state.route_pages.read().await.get(&session_id).cloned() };
        let page_res = if let Some(page) = page_opt {
            Ok(page)
        } else {
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = TouchOnDropGuard(arc.lock().await);
            state
                .ensure_session_hot(&mut entry, None, None, None, false)
                .await
                .map(|_| Arc::clone(&entry.live.as_ref().unwrap().page))
        };
        let res = match page_res {
            Ok(page) => {
                let eval_fut = if main_world {
                    page.eval_in_frame_main_world(&frame_id, &expression, await_promise, timeout_ms)
                } else {
                    page.eval_in_frame(&frame_id, &expression, await_promise, timeout_ms)
                };
                eval_fut
                    .await
                    .map(ResponsePayload::EvalResult)
                    .map_err(CodedAppError::from_engine)
            }
            Err(e) => Err(e),
        };
        (res, None)
    }
    Command::NavigateFrame {
        frame_id,
        url,
        wait_until,
        timeout_ms,
        referer,
    } => {
        if let Some(ref r) = referer {
            if let Err(msg) = playright_protocol::validate_referer_header(r) {
                return (
                    Err(CodedAppError::simple(ErrorCode::InvalidRequest, msg, false)),
                    None,
                );
            }
        }
        let page_opt = { state.route_pages.read().await.get(&session_id).cloned() };
        let page_res = if let Some(page) = page_opt {
            Ok(page)
        } else {
            let arc = state.get_or_create_session(&session_id).await;
            let mut entry = TouchOnDropGuard(arc.lock().await);
            state
                .ensure_session_hot(&mut entry, None, None, None, false)
                .await
                .map(|_| Arc::clone(&entry.live.as_ref().unwrap().page))
        };
        let res = match page_res {
            Ok(page) => page
                .navigate_frame_with_referer(
                    &frame_id,
                    &url,
                    referer.as_deref(),
                    wait_until.as_deref(),
                    timeout_ms,
                )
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
            let mut entry = TouchOnDropGuard(arc.lock().await);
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
            let (engine, vp, prof, no_viewport, ctx) = {
                let mut entry = TouchOnDropGuard(arc.lock().await);
                let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
                let live = entry.live.as_ref().unwrap();
                (
                    entry.engine_kind,
                    entry.viewport.clone(),
                    entry.auth_profile.clone(),
                    entry.no_viewport,
                    Arc::clone(&live.context),
                )
            };
            let child_ctx = ctx
                .new_page_context()
                .await
                .map_err(CodedAppError::from_engine)?;
            let child_sid = state
                .install_child_context_strict(&session_id, engine, vp.clone(), prof, child_ctx)
                .await?;
            let video_path = {
                let opt = { state.sessions.read().await.get(&child_sid).cloned() };
                if let Some(child_arc) = opt {
                    let mut child_entry = child_arc.lock().await;
                    child_entry.no_viewport = no_viewport;
                    child_entry
                        .video_recorder
                        .as_ref()
                        .map(|r| r.output_path().to_string_lossy().to_string())
                } else {
                    None
                }
            };
            let browser_version = state.browser_version_for(engine).await;
            Ok(ResponsePayload::LeaseCreated {
                session_id: child_sid,
                viewport: if no_viewport { None } else { Some(vp) },
                video_path,
                browser_version,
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
                                let browser_version = state.browser_version_for(engine).await;
                                Ok(ResponsePayload::LeaseCreated {
                                    session_id: sid,
                                    viewport: Some(vp),
                                    video_path,
                                    browser_version,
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
            let mut entry = TouchOnDropGuard(arc.lock().await);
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
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
    Command::ContextDeleteCookies { cookies } => {
        let arc = state.get_or_create_session(&session_id).await;
        let mut entry = TouchOnDropGuard(arc.lock().await);
        let res = async {
            let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
            let live = entry.live.as_ref().unwrap();
            live.context
                .delete_cookies(cookies)
                .await
                .map_err(CodedAppError::from_engine)?;
            Ok(ResponsePayload::Ack {
                message: "cookies deleted".to_string(),
            })
        }
        .await;
        (res, None)
    }
    Command::ContextGrantPermissions { permissions, origin } => {
        let arc = state.get_or_create_session(&session_id).await;
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
    Command::ContextSetHttpCredentials {
        mut http_credentials,
    } => {
        let arc = state.get_or_create_session(&session_id).await;
        let mut entry = TouchOnDropGuard(arc.lock().await);
        let res = async {
            if let Some(ref mut creds) = http_credentials {
                validate_http_credentials(creds)?;
            }
            let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
            let live = entry.live.as_ref().unwrap();
            live.context
                .set_http_credentials(http_credentials.clone())
                .await
                .map_err(CodedAppError::from_engine)?;
            entry.http_credentials = http_credentials;
            Ok(ResponsePayload::Ack {
                message: "http credentials updated".to_string(),
            })
        }
        .await;
        (res, None)
    }
    Command::ContextSetExtraHeaders { headers } => {
        if let Err(msg) = playright_protocol::validate_extra_headers(&headers) {
            return (
                Err(CodedAppError::simple(ErrorCode::InvalidRequest, msg, false)),
                None,
            );
        }
        let arc = state.get_or_create_session(&session_id).await;
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
    Command::PageSetExtraHeaders { headers } => {
        if let Err(msg) = playright_protocol::validate_extra_headers(&headers) {
            return (
                Err(CodedAppError::simple(ErrorCode::InvalidRequest, msg, false)),
                None,
            );
        }
        let arc = state.get_or_create_session(&session_id).await;
        let mut entry = TouchOnDropGuard(arc.lock().await);
        let res = async {
            let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
            let live = entry.live.as_ref().unwrap();
            live.page
                .set_extra_headers(headers)
                .await
                .map_err(CodedAppError::from_engine)?;
            Ok(ResponsePayload::Ack {
                message: "page extra headers updated".to_string(),
            })
        }
        .await;
        (res, None)
    }
    Command::ContextAddInitScript { script, page_only } => {
        let arc = state.get_or_create_session(&session_id).await;
        let (root_sid, ctx, page) = {
            let mut entry = TouchOnDropGuard(arc.lock().await);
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
            let mut entry = TouchOnDropGuard(arc.lock().await);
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
            let mut entry = TouchOnDropGuard(arc.lock().await);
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
        _ => unreachable!("routed by rpc::dispatch_command"),
    }
}
