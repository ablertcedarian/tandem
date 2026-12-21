//! Typed UUIDv7 identifiers.
//!
//! On the wire every id is a 26-character Crockford base32 string of the 128-bit value, most
//! significant bits first (the ULID text layout). Because UUIDv7 starts with a millisecond
//! timestamp, ids sort by creation time both as strings and as the 16-byte blobs the store keeps
//! at rest. Each id kind is its own newtype so a `ThreadId` can never be passed where an `ItemId`
//! is expected; all kinds share one encoding.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use uuid::Uuid;

/// Length of the text form.
pub const ID_TEXT_LEN: usize = 26;

const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Why an id string or blob was rejected.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IdError {
    #[error("id must be {ID_TEXT_LEN} characters, got {0}")]
    Length(usize),
    #[error("invalid Crockford base32 character {0:?}")]
    Char(char),
    #[error("id overflows 128 bits")]
    Overflow,
    #[error("id is not a UUIDv7 (version {0})")]
    Version(usize),
}

/// Encodes 128 bits as 26 Crockford base32 characters (first char carries the top 3 bits).
pub fn encode_u128(v: u128, out: &mut [u8; ID_TEXT_LEN]) {
    for (i, slot) in out.iter_mut().enumerate() {
        let shift = 5 * (ID_TEXT_LEN - 1 - i);
        *slot = ALPHABET[((v >> shift) & 0x1f) as usize];
    }
}

/// Decodes the text form. Lowercase is accepted; Crockford's I/L/O aliases are not, so each id
/// has exactly one accepted spelling per case and dedup by string stays sound.
pub fn decode_u128(s: &str) -> Result<u128, IdError> {
    let bytes = s.as_bytes();
    if bytes.len() != ID_TEXT_LEN {
        return Err(IdError::Length(bytes.len()));
    }
    let mut v: u128 = 0;
    for (i, &b) in bytes.iter().enumerate() {
        let d = decode_char(b).ok_or(IdError::Char(b as char))?;
        if i == 0 && d > 7 {
            return Err(IdError::Overflow);
        }
        v = (v << 5) | u128::from(d);
    }
    Ok(v)
}

fn decode_char(b: u8) -> Option<u8> {
    let b = b.to_ascii_uppercase();
    ALPHABET.iter().position(|&a| a == b).map(|p| p as u8)
}

macro_rules! define_ids {
    ($($(#[$doc:meta])* $name:ident;)*) => {$(
        $(#[$doc])*
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(Uuid);

        impl $name {
            /// A fresh id stamped with the current time.
            pub fn new() -> Self {
                Self(Uuid::now_v7())
            }

            /// Wraps an existing UUID; fails unless it is version 7.
            pub fn from_uuid(u: Uuid) -> Result<Self, IdError> {
                match u.get_version_num() {
                    7 => Ok(Self(u)),
                    v => Err(IdError::Version(v)),
                }
            }

            /// Deterministic id for fixtures and tests: `unix_ms` timestamp plus 10 random bytes.
            pub fn from_parts(unix_ms: u64, rand: [u8; 10]) -> Self {
                Self(uuid::Builder::from_unix_timestamp_millis(unix_ms, &rand).into_uuid())
            }

            /// The 16-byte form stored at rest.
            pub fn from_bytes(b: [u8; 16]) -> Result<Self, IdError> {
                Self::from_uuid(Uuid::from_bytes(b))
            }

            pub fn to_bytes(self) -> [u8; 16] {
                self.0.into_bytes()
            }

            pub fn as_uuid(&self) -> &Uuid {
                &self.0
            }

            /// Milliseconds since the Unix epoch embedded in the id.
            pub fn unix_ms(&self) -> u64 {
                let (secs, nanos) = self.0.get_timestamp().map(|t| t.to_unix()).unwrap_or((0, 0));
                secs * 1000 + u64::from(nanos) / 1_000_000
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                let mut buf = [0u8; ID_TEXT_LEN];
                encode_u128(self.0.as_u128(), &mut buf);
                // The alphabet is ASCII, so this cannot fail.
                f.write_str(std::str::from_utf8(&buf).map_err(|_| fmt::Error)?)
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, concat!(stringify!($name), "({})"), self)
            }
        }

        impl FromStr for $name {
            type Err = IdError;
            fn from_str(s: &str) -> Result<Self, IdError> {
                Self::from_uuid(Uuid::from_u128(decode_u128(s)?))
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.collect_str(self)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let s = <std::borrow::Cow<'de, str>>::deserialize(d)?;
                s.parse().map_err(serde::de::Error::custom)
            }
        }

        impl specta::Type for $name {
            fn definition(types: &mut specta::Types) -> specta::datatype::DataType {
                <String as specta::Type>::definition(types)
            }
        }
    )*};
}

define_ids! {
    /// A conversation with one agent session (possibly across harness or account switches).
    ThreadId;
    /// A timeline entry in a thread: message, tool call, reasoning block, comment, ...
    ItemId;
    /// One turn: from a prompt reaching the harness until the harness settles it.
    RunId;
    /// A folder on one machine that threads belong to.
    ProjectId;
    /// One set of harness credentials (a subscription, API key, ...).
    AccountId;
    /// An approval, question or elicitation the harness is waiting on.
    RequestId;
    /// Client-generated id of a mutation; the daemon dedups per principal for 24 h.
    OpId;
    /// An authenticated identity: the owner, an owner device, a member or a guest.
    PrincipalId;
    /// A principal's membership in a thread.
    MemberId;
    /// An invite record held by the daemon.
    InviteId;
    /// A daemon the client knows about (local Mac, devbox, ...).
    EnvironmentId;
    /// A daemon-owned pseudo terminal.
    PtyId;
    /// A logical byte stream (PTY attach, port forward) bound to a mux channel when it opens.
    ChannelId;
    /// An enrolled client device (owner device, member device or session-scoped guest key);
    /// M5 (`docs/M5-INTERFACES.md` §4).
    DeviceId;
    /// A pending phone/device pairing (QR or URL, single use, 10 min).
    PairingId;
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn text_form_is_26_chars_and_round_trips() {
        let id = ThreadId::new();
        let s = id.to_string();
        assert_eq!(s.len(), ID_TEXT_LEN);
        assert_eq!(s.parse::<ThreadId>().unwrap(), id);
        assert_eq!(s.to_lowercase().parse::<ThreadId>().unwrap(), id);
    }

    #[test]
    fn known_vector() {
        let mut buf = [0u8; ID_TEXT_LEN];
        encode_u128(u128::MAX, &mut buf);
        assert_eq!(&buf, b"7ZZZZZZZZZZZZZZZZZZZZZZZZZ");
        encode_u128(0, &mut buf);
        assert_eq!(&buf, b"00000000000000000000000000");
        assert_eq!(
            decode_u128("7ZZZZZZZZZZZZZZZZZZZZZZZZZ").unwrap(),
            u128::MAX
        );
    }

    #[test]
    fn rejects_bad_input() {
        assert_eq!(decode_u128("0"), Err(IdError::Length(1)));
        assert_eq!(
            decode_u128("8ZZZZZZZZZZZZZZZZZZZZZZZZZ"),
            Err(IdError::Overflow)
        );
        assert_eq!(
            decode_u128("0000000000000000000000000U"),
            Err(IdError::Char('U'))
        );
        // Valid base32 but not a v7 uuid.
        assert!(matches!(
            "00000000000000000000000000".parse::<ItemId>(),
            Err(IdError::Version(_))
        ));
        assert!(serde_json::from_str::<ItemId>("\"nope\"").is_err());
    }

    #[test]
    fn serde_is_a_plain_string() {
        let id = RunId::from_parts(1_700_000_000_000, [7; 10]);
        let json = serde_json::to_string(&id).unwrap();
        assert_eq!(json.len(), ID_TEXT_LEN + 2);
        assert_eq!(serde_json::from_str::<RunId>(&json).unwrap(), id);
        assert_eq!(id.unix_ms(), 1_700_000_000_000);
    }

    proptest! {
        #[test]
        fn string_order_matches_time_order(a in 0u64..(1 << 47), b in 0u64..(1 << 47), r in any::<[u8; 10]>()) {
            let (ia, ib) = (OpId::from_parts(a, r), OpId::from_parts(b, r));
            prop_assert_eq!(ia.cmp(&ib), ia.to_string().cmp(&ib.to_string()));
            prop_assert_eq!(ia.to_bytes().cmp(&ib.to_bytes()), ia.cmp(&ib));
        }

        #[test]
        fn bytes_round_trip(ms in 0u64..(1 << 47), r in any::<[u8; 10]>()) {
            let id = ProjectId::from_parts(ms, r);
            prop_assert_eq!(ProjectId::from_bytes(id.to_bytes()).unwrap(), id);
            prop_assert_eq!(id.to_string().parse::<ProjectId>().unwrap(), id);
        }
    }
}
