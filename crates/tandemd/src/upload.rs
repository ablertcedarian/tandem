//! Attachment uploads (SPEC §3, R6 §3.15). Small files arrive inline as `blob.put`; anything
//! bigger goes on its own client-opened channel at bulk priority, so a 50 MB upload never holds
//! up approvals or the event stream. The channel's OPEN label is a JSON
//! [`UploadRequest`](tandem_proto::UploadRequest); the client then sends exactly `size` bytes as
//! DATA, and the daemon answers with one encoded `ServerMsg` on the same channel (`Ok { id: 0,
//! result: Blob }` or `Err`) before closing it.
//!
//! Bytes are hashed as they arrive and checked against the declared SHA-256 before anything
//! is committed, so a mismatched upload never leaves an orphan blob. Uploads are buffered in
//! memory until complete; declared sizes are reserved up front against a per-connection
//! ([`MAX_BUFFERED_PER_CONN`]) and a daemon-wide ([`MAX_BUFFERED_TOTAL`]) budget.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use sha2::{Digest, Sha256};
use tandem_proto::{BlobRef, ErrorCode, RpcError, UploadRequest};

/// Largest upload a channel may carry (R6 §3.15: files up to 50 MiB, with headroom).
pub const MAX_UPLOAD: u64 = 64 * 1024 * 1024;
/// Largest inline `blob.put`, decoded. Bigger files must use an upload channel.
pub const MAX_INLINE: usize = 256 * 1024;
/// Uploads in flight per connection.
pub const MAX_CONCURRENT: usize = 8;
/// Declared bytes one connection may have buffered at once.
pub const MAX_BUFFERED_PER_CONN: u64 = 128 * 1024 * 1024;
/// Declared bytes all connections together may have buffered at once.
pub const MAX_BUFFERED_TOTAL: u64 = 512 * 1024 * 1024;

static BUFFERED_TOTAL: AtomicU64 = AtomicU64::new(0);

/// A daemon-wide reservation of buffered upload bytes, released on drop.
#[derive(Debug)]
struct Reservation(u64);

impl Reservation {
    fn take(n: u64) -> Option<Self> {
        BUFFERED_TOTAL
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                (cur + n <= MAX_BUFFERED_TOTAL).then_some(cur + n)
            })
            .ok()
            .map(|_| Self(n))
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        BUFFERED_TOTAL.fetch_sub(self.0, Ordering::AcqRel);
    }
}

struct Upload {
    req: UploadRequest,
    buf: Vec<u8>,
    hasher: Sha256,
    _reserved: Reservation,
}

impl std::fmt::Debug for Upload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Upload")
            .field("req", &self.req)
            .field("received", &self.buf.len())
            .finish_non_exhaustive()
    }
}

/// What the connection loop does after a DATA message on an upload channel.
#[derive(Debug, PartialEq, Eq)]
pub enum Progress {
    /// More bytes expected.
    Partial,
    /// All bytes are in: store them and answer.
    Complete { req: UploadRequest, bytes: Vec<u8> },
    /// The peer broke the upload contract; answer with this error and close.
    Failed(RpcError),
}

/// One connection's uploads in progress, keyed by channel.
#[derive(Debug, Default)]
pub struct Uploads {
    open: HashMap<u32, Upload>,
}

impl Uploads {
    /// Validates an OPEN label. On `Ok` the caller accepts the channel; on `Err` it refuses it.
    pub fn open(&mut self, channel: u32, label: &[u8]) -> Result<(), RpcError> {
        if self.open.len() >= MAX_CONCURRENT {
            return Err(RpcError::new(
                ErrorCode::Unavailable,
                "too many uploads in flight",
            ));
        }
        let req: UploadRequest = serde_json::from_slice(label).map_err(|e| {
            RpcError::new(ErrorCode::InvalidArgument, format!("bad upload label: {e}"))
        })?;
        if req.size > MAX_UPLOAD {
            return Err(RpcError::new(
                ErrorCode::InvalidArgument,
                format!("uploads are limited to {MAX_UPLOAD} bytes"),
            ));
        }
        if !crate::actor::is_sha256_hex(&req.sha256) {
            return Err(RpcError::new(
                ErrorCode::InvalidArgument,
                "sha256 must be 64 lowercase hex digits",
            ));
        }
        let buffered: u64 = self.open.values().map(|u| u.req.size).sum();
        if buffered + req.size > MAX_BUFFERED_PER_CONN {
            return Err(RpcError::new(
                ErrorCode::Unavailable,
                "too many upload bytes in flight on this connection",
            ));
        }
        let Some(reserved) = Reservation::take(req.size) else {
            return Err(RpcError::new(
                ErrorCode::Unavailable,
                "the daemon is buffering too many uploads; retry shortly",
            ));
        };
        let capacity = usize::try_from(req.size).unwrap_or(0).min(1 << 20);
        self.open.insert(
            channel,
            Upload {
                req,
                buf: Vec::with_capacity(capacity),
                hasher: Sha256::new(),
                _reserved: reserved,
            },
        );
        Ok(())
    }

    pub fn is_upload(&self, channel: u32) -> bool {
        self.open.contains_key(&channel)
    }

    pub fn data(&mut self, channel: u32, payload: &Bytes) -> Progress {
        let Some(up) = self.open.get_mut(&channel) else {
            return Progress::Partial;
        };
        if up.buf.len() as u64 + payload.len() as u64 > up.req.size {
            self.open.remove(&channel);
            return Progress::Failed(RpcError::new(
                ErrorCode::InvalidArgument,
                "upload sent more bytes than it declared",
            ));
        }
        up.buf.extend_from_slice(payload);
        up.hasher.update(payload);
        if (up.buf.len() as u64) < up.req.size {
            return Progress::Partial;
        }
        let up = self.open.remove(&channel).expect("present above");
        let got: String = up
            .hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if got != up.req.sha256 {
            return Progress::Failed(RpcError::new(
                ErrorCode::InvalidArgument,
                "uploaded bytes do not match the declared sha256",
            ));
        }
        Progress::Complete {
            req: up.req,
            bytes: up.buf,
        }
    }

    /// The peer closed the channel; a partial upload is dropped.
    pub fn closed(&mut self, channel: u32) {
        self.open.remove(&channel);
    }
}

/// Checks the stored blob against what the client declared.
pub fn verify(req: &UploadRequest, stored: &BlobRef) -> Result<(), RpcError> {
    if stored.sha256 != req.sha256 || stored.size != req.size {
        return Err(RpcError::new(
            ErrorCode::InvalidArgument,
            "uploaded bytes do not match the declared sha256",
        ));
    }
    Ok(())
}

/// Standard base64 (RFC 4648, padding optional, no whitespace) for inline `blob.put`.
pub fn decode_base64(s: &str) -> Result<Vec<u8>, RpcError> {
    fn val(c: u8) -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    }
    let bad = || {
        RpcError::new(
            ErrorCode::InvalidArgument,
            "data_base64 is not valid base64",
        )
    };
    let bytes = s.trim_end_matches('=').as_bytes();
    if bytes.len() % 4 == 1 || s.len() - bytes.len() > 2 {
        return Err(bad());
    }
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let mut acc = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            acc |= val(c).ok_or_else(bad)? << (18 - 6 * i);
        }
        let n = chunk.len() * 6 / 8;
        out.extend_from_slice(&acc.to_be_bytes()[1..=n]);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

    fn label(size: u64, sha: &str) -> Vec<u8> {
        serde_json::to_vec(&UploadRequest {
            mime: "text/plain".into(),
            size,
            sha256: sha.into(),
            thread_id: None,
        })
        .unwrap()
    }

    #[test]
    fn base64_round_trips_known_vectors() {
        for (enc, dec) in [
            ("", ""),
            ("Zg==", "f"),
            ("Zm8=", "fo"),
            ("Zm9v", "foo"),
            ("Zm9vYg", "foob"),
            ("Zm9vYmE=", "fooba"),
            ("Zm9vYmFy", "foobar"),
        ] {
            assert_eq!(decode_base64(enc).unwrap(), dec.as_bytes(), "{enc}");
        }
        assert_eq!(decode_base64("//8=").unwrap(), vec![0xff, 0xff]);
        assert!(decode_base64("Zm9v!").is_err());
        assert!(decode_base64("Z").is_err());
        assert!(decode_base64("Zg===").is_err());
    }

    #[test]
    fn upload_collects_exactly_the_declared_bytes() {
        let mut ups = Uploads::default();
        ups.open(1, &label(5, HASH)).unwrap();
        assert!(ups.is_upload(1));
        assert_eq!(ups.data(1, &Bytes::from_static(b"he")), Progress::Partial);
        match ups.data(1, &Bytes::from_static(b"llo")) {
            Progress::Complete { bytes, req } => {
                assert_eq!(bytes, b"hello");
                assert_eq!(req.size, 5);
            }
            other => panic!("{other:?}"),
        }
        assert!(!ups.is_upload(1));
    }

    #[test]
    fn upload_refuses_bad_labels_and_overflow() {
        let mut ups = Uploads::default();
        assert!(ups.open(1, b"not json").is_err());
        assert!(ups.open(1, &label(MAX_UPLOAD + 1, HASH)).is_err());
        assert!(ups.open(1, &label(3, "ABC")).is_err());
        ups.open(3, &label(2, HASH)).unwrap();
        assert!(matches!(
            ups.data(3, &Bytes::from_static(b"abc")),
            Progress::Failed(_)
        ));
        assert!(!ups.is_upload(3));
        for ch in 0..MAX_CONCURRENT as u32 {
            ups.open(ch * 2 + 1, &label(1, HASH)).unwrap();
        }
        assert!(ups.open(999, &label(1, HASH)).is_err(), "concurrency cap");
        ups.closed(1);
        assert!(!ups.is_upload(1));
    }

    #[test]
    fn a_mismatched_upload_fails_before_anything_is_stored() {
        let mut ups = Uploads::default();
        ups.open(1, &label(5, HASH)).unwrap();
        match ups.data(1, &Bytes::from_static(b"jello")) {
            Progress::Failed(e) => assert!(e.message.contains("sha256"), "{e:?}"),
            other => panic!("{other:?}"),
        }
        assert!(!ups.is_upload(1));
    }

    #[test]
    fn buffered_bytes_are_capped_per_connection() {
        let mut ups = Uploads::default();
        let half = MAX_BUFFERED_PER_CONN / 2;
        ups.open(1, &label(MAX_UPLOAD.min(half), HASH)).unwrap();
        ups.open(3, &label(MAX_UPLOAD.min(half), HASH)).unwrap();
        assert!(ups.open(5, &label(1, HASH)).is_err(), "byte cap");
        // Closing releases the reservation.
        ups.closed(1);
        ups.open(5, &label(1, HASH)).unwrap();
    }

    #[test]
    fn verify_compares_hash_and_size() {
        let req = UploadRequest {
            mime: "text/plain".into(),
            size: 5,
            sha256: HASH.into(),
            thread_id: None,
        };
        let ok = BlobRef {
            sha256: HASH.into(),
            size: 5,
        };
        assert!(verify(&req, &ok).is_ok());
        assert!(
            verify(
                &req,
                &BlobRef {
                    size: 6,
                    ..ok.clone()
                }
            )
            .is_err()
        );
    }
}
