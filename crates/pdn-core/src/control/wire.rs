//! Length-prefixed JSON framing for the local MCP↔GUI control socket.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{self, Read, Write};

/// Max JSON payload (previews can be large base64 PNGs).
pub const MAX_FRAME: usize = 64 << 20;

/// Socket / pipe leaf name (under the launch private directory, or as a Windows pipe suffix).
pub const ENDPOINT_LEAF: &str = "mcp-control.sock";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Request {
    pub id: u64,
    pub op: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Response {
    pub id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Response {
    pub fn ok(id: u64, value: Value) -> Self {
        Self {
            id,
            ok: Some(value),
            error: None,
        }
    }

    pub fn err(id: u64, error: impl Into<String>) -> Self {
        Self {
            id,
            ok: None,
            error: Some(error.into()),
        }
    }
}

pub fn encode_frame(value: &impl Serialize) -> io::Result<Vec<u8>> {
    let json = serde_json::to_vec(value)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if json.len() > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "control frame too large",
        ));
    }
    let mut out = Vec::with_capacity(4 + json.len());
    out.extend_from_slice(&(json.len() as u32).to_le_bytes());
    out.extend_from_slice(&json);
    Ok(out)
}

pub fn write_frame(stream: &mut impl Write, value: &impl Serialize) -> io::Result<()> {
    let frame = encode_frame(value)?;
    stream.write_all(&frame)?;
    stream.flush()
}

pub fn read_frame(stream: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf)?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid control frame length",
        ));
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf)?;
    Ok(buf)
}

pub fn read_request(stream: &mut impl Read) -> io::Result<Request> {
    let bytes = read_frame(stream)?;
    serde_json::from_slice(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

pub fn read_response(stream: &mut impl Read) -> io::Result<Response> {
    let bytes = read_frame(stream)?;
    serde_json::from_slice(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_request_response() {
        let req = Request {
            id: 7,
            op: "inspect_state".into(),
            params: Value::Null,
        };
        let bytes = encode_frame(&req).unwrap();
        assert_eq!(&bytes[..4], &(bytes.len() as u32 - 4).to_le_bytes());
        let mut cursor = std::io::Cursor::new(bytes);
        let got = read_request(&mut cursor).unwrap();
        assert_eq!(got, req);

        let resp = Response::ok(7, serde_json::json!({"ok": true}));
        let bytes = encode_frame(&resp).unwrap();
        let mut cursor = std::io::Cursor::new(bytes);
        let got = read_response(&mut cursor).unwrap();
        assert_eq!(got.ok.unwrap()["ok"], true);
    }
}
