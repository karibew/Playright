use std::path::Path;

use playright_engine::CaptureOptions;
use playright_protocol::{
    Command, ErrorCode, ResponsePayload, ScreenshotCaret, ScreenshotScale,
    MAX_SCREENSHOT_STYLE_BYTES,
};
use playright_vision::{
    diff_images_ex, parse_css_color, prepare_screenshot_encoded_frame, CropRect,
    ScreenshotEncoding, DEFAULT_MASK_COLOR,
};

use crate::recorder::compile_exported_test;
use crate::retention::{self, Kind};
use crate::session::{CodedAppError, CodedAppErrorDetails, DaemonState, TouchOnDropGuard};

use super::helpers::{inject_screenshot_style, next_screenshot_style_id, remove_screenshot_style};
use super::DispatchResult;

pub(super) async fn dispatch(
    state: &DaemonState,
    session_id: String,
    cmd: Command,
) -> DispatchResult {
    match cmd {
    Command::EmulateMedia {
        media,
        color_scheme,
        reduced_motion,
        forced_colors,
        contrast,
    } => {
        let arc = state.get_or_create_session(&session_id).await;
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
        let mut entry = TouchOnDropGuard(arc.lock().await);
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
        clip,
        style,
        omit_background,
        mask_color,
        caret,
        scale,
        save_artifacts,
    } => {
        let arc = state.get_or_create_session(&session_id).await;
        let mut entry = TouchOnDropGuard(arc.lock().await);
        let res = async {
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
                if css.len() > MAX_SCREENSHOT_STYLE_BYTES {
                    return Err(CodedAppError::simple(
                        ErrorCode::InvalidRequest,
                        format!(
                            "screenshot style exceeds maximum size of {MAX_SCREENSHOT_STYLE_BYTES} bytes"
                        ),
                        false,
                    ));
                }
            }
            let parsed_mask_color = match mask_color.as_deref() {
                Some(color) => parse_css_color(color).map_err(|e| {
                    CodedAppError::simple(ErrorCode::InvalidRequest, e.to_string(), false)
                })?,
                None => DEFAULT_MASK_COLOR,
            };

            let _ = state.ensure_session_hot(&mut entry, None, None, None, false).await?;
            let live = entry.live.as_ref().unwrap();
            let _ = tokio::time::timeout(
                std::time::Duration::from_millis(1_500),
                live.page.eval_json("document.fonts.ready", true),
            )
            .await;

            let hide_caret = caret == ScreenshotCaret::Hide;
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

            let capture_result: Result<
                (Option<CropRect>, Vec<CropRect>, playright_engine::CapturedFrame),
                CodedAppError,
            > = async {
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
                        omit_background,
                    })
                    .await
                    .map_err(CodedAppError::from_engine)?;

                Ok((crop, masks, raw_frame))
            }
            .await;

            // Guaranteed DOM cleanup on ALL paths (including locator not visible / capture errors).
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

            let (crop, masks, raw_frame) = capture_result?;
            let css_scale = scale == ScreenshotScale::Css;
            let use_png = baseline_path.to_ascii_lowercase().ends_with(".png");
            let encoding = if use_png {
                ScreenshotEncoding::Png
            } else {
                ScreenshotEncoding::Webp
            };

            let paths_clone = state.paths.clone();
            let (match_res, written_bytes) = tokio::task::spawn_blocking(move || {
                let mut written: u64 = 0;
                let actual = prepare_screenshot_encoded_frame(
                    &raw_frame,
                    crop,
                    &masks,
                    parsed_mask_color,
                    css_scale,
                    encoding,
                )
                .map_err(|e| {
                    CodedAppError::simple(ErrorCode::EngineUnavailable, e.to_string(), false)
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
                        playwright_baseline = Some(png);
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
                    std::fs::write(baseline, &actual.bytes).map_err(|e| {
                        CodedAppError::simple(
                            ErrorCode::InvalidRequest,
                            format!("failed to write baseline {baseline_path}: {e}"),
                            false,
                        )
                    })?;
                    written = written.saturating_add(actual.bytes.len() as u64);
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
                    if !save_artifacts {
                        return None;
                    }
                    written = written.saturating_add(bytes.len() as u64);
                    retention::artifact(&paths_clone, Kind::Results, &art_dir.join(name), bytes)
                        .ok()
                        .map(|p| p.to_string_lossy().into_owned())
                };
                let expected_ext = if expected_bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
                    "png"
                } else {
                    "webp"
                };
                let actual_ext = if use_png { "png" } else { "webp" };

                let res = match diff_images_ex(
                    &expected_bytes,
                    &actual.bytes,
                    threshold,
                    false,
                    false,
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
                            if save_artifacts {
                                let _ = std::fs::create_dir_all(art_dir);
                            }
                            let expected_out =
                                save(&format!("expected.{expected_ext}"), &expected_bytes);
                            let actual_out = save(&format!("actual.{actual_ext}"), &actual.bytes);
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
                        if save_artifacts {
                            let _ = std::fs::create_dir_all(art_dir);
                        }
                        let expected_out =
                            save(&format!("expected.{expected_ext}"), &expected_bytes);
                        let actual_out = save(&format!("actual.{actual_ext}"), &actual.bytes);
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
    Command::ExportTest {
        output_path,
        test_name,
        include_assertions,
    } => {
        let arc = state.get_or_create_session(&session_id).await;
        let entry = TouchOnDropGuard(arc.lock().await);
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
        _ => unreachable!("routed by rpc::dispatch_command"),
    }
}
