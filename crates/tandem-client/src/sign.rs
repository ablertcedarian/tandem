//! Signed daemon binaries (SPEC §9, §11.5).
//!
//! Every `tandemd` the app may upload ships with a minisign signature whose **trusted comment**
//! (covered by minisign's global signature) names what the file is:
//! `tandemd version=<v> target=<triple> sha256=<hex>`. The app verifies the signature against
//! the key pinned at build time ([`PINNED_PUBLIC_KEY`]) before anything leaves the Mac, then the
//! remote bootstrap checks the SHA-256 and `tandemd --version` of what arrived (and runs
//! `minisign -V` itself only when the remote happens to have it) before executing it. The
//! binding checks are the local signature verification and the remote SHA-256 comparison.
//! SPEC §9's release-bucket download fallback is deferred: the app uploads its bundled binary.
//!
//! Key handling is documented in `docs/DESKTOP-RELEASE.md`. `build.rs` picks the pinned key:
//! `TANDEM_MINISIGN_PUBKEY` (release builds), else this developer's own dev key at
//! `~/.config/tandem/tandemd-dev.pub` (the build scripts generate it on first use), else the
//! committed `keys/tandemd-dev.pub`. The desktop app's build script refuses a release-profile
//! build that pins a dev key (local or committed) unless `TANDEM_ALLOW_DEV_KEY=1`.

use sha2::Digest;

/// The public key this build pins (base64 minisign key), chosen by `build.rs`.
pub const PINNED_PUBLIC_KEY: &str = env!("TANDEM_PINNED_PUBKEY");

/// Where [`PINNED_PUBLIC_KEY`] came from: `env` (`TANDEM_MINISIGN_PUBKEY`, the release key),
/// `local` (`~/.config/tandem/tandemd-dev.pub`) or `repo` (the committed development key).
pub const PINNED_KEY_SOURCE: &str = env!("TANDEM_PINNED_PUBKEY_SOURCE");

/// Whether [`PINNED_PUBLIC_KEY`] is a development key (local or committed), not a release key.
pub const USES_DEV_KEY: bool = !matches!(PINNED_KEY_SOURCE.as_bytes(), b"env");

/// What a verified signature vouches for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attested {
    pub version: String,
    pub target: String,
    pub sha256: String,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SignError {
    #[error("bad public key: {0}")]
    PublicKey(String),
    #[error("bad signature file: {0}")]
    Signature(String),
    #[error("signature does not verify: {0}")]
    Invalid(String),
    #[error("trusted comment is not a tandemd attestation: {0:?}")]
    Comment(String),
    #[error("signed {field} is {signed:?}, expected {expected:?}")]
    Mismatch {
        field: &'static str,
        signed: String,
        expected: String,
    },
}

pub fn trusted_comment(a: &Attested) -> String {
    format!(
        "tandemd version={} target={} sha256={}",
        a.version, a.target, a.sha256
    )
}

pub fn parse_trusted_comment(c: &str) -> Result<Attested, SignError> {
    let bad = || SignError::Comment(c.to_string());
    let rest = c.strip_prefix("tandemd ").ok_or_else(bad)?;
    let (mut version, mut target, mut sha) = (None, None, None);
    for part in rest.split(' ') {
        let (k, v) = part.split_once('=').ok_or_else(bad)?;
        let slot = match k {
            "version" => &mut version,
            "target" => &mut target,
            "sha256" => &mut sha,
            _ => return Err(bad()),
        };
        if slot.replace(v.to_string()).is_some() {
            return Err(bad());
        }
    }
    let a = Attested {
        version: version.ok_or_else(bad)?,
        target: target.ok_or_else(bad)?,
        sha256: sha.ok_or_else(bad)?,
    };
    // Everything here ends up in a remote shell command line (quoted) and a path component.
    let safe = |s: &str, extra: &str| {
        !s.is_empty()
            && s.len() <= 128
            && s.chars()
                .all(|ch| ch.is_ascii_alphanumeric() || extra.contains(ch))
    };
    if !safe(&a.version, ".+-") || a.version.starts_with('.') {
        return Err(bad());
    }
    if !safe(&a.target, "_-") {
        return Err(bad());
    }
    if a.sha256.len() != 64
        || !a
            .sha256
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(bad());
    }
    Ok(a)
}

/// Verifies `sig_text` over `file` with `public_key` and returns the attestation, after checking
/// that its hash matches the bytes.
pub fn verify(public_key: &str, file: &[u8], sig_text: &str) -> Result<Attested, SignError> {
    let pk = minisign_verify::PublicKey::from_base64(public_key.trim())
        .or_else(|_| minisign_verify::PublicKey::decode(public_key.trim()))
        .map_err(|e| SignError::PublicKey(e.to_string()))?;
    let sig = minisign_verify::Signature::decode(sig_text)
        .map_err(|e| SignError::Signature(e.to_string()))?;
    pk.verify(file, &sig, false)
        .map_err(|e| SignError::Invalid(e.to_string()))?;
    let a = parse_trusted_comment(sig.trusted_comment())?;
    let actual = crate::hex(&sha2::Sha256::digest(file));
    if actual != a.sha256 {
        return Err(SignError::Mismatch {
            field: "sha256",
            signed: a.sha256,
            expected: actual,
        });
    }
    Ok(a)
}

/// Signs `file` (developer tooling and tests; release signing may use the `minisign` CLI with
/// the same trusted comment).
pub fn sign(
    secret_key_box: &str,
    file: &[u8],
    version: &str,
    target: &str,
) -> Result<String, String> {
    let sk_box = minisign::SecretKeyBox::from_string(secret_key_box).map_err(|e| e.to_string())?;
    let sk = sk_box
        .into_unencrypted_secret_key()
        .map_err(|e| e.to_string())?;
    let pk = minisign::PublicKey::from_secret_key(&sk).map_err(|e| e.to_string())?;
    let a = Attested {
        version: version.into(),
        target: target.into(),
        sha256: crate::hex(&sha2::Sha256::digest(file)),
    };
    let comment = trusted_comment(&a);
    parse_trusted_comment(&comment).map_err(|e| e.to_string())?;
    let sig = minisign::sign(
        Some(&pk),
        &sk,
        std::io::Cursor::new(file),
        Some(&comment),
        Some("tandemd signature"),
    )
    .map_err(|e| e.to_string())?;
    Ok(sig.into_string())
}

/// The public key (base64) of an unencrypted secret key box.
pub fn public_key_of(secret_key_box: &str) -> Result<String, String> {
    let sk = minisign::SecretKeyBox::from_string(secret_key_box)
        .map_err(|e| e.to_string())?
        .into_unencrypted_secret_key()
        .map_err(|e| e.to_string())?;
    let pk = minisign::PublicKey::from_secret_key(&sk).map_err(|e| e.to_string())?;
    Ok(pk.to_base64())
}

/// A new unencrypted key pair: (secret key box, public key base64).
pub fn generate_keypair() -> Result<(String, String), String> {
    let kp = minisign::KeyPair::generate_unencrypted_keypair().map_err(|e| e.to_string())?;
    let sk = kp
        .sk
        .to_box(Some("tandemd signing key"))
        .map_err(|e| e.to_string())?
        .into_string();
    Ok((sk, kp.pk.to_base64()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_then_verify_and_reject_tampering() {
        let (sk, pk) = generate_keypair().unwrap();
        let bin = b"\x7fELF pretend daemon".to_vec();
        let sig = sign(&sk, &bin, "0.0.1", "x86_64-unknown-linux-musl").unwrap();
        let a = verify(&pk, &bin, &sig).unwrap();
        assert_eq!(a.version, "0.0.1");
        assert_eq!(a.target, "x86_64-unknown-linux-musl");

        let mut tampered = bin.clone();
        tampered[1] ^= 1;
        assert!(matches!(
            verify(&pk, &tampered, &sig),
            Err(SignError::Invalid(_))
        ));
        assert_eq!(public_key_of(&sk).unwrap(), pk);
        let (_, other_pk) = generate_keypair().unwrap();
        assert!(verify(&other_pk, &bin, &sig).is_err());

        // Editing the trusted comment breaks the global signature.
        let forged = sig.replace("version=0.0.1", "version=9.9.9");
        assert!(matches!(
            verify(&pk, &bin, &forged),
            Err(SignError::Invalid(_))
        ));
    }

    #[test]
    fn trusted_comments_are_strict() {
        let a = Attested {
            version: "1.2.3-rc.1".into(),
            target: "aarch64-apple-darwin".into(),
            sha256: "ab".repeat(32),
        };
        assert_eq!(parse_trusted_comment(&trusted_comment(&a)).unwrap(), a);
        for bad in [
            "timestamp:123",
            "tandemd version=1 target=x",
            "tandemd version=1 target=x sha256=zz",
            &format!("tandemd version=$(id) target=x sha256={}", "a".repeat(64)),
            &format!("tandemd version=../x target=x sha256={}", "a".repeat(64)),
            &format!(
                "tandemd version=1 version=2 target=x sha256={}",
                "a".repeat(64)
            ),
            &format!(
                "tandemd version=1 target=x sha256={} extra=1",
                "a".repeat(64)
            ),
        ] {
            assert!(parse_trusted_comment(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn pinned_key_parses() {
        minisign_verify::PublicKey::from_base64(PINNED_PUBLIC_KEY.trim())
            .or_else(|_| minisign_verify::PublicKey::decode(PINNED_PUBLIC_KEY.trim()))
            .unwrap();
    }
}
