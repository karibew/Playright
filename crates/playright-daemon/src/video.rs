//! Dual-engine page video recording (#66, #243).
//!
//! - Chromium: native CDP `Page.startScreencast` JPEG stream with immediate ack.
//! - WebKit (and fallback): throttled periodic `EnginePage::capture_frame` polling.
//! - Storage: captured JPEG frames stream sequentially to a `0600`-permissioned temporary disk
//!   spool inside a `0700` private scratch directory tracked under `retention-v1`, keeping per-tab
//!   in-RAM buffering well under `512 KiB` (`< 4 MiB` across 8 workers) during both capture and
//!   finalization.
//! - Encoding: streams frames one-by-one from the disk spool into `ffmpeg` (VP8 `.webm`) when
//!   present on `PATH`, with a streaming zero-dependency pure-Rust EBML/WebM (`V_MJPEG`) container
//!   muxer fallback so recording always produces a valid, non-empty `.webm` file without `ffmpeg`.

use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::mem::ManuallyDrop;
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use playright_engine::{CaptureOptions, EnginePage};
use playright_protocol::{RecordVideoSpec, ViewportConfig};
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use crate::config::RuntimePaths;
use crate::retention::{self, Kind, ScratchDir};

const VIDEO_JPEG_QUALITY: u8 = 75;
const POLL_INTERVAL: Duration = Duration::from_millis(150);
const CAPTURE_FRAME_TIMEOUT: Duration = Duration::from_secs(2);
const FINALIZE_JOIN_TIMEOUT: Duration = Duration::from_secs(3);
const FFMPEG_ENCODE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_STORED_FRAMES: usize = 3000;
const MAX_STORED_BYTES: usize = 64 * 1024 * 1024;
const SPOOL_IO_BUF_BYTES: usize = 32 * 1024;
const SPOOL_RECORD_MAGIC: [u8; 4] = *b"PRVF";
const SPOOL_RECORD_HEADER_BYTES: usize = 24;
const EBML_MAGIC: [u8; 4] = [0x1A, 0x45, 0xDF, 0xA3];

static VIDEO_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
pub struct RecordedFrame {
    pub jpeg_bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub timestamp_ms: u64,
}

/// Compact 32-byte in-memory index entry pointing to a single JPEG frame inside `frames.spool`.
/// Even at `MAX_STORED_FRAMES` (3,000 frames), the entire index uses `<= 96 KiB` of RAM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SpoolFrameMeta {
    jpeg_offset: u64,
    jpeg_len: u32,
    width: u32,
    height: u32,
    timestamp_ms: u64,
}

/// RAII cleanup guard that unlinks `frames.spool`, discards the `retention-v1` `Kind::Temp`
/// ownership receipt, and removes the private `0700` spool directory on `finalize()` or `Drop`.
struct SpoolCleanupGuard {
    retention_paths: Option<RuntimePaths>,
    dir_path: PathBuf,
    spool_path: PathBuf,
    cleaned: AtomicBool,
}

impl SpoolCleanupGuard {
    fn cleanup(&self) {
        if self.cleaned.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = std::fs::remove_file(&self.spool_path);
        if let Some(ref paths) = self.retention_paths {
            retention::discard(paths, &self.dir_path, Kind::Temp);
        }
        let _ = std::fs::remove_dir_all(&self.dir_path);
    }
}

impl Drop for SpoolCleanupGuard {
    fn drop(&mut self) {
        self.cleanup();
    }
}

/// Sequential append-only disk spool writer with a fixed `32 KiB` I/O buffer and compact frame
/// index (`< 128 KiB` worst-case heap retention per tab).
struct FrameSpoolWriter {
    writer: BufWriter<File>,
    cursor: u64,
    stored_jpeg_bytes: usize,
    metas: Vec<SpoolFrameMeta>,
}

struct FinishedSpool {
    file: File,
    metas: Vec<SpoolFrameMeta>,
}

impl FrameSpoolWriter {
    fn create(
        fallback_parent: &Path,
        explicit_runtime_paths: Option<RuntimePaths>,
    ) -> std::io::Result<(Self, Arc<SpoolCleanupGuard>)> {
        let resolved_paths = explicit_runtime_paths.or_else(|| RuntimePaths::resolve().ok());
        let (retention_paths, dir_path) = match resolved_paths {
            Some(paths) => match create_retention_spool_dir(&paths) {
                Ok(dir) => (Some(paths), dir),
                Err(_) => (None, create_fallback_private_spool_dir(fallback_parent)?),
            },
            None => (None, create_fallback_private_spool_dir(fallback_parent)?),
        };

        let spool_path = dir_path.join("frames.spool");
        let guard = Arc::new(SpoolCleanupGuard {
            retention_paths,
            dir_path,
            spool_path: spool_path.clone(),
            cleaned: AtomicBool::new(false),
        });

        let file = open_new_private_spool_file(&spool_path)?;
        let writer = Self {
            writer: BufWriter::with_capacity(SPOOL_IO_BUF_BYTES, file),
            cursor: 0,
            stored_jpeg_bytes: 0,
            metas: Vec::with_capacity(64),
        };
        Ok((writer, guard))
    }

    fn can_accept_more(&self) -> bool {
        self.metas.len() < MAX_STORED_FRAMES && self.stored_jpeg_bytes < MAX_STORED_BYTES
    }

    fn append_frame(
        &mut self,
        jpeg_bytes: &[u8],
        width: u32,
        height: u32,
        timestamp_ms: u64,
    ) -> std::io::Result<bool> {
        if self.metas.len() >= MAX_STORED_FRAMES
            || self.stored_jpeg_bytes.saturating_add(jpeg_bytes.len()) > MAX_STORED_BYTES
        {
            return Ok(false);
        }
        let Ok(jpeg_len) = u32::try_from(jpeg_bytes.len()) else {
            return Ok(false);
        };

        // Self-describing 24-byte record header:
        // [magic: 4B "PRVF"][timestamp_ms: u64 LE][width: u32 LE][height: u32 LE][jpeg_len: u32 LE]
        let mut header = [0u8; SPOOL_RECORD_HEADER_BYTES];
        header[0..4].copy_from_slice(&SPOOL_RECORD_MAGIC);
        header[4..12].copy_from_slice(&timestamp_ms.to_le_bytes());
        header[12..16].copy_from_slice(&width.to_le_bytes());
        header[16..20].copy_from_slice(&height.to_le_bytes());
        header[20..24].copy_from_slice(&jpeg_len.to_le_bytes());

        self.writer.write_all(&header)?;
        self.writer.write_all(jpeg_bytes)?;

        let jpeg_offset = self.cursor + (SPOOL_RECORD_HEADER_BYTES as u64);
        self.cursor = jpeg_offset + u64::from(jpeg_len);
        self.stored_jpeg_bytes += jpeg_bytes.len();
        self.metas.push(SpoolFrameMeta {
            jpeg_offset,
            jpeg_len,
            width,
            height,
            timestamp_ms,
        });
        Ok(true)
    }

    #[cfg(test)]
    fn retained_heap_bytes(&self) -> usize {
        self.writer.capacity() + self.metas.capacity() * std::mem::size_of::<SpoolFrameMeta>()
    }

    fn finish(mut self) -> std::io::Result<FinishedSpool> {
        self.writer.flush()?;
        let file = self
            .writer
            .into_inner()
            .map_err(std::io::IntoInnerError::into_error)?;
        Ok(FinishedSpool {
            file,
            metas: self.metas,
        })
    }
}

fn create_retention_spool_dir(paths: &RuntimePaths) -> std::io::Result<PathBuf> {
    ensure_private_dir_exists(&paths.runtime_dir)?;
    let mut scratch = ManuallyDrop::new(ScratchDir::new(paths, &paths.runtime_dir)?);
    Ok(std::mem::take(&mut scratch.path))
}

fn ensure_private_dir_exists(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        match std::fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(dir)
        {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            Err(e) => Err(e),
        }
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

fn create_fallback_private_spool_dir(parent: &Path) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(parent)?;
    let seq = VIDEO_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir_path = parent.join(format!(
        ".pr-video-spool-{}-{seq}-{nanos:x}",
        std::process::id()
    ));
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(&dir_path)?;
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir(&dir_path)?;
    }
    Ok(dir_path)
}

fn open_new_private_spool_file(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    opts.open(path)
}

/// Recovers any complete `PRVF`-framed records already flushed to `spool_path` if the background
/// capture task timed out or panicked during shutdown.
fn recover_flushed_spool(spool_path: &Path) -> std::io::Result<FinishedSpool> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = opts.open(spool_path)?;
    let file_len = file.metadata()?.len();
    let mut metas = Vec::new();
    let mut pos = 0u64;
    let mut header = [0u8; SPOOL_RECORD_HEADER_BYTES];

    while pos + (SPOOL_RECORD_HEADER_BYTES as u64) <= file_len && metas.len() < MAX_STORED_FRAMES {
        file.seek(SeekFrom::Start(pos))?;
        if file.read_exact(&mut header).is_err() || header[0..4] != SPOOL_RECORD_MAGIC {
            break;
        }
        let timestamp_ms = u64::from_le_bytes(header[4..12].try_into().unwrap_or([0; 8]));
        let width = u32::from_le_bytes(header[12..16].try_into().unwrap_or([0; 4]));
        let height = u32::from_le_bytes(header[16..20].try_into().unwrap_or([0; 4]));
        let jpeg_len = u32::from_le_bytes(header[20..24].try_into().unwrap_or([0; 4]));
        let jpeg_offset = pos + (SPOOL_RECORD_HEADER_BYTES as u64);
        let next_pos = jpeg_offset.saturating_add(u64::from(jpeg_len));
        if next_pos > file_len {
            break;
        }
        metas.push(SpoolFrameMeta {
            jpeg_offset,
            jpeg_len,
            width,
            height,
            timestamp_ms,
        });
        pos = next_pos;
    }

    // Truncate any partial trailing record so fallback append starts on a clean boundary.
    if pos < file_len {
        let _ = file.set_len(pos);
    }
    file.seek(SeekFrom::End(0))?;
    Ok(FinishedSpool { file, metas })
}

fn append_single_fallback_frame(
    spool: &mut FinishedSpool,
    jpeg_bytes: &[u8],
    width: u32,
    height: u32,
) -> std::io::Result<()> {
    let Ok(jpeg_len) = u32::try_from(jpeg_bytes.len()) else {
        return Ok(());
    };
    let start_pos = spool.file.seek(SeekFrom::End(0))?;
    let mut header = [0u8; SPOOL_RECORD_HEADER_BYTES];
    header[0..4].copy_from_slice(&SPOOL_RECORD_MAGIC);
    header[4..12].copy_from_slice(&0u64.to_le_bytes());
    header[12..16].copy_from_slice(&width.to_le_bytes());
    header[16..20].copy_from_slice(&height.to_le_bytes());
    header[20..24].copy_from_slice(&jpeg_len.to_le_bytes());
    spool.file.write_all(&header)?;
    spool.file.write_all(jpeg_bytes)?;
    spool.file.flush()?;
    spool.metas.push(SpoolFrameMeta {
        jpeg_offset: start_pos + (SPOOL_RECORD_HEADER_BYTES as u64),
        jpeg_len,
        width,
        height,
        timestamp_ms: 0,
    });
    Ok(())
}

fn read_spooled_jpeg<'a>(
    file: &mut File,
    meta: &SpoolFrameMeta,
    scratch: &'a mut Vec<u8>,
) -> std::io::Result<&'a [u8]> {
    let len = meta.jpeg_len as usize;
    file.seek(SeekFrom::Start(meta.jpeg_offset))?;
    scratch.resize(len, 0);
    file.read_exact(&mut scratch[..len])?;
    Ok(&scratch[..len])
}

pub struct VideoRecorder {
    output_path: PathBuf,
    target_width: u32,
    target_height: u32,
    page: Option<Arc<dyn EnginePage>>,
    uses_screencast: bool,
    stop_tx: Option<watch::Sender<bool>>,
    task: Option<JoinHandle<std::io::Result<FinishedSpool>>>,
    spool_guard: Option<Arc<SpoolCleanupGuard>>,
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
        Box::pin(Self::start_inner(page, spec, viewport)).await
    }

    async fn start_inner(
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

        let (spool_writer, spool_guard) = FrameSpoolWriter::create(dir, None)?;
        let task_spool_guard = Arc::clone(&spool_guard);

        let (stop_tx, stop_rx) = watch::channel(false);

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

        let (uses_screencast, task) = if let Some(rx) = screencast_rx {
            let handle =
                spawn_screencast_spool_task(rx, stop_rx, spool_writer, task_spool_guard);
            (true, handle)
        } else {
            let poll_page = Arc::clone(&page);
            let mut stop_rx = stop_rx;
            let mut spool_writer = spool_writer;
            let handle = tokio::spawn(async move {
                let _keep_spool_alive = task_spool_guard;
                let started = Instant::now();
                loop {
                    if *stop_rx.borrow() {
                        break;
                    }
                    if spool_writer.can_accept_more() {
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
                                let _ = spool_writer.append_frame(&jpeg_bytes, width, height, ts);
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
                spool_writer.finish()
            });
            (false, handle)
        };

        Ok(Self {
            output_path,
            target_width,
            target_height,
            page: Some(page),
            uses_screencast,
            stop_tx: Some(stop_tx),
            task: Some(task),
            spool_guard: Some(spool_guard),
            finalized: false,
        })
    }

    #[cfg(test)]
    fn start_for_test_screencast(
        rx: tokio::sync::mpsc::Receiver<playright_engine::ScreencastFrame>,
        spec: &RecordVideoSpec,
        viewport: &ViewportConfig,
        runtime_paths: RuntimePaths,
    ) -> std::io::Result<Self> {
        let dir = Path::new(&spec.dir);
        let output_path = allocate_video_path(dir)?;
        let (target_width, target_height) = match &spec.size {
            Some(sz) => (sz.width.max(2), sz.height.max(2)),
            None => (viewport.width.clamp(2, 1280), viewport.height.clamp(2, 800)),
        };
        let (spool_writer, spool_guard) = FrameSpoolWriter::create(dir, Some(runtime_paths))?;
        let task_spool_guard = Arc::clone(&spool_guard);
        let (stop_tx, stop_rx) = watch::channel(false);
        let handle = spawn_screencast_spool_task(rx, stop_rx, spool_writer, task_spool_guard);
        Ok(Self {
            output_path,
            target_width,
            target_height,
            page: None,
            uses_screencast: true,
            stop_tx: Some(stop_tx),
            task: Some(handle),
            spool_guard: Some(spool_guard),
            finalized: false,
        })
    }

    /// Stops frame capture, streams spooled frames into the finalized `.webm` file at
    /// `output_path`, and unlinks the temporary disk spool immediately.
    /// Idempotent: calling multiple times returns the same path without re-encoding.
    pub async fn finalize(&mut self) -> PathBuf {
        Box::pin(self.finalize_inner()).await
    }

    async fn finalize_inner(&mut self) -> PathBuf {
        if self.finalized {
            return self.output_path.clone();
        }
        self.finalized = true;

        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(true);
        }
        if self.uses_screencast {
            if let Some(ref page) = self.page {
                let _ = page.stop_screencast().await;
            }
        }

        let spool_guard = self.spool_guard.take();
        let joined_spool = if let Some(handle) = self.task.take() {
            let abort_handle = handle.abort_handle();
            match tokio::time::timeout(FINALIZE_JOIN_TIMEOUT, handle).await {
                Ok(Ok(Ok(finished))) => Some(finished),
                Ok(Ok(Err(e))) => {
                    warn!("video spool flush failed: {e}");
                    None
                }
                Ok(Err(_)) => None,
                Err(_) => {
                    abort_handle.abort();
                    None
                }
            }
        } else {
            None
        };

        let mut spool = match joined_spool {
            Some(s) => Some(s),
            None => spool_guard
                .as_ref()
                .and_then(|g| recover_flushed_spool(&g.spool_path).ok()),
        };

        let need_fallback_frame = spool.as_ref().is_none_or(|s| s.metas.is_empty());
        let mut fallback_frame: Option<RecordedFrame> = None;

        // Ensure at least one real frame if the page closed before screencast/poll delivered one.
        if need_fallback_frame {
            let tw = self.target_width;
            let th = self.target_height;
            if let Some(ref page) = self.page {
                if let Ok(Ok(captured)) = tokio::time::timeout(
                    CAPTURE_FRAME_TIMEOUT,
                    page.capture_frame(CaptureOptions::default()),
                )
                .await
                {
                    if let Ok(Ok((jpeg_bytes, width, height))) =
                        tokio::task::spawn_blocking(move || {
                            playright_vision::encode_video_frame_jpeg(
                                &captured,
                                tw,
                                th,
                                VIDEO_JPEG_QUALITY,
                            )
                        })
                        .await
                    {
                        fallback_frame = Some(RecordedFrame {
                            jpeg_bytes,
                            width,
                            height,
                            timestamp_ms: 0,
                        });
                    }
                }
            }

            if fallback_frame.is_none() {
                if let Ok(Ok(jpeg_bytes)) = tokio::task::spawn_blocking(move || {
                    playright_vision::encode_solid_jpeg(tw, th, VIDEO_JPEG_QUALITY)
                })
                .await
                {
                    fallback_frame = Some(RecordedFrame {
                        jpeg_bytes,
                        width: tw,
                        height: th,
                        timestamp_ms: 0,
                    });
                }
            }
        }

        let out_path = self.output_path.clone();
        let default_w = self.target_width;
        let default_h = self.target_height;
        let write_res = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            let res = if let Some(ref mut sp) = spool {
                if sp.metas.is_empty() {
                    if let Some(ref fb) = fallback_frame {
                        let _ =
                            append_single_fallback_frame(sp, &fb.jpeg_bytes, fb.width, fb.height);
                    }
                }
                if !sp.metas.is_empty() {
                    write_video_file_from_spool(
                        &mut sp.file,
                        &sp.metas,
                        &out_path,
                        default_w,
                        default_h,
                    )
                } else if let Some(fb) = fallback_frame {
                    write_video_file(&[fb], &out_path, default_w, default_h)
                } else {
                    Ok(())
                }
            } else if let Some(fb) = fallback_frame {
                write_video_file(&[fb], &out_path, default_w, default_h)
            } else {
                Ok(())
            };
            drop(spool);
            if let Some(g) = spool_guard {
                g.cleanup();
            }
            res
        })
        .await;
        if let Err(e) = write_res {
            warn!("video encoding task panicked: {e}");
        } else if let Ok(Err(e)) = write_res {
            warn!(
                "failed to write video file {}: {e}",
                self.output_path.display()
            );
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
        if let Some(guard) = self.spool_guard.take() {
            guard.cleanup();
        }
    }
}

fn spawn_screencast_spool_task(
    mut rx: tokio::sync::mpsc::Receiver<playright_engine::ScreencastFrame>,
    mut stop_rx: watch::Receiver<bool>,
    mut spool_writer: FrameSpoolWriter,
    task_spool_guard: Arc<SpoolCleanupGuard>,
) -> JoinHandle<std::io::Result<FinishedSpool>> {
    tokio::spawn(async move {
        let _keep_spool_alive = task_spool_guard;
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
                    if !spool_writer.can_accept_more() {
                        continue;
                    }
                    let _ = spool_writer.append_frame(
                        &frame.jpeg_bytes,
                        frame.width,
                        frame.height,
                        frame.timestamp_ms,
                    );
                }
            }
        }
        // Drain any frames already queued before stop.
        while let Ok(frame) = rx.try_recv() {
            if !spool_writer.can_accept_more() {
                break;
            }
            if !spool_writer
                .append_frame(
                    &frame.jpeg_bytes,
                    frame.width,
                    frame.height,
                    frame.timestamp_ms,
                )
                .unwrap_or(false)
            {
                break;
            }
        }
        spool_writer.finish()
    })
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

fn write_video_file_from_spool(
    spool_file: &mut File,
    metas: &[SpoolFrameMeta],
    output_path: &Path,
    default_w: u32,
    default_h: u32,
) -> std::io::Result<()> {
    if let Some(parent) = output_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    if encode_with_ffmpeg_from_spool(spool_file, metas, output_path) {
        return Ok(());
    }

    write_ebml_mjpeg_webm_from_spool(spool_file, metas, output_path, default_w, default_h)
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

fn format_ffmpeg_out_arg(tmp_path: &Path) -> String {
    let raw_out = if tmp_path.is_absolute() {
        tmp_path.to_string_lossy().to_string()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(tmp_path))
            .unwrap_or_else(|_| tmp_path.to_path_buf())
            .to_string_lossy()
            .to_string()
    };
    if raw_out.starts_with('-') {
        format!("./{raw_out}")
    } else {
        raw_out
    }
}

fn spawn_ffmpeg_webm_encoder(fps: f64, out_str: &str) -> Option<std::process::Child> {
    let fps_str = format!("{fps:.2}");
    StdCommand::new("ffmpeg")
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
            out_str,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()
}

fn finish_ffmpeg_child_and_promote(
    mut child: std::process::Child,
    tmp_path: &Path,
    output_path: &Path,
) -> bool {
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
        let _ = std::fs::remove_file(tmp_path);
        return false;
    }

    // Verify EBML magic header using a 4-byte stack read without buffering `.webm.tmp` in RAM.
    let valid_ebml = File::open(tmp_path).ok().is_some_and(|mut f| {
        let len_ok = f.metadata().map(|m| m.len() >= 16).unwrap_or(false);
        let mut magic = [0u8; 4];
        len_ok && f.read_exact(&mut magic).is_ok() && magic == EBML_MAGIC
    });
    if valid_ebml && std::fs::rename(tmp_path, output_path).is_ok() {
        true
    } else {
        let _ = std::fs::remove_file(tmp_path);
        false
    }
}

/// Streams captured JPEG frames one-by-one from `spool_file` into `ffmpeg` stdin using a single
/// reusable frame buffer.
fn encode_with_ffmpeg_from_spool(
    spool_file: &mut File,
    metas: &[SpoolFrameMeta],
    output_path: &Path,
) -> bool {
    if metas.is_empty() {
        return false;
    }
    let fps = estimate_fps_from_timestamps(
        metas.len(),
        metas.first().map(|m| m.timestamp_ms).unwrap_or(0),
        metas.last().map(|m| m.timestamp_ms).unwrap_or(0),
    );
    let tmp_path = output_path.with_extension("webm.tmp");
    let out_str = format_ffmpeg_out_arg(&tmp_path);
    let Some(mut child) = spawn_ffmpeg_webm_encoder(fps, &out_str) else {
        return false;
    };

    if let Some(mut stdin) = child.stdin.take() {
        let mut frame_buf = Vec::new();
        for meta in metas {
            let Ok(bytes) = read_spooled_jpeg(spool_file, meta, &mut frame_buf) else {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_file(&tmp_path);
                return false;
            };
            if stdin.write_all(bytes).is_err() {
                break;
            }
        }
        // Single-frame streams benefit from a duplicate frame so libvpx emits a non-zero duration.
        if metas.len() == 1 && !frame_buf.is_empty() {
            let _ = stdin.write_all(&frame_buf);
        }
        let _ = stdin.flush();
    }

    finish_ffmpeg_child_and_promote(child, &tmp_path, output_path)
}

/// Attempts to transcode in-memory JPEG frames into a VP8 `.webm` via `ffmpeg` on `PATH`.
/// Returns `true` only if `ffmpeg` exited cleanly and produced a non-empty EBML/WebM file.
fn encode_with_ffmpeg(frames: &[RecordedFrame], output_path: &Path) -> bool {
    if frames.is_empty() {
        return false;
    }
    let fps = estimate_fps(frames);
    let tmp_path = output_path.with_extension("webm.tmp");
    let out_str = format_ffmpeg_out_arg(&tmp_path);
    let Some(mut child) = spawn_ffmpeg_webm_encoder(fps, &out_str) else {
        return false;
    };

    if let Some(mut stdin) = child.stdin.take() {
        for frame in frames {
            if stdin.write_all(&frame.jpeg_bytes).is_err() {
                break;
            }
        }
        if frames.len() == 1 {
            let _ = stdin.write_all(&frames[0].jpeg_bytes);
        }
        let _ = stdin.flush();
    }

    finish_ffmpeg_child_and_promote(child, &tmp_path, output_path)
}

fn estimate_fps(frames: &[RecordedFrame]) -> f64 {
    estimate_fps_from_timestamps(
        frames.len(),
        frames.first().map(|f| f.timestamp_ms).unwrap_or(0),
        frames.last().map(|f| f.timestamp_ms).unwrap_or(0),
    )
}

fn estimate_fps_from_timestamps(count: usize, first_ms: u64, last_ms: u64) -> f64 {
    if count < 2 {
        return 5.0;
    }
    let span_ms = last_ms.saturating_sub(first_ms);
    if span_ms == 0 {
        return 5.0;
    }
    let raw = ((count - 1) as f64) * 1000.0 / (span_ms as f64);
    raw.clamp(1.0, 30.0)
}

fn build_ebml_static_headers(
    width: u32,
    height: u32,
    duration_ms: f64,
) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    // 1. EBML Header
    let mut ebml_body = Vec::with_capacity(64);
    push_ebml_uint(&mut ebml_body, &[0x42, 0x86], 1); // EBMLVersion
    push_ebml_uint(&mut ebml_body, &[0x42, 0xF7], 1); // EBMLReadVersion
    push_ebml_uint(&mut ebml_body, &[0x42, 0xF2], 4); // EBMLMaxIDLength
    push_ebml_uint(&mut ebml_body, &[0x42, 0xF3], 8); // EBMLMaxSizeLength
    push_ebml_str(&mut ebml_body, &[0x42, 0x82], "webm"); // DocType
    push_ebml_uint(&mut ebml_body, &[0x42, 0x87], 2); // DocTypeVersion
    push_ebml_uint(&mut ebml_body, &[0x42, 0x85], 2); // DocTypeReadVersion
    let mut ebml_header_elem = Vec::with_capacity(ebml_body.len() + 12);
    push_ebml_elem(&mut ebml_header_elem, &EBML_MAGIC, &ebml_body);

    // 2. Segment Info
    let mut info_body = Vec::with_capacity(64);
    push_ebml_uint(&mut info_body, &[0x2A, 0xD7, 0xB1], 1_000_000); // TimestampScale = 1ms
    push_ebml_str(&mut info_body, &[0x4D, 0x80], "PlayRight"); // MuxingApp
    push_ebml_str(&mut info_body, &[0x57, 0x41], "PlayRight"); // WritingApp
    push_ebml_f64(&mut info_body, &[0x44, 0x89], duration_ms); // Duration
    let mut info_elem = Vec::with_capacity(info_body.len() + 12);
    push_ebml_elem(&mut info_elem, &[0x15, 0x49, 0xA9, 0x66], &info_body);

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
    let mut tracks_elem = Vec::with_capacity(tracks_body.len() + 12);
    push_ebml_elem(&mut tracks_elem, &[0x16, 0x54, 0xAE, 0x6B], &tracks_body);

    (ebml_header_elem, info_elem, tracks_elem)
}

/// Streaming pure-Rust EBML / WebM container muxer (`CodecID = V_MJPEG`) reading one JPEG frame
/// at a time from `spool_file` and writing directly to `output_path` via an atomic `.webm.tmp`
/// rename. Produces byte-for-byte identical `.webm` output to [`encode_ebml_mjpeg_webm`] while
/// keeping heap memory bounded to a single frame + `32 KiB` output buffer.
fn write_ebml_mjpeg_webm_from_spool(
    spool_file: &mut File,
    metas: &[SpoolFrameMeta],
    output_path: &Path,
    default_w: u32,
    default_h: u32,
) -> std::io::Result<()> {
    let (width, height) = metas
        .first()
        .map(|m| (m.width.max(1), m.height.max(1)))
        .unwrap_or((default_w.max(1), default_h.max(1)));

    let base_ts = metas.first().map(|m| m.timestamp_ms).unwrap_or(0);
    let mut norm_ts: Vec<u64> = Vec::with_capacity(metas.len());
    let mut prev_ts = 0u64;
    for m in metas {
        let ts = m.timestamp_ms.saturating_sub(base_ts).max(prev_ts);
        norm_ts.push(ts);
        prev_ts = ts;
    }
    let duration_ms = norm_ts.last().copied().unwrap_or(0).saturating_add(100) as f64;

    let (ebml_header_elem, info_elem, tracks_elem) =
        build_ebml_static_headers(width, height, duration_ms);

    // Pass 1 (metadata-only, zero disk I/O): compute exact Cluster & Segment payload sizes.
    struct ClusterPlan {
        start_idx: usize,
        end_idx: usize,
        cluster_ts: u64,
        body_len: u64,
    }
    let mut cluster_plans: Vec<ClusterPlan> = Vec::new();
    let mut segment_clusters_len: u64 = 0;
    let mut ts_scratch = Vec::with_capacity(16);

    let mut idx = 0;
    while idx < metas.len() {
        let start_idx = idx;
        let cluster_ts = norm_ts[idx];
        ts_scratch.clear();
        push_ebml_uint(&mut ts_scratch, &[0xE7], cluster_ts);
        let mut cluster_body_len = ts_scratch.len() as u64;

        while idx < metas.len() {
            let rel_ts = norm_ts[idx].saturating_sub(cluster_ts);
            if rel_ts > 30_000 {
                break;
            }
            let block_payload_len = 4 + u64::from(metas[idx].jpeg_len);
            let simple_block_elem_len =
                1 + ebml_vint_size_len(block_payload_len) + block_payload_len;
            cluster_body_len += simple_block_elem_len;
            idx += 1;
        }

        let cluster_elem_len = 4 + ebml_vint_size_len(cluster_body_len) + cluster_body_len;
        segment_clusters_len += cluster_elem_len;
        cluster_plans.push(ClusterPlan {
            start_idx,
            end_idx: idx,
            cluster_ts,
            body_len: cluster_body_len,
        });
    }

    let segment_body_len =
        (info_elem.len() as u64) + (tracks_elem.len() as u64) + segment_clusters_len;

    // Pass 2: stream EBML header, Segment, and Clusters directly to `.webm.tmp`.
    let tmp_path = output_path.with_extension("webm.tmp");
    let out_file = File::create(&tmp_path)?;
    let mut out = BufWriter::with_capacity(SPOOL_IO_BUF_BYTES, out_file);
    let mut header_buf = Vec::with_capacity(24);
    let mut frame_buf = Vec::new();

    let stream_res = (|| -> std::io::Result<()> {
        out.write_all(&ebml_header_elem)?;

        header_buf.clear();
        header_buf.extend_from_slice(&[0x18, 0x53, 0x80, 0x67]); // Segment
        push_ebml_vint_size(&mut header_buf, segment_body_len);
        out.write_all(&header_buf)?;

        out.write_all(&info_elem)?;
        out.write_all(&tracks_elem)?;

        for plan in &cluster_plans {
            header_buf.clear();
            header_buf.extend_from_slice(&[0x1F, 0x43, 0xB6, 0x75]); // Cluster
            push_ebml_vint_size(&mut header_buf, plan.body_len);
            push_ebml_uint(&mut header_buf, &[0xE7], plan.cluster_ts); // Cluster Timestamp
            out.write_all(&header_buf)?;

            for frame_idx in plan.start_idx..plan.end_idx {
                let meta = &metas[frame_idx];
                let rel_ts = norm_ts[frame_idx].saturating_sub(plan.cluster_ts);
                let block_payload_len = 4 + u64::from(meta.jpeg_len);

                header_buf.clear();
                header_buf.push(0xA3); // SimpleBlock ID
                push_ebml_vint_size(&mut header_buf, block_payload_len);
                header_buf.push(0x81); // Track 1 VINT
                header_buf.extend_from_slice(&(rel_ts as i16).to_be_bytes());
                header_buf.push(0x80); // Keyframe flag
                out.write_all(&header_buf)?;

                let jpeg_bytes = read_spooled_jpeg(spool_file, meta, &mut frame_buf)?;
                out.write_all(jpeg_bytes)?;
            }
        }

        out.flush()?;
        Ok(())
    })();

    drop(out);
    if let Err(e) = stream_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp_path, output_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    Ok(())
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

    let (ebml_header_elem, info_elem, tracks_elem) =
        build_ebml_static_headers(width, height, duration_ms);

    let est_frames_bytes: usize = frames.iter().map(|f| f.jpeg_bytes.len() + 16).sum();
    let mut segment_body =
        Vec::with_capacity(info_elem.len() + tracks_elem.len() + est_frames_bytes + 64);
    segment_body.extend_from_slice(&info_elem);
    segment_body.extend_from_slice(&tracks_elem);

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

    let mut out = Vec::with_capacity(ebml_header_elem.len() + segment_body.len() + 16);
    out.extend_from_slice(&ebml_header_elem);
    push_ebml_elem(&mut out, &[0x18, 0x53, 0x80, 0x67], &segment_body); // Segment
    out
}

fn ebml_vint_size_len(len: u64) -> u64 {
    if len <= 0x7E {
        1
    } else if len <= 0x3FFE {
        2
    } else if len <= 0x1F_FFFE {
        3
    } else if len <= 0x0FFF_FFFE {
        4
    } else {
        8
    }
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
    use playright_engine::ScreencastFrame;
    use tokio::sync::mpsc;

    struct TestTempDir(PathBuf);

    impl TestTempDir {
        fn new(label: &str) -> Self {
            let seq = VIDEO_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "playright-video-test-{label}-{}-{seq}-{nanos:x}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create test tempdir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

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
        assert_eq!(&bytes[..4], &EBML_MAGIC);
        assert!(bytes.windows(4).any(|w| w == b"webm"));
        assert!(bytes.windows(7).any(|w| w == b"V_MJPEG"));
        assert!(bytes.windows(4).any(|w| w == [0x18, 0x53, 0x80, 0x67]));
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

    #[test]
    fn disk_spool_enforces_0600_permissions_under_512_kib_ram_and_matches_ebml_byte_for_byte() {
        let tmp_root = TestTempDir::new("spool-parity");
        let rt_paths = RuntimePaths::from_root(tmp_root.path().join("runtime"));
        let out_dir = tmp_root.path().join("videos");
        std::fs::create_dir_all(&out_dir).expect("create videos dir");

        let (mut writer, guard) =
            FrameSpoolWriter::create(&out_dir, Some(rt_paths.clone())).expect("create spool");

        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let dir_mode = std::fs::symlink_metadata(&guard.dir_path)
                .expect("spool dir metadata")
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700, "spool directory must be 0700");
            let file_mode = std::fs::symlink_metadata(&guard.spool_path)
                .expect("spool file metadata")
                .mode()
                & 0o777;
            assert_eq!(file_mode, 0o600, "spool file must be 0600");
        }
        assert!(
            guard.dir_path.join(".playright-owner").is_file(),
            "spool scratch dir must carry retention-v1 .playright-owner marker"
        );

        // Stream 150 frames (~36 KiB each = ~5.4 MiB total on disk) spanning > 65s (3 Clusters).
        let mut reference_frames = Vec::with_capacity(150);
        for i in 0..150u64 {
            let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0];
            jpeg.resize(36 * 1024, (i & 0xFF) as u8);
            jpeg.extend_from_slice(&[0xFF, 0xD9]);
            let ts = 500 + i * 450;
            assert!(writer
                .append_frame(&jpeg, 640, 480, ts)
                .expect("append frame"));
            assert!(
                writer.retained_heap_bytes() < 512 * 1024,
                "in-RAM spool retention ({}) exceeded 512 KiB budget at frame {i}",
                writer.retained_heap_bytes()
            );
            reference_frames.push(RecordedFrame {
                jpeg_bytes: jpeg,
                width: 640,
                height: 480,
                timestamp_ms: ts,
            });
        }

        let mut finished = writer.finish().expect("finish spool");
        assert_eq!(finished.metas.len(), 150);
        let spool_disk_bytes = finished.file.metadata().expect("spool meta").len();
        assert!(
            spool_disk_bytes > 5 * 1024 * 1024,
            "frames must reside on disk ({spool_disk_bytes} bytes)"
        );

        // Verify crash-recovery reader reconstructs all 150 PRVF records identically.
        let recovered = recover_flushed_spool(&guard.spool_path).expect("recover spool");
        assert_eq!(recovered.metas, finished.metas);
        drop(recovered);

        // Verify streaming EBML/WebM muxer matches in-memory muxer byte-for-byte.
        let streamed_webm = out_dir.join("streamed.webm");
        write_ebml_mjpeg_webm_from_spool(
            &mut finished.file,
            &finished.metas,
            &streamed_webm,
            640,
            480,
        )
        .expect("stream ebml webm");
        drop(finished);

        let streamed_bytes = std::fs::read(&streamed_webm).expect("read streamed webm");
        let expected_bytes = encode_ebml_mjpeg_webm(&reference_frames, 640, 480);
        assert_eq!(
            streamed_bytes, expected_bytes,
            "streamed disk-spooled WebM must match in-memory EBML WebM byte-for-byte"
        );

        // Explicit cleanup removes spool file, spool dir, and retention-v1 receipt.
        let spool_path = guard.spool_path.clone();
        let spool_dir = guard.dir_path.clone();
        guard.cleanup();
        assert!(!spool_path.exists(), "spool file must be unlinked");
        assert!(!spool_dir.exists(), "spool directory must be removed");
        let receipts_left = std::fs::read_dir(rt_paths.runtime_dir.join("retention-v1"))
            .expect("retention-v1 index")
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("json"))
            .count();
        assert_eq!(receipts_left, 0, "retention-v1 temp receipt must be discarded");
    }

    #[tokio::test]
    async fn video_recorder_records_120_frames_and_unlinks_spool_on_finalize_and_drop() {
        let tmp_root = TestTempDir::new("recorder-e2e");
        let rt_paths = RuntimePaths::from_root(tmp_root.path().join("runtime"));
        let videos_dir = tmp_root.path().join("recorded");
        let spec = RecordVideoSpec {
            dir: videos_dir.to_string_lossy().to_string(),
            size: None,
        };
        let viewport = ViewportConfig {
            width: 320,
            height: 240,
            device_scale_factor: 1.0,
        };
        let valid_jpeg =
            playright_vision::encode_solid_jpeg(320, 240, VIDEO_JPEG_QUALITY).expect("solid jpeg");

        // 1. End-to-end 120-frame recording + finalize()
        {
            let (tx, rx) = mpsc::channel(256);
            let mut recorder = VideoRecorder::start_for_test_screencast(
                rx,
                &spec,
                &viewport,
                rt_paths.clone(),
            )
            .expect("start recorder");

            let spool_path = recorder
                .spool_guard
                .as_ref()
                .expect("active spool guard")
                .spool_path
                .clone();
            let spool_dir = recorder
                .spool_guard
                .as_ref()
                .expect("active spool guard")
                .dir_path
                .clone();

            assert!(spool_path.is_file(), "spool file must exist during capture");
            for i in 0..120u64 {
                tx.send(ScreencastFrame {
                    jpeg_bytes: valid_jpeg.clone(),
                    width: 320,
                    height: 240,
                    timestamp_ms: i * 50,
                })
                .await
                .expect("send screencast frame");
            }
            drop(tx);
            tokio::time::sleep(Duration::from_millis(30)).await;

            let webm_path = recorder.finalize().await;
            assert!(webm_path.is_file(), "finalized webm must exist");
            let mut magic = [0u8; 4];
            File::open(&webm_path)
                .expect("open webm")
                .read_exact(&mut magic)
                .expect("read magic");
            assert_eq!(magic, EBML_MAGIC);
            assert!(
                !spool_path.exists(),
                "spool file must be unlinked immediately on finalize()"
            );
            assert!(
                !spool_dir.exists(),
                "spool scratch dir must be deleted immediately on finalize()"
            );
        }

        // 2. Abort / early Drop without finalize()
        {
            let (tx, rx) = mpsc::channel(64);
            let recorder = VideoRecorder::start_for_test_screencast(
                rx,
                &spec,
                &viewport,
                rt_paths.clone(),
            )
            .expect("start recorder for drop test");

            let spool_path = recorder
                .spool_guard
                .as_ref()
                .expect("spool guard")
                .spool_path
                .clone();
            let spool_dir = recorder
                .spool_guard
                .as_ref()
                .expect("spool guard")
                .dir_path
                .clone();

            for i in 0..25u64 {
                tx.send(ScreencastFrame {
                    jpeg_bytes: valid_jpeg.clone(),
                    width: 320,
                    height: 240,
                    timestamp_ms: i * 40,
                })
                .await
                .expect("send frame");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            assert!(spool_path.exists());

            drop(recorder);
            assert!(
                !spool_path.exists(),
                "spool file must be unlinked synchronously on VideoRecorder::drop"
            );
            assert!(
                !spool_dir.exists(),
                "spool dir must be unlinked synchronously on VideoRecorder::drop"
            );
        }
    }
}
