//! Playwright-compatible `blob` reporter format and `merge-reports` loader (#69).
//!
//! Each blob report is a standard uncompressed (STORE) ZIP archive containing `report.jsonl`
//! (UTF-8 JSON Lines: a `metadata` header line followed by one serialized `TestResultEvent`
//! per line). `merge-reports` reads `.zip` archives (and raw `.jsonl` files) from a directory,
//! orders them deterministically by shard index and filename, and combines their test results.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};

use crate::test_runner::{ShardSpec, TestResultEvent};

pub(crate) const BLOB_FORMAT_VERSION: u32 = 1;
const REPORT_ENTRY_NAME: &str = "report.jsonl";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BlobShard {
    pub(crate) current: usize,
    pub(crate) total: usize,
}

impl From<ShardSpec> for BlobShard {
    fn from(s: ShardSpec) -> Self {
        Self { current: s.current, total: s.total }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BlobMetadata {
    #[serde(rename = "type")]
    pub(crate) record_type: String,
    pub(crate) version: u32,
    pub(crate) playright_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) shard: Option<BlobShard>,
    pub(crate) elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) total_rss_mb: Option<f64>,
}

impl BlobMetadata {
    pub(crate) fn new(shard: Option<ShardSpec>, elapsed_ms: u64, total_rss_mb: Option<f64>) -> Self {
        Self {
            record_type: "metadata".to_string(),
            version: BLOB_FORMAT_VERSION,
            playright_version: env!("CARGO_PKG_VERSION").to_string(),
            shard: shard.map(BlobShard::from),
            elapsed_ms,
            total_rss_mb,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct BlobReport {
    pub(crate) metadata: BlobMetadata,
    pub(crate) results: Vec<TestResultEvent>,
}

#[derive(Debug, Clone)]
pub(crate) struct MergedBlobReport {
    pub(crate) results: Vec<TestResultEvent>,
    pub(crate) elapsed_ms: u64,
    pub(crate) total_rss_mb: Option<f64>,
    #[allow(dead_code)]
    pub(crate) blob_count: usize,
}

/// Serializes `metadata` + `results` into JSON Lines and writes a `.zip` (containing
/// `report.jsonl`) or raw `.jsonl` file (when `path` ends with `.jsonl`) atomically.
pub(crate) fn write_blob_report(
    path: &Path,
    metadata: &BlobMetadata,
    results: &[TestResultEvent],
) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).with_context(|| {
                format!("failed to create blob report directory {}", parent.display())
            })?;
        }
    }

    let mut jsonl = Vec::new();
    serde_json::to_writer(&mut jsonl, metadata)?;
    jsonl.push(b'\n');
    for r in results {
        serde_json::to_writer(&mut jsonl, r)?;
        jsonl.push(b'\n');
    }

    let is_raw_jsonl = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("jsonl"));

    let payload = if is_raw_jsonl {
        jsonl
    } else {
        write_single_file_zip(REPORT_ENTRY_NAME, &jsonl)?
    };

    write_atomic(path, &payload)
        .with_context(|| format!("failed to write blob report to {}", path.display()))
}

fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("report.zip");
    let tmp = parent.join(format!(
        ".playright-{}-{file_name}.tmp",
        std::process::id()
    ));
    let mut f = fs::File::create(&tmp)?;
    f.write_all(data)?;
    f.sync_all()?;
    drop(f);
    fs::rename(&tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

/// Reads a single blob report from either a `.zip` archive or a raw `.jsonl` file.
pub(crate) fn read_blob_file(path: &Path) -> anyhow::Result<BlobReport> {
    let bytes = fs::read(path)
        .with_context(|| format!("failed to read blob report {}", path.display()))?;

    let is_jsonl = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("jsonl"));

    let jsonl_bytes = if is_jsonl {
        bytes
    } else {
        read_zip_jsonl(&bytes)
            .with_context(|| format!("invalid blob zip archive {}", path.display()))?
    };

    parse_blob_jsonl(&jsonl_bytes)
        .with_context(|| format!("invalid blob report contents in {}", path.display()))
}

fn parse_blob_jsonl(data: &[u8]) -> anyhow::Result<BlobReport> {
    let text = std::str::from_utf8(data).context("blob report is not valid UTF-8")?;
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = lines.next().context("blob report is empty (missing metadata line)")?;
    let metadata: BlobMetadata =
        serde_json::from_str(first).context("failed to parse blob metadata header")?;
    if metadata.record_type != "metadata" {
        bail!(
            "expected first blob record type 'metadata', found '{}'",
            metadata.record_type
        );
    }
    if metadata.version != BLOB_FORMAT_VERSION {
        bail!(
            "unsupported blob report version {} (expected {})",
            metadata.version,
            BLOB_FORMAT_VERSION
        );
    }

    let mut results = Vec::new();
    for (idx, line) in lines.enumerate() {
        let event: TestResultEvent = serde_json::from_str(line)
            .with_context(|| format!("failed to parse test result on line {}", idx + 2))?;
        results.push(event);
    }

    Ok(BlobReport { metadata, results })
}

/// Loads all `.zip` and `.jsonl` blob reports from `dir` and merges them in deterministic order.
pub(crate) fn load_and_merge_blobs(dir: &Path) -> anyhow::Result<MergedBlobReport> {
    if !dir.exists() {
        bail!("blob report directory does not exist: {}", dir.display());
    }
    if !dir.is_dir() {
        bail!("blob report path is not a directory: {}", dir.display());
    }

    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in fs::read_dir(dir)
        .with_context(|| format!("failed to read blob report directory {}", dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_blob = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("zip") || e.eq_ignore_ascii_case("jsonl"));
        if is_blob {
            paths.push(path);
        }
    }

    if paths.is_empty() {
        bail!("no blob report files (.zip or .jsonl) found in {}", dir.display());
    }

    paths.sort();

    let mut loaded: Vec<(String, BlobReport)> = Vec::with_capacity(paths.len());
    for path in paths {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let report = read_blob_file(&path)?;
        loaded.push((name, report));
    }

    // Deterministic order: sharded reports ordered by (current, total), unsharded after, tie-broken by filename.
    loaded.sort_by(|(name_a, a), (name_b, b)| {
        let key_a = match &a.metadata.shard {
            Some(s) => (0u8, s.current, s.total),
            None => (1u8, usize::MAX, usize::MAX),
        };
        let key_b = match &b.metadata.shard {
            Some(s) => (0u8, s.current, s.total),
            None => (1u8, usize::MAX, usize::MAX),
        };
        key_a.cmp(&key_b).then_with(|| name_a.cmp(name_b))
    });

    let blob_count = loaded.len();
    let mut results = Vec::new();
    let mut elapsed_ms: u64 = 0;
    let mut max_rss: Option<f64> = None;

    for (_, report) in loaded {
        elapsed_ms = elapsed_ms.saturating_add(report.metadata.elapsed_ms);
        if let Some(rss) = report.metadata.total_rss_mb {
            max_rss = Some(max_rss.map_or(rss, |cur| cur.max(rss)));
        }
        results.extend(report.results);
    }

    Ok(MergedBlobReport {
        results,
        elapsed_ms,
        total_rss_mb: max_rss,
        blob_count,
    })
}

// ---------------------------------------------------------------------------
// Minimal pure-Rust ZIP (STORE, method 0) writer & reader with IEEE CRC-32.
// ---------------------------------------------------------------------------

const ZIP_LOCAL_HEADER_SIG: u32 = 0x0403_4b50;
const ZIP_CENTRAL_HEADER_SIG: u32 = 0x0201_4b50;
const ZIP_EOCD_SIG: u32 = 0x0605_4b50;
const ZIP_METHOD_STORE: u16 = 0;

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

fn write_single_file_zip(entry_name: &str, data: &[u8]) -> anyhow::Result<Vec<u8>> {
    let name_bytes = entry_name.as_bytes();
    let name_len = u16::try_from(name_bytes.len()).context("zip entry name too long")?;
    let data_len = u32::try_from(data.len()).context("blob report exceeds 4 GiB ZIP limit")?;
    let crc = crc32_ieee(data);

    let mut out = Vec::with_capacity(30 + name_bytes.len() + data.len() + 46 + name_bytes.len() + 22);

    // Local file header
    out.extend_from_slice(&ZIP_LOCAL_HEADER_SIG.to_le_bytes());
    out.extend_from_slice(&20u16.to_le_bytes()); // version needed (2.0)
    out.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 filename flag
    out.extend_from_slice(&ZIP_METHOD_STORE.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // mod time
    out.extend_from_slice(&0u16.to_le_bytes()); // mod date
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&data_len.to_le_bytes()); // compressed size
    out.extend_from_slice(&data_len.to_le_bytes()); // uncompressed size
    out.extend_from_slice(&name_len.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // extra len
    out.extend_from_slice(name_bytes);
    out.extend_from_slice(data);

    let cd_offset = u32::try_from(out.len()).context("zip central directory offset overflow")?;

    // Central directory file header
    out.extend_from_slice(&ZIP_CENTRAL_HEADER_SIG.to_le_bytes());
    out.extend_from_slice(&20u16.to_le_bytes()); // version made by
    out.extend_from_slice(&20u16.to_le_bytes()); // version needed
    out.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 filename flag
    out.extend_from_slice(&ZIP_METHOD_STORE.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // mod time
    out.extend_from_slice(&0u16.to_le_bytes()); // mod date
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(&name_len.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // extra len
    out.extend_from_slice(&0u16.to_le_bytes()); // comment len
    out.extend_from_slice(&0u16.to_le_bytes()); // disk number start
    out.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
    out.extend_from_slice(&0u32.to_le_bytes()); // external attrs
    out.extend_from_slice(&0u32.to_le_bytes()); // local header offset
    out.extend_from_slice(name_bytes);

    let cd_size = u32::try_from(out.len() - cd_offset as usize)
        .context("zip central directory size overflow")?;

    // End of central directory record
    out.extend_from_slice(&ZIP_EOCD_SIG.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // disk number
    out.extend_from_slice(&0u16.to_le_bytes()); // start disk
    out.extend_from_slice(&1u16.to_le_bytes()); // entries on this disk
    out.extend_from_slice(&1u16.to_le_bytes()); // total entries
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment len

    Ok(out)
}

fn read_u16_le(buf: &[u8], off: usize) -> anyhow::Result<u16> {
    let slice = buf
        .get(off..off + 2)
        .context("unexpected end of ZIP archive")?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(buf: &[u8], off: usize) -> anyhow::Result<u32> {
    let slice = buf
        .get(off..off + 4)
        .context("unexpected end of ZIP archive")?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_zip_jsonl(buf: &[u8]) -> anyhow::Result<Vec<u8>> {
    if buf.len() < 22 {
        bail!("file is too small to be a ZIP archive");
    }

    // Locate End of Central Directory (EOCD) scanning backwards (max comment 65535 bytes).
    let min_eocd_pos = buf.len().saturating_sub(22 + 65_535);
    let mut eocd_pos = None;
    for pos in (min_eocd_pos..=buf.len() - 22).rev() {
        if read_u32_le(buf, pos)? == ZIP_EOCD_SIG {
            let comment_len = read_u16_le(buf, pos + 20)? as usize;
            if pos + 22 + comment_len == buf.len() {
                eocd_pos = Some(pos);
                break;
            }
        }
    }
    let eocd_pos = eocd_pos.context("missing ZIP end-of-central-directory record")?;
    let entry_count = read_u16_le(buf, eocd_pos + 10)? as usize;
    let cd_size = read_u32_le(buf, eocd_pos + 12)? as usize;
    let cd_offset = read_u32_le(buf, eocd_pos + 16)? as usize;

    if cd_offset.checked_add(cd_size).is_none_or(|end| end > eocd_pos) {
        bail!("corrupt ZIP central directory bounds");
    }

    struct CdEntry {
        name: String,
        method: u16,
        crc: u32,
        comp_size: usize,
        uncomp_size: usize,
        local_offset: usize,
    }

    let mut entries = Vec::with_capacity(entry_count);
    let mut pos = cd_offset;
    for _ in 0..entry_count {
        if read_u32_le(buf, pos)? != ZIP_CENTRAL_HEADER_SIG {
            bail!("corrupt ZIP central directory header");
        }
        let method = read_u16_le(buf, pos + 10)?;
        let crc = read_u32_le(buf, pos + 16)?;
        let comp_size = read_u32_le(buf, pos + 20)? as usize;
        let uncomp_size = read_u32_le(buf, pos + 24)? as usize;
        let name_len = read_u16_le(buf, pos + 28)? as usize;
        let extra_len = read_u16_le(buf, pos + 30)? as usize;
        let comment_len = read_u16_le(buf, pos + 32)? as usize;
        let local_offset = read_u32_le(buf, pos + 42)? as usize;
        let name_slice = buf
            .get(pos + 46..pos + 46 + name_len)
            .context("truncated ZIP entry name")?;
        let name = String::from_utf8_lossy(name_slice).to_string();
        pos = pos + 46 + name_len + extra_len + comment_len;
        entries.push(CdEntry {
            name,
            method,
            crc,
            comp_size,
            uncomp_size,
            local_offset,
        });
    }

    // Prefer `report.jsonl`, otherwise accept any `*.jsonl` entry.
    let target = entries
        .iter()
        .find(|e| e.name == REPORT_ENTRY_NAME)
        .or_else(|| entries.iter().find(|e| e.name.ends_with(".jsonl")))
        .context("ZIP archive does not contain report.jsonl")?;

    if target.method != ZIP_METHOD_STORE {
        bail!(
            "unsupported ZIP compression method {} for '{}' (only uncompressed STORE is supported)",
            target.method,
            target.name
        );
    }
    if target.comp_size != target.uncomp_size {
        bail!("corrupt ZIP entry '{}': size mismatch", target.name);
    }

    let lo = target.local_offset;
    if read_u32_le(buf, lo)? != ZIP_LOCAL_HEADER_SIG {
        bail!("corrupt ZIP local file header for '{}'", target.name);
    }
    let local_name_len = read_u16_le(buf, lo + 26)? as usize;
    let local_extra_len = read_u16_le(buf, lo + 28)? as usize;
    let data_start = lo + 30 + local_name_len + local_extra_len;
    let data_end = data_start
        .checked_add(target.comp_size)
        .context("ZIP entry size overflow")?;
    let data = buf
        .get(data_start..data_end)
        .context("truncated ZIP entry payload")?;

    let actual_crc = crc32_ieee(data);
    if actual_crc != target.crc {
        bail!(
            "CRC-32 mismatch for '{}' (expected {:#010x}, got {:#010x})",
            target.name,
            target.crc,
            actual_crc
        );
    }

    Ok(data.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_event(title: &str, status: &str, duration_ms: u64) -> TestResultEvent {
        TestResultEvent {
            event_type: "test_result".to_string(),
            file: "/proj/tests/a.spec.ts".to_string(),
            line: 4,
            title: title.to_string(),
            title_path: vec![title.to_string()],
            project_name: "chromium".to_string(),
            engine: "chromium".to_string(),
            status: status.to_string(),
            retry: 0,
            duration_ms,
            error_message: if status == "failed" {
                Some("boom".to_string())
            } else {
                None
            },
            error_location: None,
            locator: None,
            expected: None,
            actual: None,
            near_matches: None,
            heal_suggestions: Vec::new(),
            failure_som_path: None,
            diff_paths: None,
            telemetry_events: Vec::new(),
            attachments: Vec::new(),
            repeat_each_index: 0,
            diagnosis: None,
            visited_routes: Vec::new(),
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pr-blob-unit-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn crc32_matches_ieee_standard_vector() {
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32_ieee(b""), 0x0000_0000);
    }

    #[test]
    fn zip_round_trip_and_corruption_detection() {
        let payload = b"{\"type\":\"metadata\"}\n{\"type\":\"test_result\"}\n";
        let zip = write_single_file_zip(REPORT_ENTRY_NAME, payload).unwrap();
        assert_eq!(&zip[0..4], b"PK\x03\x04");
        let extracted = read_zip_jsonl(&zip).unwrap();
        assert_eq!(extracted, payload);

        // Corrupt a payload byte -> CRC-32 check must fail.
        let mut corrupted = zip.clone();
        let data_off = 30 + REPORT_ENTRY_NAME.len();
        corrupted[data_off] ^= 0xFF;
        let err = read_zip_jsonl(&corrupted).unwrap_err().to_string();
        assert!(err.contains("CRC-32 mismatch"), "unexpected error: {err}");

        // Non-zip bytes must fail cleanly.
        assert!(read_zip_jsonl(b"not a zip at all").is_err());
    }

    #[test]
    fn write_and_merge_blobs_orders_by_shard_and_sums_elapsed() {
        let dir = temp_dir("merge-order");

        // Write shard 2 first, then shard 1, then an unsharded raw .jsonl blob.
        let shard2_meta = BlobMetadata::new(Some(ShardSpec { current: 2, total: 2 }), 250, Some(120.5));
        write_blob_report(
            &dir.join("report-2.zip"),
            &shard2_meta,
            &[sample_event("from shard 2", "passed", 50)],
        )
        .unwrap();

        let shard1_meta = BlobMetadata::new(Some(ShardSpec { current: 1, total: 2 }), 150, Some(95.0));
        write_blob_report(
            &dir.join("report-1.zip"),
            &shard1_meta,
            &[sample_event("from shard 1", "failed", 80)],
        )
        .unwrap();

        let extra_meta = BlobMetadata::new(None, 50, None);
        write_blob_report(
            &dir.join("extra.jsonl"),
            &extra_meta,
            &[sample_event("from extra", "skipped", 0)],
        )
        .unwrap();

        // Non-blob files in the directory (e.g. .DS_Store) are ignored.
        fs::write(dir.join(".DS_Store"), b"junk").unwrap();

        let merged = load_and_merge_blobs(&dir).unwrap();
        assert_eq!(merged.blob_count, 3);
        assert_eq!(merged.elapsed_ms, 450);
        assert_eq!(merged.total_rss_mb, Some(120.5));
        let titles: Vec<&str> = merged.results.iter().map(|r| r.title.as_str()).collect();
        assert_eq!(titles, vec!["from shard 1", "from shard 2", "from extra"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_and_merge_blobs_rejects_missing_or_empty_dir() {
        let missing = std::env::temp_dir().join(format!("pr-blob-missing-{}", std::process::id()));
        let _ = fs::remove_dir_all(&missing);
        assert!(load_and_merge_blobs(&missing).is_err());

        let empty = temp_dir("empty");
        assert!(load_and_merge_blobs(&empty).is_err());
        let _ = fs::remove_dir_all(&empty);
    }
}
