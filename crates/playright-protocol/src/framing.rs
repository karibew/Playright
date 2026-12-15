use serde::{de::DeserializeOwned, Deserialize, Serialize};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;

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

pub async fn write_frame<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    format: WireFormat,
    value: &T,
) -> Result<(), FramingError> {
    let payload = match format {
        WireFormat::MsgPack => rmp_serde::to_vec_named(value)?,
        WireFormat::Json => serde_json::to_vec(value)?,
    };
    if payload.len() > MAX_FRAME_BYTES {
        return Err(FramingError::FrameTooLarge(payload.len()));
    }
    let len_bytes = (payload.len() as u32).to_le_bytes();
    writer.write_all(&len_bytes).await?;
    writer.write_all(&payload).await?;
    writer.flush().await?;
    Ok(())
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
}
