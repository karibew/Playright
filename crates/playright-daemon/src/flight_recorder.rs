//! Zero-Overhead In-Daemon "Black-Box Flight Recorder" for Attempt-0 Failure Traces (#231).
//!
//! Each `HOT` session maintains a low-contention bounded circular ring buffer (strictly capped at
//! `<= 6 MiB` by default and immediately evicted to `0` bytes when a tab transitions to `FROZEN`
//! or `COLD`, or when its test context / session is released, per `ADR-001`).
//!
//! While tests pass, recording performs zero disk I/O and zero extra browser round-trips, storing
//! strictly secret-redacted (`ADR-006`) action boundaries, console logs/errors, network exchange
//! summaries, compact DOM/ARIA snapshots, and already-captured WebP keyframes. On Attempt-0's
//! first failure (or via `Command::ExportFlightRecord`), the recorder materializes a
//! `playright show-trace`-compatible `.zip` bundle (`trace.trace`, `trace.network`, `resources/*`)
//! alongside a redacted JSON AI Failure Capsule (`0600` files, `0700` dirs, `retention-v1` tracked).

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use playright_engine::{CaptureOptions, EnginePage, InteractiveElementRaw};
use playright_protocol::{
    BatchStep, Command, ElementRefSummary, EngineKind, ErrorCode, ExportFlightRecordOpts,
    HistoryDirection, LocatorActionKind, LocatorAssertionKind, LocatorChain, PageAssertionKind,
    TelemetryEventKind, ViewportConfig, is_sensitive_query_key,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::config::RuntimePaths;
use crate::recorder::value_looks_secret;
use crate::retention::{self, Kind};
use crate::session::{CodedAppError, SessionEntry};

/// Default hard memory ceiling per `HOT` tab (`6 MiB`, keeping 4 hot tabs <= 24 MiB under `ADR-001`).
pub const DEFAULT_FLIGHT_RECORDER_MAX_BYTES: usize = 6 * 1024 * 1024;
/// Floor for configurable byte caps in unit tests (`1 KiB`).
pub const MIN_FLIGHT_RECORDER_MAX_BYTES: usize = 1024;
/// Schema version for [`FlightFailureCapsule`].
pub const FLIGHT_CAPSULE_SCHEMA_VERSION: u32 = 1;

const MAX_DOM_SNIPPET_BYTES: usize = 8 * 1024;
const MAX_ARIA_SNAPSHOT_BYTES: usize = 8 * 1024;
const MAX_CONSOLE_TEXT_BYTES: usize = 4 * 1024;
const MAX_ERROR_TEXT_BYTES: usize = 8 * 1024;
const MAX_PARAM_JSON_BYTES: usize = 4 * 1024;
const MAX_URL_BYTES: usize = 2 * 1024;
const MAX_HEADER_COUNT: usize = 32;
const MAX_HEADER_VALUE_BYTES: usize = 512;
const MAX_IN_FLIGHT_REQUESTS: usize = 64;
const MAX_SINGLE_KEYFRAME_BYTES: usize = 2 * 1024 * 1024;

const ZIP_LOCAL_HEADER_SIG: u32 = 0x0403_4b50;
const ZIP_CENTRAL_HEADER_SIG: u32 = 0x0201_4b50;
const ZIP_EOCD_SIG: u32 = 0x0605_4b50;
const ZIP_METHOD_STORE: u16 = 0;
const ZIP_UTF8_FLAG: u16 = 0x0800;

static MONOTONIC_ORIGIN: OnceLock<Instant> = OnceLock::new();
static EXPORT_NONCE: AtomicU64 = AtomicU64::new(1);

/// Monotonic milliseconds since daemon process start.
pub fn flight_monotonic_ms() -> f64 {
    let origin = MONOTONIC_ORIGIN.get_or_init(Instant::now);
    origin.elapsed().as_secs_f64() * 1000.0
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn next_nonce() -> u64 {
    EXPORT_NONCE.fetch_add(1, Ordering::Relaxed)
}

// ---------------------------------------------------------------------------
// Strict Pre-Storage & Export Secret Redaction (ADR-006)
// ---------------------------------------------------------------------------

const SENSITIVE_FIELD_NAMES: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "cookie",
    "set-cookie",
    "x-api-key",
    "x-auth-token",
    "x-access-token",
    "x-csrf-token",
    "x-xsrf-token",
    "api-key",
    "api_key",
    "apikey",
    "access-token",
    "access_token",
    "accesstoken",
    "refresh-token",
    "refresh_token",
    "refreshtoken",
    "auth-token",
    "auth_token",
    "authtoken",
    "session-token",
    "session_token",
    "sessiontoken",
    "id-token",
    "id_token",
    "idtoken",
    "client-secret",
    "client_secret",
    "clientsecret",
    "private-key",
    "private_key",
    "privatekey",
    "secret-key",
    "secret_key",
    "secretkey",
    "secret",
    "token",
    "password",
    "passwd",
    "pwd",
    "passphrase",
    "credential",
    "credentials",
];

const VENDOR_SECRET_PREFIXES: &[&str] = &[
    "sk_live_",
    "sk_test_",
    "rk_live_",
    "rk_test_",
    "whsec_",
    "github_pat_",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "xoxr-",
    "xoxs-",
    "sk-proj-",
    "sk-ant-",
];

pub fn is_sensitive_field_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if lower.starts_with("sec-fetch-") || lower.starts_with("sec-ch-") || lower == "sec-websocket-version" {
        return false;
    }
    SENSITIVE_FIELD_NAMES.contains(&lower.as_str())
        || lower.contains("cookie")
        || lower.contains("authorization")
        || lower.ends_with("_secret")
        || lower.ends_with("-secret")
        || lower.ends_with("_token")
        || lower.ends_with("-token")
        || lower.ends_with("_password")
        || lower.ends_with("-password")
        || lower.ends_with("_key")
        || lower.ends_with("-key")
}

fn is_sensitive_target_descriptor(desc: &str) -> bool {
    let lower = desc.to_ascii_lowercase();
    [
        "password",
        "passwd",
        "passphrase",
        "secret",
        "token",
        "api_key",
        "api-key",
        "apikey",
        "otp",
        "passcode",
        "cvv",
        "cc-number",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+' | b'/' | b'=')
}

fn is_b64url_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let budget = max_bytes.saturating_sub(3);
    let mut end = 0;
    for (idx, ch) in s.char_indices() {
        let next = idx + ch.len_utf8();
        if next > budget {
            break;
        }
        end = next;
    }
    let mut out = String::with_capacity(end + 3);
    out.push_str(&s[..end]);
    out.push('…');
    out
}

fn redact_auth_vault_paths(input: &str) -> String {
    if !input.contains(".auth") {
        return input.to_string();
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let boundary_ok = i == 0
            || matches!(
                bytes[i - 1],
                b'/' | b'\\' | b' ' | b'\t' | b'\n' | b'\r' | b'"' | b'\'' | b'=' | b'(' | b'['
            );
        if boundary_ok && bytes[i..].starts_with(b".auth") {
            let after = i + 5;
            if after < bytes.len() && matches!(bytes[after], b'/' | b'\\') {
                let sep = bytes[after] as char;
                let mut j = after + 1;
                while j < bytes.len()
                    && !bytes[j].is_ascii_whitespace()
                    && !matches!(
                        bytes[j],
                        b'"' | b'\'' | b',' | b';' | b')' | b']' | b'}' | b'>' | b'<' | b'?' | b'#'
                    )
                {
                    j += 1;
                }
                out.push_str(".auth");
                out.push(sep);
                out.push_str("[REDACTED]");
                i = j;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_html_sensitive_inputs(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    if !lower.contains("<input") {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(rel_start) = rest.to_ascii_lowercase().find("<input") {
        out.push_str(&rest[..rel_start]);
        let tag_slice = &rest[rel_start..];
        let Some(tag_end) = tag_slice.find('>') else {
            out.push_str(tag_slice);
            return out;
        };
        let tag = &tag_slice[..=tag_end];
        let tag_lower = tag.to_ascii_lowercase();
        let is_sensitive = tag_lower.contains("type=\"password\"")
            || tag_lower.contains("type='password'")
            || tag_lower.contains("type=password")
            || is_sensitive_target_descriptor(&tag_lower);
        if is_sensitive {
            out.push_str(&redact_attr_value_in_tag(tag, "value"));
        } else {
            out.push_str(tag);
        }
        rest = &tag_slice[tag_end + 1..];
    }
    out.push_str(rest);
    out
}

fn redact_attr_value_in_tag(tag: &str, attr_name: &str) -> String {
    let bytes = tag.as_bytes();
    let needle = attr_name.as_bytes();
    let mut out = String::with_capacity(tag.len());
    let mut i = 0;
    while i < bytes.len() {
        let boundary_ok = i > 0 && bytes[i - 1].is_ascii_whitespace();
        if boundary_ok
            && i + needle.len() < bytes.len()
            && bytes[i..i + needle.len()].eq_ignore_ascii_case(needle)
            && bytes[i + needle.len()] == b'='
        {
            let mut v_start = i + needle.len() + 1;
            let quote = if v_start < bytes.len() && matches!(bytes[v_start], b'"' | b'\'') {
                let q = bytes[v_start];
                v_start += 1;
                Some(q)
            } else {
                None
            };
            let mut v_end = v_start;
            while v_end < bytes.len() {
                if let Some(q) = quote {
                    if bytes[v_end] == q {
                        break;
                    }
                } else if bytes[v_end].is_ascii_whitespace() || bytes[v_end] == b'>' {
                    break;
                }
                v_end += 1;
            }
            out.push_str(&tag[i..v_start]);
            out.push_str("[REDACTED]");
            if let Some(q) = quote {
                if v_end < bytes.len() && bytes[v_end] == q {
                    out.push(q as char);
                    i = v_end + 1;
                    continue;
                }
            }
            i = v_end;
            continue;
        }
        let ch = tag[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_pem_blocks(input: &str) -> String {
    if !input.contains("-----BEGIN ") {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("-----BEGIN ") {
        let after_begin = &rest[start..];
        let Some(hdr_end) = after_begin.find("-----") else {
            break;
        };
        let after_first = &after_begin[hdr_end + 5..];
        let Some(line_end) = after_first.find("-----") else {
            break;
        };
        let label = &after_first[..line_end];
        if !label.to_ascii_uppercase().contains("PRIVATE KEY") {
            out.push_str(&rest[..start + 11]);
            rest = &rest[start + 11..];
            continue;
        }
        out.push_str(&rest[..start]);
        out.push_str("[REDACTED_PRIVATE_KEY]");
        if let Some(end_marker) = after_begin.find("-----END ") {
            let tail = &after_begin[end_marker + 9..];
            if let Some(close_dashes) = tail.find("-----") {
                rest = &tail[close_dashes + 5..];
                continue;
            }
        }
        return out;
    }
    out.push_str(rest);
    out
}

fn next_authority_start(text: &str) -> Option<usize> {
    for (colon, _) in text.match_indices(':') {
        let before = &text[..colon];
        let scheme_start = before
            .char_indices()
            .rev()
            .take_while(|(_, c)| c.is_ascii_alphanumeric())
            .last()
            .map_or(colon, |(i, _)| i);
        let scheme = &before[scheme_start..];
        let after = &text[colon + 1..];
        if ["http", "https", "ws", "wss", "ftp"]
            .iter()
            .any(|s| scheme.eq_ignore_ascii_case(s))
        {
            let slashes = after.chars().take_while(|c| matches!(c, '/' | '\\')).count();
            if slashes > 0 {
                return Some(colon + 1 + slashes);
            }
        }
        if after.starts_with("//") && !scheme.is_empty() {
            return Some(colon + 3);
        }
    }
    None
}

fn redact_url_userinfo_and_params(text: &str) -> String {
    let mut without_userinfo = String::with_capacity(text.len());
    let mut remaining = text;
    while let Some(start) = next_authority_start(remaining) {
        let (head, tail) = remaining.split_at(start);
        without_userinfo.push_str(head);
        let authority_end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, '/' | '\\' | '?' | '#'))
            .unwrap_or(tail.len());
        match tail[..authority_end].rfind('@') {
            Some(at) => {
                without_userinfo.push_str("[REDACTED]");
                remaining = &tail[at..];
            }
            None => remaining = tail,
        }
    }
    without_userinfo.push_str(remaining);

    let clean_text = without_userinfo.as_str();
    let mut out = String::with_capacity(clean_text.len());
    let mut rest = clean_text;
    while let Some(pos) = rest.find(['?', '&', '#', ';']) {
        let (head, tail) = rest.split_at(pos + 1);
        out.push_str(head);
        let key_len = tail
            .find(|c: char| {
                !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '[' | ']' | '%'))
            })
            .unwrap_or(tail.len());
        let key = &tail[..key_len];
        let after_key = &tail[key_len..];
        if !key.is_empty()
            && after_key.starts_with('=')
            && (is_sensitive_query_key(key) || is_sensitive_field_name(key))
        {
            let value = &after_key[1..];
            let value_len = value
                .find(|c: char| {
                    c.is_whitespace()
                        || matches!(c, '&' | '#' | ';' | '"' | '\'' | '<' | '>' | ')' | '`')
                })
                .unwrap_or(value.len());
            out.push_str(key);
            out.push('=');
            if value_len > 0 {
                out.push_str("[REDACTED]");
            }
            rest = &value[value_len..];
        } else {
            rest = tail;
        }
    }
    out.push_str(rest);
    out
}

fn redact_jwts(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"eyJ") && (i == 0 || !is_b64url_byte(bytes[i - 1])) {
            let mut j = i;
            while j < bytes.len() && is_b64url_byte(bytes[j]) {
                j += 1;
            }
            if j - i >= 8 && j < bytes.len() && bytes[j] == b'.' {
                let p2_start = j + 1;
                if bytes[p2_start..].starts_with(b"eyJ") {
                    let mut k = p2_start;
                    while k < bytes.len() && is_b64url_byte(bytes[k]) {
                        k += 1;
                    }
                    if k - p2_start >= 8 && k < bytes.len() && bytes[k] == b'.' {
                        let p3_start = k + 1;
                        let mut m = p3_start;
                        while m < bytes.len() && is_b64url_byte(bytes[m]) {
                            m += 1;
                        }
                        if m - p3_start >= 8 {
                            out.push_str("[REDACTED_JWT]");
                            i = m;
                            continue;
                        }
                    }
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_auth_schemes(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let matched_scheme = if i == 0 || !bytes[i - 1].is_ascii_alphanumeric() {
            if bytes[i..].len() >= 7
                && bytes[i..i + 6].eq_ignore_ascii_case(b"bearer")
                && bytes[i + 6].is_ascii_whitespace()
            {
                Some(6usize)
            } else if bytes[i..].len() >= 6
                && bytes[i..i + 5].eq_ignore_ascii_case(b"basic")
                && bytes[i + 5].is_ascii_whitespace()
            {
                Some(5usize)
            } else {
                None
            }
        } else {
            None
        };

        if let Some(slen) = matched_scheme {
            let mut j = i + slen;
            while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                j += 1;
            }
            let tok_start = j;
            while j < bytes.len() && is_token_byte(bytes[j]) {
                j += 1;
            }
            if j - tok_start >= 4 {
                out.push_str(&input[i..tok_start]);
                out.push_str("[REDACTED]");
                i = j;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_vendor_keys(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let boundary_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if boundary_ok {
            let mut matched = false;
            for &prefix in VENDOR_SECRET_PREFIXES {
                if bytes[i..].starts_with(prefix.as_bytes()) {
                    let mut j = i + prefix.len();
                    while j < bytes.len()
                        && (bytes[j].is_ascii_alphanumeric() || matches!(bytes[j], b'_' | b'-'))
                    {
                        j += 1;
                    }
                    if j - (i + prefix.len()) >= 6 {
                        out.push_str("[REDACTED_KEY]");
                        i = j;
                        matched = true;
                        break;
                    }
                }
            }
            if matched {
                continue;
            }
            if bytes[i..].starts_with(b"AIza") {
                let mut j = i + 4;
                while j < bytes.len() && is_b64url_byte(bytes[j]) {
                    j += 1;
                }
                if j - i >= 24 {
                    out.push_str("[REDACTED_KEY]");
                    i = j;
                    continue;
                }
            }
            if (bytes[i..].starts_with(b"AKIA") || bytes[i..].starts_with(b"ASIA"))
                && i + 20 <= bytes.len()
                && bytes[i + 4..i + 20]
                    .iter()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
                && (i + 20 == bytes.len() || !bytes[i + 20].is_ascii_alphanumeric())
            {
                out.push_str("[REDACTED_KEY]");
                i += 20;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_sensitive_headers_and_pairs(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for (idx, line) in input.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(&redact_line_headers_and_pairs(line));
    }
    out
}

fn redact_line_headers_and_pairs(line: &str) -> String {
    let trimmed = line.trim_start();
    if let Some((raw_key, _rest)) = trimmed.split_once(':') {
        let key_clean = raw_key.trim().trim_matches(|c| c == '"' || c == '\'');
        if !key_clean.is_empty()
            && key_clean
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            && is_sensitive_field_name(key_clean)
            && !trimmed.starts_with('{')
        {
            let indent_len = line.len() - trimmed.len();
            let mut rewritten = String::with_capacity(line.len());
            rewritten.push_str(&line[..indent_len]);
            rewritten.push_str(raw_key);
            rewritten.push_str(": [REDACTED]");
            return rewritten;
        }
    }

    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            if let Some(close_q) = line[i + 1..].find('"') {
                let key = &line[i + 1..i + 1 + close_q];
                let after_key_idx = i + 1 + close_q + 1;
                if is_sensitive_field_name(key) && after_key_idx < bytes.len() {
                    let mut j = after_key_idx;
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < bytes.len() && bytes[j] == b':' {
                        j += 1;
                        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                            j += 1;
                        }
                        if j < bytes.len() && bytes[j] == b'"' {
                            let mut k = j + 1;
                            let mut escaped = false;
                            while k < bytes.len() {
                                if escaped {
                                    escaped = false;
                                } else if bytes[k] == b'\\' {
                                    escaped = true;
                                } else if bytes[k] == b'"' {
                                    break;
                                }
                                k += 1;
                            }
                            if k < bytes.len() && bytes[k] == b'"' {
                                out.push_str(&line[i..j + 1]);
                                out.push_str("[REDACTED]\"");
                                i = k + 1;
                                continue;
                            }
                        }
                    }
                }
            }
        }

        let boundary_ok = i == 0
            || !(bytes[i - 1].is_ascii_alphanumeric() || matches!(bytes[i - 1], b'_' | b'-'));
        if boundary_ok && bytes[i].is_ascii_alphabetic() {
            let mut k_end = i;
            while k_end < bytes.len()
                && (bytes[k_end].is_ascii_alphanumeric() || matches!(bytes[k_end], b'_' | b'-'))
            {
                k_end += 1;
            }
            let key = &line[i..k_end];
            if is_sensitive_field_name(key) && k_end < bytes.len() {
                if bytes[k_end] == b'=' {
                    let mut v_start = k_end + 1;
                    let quote =
                        if v_start < bytes.len() && matches!(bytes[v_start], b'"' | b'\'') {
                            let q = bytes[v_start];
                            v_start += 1;
                            Some(q)
                        } else {
                            None
                        };
                    let mut v_end = v_start;
                    while v_end < bytes.len() {
                        if let Some(q) = quote {
                            if bytes[v_end] == q {
                                break;
                            }
                        } else if bytes[v_end].is_ascii_whitespace()
                            || matches!(
                                bytes[v_end],
                                b';' | b',' | b'&' | b'"' | b'\'' | b')' | b'>' | b']' | b'}'
                            )
                        {
                            break;
                        }
                        v_end += 1;
                    }
                    if v_end > v_start {
                        if line[v_start..].starts_with("[REDACTED") {
                            if let Some(close_br) = line[v_start..].find(']') {
                                let after_br = v_start + close_br + 1;
                                out.push_str(&line[i..after_br]);
                                i = after_br;
                                continue;
                            }
                        }
                        out.push_str(&line[i..v_start]);
                        out.push_str("[REDACTED]");
                        if let Some(q) = quote {
                            if v_end < bytes.len() && bytes[v_end] == q {
                                out.push(q as char);
                                i = v_end + 1;
                                continue;
                            }
                        }
                        i = v_end;
                        continue;
                    }
                } else if bytes[k_end] == b':'
                    && k_end + 1 < bytes.len()
                    && bytes[k_end + 1] == b' '
                {
                    let v_start = k_end + 2;
                    let mut v_end = v_start;
                    while v_end < bytes.len()
                        && !matches!(bytes[v_end], b';' | b',' | b'\r' | b'\n')
                    {
                        v_end += 1;
                    }
                    if v_end > v_start {
                        out.push_str(&line[i..v_start]);
                        out.push_str("[REDACTED]");
                        i = v_end;
                        continue;
                    }
                }
            }
        }

        let ch = line[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Scrubs secrets (`Authorization`, `Cookie`, `Set-Cookie`, Bearer/Basic tokens, JWTs, vendor API
/// keys, PEM private keys, `.auth` file references, URL credentials/query tokens, HTML password
/// inputs, and inline sensitive key-value pairs) BEFORE storage in the Flight Recorder ring buffer.
pub fn redact_flight_secrets(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let s0 = redact_html_sensitive_inputs(text);
    let s1 = redact_pem_blocks(&s0);
    let s2 = redact_auth_vault_paths(&s1);
    let s3 = redact_url_userinfo_and_params(&s2);
    let s4 = redact_jwts(&s3);
    let s5 = redact_auth_schemes(&s4);
    let s6 = redact_vendor_keys(&s5);
    redact_sensitive_headers_and_pairs(&s6)
}

pub fn redact_flight_url(url: &str) -> String {
    truncate_utf8(&redact_flight_secrets(url), MAX_URL_BYTES)
}

pub fn redact_json_value(val: &Value, force_secret_value: bool) -> Value {
    match val {
        Value::String(s) => {
            if force_secret_value || value_looks_secret(s) {
                Value::String("[REDACTED]".to_string())
            } else {
                Value::String(redact_flight_secrets(s))
            }
        }
        Value::Array(arr) => Value::Array(
            arr.iter()
                .take(16)
                .map(|item| redact_json_value(item, force_secret_value))
                .collect(),
        ),
        Value::Object(map) => {
            let target_is_secret = force_secret_value
                || ["selector", "locator", "target"]
                    .iter()
                    .filter_map(|k| map.get(*k).and_then(Value::as_str))
                    .any(is_sensitive_target_descriptor);
            let mut out = serde_json::Map::with_capacity(map.len().min(24));
            for (k, v) in map.iter().take(24) {
                let key_sensitive = is_sensitive_field_name(k)
                    || (target_is_secret && matches!(k.as_str(), "value" | "text"));
                if key_sensitive {
                    out.insert(k.clone(), Value::String("[REDACTED]".to_string()));
                } else {
                    out.insert(k.clone(), redact_json_value(v, false));
                }
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

pub fn redact_headers_map(headers: &BTreeMap<String, String>) -> Vec<FlightHeader> {
    headers
        .iter()
        .take(MAX_HEADER_COUNT)
        .map(|(name, value)| {
            let safe_val = if is_sensitive_field_name(name) || value_looks_secret(value) {
                "[REDACTED]".to_string()
            } else {
                truncate_utf8(&redact_flight_secrets(value), MAX_HEADER_VALUE_BYTES)
            };
            FlightHeader {
                name: truncate_utf8(name, 128),
                value: safe_val,
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Flight Recorder Data Types & Bounded Ring Buffer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlightHeader {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlightBoundingBox {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlightNearMatch {
    pub ref_id: u32,
    pub role: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlightErrorInfo {
    pub code: String,
    pub name: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub near_matches: Vec<FlightNearMatch>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlightActionRecord {
    pub call_id: String,
    pub class_name: String,
    pub method: String,
    pub api_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locator: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
    pub params: Value,
    pub start_time_ms: f64,
    pub end_time_ms: f64,
    pub duration_ms: f64,
    pub wall_time_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_url_before: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_url_after: Option<String>,
    #[serde(rename = "box", default, skip_serializing_if = "Option::is_none")]
    pub box_rect: Option<FlightBoundingBox>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dom_snippet: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aria_snapshot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<FlightErrorInfo>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlightConsoleRecord {
    pub time_ms: f64,
    pub wall_time_ms: u64,
    pub message_type: String,
    pub is_page_error: bool,
    pub text: String,
    pub url: String,
    pub line_number: u32,
    pub column_number: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlightNetworkRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub method: String,
    pub url: String,
    pub status: i32,
    pub status_text: String,
    pub mime_type: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub request_headers: Vec<FlightHeader>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub response_headers: Vec<FlightHeader>,
    pub request_body_size: usize,
    pub response_body_size: i64,
    pub duration_ms: f64,
    pub monotonic_ms: f64,
    pub wall_time_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlightPendingRequest {
    pub request_id: String,
    pub method: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_type: Option<String>,
    pub started_at_unix_ms: u64,
    pub elapsed_ms: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlightSnapshotRecord {
    pub call_id: String,
    pub frame_url: String,
    pub timestamp_ms: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dom_snippet: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aria_snapshot: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FlightKeyframeRecord {
    pub call_id: Option<String>,
    pub resource_name: String,
    pub width: u32,
    pub height: u32,
    pub timestamp_ms: f64,
    pub wall_time_ms: u64,
    pub webp_bytes: Vec<u8>,
    pub box_rect: Option<FlightBoundingBox>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FlightEvent {
    Action(Box<FlightActionRecord>),
    Console(FlightConsoleRecord),
    Network(Box<FlightNetworkRecord>),
    Snapshot(FlightSnapshotRecord),
    Keyframe(FlightKeyframeRecord),
    Navigation { url: String, timestamp_ms: f64 },
}

#[derive(Debug, Clone, PartialEq)]
struct FlightRecordEntry {
    seq: u64,
    byte_cost: usize,
    event: FlightEvent,
}

#[derive(Debug, Clone)]
struct InFlightRequest {
    request_id: String,
    method: String,
    url: String,
    resource_type: Option<String>,
    headers: Vec<FlightHeader>,
    body_size: usize,
    started_monotonic_ms: f64,
    started_wall_ms: u64,
    byte_cost: usize,
}

fn estimate_headers_bytes(headers: &[FlightHeader]) -> usize {
    headers
        .iter()
        .map(|h| std::mem::size_of::<FlightHeader>() + h.name.len() + h.value.len())
        .sum()
}

fn estimate_event_bytes(ev: &FlightEvent) -> usize {
    let base = std::mem::size_of::<FlightRecordEntry>();
    let extra = match ev {
        FlightEvent::Action(a) => {
            std::mem::size_of::<FlightActionRecord>()
                + a.call_id.len()
                + a.class_name.len()
                + a.method.len()
                + a.api_name.len()
                + a.title.as_ref().map_or(0, String::len)
                + a.locator.as_ref().map_or(0, String::len)
                + a.selector.as_ref().map_or(0, String::len)
                + a.params.to_string().len()
                + a.page_url_before.as_ref().map_or(0, String::len)
                + a.page_url_after.as_ref().map_or(0, String::len)
                + a.dom_snippet.as_ref().map_or(0, String::len)
                + a.aria_snapshot.as_ref().map_or(0, String::len)
                + a.error.as_ref().map_or(0, |e| {
                    std::mem::size_of::<FlightErrorInfo>()
                        + e.code.len()
                        + e.name.len()
                        + e.message.len()
                        + e.expected.as_ref().map_or(0, String::len)
                        + e.actual.as_ref().map_or(0, String::len)
                        + e.near_matches
                            .iter()
                            .map(|m| {
                                std::mem::size_of::<FlightNearMatch>()
                                    + m.role.len()
                                    + m.name.len()
                                    + m.test_id.as_ref().map_or(0, String::len)
                            })
                            .sum::<usize>()
                })
        }
        FlightEvent::Console(c) => {
            c.message_type.len() + c.text.len() + c.url.len() + 32
        }
        FlightEvent::Network(n) => {
            std::mem::size_of::<FlightNetworkRecord>()
                + n.request_id.as_ref().map_or(0, String::len)
                + n.method.len()
                + n.url.len()
                + n.status_text.len()
                + n.mime_type.len()
                + n.failure_text.as_ref().map_or(0, String::len)
                + estimate_headers_bytes(&n.request_headers)
                + estimate_headers_bytes(&n.response_headers)
        }
        FlightEvent::Snapshot(s) => {
            s.call_id.len()
                + s.frame_url.len()
                + s.dom_snippet.as_ref().map_or(0, String::len)
                + s.aria_snapshot.as_ref().map_or(0, String::len)
        }
        FlightEvent::Keyframe(k) => k.resource_name.len() + k.webp_bytes.len() + 64,
        FlightEvent::Navigation { url, .. } => url.len() + 16,
    };
    base.saturating_add(extra).max(64)
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlightRingBufferStats {
    pub max_bytes: usize,
    pub retained_bytes: usize,
    pub peak_bytes: usize,
    pub retained_entries: usize,
    pub evicted_entries: u64,
    pub evicted_bytes: u64,
}

#[derive(Debug)]
pub struct FlightRecorder {
    session_id: String,
    engine: EngineKind,
    viewport: ViewportConfig,
    started_wall_ms: u64,
    started_monotonic_ms: f64,
    max_bytes: usize,
    entries: VecDeque<FlightRecordEntry>,
    entries_bytes: usize,
    in_flight: VecDeque<InFlightRequest>,
    in_flight_bytes: usize,
    peak_bytes: usize,
    next_seq: u64,
    next_call_seq: u64,
    evicted_entries: u64,
    evicted_bytes: u64,
}

impl FlightRecorder {
    pub fn new(session_id: impl Into<String>, max_bytes: usize) -> Self {
        let capped = max_bytes.max(MIN_FLIGHT_RECORDER_MAX_BYTES);
        Self {
            session_id: session_id.into(),
            engine: EngineKind::Chromium,
            viewport: ViewportConfig::default(),
            started_wall_ms: now_unix_ms(),
            started_monotonic_ms: flight_monotonic_ms(),
            max_bytes: capped,
            entries: VecDeque::new(),
            entries_bytes: 0,
            in_flight: VecDeque::new(),
            in_flight_bytes: 0,
            peak_bytes: 0,
            next_seq: 1,
            next_call_seq: 1,
            evicted_entries: 0,
            evicted_bytes: 0,
        }
    }

    pub fn used_bytes(&self) -> usize {
        self.entries_bytes.saturating_add(self.in_flight_bytes)
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Total heap footprint including empty `VecDeque` backing buffer capacity.
    /// Guaranteed to equal `0` immediately after [`Self::clear_and_shrink`].
    pub fn allocated_capacity_bytes(&self) -> usize {
        self.used_bytes()
            .saturating_add(self.entries.capacity() * std::mem::size_of::<FlightRecordEntry>())
            .saturating_add(self.in_flight.capacity() * std::mem::size_of::<InFlightRequest>())
    }

    pub fn stats(&self) -> FlightRingBufferStats {
        FlightRingBufferStats {
            max_bytes: self.max_bytes,
            retained_bytes: self.used_bytes(),
            peak_bytes: self.peak_bytes,
            retained_entries: self.entries.len(),
            evicted_entries: self.evicted_entries,
            evicted_bytes: self.evicted_bytes,
        }
    }

    /// Drops all ring buffer entries and backing heap capacity to `0` bytes (`ADR-001`).
    pub fn clear_and_shrink(&mut self) {
        self.entries = VecDeque::new();
        self.entries_bytes = 0;
        self.in_flight = VecDeque::new();
        self.in_flight_bytes = 0;
    }

    fn set_session_context(
        &mut self,
        session_id: &str,
        engine: EngineKind,
        viewport: &ViewportConfig,
    ) {
        self.session_id = session_id.to_string();
        self.engine = engine;
        self.viewport = viewport.clone();
        if self.entries.is_empty() && self.in_flight.is_empty() {
            self.started_wall_ms = now_unix_ms();
            self.started_monotonic_ms = flight_monotonic_ms();
        }
    }

    fn evict_until_fits(&mut self, incoming_bytes: usize) -> bool {
        if incoming_bytes > self.max_bytes {
            return false;
        }
        while !self.entries.is_empty()
            && self.used_bytes().saturating_add(incoming_bytes) > self.max_bytes
        {
            if let Some(evicted) = self.entries.pop_front() {
                self.entries_bytes = self.entries_bytes.saturating_sub(evicted.byte_cost);
                self.evicted_entries += 1;
                self.evicted_bytes += evicted.byte_cost as u64;
            }
        }
        while !self.in_flight.is_empty()
            && self.used_bytes().saturating_add(incoming_bytes) > self.max_bytes
        {
            if let Some(evicted) = self.in_flight.pop_front() {
                self.in_flight_bytes = self.in_flight_bytes.saturating_sub(evicted.byte_cost);
                self.evicted_entries += 1;
                self.evicted_bytes += evicted.byte_cost as u64;
            }
        }
        self.used_bytes().saturating_add(incoming_bytes) <= self.max_bytes
    }

    fn push_event(&mut self, mut event: FlightEvent) {
        // Never allow a single keyframe to consume >50% of the ring buffer or exceed MAX_SINGLE_KEYFRAME_BYTES,
        // so action/console/network history is never wiped out by one large image.
        if let FlightEvent::Keyframe(ref k) = event {
            if k.webp_bytes.len() > MAX_SINGLE_KEYFRAME_BYTES
                || estimate_event_bytes(&event) > self.max_bytes / 2
            {
                return;
            }
            // Deduplicate consecutive identical keyframes.
            let prev_same = self.entries.iter().rev().find_map(|e| match &e.event {
                FlightEvent::Keyframe(prev) => Some(prev.resource_name == k.resource_name),
                _ => None,
            });
            if prev_same == Some(true) {
                return;
            }
        }

        let mut cost = estimate_event_bytes(&event);
        if cost > self.max_bytes {
            // Strip bulky optional snapshots on oversized Action/Snapshot events so core step metadata still fits.
            match &mut event {
                FlightEvent::Action(a) => {
                    a.dom_snippet = None;
                    a.aria_snapshot = None;
                    a.params = json!({});
                    cost = estimate_event_bytes(&event);
                }
                FlightEvent::Snapshot(s) => {
                    s.dom_snippet = s.dom_snippet.as_deref().map(|d| truncate_utf8(d, 256));
                    s.aria_snapshot = s.aria_snapshot.as_deref().map(|d| truncate_utf8(d, 256));
                    cost = estimate_event_bytes(&event);
                }
                _ => return,
            }
        }

        if !self.evict_until_fits(cost) {
            return;
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        self.entries.push_back(FlightRecordEntry {
            seq,
            byte_cost: cost,
            event,
        });
        self.entries_bytes += cost;
        let total = self.used_bytes();
        if total > self.peak_bytes {
            self.peak_bytes = total;
        }
        debug_assert!(self.used_bytes() <= self.max_bytes);
    }

    fn push_in_flight(&mut self, req: InFlightRequest) {
        if req.byte_cost > self.max_bytes / 4 {
            return;
        }
        while self.in_flight.len() >= MAX_IN_FLIGHT_REQUESTS {
            if let Some(old) = self.in_flight.pop_front() {
                self.in_flight_bytes = self.in_flight_bytes.saturating_sub(old.byte_cost);
            }
        }
        if !self.evict_until_fits(req.byte_cost) {
            return;
        }
        self.in_flight_bytes += req.byte_cost;
        self.in_flight.push_back(req);
        let total = self.used_bytes();
        if total > self.peak_bytes {
            self.peak_bytes = total;
        }
        debug_assert!(self.used_bytes() <= self.max_bytes);
    }

    fn take_in_flight(&mut self, request_id: Option<&str>, url: &str) -> Option<InFlightRequest> {
        let pos = if let Some(rid) = request_id.filter(|s| !s.is_empty()) {
            self.in_flight.iter().position(|r| r.request_id == rid)
        } else {
            self.in_flight.iter().position(|r| r.url == url)
        }?;
        let removed = self.in_flight.remove(pos)?;
        self.in_flight_bytes = self.in_flight_bytes.saturating_sub(removed.byte_cost);
        Some(removed)
    }

    fn allocate_call_id(&mut self) -> String {
        let id = self.next_call_seq;
        self.next_call_seq += 1;
        format!("call@{id}")
    }

    fn latest_call_id(&self) -> Option<String> {
        self.entries.iter().rev().find_map(|e| match &e.event {
            FlightEvent::Action(a) => Some(a.call_id.clone()),
            _ => None,
        })
    }
}

struct FlightRecorderShared {
    active: AtomicBool,
    next_action_secret: AtomicBool,
    used_bytes: AtomicUsize,
    recorder: StdMutex<FlightRecorder>,
}

/// Low-contention, cloneable handle attached to [`SessionEntry`] and [`crate::session::SessionFastHandle`].
///
/// Uses an atomic `active` gate so `FROZEN`/`COLD` tabs skip recording in a single relaxed/acquire
/// load, and performs all secret redaction *before* acquiring the short-lived synchronous mutex
/// (never held across `.await`).
#[derive(Clone)]
pub struct FlightRecorderHandle {
    inner: Arc<FlightRecorderShared>,
}

impl std::fmt::Debug for FlightRecorderHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlightRecorderHandle")
            .field("active", &self.is_active())
            .field("used_bytes", &self.used_bytes())
            .finish()
    }
}

impl FlightRecorderHandle {
    pub fn new_inactive(session_id: &str) -> Self {
        Self::with_max_bytes(session_id, DEFAULT_FLIGHT_RECORDER_MAX_BYTES, false)
    }

    pub fn with_max_bytes(session_id: &str, max_bytes: usize, active: bool) -> Self {
        Self {
            inner: Arc::new(FlightRecorderShared {
                active: AtomicBool::new(active),
                next_action_secret: AtomicBool::new(false),
                used_bytes: AtomicUsize::new(0),
                recorder: StdMutex::new(FlightRecorder::new(session_id, max_bytes)),
            }),
        }
    }

    /// Marks the currently executing action as targeting a DOM secret/password field so its
    /// `value`/`text` parameters are redacted before entering the ring buffer (even when the
    /// CSS selector itself is opaque like `#pw` or `.f2`).
    pub fn mark_current_action_secret(&self) {
        self.inner.next_action_secret.store(true, Ordering::Release);
    }

    #[inline]
    pub fn is_active(&self) -> bool {
        self.inner.active.load(Ordering::Acquire)
    }

    #[inline]
    pub fn used_bytes(&self) -> usize {
        self.inner.used_bytes.load(Ordering::Acquire)
    }

    pub fn allocated_capacity_bytes(&self) -> usize {
        self.inner
            .recorder
            .lock()
            .map(|g| g.allocated_capacity_bytes())
            .unwrap_or(0)
    }

    pub fn stats(&self) -> FlightRingBufferStats {
        self.inner
            .recorder
            .lock()
            .map(|g| g.stats())
            .unwrap_or_default()
    }

    /// Marks the session `HOT` and ready for passive in-memory flight recording.
    pub fn activate(&self, session_id: &str, engine: EngineKind, viewport: &ViewportConfig) {
        if let Ok(mut guard) = self.inner.recorder.lock() {
            guard.set_session_context(session_id, engine, viewport);
            self.inner
                .used_bytes
                .store(guard.used_bytes(), Ordering::Release);
        }
        self.inner.active.store(true, Ordering::Release);
    }

    /// Immediately deactivates recording and frees 100% of ring buffer heap allocations
    /// on `FROZEN`, `COLD`, `ReleaseTestContext`, `CloseSession`, or engine demotion (`ADR-001`).
    pub fn evict_on_hibernation(&self) {
        self.inner.active.store(false, Ordering::Release);
        self.inner.next_action_secret.store(false, Ordering::Release);
        if let Ok(mut guard) = self.inner.recorder.lock() {
            guard.clear_and_shrink();
        }
        self.inner.used_bytes.store(0, Ordering::Release);
    }

    /// Passively records a pre-classified action boundary (redacting all fields before locking).
    pub fn record_action(&self, mut action: FlightActionRecord) {
        if !self.is_active() {
            return;
        }
        // Defense-in-depth redaction outside the mutex critical section.
        if let Some(ref loc) = action.locator {
            action.locator = Some(truncate_utf8(&redact_flight_secrets(loc), 1024));
        }
        if let Some(ref sel) = action.selector {
            action.selector = Some(truncate_utf8(&redact_flight_secrets(sel), 1024));
        }
        if let Some(ref title) = action.title {
            action.title = Some(truncate_utf8(&redact_flight_secrets(title), 512));
        }
        if let Some(ref u) = action.page_url_before {
            action.page_url_before = Some(redact_flight_url(u));
        }
        if let Some(ref u) = action.page_url_after {
            action.page_url_after = Some(redact_flight_url(u));
        }
        if let Some(ref dom) = action.dom_snippet {
            action.dom_snippet = Some(truncate_utf8(
                &redact_flight_secrets(dom),
                MAX_DOM_SNIPPET_BYTES,
            ));
        }
        if let Some(ref aria) = action.aria_snapshot {
            action.aria_snapshot = Some(truncate_utf8(
                &redact_flight_secrets(aria),
                MAX_ARIA_SNAPSHOT_BYTES,
            ));
        }
        let dom_marked_secret = self.inner.next_action_secret.swap(false, Ordering::AcqRel);
        let target_secret = dom_marked_secret
            || action
                .locator
                .as_deref()
                .is_some_and(is_sensitive_target_descriptor)
            || action
                .selector
                .as_deref()
                .is_some_and(is_sensitive_target_descriptor);
        action.params = clamp_json_size(redact_json_value(&action.params, target_secret));
        if let Some(ref mut err) = action.error {
            err.message = truncate_utf8(&redact_flight_secrets(&err.message), MAX_ERROR_TEXT_BYTES);
            err.expected = err
                .expected
                .as_deref()
                .map(|s| truncate_utf8(&redact_flight_secrets(s), 1024));
            err.actual = err
                .actual
                .as_deref()
                .map(|s| truncate_utf8(&redact_flight_secrets(s), 1024));
            for nm in &mut err.near_matches {
                nm.name = truncate_utf8(&redact_flight_secrets(&nm.name), 256);
            }
        }

        if let Ok(mut guard) = self.inner.recorder.lock() {
            if !self.is_active() {
                return;
            }
            if action.call_id.is_empty() {
                action.call_id = guard.allocate_call_id();
            }
            guard.push_event(FlightEvent::Action(Box::new(action)));
            self.inner
                .used_bytes
                .store(guard.used_bytes(), Ordering::Release);
        }
    }

    pub fn record_frame_navigated(&self, url: &str) {
        if !self.is_active() {
            return;
        }
        let safe_url = redact_flight_url(url);
        let ts = flight_monotonic_ms();
        if let Ok(mut guard) = self.inner.recorder.lock() {
            if !self.is_active() {
                return;
            }
            guard.push_event(FlightEvent::Navigation {
                url: safe_url,
                timestamp_ms: ts,
            });
            self.inner
                .used_bytes
                .store(guard.used_bytes(), Ordering::Release);
        }
    }

    /// Passively records console errors/warnings/logs, uncaught errors, and network exchanges
    /// from the engine event stream, scrubbing secrets BEFORE locking or storing (`ADR-006`).
    pub fn record_telemetry(&self, kind: &TelemetryEventKind) {
        if !self.is_active() {
            return;
        }
        let mono_ms = flight_monotonic_ms();
        let wall_ms = now_unix_ms();

        match kind {
            TelemetryEventKind::ConsoleError {
                message, location, ..
            } => {
                let rec = FlightConsoleRecord {
                    time_ms: mono_ms,
                    wall_time_ms: wall_ms,
                    message_type: "error".to_string(),
                    is_page_error: false,
                    text: truncate_utf8(&redact_flight_secrets(message), MAX_CONSOLE_TEXT_BYTES),
                    url: location
                        .as_ref()
                        .map(|l| redact_flight_url(&l.url))
                        .unwrap_or_default(),
                    line_number: location.as_ref().map_or(0, |l| l.line_number),
                    column_number: location.as_ref().map_or(0, |l| l.column_number),
                };
                self.push_built_event(FlightEvent::Console(rec));
            }
            TelemetryEventKind::ConsoleWarn {
                message, location, ..
            } => {
                let rec = FlightConsoleRecord {
                    time_ms: mono_ms,
                    wall_time_ms: wall_ms,
                    message_type: "warning".to_string(),
                    is_page_error: false,
                    text: truncate_utf8(&redact_flight_secrets(message), MAX_CONSOLE_TEXT_BYTES),
                    url: location
                        .as_ref()
                        .map(|l| redact_flight_url(&l.url))
                        .unwrap_or_default(),
                    line_number: location.as_ref().map_or(0, |l| l.line_number),
                    column_number: location.as_ref().map_or(0, |l| l.column_number),
                };
                self.push_built_event(FlightEvent::Console(rec));
            }
            TelemetryEventKind::ConsoleInfo {
                level,
                message,
                location,
                ..
            } => {
                let rec = FlightConsoleRecord {
                    time_ms: mono_ms,
                    wall_time_ms: wall_ms,
                    message_type: truncate_utf8(level, 32),
                    is_page_error: false,
                    text: truncate_utf8(&redact_flight_secrets(message), MAX_CONSOLE_TEXT_BYTES),
                    url: location
                        .as_ref()
                        .map(|l| redact_flight_url(&l.url))
                        .unwrap_or_default(),
                    line_number: location.as_ref().map_or(0, |l| l.line_number),
                    column_number: location.as_ref().map_or(0, |l| l.column_number),
                };
                self.push_built_event(FlightEvent::Console(rec));
            }
            TelemetryEventKind::UncaughtError { message, .. } => {
                let rec = FlightConsoleRecord {
                    time_ms: mono_ms,
                    wall_time_ms: wall_ms,
                    message_type: "error".to_string(),
                    is_page_error: true,
                    text: truncate_utf8(&redact_flight_secrets(message), MAX_CONSOLE_TEXT_BYTES),
                    url: String::new(),
                    line_number: 0,
                    column_number: 0,
                };
                self.push_built_event(FlightEvent::Console(rec));
            }
            TelemetryEventKind::FrameworkErrorOverlay { framework, message } => {
                let combined = format!("[{framework}] {message}");
                let rec = FlightConsoleRecord {
                    time_ms: mono_ms,
                    wall_time_ms: wall_ms,
                    message_type: "error".to_string(),
                    is_page_error: true,
                    text: truncate_utf8(&redact_flight_secrets(&combined), MAX_CONSOLE_TEXT_BYTES),
                    url: String::new(),
                    line_number: 0,
                    column_number: 0,
                };
                self.push_built_event(FlightEvent::Console(rec));
            }
            TelemetryEventKind::RequestStarted {
                method,
                url,
                request_id,
                resource_type,
                detail,
            } => {
                let safe_url = redact_flight_url(url);
                let safe_headers = redact_headers_map(&detail.request_headers);
                let body_size = detail.post_data.as_ref().map_or(0, String::len);
                let rid = request_id
                    .clone()
                    .unwrap_or_else(|| format!("req@{}", next_nonce()));
                let byte_cost = std::mem::size_of::<InFlightRequest>()
                    + rid.len()
                    + method.len()
                    + safe_url.len()
                    + resource_type.as_ref().map_or(0, String::len)
                    + estimate_headers_bytes(&safe_headers);
                let inflight = InFlightRequest {
                    request_id: rid,
                    method: truncate_utf8(method, 32),
                    url: safe_url,
                    resource_type: resource_type.as_deref().map(|r| truncate_utf8(r, 48)),
                    headers: safe_headers,
                    body_size,
                    started_monotonic_ms: mono_ms,
                    started_wall_ms: wall_ms,
                    byte_cost,
                };
                if let Ok(mut guard) = self.inner.recorder.lock() {
                    if !self.is_active() {
                        return;
                    }
                    guard.push_in_flight(inflight);
                    self.inner
                        .used_bytes
                        .store(guard.used_bytes(), Ordering::Release);
                }
            }
            TelemetryEventKind::HttpRequest {
                method,
                url,
                status,
                request_id,
                detail,
            }
            | TelemetryEventKind::HttpFailure {
                method,
                url,
                status,
                request_id,
                detail,
                ..
            } => {
                let safe_url = redact_flight_url(url);
                let mut req_headers = redact_headers_map(&detail.request_headers);
                let res_headers = redact_headers_map(&detail.response_headers);
                let mut req_body_size = detail.post_data.as_ref().map_or(0, String::len);
                let mime_type = extract_header_ci(&detail.response_headers, "content-type")
                    .and_then(|v| v.split(';').next())
                    .map(|s| truncate_utf8(s.trim(), 128))
                    .unwrap_or_else(|| "application/octet-stream".to_string());
                let res_body_size = extract_header_ci(&detail.response_headers, "content-length")
                    .and_then(|v| v.trim().parse::<i64>().ok())
                    .unwrap_or(0);
                let status_text = detail
                    .status_text
                    .as_deref()
                    .map(|s| truncate_utf8(&redact_flight_secrets(s), 128))
                    .unwrap_or_default();

                if let Ok(mut guard) = self.inner.recorder.lock() {
                    if !self.is_active() {
                        return;
                    }
                    let mut duration_ms = 0.0;
                    if let Some(started) = guard.take_in_flight(request_id.as_deref(), &safe_url) {
                        duration_ms = (mono_ms - started.started_monotonic_ms).max(0.0);
                        if req_headers.is_empty() {
                            req_headers = started.headers;
                        }
                        if req_body_size == 0 {
                            req_body_size = started.body_size;
                        }
                    }
                    let rec = FlightNetworkRecord {
                        request_id: request_id.clone(),
                        method: truncate_utf8(method, 32),
                        url: safe_url,
                        status: i32::from(*status),
                        status_text,
                        mime_type,
                        request_headers: req_headers,
                        response_headers: res_headers,
                        request_body_size: req_body_size,
                        response_body_size: res_body_size,
                        duration_ms,
                        monotonic_ms: mono_ms,
                        wall_time_ms: wall_ms,
                        failure_text: None,
                    };
                    guard.push_event(FlightEvent::Network(Box::new(rec)));
                    self.inner
                        .used_bytes
                        .store(guard.used_bytes(), Ordering::Release);
                }
            }
            TelemetryEventKind::RequestFailed {
                method,
                url,
                error_text,
                request_id,
                detail,
            } => {
                let safe_url = redact_flight_url(url);
                let mut req_headers = redact_headers_map(&detail.request_headers);
                let mut req_body_size = detail.post_data.as_ref().map_or(0, String::len);
                let safe_err = truncate_utf8(&redact_flight_secrets(error_text), 512);
                if let Ok(mut guard) = self.inner.recorder.lock() {
                    if !self.is_active() {
                        return;
                    }
                    let mut duration_ms = 0.0;
                    if let Some(started) = guard.take_in_flight(request_id.as_deref(), &safe_url) {
                        duration_ms = (mono_ms - started.started_monotonic_ms).max(0.0);
                        if req_headers.is_empty() {
                            req_headers = started.headers;
                        }
                        if req_body_size == 0 {
                            req_body_size = started.body_size;
                        }
                    }
                    let rec = FlightNetworkRecord {
                        request_id: request_id.clone(),
                        method: truncate_utf8(method, 32),
                        url: safe_url,
                        status: -1,
                        status_text: String::new(),
                        mime_type: "x-unknown".to_string(),
                        request_headers: req_headers,
                        response_headers: Vec::new(),
                        request_body_size: req_body_size,
                        response_body_size: -1,
                        duration_ms,
                        monotonic_ms: mono_ms,
                        wall_time_ms: wall_ms,
                        failure_text: Some(safe_err),
                    };
                    guard.push_event(FlightEvent::Network(Box::new(rec)));
                    self.inner
                        .used_bytes
                        .store(guard.used_bytes(), Ordering::Release);
                }
            }
            _ => {}
        }
    }

    /// Passively records a compact DOM/ARIA snapshot already available in memory (or captured on failure).
    pub fn record_snapshot(
        &self,
        frame_url: &str,
        dom_snippet: Option<&str>,
        aria_snapshot: Option<&str>,
    ) {
        if !self.is_active() {
            return;
        }
        if dom_snippet.is_none_or(str::is_empty) && aria_snapshot.is_none_or(str::is_empty) {
            return;
        }
        let safe_url = redact_flight_url(frame_url);
        let safe_dom = dom_snippet
            .filter(|s| !s.is_empty())
            .map(|s| truncate_utf8(&redact_flight_secrets(s), MAX_DOM_SNIPPET_BYTES));
        let safe_aria = aria_snapshot
            .filter(|s| !s.is_empty())
            .map(|s| truncate_utf8(&redact_flight_secrets(s), MAX_ARIA_SNAPSHOT_BYTES));
        let ts = flight_monotonic_ms();

        if let Ok(mut guard) = self.inner.recorder.lock() {
            if !self.is_active() {
                return;
            }
            let call_id = guard
                .latest_call_id()
                .unwrap_or_else(|| format!("snap@{}", guard.next_seq));
            guard.push_event(FlightEvent::Snapshot(FlightSnapshotRecord {
                call_id,
                frame_url: safe_url,
                timestamp_ms: ts,
                dom_snippet: safe_dom,
                aria_snapshot: safe_aria,
            }));
            self.inner
                .used_bytes
                .store(guard.used_bytes(), Ordering::Release);
        }
    }

    /// Passively records an already-encoded WebP keyframe (zero extra screenshot captures on passing steps).
    pub fn record_keyframe(
        &self,
        webp_bytes: &[u8],
        width: u32,
        height: u32,
        box_rect: Option<FlightBoundingBox>,
    ) {
        if !self.is_active() || webp_bytes.is_empty() || webp_bytes.len() > MAX_SINGLE_KEYFRAME_BYTES
        {
            return;
        }
        let digest = Sha256::digest(webp_bytes);
        let mut hex40 = String::with_capacity(45);
        for b in &digest[..20] {
            let _ = write!(&mut hex40, "{b:02x}");
        }
        hex40.push_str(".webp");

        let ts = flight_monotonic_ms();
        let wall = now_unix_ms();
        if let Ok(mut guard) = self.inner.recorder.lock() {
            if !self.is_active() {
                return;
            }
            let call_id = guard.latest_call_id();
            guard.push_event(FlightEvent::Keyframe(FlightKeyframeRecord {
                call_id,
                resource_name: hex40,
                width,
                height,
                timestamp_ms: ts,
                wall_time_ms: wall,
                webp_bytes: webp_bytes.to_vec(),
                box_rect,
            }));
            self.inner
                .used_bytes
                .store(guard.used_bytes(), Ordering::Release);
        }
    }

    fn push_built_event(&self, ev: FlightEvent) {
        if let Ok(mut guard) = self.inner.recorder.lock() {
            if !self.is_active() {
                return;
            }
            guard.push_event(ev);
            self.inner
                .used_bytes
                .store(guard.used_bytes(), Ordering::Release);
        }
    }

    /// Inspects raw serialized debug contents of all retained ring entries (used by security tests
    /// to prove secrets are redacted *before* ring buffer storage, not just on export).
    pub fn debug_retained_text_dump(&self) -> String {
        let Ok(guard) = self.inner.recorder.lock() else {
            return String::new();
        };
        let mut out = String::new();
        for item in &guard.entries {
            match &item.event {
                FlightEvent::Action(a) => {
                    if let Ok(s) = serde_json::to_string(a) {
                        out.push_str(&s);
                        out.push('\n');
                    }
                }
                FlightEvent::Console(c) => {
                    if let Ok(s) = serde_json::to_string(c) {
                        out.push_str(&s);
                        out.push('\n');
                    }
                }
                FlightEvent::Network(n) => {
                    if let Ok(s) = serde_json::to_string(n) {
                        out.push_str(&s);
                        out.push('\n');
                    }
                }
                FlightEvent::Snapshot(s) => {
                    if let Ok(js) = serde_json::to_string(s) {
                        out.push_str(&js);
                        out.push('\n');
                    }
                }
                FlightEvent::Navigation { url, .. } => {
                    out.push_str(url);
                    out.push('\n');
                }
                FlightEvent::Keyframe(k) => {
                    out.push_str(&k.resource_name);
                    out.push('\n');
                }
            }
        }
        for req in &guard.in_flight {
            out.push_str(&req.method);
            out.push(' ');
            out.push_str(&req.url);
            for h in &req.headers {
                out.push(' ');
                out.push_str(&h.name);
                out.push(':');
                out.push_str(&h.value);
            }
            out.push('\n');
        }
        out
    }
}

fn extract_header_ci<'a>(map: &'a BTreeMap<String, String>, key_lower: &str) -> Option<&'a str> {
    map.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key_lower))
        .map(|(_, v)| v.as_str())
}

fn clamp_json_size(val: Value) -> Value {
    let serialized = val.to_string();
    if serialized.len() <= MAX_PARAM_JSON_BYTES {
        return val;
    }
    json!({
        "_truncated": truncate_utf8(&serialized, MAX_PARAM_JSON_BYTES.saturating_sub(32))
    })
}

/// Synthesizes a compact ARIA tree summary from already-extracted interactive elements (`~0ms`, zero JS eval).
pub fn summarize_elements_as_aria(elements: &[InteractiveElementRaw]) -> Option<String> {
    if elements.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(elements.len().min(60) * 48);
    for el in elements.iter().take(60) {
        if out.len() >= MAX_ARIA_SNAPSHOT_BYTES - 128 {
            out.push_str("- …\n");
            break;
        }
        let _ = write!(&mut out, "- {}", el.role);
        if !el.name.is_empty() {
            let safe_name = truncate_utf8(&redact_flight_secrets(&el.name), 120);
            let _ = write!(&mut out, " {:?}", safe_name);
        }
        if el.disabled {
            out.push_str(" [disabled]");
        }
        if let Some(checked) = el.checked {
            if checked {
                out.push_str(" [checked]");
            }
        }
        let is_pw = el.role.eq_ignore_ascii_case("textbox")
            && (is_sensitive_target_descriptor(&el.name)
                || is_sensitive_target_descriptor(&el.fallback_css));
        if let Some(v) = el.value.as_ref().filter(|v| !v.is_empty()) {
            let shown = if is_pw || value_looks_secret(v) {
                "[REDACTED]".to_string()
            } else {
                truncate_utf8(&redact_flight_secrets(v), 80)
            };
            let _ = write!(&mut out, ": {:?}", shown);
        }
        out.push('\n');
    }
    Some(out.trim_end().to_string())
}

// ---------------------------------------------------------------------------
// Command & BatchStep Classification (Passive Action Boundary Extraction)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct FlightActionDraft {
    pub class_name: String,
    pub method: String,
    pub api_name: String,
    pub title: Option<String>,
    pub locator: Option<String>,
    pub selector: Option<String>,
    pub params: Value,
}

fn locator_action_method(action: &LocatorActionKind) -> (&'static str, Value) {
    match action {
        LocatorActionKind::Click {
            button,
            click_count,
            force,
            modifiers,
        } => {
            let method = if *click_count >= 2 { "dblclick" } else { "click" };
            (
                method,
                json!({
                    "button": button,
                    "clickCount": click_count,
                    "force": force,
                    "modifiers": modifiers,
                }),
            )
        }
        LocatorActionKind::Fill { value } => ("fill", json!({ "value": value })),
        LocatorActionKind::Clear => ("clear", json!({})),
        LocatorActionKind::Press { key } => ("press", json!({ "key": key })),
        LocatorActionKind::PressSequentially { text, delay_ms } => (
            "pressSequentially",
            json!({ "text": text, "delay": delay_ms }),
        ),
        LocatorActionKind::SelectOption { values, .. } => {
            ("selectOption", json!({ "values": values }))
        }
        LocatorActionKind::Check { force } => ("check", json!({ "force": force })),
        LocatorActionKind::Uncheck { force } => ("uncheck", json!({ "force": force })),
        LocatorActionKind::Hover { force, modifiers } => {
            ("hover", json!({ "force": force, "modifiers": modifiers }))
        }
        LocatorActionKind::Focus => ("focus", json!({})),
        LocatorActionKind::Blur => ("blur", json!({})),
        LocatorActionKind::Tap { force, trial, .. } => {
            ("tap", json!({ "force": force, "trial": trial }))
        }
        LocatorActionKind::SelectText { force } => ("selectText", json!({ "force": force })),
        LocatorActionKind::Highlight => ("highlight", json!({})),
        LocatorActionKind::ScrollIntoView => ("scrollIntoViewIfNeeded", json!({})),
        LocatorActionKind::SetInputFiles { files } => ("setInputFiles", json!({ "files": files })),
        LocatorActionKind::DragTo { target, force } => (
            "dragTo",
            json!({ "target": target.describe(), "force": force }),
        ),
    }
}

fn locator_assertion_method(assertion: &LocatorAssertionKind, negate: bool) -> (String, Value) {
    let (base, params) = match assertion {
        LocatorAssertionKind::ToBeVisible => ("toBeVisible", json!({})),
        LocatorAssertionKind::ToBeHidden => ("toBeHidden", json!({})),
        LocatorAssertionKind::ToBeEnabled => ("toBeEnabled", json!({})),
        LocatorAssertionKind::ToBeDisabled => ("toBeDisabled", json!({})),
        LocatorAssertionKind::ToBeChecked { checked } => {
            ("toBeChecked", json!({ "checked": checked }))
        }
        LocatorAssertionKind::ToBeFocused => ("toBeFocused", json!({})),
        LocatorAssertionKind::ToHaveText { expected, .. } => {
            ("toHaveText", json!({ "expected": expected }))
        }
        LocatorAssertionKind::ToContainText { expected, .. } => {
            ("toContainText", json!({ "expected": expected }))
        }
        LocatorAssertionKind::ToHaveValue { expected } => {
            ("toHaveValue", json!({ "expected": expected }))
        }
        LocatorAssertionKind::ToHaveAttribute { name, expected } => (
            "toHaveAttribute",
            json!({ "name": name, "expected": expected }),
        ),
        LocatorAssertionKind::ToHaveClass { expected, .. } => {
            ("toHaveClass", json!({ "expected": expected }))
        }
        LocatorAssertionKind::ToHaveCount { count } => ("toHaveCount", json!({ "count": count })),
        LocatorAssertionKind::ToMatchAriaSnapshot { expected, .. } => {
            ("toMatchAriaSnapshot", json!({ "expected": expected }))
        }
        LocatorAssertionKind::ToBeEmpty => ("toBeEmpty", json!({})),
        LocatorAssertionKind::ToBeAttached { attached } => {
            ("toBeAttached", json!({ "attached": attached }))
        }
        LocatorAssertionKind::ToBeEditable { editable } => {
            ("toBeEditable", json!({ "editable": editable }))
        }
        LocatorAssertionKind::ToHaveId { expected } => {
            ("toHaveId", json!({ "expected": expected }))
        }
        LocatorAssertionKind::ToHaveValues { expected } => {
            ("toHaveValues", json!({ "expected": expected }))
        }
        LocatorAssertionKind::ToHaveAccessibleName { expected, .. } => {
            ("toHaveAccessibleName", json!({ "expected": expected }))
        }
        LocatorAssertionKind::ToHaveAccessibleDescription { expected, .. } => (
            "toHaveAccessibleDescription",
            json!({ "expected": expected }),
        ),
        LocatorAssertionKind::ToHaveAccessibleErrorMessage { expected, .. } => (
            "toHaveAccessibleErrorMessage",
            json!({ "expected": expected }),
        ),
        LocatorAssertionKind::ToHaveRole { role } => ("toHaveRole", json!({ "role": role })),
    };
    let name = if negate {
        format!("not.{base}")
    } else {
        base.to_string()
    };
    (name, params)
}

/// Classifies an incoming [`Command`] into a [`FlightActionDraft`] if it represents an observable
/// browser step, navigation, input, evaluation, or assertion (skipping background poll/status RPCs).
pub fn classify_command_for_flight(cmd: &Command) -> Option<FlightActionDraft> {
    match cmd {
        Command::Open(opts) => {
            let safe_url = redact_flight_url(&opts.url);
            Some(FlightActionDraft {
                class_name: "Page".to_string(),
                method: "goto".to_string(),
                api_name: "page.goto".to_string(),
                title: Some(format!("page.goto({safe_url})")),
                locator: None,
                selector: None,
                params: json!({
                    "url": safe_url,
                    "waitUntil": opts.wait_until,
                }),
            })
        }
        Command::NavigateHistory { direction, .. } => {
            let m = match direction {
                HistoryDirection::Back => "goBack",
                HistoryDirection::Forward => "goForward",
                HistoryDirection::Reload => "reload",
            };
            Some(FlightActionDraft {
                class_name: "Page".to_string(),
                method: m.to_string(),
                api_name: format!("page.{m}"),
                title: Some(format!("page.{m}()")),
                locator: None,
                selector: None,
                params: json!({}),
            })
        }
        Command::SetContent(opts) => Some(FlightActionDraft {
            class_name: "Page".to_string(),
            method: "setContent".to_string(),
            api_name: "page.setContent".to_string(),
            title: Some("page.setContent()".to_string()),
            locator: None,
            selector: None,
            params: json!({
                "htmlPreview": truncate_utf8(&redact_flight_secrets(&opts.html), 512),
                "waitUntil": opts.wait_until,
            }),
        }),
        Command::Click(opts) => {
            let safe_target = redact_flight_secrets(&opts.target);
            Some(FlightActionDraft {
                class_name: "Page".to_string(),
                method: "click".to_string(),
                api_name: "page.click".to_string(),
                title: Some(format!("page.click({safe_target})")),
                locator: Some(safe_target.clone()),
                selector: Some(safe_target.clone()),
                params: json!({
                    "selector": safe_target,
                    "button": opts.button,
                    "clickCount": opts.click_count,
                    "force": opts.force,
                }),
            })
        }
        Command::Fill(opts) => {
            let safe_target = redact_flight_secrets(&opts.target);
            let secret =
                is_sensitive_target_descriptor(&opts.target) || value_looks_secret(&opts.value);
            let safe_val = if secret {
                "[REDACTED]".to_string()
            } else {
                redact_flight_secrets(&opts.value)
            };
            Some(FlightActionDraft {
                class_name: "Page".to_string(),
                method: "fill".to_string(),
                api_name: "page.fill".to_string(),
                title: Some(format!("page.fill({safe_target})")),
                locator: Some(safe_target.clone()),
                selector: Some(safe_target.clone()),
                params: json!({
                    "selector": safe_target,
                    "value": safe_val,
                }),
            })
        }
        Command::Type(opts) => {
            let safe_target = redact_flight_secrets(&opts.target);
            let secret =
                is_sensitive_target_descriptor(&opts.target) || value_looks_secret(&opts.text);
            let safe_val = if secret {
                "[REDACTED]".to_string()
            } else {
                redact_flight_secrets(&opts.text)
            };
            Some(FlightActionDraft {
                class_name: "Page".to_string(),
                method: "type".to_string(),
                api_name: "page.type".to_string(),
                title: Some(format!("page.type({safe_target})")),
                locator: Some(safe_target.clone()),
                selector: Some(safe_target.clone()),
                params: json!({
                    "selector": safe_target,
                    "text": safe_val,
                    "delay": opts.delay_ms,
                }),
            })
        }
        Command::Press(opts) => {
            let safe_target = opts.target.as_deref().map(redact_flight_secrets);
            Some(FlightActionDraft {
                class_name: "Page".to_string(),
                method: "press".to_string(),
                api_name: "page.press".to_string(),
                title: Some(format!("page.press({})", opts.key)),
                locator: safe_target.clone(),
                selector: safe_target,
                params: json!({ "key": opts.key }),
            })
        }
        Command::Select(opts) => {
            let safe_target = redact_flight_secrets(&opts.target);
            Some(FlightActionDraft {
                class_name: "Page".to_string(),
                method: "selectOption".to_string(),
                api_name: "page.selectOption".to_string(),
                title: Some(format!("page.selectOption({safe_target})")),
                locator: Some(safe_target.clone()),
                selector: Some(safe_target.clone()),
                params: json!({
                    "selector": safe_target,
                    "value": redact_flight_secrets(&opts.value),
                }),
            })
        }
        Command::Check(opts) => {
            let safe_target = redact_flight_secrets(&opts.target);
            let method = if opts.checked { "check" } else { "uncheck" };
            Some(FlightActionDraft {
                class_name: "Page".to_string(),
                method: method.to_string(),
                api_name: format!("page.{method}"),
                title: Some(format!("page.{method}({safe_target})")),
                locator: Some(safe_target.clone()),
                selector: Some(safe_target.clone()),
                params: json!({ "selector": safe_target, "checked": opts.checked }),
            })
        }
        Command::Hover(opts) => {
            let safe_target = redact_flight_secrets(&opts.target);
            Some(FlightActionDraft {
                class_name: "Page".to_string(),
                method: "hover".to_string(),
                api_name: "page.hover".to_string(),
                title: Some(format!("page.hover({safe_target})")),
                locator: Some(safe_target.clone()),
                selector: Some(safe_target),
                params: json!({}),
            })
        }
        Command::Scroll(opts) => Some(FlightActionDraft {
            class_name: "Page".to_string(),
            method: "scroll".to_string(),
            api_name: "page.scroll".to_string(),
            title: Some("page.scroll()".to_string()),
            locator: opts.to_target.as_deref().map(redact_flight_secrets),
            selector: opts.to_target.as_deref().map(redact_flight_secrets),
            params: json!({
                "direction": opts.direction,
                "pixels": opts.pixels,
            }),
        }),
        Command::Upload(opts) => {
            let safe_target = redact_flight_secrets(&opts.target);
            let safe_files: Vec<String> = opts
                .files
                .iter()
                .map(|f| redact_flight_secrets(f))
                .collect();
            Some(FlightActionDraft {
                class_name: "Page".to_string(),
                method: "setInputFiles".to_string(),
                api_name: "page.setInputFiles".to_string(),
                title: Some(format!("page.setInputFiles({safe_target})")),
                locator: Some(safe_target.clone()),
                selector: Some(safe_target),
                params: json!({ "files": safe_files }),
            })
        }
        Command::Wait(opts) => Some(FlightActionDraft {
            class_name: "Page".to_string(),
            method: "waitFor".to_string(),
            api_name: "page.waitFor".to_string(),
            title: Some("page.waitFor()".to_string()),
            locator: opts.selector.as_deref().map(redact_flight_secrets),
            selector: opts.selector.as_deref().map(redact_flight_secrets),
            params: json!({
                "text": opts.text.as_deref().map(redact_flight_secrets),
                "url": opts.url.as_deref().map(redact_flight_url),
                "ms": opts.ms,
            }),
        }),
        Command::WaitForLoadState { state, .. } => Some(FlightActionDraft {
            class_name: "Page".to_string(),
            method: "waitForLoadState".to_string(),
            api_name: "page.waitForLoadState".to_string(),
            title: Some(format!("page.waitForLoadState({state})")),
            locator: None,
            selector: None,
            params: json!({ "state": state }),
        }),
        Command::Eval(opts) => Some(FlightActionDraft {
            class_name: "Page".to_string(),
            method: "evaluate".to_string(),
            api_name: "page.evaluate".to_string(),
            title: Some("page.evaluate()".to_string()),
            locator: None,
            selector: None,
            params: json!({
                "expression": truncate_utf8(&redact_flight_secrets(&opts.expression), 1024),
            }),
        }),
        Command::EvalHandle { expression, .. } => Some(FlightActionDraft {
            class_name: "Page".to_string(),
            method: "evaluateHandle".to_string(),
            api_name: "page.evaluateHandle".to_string(),
            title: Some("page.evaluateHandle()".to_string()),
            locator: None,
            selector: None,
            params: json!({
                "expression": truncate_utf8(&redact_flight_secrets(expression), 1024),
            }),
        }),
        Command::EvalInFrame {
            frame_id,
            expression,
            ..
        } => Some(FlightActionDraft {
            class_name: "Frame".to_string(),
            method: "evaluate".to_string(),
            api_name: "frame.evaluate".to_string(),
            title: Some(format!("frame.evaluate({frame_id})")),
            locator: None,
            selector: None,
            params: json!({
                "frameId": frame_id,
                "expression": truncate_utf8(&redact_flight_secrets(expression), 1024),
            }),
        }),
        Command::NavigateFrame { frame_id, url, .. } => {
            let safe_url = redact_flight_url(url);
            Some(FlightActionDraft {
                class_name: "Frame".to_string(),
                method: "goto".to_string(),
                api_name: "frame.goto".to_string(),
                title: Some(format!("frame.goto({safe_url})")),
                locator: None,
                selector: None,
                params: json!({ "frameId": frame_id, "url": safe_url }),
            })
        }
        Command::LocatorAction {
            locator, action, ..
        } => {
            let loc_desc = redact_flight_secrets(&locator.describe());
            let (method, raw_params) = locator_action_method(action);
            let secret_target = is_sensitive_target_descriptor(&loc_desc);
            let safe_params = redact_json_value(&raw_params, secret_target);
            Some(FlightActionDraft {
                class_name: "Locator".to_string(),
                method: method.to_string(),
                api_name: format!("locator.{method}"),
                title: Some(format!("locator.{method}({loc_desc})")),
                locator: Some(loc_desc.clone()),
                selector: Some(loc_desc),
                params: safe_params,
            })
        }
        Command::AssertLocator {
            locator,
            assertion,
            negate,
            ..
        } => {
            let loc_desc = redact_flight_secrets(&locator.describe());
            let (method, raw_params) = locator_assertion_method(assertion, *negate);
            let safe_params = redact_json_value(&raw_params, false);
            Some(FlightActionDraft {
                class_name: "Expect".to_string(),
                method: method.clone(),
                api_name: format!("expect.{method}"),
                title: Some(format!("expect({loc_desc}).{method}")),
                locator: Some(loc_desc.clone()),
                selector: Some(loc_desc),
                params: safe_params,
            })
        }
        Command::AssertPage {
            assertion, negate, ..
        } => {
            let (base, params) = match assertion {
                PageAssertionKind::ToHaveUrl { expected } => {
                    ("toHaveURL", json!({ "expected": expected }))
                }
                PageAssertionKind::ToHaveTitle { expected } => {
                    ("toHaveTitle", json!({ "expected": expected }))
                }
            };
            let method = if *negate {
                format!("not.{base}")
            } else {
                base.to_string()
            };
            Some(FlightActionDraft {
                class_name: "Expect".to_string(),
                method: method.clone(),
                api_name: format!("expect.{method}"),
                title: Some(format!("expect(page).{method}")),
                locator: None,
                selector: None,
                params: redact_json_value(&params, false),
            })
        }
        Command::MatchScreenshot {
            locator,
            baseline_path,
            full_page,
            ..
        } => {
            let loc_desc = locator
                .as_ref()
                .map(|c: &LocatorChain| redact_flight_secrets(&c.describe()));
            Some(FlightActionDraft {
                class_name: "Expect".to_string(),
                method: "toHaveScreenshot".to_string(),
                api_name: "expect.toHaveScreenshot".to_string(),
                title: Some("expect.toHaveScreenshot()".to_string()),
                locator: loc_desc.clone(),
                selector: loc_desc,
                params: json!({
                    "baseline": redact_flight_secrets(baseline_path),
                    "fullPage": full_page,
                }),
            })
        }
        Command::SetViewport { width, height } => Some(FlightActionDraft {
            class_name: "Page".to_string(),
            method: "setViewportSize".to_string(),
            api_name: "page.setViewportSize".to_string(),
            title: Some(format!("page.setViewportSize({width}x{height})")),
            locator: None,
            selector: None,
            params: json!({ "width": width, "height": height }),
        }),
        Command::MouseClickAt {
            x,
            y,
            click_count,
            button,
        } => Some(FlightActionDraft {
            class_name: "Mouse".to_string(),
            method: "click".to_string(),
            api_name: "mouse.click".to_string(),
            title: Some(format!("mouse.click({x:.0}, {y:.0})")),
            locator: None,
            selector: None,
            params: json!({ "x": x, "y": y, "clickCount": click_count, "button": button }),
        }),
        Command::TouchscreenTap { x, y } => Some(FlightActionDraft {
            class_name: "Touchscreen".to_string(),
            method: "tap".to_string(),
            api_name: "touchscreen.tap".to_string(),
            title: Some(format!("touchscreen.tap({x:.0}, {y:.0})")),
            locator: None,
            selector: None,
            params: json!({ "x": x, "y": y }),
        }),
        Command::KeyboardType { text, delay_ms } => {
            let safe_text = if value_looks_secret(text) {
                "[REDACTED]".to_string()
            } else {
                redact_flight_secrets(text)
            };
            Some(FlightActionDraft {
                class_name: "Keyboard".to_string(),
                method: "type".to_string(),
                api_name: "keyboard.type".to_string(),
                title: Some("keyboard.type()".to_string()),
                locator: None,
                selector: None,
                params: json!({ "text": safe_text, "delay": delay_ms }),
            })
        }
        Command::KeyboardInsertText { text } => {
            let safe_text = if value_looks_secret(text) {
                "[REDACTED]".to_string()
            } else {
                redact_flight_secrets(text)
            };
            Some(FlightActionDraft {
                class_name: "Keyboard".to_string(),
                method: "insertText".to_string(),
                api_name: "keyboard.insertText".to_string(),
                title: Some("keyboard.insertText()".to_string()),
                locator: None,
                selector: None,
                params: json!({ "text": safe_text }),
            })
        }
        Command::Snap(opts) => Some(FlightActionDraft {
            class_name: "Page".to_string(),
            method: "screenshot".to_string(),
            api_name: "page.snap".to_string(),
            title: Some("page.snap()".to_string()),
            locator: None,
            selector: None,
            params: json!({ "fullPage": opts.full_page, "rawOnly": opts.raw_only }),
        }),
        Command::BatchDo { steps, .. } => Some(FlightActionDraft {
            class_name: "Page".to_string(),
            method: "batch".to_string(),
            api_name: "page.batch".to_string(),
            title: Some(format!("page.batch({} steps)", steps.len())),
            locator: None,
            selector: None,
            params: json!({ "stepCount": steps.len() }),
        }),
        _ => None,
    }
}

pub fn classify_batch_step_for_flight(step: &BatchStep) -> FlightActionDraft {
    match step {
        BatchStep::Open(o) => classify_command_for_flight(&Command::Open(o.clone())).unwrap(),
        BatchStep::Click(o) => classify_command_for_flight(&Command::Click(o.clone())).unwrap(),
        BatchStep::Fill(o) => classify_command_for_flight(&Command::Fill(o.clone())).unwrap(),
        BatchStep::Type(o) => classify_command_for_flight(&Command::Type(o.clone())).unwrap(),
        BatchStep::Press(o) => classify_command_for_flight(&Command::Press(o.clone())).unwrap(),
        BatchStep::Select(o) => classify_command_for_flight(&Command::Select(o.clone())).unwrap(),
        BatchStep::Check(o) => classify_command_for_flight(&Command::Check(o.clone())).unwrap(),
        BatchStep::Hover(o) => classify_command_for_flight(&Command::Hover(o.clone())).unwrap(),
        BatchStep::Scroll(o) => classify_command_for_flight(&Command::Scroll(o.clone())).unwrap(),
        BatchStep::Wait(o) => classify_command_for_flight(&Command::Wait(o.clone())).unwrap(),
        BatchStep::AuthUse { name } => FlightActionDraft {
            class_name: "BrowserContext".to_string(),
            method: "authUse".to_string(),
            api_name: "auth.use".to_string(),
            title: Some(format!("auth.use({})", redact_flight_secrets(name))),
            locator: None,
            selector: None,
            params: json!({ "profile": redact_flight_secrets(name) }),
        },
        BatchStep::Eval(o) => classify_command_for_flight(&Command::Eval(o.clone())).unwrap(),
    }
}

pub fn error_to_flight_info(err: &CodedAppError) -> FlightErrorInfo {
    let code_str = serde_json::to_value(err.code)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| format!("{:?}", err.code));
    let mut near_matches = Vec::new();
    let mut expected = None;
    let mut actual = None;
    if let Some(ref d) = err.details {
        expected = d
            .expected
            .as_deref()
            .map(|s| truncate_utf8(&redact_flight_secrets(s), 1024));
        actual = d
            .actual
            .as_deref()
            .map(|s| truncate_utf8(&redact_flight_secrets(s), 1024));
        if let Some(ref nm_list) = d.near_matches {
            near_matches = nm_list
                .iter()
                .take(5)
                .map(|m: &ElementRefSummary| FlightNearMatch {
                    ref_id: m.ref_id,
                    role: m.role.clone(),
                    name: truncate_utf8(&redact_flight_secrets(&m.name), 256),
                    test_id: m.test_id.clone(),
                })
                .collect();
        }
    }
    FlightErrorInfo {
        name: code_str.clone(),
        code: code_str,
        message: truncate_utf8(&redact_flight_secrets(&err.message), MAX_ERROR_TEXT_BYTES),
        expected,
        actual,
        near_matches,
    }
}

impl FlightActionDraft {
    pub fn into_record(
        self,
        start_time_ms: f64,
        end_time_ms: f64,
        page_url_before: Option<String>,
        page_url_after: Option<String>,
        aria_snapshot: Option<String>,
        error: Option<FlightErrorInfo>,
    ) -> FlightActionRecord {
        let end_clamped = end_time_ms.max(start_time_ms);
        FlightActionRecord {
            call_id: String::new(),
            class_name: self.class_name,
            method: self.method,
            api_name: self.api_name,
            title: self.title,
            locator: self.locator,
            selector: self.selector,
            params: self.params,
            start_time_ms,
            end_time_ms: end_clamped,
            duration_ms: (end_clamped - start_time_ms).max(0.0),
            wall_time_ms: now_unix_ms(),
            page_url_before,
            page_url_after,
            box_rect: None,
            dom_snippet: None,
            aria_snapshot,
            error,
        }
    }
}

// ---------------------------------------------------------------------------
// Live Final-State Failure Probe (ONLY executed on failure / explicit export!)
// ---------------------------------------------------------------------------

const COMPACT_DOM_SNIPPET_JS: &str = r#"(() => {
  try {
    const root = document.body || document.documentElement;
    if (!root) return "";
    const clone = root.cloneNode(true);
    for (const el of clone.querySelectorAll("script, style, svg, noscript")) {
      el.remove();
    }
    for (const inp of clone.querySelectorAll("input")) {
      const t = (inp.getAttribute("type") || "").toLowerCase();
      const n = ((inp.getAttribute("name") || "") + " " + (inp.getAttribute("id") || "")).toLowerCase();
      if (t === "password" || /password|passwd|secret|token|api[_-]?key|otp|cvv/.test(n)) {
        inp.setAttribute("value", "[REDACTED]");
      }
    }
    return (clone.outerHTML || "").slice(0, 8192);
  } catch (_) {
    return "";
  }
})()"#;

/// Best-effort bounded capture of final DOM snippet, ARIA snapshot, and WebP keyframe
/// from a live `HOT` page at the instant of Attempt-0 failure (`<= 1.2s` bounded timeout).
/// Never runs during passing steps.
pub async fn capture_live_failure_context(entry: &mut SessionEntry, need_frame: bool) {
    if !entry.flight_recorder.is_active() {
        return;
    }
    let Some(ref live) = entry.live else {
        return;
    };
    let page: Arc<dyn EnginePage> = Arc::clone(&live.page);
    let url = entry.url.clone();

    let dom_snippet = if entry.javascript_enabled {
        tokio::time::timeout(
            Duration::from_millis(600),
            page.eval_internal_json(COMPACT_DOM_SNIPPET_JS, false),
        )
        .await
        .ok()
        .and_then(|r| r.ok())
        .and_then(|v| v.as_str().map(str::to_string))
        .filter(|s| !s.is_empty())
    } else {
        None
    };

    let aria_snapshot = if !entry.last_elements.is_empty() {
        summarize_elements_as_aria(&entry.last_elements)
    } else {
        tokio::time::timeout(
            Duration::from_millis(600),
            page.extract_interactive(false, 60),
        )
        .await
        .ok()
        .and_then(|r| r.ok())
        .and_then(|els| summarize_elements_as_aria(&els))
    };

    entry
        .flight_recorder
        .record_snapshot(&url, dom_snippet.as_deref(), aria_snapshot.as_deref());

    if need_frame {
        let has_keyframe = entry
            .flight_recorder
            .inner
            .recorder
            .lock()
            .map(|g| {
                g.entries
                    .iter()
                    .any(|e| matches!(e.event, FlightEvent::Keyframe(_)))
            })
            .unwrap_or(false);
        if !has_keyframe {
            if let Ok(Ok(raw_frame)) = tokio::time::timeout(
                Duration::from_millis(1200),
                page.capture_frame(CaptureOptions::default()),
            )
            .await
            {
                if let Ok(encoded) =
                    playright_vision::annotate_and_encode_webp_frame(&raw_frame, &[], false)
                {
                    entry.flight_recorder.record_keyframe(
                        &encoded.webp_bytes,
                        encoded.width,
                        encoded.height,
                        None,
                    );
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Redacted JSON AI Failure Capsule & `show-trace`-Compatible `trace.zip`
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlightFailureSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locator: Option<String>,
    pub error_code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub near_matches: Vec<FlightNearMatch>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlightArtifactPaths {
    pub trace_zip_path: String,
    pub failure_capsule_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_screenshot_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlightViewportSummary {
    pub width: u32,
    pub height: u32,
    pub device_scale_factor: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlightFailureCapsule {
    pub schema_version: u32,
    pub session_id: String,
    pub engine: String,
    pub attempt: u32,
    pub captured_at_unix_ms: u64,
    pub title: String,
    pub page_url: String,
    pub page_title: String,
    pub viewport: FlightViewportSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<FlightFailureSummary>,
    pub actions: Vec<FlightActionRecord>,
    pub console: Vec<FlightConsoleRecord>,
    pub network: Vec<FlightNetworkRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_requests: Vec<FlightPendingRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dom_snippet: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aria_snapshot: Option<String>,
    pub ring_buffer_stats: FlightRingBufferStats,
    pub artifacts: FlightArtifactPaths,
    pub ai_prompt_markdown: String,
    pub redacted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlightRecordExportResult {
    pub trace_path: String,
    pub capsule_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screenshot_path: Option<String>,
    pub capsule: FlightFailureCapsule,
}

struct RecorderSnapshot {
    session_id: String,
    engine: EngineKind,
    viewport: ViewportConfig,
    started_wall_ms: u64,
    started_monotonic_ms: f64,
    stats: FlightRingBufferStats,
    entries: Vec<FlightRecordEntry>,
    pending_requests: Vec<FlightPendingRequest>,
}

impl FlightRecorderHandle {
    fn snapshot_for_export(&self) -> RecorderSnapshot {
        let now_mono = flight_monotonic_ms();
        let guard = self.inner.recorder.lock().expect("flight recorder lock");
        let pending_requests = guard
            .in_flight
            .iter()
            .map(|r| FlightPendingRequest {
                request_id: r.request_id.clone(),
                method: r.method.clone(),
                url: r.url.clone(),
                resource_type: r.resource_type.clone(),
                started_at_unix_ms: r.started_wall_ms,
                elapsed_ms: (now_mono - r.started_monotonic_ms).max(0.0),
            })
            .collect();
        RecorderSnapshot {
            session_id: guard.session_id.clone(),
            engine: guard.engine,
            viewport: guard.viewport.clone(),
            started_wall_ms: guard.started_wall_ms,
            started_monotonic_ms: guard.started_monotonic_ms,
            stats: guard.stats(),
            entries: guard.entries.iter().cloned().collect(),
            pending_requests,
        }
    }
}

fn current_platform_label() -> &'static str {
    if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "windows") {
        "win32"
    } else {
        "unix"
    }
}

fn iso_timestamp_from_unix_ms(unix_ms: u64) -> String {
    // Compact RFC 3339 UTC timestamp from epoch milliseconds without external chrono dependency.
    let secs = (unix_ms / 1000) as i64;
    let millis = unix_ms % 1000;
    let days = secs.div_euclid(86_400);
    let sec_of_day = secs.rem_euclid(86_400);
    let hour = sec_of_day / 3600;
    let minute = (sec_of_day % 3600) / 60;
    let second = sec_of_day % 60;

    // Howard Hinnant civil-from-days algorithm
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };

    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

fn build_trace_zip_from_snapshot(
    snap: &RecorderSnapshot,
    title: &str,
    fallback_page_url: &str,
    external_failure_message: Option<&str>,
) -> anyhow::Result<Vec<u8>> {
    let page_id = format!("page@{}", snap.session_id);
    let frame_id = format!("frame@{}", snap.session_id);
    let safe_title = redact_flight_secrets(title);
    let safe_fallback_url = redact_flight_url(fallback_page_url);

    let mut trace_lines: Vec<String> = Vec::with_capacity(snap.entries.len() * 2 + 4);
    let mut network_lines: Vec<String> = Vec::new();
    let mut resources: BTreeMap<String, Vec<u8>> = BTreeMap::new();

    let header = json!({
        "type": "context-options",
        "version": 7,
        "origin": "flight-recorder",
        "browserName": snap.engine.to_string(),
        "platform": current_platform_label(),
        "title": safe_title,
        "wallTime": snap.started_wall_ms,
        "monotonicTime": snap.started_monotonic_ms,
        "sdkLanguage": "javascript",
        "options": {
            "viewport": {
                "width": snap.viewport.width,
                "height": snap.viewport.height,
            }
        }
    });
    trace_lines.push(serde_json::to_string(&header)?);

    let mut saw_action_error = false;
    let mut saw_snapshot = false;
    let mut latest_dom: Option<String> = None;
    let mut latest_aria: Option<String> = None;
    let mut latest_call_id: Option<String> = None;
    let mut latest_ts = snap.started_monotonic_ms;

    for entry in &snap.entries {
        match &entry.event {
            FlightEvent::Action(act) => {
                latest_call_id = Some(act.call_id.clone());
                latest_ts = act.end_time_ms.max(latest_ts);
                if act.dom_snippet.is_some() {
                    latest_dom.clone_from(&act.dom_snippet);
                }
                if act.aria_snapshot.is_some() {
                    latest_aria.clone_from(&act.aria_snapshot);
                }
                let mut before = serde_json::Map::new();
                before.insert("type".to_string(), json!("before"));
                before.insert("callId".to_string(), json!(act.call_id));
                before.insert("startTime".to_string(), json!(act.start_time_ms));
                before.insert("class".to_string(), json!(act.class_name));
                before.insert("method".to_string(), json!(act.method));
                before.insert("apiName".to_string(), json!(act.api_name));
                if let Some(ref t) = act.title {
                    before.insert("title".to_string(), json!(t));
                }
                before.insert("params".to_string(), act.params.clone());
                before.insert("pageId".to_string(), json!(page_id));
                if let Some(ref loc) = act.locator {
                    before.insert("locator".to_string(), json!(loc));
                }
                if let Some(ref sel) = act.selector {
                    before.insert("selector".to_string(), json!(sel));
                }
                if let Some(ref u) = act.page_url_before {
                    before.insert("pageUrl".to_string(), json!(u));
                }
                trace_lines.push(serde_json::to_string(&Value::Object(before))?);

                let mut after = serde_json::Map::new();
                after.insert("type".to_string(), json!("after"));
                after.insert("callId".to_string(), json!(act.call_id));
                after.insert("endTime".to_string(), json!(act.end_time_ms));
                if let Some(ref u) = act.page_url_after.as_ref().or(act.page_url_before.as_ref()) {
                    after.insert("pageUrl".to_string(), json!(u));
                }
                if let Some(ref b) = act.box_rect {
                    after.insert("box".to_string(), serde_json::to_value(b)?);
                }
                if let Some(ref dom) = act.dom_snippet {
                    after.insert("domSnippet".to_string(), json!(dom));
                }
                if let Some(ref aria) = act.aria_snapshot {
                    after.insert("ariaSnapshot".to_string(), json!(aria));
                }
                if let Some(ref err) = act.error {
                    saw_action_error = true;
                    after.insert(
                        "error".to_string(),
                        json!({
                            "name": err.name,
                            "message": err.message,
                        }),
                    );
                }
                trace_lines.push(serde_json::to_string(&Value::Object(after))?);
            }
            FlightEvent::Console(con) => {
                latest_ts = con.time_ms.max(latest_ts);
                if con.is_page_error {
                    let ev = json!({
                        "type": "event",
                        "time": con.time_ms,
                        "class": "Page",
                        "method": "pageError",
                        "pageId": page_id,
                        "params": {
                            "error": {
                                "error": {
                                    "name": "UncaughtError",
                                    "message": con.text,
                                }
                            }
                        }
                    });
                    trace_lines.push(serde_json::to_string(&ev)?);
                } else {
                    let ev = json!({
                        "type": "console",
                        "time": con.time_ms,
                        "messageType": con.message_type,
                        "text": con.text,
                        "location": {
                            "url": con.url,
                            "lineNumber": con.line_number,
                            "columnNumber": con.column_number,
                        },
                        "pageId": page_id,
                    });
                    trace_lines.push(serde_json::to_string(&ev)?);
                }
            }
            FlightEvent::Snapshot(s) => {
                saw_snapshot = true;
                latest_ts = s.timestamp_ms.max(latest_ts);
                if s.dom_snippet.is_some() {
                    latest_dom.clone_from(&s.dom_snippet);
                }
                if s.aria_snapshot.is_some() {
                    latest_aria.clone_from(&s.aria_snapshot);
                }
                let html_preview = s.dom_snippet.as_deref().unwrap_or("");
                let ev = json!({
                    "type": "frame-snapshot",
                    "snapshot": {
                        "callId": s.call_id,
                        "snapshotName": format!("after@{}", s.call_id),
                        "pageId": page_id,
                        "frameId": frame_id,
                        "frameUrl": s.frame_url,
                        "doctype": "html",
                        "html": ["HTML", {}, ["BODY", {}, html_preview]],
                        "viewport": {
                            "width": snap.viewport.width,
                            "height": snap.viewport.height,
                        },
                        "timestamp": s.timestamp_ms,
                        "resourceOverrides": [],
                        "domSnippet": s.dom_snippet,
                        "ariaSnapshot": s.aria_snapshot,
                    }
                });
                trace_lines.push(serde_json::to_string(&ev)?);
            }
            FlightEvent::Keyframe(kf) => {
                latest_ts = kf.timestamp_ms.max(latest_ts);
                let res_key = format!("resources/{}", kf.resource_name);
                resources
                    .entry(res_key)
                    .or_insert_with(|| kf.webp_bytes.clone());
                let mut frame_ev = serde_json::Map::new();
                frame_ev.insert("type".to_string(), json!("screencast-frame"));
                frame_ev.insert("pageId".to_string(), json!(page_id));
                frame_ev.insert("sha1".to_string(), json!(kf.resource_name));
                frame_ev.insert("width".to_string(), json!(kf.width));
                frame_ev.insert("height".to_string(), json!(kf.height));
                frame_ev.insert("timestamp".to_string(), json!(kf.timestamp_ms));
                frame_ev.insert("frameSwapWallTime".to_string(), json!(kf.wall_time_ms));
                if let Some(ref cid) = kf.call_id.as_ref().or(latest_call_id.as_ref()) {
                    frame_ev.insert("callId".to_string(), json!(cid));
                }
                if let Some(ref b) = kf.box_rect {
                    frame_ev.insert("box".to_string(), serde_json::to_value(b)?);
                }
                trace_lines.push(serde_json::to_string(&Value::Object(frame_ev))?);
            }
            FlightEvent::Network(net) => {
                let mut resp_obj = serde_json::Map::new();
                resp_obj.insert("status".to_string(), json!(net.status));
                resp_obj.insert("statusText".to_string(), json!(net.status_text));
                resp_obj.insert("httpVersion".to_string(), json!("HTTP/1.1"));
                resp_obj.insert("cookies".to_string(), json!([]));
                resp_obj.insert(
                    "headers".to_string(),
                    serde_json::to_value(&net.response_headers)?,
                );
                resp_obj.insert(
                    "content".to_string(),
                    json!({
                        "size": net.response_body_size,
                        "mimeType": net.mime_type,
                    }),
                );
                resp_obj.insert("redirectURL".to_string(), json!(""));
                resp_obj.insert("headersSize".to_string(), json!(-1));
                resp_obj.insert("bodySize".to_string(), json!(net.response_body_size));
                if let Some(ref fail) = net.failure_text {
                    resp_obj.insert("_failureText".to_string(), json!(fail));
                }

                let net_ev = json!({
                    "type": "resource-snapshot",
                    "snapshot": {
                        "pageref": page_id,
                        "startedDateTime": iso_timestamp_from_unix_ms(net.wall_time_ms),
                        "time": net.duration_ms,
                        "request": {
                            "method": net.method,
                            "url": net.url,
                            "httpVersion": "HTTP/1.1",
                            "cookies": [],
                            "headers": net.request_headers,
                            "queryString": [],
                            "headersSize": -1,
                            "bodySize": net.request_body_size,
                        },
                        "response": Value::Object(resp_obj),
                        "cache": {},
                        "timings": { "send": 0, "wait": net.duration_ms, "receive": 0 },
                        "_monotonicTime": net.monotonic_ms,
                    }
                });
                network_lines.push(serde_json::to_string(&net_ev)?);
            }
            FlightEvent::Navigation { .. } => {}
        }
    }

    // If the failure came from an external JS assertion/timeout (not a daemon RPC error),
    // record a synthetic failed step so `show-trace` highlights the exact failure point.
    if !saw_action_error {
        if let Some(ext_msg) = external_failure_message.filter(|s| !s.trim().is_empty()) {
            let safe_msg = truncate_utf8(&redact_flight_secrets(ext_msg), MAX_ERROR_TEXT_BYTES);
            let fail_call_id = "call@failure".to_string();
            let before = json!({
                "type": "before",
                "callId": fail_call_id,
                "startTime": latest_ts,
                "class": "Expect",
                "method": "failure",
                "apiName": "test.failure",
                "title": "Attempt-0 failure",
                "params": {},
                "pageId": page_id,
                "pageUrl": safe_fallback_url,
            });
            let after = json!({
                "type": "after",
                "callId": fail_call_id,
                "endTime": latest_ts,
                "pageUrl": safe_fallback_url,
                "domSnippet": latest_dom,
                "ariaSnapshot": latest_aria,
                "error": {
                    "name": "TestFailure",
                    "message": safe_msg,
                }
            });
            trace_lines.push(serde_json::to_string(&before)?);
            trace_lines.push(serde_json::to_string(&after)?);
        }
    }

    if !saw_snapshot && (latest_dom.is_some() || latest_aria.is_some()) {
        let cid = latest_call_id.unwrap_or_else(|| "final@0".to_string());
        let ev = json!({
            "type": "frame-snapshot",
            "snapshot": {
                "callId": cid,
                "snapshotName": format!("after@{cid}"),
                "pageId": page_id,
                "frameId": frame_id,
                "frameUrl": safe_fallback_url,
                "doctype": "html",
                "html": ["HTML", {}, ["BODY", {}, latest_dom.as_deref().unwrap_or("")]],
                "viewport": {
                    "width": snap.viewport.width,
                    "height": snap.viewport.height,
                },
                "timestamp": latest_ts,
                "resourceOverrides": [],
                "domSnippet": latest_dom,
                "ariaSnapshot": latest_aria,
            }
        });
        trace_lines.push(serde_json::to_string(&ev)?);
    }

    let mut trace_ndjson = trace_lines.join("\n");
    trace_ndjson.push('\n');
    let mut network_ndjson = network_lines.join("\n");
    if !network_ndjson.is_empty() {
        network_ndjson.push('\n');
    }

    let mut zip_entries: Vec<(String, Vec<u8>)> = Vec::with_capacity(2 + resources.len());
    zip_entries.push(("trace.trace".to_string(), trace_ndjson.into_bytes()));
    zip_entries.push(("trace.network".to_string(), network_ndjson.into_bytes()));
    for (name, bytes) in resources {
        zip_entries.push((name, bytes));
    }

    build_store_zip_archive(&zip_entries)
}

#[allow(clippy::too_many_arguments)]
fn build_ai_markdown_from_capsule(
    title: &str,
    engine: EngineKind,
    viewport: &ViewportConfig,
    page_url: &str,
    failure: Option<&FlightFailureSummary>,
    actions: &[FlightActionRecord],
    console: &[FlightConsoleRecord],
    network: &[FlightNetworkRecord],
    pending: &[FlightPendingRequest],
    dom_snippet: Option<&str>,
    aria_snapshot: Option<&str>,
    trace_zip_path: &str,
) -> String {
    let mut md = String::with_capacity(2048);
    let _ = writeln!(md, "# PlayRight Attempt-0 Flight Recorder Failure Capsule\n");
    let _ = writeln!(md, "- **Title:** {title}");
    let _ = writeln!(
        md,
        "- **Engine:** {engine} | **Viewport:** {}x{}",
        viewport.width, viewport.height
    );
    let _ = writeln!(md, "- **Page URL:** `{page_url}`");
    let _ = writeln!(md, "- **Trace Archive:** `{trace_zip_path}`");

    if let Some(f) = failure {
        let _ = writeln!(md, "\n## Primary Failure (`{}`)", f.error_code);
        if let Some(ref api) = f.api_name {
            let _ = writeln!(md, "- **Step:** `{api}`");
        }
        if let Some(ref loc) = f.locator {
            let _ = writeln!(md, "- **Locator:** `{loc}`");
        }
        let _ = writeln!(md, "- **Message:** {}", f.message);
        if let Some(ref exp) = f.expected {
            let _ = writeln!(md, "- **Expected:** `{exp}`");
        }
        if let Some(ref act) = f.actual {
            let _ = writeln!(md, "- **Actual:** `{act}`");
        }
        if !f.near_matches.is_empty() {
            let _ = writeln!(md, "- **Candidate Near-Matches:**");
            for nm in &f.near_matches {
                let _ = writeln!(md, "  - `@{}` `{}` {:?}", nm.ref_id, nm.role, nm.name);
            }
        }
    }

    if !actions.is_empty() {
        let _ = writeln!(md, "\n## Recent Flight Actions");
        let start = actions.len().saturating_sub(10);
        for (idx, a) in actions[start..].iter().enumerate() {
            let status = if a.error.is_some() { "FAIL" } else { "OK" };
            let loc = a.locator.as_deref().unwrap_or("");
            if loc.is_empty() {
                let _ = writeln!(
                    md,
                    "{}. `[{}]` `{}` ({:.0}ms)",
                    start + idx + 1,
                    status,
                    a.api_name,
                    a.duration_ms
                );
            } else {
                let _ = writeln!(
                    md,
                    "{}. `[{}]` `{}` on `{}` ({:.0}ms)",
                    start + idx + 1,
                    status,
                    a.api_name,
                    loc,
                    a.duration_ms
                );
            }
        }
    }

    if let Some(aria) = aria_snapshot {
        let _ = writeln!(
            md,
            "\n## ARIA Snapshot\n```yaml\n{}\n```",
            truncate_utf8(aria, 1500)
        );
    }
    if let Some(dom) = dom_snippet {
        let _ = writeln!(
            md,
            "\n## DOM Snippet\n```html\n{}\n```",
            truncate_utf8(dom, 1024)
        );
    }

    if !console.is_empty() {
        let _ = writeln!(md, "\n## Console & Page Errors");
        let start = console.len().saturating_sub(10);
        for c in &console[start..] {
            let _ = writeln!(
                md,
                "- `[{}]` {}",
                c.message_type,
                truncate_utf8(&c.text, 300)
            );
        }
    }

    if !network.is_empty() || !pending.is_empty() {
        let _ = writeln!(md, "\n## Network Exchanges");
        let start = network.len().saturating_sub(10);
        for n in &network[start..] {
            if let Some(ref fail) = n.failure_text {
                let _ = writeln!(md, "- `{} FAIL ({})` `{}`", n.method, fail, n.url);
            } else {
                let _ = writeln!(
                    md,
                    "- `{} {}` `{}` ({:.0}ms)",
                    n.method, n.status, n.url, n.duration_ms
                );
            }
        }
        for p in pending.iter().take(5) {
            let _ = writeln!(
                md,
                "- `{} PENDING` `{}` ({:.0}ms in-flight)",
                p.method, p.url, p.elapsed_ms
            );
        }
    }

    redact_flight_secrets(&md)
}

// ---------------------------------------------------------------------------
// Pure-Rust PKZIP (STORE + CRC-32 IEEE) Writer & Verifier
// ---------------------------------------------------------------------------

pub fn crc32_ieee(data: &[u8]) -> u32 {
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

pub fn validate_zip_entry_name(raw_name: &str) -> anyhow::Result<String> {
    if raw_name.is_empty() || raw_name.contains('\0') {
        anyhow::bail!("invalid ZIP entry path: empty or contains NUL");
    }
    let normalized = raw_name.replace('\\', "/");
    if normalized.starts_with('/') {
        anyhow::bail!("invalid ZIP entry path (absolute): {raw_name}");
    }
    let bytes = normalized.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        anyhow::bail!("invalid ZIP entry path (drive prefix): {raw_name}");
    }
    let mut clean = Vec::new();
    for seg in normalized.split('/') {
        if seg == ".." {
            anyhow::bail!("invalid ZIP entry path (traversal): {raw_name}");
        }
        if seg.is_empty() || seg == "." {
            continue;
        }
        clean.push(seg);
    }
    if clean.is_empty() {
        anyhow::bail!("invalid ZIP entry path (empty): {raw_name}");
    }
    Ok(clean.join("/"))
}

pub fn build_store_zip_archive(entries: &[(String, Vec<u8>)]) -> anyhow::Result<Vec<u8>> {
    if entries.len() >= usize::from(u16::MAX) {
        anyhow::bail!("too many ZIP entries");
    }
    let total_payload: usize = entries.iter().map(|(n, d)| 30 + n.len() + d.len()).sum();
    let mut local_buf = Vec::with_capacity(total_payload);
    let mut central_buf = Vec::with_capacity(entries.len() * 64);

    // Valid MS-DOS timestamp (2026-12-19 12:00:00)
    let dos_date: u16 = ((2026 - 1980) << 9) | (12 << 5) | 19;
    let dos_time: u16 = 12 << 11;

    for (raw_name, data) in entries {
        let safe_name = validate_zip_entry_name(raw_name)?;
        let name_bytes = safe_name.as_bytes();
        let crc = crc32_ieee(data);
        let size_u32 = u32::try_from(data.len()).map_err(|_| anyhow::anyhow!("ZIP entry >4GiB"))?;
        let name_len =
            u16::try_from(name_bytes.len()).map_err(|_| anyhow::anyhow!("ZIP name too long"))?;
        let local_offset =
            u32::try_from(local_buf.len()).map_err(|_| anyhow::anyhow!("ZIP offset >4GiB"))?;

        // Local file header (30 bytes)
        local_buf.extend_from_slice(&ZIP_LOCAL_HEADER_SIG.to_le_bytes());
        local_buf.extend_from_slice(&20u16.to_le_bytes()); // version needed (2.0)
        local_buf.extend_from_slice(&ZIP_UTF8_FLAG.to_le_bytes());
        local_buf.extend_from_slice(&ZIP_METHOD_STORE.to_le_bytes());
        local_buf.extend_from_slice(&dos_time.to_le_bytes());
        local_buf.extend_from_slice(&dos_date.to_le_bytes());
        local_buf.extend_from_slice(&crc.to_le_bytes());
        local_buf.extend_from_slice(&size_u32.to_le_bytes());
        local_buf.extend_from_slice(&size_u32.to_le_bytes());
        local_buf.extend_from_slice(&name_len.to_le_bytes());
        local_buf.extend_from_slice(&0u16.to_le_bytes()); // extra len
        local_buf.extend_from_slice(name_bytes);
        local_buf.extend_from_slice(data);

        // Central directory header (46 bytes)
        central_buf.extend_from_slice(&ZIP_CENTRAL_HEADER_SIG.to_le_bytes());
        central_buf.extend_from_slice(&20u16.to_le_bytes()); // version made by
        central_buf.extend_from_slice(&20u16.to_le_bytes()); // version needed
        central_buf.extend_from_slice(&ZIP_UTF8_FLAG.to_le_bytes());
        central_buf.extend_from_slice(&ZIP_METHOD_STORE.to_le_bytes());
        central_buf.extend_from_slice(&dos_time.to_le_bytes());
        central_buf.extend_from_slice(&dos_date.to_le_bytes());
        central_buf.extend_from_slice(&crc.to_le_bytes());
        central_buf.extend_from_slice(&size_u32.to_le_bytes());
        central_buf.extend_from_slice(&size_u32.to_le_bytes());
        central_buf.extend_from_slice(&name_len.to_le_bytes());
        central_buf.extend_from_slice(&0u16.to_le_bytes()); // extra len
        central_buf.extend_from_slice(&0u16.to_le_bytes()); // comment len
        central_buf.extend_from_slice(&0u16.to_le_bytes()); // disk number
        central_buf.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        central_buf.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        central_buf.extend_from_slice(&local_offset.to_le_bytes());
        central_buf.extend_from_slice(name_bytes);
    }

    let cd_offset =
        u32::try_from(local_buf.len()).map_err(|_| anyhow::anyhow!("ZIP central dir >4GiB"))?;
    let cd_size =
        u32::try_from(central_buf.len()).map_err(|_| anyhow::anyhow!("ZIP central dir >4GiB"))?;
    let count_u16 = entries.len() as u16;

    local_buf.extend_from_slice(&central_buf);
    // End of central directory record (22 bytes)
    local_buf.extend_from_slice(&ZIP_EOCD_SIG.to_le_bytes());
    local_buf.extend_from_slice(&0u16.to_le_bytes()); // disk number
    local_buf.extend_from_slice(&0u16.to_le_bytes()); // central dir start disk
    local_buf.extend_from_slice(&count_u16.to_le_bytes());
    local_buf.extend_from_slice(&count_u16.to_le_bytes());
    local_buf.extend_from_slice(&cd_size.to_le_bytes());
    local_buf.extend_from_slice(&cd_offset.to_le_bytes());
    local_buf.extend_from_slice(&0u16.to_le_bytes()); // comment len

    Ok(local_buf)
}

/// Reads and CRC-verifies a STORE PKZIP archive (matching `playright show-trace` validation rules).
pub fn read_store_zip_archive(buf: &[u8]) -> anyhow::Result<BTreeMap<String, Vec<u8>>> {
    if buf.len() < 22 {
        anyhow::bail!("ZIP archive too small");
    }
    let read_u16 = |off: usize| -> anyhow::Result<u16> {
        let s = buf.get(off..off + 2).ok_or_else(|| anyhow::anyhow!("EOF"))?;
        Ok(u16::from_le_bytes([s[0], s[1]]))
    };
    let read_u32 = |off: usize| -> anyhow::Result<u32> {
        let s = buf.get(off..off + 4).ok_or_else(|| anyhow::anyhow!("EOF"))?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    };

    let min_eocd = buf.len().saturating_sub(22 + 65_535);
    let mut eocd_pos = None;
    for pos in (min_eocd..=buf.len() - 22).rev() {
        if read_u32(pos)? == ZIP_EOCD_SIG {
            let comment_len = usize::from(read_u16(pos + 20)?);
            if pos + 22 + comment_len == buf.len() {
                eocd_pos = Some(pos);
                break;
            }
        }
    }
    let eocd_pos = eocd_pos.ok_or_else(|| anyhow::anyhow!("missing ZIP EOCD"))?;
    let entry_count = usize::from(read_u16(eocd_pos + 10)?);
    let cd_size = read_u32(eocd_pos + 12)? as usize;
    let cd_offset = read_u32(eocd_pos + 16)? as usize;
    let cd_end = cd_offset
        .checked_add(cd_size)
        .filter(|&e| e <= eocd_pos)
        .ok_or_else(|| anyhow::anyhow!("invalid ZIP central directory bounds"))?;

    let mut out = BTreeMap::new();
    let mut pos = cd_offset;
    for _ in 0..entry_count {
        if pos + 46 > cd_end || read_u32(pos)? != ZIP_CENTRAL_HEADER_SIG {
            anyhow::bail!("corrupt central directory header");
        }
        let method = read_u16(pos + 10)?;
        if method != ZIP_METHOD_STORE {
            anyhow::bail!("unsupported compression method {method}");
        }
        let expected_crc = read_u32(pos + 16)?;
        let comp_size = read_u32(pos + 20)? as usize;
        let uncomp_size = read_u32(pos + 24)? as usize;
        let name_len = usize::from(read_u16(pos + 28)?);
        let extra_len = usize::from(read_u16(pos + 30)?);
        let comment_len = usize::from(read_u16(pos + 32)?);
        let local_offset = read_u32(pos + 42)? as usize;

        let name_end = pos + 46 + name_len;
        let next_pos = name_end + extra_len + comment_len;
        if next_pos > cd_end {
            anyhow::bail!("truncated central directory entry");
        }
        let raw_name = std::str::from_utf8(&buf[pos + 46..name_end])?;
        let safe_name = validate_zip_entry_name(raw_name)?;
        pos = next_pos;

        if local_offset + 30 > buf.len() || read_u32(local_offset)? != ZIP_LOCAL_HEADER_SIG {
            anyhow::bail!("corrupt local header for {safe_name}");
        }
        let local_name_len = usize::from(read_u16(local_offset + 26)?);
        let local_extra_len = usize::from(read_u16(local_offset + 28)?);
        let data_start = local_offset + 30 + local_name_len + local_extra_len;
        let data_end = data_start + comp_size;
        let slice = buf
            .get(data_start..data_end)
            .ok_or_else(|| anyhow::anyhow!("truncated payload for {safe_name}"))?;
        if comp_size != uncomp_size {
            anyhow::bail!("size mismatch for {safe_name}");
        }
        if crc32_ieee(slice) != expected_crc {
            anyhow::bail!("CRC-32 mismatch for {safe_name}");
        }
        out.insert(safe_name, slice.to_vec());
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// `0600` / `0700` File Materialization + `retention-v1` Registration (`ADR-006`)
// ---------------------------------------------------------------------------

fn is_os_root_symlink_dir(p: &Path) -> bool {
    matches!(
        p.to_str(),
        Some("/tmp" | "/var" | "/etc")
    )
}

fn ensure_private_dir_0700(dir: &Path) -> std::io::Result<()> {
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    // Walk all existing ancestors using `symlink_metadata()` (never following symlinks)
    // so a symlinked ancestor like `<dir>/evil_symlink/nested` is rejected before creation.
    let mut to_create: Vec<&Path> = Vec::new();
    let mut cur = Some(dir);
    while let Some(p) = cur {
        if p.as_os_str().is_empty() {
            break;
        }
        match p.symlink_metadata() {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    if !is_os_root_symlink_dir(p) {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            format!(
                                "refusing symlinked flight output ancestor directory {}",
                                p.display()
                            ),
                        ));
                    }
                } else if !meta.is_dir() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("flight output ancestor {} is not a directory", p.display()),
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                to_create.push(p);
            }
            Err(e) => return Err(e),
        }
        cur = p.parent();
    }

    if to_create.is_empty() {
        if let Ok(meta) = dir.symlink_metadata() {
            if meta.is_dir() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::{MetadataExt, PermissionsExt};
                    if meta.uid() == unsafe { libc::geteuid() }
                        && (meta.mode() & 0o077) != 0
                        && dir != Path::new("/")
                        && dir != Path::new("/tmp")
                        && dir != std::env::temp_dir()
                    {
                        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
                    }
                }
            }
        }
        return Ok(());
    }

    for anc in to_create.into_iter().rev() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
            match fs::DirBuilder::new().mode(0o700).create(anc) {
                Ok(()) => {
                    let _ = fs::set_permissions(anc, fs::Permissions::from_mode(0o700));
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        #[cfg(not(unix))]
        {
            fs::create_dir_all(anc)?;
        }
    }
    Ok(())
}

fn reject_symlink_target(path: &Path) -> std::io::Result<()> {
    if path.to_string_lossy().contains('\0') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path contains NUL byte",
        ));
    }
    if let Ok(meta) = path.symlink_metadata() {
        if meta.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("refusing to write through symlink {}", path.display()),
            ));
        }
    }
    if let Some(parent) = path.parent() {
        ensure_private_dir_0700(parent)?;
    }
    Ok(())
}

fn is_retention_results_in_scope(runtime_dir: &Path, target: &Path) -> bool {
    let Some(name) = target.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let Some(parent) = target.parent() else {
        return false;
    };
    let canon_parent = parent.canonicalize().unwrap_or_else(|_| parent.to_path_buf());
    let canon_runtime = runtime_dir
        .canonicalize()
        .unwrap_or_else(|_| runtime_dir.to_path_buf());
    if canon_parent.starts_with(canon_runtime.join("profiles"))
        || canon_parent.starts_with(canon_runtime.join("retention-v1"))
    {
        return false;
    }
    let base = name
        .split_once('-')
        .filter(|(n, _)| n.parse::<u128>().is_ok())
        .map_or(name, |(_, n)| n);
    matches!(
        base,
        "trace.zip" | "flight-trace.zip" | "failure-capsule.json"
    ) || base.starts_with("attachment-")
        || base.ends_with("-trace.zip")
        || base.ends_with("-failure-capsule.json")
}

fn write_private_0600_artifact(
    paths: &RuntimePaths,
    target: &Path,
    bytes: &[u8],
) -> std::io::Result<PathBuf> {
    reject_symlink_target(target)?;
    let written_path = if is_retention_results_in_scope(&paths.runtime_dir, target) {
        retention::artifact(paths, Kind::Results, target, bytes)?
    } else {
        // Explicit custom user export path outside managed `Kind::Results` naming:
        // write atomically via `0600` temp inode without clobbering symlinks.
        let parent = target.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
        let tmp = parent.join(format!(
            ".playright-flight-{}-{}.tmp",
            std::process::id(),
            next_nonce()
        ));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Err(e) = f.set_permissions(fs::Permissions::from_mode(0o600)) {
                let _ = fs::remove_file(&tmp);
                return Err(e);
            }
        }
        if let Err(e) = f.write_all(bytes).and_then(|()| fs::rename(&tmp, target)) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        target.to_path_buf()
    };

    Ok(written_path)
}

/// Materializes the session's in-memory Flight Recorder into a `show-trace`-compatible `.zip`
/// archive and a redacted JSON AI Failure Capsule (`0600` files, `0700` dirs, `retention-v1` tracked).
#[allow(clippy::too_many_arguments)]
pub fn materialize_flight_record(
    paths: &RuntimePaths,
    handle: &FlightRecorderHandle,
    page_url: &str,
    page_title: &str,
    screenshot_path: Option<&str>,
    opts: &ExportFlightRecordOpts,
    default_trace_filename: &str,
) -> Result<FlightRecordExportResult, CodedAppError> {
    let snap = handle.snapshot_for_export();

    let base_dir = if let Some(ref dir) = opts.output_dir {
        PathBuf::from(dir)
    } else if let Some(parent) = opts
        .trace_path
        .as_deref()
        .and_then(|p| Path::new(p).parent())
        .filter(|p| !p.as_os_str().is_empty())
    {
        parent.to_path_buf()
    } else if let Some(parent) = opts
        .capsule_path
        .as_deref()
        .and_then(|p| Path::new(p).parent())
        .filter(|p| !p.as_os_str().is_empty())
    {
        parent.to_path_buf()
    } else {
        paths
            .runtime_dir
            .join("flight-records")
            .join(format!("{}-{}", snap.session_id, next_nonce()))
    };

    let desired_trace_path = opts
        .trace_path
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(|| base_dir.join(default_trace_filename));
    let desired_capsule_path = opts
        .capsule_path
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(|| base_dir.join("failure-capsule.json"));

    let title = opts
        .title
        .as_deref()
        .filter(|t| !t.trim().is_empty())
        .map(redact_flight_secrets)
        .unwrap_or_else(|| format!("Attempt-{} Flight Record ({})", opts.attempt, snap.session_id));
    let safe_page_url = redact_flight_url(page_url);
    let safe_page_title = truncate_utf8(&redact_flight_secrets(page_title), 512);

    let zip_bytes = build_trace_zip_from_snapshot(
        &snap,
        &title,
        &safe_page_url,
        opts.failure_message.as_deref(),
    )
    .map_err(|e| {
        CodedAppError::simple(
            ErrorCode::InvalidRequest,
            format!("failed to build flight trace.zip: {e}"),
            false,
        )
    })?;

    let actual_trace_path =
        write_private_0600_artifact(paths, &desired_trace_path, &zip_bytes).map_err(|e| {
            CodedAppError::simple(
                ErrorCode::InvalidRequest,
                format!(
                    "failed to write flight trace {}: {e}",
                    desired_trace_path.display()
                ),
                false,
            )
        })?;

    // Collect structured fields for the AI Failure Capsule
    let mut actions = Vec::new();
    let mut console = Vec::new();
    let mut network = Vec::new();
    let mut dom_snippet: Option<String> = None;
    let mut aria_snapshot: Option<String> = None;

    for entry in &snap.entries {
        match &entry.event {
            FlightEvent::Action(a) => {
                if a.dom_snippet.is_some() {
                    dom_snippet.clone_from(&a.dom_snippet);
                }
                if a.aria_snapshot.is_some() {
                    aria_snapshot.clone_from(&a.aria_snapshot);
                }
                actions.push((**a).clone());
            }
            FlightEvent::Console(c) => console.push(c.clone()),
            FlightEvent::Network(n) => network.push((**n).clone()),
            FlightEvent::Snapshot(s) => {
                if s.dom_snippet.is_some() {
                    dom_snippet.clone_from(&s.dom_snippet);
                }
                if s.aria_snapshot.is_some() {
                    aria_snapshot.clone_from(&s.aria_snapshot);
                }
            }
            FlightEvent::Keyframe(_) | FlightEvent::Navigation { .. } => {}
        }
    }

    let failure = actions
        .iter()
        .rev()
        .find_map(|a| {
            let err = a.error.as_ref()?;
            Some(FlightFailureSummary {
                call_id: Some(a.call_id.clone()),
                api_name: Some(a.api_name.clone()),
                locator: a.locator.clone(),
                error_code: err.code.clone(),
                message: err.message.clone(),
                expected: err.expected.clone(),
                actual: err.actual.clone(),
                near_matches: err.near_matches.clone(),
            })
        })
        .or_else(|| {
            opts.failure_message
                .as_deref()
                .filter(|m| !m.trim().is_empty())
                .map(|msg| FlightFailureSummary {
                    call_id: None,
                    api_name: actions.last().map(|a| a.api_name.clone()),
                    locator: actions.last().and_then(|a| a.locator.clone()),
                    error_code: "TEST_FAILURE".to_string(),
                    message: truncate_utf8(&redact_flight_secrets(msg), MAX_ERROR_TEXT_BYTES),
                    expected: None,
                    actual: None,
                    near_matches: Vec::new(),
                })
        })
        .or_else(|| {
            console.iter().rev().find(|c| c.is_page_error).map(|c| {
                FlightFailureSummary {
                    call_id: None,
                    api_name: actions.last().map(|a| a.api_name.clone()),
                    locator: None,
                    error_code: "UNCAUGHT_PAGE_ERROR".to_string(),
                    message: c.text.clone(),
                    expected: None,
                    actual: None,
                    near_matches: Vec::new(),
                }
            })
        });

    let trace_path_str = actual_trace_path.to_string_lossy().to_string();
    let safe_screenshot = screenshot_path.map(redact_flight_secrets);

    let ai_prompt_markdown = build_ai_markdown_from_capsule(
        &title,
        snap.engine,
        &snap.viewport,
        &safe_page_url,
        failure.as_ref(),
        &actions,
        &console,
        &network,
        &snap.pending_requests,
        dom_snippet.as_deref(),
        aria_snapshot.as_deref(),
        &trace_path_str,
    );

    // Pre-compute capsule with desired capsule path; if collision suffixing changes the actual path,
    // update `artifacts.failure_capsule_path` so the returned struct & written file are consistent.
    let mut capsule = FlightFailureCapsule {
        schema_version: FLIGHT_CAPSULE_SCHEMA_VERSION,
        session_id: snap.session_id,
        engine: snap.engine.to_string(),
        attempt: opts.attempt,
        captured_at_unix_ms: now_unix_ms(),
        title,
        page_url: safe_page_url,
        page_title: safe_page_title,
        viewport: FlightViewportSummary {
            width: snap.viewport.width,
            height: snap.viewport.height,
            device_scale_factor: snap.viewport.device_scale_factor,
        },
        failure,
        actions,
        console,
        network,
        pending_requests: snap.pending_requests,
        dom_snippet,
        aria_snapshot,
        ring_buffer_stats: snap.stats,
        artifacts: FlightArtifactPaths {
            trace_zip_path: trace_path_str.clone(),
            failure_capsule_path: desired_capsule_path.to_string_lossy().to_string(),
            failure_screenshot_path: safe_screenshot.clone(),
        },
        ai_prompt_markdown,
        redacted: true,
    };

    let capsule_bytes = serde_json::to_vec_pretty(&capsule).map_err(|e| {
        CodedAppError::simple(
            ErrorCode::InvalidRequest,
            format!("failed to serialize failure capsule: {e}"),
            false,
        )
    })?;

    let actual_capsule_path =
        write_private_0600_artifact(paths, &desired_capsule_path, &capsule_bytes).map_err(|e| {
            CodedAppError::simple(
                ErrorCode::InvalidRequest,
                format!(
                    "failed to write failure capsule {}: {e}",
                    desired_capsule_path.display()
                ),
                false,
            )
        })?;

    let capsule_path_str = actual_capsule_path.to_string_lossy().to_string();
    capsule.artifacts.failure_capsule_path = capsule_path_str.clone();

    Ok(FlightRecordExportResult {
        trace_path: trace_path_str,
        capsule_path: capsule_path_str,
        screenshot_path: safe_screenshot,
        capsule,
    })
}

// ---------------------------------------------------------------------------
// Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PlayRightConfig;
    use playright_protocol::NetworkDetail;

    fn temp_runtime(tag: &str) -> (PathBuf, RuntimePaths) {
        let root = std::env::temp_dir().join(format!(
            "playright-flight-rec-{tag}-{}-{}",
            std::process::id(),
            next_nonce()
        ));
        fs::create_dir_all(&root).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let paths = RuntimePaths {
            config_path: root.join("config.toml"),
            socket_path: root.join("playrightd.sock"),
            pid_path: root.join("playrightd.pid"),
            lock_path: root.join("playrightd.lock"),
            log_path: root.join("playrightd.log"),
            chrome_profile_dir: root.join("chrome-profile"),
            profiles_dir: root.join("profiles"),
            hibernated_dir: root.join("hibernated"),
            frames_dir: root.join("cache").join("frames"),
            runtime_dir: root.clone(),
        };
        paths.ensure_dirs().unwrap();
        (root, paths)
    }

    #[test]
    fn ring_buffer_enforces_hard_byte_cap_and_evicts_oldest_entries_fifo() {
        let cap = 4096usize;
        let handle = FlightRecorderHandle::with_max_bytes("test-cap", cap, true);

        for i in 0..80 {
            let draft = FlightActionDraft {
                class_name: "Locator".to_string(),
                method: "click".to_string(),
                api_name: "locator.click".to_string(),
                title: Some(format!("step-{i}")),
                locator: Some(format!("getByTestId(\"btn-{i}\")")),
                selector: Some(format!("[data-testid=\"btn-{i}\"]")),
                params: json!({ "index": i, "pad": "x".repeat(120) }),
            };
            handle.record_action(draft.into_record(
                i as f64 * 10.0,
                i as f64 * 10.0 + 5.0,
                Some("http://127.0.0.1:3000/app".to_string()),
                Some("http://127.0.0.1:3000/app".to_string()),
                None,
                None,
            ));
            assert!(
                handle.used_bytes() <= cap,
                "used_bytes {} exceeded hard cap {} at iteration {}",
                handle.used_bytes(),
                cap,
                i
            );
        }

        let stats = handle.stats();
        assert!(stats.retained_bytes <= cap);
        assert!(stats.peak_bytes <= cap);
        assert!(stats.evicted_entries > 40, "expected FIFO eviction, got {stats:?}");
        assert!(stats.evicted_bytes > 0);
        assert!(stats.retained_entries >= 3);

        // Newest step must be retained; earliest steps must have been evicted.
        let dump = handle.debug_retained_text_dump();
        assert!(dump.contains("btn-79"), "newest step missing: {dump}");
        assert!(!dump.contains("\"btn-0\""), "oldest step should be evicted: {dump}");

        // Oversized keyframe (>50% of cap) is rejected without wiping retained action history.
        let huge_webp = vec![0x52u8; cap];
        handle.record_keyframe(&huge_webp, 1280, 800, None);
        assert!(handle.used_bytes() <= cap);
        assert!(handle.debug_retained_text_dump().contains("btn-79"));
    }

    #[test]
    fn frozen_and_cold_hibernation_immediately_evict_ring_memory_to_zero() {
        let handle = FlightRecorderHandle::new_inactive("sess-hibernate");
        assert!(!handle.is_active());
        assert_eq!(handle.used_bytes(), 0);
        assert_eq!(handle.allocated_capacity_bytes(), 0);

        // Events while COLD/inactive are ignored with zero allocation.
        handle.record_frame_navigated("http://127.0.0.1:8080/ignored");
        assert_eq!(handle.used_bytes(), 0);
        assert_eq!(handle.allocated_capacity_bytes(), 0);

        // Transition to HOT.
        handle.activate("sess-hibernate", EngineKind::Chromium, &ViewportConfig::default());
        assert!(handle.is_active());
        for i in 0..25 {
            handle.record_telemetry(&TelemetryEventKind::ConsoleError {
                message: format!("console boom {i}"),
                frame_origin: None,
                args: Vec::new(),
                location: None,
            });
        }
        handle.record_keyframe(b"RIFF\x10\x00\x00\x00WEBPVP8 ", 1280, 800, None);
        assert!(handle.used_bytes() > 0);
        assert!(handle.allocated_capacity_bytes() > 0);

        // Transition HOT -> FROZEN / COLD / ReleaseTestContext: immediate zeroing of heap capacity.
        handle.evict_on_hibernation();
        assert!(!handle.is_active());
        assert_eq!(handle.used_bytes(), 0);
        assert_eq!(handle.allocated_capacity_bytes(), 0);

        // Simulate 1,000 sequential test lease + release cycles: zero leaked memory.
        for cycle in 0..1_000u32 {
            handle.activate(&format!("test-{cycle}"), EngineKind::Chromium, &ViewportConfig::default());
            handle.record_frame_navigated("http://127.0.0.1:4000/test");
            handle.evict_on_hibernation();
        }
        assert_eq!(handle.used_bytes(), 0);
        assert_eq!(handle.allocated_capacity_bytes(), 0);
    }

    #[test]
    fn redacts_secrets_before_ring_storage_and_in_exported_bundle_with_0600_mode() {
        let (root, paths) = temp_runtime("redact");
        let handle = FlightRecorderHandle::new_inactive("test-redact-0");
        handle.activate("test-redact-0", EngineKind::Chromium, &ViewportConfig::default());

        let raw_jwt = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIiwibmFtZSI6IkpvaG4ifQ.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c";
        let raw_stripe = format!("{}{}", "sk_live_", "51NsecretStripeKey99887766");
        let raw_bearer = "super-secret-bearer-token-9911";
        let raw_cookie = "session_id=cookie-secret-val-4422; HttpOnly";
        let raw_set_cookie = "sid=set-cookie-secret-7788; Path=/; Secure";
        let raw_url_tok = "url-query-token-5566";
        let raw_pw = "hunter2-ultra-secret-pw";
        let raw_auth_file = "trials/acme/.auth/admin-prod.json";

        // 1. Navigation with user:pass@host and ?token=...
        let open_cmd = Command::Open(playright_protocol::OpenOpts {
            url: format!("https://admin:{raw_pw}@app.example.test/login?token={raw_url_tok}&ok=1"),
            engine: None,
            as_profile: None,
            viewport: None,
            snap: false,
            strict_settle: false,
            timeout_ms: None,
            wait_until: None,
        });
        let draft = classify_command_for_flight(&open_cmd).unwrap();
        handle.record_action(draft.into_record(
            1.0,
            12.0,
            Some("about:blank".to_string()),
            Some(format!("https://app.example.test/login?token={raw_url_tok}#access_token={raw_bearer}")),
            None,
            None,
        ));

        // 2. Password fill + .auth upload
        let fill_cmd = Command::Fill(playright_protocol::FillOpts {
            target: "input[name=\"password\"]".to_string(),
            value: raw_pw.to_string(),
            clear: true,
            snap: false,
            strict_settle: false,
            timeout_ms: None,
        });
        handle.record_action(
            classify_command_for_flight(&fill_cmd)
                .unwrap()
                .into_record(13.0, 20.0, None, None, None, None),
        );

        let upload_cmd = Command::Upload(playright_protocol::UploadOpts {
            target: "#file".to_string(),
            files: vec![raw_auth_file.to_string()],
            snap: false,
            timeout_ms: None,
        });
        handle.record_action(
            classify_command_for_flight(&upload_cmd)
                .unwrap()
                .into_record(21.0, 25.0, None, None, None, None),
        );

        // 3. Network RequestStarted + HttpFailure carrying Authorization, Cookie, Set-Cookie, post_data
        let mut req_headers = BTreeMap::new();
        req_headers.insert("Authorization".to_string(), format!("Bearer {raw_bearer}"));
        req_headers.insert("Cookie".to_string(), raw_cookie.to_string());
        req_headers.insert("X-API-Key".to_string(), raw_stripe.to_string());
        req_headers.insert("Accept".to_string(), "application/json".to_string());

        let mut res_headers = BTreeMap::new();
        res_headers.insert("Set-Cookie".to_string(), raw_set_cookie.to_string());
        res_headers.insert("Content-Type".to_string(), "application/json".to_string());

        handle.record_telemetry(&TelemetryEventKind::RequestStarted {
            method: "POST".to_string(),
            url: format!("https://app.example.test/api/auth?api_key={raw_stripe}"),
            request_id: Some("r-42".to_string()),
            resource_type: Some("fetch".to_string()),
            detail: NetworkDetail {
                request_headers: req_headers,
                response_headers: BTreeMap::new(),
                status_text: None,
                post_data: Some(format!("user=alice&password={raw_pw}")),
                frame_origin: None,
            },
        });
        handle.record_telemetry(&TelemetryEventKind::HttpFailure {
            method: "POST".to_string(),
            url: format!("https://app.example.test/api/auth?api_key={raw_stripe}"),
            status: 401,
            body_preview: Some(format!("{{\"jwt\":\"{raw_jwt}\"}}")),
            request_id: Some("r-42".to_string()),
            detail: NetworkDetail {
                request_headers: BTreeMap::new(),
                response_headers: res_headers,
                status_text: Some("Unauthorized".to_string()),
                post_data: None,
                frame_origin: None,
            },
        });

        // 4. Console log + DOM snapshot leaking JWT, Stripe key, HTML password value, and .auth path
        handle.record_telemetry(&TelemetryEventKind::ConsoleError {
            message: format!("Auth failed for Bearer {raw_bearer} jwt={raw_jwt} file={raw_auth_file}"),
            frame_origin: None,
            args: Vec::new(),
            location: None,
        });
        handle.record_snapshot(
            &format!("https://app.example.test/login?token={raw_url_tok}"),
            Some(&format!(
                "<form><input type=\"password\" name=\"pw\" value=\"{raw_pw}\"><p>{raw_stripe}</p></form>"
            )),
            Some(&format!("- textbox \"Password\": \"{raw_pw}\"")),
        );

        // 5. Failing assertion + WebP keyframe
        let err_info = FlightErrorInfo {
            code: "ASSERTION_FAILED".to_string(),
            name: "AssertionFailed".to_string(),
            message: format!("Expected dashboard with token={raw_url_tok}, got 401"),
            expected: Some("Welcome".to_string()),
            actual: Some(format!("Error: Bearer {raw_bearer}")),
            near_matches: Vec::new(),
        };
        let assert_cmd = Command::AssertLocator {
            locator: LocatorChain::default(),
            assertion: LocatorAssertionKind::ToBeVisible,
            negate: false,
            timeout_ms: 500,
        };
        handle.record_action(classify_command_for_flight(&assert_cmd).unwrap().into_record(
            26.0,
            530.0,
            None,
            None,
            None,
            Some(err_info),
        ));
        handle.record_keyframe(b"RIFF\x14\x00\x00\x00WEBPVP8 \x08\x00\x00\x00\x00\x00\x00\x00", 1280, 800, None);

        let forbidden = [
            raw_jwt,
            raw_stripe.as_str(),
            raw_bearer,
            "cookie-secret-val-4422",
            "set-cookie-secret-7788",
            raw_url_tok,
            raw_pw,
            "admin-prod.json",
        ];

        // CRITICAL ADR-006 ASSERTION: secrets must already be absent in ring-buffer RAM *before* export!
        let in_ram_dump = handle.debug_retained_text_dump();
        for secret in forbidden {
            assert!(
                !in_ram_dump.contains(secret),
                "secret '{secret}' was stored unredacted in ring buffer RAM:\n{in_ram_dump}"
            );
        }

        // Materialize Attempt-0 bundle (`trace.zip` + `failure-capsule.json`)
        let out_dir = root.join("test-results").join("attempt0-login-fail");
        let exported = materialize_flight_record(
            &paths,
            &handle,
            &format!("https://app.example.test/login?token={raw_url_tok}"),
            "Login Page",
            None,
            &ExportFlightRecordOpts {
                output_dir: Some(out_dir.to_string_lossy().to_string()),
                title: Some("login Attempt-0 failure".to_string()),
                attempt: 0,
                ..Default::default()
            },
            "trace.zip",
        )
        .unwrap();

        let trace_file = PathBuf::from(&exported.trace_path);
        let capsule_file = PathBuf::from(&exported.capsule_path);
        assert!(trace_file.is_file());
        assert!(capsule_file.is_file());

        // Verify Unix 0600 file permissions and 0700 directory permissions (ADR-006)
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = fs::symlink_metadata(&out_dir).unwrap().permissions().mode() & 0o777;
            let trace_mode = fs::symlink_metadata(&trace_file).unwrap().permissions().mode() & 0o777;
            let cap_mode = fs::symlink_metadata(&capsule_file).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700, "expected 0700 dir mode, got {dir_mode:o}");
            assert_eq!(trace_mode, 0o600, "expected 0600 trace.zip mode, got {trace_mode:o}");
            assert_eq!(cap_mode, 0o600, "expected 0600 capsule mode, got {cap_mode:o}");
        }

        // Verify `retention-v1` registration & zero GC errors
        let mut cfg = PlayRightConfig::default();
        let preview = retention::collect(&paths, &cfg, true).unwrap();
        assert_eq!(preview.errors, 0, "unexpected retention errors: {preview:?}");
        assert_eq!(
            preview.kinds[&Kind::Results].files,
            2,
            "both trace.zip and failure-capsule.json must be tracked in retention-v1"
        );

        // Verify ZIP archive integrity, `show-trace` NDJSON structure, and zero leaked secrets
        let zip_raw = fs::read(&trace_file).unwrap();
        let zip_entries = read_store_zip_archive(&zip_raw).unwrap();
        let trace_ndjson = String::from_utf8(zip_entries["trace.trace"].clone()).unwrap();
        let network_ndjson = String::from_utf8(zip_entries["trace.network"].clone()).unwrap();
        let capsule_json = fs::read_to_string(&capsule_file).unwrap();

        assert!(trace_ndjson.contains("\"type\":\"context-options\""));
        assert!(trace_ndjson.contains("\"type\":\"before\""));
        assert!(trace_ndjson.contains("\"type\":\"after\""));
        assert!(trace_ndjson.contains("\"type\":\"console\""));
        assert!(trace_ndjson.contains("\"type\":\"frame-snapshot\""));
        assert!(trace_ndjson.contains("\"type\":\"screencast-frame\""));
        assert!(network_ndjson.contains("\"type\":\"resource-snapshot\""));
        assert!(zip_entries.keys().any(|k| k.starts_with("resources/") && k.ends_with(".webp")));

        let combined_disk = format!("{trace_ndjson}\n{network_ndjson}\n{capsule_json}");
        for secret in forbidden {
            assert!(
                !combined_disk.contains(secret),
                "secret '{secret}' leaked into exported trace/capsule:\n{combined_disk}"
            );
        }

        // Verify `retention::collect` cleanly reclaims both artifacts when expired
        cfg.retention.entry(Kind::Results).or_default().max_age_days = Some(0);
        let collected = retention::collect(&paths, &cfg, false).unwrap();
        assert_eq!(collected.errors, 0);
        assert_eq!(collected.kinds[&Kind::Results].removed, 2);
        assert!(!trace_file.exists());
        assert!(!capsule_file.exists());

        let _ = fs::remove_dir_all(&root);
    }
}
