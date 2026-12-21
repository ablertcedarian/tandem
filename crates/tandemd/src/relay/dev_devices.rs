//! Test-only stand-in for enrolled owner devices, so the relay path can be exercised end to end
//! against the real `tandemd serve` before the trust track's pairing lands
//! (`docs/M5-INTERFACES.md` §12: relay merges after trust; until then [`crate::trust::NoTrust`]
//! knows no Noise peer and refuses every handshake).
//!
//! Compiled only with the non-default `relay-test-devices` cargo feature (tandemd's own
//! dev-dependency on itself turns it on for `cargo test`; release and plain builds do not have
//! it), then enabled by `TANDEM_RELAY_TEST_DEVICES=<path>`, a JSON file that must be owned by
//! the daemon's user and not readable by group or others (it holds device secrets). Each entry
//! is an owner device: `{"device_id", "name", "secret": b64url(32), "static_pub": b64url(32),
//! "expires_ms"?: u64}`. Nothing is written to the store: the overlay exists only while the
//! process runs with the variable set.
//! The overlay answers `psk_for(Device(id))` and `principal_for_noise` for those devices and
//! delegates everything else to the directory it wraps, so it composes with the real one.

use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;

use data_encoding::BASE64URL_NOPAD;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tandem_proto::{Principal, PrincipalId, PrincipalKind, ThreadId, TurnCap};
use tandem_wire::{PskRef, derive_psk};

use crate::auth::SessionAcl;
use crate::trust::TrustDirectory;

pub const ENV: &str = "TANDEM_RELAY_TEST_DEVICES";

#[derive(Deserialize)]
struct File {
    devices: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    device_id: String,
    name: String,
    secret: String,
    static_pub: String,
    #[serde(default)]
    expires_ms: Option<u64>,
}

struct Device {
    name: String,
    secret: [u8; 32],
    static_pub: [u8; 32],
    expires_ms: Option<u64>,
}

pub struct DevDevices {
    devices: HashMap<String, Device>,
    inner: Arc<dyn TrustDirectory>,
}

impl std::fmt::Debug for DevDevices {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DevDevices")
            .field("devices", &self.devices.len())
            .finish_non_exhaustive()
    }
}

fn key32(s: &str) -> anyhow::Result<[u8; 32]> {
    BASE64URL_NOPAD
        .decode(s.as_bytes())?
        .try_into()
        .map_err(|_| anyhow::anyhow!("expected 32 bytes"))
}

impl DevDevices {
    /// Loads `path` and wraps `inner`.
    pub fn load(
        path: &Path,
        owner_uid: u32,
        inner: Arc<dyn TrustDirectory>,
    ) -> anyhow::Result<Self> {
        let meta = std::fs::metadata(path)?;
        anyhow::ensure!(meta.uid() == owner_uid, "not owned by the daemon's user");
        anyhow::ensure!(meta.mode() & 0o077 == 0, "readable by group or others");
        let file: File = serde_json::from_slice(&std::fs::read(path)?)?;
        let mut devices = HashMap::new();
        for e in file.devices {
            devices.insert(
                e.device_id,
                Device {
                    name: e.name,
                    secret: key32(&e.secret)?,
                    static_pub: key32(&e.static_pub)?,
                    expires_ms: e.expires_ms,
                },
            );
        }
        Ok(Self { devices, inner })
    }

    fn principal_id(device_id: &str) -> PrincipalId {
        let d = Sha256::digest(device_id.as_bytes());
        let mut rand = [0u8; 10];
        rand.copy_from_slice(&d[..10]);
        PrincipalId::from_parts(1, rand)
    }
}

impl TrustDirectory for DevDevices {
    fn psk_for(&self, psk: &PskRef) -> Option<[u8; 32]> {
        if let PskRef::Device(id) = psk
            && let Some(d) = self.devices.get(id)
        {
            return Some(derive_psk(&d.secret, psk));
        }
        self.inner.psk_for(psk)
    }

    fn principal_for_noise(
        &self,
        remote_static: &[u8; 32],
        psk: &PskRef,
        handshake_hash: &[u8],
        route: &str,
    ) -> Option<Principal> {
        if let PskRef::Device(id) = psk
            && let Some(d) = self.devices.get(id)
        {
            // The psk proved the secret; the static key must be the enrolled one.
            return (d.static_pub == *remote_static).then(|| Principal {
                id: Self::principal_id(id),
                kind: PrincipalKind::OwnerDevice,
                name: d.name.clone(),
            });
        }
        self.inner
            .principal_for_noise(remote_static, psk, handshake_hash, route)
    }

    fn acl(&self, thread_id: ThreadId) -> Option<SessionAcl> {
        self.inner.acl(thread_id)
    }

    fn turn_cap(&self, principal: PrincipalId, thread_id: ThreadId) -> Option<TurnCap> {
        self.inner.turn_cap(principal, thread_id)
    }

    fn device_expiry(&self, device_id: &str) -> Option<Option<u64>> {
        match self.devices.get(device_id) {
            Some(d) => Some(d.expires_ms),
            None => self.inner.device_expiry(device_id),
        }
    }

    fn concrete(&self) -> Option<&crate::trust::Trust> {
        self.inner.concrete()
    }
}
