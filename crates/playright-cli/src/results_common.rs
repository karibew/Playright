//! Shared `results.json`, visual manifest, and artifact-reading types & helpers used by
//! `playright ci-summary` and `playright compare`.

use std::fs;
use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RawAttachment {
    #[serde(default)]
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) path: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RawTestRecord {
    #[serde(default)]
    pub(crate) file: String,
    #[serde(default)]
    pub(crate) title: String,
    #[serde(default)]
    pub(crate) title_path: Vec<String>,
    #[serde(default)]
    pub(crate) project_name: String,
    #[serde(default)]
    pub(crate) engine: String,
    #[serde(default)]
    pub(crate) status: String,
    #[serde(default)]
    pub(crate) retry: usize,
    #[serde(default)]
    pub(crate) duration_ms: u64,
    #[serde(default)]
    pub(crate) error_message: Option<String>,
    #[serde(default)]
    pub(crate) attachments: Vec<RawAttachment>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RawVisualManifest {
    #[serde(default)]
    pub(crate) items: Vec<RawVisualItem>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RawVisualItem {
    #[serde(default)]
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) test_title: String,
    #[serde(default)]
    pub(crate) file: String,
    #[serde(default)]
    pub(crate) project: String,
    #[serde(default)]
    pub(crate) expected_path: String,
    #[serde(default)]
    pub(crate) diff_ratio: Option<f64>,
    #[serde(default)]
    pub(crate) diff_pixels: Option<u64>,
    #[serde(default)]
    pub(crate) status: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct AggregatedTest {
    pub(crate) test_id: String,
    pub(crate) file: String,
    pub(crate) title: String,
    pub(crate) project: String,
    pub(crate) status: String,
    pub(crate) duration_ms: u64,
    pub(crate) flaky: bool,
    pub(crate) error_message: Option<String>,
}

pub(crate) fn read_bounded_file(path: &Path, max_bytes: u64) -> Result<Vec<u8>> {
    let meta = fs::symlink_metadata(path)
        .with_context(|| format!("failed to stat artifact `{}`", path.display()))?;
    if meta.file_type().is_symlink() {
        anyhow::bail!("refusing to read symlink artifact `{}`", path.display());
    }
    if !meta.file_type().is_file() {
        anyhow::bail!("artifact `{}` is not a regular file", path.display());
    }
    if meta.len() > max_bytes {
        anyhow::bail!(
            "artifact `{}` exceeds maximum size of {} bytes (got {} bytes)",
            path.display(),
            max_bytes,
            meta.len()
        );
    }

    let mut open_opts = fs::OpenOptions::new();
    open_opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = open_opts
        .open(path)
        .with_context(|| format!("failed to open artifact `{}`", path.display()))?;
    let mut buf = Vec::with_capacity(meta.len().min(max_bytes) as usize);
    file.take(max_bytes + 1)
        .read_to_end(&mut buf)
        .with_context(|| format!("failed to read artifact `{}`", path.display()))?;
    if buf.len() as u64 > max_bytes {
        anyhow::bail!(
            "artifact `{}` exceeds maximum size of {} bytes",
            path.display(),
            max_bytes
        );
    }
    Ok(buf)
}

pub(crate) fn round2(v: f64) -> f64 {
    if !v.is_finite() {
        0.0
    } else {
        (v * 100.0).round() / 100.0
    }
}

pub(crate) fn round4(v: f64) -> f64 {
    if !v.is_finite() {
        0.0
    } else {
        (v * 10_000.0).round() / 10_000.0
    }
}

pub(crate) fn is_failing_status(s: &str) -> bool {
    matches!(
        s.to_ascii_lowercase().as_str(),
        "failed" | "timedout" | "timed_out" | "interrupted"
    )
}

fn collect_playwright_suite_records(
    suite: &Value,
    parent_titles: &[String],
    out: &mut Vec<RawTestRecord>,
) {
    let suite_title = suite
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let suite_file = suite
        .get("file")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut next_titles = parent_titles.to_vec();
    if !suite_title.is_empty() && suite_title != suite_file {
        next_titles.push(suite_title.to_string());
    }

    if let Some(specs) = suite.get("specs").and_then(Value::as_array) {
        for spec in specs {
            let spec_title = spec
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let spec_file = spec
                .get("file")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(suite_file)
                .to_string();
            let mut full_title_path = next_titles.clone();
            if !spec_title.is_empty() {
                full_title_path.push(spec_title.clone());
            }
            if let Some(tests) = spec.get("tests").and_then(Value::as_array) {
                for t in tests {
                    let project_name = t
                        .get("projectName")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let results = t.get("results").and_then(Value::as_array);
                    let last_res = results.and_then(|arr| arr.last());
                    let status = last_res
                        .and_then(|r| r.get("status"))
                        .and_then(Value::as_str)
                        .unwrap_or("skipped")
                        .to_string();
                    let retry = last_res
                        .and_then(|r| r.get("retry"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as usize;
                    let duration_ms = last_res
                        .and_then(|r| r.get("duration"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let error_message = last_res.and_then(|r| {
                        r.get("error")
                            .and_then(|e| e.get("message"))
                            .and_then(Value::as_str)
                            .or_else(|| {
                                r.get("errors")
                                    .and_then(Value::as_array)
                                    .and_then(|errs| errs.first())
                                    .and_then(|e| e.get("message"))
                                    .and_then(Value::as_str)
                            })
                            .map(ToString::to_string)
                    });
                    let attachments = last_res
                        .and_then(|r| r.get("attachments"))
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|a| serde_json::from_value::<RawAttachment>(a.clone()).ok())
                                .collect()
                        })
                        .unwrap_or_default();
                    out.push(RawTestRecord {
                        file: spec_file.clone(),
                        title: spec_title.clone(),
                        title_path: full_title_path.clone(),
                        project_name,
                        engine: String::new(),
                        status,
                        retry,
                        duration_ms,
                        error_message,
                        attachments,
                    });
                }
            }
        }
    }

    if let Some(child_suites) = suite.get("suites").and_then(Value::as_array) {
        for child in child_suites {
            collect_playwright_suite_records(child, &next_titles, out);
        }
    }
}

pub(crate) fn parse_results_json(raw_bytes: &[u8]) -> Result<Vec<RawTestRecord>> {
    let val: Value = serde_json::from_slice(raw_bytes).context("invalid JSON in results file")?;
    if let Some(suites) = val.get("suites").and_then(Value::as_array) {
        let mut out = Vec::new();
        for suite in suites {
            collect_playwright_suite_records(suite, &[], &mut out);
        }
        return Ok(out);
    }
    if let Some(arr) = val.get("tests").and_then(Value::as_array) {
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let rec: RawTestRecord = serde_json::from_value(item.clone())
                .context("invalid test entry in results.json")?;
            out.push(rec);
        }
        return Ok(out);
    }
    if val.is_array() {
        let records: Vec<RawTestRecord> =
            serde_json::from_value(val).context("invalid test array in results file")?;
        return Ok(records);
    }
    anyhow::bail!("results file must contain a `suites` or `tests` array, or be a JSON array of test records");
}
