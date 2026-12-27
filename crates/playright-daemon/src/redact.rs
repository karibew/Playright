//! Canonical ADR-006 secret redaction engine shared across `playright-daemon` and `playright-cli`.
//!
//! All flight-recorder ring buffers, trace-viewer AI prompts, MCP failure capsules, CI summaries,
//! diff reports, watch logs, LLM error messages, and CLI human-formatted output route through this
//! module. Every pattern here is the strict union of all repository redactors so no surface can
//! weaken ADR-006 guarantees.

use playright_protocol::is_sensitive_query_key;
use serde_json::Value;

use crate::recorder::value_looks_secret;

pub const SENSITIVE_FIELD_NAMES: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "cookie",
    "cookies",
    "set-cookie",
    "x-api-key",
    "x-auth-token",
    "x-access-token",
    "x-csrf-token",
    "x-xsrf-token",
    "x-session-token",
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
    "bearer",
];

pub const VENDOR_SECRET_PREFIXES: &[&str] = &[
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
    if lower.starts_with("sec-fetch-")
        || lower.starts_with("sec-ch-")
        || lower == "sec-websocket-version"
    {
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

pub fn is_sensitive_target_descriptor(desc: &str) -> bool {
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

/// Offset just past the next scheme separator that opens an authority: `://` for any scheme, and
/// for http(s), ws(s) and ftp the colon plus any run of `/` and `\`, matching how browsers parse
/// `https:/u:p@host`, `https:u:p@host`, and `https:\\u:p@host`.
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
            return Some(colon + 1 + slashes);
        }
        if after.starts_with("//") && !scheme.is_empty() {
            return Some(colon + 3);
        }
    }
    None
}

fn percent_decode_key_lower(raw_key: &str) -> String {
    let bytes = raw_key.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_ascii_lowercase()
}

fn is_sensitive_query_key_substring(raw_key: &str) -> bool {
    let lower = percent_decode_key_lower(raw_key);
    const SUBSTRINGS: &[&str] = &[
        "token",
        "secret",
        "password",
        "passwd",
        "pwd",
        "api_key",
        "apikey",
        "api-key",
        "private_key",
        "auth",
        "jwt",
        "bearer",
        "session",
        "sig",
        "signature",
        "code",
    ];
    SUBSTRINGS.iter().any(|needle| lower.contains(needle))
}

/// Redacts URL userinfo (`scheme://user:pass@host`) and sensitive query/fragment/matrix parameter
/// values using `placeholder`. When `include_field_names` is true, also treats keys matching
/// [`is_sensitive_field_name`] or substring secret-key patterns (percent-decoded) as sensitive.
pub fn redact_url_secrets_with_placeholder(
    text: &str,
    placeholder: &str,
    include_field_names: bool,
) -> String {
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
                without_userinfo.push_str(placeholder);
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
        let is_sensitive = !key.is_empty()
            && after_key.starts_with('=')
            && (is_sensitive_query_key(key)
                || (include_field_names
                    && (is_sensitive_field_name(key) || is_sensitive_query_key_substring(key))));
        if is_sensitive {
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
                out.push_str(placeholder);
            }
            rest = &value[value_len..];
        } else {
            rest = tail;
        }
    }
    out.push_str(rest);
    out
}

/// Replaces secret-bearing URL userinfo and query/fragment values with `[REDACTED]`.
pub fn redact_url_secrets(text: &str) -> String {
    redact_url_secrets_with_placeholder(text, "[REDACTED]", false)
}

/// Redacts `.auth` directory/file path tokens (ADR-006).
pub fn redact_auth_vault_paths(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    if !lower.contains(".auth") {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace()
            || matches!(
                bytes[i],
                b'"' | b'\'' | b'`' | b'(' | b')' | b'[' | b']' | b'<' | b'>' | b',' | b';' | b'='
            )
        {
            out.push(bytes[i] as char);
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && !matches!(
                bytes[i],
                b'"' | b'\'' | b'`' | b'(' | b')' | b'[' | b']' | b'<' | b'>' | b',' | b';' | b'='
            )
        {
            i += 1;
        }
        if i == start {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        let token = &input[start..i];
        let tok_lower = token.to_ascii_lowercase();
        let has_auth_seg = tok_lower.starts_with(".auth/")
            || tok_lower.starts_with(".auth\\")
            || tok_lower == ".auth"
            || tok_lower.contains("/.auth/")
            || tok_lower.contains("\\.auth\\")
            || tok_lower.ends_with("/.auth")
            || tok_lower.ends_with("\\.auth");
        if has_auth_seg {
            out.push_str("[REDACTED_AUTH_PATH]");
        } else {
            out.push_str(token);
        }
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

/// Returns true if `text` contains a three-part `eyJ...eyJ...` JWT token.
pub fn contains_jwt(text: &str) -> bool {
    let bytes = text.as_bytes();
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
                            return true;
                        }
                    }
                }
            }
        }
        i += 1;
    }
    false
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
        let boundary_ok =
            i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || matches!(bytes[i - 1], b'_' | b'-'));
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
            // Generic `sk-<16+ token chars>` OpenAI/vendor keys.
            if bytes[i..].starts_with(b"sk-") {
                let mut j = i + 3;
                while j < bytes.len()
                    && (bytes[j].is_ascii_alphanumeric() || matches!(bytes[j], b'_' | b'-'))
                {
                    j += 1;
                }
                if j - (i + 3) >= 16 {
                    out.push_str("[REDACTED_KEY]");
                    i = j;
                    continue;
                }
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

/// Redacts inline multi-segment `Cookie: ...`, `Set-Cookie: ...`, `Authorization: ...`,
/// `Proxy-Authorization: ...`, and `X-API-Key: ...` headers even when embedded mid-line inside
/// quotes.
pub fn redact_inline_cookie_and_auth_headers(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for (idx, line) in input.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(&redact_inline_headers_on_line(line));
    }
    out
}

fn redact_inline_headers_on_line(line: &str) -> String {
    const HEADERS: &[&str] = &[
        "proxy-authorization",
        "authorization",
        "set-cookie",
        "x-api-key",
        "cookie",
    ];
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let boundary_ok = i == 0
            || !(bytes[i - 1].is_ascii_alphanumeric() || matches!(bytes[i - 1], b'-' | b'_'));
        let mut matched_hdr: Option<usize> = None;
        if boundary_ok {
            for &hdr in HEADERS {
                if bytes[i..].len() > hdr.len()
                    && bytes[i..i + hdr.len()].eq_ignore_ascii_case(hdr.as_bytes())
                    && bytes[i + hdr.len()] == b':'
                {
                    matched_hdr = Some(hdr.len());
                    break;
                }
            }
        }
        if let Some(hlen) = matched_hdr {
            let after_colon = i + hlen + 1;
            out.push_str(&line[i..after_colon]);
            out.push_str(" [REDACTED]");
            let mut j = after_colon;
            while j < bytes.len() && !matches!(bytes[j], b'\r' | b'\n' | b'"' | b'\'' | b'}' | b']')
            {
                j += 1;
            }
            i = j;
            continue;
        }
        let ch = line[i..].chars().next().unwrap();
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

/// Canonical ADR-006 secret redactor (strictest union across all daemon & CLI surfaces).
///
/// Scrubs HTML password inputs, PEM private keys, `.auth` vault paths, URL userinfo/query tokens,
/// JWTs, Bearer/Basic auth schemes, vendor API keys (`sk-*`, Stripe, GitHub, Slack, Google, AWS),
/// inline `Cookie`/`Set-Cookie`/`Authorization`/`X-API-Key` headers, and sensitive key-value pairs.
pub fn redact_secrets(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let s0 = redact_html_sensitive_inputs(text);
    let s1 = redact_pem_blocks(&s0);
    let s2 = redact_auth_vault_paths(&s1);
    let s3 = redact_url_secrets_with_placeholder(&s2, "[REDACTED]", true);
    let s4 = redact_jwts(&s3);
    let s5 = redact_auth_schemes(&s4);
    let s6 = redact_vendor_keys(&s5);
    let s7 = redact_inline_cookie_and_auth_headers(&s6);
    redact_sensitive_headers_and_pairs(&s7)
}

/// Recursively redacts a JSON value. When `max_array` / `max_keys` are `Some`, truncates large
/// collections (used for bounded flight-recorder ring storage).
pub fn redact_json_value(
    val: &Value,
    force_secret_value: bool,
    max_array: Option<usize>,
    max_keys: Option<usize>,
    check_entropy_secrets: bool,
) -> Value {
    match val {
        Value::String(s) => {
            if force_secret_value || (check_entropy_secrets && value_looks_secret(s)) {
                Value::String("[REDACTED]".to_string())
            } else {
                Value::String(redact_secrets(s))
            }
        }
        Value::Array(arr) => {
            let limit = max_array.unwrap_or(arr.len());
            Value::Array(
                arr.iter()
                    .take(limit)
                    .map(|item| {
                        redact_json_value(
                            item,
                            force_secret_value,
                            max_array,
                            max_keys,
                            check_entropy_secrets,
                        )
                    })
                    .collect(),
            )
        }
        Value::Object(map) => {
            let target_is_secret = force_secret_value
                || ["selector", "locator", "target"]
                    .iter()
                    .filter_map(|k| map.get(*k).and_then(Value::as_str))
                    .any(is_sensitive_target_descriptor);
            let limit = max_keys.unwrap_or(map.len());
            let mut out = serde_json::Map::with_capacity(map.len().min(limit));
            for (k, v) in map.iter().take(limit) {
                let key_sensitive = is_sensitive_field_name(k)
                    || (target_is_secret && matches!(k.as_str(), "value" | "text"));
                if key_sensitive {
                    out.insert(k.clone(), Value::String("[REDACTED]".to_string()));
                } else {
                    out.insert(
                        k.clone(),
                        redact_json_value(v, false, max_array, max_keys, check_entropy_secrets),
                    );
                }
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_auth_vault_paths_handles_equals_boundaries() {
        assert_eq!(
            redact_auth_vault_paths("storageState=.auth/admin.json"),
            "storageState=[REDACTED_AUTH_PATH]"
        );
        assert_eq!(
            redact_auth_vault_paths("--storage-state=.auth/prod.json --headed"),
            "--storage-state=[REDACTED_AUTH_PATH] --headed"
        );
        assert_eq!(
            redact_auth_vault_paths("AUTH_FILE=.auth/cookies.json"),
            "AUTH_FILE=[REDACTED_AUTH_PATH]"
        );
        assert_eq!(
            redact_auth_vault_paths("AUTH_FILE=/home/alice/.auth/cookies.json"),
            "AUTH_FILE=[REDACTED_AUTH_PATH]"
        );
    }

    #[test]
    fn redact_url_secrets_substring_keys_cover_explore_patterns() {
        let url = "https://app.test/cb?url_sig=S1&x_amz_sig=S2&user_pwd=P1&token_v2=T1&bearer_val=B1&url_%73ig=S3&page=2";
        let redacted = redact_url_secrets_with_placeholder(url, "<redacted>", true);
        assert_eq!(
            redacted,
            "https://app.test/cb?url_sig=<redacted>&x_amz_sig=<redacted>&user_pwd=<redacted>&token_v2=<redacted>&bearer_val=<redacted>&url_%73ig=<redacted>&page=2"
        );
        for leak in ["S1", "S2", "P1", "T1", "B1", "S3"] {
            assert!(!redacted.contains(leak), "leaked {leak} in {redacted}");
        }
    }
}
