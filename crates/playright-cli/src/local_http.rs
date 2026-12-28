//! Shared HTTP/1.1 local server helpers used by PlayRight's 5 built-in local web UIs
//! (`show-report`, `show-trace`, `ui`, `review`, and `watch`).

use std::collections::HashMap;
use std::fmt::Write as _;

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// Formats `http://host:port` (bracketing IPv6 addresses automatically).
pub(crate) fn format_host_url(host: &str, port: u16) -> String {
    let stripped = host.trim_start_matches('[').trim_end_matches(']');
    if stripped.contains(':') {
        format!("http://[{stripped}]:{port}")
    } else {
        format!("http://{stripped}:{port}")
    }
}

/// Returns a browser-navigable URL for a bound host/port (`0.0.0.0` / `::` -> `localhost`).
pub(crate) fn browser_open_url(host: &str, port: u16) -> String {
    let stripped = host.trim_start_matches('[').trim_end_matches(']');
    if stripped == "0.0.0.0" || stripped == "::" {
        format!("http://localhost:{port}")
    } else {
        format_host_url(host, port)
    }
}

/// Best-effort open of `url` in the OS default browser.
pub(crate) fn open_in_os_browser(url: &str) {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn();
    }
}

pub(crate) fn find_double_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

/// Percent-decodes a URL path segment (leaving `+` literal).
pub(crate) fn percent_decode(input: &str) -> String {
    percent_decode_inner(input, false)
}

/// Percent-decodes a URL query component (treating `+` as space).
pub(crate) fn percent_decode_query(input: &str) -> String {
    percent_decode_inner(input, true)
}

fn percent_decode_inner(input: &str, plus_as_space: bool) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if plus_as_space && bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            ) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) fn parse_query_params(raw_query: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for pair in raw_query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        out.insert(percent_decode_query(k), percent_decode_query(v));
    }
    out
}

pub(crate) enum ParsedRequestHead {
    Eof,
    BadRequest,
    Valid {
        method: String,
        target: String,
        headers: HashMap<String, String>,
    },
}

fn parse_headers<'a>(
    lines: impl Iterator<Item = &'a str>,
) -> Result<HashMap<String, String>, &'static str> {
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if key == "host" && headers.contains_key("host") {
                return Err("duplicate Host header");
            }
            if key == "content-length" && headers.contains_key("content-length") {
                return Err("duplicate Content-Length header");
            }
            headers.insert(key, val);
        }
    }
    Ok(headers)
}

/// Reads an HTTP/1.1 request line and headers (no body) bounded by `max_header_bytes`.
pub(crate) async fn read_http_request_head(
    stream: &mut TcpStream,
    max_header_bytes: usize,
) -> anyhow::Result<ParsedRequestHead> {
    let mut raw = Vec::with_capacity(1024);
    let mut tmp = [0u8; 2048];
    let header_end = loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Ok(if raw.is_empty() {
                ParsedRequestHead::Eof
            } else {
                ParsedRequestHead::BadRequest
            });
        }
        raw.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_double_crlf(&raw) {
            break pos;
        }
        if raw.len() > max_header_bytes {
            return Ok(ParsedRequestHead::BadRequest);
        }
    };
    let text = String::from_utf8_lossy(&raw[..header_end]);
    let mut lines = text.split("\r\n");
    let Some(first_line) = lines.next().filter(|l| !l.trim().is_empty()) else {
        return Ok(ParsedRequestHead::BadRequest);
    };
    let mut parts = first_line.split_whitespace();
    let (Some(method), Some(target), Some(version)) = (parts.next(), parts.next(), parts.next())
    else {
        return Ok(ParsedRequestHead::BadRequest);
    };
    if !version.starts_with("HTTP/") || parts.next().is_some() {
        return Ok(ParsedRequestHead::BadRequest);
    }
    let Ok(headers) = parse_headers(lines) else {
        return Ok(ParsedRequestHead::BadRequest);
    };
    Ok(ParsedRequestHead::Valid {
        method: method.to_string(),
        target: target.to_string(),
        headers,
    })
}

pub(crate) enum ReadReqOutcome {
    Eof,
    BadRequest(&'static str),
    PayloadTooLarge,
    Request {
        method: String,
        target: String,
        headers: HashMap<String, String>,
        body: Vec<u8>,
    },
}

/// Reads an HTTP/1.1 request (headers + optional `Content-Length` body) bounded by
/// `max_header_bytes` and `max_body_bytes`.
pub(crate) async fn read_http_request(
    stream: &mut TcpStream,
    max_header_bytes: usize,
    max_body_bytes: usize,
    require_full_body: bool,
) -> anyhow::Result<ReadReqOutcome> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = find_double_crlf(&buf) {
            break pos;
        }
        if buf.len() >= max_header_bytes {
            return Ok(ReadReqOutcome::BadRequest("headers too large"));
        }
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Ok(ReadReqOutcome::Eof);
        }
        buf.extend_from_slice(&tmp[..n]);
    };

    let head_str = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = head_str.split("\r\n");
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let Some(method) = parts.next().map(ToString::to_string) else {
        return Ok(ReadReqOutcome::BadRequest("missing HTTP method"));
    };
    let Some(target) = parts.next().map(ToString::to_string) else {
        return Ok(ReadReqOutcome::BadRequest("missing HTTP target"));
    };

    let headers = match parse_headers(lines) {
        Ok(h) => h,
        Err(msg) => return Ok(ReadReqOutcome::BadRequest(msg)),
    };

    let content_len: usize = match headers.get("content-length") {
        Some(raw) => match raw.parse::<usize>() {
            Ok(n) => n,
            Err(_) => return Ok(ReadReqOutcome::BadRequest("invalid content-length")),
        },
        None => 0,
    };
    if content_len > max_body_bytes {
        return Ok(ReadReqOutcome::PayloadTooLarge);
    }

    let mut body = buf[header_end + 4..].to_vec();
    if body.len() > content_len {
        body.truncate(content_len);
    }
    while body.len() < content_len {
        let remaining = content_len - body.len();
        let to_read = remaining.min(tmp.len());
        let n = stream.read(&mut tmp[..to_read]).await?;
        if n == 0 {
            if require_full_body {
                return Ok(ReadReqOutcome::BadRequest(
                    "unexpected EOF before Content-Length",
                ));
            }
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }

    Ok(ReadReqOutcome::Request {
        method,
        target,
        headers,
        body,
    })
}

/// Guards local HTTP servers against DNS-rebinding attacks by checking the `Host` header.
pub(crate) fn is_allowed_host_header(
    headers: &HashMap<String, String>,
    bound_host: &str,
    bound_port: u16,
) -> bool {
    let Some(raw_host) = headers.get("host") else {
        return true;
    };
    let host = raw_host.trim().to_ascii_lowercase();
    let stripped_bound = bound_host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    let bound_with_port = if stripped_bound.contains(':') {
        format!("[{stripped_bound}]:{bound_port}")
    } else {
        format!("{stripped_bound}:{bound_port}")
    };
    host == bound_with_port
        || host == stripped_bound
        || host == format!("127.0.0.1:{bound_port}")
        || host == "127.0.0.1"
        || host == format!("localhost:{bound_port}")
        || host == "localhost"
        || host == format!("[::1]:{bound_port}")
        || host == "[::1]"
}

/// Guards mutating local HTTP `POST` endpoints against cross-origin CSRF requests.
pub(crate) fn is_allowed_post_origin(
    headers: &HashMap<String, String>,
    bound_host: &str,
    bound_port: u16,
) -> bool {
    if let Some(sfs) = headers.get("sec-fetch-site") {
        let sfs_l = sfs.trim().to_ascii_lowercase();
        if sfs_l != "same-origin" && sfs_l != "none" {
            return false;
        }
    }
    if let Some(origin) = headers.get("origin") {
        let origin = origin.trim();
        let bound_origin = format_host_url(bound_host, bound_port);
        let allowed = origin == bound_origin
            || origin == format!("http://127.0.0.1:{bound_port}")
            || origin == format!("http://localhost:{bound_port}")
            || origin == format!("http://[::1]:{bound_port}");
        if !allowed {
            return false;
        }
    }
    true
}

/// Writes an HTTP/1.1 response with strict local UI security headers (`X-Frame-Options: DENY`).
pub(crate) async fn write_http_resp(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> anyhow::Result<()> {
    let mut hdr = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nReferrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        let _ = write!(&mut hdr, "{k}: {v}\r\n");
    }
    hdr.push_str("\r\n");
    stream.write_all(hdr.as_bytes()).await?;
    stream.write_all(body).await?;
    Ok(())
}

/// Writes a static-asset HTTP/1.1 response supporting `HEAD` requests and `Cache-Control: no-cache`.
pub(crate) async fn write_static_http_resp(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
    head_only: bool,
) -> anyhow::Result<()> {
    let mut hdr = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Referrer-Policy: no-referrer\r\n\
         Cache-Control: no-cache\r\n\
         Connection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        let _ = write!(&mut hdr, "{k}: {v}\r\n");
    }
    hdr.push_str("\r\n");
    stream.write_all(hdr.as_bytes()).await?;
    if !head_only {
        stream.write_all(body).await?;
    }
    Ok(())
}

pub(crate) async fn write_json_resp(
    stream: &mut TcpStream,
    status: &str,
    val: &Value,
) -> anyhow::Result<()> {
    let bytes = serde_json::to_vec(val)?;
    write_http_resp(
        stream,
        status,
        "application/json; charset=utf-8",
        &[("Cache-Control", "no-store")],
        &bytes,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn parse_headers_rejects_duplicate_host_and_content_length() {
        assert!(parse_headers(["Host: 127.0.0.1:8080", "HOST: evil.test"].into_iter()).is_err());
        assert!(parse_headers(["Content-Length: 5", "content-length: 10"].into_iter()).is_err());
        // HTTP/1.0 loopback without Host stays allowed.
        let ok = parse_headers(["User-Agent: test"].into_iter()).unwrap();
        assert!(is_allowed_host_header(&ok, "127.0.0.1", 8080));
        // Single Host + Content-Length stays allowed.
        let ok2 = parse_headers(["Host: 127.0.0.1:8080", "Content-Length: 4"].into_iter()).unwrap();
        assert_eq!(ok2.get("host").map(String::as_str), Some("127.0.0.1:8080"));
        assert_eq!(ok2.get("content-length").map(String::as_str), Some("4"));
    }

    async fn roundtrip_head(raw: &'static [u8]) -> ParsedRequestHead {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = tokio::spawn(async move {
            let mut s = TcpStream::connect(addr).await.unwrap();
            s.write_all(raw).await.unwrap();
            s.shutdown().await.unwrap();
        });
        let (mut server, _) = listener.accept().await.unwrap();
        let res = read_http_request_head(&mut server, 8192).await.unwrap();
        client.await.unwrap();
        res
    }

    async fn roundtrip_req(raw: &'static [u8]) -> ReadReqOutcome {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = tokio::spawn(async move {
            let mut s = TcpStream::connect(addr).await.unwrap();
            s.write_all(raw).await.unwrap();
            s.shutdown().await.unwrap();
        });
        let (mut server, _) = listener.accept().await.unwrap();
        let res = read_http_request(&mut server, 8192, 8192, true).await.unwrap();
        client.await.unwrap();
        res
    }

    #[tokio::test]
    async fn duplicate_host_and_content_length_return_bad_request() {
        assert!(matches!(
            roundtrip_head(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nHost: evil.test\r\n\r\n").await,
            ParsedRequestHead::BadRequest
        ));
        assert!(matches!(
            roundtrip_head(b"GET / HTTP/1.1\r\nContent-Length: 0\r\nContent-Length: 0\r\n\r\n")
                .await,
            ParsedRequestHead::BadRequest
        ));
        assert!(matches!(
            roundtrip_req(b"POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nHOST: evil.test\r\n\r\n").await,
            ReadReqOutcome::BadRequest(_)
        ));
        assert!(matches!(
            roundtrip_req(
                b"POST / HTTP/1.1\r\nContent-Length: 2\r\ncontent-length: 3\r\n\r\nhi"
            )
            .await,
            ReadReqOutcome::BadRequest(_)
        ));
        // HTTP/1.0 without Host remains valid.
        assert!(matches!(
            roundtrip_head(b"GET / HTTP/1.0\r\n\r\n").await,
            ParsedRequestHead::Valid { .. }
        ));
    }
}
