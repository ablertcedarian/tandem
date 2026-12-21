//! The daemon's long-term keys on disk (`docs/M5-INTERFACES.md` §2): `~/.tandem/keys/` (0700)
//! with `daemon.ed25519` (32-byte Ed25519 seed: relay registration, route grants) and
//! `daemon.x25519` (32-byte X25519 private key: the Noise static), both 0600. Built in
//! `m5-base` so the trust track (links, grants) and the relay track (registration, Noise) share
//! one identity from the start.

use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use ed25519_dalek::{Signer, SigningKey};

use super::DaemonIdentity;

pub const ED25519_FILE: &str = "daemon.ed25519";
pub const X25519_FILE: &str = "daemon.x25519";

/// [`DaemonIdentity`] backed by the two key files.
pub struct FileIdentity {
    daemon_id: String,
    ed25519: SigningKey,
    x25519_private: [u8; 32],
    x25519_public: [u8; 32],
}

impl std::fmt::Debug for FileIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileIdentity")
            .field("daemon_id", &self.daemon_id)
            .finish_non_exhaustive()
    }
}

impl FileIdentity {
    /// Loads the keys in `dir`, creating any that are missing. Refuses key files that are not
    /// 32 bytes or that group/others can read (like ssh does), rather than using a possibly
    /// leaked key.
    pub fn load_or_create(dir: &Path) -> anyhow::Result<Self> {
        std::fs::create_dir_all(dir).with_context(|| dir.display().to_string())?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .with_context(|| dir.display().to_string())?;
        let seed = load_or_create_key(&dir.join(ED25519_FILE))?;
        let x25519_private = load_or_create_key(&dir.join(X25519_FILE))?;
        let ed25519 = SigningKey::from_bytes(&seed);
        let x25519_public = tandem_wire::noise::x25519_public(&x25519_private)?;
        let daemon_id = tandem_proto::relay::daemon_id_for(&ed25519.verifying_key().to_bytes());
        Ok(Self {
            daemon_id,
            ed25519,
            x25519_private,
            x25519_public,
        })
    }
}

impl DaemonIdentity for FileIdentity {
    fn daemon_id(&self) -> &str {
        &self.daemon_id
    }

    fn ed25519_public(&self) -> [u8; 32] {
        self.ed25519.verifying_key().to_bytes()
    }

    fn sign(&self, message: &[u8]) -> [u8; 64] {
        self.ed25519.sign(message).to_bytes()
    }

    fn x25519_public(&self) -> [u8; 32] {
        self.x25519_public
    }

    fn x25519_private(&self) -> [u8; 32] {
        self.x25519_private
    }
}

fn load_or_create_key(path: &PathBuf) -> anyhow::Result<[u8; 32]> {
    match std::fs::File::open(path) {
        Ok(mut f) => {
            let mode = f.metadata()?.permissions().mode();
            if mode & 0o077 != 0 {
                bail!(
                    "{} is readable by others (mode {:o}); fix with chmod 600 or delete it to \
                     make a new identity",
                    path.display(),
                    mode & 0o777
                );
            }
            let mut buf = Vec::with_capacity(33);
            Read::by_ref(&mut f).take(33).read_to_end(&mut buf)?;
            buf.as_slice()
                .try_into()
                .map_err(|_| anyhow::anyhow!("{} is not a 32-byte key", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let mut key = [0u8; 32];
            std::fs::File::open("/dev/urandom")?.read_exact(&mut key)?;
            // create_new: two daemons racing to create the key cannot both win.
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
                .with_context(|| path.display().to_string())?;
            f.write_all(&key)?;
            f.sync_all()?;
            Ok(key)
        }
        Err(e) => Err(e).with_context(|| path.display().to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signature, Verifier, VerifyingKey};

    #[test]
    fn keys_are_created_once_private_and_stable() {
        let dir = tempfile::tempdir().unwrap();
        let keys = dir.path().join("keys");
        let a = FileIdentity::load_or_create(&keys).unwrap();
        let b = FileIdentity::load_or_create(&keys).unwrap();
        assert_eq!(a.daemon_id(), b.daemon_id());
        assert_eq!(a.daemon_id().len(), 26);
        assert_eq!(a.x25519_public(), b.x25519_public());
        assert_eq!(
            a.daemon_id(),
            tandem_proto::relay::daemon_id_for(&a.ed25519_public())
        );
        for f in [ED25519_FILE, X25519_FILE] {
            let mode = std::fs::metadata(keys.join(f))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "{f}");
        }
        let mode = std::fs::metadata(&keys).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        let sig = Signature::from_bytes(&a.sign(b"m"));
        VerifyingKey::from_bytes(&a.ed25519_public())
            .unwrap()
            .verify(b"m", &sig)
            .unwrap();
        assert!(!format!("{a:?}").contains(&format!("{:?}", a.x25519_private())));
    }

    #[test]
    fn refuses_loose_or_short_key_files() {
        let dir = tempfile::tempdir().unwrap();
        let keys = dir.path().join("keys");
        FileIdentity::load_or_create(&keys).unwrap();
        let ed = keys.join(ED25519_FILE);
        std::fs::set_permissions(&ed, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(FileIdentity::load_or_create(&keys).is_err());
        std::fs::set_permissions(&ed, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(&ed, [1u8; 31]).unwrap();
        assert!(FileIdentity::load_or_create(&keys).is_err());
    }
}
