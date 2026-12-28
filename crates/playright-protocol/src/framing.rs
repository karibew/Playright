use std::io::IoSlice;

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;
/// Threshold above which a reusable frame read buffer is shrunk back down (1 MiB).
pub const READ_BUF_SHRINK_THRESHOLD: usize = 1024 * 1024;
/// Target retained capacity when shrinking an oversized reusable read buffer (64 KiB).
pub const READ_BUF_TARGET_CAPACITY: usize = 64 * 1024;

/// First framed message sent on remote TCP connections immediately after the 1-byte
/// `WireFormat` handshake. Must be validated in constant time before any RPC is dispatched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthHandshake {
    pub token: String,
}

/// Server reply to [`AuthHandshake`] on remote TCP connections.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthHandshakeResponse {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum WireFormat {
    MsgPack = b'M',
    Json = b'J',
}

impl WireFormat {
    pub fn from_byte(byte: u8) -> Result<Self, FramingError> {
        match byte {
            b'M' => Ok(Self::MsgPack),
            b'J' => Ok(Self::Json),
            other => Err(FramingError::InvalidHandshake(other)),
        }
    }
}

#[derive(Debug, Error)]
pub enum FramingError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("unexpected EOF while reading frame")]
    UnexpectedEof,
    #[error("invalid protocol handshake byte: 0x{0:02x}")]
    InvalidHandshake(u8),
    #[error("frame length {0} exceeds maximum allowed {MAX_FRAME_BYTES}")]
    FrameTooLarge(usize),
    #[error("MessagePack encode error: {0}")]
    MsgPackEncode(#[from] rmp_serde::encode::Error),
    #[error("MessagePack decode error: {0}")]
    MsgPackDecode(#[from] rmp_serde::decode::Error),
    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),
}

pub async fn send_handshake<W: AsyncWrite + Unpin>(
    writer: &mut W,
    format: WireFormat,
) -> Result<(), FramingError> {
    writer.write_all(&[format as u8]).await?;
    writer.flush().await?;
    Ok(())
}

pub async fn read_handshake<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<WireFormat, FramingError> {
    let mut buf = [0u8; 1];
    match reader.read_exact(&mut buf).await {
        Ok(_) => WireFormat::from_byte(buf[0]),
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
            Err(FramingError::UnexpectedEof)
        }
        Err(err) => Err(FramingError::Io(err)),
    }
}

/// Writes a pre-encoded payload with its 4-byte little-endian length prefix using
/// vectored I/O (`write_vectored` / `IoSlice`), looping cleanly across partial writes.
pub async fn write_raw_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    payload: &[u8],
) -> Result<(), FramingError> {
    if payload.len() > MAX_FRAME_BYTES {
        return Err(FramingError::FrameTooLarge(payload.len()));
    }
    let header = (payload.len() as u32).to_le_bytes();
    write_header_and_payload(writer, &header, payload).await?;
    writer.flush().await?;
    Ok(())
}

async fn write_header_and_payload<W: AsyncWrite + Unpin>(
    writer: &mut W,
    header: &[u8; 4],
    payload: &[u8],
) -> std::io::Result<()> {
    let mut h_off = 0usize;
    let mut p_off = 0usize;
    while h_off < header.len() || p_off < payload.len() {
        let n = if h_off < header.len() && p_off < payload.len() {
            let bufs = [
                IoSlice::new(&header[h_off..]),
                IoSlice::new(&payload[p_off..]),
            ];
            writer.write_vectored(&bufs).await?
        } else if h_off < header.len() {
            writer.write(&header[h_off..]).await?
        } else {
            writer.write(&payload[p_off..]).await?
        };
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "failed to write whole frame",
            ));
        }
        let h_rem = header.len() - h_off;
        if n <= h_rem {
            h_off += n;
        } else {
            h_off = header.len();
            p_off += n - h_rem;
        }
    }
    Ok(())
}

/// Serializes `value` with its 4-byte little-endian length prefix into a caller-owned
/// reusable buffer so the header + payload are flushed in a single `write_all` syscall.
///
/// Any oversized buffer (`> 1 MiB`) is automatically shrunk back down to `64 KiB` after
/// writing (or on error) so transient multi-MB frames never pin RSS.
pub async fn write_frame_with_buf<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    format: WireFormat,
    value: &T,
    buf: &mut Vec<u8>,
) -> Result<(), FramingError> {
    buf.clear();
    buf.extend_from_slice(&[0u8; 4]);
    let enc_res = match format {
        WireFormat::MsgPack => rmp_serde::encode::write_named(&mut *buf, value)
            .map_err(FramingError::from),
        WireFormat::Json => serde_json::to_writer(&mut *buf, value).map_err(FramingError::from),
    };
    if let Err(err) = enc_res {
        shrink_read_buffer(buf);
        return Err(err);
    }
    let payload_len = buf.len() - 4;
    if payload_len > MAX_FRAME_BYTES {
        shrink_read_buffer(buf);
        return Err(FramingError::FrameTooLarge(payload_len));
    }
    buf[..4].copy_from_slice(&(payload_len as u32).to_le_bytes());
    let io_res = async {
        writer.write_all(buf).await?;
        writer.flush().await?;
        Ok::<(), std::io::Error>(())
    }
    .await;
    shrink_read_buffer(buf);
    io_res?;
    Ok(())
}

pub async fn write_frame<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    format: WireFormat,
    value: &T,
) -> Result<(), FramingError> {
    let mut buf = Vec::with_capacity(256);
    write_frame_with_buf(writer, format, value, &mut buf).await
}

/// Clears `buf` and shrinks its allocation back to [`READ_BUF_TARGET_CAPACITY`] (64 KiB)
/// if it previously grew past [`READ_BUF_SHRINK_THRESHOLD`] (1 MiB).
pub fn shrink_read_buffer(buf: &mut Vec<u8>) {
    buf.clear();
    if buf.capacity() > READ_BUF_SHRINK_THRESHOLD {
        buf.shrink_to(READ_BUF_TARGET_CAPACITY);
    }
}

/// Reads a raw length-prefixed frame into a reusable caller-owned buffer.
///
/// Any oversized capacity (`> 1 MiB`) from a prior frame is shrunk to `64 KiB` before reading
/// the next frame, and on EOF/error the buffer is cleared and shrunk immediately.
pub async fn read_raw_frame_into<R: AsyncRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
) -> Result<Option<usize>, FramingError> {
    shrink_read_buffer(buf);
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(FramingError::Io(err)),
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(FramingError::FrameTooLarge(len));
    }
    buf.resize(len, 0);
    match reader.read_exact(buf).await {
        Ok(_) => Ok(Some(len)),
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
            shrink_read_buffer(buf);
            Err(FramingError::UnexpectedEof)
        }
        Err(err) => {
            shrink_read_buffer(buf);
            Err(FramingError::Io(err))
        }
    }
}

/// Reads and decodes a framed message using a reusable buffer, shrinking `buf` back to
/// `64 KiB` immediately after decoding any frame that caused capacity to exceed `1 MiB`.
pub async fn read_frame_with_buf<R: AsyncRead + Unpin, T: DeserializeOwned>(
    reader: &mut R,
    format: WireFormat,
    buf: &mut Vec<u8>,
) -> Result<Option<T>, FramingError> {
    let Some(_) = read_raw_frame_into(reader, buf).await? else {
        return Ok(None);
    };
    let decoded = decode_frame_slice(format, buf);
    shrink_read_buffer(buf);
    Ok(Some(decoded?))
}

/// Reusable frame reader that amortizes small/medium frame allocations across an RPC
/// connection while automatically shrinking back from multi-MB spikes (`> 1 MiB` → `64 KiB`).
#[derive(Debug, Default)]
pub struct FrameReader {
    buf: Vec<u8>,
}

impl FrameReader {
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    /// Returns the currently allocated capacity of the reusable read buffer in bytes.
    pub fn capacity(&self) -> usize {
        self.buf.capacity()
    }

    /// Reads and decodes the next frame, immediately shrinking any `> 1 MiB` spike back to `64 KiB`.
    pub async fn read_frame<R: AsyncRead + Unpin, T: DeserializeOwned>(
        &mut self,
        reader: &mut R,
        format: WireFormat,
    ) -> Result<Option<T>, FramingError> {
        read_frame_with_buf(reader, format, &mut self.buf).await
    }

    /// Reads the next raw frame payload into the internal buffer and returns a borrowed slice.
    /// Call [`Self::shrink_if_oversized`] after processing if the connection may sit idle.
    pub async fn read_raw_frame<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
    ) -> Result<Option<&[u8]>, FramingError> {
        let Some(len) = read_raw_frame_into(reader, &mut self.buf).await? else {
            return Ok(None);
        };
        Ok(Some(&self.buf[..len]))
    }

    /// Explicitly clears and shrinks the internal buffer if its capacity exceeds `1 MiB`.
    pub fn shrink_if_oversized(&mut self) {
        shrink_read_buffer(&mut self.buf);
    }
}

pub async fn read_raw_frame_bytes<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<Option<Vec<u8>>, FramingError> {
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(FramingError::Io(err)),
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(FramingError::FrameTooLarge(len));
    }
    let mut payload = vec![0u8; len];
    match reader.read_exact(&mut payload).await {
        Ok(_) => Ok(Some(payload)),
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
            Err(FramingError::UnexpectedEof)
        }
        Err(err) => Err(FramingError::Io(err)),
    }
}

pub fn decode_frame_slice<T: DeserializeOwned>(
    format: WireFormat,
    payload: &[u8],
) -> Result<T, FramingError> {
    let value = match format {
        WireFormat::MsgPack => rmp_serde::from_slice(payload)?,
        WireFormat::Json => serde_json::from_slice(payload)?,
    };
    Ok(value)
}

pub async fn read_frame<R: AsyncRead + Unpin, T: DeserializeOwned>(
    reader: &mut R,
    format: WireFormat,
) -> Result<Option<T>, FramingError> {
    let Some(payload) = read_raw_frame_bytes(reader).await? else {
        return Ok(None);
    };
    Ok(Some(decode_frame_slice(format, &payload)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Command, RpcRequest, PROTOCOL_VERSION};

    #[tokio::test]
    async fn roundtrip_msgpack_and_json_frames() {
        for fmt in [WireFormat::MsgPack, WireFormat::Json] {
            let (mut client, mut server) = tokio::io::duplex(4096);
            send_handshake(&mut client, fmt).await.unwrap();
            let detected = read_handshake(&mut server).await.unwrap();
            assert_eq!(detected, fmt);

            let req = RpcRequest {
                protocol_version: PROTOCOL_VERSION,
                request_id: 42,
                session_id: "test-session".to_string(),
                client_pid: Some(999),
                command: Command::Ping,
            };
            write_frame(&mut client, fmt, &req).await.unwrap();
            let decoded: Option<RpcRequest> = read_frame(&mut server, detected).await.unwrap();
            let decoded = decoded.expect("expected request frame");
            assert_eq!(decoded.request_id, 42);
            assert_eq!(decoded.session_id, "test-session");
            assert!(matches!(decoded.command, Command::Ping));
        }
    }

    #[tokio::test]
    async fn roundtrip_auth_handshake_frames() {
        for fmt in [WireFormat::MsgPack, WireFormat::Json] {
            let (mut client, mut server) = tokio::io::duplex(4096);
            send_handshake(&mut client, fmt).await.unwrap();
            let detected = read_handshake(&mut server).await.unwrap();
            assert_eq!(detected, fmt);

            let auth = AuthHandshake {
                token: "a".repeat(64),
            };
            write_frame(&mut client, fmt, &auth).await.unwrap();
            let decoded: AuthHandshake = read_frame(&mut server, detected)
                .await
                .unwrap()
                .expect("expected auth frame");
            assert_eq!(decoded, auth);

            let reply = AuthHandshakeResponse {
                ok: true,
                error: None,
            };
            write_frame(&mut server, detected, &reply).await.unwrap();
            let decoded_reply: AuthHandshakeResponse = read_frame(&mut client, fmt)
                .await
                .unwrap()
                .expect("expected auth reply");
            assert_eq!(decoded_reply, reply);
        }
    }

    struct RecordingWriter {
        bytes: Vec<u8>,
        write_calls: usize,
        vectored_calls: usize,
        max_chunk: usize,
    }

    impl RecordingWriter {
        fn new(max_chunk: usize) -> Self {
            Self {
                bytes: Vec::new(),
                write_calls: 0,
                vectored_calls: 0,
                max_chunk,
            }
        }
    }

    impl AsyncWrite for RecordingWriter {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            self.write_calls += 1;
            let n = buf.len().min(self.max_chunk);
            self.bytes.extend_from_slice(&buf[..n]);
            std::task::Poll::Ready(Ok(n))
        }

        fn poll_write_vectored(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            bufs: &[IoSlice<'_>],
        ) -> std::task::Poll<std::io::Result<usize>> {
            self.vectored_calls += 1;
            let mut rem = self.max_chunk;
            let mut written = 0usize;
            for slice in bufs {
                if rem == 0 {
                    break;
                }
                let take = slice.len().min(rem);
                self.bytes.extend_from_slice(&slice[..take]);
                written += take;
                rem -= take;
            }
            std::task::Poll::Ready(Ok(written))
        }

        fn is_write_vectored(&self) -> bool {
            true
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn write_frame_coalesces_header_and_payload_into_single_write() {
        for fmt in [WireFormat::MsgPack, WireFormat::Json] {
            let mut sink = RecordingWriter::new(usize::MAX);
            let msg = AuthHandshake {
                token: "coalesced-single-syscall".to_string(),
            };
            write_frame(&mut sink, fmt, &msg).await.unwrap();
            assert_eq!(
                sink.write_calls, 1,
                "write_frame must issue exactly 1 write call for header + payload"
            );

            let mut cursor = std::io::Cursor::new(sink.bytes);
            let decoded: AuthHandshake = read_frame(&mut cursor, fmt).await.unwrap().unwrap();
            assert_eq!(decoded, msg);
        }
    }

    #[tokio::test]
    async fn coalesced_and_vectored_writes_survive_arbitrary_partial_writes() {
        for max_chunk in [1usize, 2, 3, 4, 5, 7, 13] {
            // 1. write_frame with partial writes
            let mut sink = RecordingWriter::new(max_chunk);
            let msg = AuthHandshake {
                token: "partial-write-test-payload-0123456789".to_string(),
            };
            write_frame(&mut sink, WireFormat::Json, &msg).await.unwrap();
            let mut cursor = std::io::Cursor::new(sink.bytes);
            let decoded: AuthHandshake = read_frame(&mut cursor, WireFormat::Json)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(decoded, msg);

            // 2. write_raw_frame with vectored partial writes
            let payload = b"0123456789abcdefghijklmnopqrstuvwxyz";
            let mut vsink = RecordingWriter::new(max_chunk);
            write_raw_frame(&mut vsink, payload).await.unwrap();
            assert!(vsink.vectored_calls >= 1);
            let mut vcursor = std::io::Cursor::new(vsink.bytes);
            let raw = read_raw_frame_bytes(&mut vcursor).await.unwrap().unwrap();
            assert_eq!(raw.as_slice(), payload);
        }

        // Single-syscall verification for write_raw_frame when sink accepts full write.
        let mut vsink = RecordingWriter::new(usize::MAX);
        write_raw_frame(&mut vsink, b"hello-vectored").await.unwrap();
        assert_eq!(vsink.vectored_calls, 1);
        assert_eq!(vsink.write_calls, 0);
    }

    #[tokio::test]
    async fn frame_reader_roundtrips_small_medium_large_and_shrinks_after_multimb_spike() {
        #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
        struct BlobMsg {
            tag: String,
            data: String,
        }

        for fmt in [WireFormat::MsgPack, WireFormat::Json] {
            let small = BlobMsg {
                tag: "s".to_string(),
                data: "a".repeat(10),
            };
            let medium = BlobMsg {
                tag: "m".to_string(),
                data: "b".repeat(4 * 1024),
            };
            let large = BlobMsg {
                tag: "l".to_string(),
                data: "c".repeat(2 * 1024 * 1024 + 123), // > 2 MiB
            };
            let after = BlobMsg {
                tag: "post".to_string(),
                data: "d".repeat(32),
            };

            let mut wire = Vec::new();
            write_frame(&mut wire, fmt, &small).await.unwrap();
            write_frame(&mut wire, fmt, &medium).await.unwrap();
            write_frame(&mut wire, fmt, &large).await.unwrap();
            write_frame(&mut wire, fmt, &after).await.unwrap();

            let mut cursor = std::io::Cursor::new(wire);
            let mut reader = FrameReader::new();

            let r_small: BlobMsg = reader.read_frame(&mut cursor, fmt).await.unwrap().unwrap();
            assert_eq!(r_small, small);

            let r_medium: BlobMsg = reader.read_frame(&mut cursor, fmt).await.unwrap().unwrap();
            assert_eq!(r_medium, medium);
            assert!(reader.capacity() <= READ_BUF_TARGET_CAPACITY);

            let r_large: BlobMsg = reader.read_frame(&mut cursor, fmt).await.unwrap().unwrap();
            assert_eq!(r_large, large);
            // Immediately after reading a >2 MiB frame, the idle buffer must shrink back to <= 64 KiB.
            assert!(
                reader.capacity() <= READ_BUF_TARGET_CAPACITY,
                "expected buffer capacity <= {} after >2 MiB spike, got {}",
                READ_BUF_TARGET_CAPACITY,
                reader.capacity()
            );

            let r_after: BlobMsg = reader.read_frame(&mut cursor, fmt).await.unwrap().unwrap();
            assert_eq!(r_after, after);
            assert!(reader.capacity() <= READ_BUF_TARGET_CAPACITY);

            // Clean EOF returns None.
            let eof: Option<BlobMsg> = reader.read_frame(&mut cursor, fmt).await.unwrap();
            assert!(eof.is_none());
        }
    }

    #[tokio::test]
    async fn write_frame_with_buf_reuses_buffer_single_syscall_and_shrinks_after_spike() {
        #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
        struct BlobMsg {
            tag: String,
            data: String,
        }

        for fmt in [WireFormat::MsgPack, WireFormat::Json] {
            let mut buf = Vec::with_capacity(256);
            let mut sink = RecordingWriter::new(usize::MAX);

            let small = BlobMsg {
                tag: "s".to_string(),
                data: "a".repeat(16),
            };
            let large = BlobMsg {
                tag: "l".to_string(),
                data: "b".repeat(2 * 1024 * 1024 + 37),
            };
            let after = BlobMsg {
                tag: "p".to_string(),
                data: "c".repeat(64),
            };

            write_frame_with_buf(&mut sink, fmt, &small, &mut buf).await.unwrap();
            assert_eq!(sink.write_calls, 1);
            assert!(buf.is_empty());

            write_frame_with_buf(&mut sink, fmt, &large, &mut buf).await.unwrap();
            assert_eq!(sink.write_calls, 2);
            assert!(
                buf.capacity() <= READ_BUF_TARGET_CAPACITY,
                "expected reusable write buffer to shrink <= {}, got {}",
                READ_BUF_TARGET_CAPACITY,
                buf.capacity()
            );

            write_frame_with_buf(&mut sink, fmt, &after, &mut buf).await.unwrap();
            assert_eq!(sink.write_calls, 3);

            let mut cursor = std::io::Cursor::new(sink.bytes);
            let mut reader = FrameReader::new();
            assert_eq!(reader.read_frame::<_, BlobMsg>(&mut cursor, fmt).await.unwrap().unwrap(), small);
            assert_eq!(reader.read_frame::<_, BlobMsg>(&mut cursor, fmt).await.unwrap().unwrap(), large);
            assert_eq!(reader.read_frame::<_, BlobMsg>(&mut cursor, fmt).await.unwrap().unwrap(), after);
            assert!(reader.read_frame::<_, BlobMsg>(&mut cursor, fmt).await.unwrap().is_none());
        }
    }
}
