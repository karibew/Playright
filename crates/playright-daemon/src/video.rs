//! Dual-engine page video recording (#66).
//!
//! - Chromium: native CDP `Page.startScreencast` JPEG stream with immediate ack.
//! - WebKit (and fallback): throttled periodic `EnginePage::capture_frame` polling.
//! - Encoding: uses `ffmpeg` (VP8 `.webm`) when present on `PATH`, with a zero-dependency
//!   pure-Rust EBML/WebM (`V_MJPEG`) container muxer fallback so recording always produces a
//!   valid, non-empty `.webm` file even without `ffmpeg`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use playright_engine::{CaptureOptions, EnginePage};
use playright_protocol::{RecordVideoSpec, ViewportConfig};
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::{debug, warn};

const VIDEO_JPEG_QUALITY: u8 = 75;
const POLL_INTERVAL: Duration = Duration::from_millis(150);
const CAPTURE_FRAME_TIMEOUT: Duration = Duration::from_secs(2);
const FINALIZE_JOIN_TIMEOUT: Duration = Duration::from_secs(3);
const FFMPEG_ENCODE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_STORED_FRAMES: usize = 3000;
const MAX_STORED_BYTES: usize = 64 * 1024 * 1024;
const EBML_MAGIC: [u8; 4] = [0x1A, 0x45, 0xDF, 0xA3];

static VIDEO_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
pub struct RecordedFrame {
    pub jpeg_bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub timestamp_ms: u64,
}

pub struct VideoRecorder {
    output_path: PathBuf,
    target_width: u32,
    target_height: u32,
    page: Arc<dyn EnginePage>,
    uses_screencast: bool,
    stop_tx: Option<watch::Sender<bool>>,
    task: Option<JoinHandle<Vec<RecordedFrame>>>,
    finalized: bool,
}

impl VideoRecorder {
    pub fn output_path(&self) -> &Path {
        &self.output_path
    }

    pub async fn start(
        page: Arc<dyn EnginePage>,
        spec: &RecordVideoSpec,
        viewport: &ViewportConfig,
    ) -> std::io::Result<Self> {
        let dir = Path::new(&spec.dir);
        let output_path = allocate_video_path(dir)?;

        let (target_width, target_height) = match &spec.size {
            Some(sz) => (sz.width.max(2), sz.height.max(2)),
            None => (viewport.width.clamp(2, 1280), viewport.height.clamp(2, 800)),
        };

        let (stop_tx, mut stop_rx) = watch::channel(false);

        let screencast_rx = match page
            .start_screencast(target_width, target_height, VIDEO_JPEG_QUALITY)
            .await
        {
            Ok(opt) => opt,
            Err(e) => {
                debug!("start_screencast unavailable, falling back to polling: {e}");
                None
            }
        };

        let (uses_screencast, task) = if let Some(mut rx) = screencast_rx {
            let handle = tokio::spawn(async move {
                let mut frames: Vec<RecordedFrame> = Vec::new();
                let mut total_bytes: usize = 0;
                loop {
                    tokio::select! {
                        biased;
                        changed = stop_rx.changed() => {
                            if changed.is_err() || *stop_rx.borrow() {
                                break;
                            }
                        }
                        maybe_frame = rx.recv() => {
                            let Some(frame) = maybe_frame else {
                                break;
                            };
                            if frames.len() >= MAX_STORED_FRAMES
                                || total_bytes.saturating_add(frame.jpeg_bytes.len()) > MAX_STORED_BYTES
                            {
                                continue;
                            }
                            total_bytes += frame.jpeg_bytes.len();
                            frames.push(RecordedFrame {
                                jpeg_bytes: frame.jpeg_bytes,
                                width: frame.width,
                                height: frame.height,
                                timestamp_ms: frame.timestamp_ms,
                            });
                        }
                    }
                }
                // Drain any frames already queued before stop.
                while let Ok(frame) = rx.try_recv() {
                    if frames.len() >= MAX_STORED_FRAMES
                        || total_bytes.saturating_add(frame.jpeg_bytes.len()) > MAX_STORED_BYTES
                    {
                        break;
                    }
                    total_bytes += frame.jpeg_bytes.len();
                    frames.push(RecordedFrame {
                        jpeg_bytes: frame.jpeg_bytes,
                        width: frame.width,
                        height: frame.height,
                        timestamp_ms: frame.timestamp_ms,
                    });
                }
                frames
            });
            (true, handle)
        } else {
            let poll_page = Arc::clone(&page);
            let handle = tokio::spawn(async move {
                let mut frames: Vec<RecordedFrame> = Vec::new();
                let mut total_bytes: usize = 0;
                let started = Instant::now();
                loop {
                    if *stop_rx.borrow() {
                        break;
                    }
                    if frames.len() < MAX_STORED_FRAMES && total_bytes < MAX_STORED_BYTES {
                        let capture_res = tokio::time::timeout(
                            CAPTURE_FRAME_TIMEOUT,
                            poll_page.capture_frame(CaptureOptions::default()),
                        )
                        .await;
                        if let Ok(Ok(captured)) = capture_res {
                            let ts = started.elapsed().as_millis() as u64;
                            let encoded = tokio::task::spawn_blocking(move || {
                                playright_vision::encode_video_frame_jpeg(
                                    &captured,
                                    target_width,
                                    target_height,
                                    VIDEO_JPEG_QUALITY,
                                )
                            })
                            .await;
                            if let Ok(Ok((jpeg_bytes, width, height))) = encoded {
                                if total_bytes.saturating_add(jpeg_bytes.len()) <= MAX_STORED_BYTES
                                {
                                    total_bytes += jpeg_bytes.len();
                                    frames.push(RecordedFrame {
                                        jpeg_bytes,
                                        width,
                                        height,
                                        timestamp_ms: ts,
                                    });
                                }
                            }
                        }
                    }
                    tokio::select! {
                        biased;
                        changed = stop_rx.changed() => {
                            if changed.is_err() || *stop_rx.borrow() {
                                break;
                            }
                        }
                        _ = tokio::time::sleep(POLL_INTERVAL) => {}
                    }
                }
                frames
            });
            (false, handle)
        };

        Ok(Self {
            output_path,
            target_width,
            target_height,
            page,
            uses_screencast,
            stop_tx: Some(stop_tx),
            task: Some(task),
            finalized: false,
        })
    }

    /// Stops frame capture and writes the finalized `.webm` file to `output_path`.
    /// Idempotent: calling multiple times returns the same path without re-encoding.
    pub async fn finalize(&mut self) -> PathBuf {
        if self.finalized {
            return self.output_path.clone();
        }
        self.finalized = true;

        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(true);
        }
        if self.uses_screencast {
            let _ = self.page.stop_screencast().await;
        }

        let mut frames = if let Some(handle) = self.task.take() {
            let abort_handle = handle.abort_handle();
            match tokio::time::timeout(FINALIZE_JOIN_TIMEOUT, handle).await {
                Ok(Ok(f)) => f,
                Ok(Err(_)) => Vec::new(),
                Err(_) => {
                    abort_handle.abort();
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };

        // Ensure at least one real frame if the page closed before screencast/poll delivered one.
        if frames.is_empty() {
            let tw = self.target_width;
            let th = self.target_height;
            if let Ok(Ok(captured)) = tokio::time::timeout(
                CAPTURE_FRAME_TIMEOUT,
                self.page.capture_frame(CaptureOptions::default()),
            )
            .await
            {
                if let Ok(Ok((jpeg_bytes, width, height))) = tokio::task::spawn_blocking(move || {
                    playright_vision::encode_video_frame_jpeg(
                        &captured,
                        tw,
                        th,
                        VIDEO_JPEG_QUALITY,
                    )
                })
                .await
                {
                    frames.push(RecordedFrame {
                        jpeg_bytes,
                        width,
                        height,
                        timestamp_ms: 0,
                    });
                }
            }
        }

        if frames.is_empty() {
            let tw = self.target_width;
            let th = self.target_height;
            if let Ok(Ok(jpeg_bytes)) = tokio::task::spawn_blocking(move || {
                playright_vision::encode_solid_jpeg(tw, th, VIDEO_JPEG_QUALITY)
            })
            .await
            {
                frames.push(RecordedFrame {
                    jpeg_bytes,
                    width: tw,
                    height: th,
                    timestamp_ms: 0,
                });
            }
        }

        let out_path = self.output_path.clone();
        let default_w = self.target_width;
        let default_h = self.target_height;
        let write_res = tokio::task::spawn_blocking(move || {
            write_video_file(&frames, &out_path, default_w, default_h)
        })
        .await;
        if let Err(e) = write_res {
            warn!("video encoding task panicked: {e}");
        } else if let Ok(Err(e)) = write_res {
            warn!("failed to write video file {}: {e}", self.output_path.display());
        }

        self.output_path.clone()
    }
}

impl Drop for VideoRecorder {
    fn drop(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(true);
        }
        if let Some(handle) = self.task.take() {
            handle.abort();
        }
    }
}

fn allocate_video_path(dir: &Path) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let seq = VIDEO_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let mut hasher = Sha256::new();
    hasher.update(pid.to_le_bytes());
    hasher.update(seq.to_le_bytes());
    hasher.update(nanos.to_le_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(32);
    for b in digest.iter().take(16) {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(dir.join(format!("{hex}.webm")))
}

fn write_video_file(
    frames: &[RecordedFrame],
    output_path: &Path,
    default_w: u32,
    default_h: u32,
) -> std::io::Result<()> {
    if let Some(parent) = output_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    if encode_with_ffmpeg(frames, output_path) {
        return Ok(());
    }

    let bytes = encode_ebml_mjpeg_webm(frames, default_w, default_h);
    let tmp = output_path.with_extension("webm.tmp");
    std::fs::write(&tmp, &bytes)?;
    std::fs::rename(&tmp, output_path)?;
    Ok(())
}

/// Attempts to transcode captured JPEG frames into a VP8 `.webm` via `ffmpeg` on `PATH`.
/// Returns `true` only if `ffmpeg` exited cleanly and produced a non-empty EBML/WebM file.
fn encode_with_ffmpeg(frames: &[RecordedFrame], output_path: &Path) -> bool {
    if frames.is_empty() {
        return false;
    }

    let fps = estimate_fps(frames);
    let fps_str = format!("{fps:.2}");
    let tmp_path = output_path.with_extension("webm.tmp");
    let raw_out = if tmp_path.is_absolute() {
        tmp_path.to_string_lossy().to_string()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(&tmp_path))
            .unwrap_or_else(|_| tmp_path.clone())
            .to_string_lossy()
            .to_string()
    };
    let out_str = if raw_out.starts_with('-') {
        format!("./{raw_out}")
    } else {
        raw_out
    };

    let mut child = match StdCommand::new("ffmpeg")
        .args([
            "-y",
            "-loglevel",
            "error",
            "-f",
            "image2pipe",
            "-vcodec",
            "mjpeg",
            "-framerate",
            &fps_str,
            "-i",
            "pipe:0",
            "-vf",
            "scale=trunc(iw/2)*2:trunc(ih/2)*2",
            "-c:v",
            "libvpx",
            "-b:v",
            "1M",
            "-pix_fmt",
            "yuv420p",
            "-deadline",
            "realtime",
            "-cpu-used",
            "8",
            "-f",
            "webm",
            &out_str,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return false,
    };

    if let Some(mut stdin) = child.stdin.take() {
        for frame in frames {
            if stdin.write_all(&frame.jpeg_bytes).is_err() {
                break;
            }
        }
        // Single-frame streams benefit from a duplicate frame so libvpx emits a non-zero duration.
        if frames.len() == 1 {
            let _ = stdin.write_all(&frames[0].jpeg_bytes);
        }
        let _ = stdin.flush();
    }

    let deadline = Instant::now() + FFMPEG_ENCODE_TIMEOUT;
    let ok = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break false;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
        }
    };
    if !ok {
        let _ = std::fs::remove_file(&tmp_path);
        return false;
    }

    match std::fs::read(&tmp_path) {
        Ok(data) if data.len() >= 16 && data[..4] == EBML_MAGIC => {
            if std::fs::rename(&tmp_path, output_path).is_ok() {
                true
            } else {
                let _ = std::fs::remove_file(&tmp_path);
                false
            }
        }
        _ => {
            let _ = std::fs::remove_file(&tmp_path);
            false
        }
    }
}

fn estimate_fps(frames: &[RecordedFrame]) -> f64 {
    if frames.len() < 2 {
        return 5.0;
    }
    let first = frames.first().map(|f| f.timestamp_ms).unwrap_or(0);
    let last = frames.last().map(|f| f.timestamp_ms).unwrap_or(0);
    let span_ms = last.saturating_sub(first);
    if span_ms == 0 {
        return 5.0;
    }
    let raw = ((frames.len() - 1) as f64) * 1000.0 / (span_ms as f64);
    raw.clamp(1.0, 30.0)
}

/// Pure-Rust EBML / WebM container muxer storing MJPEG keyframes (`CodecID = V_MJPEG`).
/// Produces a spec-compliant EBML (`0x1A 0x45 0xDF 0xA3`) `webm` file with valid Segment,
/// Info, Tracks, Cluster, and SimpleBlock elements and zero external dependencies.
pub fn encode_ebml_mjpeg_webm(
    frames: &[RecordedFrame],
    default_w: u32,
    default_h: u32,
) -> Vec<u8> {
    let (width, height) = frames
        .first()
        .map(|f| (f.width.max(1), f.height.max(1)))
        .unwrap_or((default_w.max(1), default_h.max(1)));

    let base_ts = frames.first().map(|f| f.timestamp_ms).unwrap_or(0);
    let mut norm_ts: Vec<u64> = Vec::with_capacity(frames.len());
    let mut prev_ts = 0u64;
    for f in frames {
        let ts = f.timestamp_ms.saturating_sub(base_ts).max(prev_ts);
        norm_ts.push(ts);
        prev_ts = ts;
    }
    let duration_ms = norm_ts.last().copied().unwrap_or(0).saturating_add(100) as f64;

    // 1. EBML Header
    let mut ebml_body = Vec::with_capacity(64);
    push_ebml_uint(&mut ebml_body, &[0x42, 0x86], 1); // EBMLVersion
    push_ebml_uint(&mut ebml_body, &[0x42, 0xF7], 1); // EBMLReadVersion
    push_ebml_uint(&mut ebml_body, &[0x42, 0xF2], 4); // EBMLMaxIDLength
    push_ebml_uint(&mut ebml_body, &[0x42, 0xF3], 8); // EBMLMaxSizeLength
    push_ebml_str(&mut ebml_body, &[0x42, 0x82], "webm"); // DocType
    push_ebml_uint(&mut ebml_body, &[0x42, 0x87], 2); // DocTypeVersion
    push_ebml_uint(&mut ebml_body, &[0x42, 0x85], 2); // DocTypeReadVersion

    // 2. Segment Info
    let mut info_body = Vec::with_capacity(64);
    push_ebml_uint(&mut info_body, &[0x2A, 0xD7, 0xB1], 1_000_000); // TimestampScale = 1ms
    push_ebml_str(&mut info_body, &[0x4D, 0x80], "PlayRight"); // MuxingApp
    push_ebml_str(&mut info_body, &[0x57, 0x41], "PlayRight"); // WritingApp
    push_ebml_f64(&mut info_body, &[0x44, 0x89], duration_ms); // Duration

    // 3. Tracks -> TrackEntry -> Video
    let mut video_body = Vec::with_capacity(16);
    push_ebml_uint(&mut video_body, &[0xB0], u64::from(width)); // PixelWidth
    push_ebml_uint(&mut video_body, &[0xBA], u64::from(height)); // PixelHeight

    let mut track_entry = Vec::with_capacity(64);
    push_ebml_uint(&mut track_entry, &[0xD7], 1); // TrackNumber
    push_ebml_uint(&mut track_entry, &[0x73, 0xC5], 1); // TrackUID
    push_ebml_uint(&mut track_entry, &[0x83], 1); // TrackType = video
    push_ebml_str(&mut track_entry, &[0x86], "V_MJPEG"); // CodecID
    push_ebml_elem(&mut track_entry, &[0xE0], &video_body); // Video

    let mut tracks_body = Vec::with_capacity(track_entry.len() + 8);
    push_ebml_elem(&mut tracks_body, &[0xAE], &track_entry); // TrackEntry

    // 4. Clusters
    let est_frames_bytes: usize = frames.iter().map(|f| f.jpeg_bytes.len() + 16).sum();
    let mut segment_body = Vec::with_capacity(info_body.len() + tracks_body.len() + est_frames_bytes + 64);
    push_ebml_elem(&mut segment_body, &[0x15, 0x49, 0xA9, 0x66], &info_body); // Info
    push_ebml_elem(&mut segment_body, &[0x16, 0x54, 0xAE, 0x6B], &tracks_body); // Tracks

    let mut idx = 0;
    while idx < frames.len() {
        let cluster_ts = norm_ts[idx];
        let mut cluster_body = Vec::new();
        push_ebml_uint(&mut cluster_body, &[0xE7], cluster_ts); // Cluster Timestamp

        while idx < frames.len() {
            let rel_ts = norm_ts[idx].saturating_sub(cluster_ts);
            if rel_ts > 30_000 {
                break;
            }
            let frame = &frames[idx];
            let mut block = Vec::with_capacity(4 + frame.jpeg_bytes.len());
            block.push(0x81); // Track 1 VINT
            block.extend_from_slice(&(rel_ts as i16).to_be_bytes());
            block.push(0x80); // Keyframe flag
            block.extend_from_slice(&frame.jpeg_bytes);
            push_ebml_elem(&mut cluster_body, &[0xA3], &block); // SimpleBlock
            idx += 1;
        }

        push_ebml_elem(&mut segment_body, &[0x1F, 0x43, 0xB6, 0x75], &cluster_body); // Cluster
    }

    let mut out = Vec::with_capacity(ebml_body.len() + segment_body.len() + 32);
    push_ebml_elem(&mut out, &EBML_MAGIC, &ebml_body);
    push_ebml_elem(&mut out, &[0x18, 0x53, 0x80, 0x67], &segment_body); // Segment
    out
}

fn push_ebml_elem(out: &mut Vec<u8>, id: &[u8], payload: &[u8]) {
    out.extend_from_slice(id);
    push_ebml_vint_size(out, payload.len() as u64);
    out.extend_from_slice(payload);
}

fn push_ebml_vint_size(out: &mut Vec<u8>, len: u64) {
    if len <= 0x7E {
        out.push(0x80 | (len as u8));
    } else if len <= 0x3FFE {
        out.extend_from_slice(&(0x4000u16 | (len as u16)).to_be_bytes());
    } else if len <= 0x1F_FFFE {
        let v = 0x20_0000u32 | (len as u32);
        out.push((v >> 16) as u8);
        out.push((v >> 8) as u8);
        out.push(v as u8);
    } else if len <= 0x0FFF_FFFE {
        out.extend_from_slice(&(0x1000_0000u32 | (len as u32)).to_be_bytes());
    } else {
        out.extend_from_slice(&(0x0100_0000_0000_0000u64 | len).to_be_bytes());
    }
}

fn push_ebml_uint(out: &mut Vec<u8>, id: &[u8], val: u64) {
    if val == 0 {
        push_ebml_elem(out, id, &[0]);
        return;
    }
    let be = val.to_be_bytes();
    let first_non_zero = be.iter().position(|&b| b != 0).unwrap_or(7);
    push_ebml_elem(out, id, &be[first_non_zero..]);
}

fn push_ebml_str(out: &mut Vec<u8>, id: &[u8], s: &str) {
    push_ebml_elem(out, id, s.as_bytes());
}

fn push_ebml_f64(out: &mut Vec<u8>, id: &[u8], val: f64) {
    push_ebml_elem(out, id, &val.to_be_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ebml_mjpeg_muxer_produces_valid_webm_header_and_clusters() {
        let fake_jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0xFF, 0xD9];
        let frames = vec![
            RecordedFrame {
                jpeg_bytes: fake_jpeg.clone(),
                width: 640,
                height: 480,
                timestamp_ms: 1000,
            },
            RecordedFrame {
                jpeg_bytes: fake_jpeg.clone(),
                width: 640,
                height: 480,
                timestamp_ms: 1200,
            },
            RecordedFrame {
                jpeg_bytes: fake_jpeg,
                width: 640,
                height: 480,
                timestamp_ms: 35_000, // Forces a second Cluster (> 30s delta)
            },
        ];

        let bytes = encode_ebml_mjpeg_webm(&frames, 640, 480);
        assert!(bytes.len() > 80);
        // Starts with EBML magic bytes
        assert_eq!(&bytes[..4], &EBML_MAGIC);
        // Contains "webm" DocType and "V_MJPEG" CodecID
        assert!(bytes.windows(4).any(|w| w == b"webm"));
        assert!(bytes.windows(7).any(|w| w == b"V_MJPEG"));
        // Contains Segment element ID
        assert!(bytes.windows(4).any(|w| w == [0x18, 0x53, 0x80, 0x67]));
        // Contains two Cluster element IDs
        let cluster_count = bytes
            .windows(4)
            .filter(|w| *w == [0x1F, 0x43, 0xB6, 0x75])
            .count();
        assert_eq!(cluster_count, 2);
    }

    #[test]
    fn vint_size_encodes_boundary_lengths() {
        let mut buf = Vec::new();
        push_ebml_vint_size(&mut buf, 0);
        assert_eq!(buf, vec![0x80]);

        buf.clear();
        push_ebml_vint_size(&mut buf, 126);
        assert_eq!(buf, vec![0xFE]);

        buf.clear();
        push_ebml_vint_size(&mut buf, 127);
        assert_eq!(buf, vec![0x40, 0x7F]);
    }
}
