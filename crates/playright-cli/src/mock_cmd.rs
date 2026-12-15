//! Deterministic Network Mock Vault CLI (`playright mock list|inspect|verify|clean`).

use anyhow::{Context, Result};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

#[derive(Debug, Subcommand)]
pub enum MockSubcommand {
    /// List recorded mock vaults
    List {
        /// Override mock vault directory (default: .playright/mocks)
        #[arg(long)]
        mock_dir: Option<PathBuf>,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Inspect recorded requests/responses inside a mock vault
    Inspect {
        /// Vault filename, slug, or test title substring
        vault: String,
        /// Override mock vault directory (default: .playright/mocks)
        #[arg(long)]
        mock_dir: Option<PathBuf>,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Validate mock vault files and scan for unredacted secrets
    Verify {
        /// Override mock vault directory (default: .playright/mocks)
        #[arg(long)]
        mock_dir: Option<PathBuf>,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Remove mock vault files
    Clean {
        /// Override mock vault directory (default: .playright/mocks)
        #[arg(long)]
        mock_dir: Option<PathBuf>,
        /// Only remove vaults older than N days
        #[arg(long)]
        older_than: Option<u64>,
        /// Preview which files would be removed without deleting them
        #[arg(long)]
        dry_run: bool,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MockVaultFile {
    pub version: u32,
    pub test_id: String,
    #[serde(default)]
    pub recorded_at: String,
    #[serde(default)]
    pub entries: Vec<MockVaultEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MockVaultEntry {
    pub key: String,
    pub request: MockVaultRequest,
    pub response: MockVaultResponse,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MockVaultRequest {
    pub method: String,
    pub url: String,
    #[serde(default)]
    pub canonical_url: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub body_hash: Option<String>,
    #[serde(default)]
    pub body_preview: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MockVaultResponse {
    pub status: u16,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub body_encoding: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultSummary {
    pub file: String,
    pub path: String,
    pub test_id: String,
    pub entries: usize,
    pub size_bytes: u64,
    pub recorded_at: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyFinding {
    pub file: String,
    pub severity: String,
    pub location: String,
    pub message: String,
}

pub fn validate_mock_flag(raw: &str) -> Result<String> {
    let norm = raw.trim().to_ascii_lowercase();
    match norm.as_str() {
        "record" | "replay" | "auto" | "off" => Ok(norm),
        other => anyhow::bail!(
            "Invalid --mock mode '{other}'. Expected one of: record, replay, auto, off"
        ),
    }
}

pub fn resolve_mock_dir(cwd: &Path, override_dir: Option<&Path>) -> PathBuf {
    if let Some(d) = override_dir {
        return if d.is_absolute() {
            d.to_path_buf()
        } else {
            cwd.join(d)
        };
    }
    if let Ok(raw) = std::env::var("PLAYRIGHT_MOCK_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            return if p.is_absolute() { p } else { cwd.join(p) };
        }
    }
    cwd.join(".playright").join("mocks")
}

pub fn run_mock_command(action: MockSubcommand, global_json: bool) -> Result<i32> {
    let cwd = std::env::current_dir()?;
    match action {
        MockSubcommand::List { mock_dir, json } => {
            let dir = resolve_mock_dir(&cwd, mock_dir.as_deref());
            cmd_list(&dir, json || global_json)
        }
        MockSubcommand::Inspect {
            vault,
            mock_dir,
            json,
        } => {
            let dir = resolve_mock_dir(&cwd, mock_dir.as_deref());
            cmd_inspect(&dir, &vault, json || global_json)
        }
        MockSubcommand::Verify { mock_dir, json } => {
            let dir = resolve_mock_dir(&cwd, mock_dir.as_deref());
            cmd_verify(&dir, json || global_json)
        }
        MockSubcommand::Clean {
            mock_dir,
            older_than,
            dry_run,
            json,
        } => {
            let dir = resolve_mock_dir(&cwd, mock_dir.as_deref());
            cmd_clean(&dir, older_than, dry_run, json || global_json)
        }
    }
}

fn discover_vault_files(dir: &Path) -> Result<Vec<PathBuf>> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut files = Vec::new();
    for entry in fs::read_dir(dir).with_context(|| format!("failed to read {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        // Never follow symlinks inside the mock vault directory.
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name.ends_with(".mock.json") {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

fn cmd_list(dir: &Path, as_json: bool) -> Result<i32> {
    let files = discover_vault_files(dir)?;
    let mut summaries = Vec::new();
    for path in files {
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        let size_bytes = fs::symlink_metadata(&path).map(|m| m.len()).unwrap_or(0);
        let parsed: Option<MockVaultFile> = fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok());
        summaries.push(VaultSummary {
            file: file_name,
            path: path.display().to_string(),
            test_id: parsed
                .as_ref()
                .map(|v| v.test_id.clone())
                .unwrap_or_else(|| "<invalid json>".to_string()),
            entries: parsed.as_ref().map(|v| v.entries.len()).unwrap_or(0),
            size_bytes,
            recorded_at: parsed
                .as_ref()
                .map(|v| v.recorded_at.clone())
                .unwrap_or_default(),
        });
    }

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "mockDir": dir.display().to_string(),
                "total": summaries.len(),
                "vaults": summaries,
            }))?
        );
        return Ok(0);
    }

    if summaries.is_empty() {
        println!("No mock vaults found in {}", dir.display());
        println!("Record mocks with: playright test --mock=record");
        return Ok(0);
    }

    println!("Mock vaults in {} ({}):", dir.display(), summaries.len());
    for s in &summaries {
        let kb = (s.size_bytes as f64) / 1024.0;
        println!(
            "  - {} ({} entries, {:.1} KB) — {}",
            s.file, s.entries, kb, s.test_id
        );
    }
    Ok(0)
}

fn cmd_inspect(dir: &Path, query: &str, as_json: bool) -> Result<i32> {
    let files = discover_vault_files(dir)?;
    let query_lower = query.to_lowercase();
    let mut exact_match: Option<(PathBuf, MockVaultFile)> = None;
    let mut partial_match: Option<(PathBuf, MockVaultFile)> = None;

    for path in files {
        let fname = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_lowercase();
        let raw = match fs::read_to_string(&path) {
            Ok(r) => r,
            Err(_) => continue,
        };
        let parsed: MockVaultFile = match serde_json::from_str(&raw) {
            Ok(p) => p,
            Err(_) => continue,
        };
        if fname == query_lower {
            exact_match = Some((path, parsed));
            break;
        }
        if partial_match.is_none()
            && (fname.contains(&query_lower)
                || parsed.test_id.to_lowercase().contains(&query_lower))
        {
            partial_match = Some((path, parsed));
        }
    }

    let Some((path, vault)) = exact_match.or(partial_match) else {
        anyhow::bail!("No mock vault matching '{query}' found in {}", dir.display());
    };

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "path": path.display().to_string(),
                "vault": vault,
            }))?
        );
        return Ok(0);
    }

    println!("Vault: {}", path.display());
    println!("Test:  {}", vault.test_id);
    println!("Recorded: {}", vault.recorded_at);
    println!("Entries ({}):", vault.entries.len());
    for (idx, e) in vault.entries.iter().enumerate() {
        let ct = e
            .response
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
            .map(|(_, v)| v.as_str())
            .unwrap_or("unknown");
        println!(
            "  [{}] {} {} -> {} ({}, {} bytes)",
            idx + 1,
            e.request.method,
            if e.request.canonical_url.is_empty() {
                &e.request.url
            } else {
                &e.request.canonical_url
            },
            e.response.status,
            ct,
            e.response.body.len()
        );
    }
    Ok(0)
}

pub fn verify_vault_dir(dir: &Path) -> Result<(usize, Vec<VerifyFinding>)> {
    let files = discover_vault_files(dir)?;
    let mut findings = Vec::new();
    for path in &files {
        let fname = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        let raw = match fs::read_to_string(path) {
            Ok(r) => r,
            Err(err) => {
                findings.push(VerifyFinding {
                    file: fname,
                    severity: "error".to_string(),
                    location: "file".to_string(),
                    message: format!("unreadable vault file: {err}"),
                });
                continue;
            }
        };
        let vault: MockVaultFile = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(err) => {
                findings.push(VerifyFinding {
                    file: fname,
                    severity: "error".to_string(),
                    location: "json".to_string(),
                    message: format!("invalid vault JSON: {err}"),
                });
                continue;
            }
        };
        if vault.version != 1 {
            findings.push(VerifyFinding {
                file: fname.clone(),
                severity: "error".to_string(),
                location: "version".to_string(),
                message: format!("unsupported vault version {}", vault.version),
            });
        }
        if vault.test_id.trim().is_empty() {
            findings.push(VerifyFinding {
                file: fname.clone(),
                severity: "error".to_string(),
                location: "testId".to_string(),
                message: "missing testId".to_string(),
            });
        }
        for (idx, entry) in vault.entries.iter().enumerate() {
            scan_headers(&fname, idx, "request.headers", &entry.request.headers, &mut findings);
            scan_headers(&fname, idx, "response.headers", &entry.response.headers, &mut findings);
            scan_text_for_secrets(&fname, idx, "key", &entry.key, &mut findings);
            scan_url_query_secrets(&fname, idx, "key", &entry.key, &mut findings);
            scan_text_for_secrets(&fname, idx, "request.url", &entry.request.url, &mut findings);
            scan_url_query_secrets(&fname, idx, "request.url", &entry.request.url, &mut findings);
            scan_text_for_secrets(
                &fname,
                idx,
                "request.canonicalUrl",
                &entry.request.canonical_url,
                &mut findings,
            );
            scan_url_query_secrets(
                &fname,
                idx,
                "request.canonicalUrl",
                &entry.request.canonical_url,
                &mut findings,
            );
            if let Some(ref preview) = entry.request.body_preview {
                scan_text_for_secrets(&fname, idx, "request.bodyPreview", preview, &mut findings);
            }
            scan_text_for_secrets(&fname, idx, "response.body", &entry.response.body, &mut findings);
        }
    }
    Ok((files.len(), findings))
}

fn scan_headers(
    file: &str,
    entry_idx: usize,
    section: &str,
    headers: &BTreeMap<String, String>,
    findings: &mut Vec<VerifyFinding>,
) {
    const SENSITIVE_HEADERS: &[&str] = &[
        "authorization",
        "proxy-authorization",
        "cookie",
        "set-cookie",
        "x-api-key",
        "x-auth-token",
        "x-csrf-token",
        "x-xsrf-token",
        "x-session-token",
        "x-access-token",
        "api-key",
    ];
    for (k, v) in headers {
        let kl = k.to_ascii_lowercase();
        let trimmed = v.trim();
        if SENSITIVE_HEADERS.contains(&kl.as_str())
            && !trimmed.is_empty()
            && trimmed != "<redacted>"
        {
            findings.push(VerifyFinding {
                file: file.to_string(),
                severity: "error".to_string(),
                location: format!("entries[{entry_idx}].{section}.{k}"),
                message: format!("unredacted sensitive header '{k}'"),
            });
        }
    }
}

fn scan_text_for_secrets(
    file: &str,
    entry_idx: usize,
    section: &str,
    text: &str,
    findings: &mut Vec<VerifyFinding>,
) {
    if text.is_empty() {
        return;
    }
    let patterns: &[(&str, &str)] = &[
        ("sk_live_", "Stripe live secret key"),
        ("sk_test_", "Stripe test secret key"),
        ("rk_live_", "Stripe restricted key"),
        ("ghp_", "GitHub personal access token"),
        ("gho_", "GitHub OAuth token"),
        ("github_pat_", "GitHub fine-grained PAT"),
        ("AIza", "Google API key"),
        ("xoxb-", "Slack bot token"),
        ("xoxp-", "Slack user token"),
        ("-----BEGIN PRIVATE KEY-----", "PEM private key"),
        ("-----BEGIN RSA PRIVATE KEY-----", "RSA private key"),
    ];
    for (needle, label) in patterns {
        if text.contains(needle) {
            findings.push(VerifyFinding {
                file: file.to_string(),
                severity: "error".to_string(),
                location: format!("entries[{entry_idx}].{section}"),
                message: format!("potential unredacted secret detected: {label}"),
            });
        }
    }
    // Check for JWTs (`eyJ...eyJ...`)
    if contains_jwt(text) {
        findings.push(VerifyFinding {
            file: file.to_string(),
            severity: "error".to_string(),
            location: format!("entries[{entry_idx}].{section}"),
            message: "potential unredacted JWT detected".to_string(),
        });
    }
    // Check for any `Bearer <token>` where token is not `<redacted>`
    let mut rest = text;
    while let Some(pos) = rest.find("Bearer ") {
        let after = &rest[pos + 7..];
        let tok: String = after
            .chars()
            .take_while(|c| !c.is_whitespace() && *c != '"' && *c != '\'' && *c != ',')
            .collect();
        if tok.len() >= 8 && tok != "<redacted>" {
            findings.push(VerifyFinding {
                file: file.to_string(),
                severity: "error".to_string(),
                location: format!("entries[{entry_idx}].{section}"),
                message: "potential unredacted Bearer token detected".to_string(),
            });
            break;
        }
        rest = after;
    }
}

fn scan_url_query_secrets(
    file: &str,
    entry_idx: usize,
    section: &str,
    text: &str,
    findings: &mut Vec<VerifyFinding>,
) {
    const SENSITIVE_PARAMS: &[&str] = &[
        "password",
        "passwd",
        "pwd",
        "secret",
        "api_key",
        "apikey",
        "api-key",
        "access_token",
        "access-token",
        "refresh_token",
        "refresh-token",
        "id_token",
        "id-token",
        "private_key",
        "private-key",
        "token",
        "auth",
        "session_id",
        "session-id",
        "sig",
        "signature",
    ];
    let Some(q_pos) = text.find('?') else {
        return;
    };
    let query_part = text[q_pos + 1..].split('#').next().unwrap_or("");
    for pair in query_part.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        let kl = k.to_ascii_lowercase();
        let vl = v.trim();
        if SENSITIVE_PARAMS.contains(&kl.as_str())
            && !vl.is_empty()
            && !vl.eq_ignore_ascii_case("<redacted>")
            && !vl.eq_ignore_ascii_case("%3credacted%3e")
        {
            findings.push(VerifyFinding {
                file: file.to_string(),
                severity: "error".to_string(),
                location: format!("entries[{entry_idx}].{section}"),
                message: format!("unredacted sensitive query param '{k}'"),
            });
        }
    }
}

fn contains_jwt(text: &str) -> bool {
    let mut rest = text;
    while let Some(pos) = rest.find("eyJ") {
        let candidate = &rest[pos..];
        let token: String = candidate
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_' || *c == '.')
            .collect();
        let parts: Vec<&str> = token.split('.').collect();
        if parts.len() == 3
            && parts[0].len() >= 10
            && parts[1].starts_with("eyJ")
            && parts[1].len() >= 10
            && parts[2].len() >= 10
        {
            return true;
        }
        rest = &rest[pos + 3..];
    }
    false
}

fn cmd_verify(dir: &Path, as_json: bool) -> Result<i32> {
    let (checked, findings) = verify_vault_dir(dir)?;
    let ok = findings.is_empty();
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "mockDir": dir.display().to_string(),
                "checkedVaults": checked,
                "passed": ok,
                "findings": findings,
            }))?
        );
        return Ok(if ok { 0 } else { 1 });
    }

    if ok {
        println!("Verified {checked} mock vault(s) in {}: 0 issues found.", dir.display());
        return Ok(0);
    }

    eprintln!(
        "Mock vault verification failed ({} issue(s) across {checked} vault(s)):",
        findings.len()
    );
    for f in &findings {
        eprintln!("  [{}] {} ({}): {}", f.severity, f.file, f.location, f.message);
    }
    Ok(1)
}

fn cmd_clean(dir: &Path, older_than_days: Option<u64>, dry_run: bool, as_json: bool) -> Result<i32> {
    let files = discover_vault_files(dir)?;
    let cutoff = older_than_days.map(|days| {
        SystemTime::now()
            .checked_sub(Duration::from_secs(days.saturating_mul(86_400)))
            .unwrap_or(SystemTime::UNIX_EPOCH)
    });

    let mut removed = Vec::new();
    for path in files {
        if let Some(cutoff_time) = cutoff {
            let modified = fs::symlink_metadata(&path)
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::now());
            if modified > cutoff_time {
                continue;
            }
        }
        let fname = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        if !dry_run {
            fs::remove_file(&path)
                .with_context(|| format!("failed to remove {}", path.display()))?;
        }
        removed.push(fname);
    }

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "mockDir": dir.display().to_string(),
                "dryRun": dry_run,
                "removed": removed,
            }))?
        );
        return Ok(0);
    }

    if removed.is_empty() {
        println!("No mock vaults matched cleanup criteria in {}", dir.display());
    } else if dry_run {
        println!("Would remove {} mock vault(s):", removed.len());
        for f in &removed {
            println!("  - {f}");
        }
    } else {
        println!("Removed {} mock vault(s) from {}", removed.len(), dir.display());
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn make_temp_dir(label: &str) -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "playright-mock-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_vault(auth_val: &str, body: &str) -> MockVaultFile {
        let mut req_headers = BTreeMap::new();
        req_headers.insert("authorization".to_string(), auth_val.to_string());
        req_headers.insert("content-type".to_string(), "application/json".to_string());
        MockVaultFile {
            version: 1,
            test_id: "tests/checkout.spec.ts::completes order".to_string(),
            recorded_at: "2026-12-15T18:00:00Z".to_string(),
            entries: vec![MockVaultEntry {
                key: "POST localhost/api/orders#abc123".to_string(),
                request: MockVaultRequest {
                    method: "POST".to_string(),
                    url: "http://localhost:3000/api/orders".to_string(),
                    canonical_url: "localhost/api/orders".to_string(),
                    headers: req_headers,
                    body_hash: Some("abc123".to_string()),
                    body_preview: Some("{\"amount\":4200}".to_string()),
                },
                response: MockVaultResponse {
                    status: 200,
                    headers: BTreeMap::from([(
                        "content-type".to_string(),
                        "application/json".to_string(),
                    )]),
                    body: body.to_string(),
                    body_encoding: Some("utf8".to_string()),
                },
            }],
        }
    }

    #[test]
    fn validate_mock_flag_accepts_known_modes() {
        assert_eq!(validate_mock_flag("record").unwrap(), "record");
        assert_eq!(validate_mock_flag("REPLAY").unwrap(), "replay");
        assert_eq!(validate_mock_flag(" auto ").unwrap(), "auto");
        assert_eq!(validate_mock_flag("off").unwrap(), "off");
        assert!(validate_mock_flag("invalid").is_err());
    }

    #[test]
    fn verify_passes_for_redacted_vault() {
        let dir = make_temp_dir("pass");
        let vault = sample_vault("<redacted>", "{\"id\":\"ord_123\"}");
        fs::write(
            dir.join("checkout.mock.json"),
            serde_json::to_string_pretty(&vault).unwrap(),
        )
        .unwrap();

        let (count, findings) = verify_vault_dir(&dir).unwrap();
        assert_eq!(count, 1);
        assert!(findings.is_empty(), "expected no findings, got {findings:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_flags_unredacted_headers_and_secrets() {
        let dir = make_temp_dir("fail");
        let fake_jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.signaturepart123";
        let mut vault = sample_vault(
            "Bearer supersecrettoken123",
            &format!("Bearer <redacted> then Bearer leakedsecondtok99 {{\"jwt\":\"{fake_jwt}\"}}"),
        );
        vault.entries[0].request.canonical_url =
            "localhost/api/orders?api_key=rawsecret123".to_string();
        fs::write(
            dir.join("leaky.mock.json"),
            serde_json::to_string_pretty(&vault).unwrap(),
        )
        .unwrap();

        let (count, findings) = verify_vault_dir(&dir).unwrap();
        assert_eq!(count, 1);
        assert!(findings.iter().any(|f| f.message.contains("authorization")));
        assert!(findings.iter().any(|f| f.message.contains("JWT")));
        assert!(findings.iter().any(|f| f.message.contains("Bearer")));
        assert!(findings.iter().any(|f| f.message.contains("api_key")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clean_respects_dry_run() {
        let dir = make_temp_dir("clean");
        let p = dir.join("a.mock.json");
        fs::write(&p, "{}").unwrap();

        assert_eq!(cmd_clean(&dir, None, true, false).unwrap(), 0);
        assert!(p.exists());
        assert_eq!(cmd_clean(&dir, None, false, false).unwrap(), 0);
        assert!(!p.exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
