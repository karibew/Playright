use std::path::Path;

use playright_engine::CaptureOptions;
use playright_protocol::{Command, ErrorCode, ResponsePayload};
use playright_vision::{diff_webp_images_ex, prepare_screenshot_webp_frame, CropRect};

use crate::recorder::compile_exported_test;
use crate::retention::{self, Kind};
use crate::session::{CodedAppError, CodedAppErrorDetails, DaemonState};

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
