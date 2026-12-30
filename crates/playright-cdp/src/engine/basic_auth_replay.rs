use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use playright_protocol::ProxySpec;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::transport::CdpConnection;

use super::state::{basic_auth_header, maybe_insert_bctx};

const MAX_REPLAY_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_REPLAY_HEADER_BYTES: usize = 64 * 1024;
const REPLAY_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) struct ReplayRequest {
    pub(super) url: String,
    pub(super) method: String,
    pub(super) headers: BTreeMap<String, String>,
    pub(super) post_data: Option<Vec<u8>>,
    pub(super) authorization_header: String,
    pub(super) proxy: Option<Arc<ProxySpec>>,
    pub(super) browser_context_id: String,
    pub(super) is_default_context: bool,
    pub(super) site_origin: Option<String>,
    pub(super) is_navigation: bool,
}

impl std::fmt::Debug for ReplayRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReplayRequest")
            .field("url", &self.url)
            .field("method", &self.method)
            .field("authorization_header", &"[REDACTED]")
            .field("proxy", &self.proxy)
            .field("browser_context_id", &self.browser_context_id)
            .field("is_default_context", &self.is_default_context)
            .field("is_navigation", &self.is_navigation)
            .finish()
    }
}

pub(super) struct ReplayResponse {
    pub(super) status: u16,
    pub(super) headers: Vec<(String, String)>,
    pub(super) body: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
struct ParsedHttpUrl {
    host: String,
    port: u16,
    host_header: String,
    path_and_query: String,
    full_url: String,
}

/// Returns true iff we can execute a zero-`HttpAuthCache` HTTP Basic auth replay for `url`
/// (plain `http://` target, direct or through an HTTP proxy). HTTPS targets and SOCKS5 proxies
/// fall back to Chromium's native `Fetch.continueWithAuth(ProvideCredentials)` (noting that
/// `https://` Basic auth credentials remain cached in Chromium's `net::HttpAuthCache` for that
/// context's lifetime).
pub(super) fn can_replay_http_basic(url: &str, proxy: Option<&ProxySpec>) -> bool {
    let Some(rest) = strip_http_scheme(url) else {
        return false;
    };
    if rest.is_empty() {
        return false;
    }
    if let Some(p) = proxy {
        if let Some((scheme, _)) = p.server.split_once("://") {
            if !scheme.eq_ignore_ascii_case("http") {
                return false;
            }
        }
    }
    true
}

fn strip_http_scheme(url: &str) -> Option<&str> {
    if url.len() >= 7 && url[..7].eq_ignore_ascii_case("http://") {
        Some(&url[7..])
    } else {
        None
    }
}

fn parse_http_url(raw: &str) -> Option<ParsedHttpUrl> {
    if raw.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return None;
    }
    let without_frag = raw.split('#').next().unwrap_or(raw);
    let rest = strip_http_scheme(without_frag)?;
    let (authority, path_and_query) = match rest.find(['/', '?']) {
        Some(idx) => {
            let tail = &rest[idx..];
            if tail.starts_with('?') {
                (&rest[..idx], format!("/{tail}"))
            } else {
                (&rest[..idx], tail.to_string())
            }
        }
        None => (rest, "/".to_string()),
    };
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let (host, port) = parse_host_port(authority, 80)?;
    let host_header = if port == 80 {
        host.clone()
    } else {
        format!("{host}:{port}")
    };
    let full_url = format!("http://{host_header}{path_and_query}");
    Some(ParsedHttpUrl {
        host,
        port,
        host_header,
        path_and_query,
        full_url,
    })
}

fn parse_host_port(authority: &str, default_port: u16) -> Option<(String, u16)> {
    if authority.is_empty() {
        return None;
    }
    if authority.starts_with('[') {
        let close = authority.find(']')?;
        let host = authority[..=close].to_string();
        let rest = &authority[close + 1..];
        let port = if rest.is_empty() {
            default_port
        } else {
            rest.strip_prefix(':')?.parse::<u16>().ok()?
        };
        return (port > 0).then_some((host, port));
    }
    if let Some((h, p)) = authority.rsplit_once(':') {
        if h.is_empty() || h.contains(':') {
            return None;
        }
        let port = p.parse::<u16>().ok()?;
        return (port > 0).then_some((h.to_string(), port));
    }
    Some((authority.to_string(), default_port))
}

fn is_loopback_host(host: &str) -> bool {
    let bare = host.trim_matches(|c| c == '[' || c == ']').to_ascii_lowercase();
    if bare == "localhost" || bare == "::1" || bare.ends_with(".localhost") {
        return true;
    }
    if let Ok(ip) = bare.parse::<std::net::Ipv4Addr>() {
        return ip.is_loopback();
    }
    false
}

fn extract_bypass_rule_host(rule: &str) -> String {
    let without_scheme = rule.split("://").last().unwrap_or(rule).trim();
    if let Some(rest) = without_scheme.strip_prefix('[') {
        if let Some((host, _)) = rest.split_once(']') {
            return host.to_ascii_lowercase();
        }
    }
    if without_scheme.matches(':').count() == 1 {
        if let Some((host, _)) = without_scheme.split_once(':') {
            return host.to_ascii_lowercase();
        }
    }
    without_scheme.to_ascii_lowercase()
}

fn should_use_proxy(proxy: &ProxySpec, target_host: &str) -> bool {
    let target_lower = target_host
        .trim_matches(|c| c == '[' || c == ']')
        .to_ascii_lowercase();
    let mut disable_implicit_loopback_bypass = false;
    if let Some(ref bypass) = proxy.bypass {
        for raw_rule in bypass.split([',', ';']) {
            let rule = raw_rule.trim();
            if rule.is_empty() {
                continue;
            }
            if rule.eq_ignore_ascii_case("<-loopback>") {
                disable_implicit_loopback_bypass = true;
                continue;
            }
            if rule.eq_ignore_ascii_case("<local>") && !target_lower.contains('.') {
                return false;
            }
            let rule_host = extract_bypass_rule_host(rule);
            if rule_host == "*" || rule_host == target_lower {
                return false;
            }
            if let Some(suffix) = rule_host.strip_prefix("*.") {
                if target_lower == suffix || target_lower.ends_with(&format!(".{suffix}")) {
                    return false;
                }
            } else if let Some(suffix) = rule_host.strip_prefix('.') {
                if target_lower == suffix || target_lower.ends_with(&format!(".{suffix}")) {
                    return false;
                }
            }
        }
    }
    !is_loopback_host(&target_lower) || disable_implicit_loopback_bypass
}

fn parse_proxy_endpoint(proxy: &ProxySpec) -> Option<(String, u16)> {
    let authority = if let Some(rest) = strip_http_scheme(&proxy.server) {
        rest
    } else if !proxy.server.contains("://") {
        proxy.server.as_str()
    } else {
        return None;
    };
    parse_host_port(authority, 80)
}

fn cookie_domain_matches(cookie_domain: &str, req_host: &str) -> bool {
    let req = req_host
        .trim_matches(|c| c == '[' || c == ']')
        .to_ascii_lowercase();
    let raw = cookie_domain.trim().to_ascii_lowercase();
    if raw.is_empty() {
        return false;
    }
    if let Some(bare) = raw.strip_prefix('.') {
        req == bare || req.ends_with(&format!(".{bare}"))
    } else {
        req == raw
    }
}

fn cookie_path_matches(cookie_path: &str, req_path: &str) -> bool {
    let cp = if cookie_path.is_empty() { "/" } else { cookie_path };
    let rp = req_path.split('?').next().unwrap_or(req_path);
    if rp == cp {
        return true;
    }
    if rp.starts_with(cp) {
        return cp.ends_with('/') || rp.as_bytes().get(cp.len()) == Some(&b'/');
    }
    false
}

fn extract_scheme_and_host(url: &str) -> Option<(String, String)> {
    let (scheme, rest) = url.trim().split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() {
        return None;
    }
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(v6) = host_port.strip_prefix('[') {
        v6.split_once(']')?.0.to_ascii_lowercase()
    } else if host_port.matches(':').count() == 1 {
        host_port.split_once(':')?.0.to_ascii_lowercase()
    } else {
        host_port.to_ascii_lowercase()
    };
    if host.is_empty() {
        return None;
    }
    Some((scheme.to_ascii_lowercase(), host))
}

fn registrable_site(host: &str) -> String {
    let bare = host.trim_matches(|c| c == '[' || c == ']').to_ascii_lowercase();
    if bare.contains(':')
        || bare.parse::<std::net::Ipv4Addr>().is_ok()
        || bare == "localhost"
        || bare.ends_with(".localhost")
    {
        return bare;
    }
    let parts: Vec<&str> = bare.split('.').filter(|s| !s.is_empty()).collect();
    if parts.len() <= 2 {
        bare
    } else {
        format!("{}.{}", parts[parts.len() - 2], parts[parts.len() - 1])
    }
}

fn is_same_site_url(site_origin: &str, target_url: &str) -> bool {
    let (Some((s1, h1)), Some((s2, h2))) = (
        extract_scheme_and_host(site_origin),
        extract_scheme_and_host(target_url),
    ) else {
        return false;
    };
    s1 == s2 && registrable_site(&h1) == registrable_site(&h2)
}

fn cookie_samesite_allows(
    same_site: Option<&str>,
    req_method: &str,
    is_navigation: bool,
    is_same_site: bool,
) -> bool {
    if is_same_site {
        return true;
    }
    let is_safe_method = matches!(
        req_method.to_ascii_uppercase().as_str(),
        "GET" | "HEAD" | "OPTIONS" | "TRACE"
    );
    match same_site.map(str::trim) {
        Some(s) if s.eq_ignore_ascii_case("none") => true,
        Some(s) if s.eq_ignore_ascii_case("strict") => false,
        None | Some("") => is_navigation && is_safe_method,
        Some(s) if s.eq_ignore_ascii_case("lax") => is_navigation && is_safe_method,
        _ => false,
    }
}

async fn collect_cookie_header(
    conn: &Arc<CdpConnection>,
    browser_context_id: &str,
    is_default_context: bool,
    parsed: &ParsedHttpUrl,
    req_method: &str,
    site_origin: Option<&str>,
    is_navigation: bool,
) -> Option<String> {
    if !is_default_context && browser_context_id.is_empty() {
        return None;
    }
    let mut params = json!({});
    maybe_insert_bctx(&mut params, browser_context_id, is_default_context);
    let res = tokio::time::timeout(
        Duration::from_secs(2),
        conn.call(None, "Storage.getCookies", Some(params)),
    )
    .await
    .ok()?
    .ok()?;
    let cookies = res["cookies"].as_array()?;
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let allow_secure_http = is_loopback_host(&parsed.host);
    let is_same_site = match site_origin {
        Some(site) => is_same_site_url(site, &parsed.full_url),
        // Direct user/page.goto navigation from about:blank is same-site; unknown subresource fails closed.
        None => is_navigation,
    };
    let mut pairs = Vec::new();
    for c in cookies {
        let name = c["name"].as_str().unwrap_or_default();
        let value = c["value"].as_str().unwrap_or_default();
        if name.is_empty()
            || name.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
            || value.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
        {
            continue;
        }
        if c["secure"].as_bool().unwrap_or(false) && !allow_secure_http {
            continue;
        }
        if let Some(exp) = c["expires"].as_f64() {
            if exp > 0.0 && exp <= now_secs {
                continue;
            }
        }
        if !cookie_samesite_allows(
            c["sameSite"].as_str(),
            req_method,
            is_navigation,
            is_same_site,
        ) {
            continue;
        }
        let domain = c["domain"].as_str().unwrap_or_default();
        let path = c["path"].as_str().unwrap_or("/");
        if cookie_domain_matches(domain, &parsed.host)
            && cookie_path_matches(path, &parsed.path_and_query)
        {
            pairs.push(format!("{name}={value}"));
        }
    }
    (!pairs.is_empty()).then(|| pairs.join("; "))
}

fn is_valid_header_token(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|b| {
            b > 32
                && b < 127
                && !matches!(
                    b,
                    b':' | b'('
                        | b')'
                        | b'<'
                        | b'>'
                        | b'@'
                        | b','
                        | b';'
                        | b'\\'
                        | b'"'
                        | b'/'
                        | b'['
                        | b']'
                        | b'?'
                        | b'='
                        | b'{'
                        | b'}'
                )
        })
}

enum ChunkedState {
    ReadSize,
    ReadData(usize),
    ReadDataCrlf,
    ReadTrailers,
    Done,
}

struct ChunkedDecoder {
    state: ChunkedState,
    out: Vec<u8>,
    trailer_bytes: usize,
}

impl ChunkedDecoder {
    fn new() -> Self {
        Self {
            state: ChunkedState::ReadSize,
            out: Vec::new(),
            trailer_bytes: 0,
        }
    }

    /// Incrementally advances chunked decoding in O(consumed bytes).
    /// Returns `Ok(true)` once the terminating `0\r\n[trailers]\r\n` has been fully verified,
    /// `Ok(false)` when more bytes are needed, or `Err(())` on invalid framing or size limit breach.
    fn feed(&mut self, buf: &mut Vec<u8>) -> Result<bool, ()> {
        let mut cursor = 0usize;
        let res = loop {
            match self.state {
                ChunkedState::ReadSize => {
                    let rem = &buf[cursor..];
                    let Some(pos) = rem.windows(2).position(|w| w == b"\r\n") else {
                        if rem.len() > MAX_REPLAY_HEADER_BYTES {
                            break Err(());
                        }
                        break Ok(false);
                    };
                    let size_line = std::str::from_utf8(&rem[..pos]).map_err(|_| ())?;
                    let size_hex = size_line.split(';').next().ok_or(())?.trim();
                    if size_hex.is_empty() {
                        break Err(());
                    }
                    let size = usize::from_str_radix(size_hex, 16).map_err(|_| ())?;
                    cursor += pos + 2;
                    if size == 0 {
                        self.state = ChunkedState::ReadTrailers;
                    } else {
                        if self.out.len().saturating_add(size) > MAX_REPLAY_RESPONSE_BYTES {
                            break Err(());
                        }
                        self.state = ChunkedState::ReadData(size);
                    }
                }
                ChunkedState::ReadData(remaining) => {
                    let avail = buf.len() - cursor;
                    if avail == 0 {
                        break Ok(false);
                    }
                    let take = remaining.min(avail);
                    self.out.extend_from_slice(&buf[cursor..cursor + take]);
                    cursor += take;
                    if take == remaining {
                        self.state = ChunkedState::ReadDataCrlf;
                    } else {
                        self.state = ChunkedState::ReadData(remaining - take);
                        break Ok(false);
                    }
                }
                ChunkedState::ReadDataCrlf => {
                    let rem = &buf[cursor..];
                    if rem.len() < 2 {
                        break Ok(false);
                    }
                    if &rem[..2] != b"\r\n" {
                        break Err(());
                    }
                    cursor += 2;
                    self.state = ChunkedState::ReadSize;
                }
                ChunkedState::ReadTrailers => {
                    let rem = &buf[cursor..];
                    let Some(pos) = rem.windows(2).position(|w| w == b"\r\n") else {
                        if self.trailer_bytes.saturating_add(rem.len()) > MAX_REPLAY_HEADER_BYTES {
                            break Err(());
                        }
                        break Ok(false);
                    };
                    self.trailer_bytes = self.trailer_bytes.saturating_add(pos + 2);
                    if self.trailer_bytes > MAX_REPLAY_HEADER_BYTES {
                        break Err(());
                    }
                    cursor += pos + 2;
                    if pos == 0 {
                        self.state = ChunkedState::Done;
                        break Ok(true);
                    }
                }
                ChunkedState::Done => break Ok(true),
            }
        };
        if cursor > 0 {
            buf.drain(..cursor);
        }
        res
    }

    fn into_body(self) -> Vec<u8> {
        self.out
    }
}

#[cfg(test)]
fn decode_chunked_body(raw: &[u8]) -> Option<Vec<u8>> {
    let mut dec = ChunkedDecoder::new();
    let mut buf = raw.to_vec();
    match dec.feed(&mut buf) {
        Ok(true) => Some(dec.into_body()),
        _ => None,
    }
}

async fn read_http_response(
    stream: &mut TcpStream,
    is_head: bool,
) -> Option<ReplayResponse> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() >= MAX_REPLAY_HEADER_BYTES {
            return None;
        }
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
    };

    let head_str = std::str::from_utf8(&buf[..header_end]).ok()?;
    let mut lines = head_str.split("\r\n");
    let status_line = lines.next()?;
    let status: u16 = status_line.split_whitespace().nth(1)?.parse().ok()?;
    let mut headers: Vec<(String, String)> = Vec::new();
    let mut is_chunked = false;
    let mut content_length: Option<usize> = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let name = k.trim();
            let val = v.trim();
            if name.eq_ignore_ascii_case("transfer-encoding") {
                if val.to_ascii_lowercase().contains("chunked") {
                    is_chunked = true;
                } else {
                    return None;
                }
            }
            if name.eq_ignore_ascii_case("content-length") {
                let mut saw_value = false;
                for part in val.split(',') {
                    saw_value = true;
                    let len = part.trim().parse::<usize>().ok()?;
                    if let Some(prev) = content_length {
                        if prev != len {
                            return None;
                        }
                    } else {
                        content_length = Some(len);
                    }
                }
                if !saw_value {
                    return None;
                }
            }
            headers.push((name.to_string(), val.to_string()));
        }
    }

    if is_chunked && content_length.is_some() {
        return None;
    }

    let mut body_raw = buf[header_end + 4..].to_vec();
    let no_body = is_head || matches!(status, 100..=199 | 204 | 304);
    let body = if no_body {
        Vec::new()
    } else if is_chunked {
        let mut decoder = ChunkedDecoder::new();
        loop {
            match decoder.feed(&mut body_raw) {
                Ok(true) => break decoder.into_body(),
                Ok(false) => {}
                Err(()) => return None,
            }
            let n = stream.read(&mut tmp).await.ok()?;
            if n == 0 {
                return None;
            }
            body_raw.extend_from_slice(&tmp[..n]);
        }
    } else if let Some(expected_len) = content_length {
        if expected_len > MAX_REPLAY_RESPONSE_BYTES {
            return None;
        }
        while body_raw.len() < expected_len {
            let n = stream.read(&mut tmp).await.ok()?;
            if n == 0 {
                return None;
            }
            body_raw.extend_from_slice(&tmp[..n]);
        }
        body_raw.truncate(expected_len);
        body_raw
    } else {
        loop {
            if body_raw.len() >= MAX_REPLAY_RESPONSE_BYTES {
                return None;
            }
            let n = stream.read(&mut tmp).await.ok()?;
            if n == 0 {
                break;
            }
            body_raw.extend_from_slice(&tmp[..n]);
        }
        body_raw
    };

    let mut cleaned: Vec<(String, String)> = headers
        .into_iter()
        .filter(|(k, _)| {
            !k.eq_ignore_ascii_case("transfer-encoding")
                && !k.eq_ignore_ascii_case("connection")
                && !k.eq_ignore_ascii_case("keep-alive")
                && !k.eq_ignore_ascii_case("content-length")
        })
        .collect();
    if !no_body {
        cleaned.push(("Content-Length".to_string(), body.len().to_string()));
    }

    Some(ReplayResponse {
        status,
        headers: cleaned,
        body,
    })
}

pub(super) async fn execute_http_basic_replay(
    conn: &Arc<CdpConnection>,
    req: ReplayRequest,
) -> Option<ReplayResponse> {
    if req.method.is_empty()
        || !req
            .method
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return None;
    }
    let parsed = parse_http_url(&req.url)?;
    let use_proxy = req
        .proxy
        .as_deref()
        .filter(|p| should_use_proxy(p, &parsed.host));
    let (connect_host, connect_port, request_target, proxy_auth_header) =
        if let Some(p) = use_proxy {
            let (ph, pp) = parse_proxy_endpoint(p)?;
            let pauth = if p.username.is_some() || p.password.is_some() {
                Some(basic_auth_header(
                    p.username.as_deref().unwrap_or_default(),
                    p.password.as_deref().unwrap_or_default(),
                ))
            } else {
                None
            };
            (ph, pp, parsed.full_url.clone(), pauth)
        } else {
            (
                parsed.host.clone(),
                parsed.port,
                parsed.path_and_query.clone(),
                None,
            )
        };

    let has_cookie = req.headers.keys().any(|k| k.eq_ignore_ascii_case("cookie"));
    let cookie_header = if !has_cookie {
        collect_cookie_header(
            conn,
            &req.browser_context_id,
            req.is_default_context,
            &parsed,
            &req.method,
            req.site_origin.as_deref(),
            req.is_navigation,
        )
        .await
    } else {
        None
    };

    let mut wire = format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\nAuthorization: {}\r\nAccept-Encoding: identity\r\nConnection: close\r\n",
        req.method, request_target, parsed.host_header, req.authorization_header
    );
    if let Some(pauth) = proxy_auth_header {
        wire.push_str(&format!("Proxy-Authorization: {pauth}\r\n"));
    }
    if let Some(cookie) = cookie_header {
        wire.push_str(&format!("Cookie: {cookie}\r\n"));
    }
    for (k, v) in &req.headers {
        if !is_valid_header_token(k)
            || v.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
            || k.eq_ignore_ascii_case("host")
            || k.eq_ignore_ascii_case("authorization")
            || k.eq_ignore_ascii_case("proxy-authorization")
            || k.eq_ignore_ascii_case("connection")
            || k.eq_ignore_ascii_case("keep-alive")
            || k.eq_ignore_ascii_case("proxy-connection")
            || k.eq_ignore_ascii_case("transfer-encoding")
            || k.eq_ignore_ascii_case("content-length")
            || k.eq_ignore_ascii_case("accept-encoding")
            || k.eq_ignore_ascii_case("te")
            || k.eq_ignore_ascii_case("trailer")
            || k.eq_ignore_ascii_case("upgrade")
        {
            continue;
        }
        wire.push_str(&format!("{k}: {v}\r\n"));
    }
    let body_bytes = req.post_data.as_deref().unwrap_or(&[]);
    let needs_content_length = !body_bytes.is_empty()
        || matches!(
            req.method.to_ascii_uppercase().as_str(),
            "POST" | "PUT" | "PATCH"
        );
    if needs_content_length {
        wire.push_str(&format!("Content-Length: {}\r\n", body_bytes.len()));
    }
    wire.push_str("\r\n");

    let bare_connect_host = connect_host.trim_matches(|c| c == '[' || c == ']');
    let is_head = req.method.eq_ignore_ascii_case("HEAD");
    tokio::time::timeout(REPLAY_TIMEOUT, async {
        let mut stream = TcpStream::connect((bare_connect_host, connect_port))
            .await
            .ok()?;
        let _ = stream.set_nodelay(true);
        stream.write_all(wire.as_bytes()).await.ok()?;
        if !body_bytes.is_empty() {
            stream.write_all(body_bytes).await.ok()?;
        }
        stream.flush().await.ok()?;
        read_http_response(&mut stream, is_head).await
    })
    .await
    .ok()
    .flatten()
}

pub(super) fn response_to_fulfill_params(request_id: String, resp: ReplayResponse) -> Value {
    let headers: Vec<Value> = resp
        .headers
        .into_iter()
        .map(|(name, value)| json!({ "name": name, "value": value }))
        .collect();
    let body_b64 = base64::engine::general_purpose::STANDARD.encode(&resp.body);
    json!({
        "requestId": request_id,
        "responseCode": resp.status,
        "responseHeaders": headers,
        "body": body_b64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn parses_http_urls_and_checks_replay_eligibility() {
        let parsed = parse_http_url("http://origin.test:9000/auth/page?step=1#frag").unwrap();
        assert_eq!(parsed.host, "origin.test");
        assert_eq!(parsed.port, 9000);
        assert_eq!(parsed.host_header, "origin.test:9000");
        assert_eq!(parsed.path_and_query, "/auth/page?step=1");
        assert_eq!(parsed.full_url, "http://origin.test:9000/auth/page?step=1");

        // Spaces and control bytes must be rejected to preserve HTTP/1.1 request-line integrity.
        assert!(parse_http_url("http://origin.test/a b").is_none());
        assert!(parse_http_url("http://origin.test/a\tb").is_none());
        assert!(parse_http_url("http://origin.test/a\x7fb").is_none());
        assert!(parse_http_url("http://origin.test/a\x01b").is_none());

        assert!(can_replay_http_basic("http://127.0.0.1:8080/a", None));
        assert!(!can_replay_http_basic("https://example.com/a", None));
        let socks = ProxySpec {
            server: "socks5://127.0.0.1:1080".into(),
            bypass: None,
            username: None,
            password: None,
        };
        assert!(!can_replay_http_basic("http://example.com/a", Some(&socks)));
        let http_proxy = ProxySpec {
            server: "http://127.0.0.1:8888".into(),
            bypass: None,
            username: Some("u".into()),
            password: Some("p".into()),
        };
        assert!(can_replay_http_basic("http://origin.test:8080/a", Some(&http_proxy)));
    }

    #[test]
    fn proxy_bypass_ipv6_samesite_and_chunked_decoding() {
        let p = ProxySpec {
            server: "http://127.0.0.1:8888".into(),
            bypass: Some(".internal.test, skip.example; [::1]:8080; [2001:db8::1]".into()),
            username: None,
            password: None,
        };
        assert!(should_use_proxy(&p, "origin.test"));
        assert!(!should_use_proxy(&p, "127.0.0.1"));
        assert!(!should_use_proxy(&p, "api.internal.test"));
        assert!(!should_use_proxy(&p, "skip.example"));
        assert!(!should_use_proxy(&p, "[2001:db8::1]"));
        assert!(!should_use_proxy(&p, "2001:db8::1"));

        let p_loopback = ProxySpec {
            server: "http://127.0.0.1:8888".into(),
            bypass: Some("<-loopback>, [::1]".into()),
            username: None,
            password: None,
        };
        assert!(should_use_proxy(&p_loopback, "127.0.0.1"));
        assert!(!should_use_proxy(&p_loopback, "[::1]"));
        assert!(!should_use_proxy(&p_loopback, "::1"));

        assert!(cookie_domain_matches("127.0.0.1", "127.0.0.1"));
        assert!(cookie_domain_matches(".example.com", "a.example.com"));
        assert!(!cookie_domain_matches(".example.com", "badexample.com"));
        assert!(cookie_path_matches("/auth", "/auth/page?x=1"));
        assert!(!cookie_path_matches("/auth", "/authorize"));

        // SameSite enforcement
        assert!(is_same_site_url("http://a.example.com:8080", "http://b.example.com/api"));
        assert!(!is_same_site_url("http://evil.test", "http://victim.test/api"));
        assert!(cookie_samesite_allows(Some("Strict"), "POST", false, true));
        assert!(!cookie_samesite_allows(Some("Strict"), "GET", true, false));
        assert!(cookie_samesite_allows(Some("Lax"), "GET", true, false));
        assert!(!cookie_samesite_allows(Some("Lax"), "POST", true, false));
        assert!(!cookie_samesite_allows(Some("Lax"), "GET", false, false));
        assert!(cookie_samesite_allows(Some("None"), "POST", false, false));

        // Chunked decoding requires final terminating CRLF and supports trailers incrementally.
        let decoded = decode_chunked_body(b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n").unwrap();
        assert_eq!(decoded, b"hello world");
        let with_trailer =
            decode_chunked_body(b"2\r\nok\r\n0\r\nX-Trailer: 1\r\n\r\n").unwrap();
        assert_eq!(with_trailer, b"ok");
        assert!(
            decode_chunked_body(b"5\r\nhello\r\n0\r\n").is_none(),
            "missing terminating CRLF after 0-chunk must fail"
        );
    }

    #[tokio::test]
    async fn read_http_response_rejects_premature_eof_and_conflicting_content_length() {
        async fn run_raw(raw_resp: &'static [u8]) -> Option<ReplayResponse> {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let _ = sock.write_all(raw_resp).await;
                let _ = sock.shutdown().await;
            });
            let mut client = TcpStream::connect(addr).await.unwrap();
            let out = read_http_response(&mut client, false).await;
            let _ = srv.await;
            out
        }

        // Premature EOF on Content-Length must fail closed (None).
        assert!(run_raw(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nshort").await.is_none());

        // Conflicting duplicate Content-Length must fail closed (None).
        assert!(
            run_raw(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Length: 6\r\n\r\nhello")
                .await
                .is_none()
        );

        // Identical duplicate Content-Length is accepted if full body arrives.
        let ok = run_raw(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Length: 5\r\n\r\nhello")
            .await
            .expect("matching duplicate Content-Length");
        assert_eq!(ok.body, b"hello");

        // Premature EOF on chunked missing final CRLF must fail closed (None).
        assert!(
            run_raw(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nok\r\n0\r\n")
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn collect_cookie_header_supports_default_context_and_omits_bctx_id() {
        let (conn, mut cmd_rx, msg_tx) = CdpConnection::spawn_mock_for_test();
        let seen_params: Arc<std::sync::Mutex<Vec<Value>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_bg = Arc::clone(&seen_params);
        tokio::spawn(async move {
            while let Some(cmd) = cmd_rx.recv().await {
                let id = cmd["id"].as_u64().unwrap_or(0);
                seen_bg.lock().unwrap().push(cmd["params"].clone());
                let _ = msg_tx.send(json!({
                    "id": id,
                    "result": {
                        "cookies": [{
                            "name": "sid",
                            "value": "abc123",
                            "domain": "127.0.0.1",
                            "path": "/",
                            "secure": false
                        }]
                    }
                }));
            }
        });

        let parsed = parse_http_url("http://127.0.0.1:8080/protected").unwrap();

        // Default context with empty browser_context_id still fetches cookies without browserContextId.
        let hdr_empty = collect_cookie_header(&conn, "", true, &parsed, "GET", None, true).await;
        assert_eq!(hdr_empty.as_deref(), Some("sid=abc123"));

        // Default context with non-empty GUID still omits browserContextId.
        let hdr_guid =
            collect_cookie_header(&conn, "DEFAULT-GUID", true, &parsed, "GET", None, true).await;
        assert_eq!(hdr_guid.as_deref(), Some("sid=abc123"));

        // Non-default context with empty browser_context_id returns None without calling CDP.
        let hdr_none = collect_cookie_header(&conn, "", false, &parsed, "GET", None, true).await;
        assert!(hdr_none.is_none());

        // Non-default context with explicit id passes browserContextId.
        let hdr_scoped =
            collect_cookie_header(&conn, "bctx-42", false, &parsed, "GET", None, true).await;
        assert_eq!(hdr_scoped.as_deref(), Some("sid=abc123"));

        let calls = seen_params.lock().unwrap();
        assert_eq!(calls.len(), 3);
        assert!(calls[0].get("browserContextId").is_none());
        assert!(calls[1].get("browserContextId").is_none());
        assert_eq!(calls[2]["browserContextId"].as_str(), Some("bctx-42"));
    }
}
