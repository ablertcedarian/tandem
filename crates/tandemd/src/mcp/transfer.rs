//! "Copy MCP servers and tokens to environment X" (SPEC §0, §11.1). MCP sign-ins are per
//! daemon; this moves a daemon's global servers, the secrets their definitions reference and
//! their OAuth tokens to another daemon without anyone in between reading them:
//!
//! 1. the target mints a single-use X25519 key (`mcp.transfer_key`, valid [`KEY_TTL`]);
//! 2. the source (owner only) seals a [`Bundle`] to it (`mcp.export`) with Noise `N` (one-way,
//!    to a known static key: a sealed box), so the client relaying it sees ciphertext only;
//! 3. the target opens it with the pending key (`mcp.import_bundle`) and adds everything.
//!
//! Project-scoped servers do not travel: project ids are per daemon.

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::registry::ServerDef;

/// How long a transfer key waits for its bundle.
pub const KEY_TTL: Duration = Duration::from_secs(600);
const PARAMS: &str = "Noise_N_25519_ChaChaPoly_BLAKE2s";
const PROLOGUE: &[u8] = b"tandem mcp transfer v1";
/// Plaintext per Noise message (the limit is 65535 bytes with its 16-byte tag).
const CHUNK: usize = 60_000;
/// Bundles larger than this are refused (they hold definitions and tokens only).
pub const MAX_BUNDLE: usize = 8 << 20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bundle {
    pub version: u32,
    pub servers: Vec<BundleServer>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleServer {
    pub def: ServerDef,
    /// Secret-store entries the definition references, and its OAuth tokens.
    pub secrets: Vec<(String, String)>,
}

/// The target's pending key.
pub struct PendingKey {
    private: [u8; 32],
    pub public: [u8; 32],
    expires: Instant,
}

impl std::fmt::Debug for PendingKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingKey")
            .field("public", &self.public_text())
            .finish_non_exhaustive()
    }
}

impl PendingKey {
    pub fn generate() -> Result<Self, String> {
        let (private, public) =
            tandem_wire::noise::generate_keypair().map_err(|e| e.to_string())?;
        Ok(Self {
            private,
            public,
            expires: Instant::now() + KEY_TTL,
        })
    }

    pub fn expired(&self) -> bool {
        Instant::now() >= self.expires
    }

    pub fn public_text(&self) -> String {
        data_encoding::BASE32_NOPAD.encode(&self.public)
    }

    pub fn open(&self, sealed: &[u8]) -> Result<Vec<u8>, String> {
        open(&self.private, sealed)
    }
}

impl Drop for PendingKey {
    fn drop(&mut self) {
        self.private = [0; 32];
    }
}

pub fn parse_public(text: &str) -> Result<[u8; 32], String> {
    data_encoding::BASE32_NOPAD
        .decode(text.trim().as_bytes())
        .ok()
        .and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
        .ok_or_else(|| "public_key is not a tandem transfer key".to_owned())
}

fn params() -> snow::params::NoiseParams {
    PARAMS.parse().expect("valid Noise parameters")
}

/// Seals `plaintext` to `recipient`: a length-prefixed Noise `N` handshake message carrying the
/// first chunk, then one transport message per further chunk.
pub fn seal(recipient: &[u8; 32], plaintext: &[u8]) -> Result<Vec<u8>, String> {
    let e = |e: snow::Error| e.to_string();
    let mut hs = snow::Builder::new(params())
        .remote_public_key(recipient)
        .map_err(e)?
        .prologue(PROLOGUE)
        .map_err(e)?
        .build_initiator()
        .map_err(e)?;
    let mut chunks = plaintext.chunks(CHUNK);
    let mut out = Vec::with_capacity(plaintext.len() + 128);
    let mut buf = vec![0u8; 65_535];
    let first = chunks.next().unwrap_or(&[]);
    let n = hs.write_message(first, &mut buf).map_err(e)?;
    push_frame(&mut out, &buf[..n]);
    let mut t = hs.into_transport_mode().map_err(e)?;
    for c in chunks {
        let n = t.write_message(c, &mut buf).map_err(e)?;
        push_frame(&mut out, &buf[..n]);
    }
    Ok(out)
}

fn push_frame(out: &mut Vec<u8>, frame: &[u8]) {
    out.extend_from_slice(&(frame.len() as u32).to_be_bytes());
    out.extend_from_slice(frame);
}

fn frames(mut sealed: &[u8]) -> Result<Vec<&[u8]>, String> {
    let mut out = Vec::new();
    while !sealed.is_empty() {
        let (len, rest) = sealed.split_at_checked(4).ok_or("truncated bundle")?;
        let len = u32::from_be_bytes(len.try_into().expect("4 bytes")) as usize;
        let (frame, rest) = rest.split_at_checked(len).ok_or("truncated bundle")?;
        out.push(frame);
        sealed = rest;
    }
    Ok(out)
}

pub fn open(private: &[u8; 32], sealed: &[u8]) -> Result<Vec<u8>, String> {
    let bad = |_: snow::Error| "the bundle was not sealed to this daemon's transfer key".to_owned();
    let frames = frames(sealed)?;
    let (first, rest) = frames.split_first().ok_or("empty bundle")?;
    let mut hs = snow::Builder::new(params())
        .local_private_key(private)
        .map_err(bad)?
        .prologue(PROLOGUE)
        .map_err(bad)?
        .build_responder()
        .map_err(bad)?;
    let mut buf = vec![0u8; 65_535];
    let mut out = Vec::new();
    let n = hs.read_message(first, &mut buf).map_err(bad)?;
    out.extend_from_slice(&buf[..n]);
    let mut t = hs.into_transport_mode().map_err(bad)?;
    for f in rest {
        let n = t.read_message(f, &mut buf).map_err(bad)?;
        out.extend_from_slice(&buf[..n]);
        if out.len() > MAX_BUNDLE {
            return Err("bundle too large".into());
        }
    }
    Ok(out)
}

/// `${secret:KEY}` references in `value`.
pub fn secret_refs(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = value;
    while let Some(i) = rest.find("${secret:") {
        let after = &rest[i + 9..];
        let Some(end) = after.find('}') else { break };
        out.push(after[..end].to_owned());
        rest = &after[end + 1..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_target_key_opens_a_bundle() {
        let target = PendingKey::generate().unwrap();
        let other = PendingKey::generate().unwrap();
        let big: Vec<u8> = (0..150_000u32).map(|i| (i % 251) as u8).collect();
        for plain in [&b""[..], b"tokens", &big] {
            let sealed = seal(&target.public, plain).unwrap();
            assert_eq!(target.open(&sealed).unwrap(), plain);
            assert!(other.open(&sealed).is_err());
        }
        let mut sealed = seal(&target.public, b"tokens").unwrap();
        let last = sealed.len() - 1;
        sealed[last] ^= 1;
        assert!(target.open(&sealed).is_err(), "tampering is detected");
        assert!(target.open(&sealed[..10]).is_err());
        let text = target.public_text();
        assert_eq!(parse_public(&text).unwrap(), target.public);
        assert!(parse_public("nope").is_err());
        assert!(!target.expired());
    }

    #[test]
    fn finds_secret_references() {
        assert_eq!(
            secret_refs("Bearer ${secret:mcp/global/gh/header/Authorization} and ${HOME}"),
            ["mcp/global/gh/header/Authorization"]
        );
        assert!(secret_refs("plain").is_empty());
    }
}
