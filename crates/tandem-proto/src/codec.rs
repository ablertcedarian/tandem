//! L3 payload codec. Each payload starts with a one-byte codec tag so a channel can move to
//! MessagePack later without a protocol revision (SPEC §3).

use serde::Serialize;
use serde::de::DeserializeOwned;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Codec {
    Json = 0,
    /// Reserved; negotiated via the `msgpack` cap once decode time on phones justifies it.
    MsgPack = 1,
}

#[derive(Debug, thiserror::Error)]
pub enum CodecError {
    #[error("empty payload")]
    Empty,
    #[error("unknown codec tag {0}")]
    UnknownTag(u8),
    #[error("codec {0:?} is not supported by this build")]
    Unsupported(Codec),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
}

impl Codec {
    pub fn from_tag(tag: u8) -> Result<Self, CodecError> {
        match tag {
            0 => Ok(Self::Json),
            1 => Ok(Self::MsgPack),
            t => Err(CodecError::UnknownTag(t)),
        }
    }
}

/// Appends `tag | body` to `out`.
pub fn encode_into<T: Serialize>(msg: &T, out: &mut Vec<u8>) -> Result<(), CodecError> {
    out.push(Codec::Json as u8);
    serde_json::to_writer(&mut *out, msg)?;
    Ok(())
}

pub fn encode<T: Serialize>(msg: &T) -> Result<Vec<u8>, CodecError> {
    let mut out = Vec::with_capacity(128);
    encode_into(msg, &mut out)?;
    Ok(out)
}

pub fn decode<T: DeserializeOwned>(payload: &[u8]) -> Result<T, CodecError> {
    let (&tag, body) = payload.split_first().ok_or(CodecError::Empty)?;
    match Codec::from_tag(tag)? {
        Codec::Json => Ok(serde_json::from_slice(body)?),
        c => Err(CodecError::Unsupported(c)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::msg::ClientMsg;
    use crate::rpc::Rpc;

    #[test]
    fn round_trip_with_tag() {
        let msg = ClientMsg::Call {
            id: 3,
            op_id: None,
            rpc: Rpc::ProjectList,
        };
        let bytes = encode(&msg).unwrap();
        assert_eq!(bytes[0], 0);
        assert_eq!(
            &bytes[1..],
            br#"{"type":"call","id":3,"rpc":{"type":"project.list"}}"#
        );
        assert_eq!(decode::<ClientMsg>(&bytes).unwrap(), msg);
    }

    #[test]
    fn rejects_unknown_and_reserved_tags() {
        assert!(matches!(decode::<ClientMsg>(&[]), Err(CodecError::Empty)));
        assert!(matches!(
            decode::<ClientMsg>(&[9, b'{']),
            Err(CodecError::UnknownTag(9))
        ));
        assert!(matches!(
            decode::<ClientMsg>(&[1, 0x80]),
            Err(CodecError::Unsupported(Codec::MsgPack))
        ));
    }
}
