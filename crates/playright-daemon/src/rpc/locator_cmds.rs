use std::path::PathBuf;
use std::sync::Arc;

use playright_engine::{ActionPointResult, CaptureOptions, LocatorMode};
use playright_protocol::{Command, ErrorCode, LocatorActionKind, ResponsePayload};
use playright_vision::{
    parse_css_color, prepare_screenshot_frame, CropRect, ScreenshotEncoding, DEFAULT_MASK_COLOR,
};

use crate::session::{
    focused_field_is_secret, typed_field_is_secret, CodedAppError, CodedAppErrorDetails,
    DaemonState, TouchOnDropGuard,
};
use crate::settle::wait_for_smart_settle;

use super::helpers::{
    act_on_hit_target, action_point, displayed_url, drain_session_telemetry, enrich_locator_error,
    inject_screenshot_style, next_screenshot_style_id, remove_screenshot_style, with_modifiers,
};
use super::DispatchResult;

pub(super) async fn handle_locator_query(
    state: &DaemonState,
    session_id: String,
    cmd: Command,
) -> DispatchResult {
    match cmd {
    Command::LocatorQuery {
        locator,
        query,
        timeout_ms,
    } => {
        let arc = state.get_or_create_session(&session_id).await;
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
                style,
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
                if let Some(ref css) = style {
                    if css.len() > playright_protocol::MAX_SCREENSHOT_STYLE_BYTES {
                        return Err(CodedAppError::simple(
                            ErrorCode::InvalidRequest,
                            format!(
                                "screenshot style exceeds maximum size of {} bytes",
                                playright_protocol::MAX_SCREENSHOT_STYLE_BYTES
                            ),
                            false,
                        ));
                    }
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
                let custom_style_id = style
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(|_| next_screenshot_style_id());

                if disable_animations {
                    let _ = live
                        .page
                        .eval_json(
                            r#"(() => {
                              if (!document.getElementById('__pr_freeze_anim')) {
                                const s = document.createElement('style');
                                s.id = '__pr_freeze_anim';
                                s.textContent = '*, *::before, *::after { animation-duration: 0s !important; animation-delay: 0s !important; transition-duration: 0s !important; transition-delay: 0s !important; }';
                                (document.head || document.documentElement)?.appendChild(s);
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
                                (document.head || document.documentElement)?.appendChild(s);
                              }
                            })()"#,
                            false,
                        )
                        .await;
                }
                if let (Some(ref sid), Some(ref css)) = (&custom_style_id, &style) {
                    inject_screenshot_style(live.page.as_ref(), sid, css).await;
                }

                enum Capture {
                    TraceJpeg(String),
                    Frame(Option<CropRect>, Vec<CropRect>, playright_engine::CapturedFrame),
                }
                let capture_result: Result<Capture, CodedAppError> =
                    async {
                        // Avoid PNG decoding and JPEG re-encoding under the session lock.
                        // Never bypass transformations such as masking, cropping, or custom CSS.
                        if trace_frame
                            && image_type == playright_protocol::ScreenshotImageType::Jpeg
                            && !full_page
                            && locator.is_none()
                            && clip.is_none()
                            && mask.is_empty()
                            && custom_style_id.is_none()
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

                if let Some(ref sid) = custom_style_id {
                    remove_screenshot_style(live.page.as_ref(), sid).await;
                }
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
        _ => unreachable!("routed by rpc::dispatch_command"),
    }
}

pub(super) async fn dispatch_other(
    state: &DaemonState,
    session_id: String,
    cmd: Command,
) -> DispatchResult {
    match cmd {
    Command::LocatorAction {
        locator,
        action,
        timeout_ms,
        settle_mode,
    } => {
        let arc = state.get_or_create_session(&session_id).await;
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
            if let LocatorActionKind::Click { delay_ms, .. } = &action {
                if *delay_ms > playright_engine::MAX_CLICK_DELAY_MS {
                    return Err(CodedAppError::simple(
                        ErrorCode::InvalidRequest,
                        format!(
                            "click delay_ms ({delay_ms}ms) exceeds maximum allowed ({}ms)",
                            playright_engine::MAX_CLICK_DELAY_MS
                        ),
                        false,
                    ));
                }
                if *delay_ms > 0 && *delay_ms > timeout {
                    return Err(CodedAppError::simple(
                        ErrorCode::InvalidRequest,
                        format!(
                            "click delay_ms ({delay_ms}ms) exceeds action timeout ({timeout}ms)"
                        ),
                        false,
                    ));
                }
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
                | LocatorActionKind::Fill { force: true, .. }
                | LocatorActionKind::SelectOption { force: true, .. }
                | LocatorActionKind::Check { force: true, .. }
                | LocatorActionKind::Uncheck { force: true, .. }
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
            let action_position = match &action {
                LocatorActionKind::Click { position, .. }
                | LocatorActionKind::Check { position, .. }
                | LocatorActionKind::Uncheck { position, .. }
                | LocatorActionKind::Hover { position, .. }
                | LocatorActionKind::Tap { position, .. } => position.map(|p| (p.x, p.y)),
                LocatorActionKind::DragTo { source_position, .. } => {
                    source_position.map(|p| (p.x, p.y))
                }
                _ => None,
            };
            let ap = live
                .page
                .resolve_strict_locator_for_action(&locator, mode, timeout, action_position)
                .await
                .map_err(CodedAppError::from_engine)?;
            let (x, y, bnid) = action_point(ap, &locator)?;

            let navigation_mode = crate::settle::is_navigation_mode(settle_mode.as_deref());
            // Playwright waits after a click and a press only (`waitForSignalsCreatedBy`); not
            // after a dblclick (the SDK sends it with settle mode `none`), a tap, a hover or a
            // check, and never on `trial: true`.
            let signals = (navigation_mode
                && matches!(
                    action,
                    LocatorActionKind::Click { trial: false, .. } | LocatorActionKind::Press { .. }
                ))
            .then(|| live.page.navigation_signals());
            let mut should_settle = false;
            match action {
                LocatorActionKind::Click {
                    button,
                    click_count,
                    delay_ms,
                    modifiers,
                    trial,
                    ..
                } => {
                    if !trial {
                        act_on_hit_target(
                            live.page.as_ref(),
                            &locator,
                            force,
                            action_position,
                            timeout,
                            action_deadline,
                            (x, y, bnid),
                            |x, y, _| {
                                let (page, modifiers) = (&live.page, &modifiers);
                                async move {
                                    with_modifiers(page, modifiers, async {
                                        page.mouse_click_with_delay_deadline(
                                            x,
                                            y,
                                            button,
                                            click_count,
                                            delay_ms,
                                            action_deadline,
                                        )
                                        .await
                                    })
                                    .await
                                }
                            },
                        )
                        .await?;
                        should_settle = true;
                    }
                }
                LocatorActionKind::Fill { value, force } => {
                    let secret_before = if entry.flight_recorder.is_active() {
                        typed_field_is_secret(live.page.as_ref(), Some((bnid, None))).await
                    } else {
                        false
                    };
                    live.page
                        .fill_target_with_force(x, y, bnid, None, &value, true, force)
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
                LocatorActionKind::SelectOption { values, specs, .. } => {
                    let selected = live
                        .page
                        .select_options(bnid, None, &specs, &values)
                        .await
                        .map_err(CodedAppError::from_engine)?;
                    return Ok(ResponsePayload::QueryResult(serde_json::json!(selected)));
                }
                LocatorActionKind::Check { trial, .. } | LocatorActionKind::Uncheck { trial, .. } => {
                    if !trial {
                        let checked = matches!(action, LocatorActionKind::Check { .. });
                        act_on_hit_target(
                            live.page.as_ref(),
                            &locator,
                            force,
                            action_position,
                            timeout,
                            action_deadline,
                            (x, y, bnid),
                            |x, y, bnid| live.page.set_checked(x, y, bnid, None, checked),
                        )
                        .await?;
                    }
                }
                LocatorActionKind::Hover { modifiers, trial, .. } => {
                    if !trial {
                        with_modifiers(&live.page, &modifiers, async {
                            live.page.mouse_move(x, y).await
                        })
                        .await
                        .map_err(CodedAppError::from_engine)?;
                    }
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
                            action_position,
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
                LocatorActionKind::DragTo {
                    target,
                    force,
                    trial,
                    target_position,
                    ..
                } => {
                    let target_pos = target_position.map(|p| (p.x, p.y));
                    if trial {
                        let remaining_ms = action_deadline
                            .saturating_duration_since(tokio::time::Instant::now())
                            .as_millis() as u64;
                        let ap_dst = live
                            .page
                            .resolve_strict_locator_for_action(
                                &target,
                                LocatorMode::Pointer { force },
                                remaining_ms.max(1),
                                target_pos,
                            )
                            .await
                            .map_err(CodedAppError::from_engine)?;
                        match ap_dst {
                            ActionPointResult::Ready { .. } => {}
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
                                    format!(
                                        "drag target matched {count} elements: {}",
                                        target.describe()
                                    ),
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
                        }
                    } else {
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
                        let remaining_ms = action_deadline
                            .saturating_duration_since(tokio::time::Instant::now())
                            .as_millis() as u64;
                        let ap_dst = live
                            .page
                            .resolve_strict_locator_for_action(
                                &target,
                                LocatorMode::Pointer { force },
                                remaining_ms.max(1),
                                target_pos,
                            )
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

                        let synth_js = format!(
                            r#"(() => {{
                                  const srcX = {x};
                                  const srcY = {y};
                                  const dstX = {tx};
                                  const dstY = {ty};
                                  const findMarked = (root, attr) => {{
                                    if (!root) return null;
                                    if (root.hasAttribute && root.hasAttribute(attr)) return root;
                                    const kids = root.children || [];
                                    for (const c of kids) {{
                                      if (c.hasAttribute && c.hasAttribute(attr)) return c;
                                      if (c.shadowRoot) {{
                                        const sHit = findMarked(c.shadowRoot, attr);
                                        if (sHit) return sHit;
                                      }}
                                      if (c.tagName === 'IFRAME' || c.tagName === 'FRAME') {{
                                        try {{
                                          if (c.contentDocument?.documentElement) {{
                                            const fHit = findMarked(c.contentDocument.documentElement, attr);
                                            if (fHit) return fHit;
                                          }}
                                        }} catch (_) {{}}
                                      }}
                                      const sub = findMarked(c, attr);
                                      if (sub) return sub;
                                    }}
                                    return null;
                                  }};
                                  const dragSrc = findMarked(document.documentElement, 'data-__pr-drag-src');
                                  const dst = findMarked(document.documentElement, 'data-__pr-drag-dst');
                                  try {{ window.__pr_cleanup_drag_probe?.(); }} catch (_) {{}}
                                  if (window.__pr_saw_native_drop || !dragSrc || !dst) return 'native';
                                  const isDraggable = dragSrc.getAttribute && dragSrc.getAttribute('draggable') === 'true';
                                  if (!isDraggable) return 'no-draggable';
                                  const srcWin = dragSrc.ownerDocument?.defaultView || window;
                                  const dstWin = dst.ownerDocument?.defaultView || window;
                                  let dt = null;
                                  try {{ dt = new dstWin.DataTransfer(); }} catch (_) {{
                                    try {{ dt = new DataTransfer(); }} catch (_) {{}}
                                  }}
                                  if (dt) {{
                                    const store = new Map();
                                    const origSet = typeof dt.setData === 'function' ? dt.setData.bind(dt) : null;
                                    const origGet = typeof dt.getData === 'function' ? dt.getData.bind(dt) : null;
                                    const origClear = typeof dt.clearData === 'function' ? dt.clearData.bind(dt) : null;
                                    const norm = (f) => (f === 'text' ? 'text/plain' : f === 'url' ? 'text/uri-list' : String(f || ''));
                                    try {{
                                      Object.defineProperty(dt, 'setData', {{
                                        configurable: true,
                                        value: (fmt, val) => {{
                                          const k = norm(fmt);
                                          store.set(k, String(val));
                                          try {{ origSet?.(k, String(val)); }} catch (_) {{}}
                                        }}
                                      }});
                                      Object.defineProperty(dt, 'getData', {{
                                        configurable: true,
                                        value: (fmt) => {{
                                          const k = norm(fmt);
                                          const nativeVal = (() => {{ try {{ return origGet?.(k) || ''; }} catch (_) {{ return ''; }} }})();
                                          return nativeVal || store.get(k) || '';
                                        }}
                                      }});
                                      Object.defineProperty(dt, 'clearData', {{
                                        configurable: true,
                                        value: (fmt) => {{
                                          if (fmt === undefined) store.clear();
                                          else store.delete(norm(fmt));
                                          try {{ origClear?.(fmt); }} catch (_) {{}}
                                        }}
                                      }});
                                    }} catch (_) {{}}
                                  }}
                                  const fire = (el, win, type, cx, cy) => {{
                                    const Ev = win.DragEvent || win.Event;
                                    let ev;
                                    try {{
                                      ev = new Ev(type, {{
                                        bubbles: true,
                                        cancelable: true,
                                        dataTransfer: dt,
                                        clientX: cx,
                                        clientY: cy,
                                      }});
                                    }} catch (_) {{
                                      ev = new win.Event(type, {{ bubbles: true, cancelable: true }});
                                      try {{ Object.defineProperty(ev, 'dataTransfer', {{ value: dt }}); }} catch (_) {{}}
                                      try {{ Object.defineProperty(ev, 'clientX', {{ value: cx }}); }} catch (_) {{}}
                                      try {{ Object.defineProperty(ev, 'clientY', {{ value: cy }}); }} catch (_) {{}}
                                    }}
                                    return el.dispatchEvent(ev);
                                  }};
                                  fire(dragSrc, srcWin, 'dragstart', srcX, srcY);
                                  fire(dst, dstWin, 'dragenter', dstX, dstY);
                                  fire(dst, dstWin, 'dragover', dstX, dstY);
                                  fire(dst, dstWin, 'drop', dstX, dstY);
                                  fire(dragSrc, srcWin, 'dragend', dstX, dstY);
                                  return 'synthetic';
                                }})()"#
                        );
                        let _ = live.page.eval_json(&synth_js, false).await;
                        Ok(())
                    }
                    .await;
                    let _ = live.page.eval_json(cleanup_js, false).await;
                    drag_res?;
                    should_settle = true;
                    }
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
    Command::AssertLocator {
        locator,
        assertion,
        negate,
        timeout_ms,
    } => {
        let arc = state.get_or_create_session(&session_id).await;
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
                    let mut entry = TouchOnDropGuard(arc.lock().await);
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
                    let mut entry = TouchOnDropGuard(arc.lock().await);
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
                    let mut entry = TouchOnDropGuard(arc.lock().await);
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
                    let mut entry = TouchOnDropGuard(arc.lock().await);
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
                    let mut entry = TouchOnDropGuard(arc.lock().await);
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
        _ => unreachable!("routed by rpc::dispatch_command"),
    }
}
