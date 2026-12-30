//! Zero-dependency pure-Rust RFC 6455 `ws://` WebSocket client over `tokio::net::TcpStream`
//! for attaching to external Chromium DevTools Protocol endpoints (`chromium.connectOverCDP`).

use std::collections::BTreeMap;
use std::io::Read;
use std::time::Duration;

use base64::Engine as _;
use playright_engine::EngineError;
use playright_protocol::ErrorCode;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;

/// Maximum single WebSocket message size (64 MiB), matching CDP large snapshot/trace payloads.
pub const MAX_WS_MESSAGE_BYTES: usize = 64 * 1024 * 1024;
const MAX_HANDSHAKE_HEADER_BYTES: usize = 64 * 1024;
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

pub(crate) const OPCODE_CONTINUATION: u8 = 0x0;
pub(crate) const OPCODE_TEXT: u8 = 0x1;
pub(crate) const OPCODE_BINARY: u8 = 0x2;
pub(crate) const OPCODE_CLOSE: u8 = 0x8;
pub(crate) const OPCODE_PING: u8 = 0x9;
pub(crate) const OPCODE_PONG: u8 = 0xA;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedWsUrl {
    /// Host formatted for `Host:` header and `TcpStream::connect` (IPv6 literals keep `[...]`).
    pub host: String,
    pub port: u16,
    /// Path and optional query string, always starting with `'/'`.
    pub path_and_query: String,
}

impl ParsedWsUrl {
    pub fn connect_addr(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    pub fn host_header(&self) -> String {
        if self.port == 80 {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

/// Validates RFC 9110 header token characters (`tchar`).
fn is_rfc9110_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

/// Validates custom WebSocket upgrade HTTP headers against CRLF/NUL/CTL injection and invalid
/// RFC 9110 field names. Never includes header values in error messages to prevent secret leaks.
pub fn validate_ws_headers(headers: &BTreeMap<String, String>) -> Result<(), String> {
    for (name, value) in headers {
        if name.is_empty() || !name.bytes().all(is_rfc9110_tchar) {
            return Err(
                "invalid CDP header name: must be a non-empty RFC 9110 token without whitespace, colons, or control characters"
                    .to_string(),
            );
        }
        if value
            .bytes()
            .any(|b| b != b'\t' && (b < 0x20 || b == 0x7f))
        {
            return Err(format!(
                "invalid CDP header value for '{name}': must not contain CR, LF, NUL, or control characters"
            ));
        }
    }
    Ok(())
}

/// Parses and strictly validates a `ws://` WebSocket endpoint URL.
pub fn parse_ws_url(raw: &str) -> Result<ParsedWsUrl, EngineError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 8192 {
        return Err(EngineError::coded(
            ErrorCode::InvalidRequest,
            "CDP WebSocket URL must be a non-empty string up to 8192 bytes",
            false,
        ));
    }
    if trimmed.bytes().any(|b| !b.is_ascii() || b <= 0x20 || b == 0x7f) {
        return Err(EngineError::coded(
            ErrorCode::InvalidRequest,
            "CDP WebSocket URL must contain only printable ASCII characters without whitespace or control characters",
            false,
        ));
    }
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Err(EngineError::coded(
            ErrorCode::InvalidRequest,
            "invalid CDP WebSocket URL: expected ws://host[:port]/path",
            false,
        ));
    };
    if !scheme.eq_ignore_ascii_case("ws") {
        return Err(EngineError::coded(
            ErrorCode::InvalidRequest,
            format!("unsupported CDP WebSocket scheme '{scheme}' (expected ws://)"),
            false,
        ));
    }
    if rest.contains('#') {
        return Err(EngineError::coded(
            ErrorCode::InvalidRequest,
            "CDP WebSocket URL must not contain a '#' fragment",
            false,
        ));
    }

    let (authority, path_and_query) = match rest.find(['/', '?']) {
        Some(idx) => {
            let auth = &rest[..idx];
            let tail = &rest[idx..];
            let pq = if tail.starts_with('/') {
                tail.to_string()
            } else {
                format!("/{tail}")
            };
            (auth, pq)
        }
        None => (rest, "/".to_string()),
    };

    if authority.is_empty() || authority.contains('@') {
        return Err(EngineError::coded(
            ErrorCode::InvalidRequest,
            "invalid CDP WebSocket authority: missing host or unexpected userinfo",
            false,
        ));
    }

    let (host, port) = if authority.starts_with('[') {
        let Some(close) = authority.find(']') else {
            return Err(EngineError::coded(
                ErrorCode::InvalidRequest,
                "invalid IPv6 host in CDP WebSocket URL",
                false,
            ));
        };
        let host_part = &authority[..=close];
        let inner = &authority[1..close];
        if inner.is_empty()
            || !inner
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.')
        {
            return Err(EngineError::coded(
                ErrorCode::InvalidRequest,
                "invalid IPv6 address in CDP WebSocket URL",
                false,
            ));
        }
        let tail = &authority[close + 1..];
        let port = if tail.is_empty() {
            80u16
        } else if let Some(port_str) = tail.strip_prefix(':') {
            parse_ws_port(port_str)?
        } else {
            return Err(EngineError::coded(
                ErrorCode::InvalidRequest,
                "invalid host:port syntax in CDP WebSocket URL",
                false,
            ));
        };
        (host_part.to_string(), port)
    } else if let Some((h, port_str)) = authority.rsplit_once(':') {
        if h.is_empty() || h.contains(':') || !is_valid_ws_hostname(h) {
            return Err(EngineError::coded(
                ErrorCode::InvalidRequest,
                "invalid host in CDP WebSocket URL",
                false,
            ));
        }
        (h.to_string(), parse_ws_port(port_str)?)
    } else {
        if !is_valid_ws_hostname(authority) {
            return Err(EngineError::coded(
                ErrorCode::InvalidRequest,
                "invalid host in CDP WebSocket URL",
                false,
            ));
        }
        (authority.to_string(), 80u16)
    };

    Ok(ParsedWsUrl {
        host,
        port,
        path_and_query,
    })
}

fn parse_ws_port(port_str: &str) -> Result<u16, EngineError> {
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(EngineError::coded(
            ErrorCode::InvalidRequest,
            "invalid port in CDP WebSocket URL",
            false,
        ));
    }
    match port_str.parse::<u16>() {
        Ok(p) if p > 0 => Ok(p),
        _ => Err(EngineError::coded(
            ErrorCode::InvalidRequest,
            "port in CDP WebSocket URL must be between 1 and 65535",
            false,
        )),
    }
}

fn is_valid_ws_hostname(host: &str) -> bool {
    !host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
}

/// Pure-Rust FIPS 180-4 SHA-1 used exclusively for RFC 6455 `Sec-WebSocket-Accept` verification.
pub(crate) fn sha1(input: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity(input.len() + 72);
    msg.extend_from_slice(input);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (slot, word) in w.iter_mut().take(16).zip(chunk.chunks_exact(4)) {
            *slot = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDCu32),
                _ => (b ^ c ^ d, 0xCA62_C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }

        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

pub(crate) fn compute_accept_key(client_key: &str) -> String {
    let mut combined = String::with_capacity(client_key.len() + WS_GUID.len());
    combined.push_str(client_key);
    combined.push_str(WS_GUID);
    let digest = sha1(combined.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(digest)
}

fn fill_random_bytes(buf: &mut [u8]) -> Result<(), EngineError> {
    let mut f = std::fs::File::open("/dev/urandom").map_err(|e| {
        EngineError::Internal(format!("failed to open /dev/urandom for WebSocket key: {e}"))
    })?;
    f.read_exact(buf).map_err(|e| {
        EngineError::Internal(format!("failed to read /dev/urandom for WebSocket key: {e}"))
    })?;
    Ok(())
}

/// Buffered `/dev/urandom` mask generator: one read syscall per 1,024 client frames.
struct MaskGenerator {
    pool: [u8; 4096],
    offset: usize,
}

impl MaskGenerator {
    fn new() -> Self {
        Self {
            pool: [0u8; 4096],
            offset: 4096,
        }
    }

    fn next_mask(&mut self) -> Result<[u8; 4], EngineError> {
        if self.offset + 4 > self.pool.len() {
            fill_random_bytes(&mut self.pool)?;
            self.offset = 0;
        }
        let mask = [
            self.pool[self.offset],
            self.pool[self.offset + 1],
            self.pool[self.offset + 2],
            self.pool[self.offset + 3],
        ];
        self.offset += 4;
        Ok(mask)
    }
}

pub(crate) enum WsIncoming {
    Text(Vec<u8>),
    Binary(Vec<u8>),
    Ping(Vec<u8>),
    Close,
}

pub(crate) struct WsReader {
    reader: OwnedReadHalf,
    buf: Vec<u8>,
    pos: usize,
    frag_buf: Vec<u8>,
    frag_opcode: Option<u8>,
}

impl WsReader {
    fn new(reader: OwnedReadHalf, leftover: Vec<u8>) -> Self {
        Self {
            reader,
            buf: leftover,
            pos: 0,
            frag_buf: Vec::new(),
            frag_opcode: None,
        }
    }

    fn available(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn maybe_compact(&mut self) {
        if self.pos == self.buf.len() {
            self.buf.clear();
            self.pos = 0;
            if self.buf.capacity() > 1024 * 1024 {
                self.buf.shrink_to(64 * 1024);
            }
        } else if self.pos >= 64 * 1024 && self.pos * 2 >= self.buf.len() {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
    }

    async fn read_exact_vec(&mut self, len: usize, allow_eof_at_zero: bool) -> Result<Option<Vec<u8>>, EngineError> {
        if len == 0 {
            return Ok(Some(Vec::new()));
        }
        let mut chunk = [0u8; 16 * 1024];
        while self.available() < len {
            let n = self.reader.read(&mut chunk).await.map_err(|e| {
                EngineError::Disconnected(format!("CDP WebSocket read error: {e}"))
            })?;
            if n == 0 {
                if allow_eof_at_zero && self.available() == 0 {
                    return Ok(None);
                }
                return Err(EngineError::Disconnected(
                    "CDP WebSocket reached unexpected EOF".to_string(),
                ));
            }
            self.buf.extend_from_slice(&chunk[..n]);
        }
        let end = self.pos + len;
        let out = self.buf[self.pos..end].to_vec();
        self.pos = end;
        self.maybe_compact();
        Ok(Some(out))
    }

    pub(crate) async fn read_message(&mut self) -> Result<Option<WsIncoming>, EngineError> {
        loop {
            let Some(hdr) = self.read_exact_vec(2, self.frag_opcode.is_none()).await? else {
                return Ok(None);
            };
            let b0 = hdr[0];
            let b1 = hdr[1];
            let fin = (b0 & 0x80) != 0;
            let rsv = b0 & 0x70;
            if rsv != 0 {
                return Err(EngineError::Disconnected(
                    "CDP WebSocket protocol error: non-zero RSV bits".to_string(),
                ));
            }
            let opcode = b0 & 0x0F;
            let masked = (b1 & 0x80) != 0;
            if masked {
                // RFC 6455 section 5.1: server-to-client frames MUST NOT be masked.
                return Err(EngineError::Disconnected(
                    "CDP WebSocket protocol error: server frame must not be masked".to_string(),
                ));
            }
            let len7 = b1 & 0x7F;
            let payload_len: usize = match len7 {
                0..=125 => usize::from(len7),
                126 => {
                    let Some(ext) = self.read_exact_vec(2, false).await? else {
                        return Ok(None);
                    };
                    usize::from(u16::from_be_bytes([ext[0], ext[1]]))
                }
                127 => {
                    let Some(ext) = self.read_exact_vec(8, false).await? else {
                        return Ok(None);
                    };
                    let raw = u64::from_be_bytes([
                        ext[0], ext[1], ext[2], ext[3], ext[4], ext[5], ext[6], ext[7],
                    ]);
                    if (raw & (1u64 << 63)) != 0 {
                        return Err(EngineError::Disconnected(
                            "CDP WebSocket protocol error: 64-bit length MSB must be 0".to_string(),
                        ));
                    }
                    if raw > MAX_WS_MESSAGE_BYTES as u64 {
                        return Err(EngineError::Disconnected(format!(
                            "CDP WebSocket frame exceeds {MAX_WS_MESSAGE_BYTES} byte limit"
                        )));
                    }
                    raw as usize
                }
                _ => unreachable!("7-bit mask"),
            };

            if payload_len > MAX_WS_MESSAGE_BYTES {
                return Err(EngineError::Disconnected(format!(
                    "CDP WebSocket frame exceeds {MAX_WS_MESSAGE_BYTES} byte limit"
                )));
            }

            let is_control = (opcode & 0x08) != 0;
            if is_control {
                if !fin || payload_len > 125 {
                    return Err(EngineError::Disconnected(
                        "CDP WebSocket protocol error: control frame fragmented or > 125 bytes"
                            .to_string(),
                    ));
                }
                if !matches!(opcode, OPCODE_PING | OPCODE_PONG | OPCODE_CLOSE) {
                    return Err(EngineError::Disconnected(format!(
                        "CDP WebSocket protocol error: unknown control opcode 0x{opcode:x}"
                    )));
                }
                let payload = self
                    .read_exact_vec(payload_len, false)
                    .await?
                    .unwrap_or_default();
                match opcode {
                    OPCODE_PING => return Ok(Some(WsIncoming::Ping(payload))),
                    OPCODE_PONG => continue,
                    OPCODE_CLOSE => return Ok(Some(WsIncoming::Close)),
                    _ => unreachable!(),
                }
            }

            // Validate data opcode, fragmentation state, and combined message size BEFORE
            // allocating or reading `payload_len` bytes from the socket.
            match opcode {
                OPCODE_TEXT | OPCODE_BINARY => {
                    if self.frag_opcode.is_some() {
                        return Err(EngineError::Disconnected(
                            "CDP WebSocket protocol error: new data frame while fragmented message in progress"
                                .to_string(),
                        ));
                    }
                }
                OPCODE_CONTINUATION => {
                    if self.frag_opcode.is_none() {
                        return Err(EngineError::Disconnected(
                            "CDP WebSocket protocol error: unexpected continuation frame"
                                .to_string(),
                        ));
                    }
                    if self.frag_buf.len().saturating_add(payload_len) > MAX_WS_MESSAGE_BYTES {
                        self.frag_buf.clear();
                        self.frag_opcode = None;
                        return Err(EngineError::Disconnected(format!(
                            "CDP WebSocket fragmented message exceeds {MAX_WS_MESSAGE_BYTES} byte limit"
                        )));
                    }
                }
                _ => {
                    return Err(EngineError::Disconnected(format!(
                        "CDP WebSocket protocol error: unknown data opcode 0x{opcode:x}"
                    )));
                }
            }

            let payload = self
                .read_exact_vec(payload_len, false)
                .await?
                .unwrap_or_default();

            match opcode {
                OPCODE_TEXT | OPCODE_BINARY => {
                    if fin {
                        return if opcode == OPCODE_TEXT {
                            Ok(Some(WsIncoming::Text(payload)))
                        } else {
                            Ok(Some(WsIncoming::Binary(payload)))
                        };
                    }
                    self.frag_opcode = Some(opcode);
                    self.frag_buf.clear();
                    self.frag_buf.extend_from_slice(&payload);
                }
                OPCODE_CONTINUATION => {
                    let initial_op = self.frag_opcode.expect("validated frag_opcode above");
                    self.frag_buf.extend_from_slice(&payload);
                    if fin {
                        self.frag_opcode = None;
                        let assembled = std::mem::take(&mut self.frag_buf);
                        return if initial_op == OPCODE_TEXT {
                            Ok(Some(WsIncoming::Text(assembled)))
                        } else {
                            Ok(Some(WsIncoming::Binary(assembled)))
                        };
                    }
                }
                _ => unreachable!(),
            }
        }
    }
}

pub(crate) struct WsWriter {
    writer: OwnedWriteHalf,
    masks: MaskGenerator,
    frame_buf: Vec<u8>,
}

impl WsWriter {
    fn new(writer: OwnedWriteHalf) -> Self {
        Self {
            writer,
            masks: MaskGenerator::new(),
            frame_buf: Vec::with_capacity(16 * 1024),
        }
    }

    pub(crate) async fn write_frame(
        &mut self,
        opcode: u8,
        payload: &[u8],
    ) -> Result<(), EngineError> {
        if payload.len() > MAX_WS_MESSAGE_BYTES {
            return Err(EngineError::Internal(format!(
                "CDP WebSocket outgoing payload exceeds {MAX_WS_MESSAGE_BYTES} byte limit"
            )));
        }
        let mask = self.masks.next_mask()?;
        self.frame_buf.clear();
        self.frame_buf.reserve(14 + payload.len());
        self.frame_buf.push(0x80 | (opcode & 0x0F));
        let len = payload.len();
        if len <= 125 {
            self.frame_buf.push(0x80 | (len as u8));
        } else if len <= u16::MAX as usize {
            self.frame_buf.push(0x80 | 126);
            self.frame_buf.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            self.frame_buf.push(0x80 | 127);
            self.frame_buf.extend_from_slice(&(len as u64).to_be_bytes());
        }
        self.frame_buf.extend_from_slice(&mask);
        for (i, &b) in payload.iter().enumerate() {
            self.frame_buf.push(b ^ mask[i & 3]);
        }

        self.writer.write_all(&self.frame_buf).await.map_err(|e| {
            EngineError::Disconnected(format!("CDP WebSocket write failed: {e}"))
        })?;
        if self.frame_buf.capacity() > 1024 * 1024 {
            self.frame_buf.clear();
            self.frame_buf.shrink_to(64 * 1024);
        }
        Ok(())
    }

    pub(crate) async fn send_close_and_shutdown(&mut self) {
        // RFC 6455 normal closure (status 1000).
        let _ = self.write_frame(OPCODE_CLOSE, &1000u16.to_be_bytes()).await;
        let _ = self.writer.shutdown().await;
    }
}

/// Connects to a `ws://` CDP WebSocket endpoint, performs the RFC 6455 HTTP/1.1 Upgrade
/// handshake with `Sec-WebSocket-Accept` verification and optional custom headers, and returns
/// split `(WsReader, WsWriter)` halves.
pub(crate) async fn connect_ws(
    ws_url: &str,
    headers: &BTreeMap<String, String>,
    timeout: Duration,
) -> Result<(WsReader, WsWriter), EngineError> {
    let parsed = parse_ws_url(ws_url)?;
    validate_ws_headers(headers)
        .map_err(|msg| EngineError::coded(ErrorCode::InvalidRequest, msg, false))?;

    let mut key_bytes = [0u8; 16];
    fill_random_bytes(&mut key_bytes)?;
    let client_key = base64::engine::general_purpose::STANDARD.encode(key_bytes);
    let expected_accept = compute_accept_key(&client_key);

    let custom_host = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("host"))
        .map(|(_, v)| v.as_str())
        .filter(|v| !v.is_empty());
    let default_host = parsed.host_header();
    let effective_host = custom_host.unwrap_or(default_host.as_str());

    let mut req = format!(
        "GET {} HTTP/1.1\r\nHost: {effective_host}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {client_key}\r\nSec-WebSocket-Version: 13\r\n",
        parsed.path_and_query
    );
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("host")
            || k.eq_ignore_ascii_case("upgrade")
            || k.eq_ignore_ascii_case("connection")
            || k.eq_ignore_ascii_case("sec-websocket-key")
            || k.eq_ignore_ascii_case("sec-websocket-version")
            || k.eq_ignore_ascii_case("sec-websocket-accept")
        {
            continue;
        }
        req.push_str(k);
        req.push_str(": ");
        req.push_str(v);
        req.push_str("\r\n");
    }
    req.push_str("\r\n");

    let addr = parsed.connect_addr();
    let handshake_fut = async move {
        let mut stream = TcpStream::connect(&addr).await.map_err(|e| {
            EngineError::coded(
                ErrorCode::EngineUnavailable,
                format!("failed to connect to CDP WebSocket {addr}: {e}"),
                false,
            )
        })?;
        let _ = stream.set_nodelay(true);
        stream.write_all(req.as_bytes()).await.map_err(|e| {
            EngineError::coded(
                ErrorCode::EngineUnavailable,
                format!("failed to send CDP WebSocket upgrade request: {e}"),
                false,
            )
        })?;

        let mut resp_buf = Vec::with_capacity(1024);
        let mut tmp = [0u8; 2048];
        let header_end = loop {
            let n = stream.read(&mut tmp).await.map_err(|e| {
                EngineError::coded(
                    ErrorCode::EngineUnavailable,
                    format!("failed reading CDP WebSocket upgrade response: {e}"),
                    false,
                )
            })?;
            if n == 0 {
                return Err(EngineError::coded(
                    ErrorCode::EngineUnavailable,
                    "CDP WebSocket server closed connection during handshake",
                    false,
                ));
            }
            resp_buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = resp_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            if resp_buf.len() > MAX_HANDSHAKE_HEADER_BYTES {
                return Err(EngineError::coded(
                    ErrorCode::EngineUnavailable,
                    "CDP WebSocket handshake response headers exceeded 64 KiB",
                    false,
                ));
            }
        };

        let header_text = std::str::from_utf8(&resp_buf[..header_end]).map_err(|_| {
            EngineError::coded(
                ErrorCode::EngineUnavailable,
                "CDP WebSocket handshake response contained non-UTF-8 headers",
                false,
            )
        })?;
        let mut lines = header_text.split("\r\n");
        let status_line = lines.next().unwrap_or_default();
        let status_parts: Vec<&str> = status_line.split_whitespace().collect();
        if status_parts.len() < 2
            || !status_parts[0].eq_ignore_ascii_case("HTTP/1.1")
            || status_parts[1] != "101"
        {
            let sanitized_status: String = status_line
                .chars()
                .filter(|c| !c.is_control())
                .take(120)
                .collect();
            return Err(EngineError::coded(
                ErrorCode::EngineUnavailable,
                format!("CDP WebSocket upgrade rejected with status line: {sanitized_status}"),
                false,
            ));
        }

        let mut has_upgrade = false;
        let mut has_connection = false;
        let mut accept_value: Option<String> = None;

        for line in lines {
            if line.is_empty() {
                break;
            }
            let Some((k, v)) = line.split_once(':') else {
                continue;
            };
            let key = k.trim();
            let val = v.trim();
            if key.eq_ignore_ascii_case("upgrade")
                && val
                    .split(',')
                    .any(|tok| tok.trim().eq_ignore_ascii_case("websocket"))
            {
                has_upgrade = true;
            } else if key.eq_ignore_ascii_case("connection")
                && val
                    .split(',')
                    .any(|tok| tok.trim().eq_ignore_ascii_case("upgrade"))
            {
                has_connection = true;
            } else if key.eq_ignore_ascii_case("sec-websocket-accept") {
                accept_value = Some(val.to_string());
            }
        }

        if !has_upgrade || !has_connection {
            return Err(EngineError::coded(
                ErrorCode::EngineUnavailable,
                "CDP WebSocket upgrade response missing Upgrade/Connection headers",
                false,
            ));
        }
        if accept_value.as_deref() != Some(expected_accept.as_str()) {
            return Err(EngineError::coded(
                ErrorCode::EngineUnavailable,
                "CDP WebSocket handshake failed: Sec-WebSocket-Accept mismatch",
                false,
            ));
        }

        let leftover = resp_buf[header_end..].to_vec();
        let (read_half, write_half) = stream.into_split();
        Ok((WsReader::new(read_half, leftover), WsWriter::new(write_half)))
    };

    tokio::time::timeout(timeout, handshake_fut)
        .await
        .map_err(|_| {
            EngineError::coded(
                ErrorCode::EngineUnavailable,
                format!("CDP WebSocket handshake timed out after {}ms", timeout.as_millis()),
                true,
            )
        })?
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn sha1_and_rfc6455_accept_key_known_vectors() {
        let empty = sha1(b"");
        let empty_hex: String = empty.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(empty_hex, "da39a3ee5e6b4b0d3255bfef95601890afd80709");

        let abc = sha1(b"abc");
        let abc_hex: String = abc.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(abc_hex, "a9993e364706816aba3e25717850c26c9cd0d89d");

        // RFC 6455 section 1.3 example vector.
        assert_eq!(
            compute_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn header_and_url_validation_rejects_injection_and_bad_schemes() {
        assert!(parse_ws_url("ws://127.0.0.1:9222/devtools/browser/123").is_ok());
        assert!(parse_ws_url("ws://[::1]:9222/devtools/browser/123").is_ok());
        assert!(parse_ws_url("ws://localhost/devtools/browser/123?a=1").is_ok());
        assert!(parse_ws_url("wss://127.0.0.1:9222/").is_err());
        assert!(parse_ws_url("http://127.0.0.1:9222/").is_err());
        assert!(parse_ws_url("ws://127.0.0.1:9222/bad\r\nX-Inject: 1").is_err());
        assert!(parse_ws_url("ws://127.0.0.1:9222/path#frag").is_err());
        assert!(parse_ws_url("ws://user:pass@127.0.0.1:9222/").is_err());
        assert!(parse_ws_url("ws://127.0.0.1:0/").is_err());
        assert!(parse_ws_url("ws://127.0.0.1:9222/caf\u{00e9}").is_err());

        let mut ok = BTreeMap::new();
        ok.insert("Authorization".to_string(), "Bearer tok-123".to_string());
        ok.insert("X-Custom_Header".to_string(), "val\twith-tab".to_string());
        assert!(validate_ws_headers(&ok).is_ok());

        for (k, v) in [
            ("", "v"),
            ("Bad Name", "v"),
            ("Bad:Name", "v"),
            ("Bad\r\nName", "v"),
            ("X-Ok", "val\r\nEvil: 1"),
            ("X-Ok", "val\nEvil: 1"),
            ("X-Ok", "val\0nul"),
            ("X-Ok", "val\x7fdel"),
        ] {
            let mut bad = BTreeMap::new();
            bad.insert(k.to_string(), v.to_string());
            assert!(validate_ws_headers(&bad).is_err(), "expected err for ({k:?}, {v:?})");
        }
    }

    async fn read_masked_client_frame(stream: &mut TcpStream) -> (u8, Vec<u8>) {
        let mut hdr = [0u8; 2];
        stream.read_exact(&mut hdr).await.unwrap();
        assert_ne!(hdr[1] & 0x80, 0, "client frame MUST be masked per RFC 6455");
        let opcode = hdr[0] & 0x0F;
        let len7 = hdr[1] & 0x7F;
        let len: usize = match len7 {
            0..=125 => usize::from(len7),
            126 => {
                let mut b = [0u8; 2];
                stream.read_exact(&mut b).await.unwrap();
                usize::from(u16::from_be_bytes(b))
            }
            127 => {
                let mut b = [0u8; 8];
                stream.read_exact(&mut b).await.unwrap();
                u64::from_be_bytes(b) as usize
            }
            _ => unreachable!(),
        };
        let mut mask = [0u8; 4];
        stream.read_exact(&mut mask).await.unwrap();
        let mut payload = vec![0u8; len];
        stream.read_exact(&mut payload).await.unwrap();
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i & 3];
        }
        (opcode, payload)
    }

    async fn write_server_frame(stream: &mut TcpStream, fin: bool, opcode: u8, payload: &[u8]) {
        let mut out = Vec::with_capacity(10 + payload.len());
        out.push(if fin { 0x80 } else { 0x00 } | (opcode & 0x0F));
        let len = payload.len();
        if len <= 125 {
            out.push(len as u8);
        } else if len <= u16::MAX as usize {
            out.push(126);
            out.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            out.push(127);
            out.extend_from_slice(&(len as u64).to_be_bytes());
        }
        out.extend_from_slice(payload);
        stream.write_all(&out).await.unwrap();
    }

    async fn server_handshake(stream: &mut TcpStream, bad_accept: bool) -> String {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 1024];
        loop {
            let n = stream.read(&mut tmp).await.unwrap();
            buf.extend_from_slice(&tmp[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        let req_text = String::from_utf8_lossy(&buf).to_string();
        let key = req_text
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("sec-websocket-key")
                    .then(|| v.trim().to_string())
            })
            .expect("Sec-WebSocket-Key header");
        let accept = if bad_accept {
            "WRONG_ACCEPT_KEY_VALUE=".to_string()
        } else {
            compute_accept_key(&key)
        };
        let resp = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        stream.write_all(resp.as_bytes()).await.unwrap();
        req_text
    }

    #[tokio::test]
    async fn ws_client_roundtrips_headers_masking_fragments_large_payload_ping_and_close() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let big_payload = "A".repeat(70 * 1024); // > 64 KiB (uses 64-bit length field!)
        let big_expected = big_payload.clone();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let req_text = server_handshake(&mut sock, false).await;
            assert!(req_text.contains("X-Test-Auth: secret-val\r\n"));

            // 1. Read client's masked text frame
            let (op, body) = read_masked_client_frame(&mut sock).await;
            assert_eq!(op, OPCODE_TEXT);
            assert_eq!(body, b"hello-cdp");

            // 2. Send fragmented text frame with an interleaved Ping control frame
            write_server_frame(&mut sock, false, OPCODE_TEXT, b"frag-part-1-").await;
            write_server_frame(&mut sock, true, OPCODE_PING, b"ping-123").await;
            write_server_frame(&mut sock, true, OPCODE_CONTINUATION, b"frag-part-2").await;

            // 3. Expect client Pong with matching payload
            let (pong_op, pong_body) = read_masked_client_frame(&mut sock).await;
            assert_eq!(pong_op, OPCODE_PONG);
            assert_eq!(pong_body, b"ping-123");

            // 4. Send >64 KiB text frame (64-bit extended length)
            write_server_frame(&mut sock, true, OPCODE_TEXT, big_payload.as_bytes()).await;

            // 5. Expect client Close frame and reply Close
            let (close_op, _) = read_masked_client_frame(&mut sock).await;
            assert_eq!(close_op, OPCODE_CLOSE);
            write_server_frame(&mut sock, true, OPCODE_CLOSE, &1000u16.to_be_bytes()).await;
        });

        let mut hdrs = BTreeMap::new();
        hdrs.insert("X-Test-Auth".to_string(), "secret-val".to_string());
        let (mut reader, mut writer) = connect_ws(
            &format!("ws://127.0.0.1:{port}/devtools/browser/test"),
            &hdrs,
            Duration::from_secs(5),
        )
        .await
        .unwrap();

        writer.write_frame(OPCODE_TEXT, b"hello-cdp").await.unwrap();

        // Receive interleaved Ping first, reply Pong, then receive reassembled fragmented text
        match reader.read_message().await.unwrap() {
            Some(WsIncoming::Ping(p)) => {
                assert_eq!(p, b"ping-123");
                writer.write_frame(OPCODE_PONG, &p).await.unwrap();
            }
            _ => panic!("expected Ping"),
        }
        match reader.read_message().await.unwrap() {
            Some(WsIncoming::Text(t)) => assert_eq!(t, b"frag-part-1-frag-part-2"),
            _ => panic!("expected reassembled fragmented Text"),
        }
        match reader.read_message().await.unwrap() {
            Some(WsIncoming::Text(t)) => assert_eq!(t, big_expected.as_bytes()),
            _ => panic!("expected >64 KiB Text"),
        }

        writer.send_close_and_shutdown().await;
        assert!(matches!(
            reader.read_message().await.unwrap(),
            Some(WsIncoming::Close) | None
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn ws_client_rejects_bad_accept_masked_server_frame_and_oversized_frame() {
        // 1. Bad Sec-WebSocket-Accept
        let l1 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let p1 = l1.local_addr().unwrap().port();
        let s1 = tokio::spawn(async move {
            let (mut sock, _) = l1.accept().await.unwrap();
            let _ = server_handshake(&mut sock, true).await;
        });
        let err = connect_ws(
            &format!("ws://127.0.0.1:{p1}/"),
            &BTreeMap::new(),
            Duration::from_secs(3),
        )
        .await
        .err()
        .expect("must reject bad Sec-WebSocket-Accept");
        assert!(err.to_string().contains("Sec-WebSocket-Accept"));
        s1.await.unwrap();

        // 2. Masked server frame & oversized 64-bit length frame rejected
        let l2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let p2 = l2.local_addr().unwrap().port();
        let s2 = tokio::spawn(async move {
            let (mut sock, _) = l2.accept().await.unwrap();
            let _ = server_handshake(&mut sock, false).await;
            // Send masked server frame (illegal per RFC 6455)
            sock.write_all(&[0x81, 0x82, 1, 2, 3, 4, b'h' ^ 1, b'i' ^ 2])
                .await
                .unwrap();
        });
        let (mut r2, _w2) = connect_ws(
            &format!("ws://127.0.0.1:{p2}/"),
            &BTreeMap::new(),
            Duration::from_secs(3),
        )
        .await
        .unwrap();
        let err2 = r2.read_message().await.err().expect("must reject masked server frame");
        assert!(err2.to_string().contains("must not be masked"));
        s2.await.unwrap();

        let l3 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let p3 = l3.local_addr().unwrap().port();
        let s3 = tokio::spawn(async move {
            let (mut sock, _) = l3.accept().await.unwrap();
            let _ = server_handshake(&mut sock, false).await;
            // Declare 128 MiB payload (> 64 MiB limit)
            let mut hdr = [0u8; 10];
            hdr[0] = 0x81;
            hdr[1] = 127;
            hdr[2..10].copy_from_slice(&(128u64 * 1024 * 1024).to_be_bytes());
            sock.write_all(&hdr).await.unwrap();
        });
        let (mut r3, _w3) = connect_ws(
            &format!("ws://127.0.0.1:{p3}/"),
            &BTreeMap::new(),
            Duration::from_secs(3),
        )
        .await
        .unwrap();
        let err3 = r3.read_message().await.err().expect("must reject >64 MiB frame");
        assert!(err3.to_string().contains("byte limit"));
        s3.await.unwrap();

        // 4. Oversized continuation frame rejected BEFORE reading/allocating payload bytes
        let l4 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let p4 = l4.local_addr().unwrap().port();
        let s4 = tokio::spawn(async move {
            let (mut sock, _) = l4.accept().await.unwrap();
            let _ = server_handshake(&mut sock, false).await;
            // First fragment: 5 bytes, non-final TEXT
            write_server_frame(&mut sock, false, OPCODE_TEXT, b"hello").await;
            // Second fragment header ONLY: CONTINUATION declaring MAX_WS_MESSAGE_BYTES
            // (5 + MAX_WS_MESSAGE_BYTES > MAX_WS_MESSAGE_BYTES) without sending payload bytes.
            let mut hdr = [0u8; 10];
            hdr[0] = 0x80 | OPCODE_CONTINUATION;
            hdr[1] = 127;
            hdr[2..10].copy_from_slice(&(MAX_WS_MESSAGE_BYTES as u64).to_be_bytes());
            sock.write_all(&hdr).await.unwrap();
        });
        let (mut r4, _w4) = connect_ws(
            &format!("ws://127.0.0.1:{p4}/"),
            &BTreeMap::new(),
            Duration::from_secs(3),
        )
        .await
        .unwrap();
        let err4 = tokio::time::timeout(Duration::from_secs(2), r4.read_message())
            .await
            .expect("oversized continuation must reject immediately without reading payload")
            .err()
            .expect("must reject oversized fragmented continuation");
        assert!(err4.to_string().contains("byte limit"));
        s4.await.unwrap();
    }
}
