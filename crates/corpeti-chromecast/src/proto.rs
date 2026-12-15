//! Pure-Rust CastV2 `CastMessage` protobuf wire codec (cast_channel.proto).
//!
//! Every CastV2 message on TCP port 8009 (over TLS) is framed as:
//!   `[4-byte big-endian length][CastMessage protobuf bytes]`
//!
//! Schema (`cast_channel.proto`):
//!   1: required ProtocolVersion protocol_version (varint, 0 = CASTV2_1_0)
//!   2: required string source_id
//!   3: required string destination_id
//!   4: required string namespace
//!   5: required PayloadType payload_type (varint, 0 = STRING, 1 = BINARY)
//!   6: optional string payload_utf8
//!   7: optional bytes payload_binary

use anyhow::{Context, Result, bail};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const PROTOCOL_VERSION_CASTV2_1_0: u32 = 0;
pub const MAX_CAST_MESSAGE_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CastPayload {
    Utf8(String),
    Binary(Vec<u8>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CastMessage {
    pub protocol_version: u32,
    pub source_id: String,
    pub destination_id: String,
    pub namespace: String,
    pub payload: CastPayload,
}

impl CastMessage {
    pub fn utf8(
        source_id: impl Into<String>,
        destination_id: impl Into<String>,
        namespace: impl Into<String>,
        payload: impl Into<String>,
    ) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION_CASTV2_1_0,
            source_id: source_id.into(),
            destination_id: destination_id.into(),
            namespace: namespace.into(),
            payload: CastPayload::Utf8(payload.into()),
        }
    }

    pub fn binary(
        source_id: impl Into<String>,
        destination_id: impl Into<String>,
        namespace: impl Into<String>,
        payload: Vec<u8>,
    ) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION_CASTV2_1_0,
            source_id: source_id.into(),
            destination_id: destination_id.into(),
            namespace: namespace.into(),
            payload: CastPayload::Binary(payload),
        }
    }

    pub fn payload_str(&self) -> Option<&str> {
        match &self.payload {
            CastPayload::Utf8(s) => Some(s.as_str()),
            CastPayload::Binary(_) => None,
        }
    }

    /// Encodes this `CastMessage` into protobuf wire format (without the 4-byte length prefix).
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(
            32 + self.source_id.len()
                + self.destination_id.len()
                + self.namespace.len()
                + match &self.payload {
                    CastPayload::Utf8(s) => s.len(),
                    CastPayload::Binary(b) => b.len(),
                },
        );
        // field 1: protocol_version (varint, wire type 0 -> tag 0x08)
        write_tag(&mut out, 1, 0);
        write_varint(&mut out, self.protocol_version as u64);
        // field 2: source_id (length-delimited, wire type 2 -> tag 0x12)
        write_bytes_field(&mut out, 2, self.source_id.as_bytes());
        // field 3: destination_id
        write_bytes_field(&mut out, 3, self.destination_id.as_bytes());
        // field 4: namespace
        write_bytes_field(&mut out, 4, self.namespace.as_bytes());
        // field 5: payload_type + field 6/7
        match &self.payload {
            CastPayload::Utf8(s) => {
                write_tag(&mut out, 5, 0);
                write_varint(&mut out, 0);
                write_bytes_field(&mut out, 6, s.as_bytes());
            }
            CastPayload::Binary(b) => {
                write_tag(&mut out, 5, 0);
                write_varint(&mut out, 1);
                write_bytes_field(&mut out, 7, b);
            }
        }
        out
    }

    /// Decodes a `CastMessage` from protobuf wire format (without the 4-byte length prefix).
    pub fn decode(mut buf: &[u8]) -> Result<Self> {
        let mut protocol_version: Option<u32> = None;
        let mut source_id: Option<String> = None;
        let mut destination_id: Option<String> = None;
        let mut namespace: Option<String> = None;
        let mut payload_type: Option<u64> = None;
        let mut payload_utf8: Option<String> = None;
        let mut payload_binary: Option<Vec<u8>> = None;

        while !buf.is_empty() {
            let tag = read_varint(&mut buf)?;
            let field = tag >> 3;
            let wire_type = tag & 0x07;
            match (field, wire_type) {
                (1, 0) => protocol_version = Some(read_varint(&mut buf)? as u32),
                (2, 2) => source_id = Some(read_string(&mut buf)?),
                (3, 2) => destination_id = Some(read_string(&mut buf)?),
                (4, 2) => namespace = Some(read_string(&mut buf)?),
                (5, 0) => payload_type = Some(read_varint(&mut buf)?),
                (6, 2) => payload_utf8 = Some(read_string(&mut buf)?),
                (7, 2) => payload_binary = Some(read_bytes(&mut buf)?.to_vec()),
                (_, wt) => skip_field(&mut buf, wt)?,
            }
        }

        let payload = match payload_type.unwrap_or(0) {
            0 => CastPayload::Utf8(payload_utf8.unwrap_or_default()),
            1 => CastPayload::Binary(payload_binary.unwrap_or_default()),
            other => bail!("unknown CastMessage payload_type {other}"),
        };

        Ok(Self {
            protocol_version: protocol_version.unwrap_or(PROTOCOL_VERSION_CASTV2_1_0),
            source_id: source_id.unwrap_or_default(),
            destination_id: destination_id.unwrap_or_default(),
            namespace: namespace.unwrap_or_default(),
            payload,
        })
    }
}

/// Writes one length-prefixed `CastMessage` frame to an async stream.
pub async fn write_frame<W: AsyncWrite + Unpin>(writer: &mut W, msg: &CastMessage) -> Result<()> {
    let encoded = msg.encode();
    let len = u32::try_from(encoded.len()).context("CastMessage exceeds u32 length")?;
    writer.write_all(&len.to_be_bytes()).await?;
    writer.write_all(&encoded).await?;
    writer.flush().await?;
    Ok(())
}

/// Reads one length-prefixed `CastMessage` frame from an async stream.
pub async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<CastMessage> {
    let mut len_buf = [0u8; 4];
    reader
        .read_exact(&mut len_buf)
        .await
        .context("reading CastV2 frame length")?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_CAST_MESSAGE_BYTES {
        bail!("invalid CastV2 frame length: {len} bytes");
    }
    let mut body = vec![0u8; len];
    reader
        .read_exact(&mut body)
        .await
        .context("reading CastV2 frame payload")?;
    CastMessage::decode(&body)
}

fn write_tag(out: &mut Vec<u8>, field: u32, wire_type: u32) {
    write_varint(out, ((field << 3) | wire_type) as u64);
}

fn write_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(((v as u8) & 0x7F) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn write_bytes_field(out: &mut Vec<u8>, field: u32, bytes: &[u8]) {
    write_tag(out, field, 2);
    write_varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

fn read_varint(buf: &mut &[u8]) -> Result<u64> {
    let mut val = 0u64;
    let mut shift = 0u32;
    loop {
        if buf.is_empty() {
            bail!("unexpected EOF in protobuf varint");
        }
        let b = buf[0];
        *buf = &buf[1..];
        val |= ((b & 0x7F) as u64) << shift;
        if (b & 0x80) == 0 {
            return Ok(val);
        }
        shift += 7;
        if shift >= 64 {
            bail!("protobuf varint overflow");
        }
    }
}

fn read_bytes<'a>(buf: &mut &'a [u8]) -> Result<&'a [u8]> {
    let len = read_varint(buf)? as usize;
    if len > buf.len() {
        bail!("truncated protobuf length-delimited field ({len} > {})", buf.len());
    }
    let (head, tail) = buf.split_at(len);
    *buf = tail;
    Ok(head)
}

fn read_string(buf: &mut &[u8]) -> Result<String> {
    let bytes = read_bytes(buf)?;
    String::from_utf8(bytes.to_vec()).context("invalid UTF-8 in CastMessage string")
}

fn skip_field(buf: &mut &[u8], wire_type: u64) -> Result<()> {
    match wire_type {
        0 => {
            let _ = read_varint(buf)?;
        }
        1 => {
            if buf.len() < 8 {
                bail!("truncated 64-bit protobuf field");
            }
            *buf = &buf[8..];
        }
        2 => {
            let _ = read_bytes(buf)?;
        }
        5 => {
            if buf.len() < 4 {
                bail!("truncated 32-bit protobuf field");
            }
            *buf = &buf[4..];
        }
        other => bail!("unsupported protobuf wire type {other}"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_utf8_and_binary_cast_messages() {
        let msg = CastMessage::utf8(
            "sender-0",
            "receiver-0",
            "urn:x-cast:com.google.cast.tp.heartbeat",
            r#"{"type":"PING"}"#,
        );
        let bytes = msg.encode();
        // Verify field 1 = 0x08 0x00 (CASTV2_1_0)
        assert_eq!(&bytes[..2], &[0x08, 0x00]);
        let decoded = CastMessage::decode(&bytes).unwrap();
        assert_eq!(decoded, msg);

        let bin = CastMessage::binary(
            "sender-0",
            "receiver-0",
            "urn:x-cast:com.google.cast.tp.deviceauth",
            vec![0x0A, 0x00],
        );
        let decoded_bin = CastMessage::decode(&bin.encode()).unwrap();
        assert_eq!(decoded_bin, bin);
    }

    #[tokio::test]
    async fn framed_read_and_write() {
        let (mut a, mut b) = tokio::io::duplex(1024);
        let sent = CastMessage::utf8(
            "sender-0",
            "receiver-0",
            "urn:x-cast:com.google.cast.tp.connection",
            r#"{"type":"CONNECT"}"#,
        );
        write_frame(&mut a, &sent).await.unwrap();
        let got = read_frame(&mut b).await.unwrap();
        assert_eq!(got, sent);
    }
}
