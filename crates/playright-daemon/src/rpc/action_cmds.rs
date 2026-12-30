use std::path::PathBuf;
use std::time::Instant;

use playright_protocol::{
    ClickOpts, Command, ErrorCode, FillOpts, MouseButton, ResponsePayload, ScrollDirection,
};

use crate::recorder::RecordedActionKind;
use crate::session::{
    focused_field_is_secret, focused_field_is_secret_after_press, is_character_key,
    typed_field_is_secret, CodedAppError, DaemonState, TouchOnDropGuard,
};
use crate::settle::wait_for_smart_settle;

use super::helpers::{build_cached_capsule, displayed_url, drain_session_telemetry};
use super::DispatchResult;

pub(super) async fn handle_click(
    state: &DaemonState,
    session_id: String,
    opts: ClickOpts,
    started: Instant,
) -> DispatchResult {
    let arc = state.get_or_create_session(&session_id).await;
    let mut entry = TouchOnDropGuard(arc.lock().await);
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
            let url_after = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                live.page.current_url(),
            )
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or_else(|| url_before.clone());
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

pub(super) async fn handle_fill(
    state: &DaemonState,
    session_id: String,
    opts: FillOpts,
    started: Instant,
) -> DispatchResult {
    let arc = state.get_or_create_session(&session_id).await;
    let mut entry = TouchOnDropGuard(arc.lock().await);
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

pub(super) async fn dispatch_other(
    state: &DaemonState,
    session_id: String,
    cmd: Command,
    started: Instant,
) -> DispatchResult {
    match cmd {
    Command::Type(opts) => {
        let arc = match state.get_or_create_session_checked(&session_id).await {
            Ok(a) => a,
            Err(e) => return (Err(e), None),
        };
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
    Command::BatchDo {
        steps,
        snap,
        strict_settle,
        timeout_ms,
    } => {
        let arc = state.get_or_create_session(&session_id).await;
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
    Command::MouseMove { x, y, steps } => {
        let arc = match state.get_or_create_session_checked(&session_id).await {
            Ok(a) => a,
            Err(e) => return (Err(e), None),
        };
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
        _ => unreachable!("routed by rpc::dispatch_command"),
    }
}
