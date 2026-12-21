//! The daemon's outbound relay link (SPEC §10.1): registration, client splices with the Noise
//! responder, content-free push, OAuth redirects. Owner: M5 relay track
//! (`docs/M5-INTERFACES.md` §3). Wire types are in [`tandem_proto::relay`].
//!
//! Shared with the trust track: [`DaemonIdentity`] (the daemon's keys, which trust needs to
//! put `dk` into pairing/invite links and to sign route grants) and [`mint_grant`].

#[cfg(feature = "relay-test-devices")]
pub mod dev_devices;
pub mod keys;
pub mod link;
pub mod push;
pub mod splice;

use std::sync::Arc;

use data_encoding::BASE64URL_NOPAD;
use futures::future::BoxFuture;
use tandem_proto::relay::{GRANT_CONTEXT, GrantClaims, GrantKind};
use tandem_proto::{OpId, Rpc, RpcError, RpcOk};

use crate::daemon::{ConnShared, Daemon};

pub use keys::FileIdentity;

/// Where the keys live: `~/.tandem/keys/daemon.ed25519` and `daemon.x25519`, mode 0600.
pub const KEYS_DIR: &str = "keys";

/// The daemon's long-term identity: [`keys::FileIdentity`] (built in base), loaded once by
/// `serve::open_daemon_on` and available as [`Daemon::identity`]; `daemon_id` replaces the
/// random id in `state/identity.json` (`tandem_proto::relay::daemon_id_for(ed25519_public)`).
pub trait DaemonIdentity: Send + Sync {
    fn daemon_id(&self) -> &str;
    fn ed25519_public(&self) -> [u8; 32];
    /// Ed25519 signature over `message`.
    fn sign(&self, message: &[u8]) -> [u8; 64];
    /// X25519 static public key (the `dk` in links; clients pin it).
    fn x25519_public(&self) -> [u8; 32];
    /// X25519 static private key, for the Noise responder only.
    fn x25519_private(&self) -> [u8; 32];
}

/// Live relay links by daemon id (`relay.status` reads it). One per daemon process; tests that
/// run several daemons in one process key them apart by id.
fn links() -> &'static parking_lot::Mutex<std::collections::HashMap<String, Arc<link::RelayLink>>> {
    static LINKS: std::sync::OnceLock<
        parking_lot::Mutex<std::collections::HashMap<String, Arc<link::RelayLink>>>,
    > = std::sync::OnceLock::new();
    LINKS.get_or_init(Default::default)
}

/// The daemon's relay link, if [`start`] ran.
pub fn link_of(daemon: &Daemon) -> Option<Arc<link::RelayLink>> {
    links().lock().get(&daemon.config().daemon_id).cloned()
}

/// The relay's OAuth redirect for MCP sign-ins (M5 §3.6), while the link is registered.
pub fn oauth_redirect(daemon: &Daemon) -> Option<String> {
    link_of(daemon).and_then(|l| l.oauth_redirect())
}

/// Starts the outbound relay link (`serve.rs`, after the listeners are up; M5 §9). It idles
/// while `relay.enabled` is off or `relay.url` is unset and follows changes to either (and to
/// the registration token) within a couple of seconds. A daemon without keys (in-process
/// tests) has no link.
pub fn start(daemon: &Daemon) {
    let Some(identity) = daemon.identity() else {
        return;
    };
    #[cfg(feature = "relay-test-devices")]
    if let Some(path) = std::env::var_os(dev_devices::ENV) {
        match dev_devices::DevDevices::load(
            std::path::Path::new(&path),
            daemon.config().owner_uid,
            daemon.trust(),
        ) {
            Ok(dev) => {
                tracing::warn!("relay: test devices enabled ({})", dev_devices::ENV);
                daemon.set_trust(Arc::new(dev));
            }
            Err(e) => tracing::warn!(error = %e, "relay: ignoring {}", dev_devices::ENV),
        }
    }
    #[cfg(not(feature = "relay-test-devices"))]
    if std::env::var_os("TANDEM_RELAY_TEST_DEVICES").is_some() {
        tracing::warn!("relay: TANDEM_RELAY_TEST_DEVICES ignored (test builds only)");
    }
    push::start(daemon);
    let link = link::RelayLink::new(identity.daemon_id());
    links()
        .lock()
        .insert(daemon.config().daemon_id.clone(), link.clone());
    tokio::spawn(link::run(daemon.clone(), identity, link));
}

/// The relay track's RPCs (`push.register`, `push.unregister`, `relay.grant`, `relay.status`;
/// `rpc::Route::Relay`), called by `Daemon::dispatch` after `authorize` and the op_id check.
/// Plus `push.resolve` (integration): a notification tap back to its thread.
pub(crate) fn handle(
    daemon: &Daemon,
    conn: &Arc<ConnShared>,
    op_id: Option<OpId>,
    rpc: Rpc,
) -> BoxFuture<'static, Result<RpcOk, RpcError>> {
    let _ = op_id;
    match rpc {
        Rpc::PushRegister {
            platform,
            token,
            environment,
            app_id,
        } => {
            let (daemon, conn) = (daemon.clone(), conn.clone());
            return Box::pin(async move {
                push::register(&daemon, &conn, platform, token, environment, app_id).await
            });
        }
        Rpc::PushUnregister => {
            let (daemon, conn) = (daemon.clone(), conn.clone());
            return Box::pin(async move { push::unregister(&daemon, &conn).await });
        }
        Rpc::NetworkStatus => {
            let daemon = daemon.clone();
            return Box::pin(async move {
                Ok(RpcOk::Network {
                    status: crate::direct::status(&daemon).await,
                })
            });
        }
        _ => {}
    }
    let result = match &rpc {
        Rpc::RelayStatus => Ok(RpcOk::Relay {
            status: link_of(daemon).map_or_else(
                || tandem_proto::RelayStatus {
                    state: tandem_proto::RelayLinkState::Off,
                    url: None,
                    daemon_id: daemon.config().daemon_id.clone(),
                    clients: 0,
                    last_error: None,
                },
                |l| l.status(),
            ),
        }),
        Rpc::RelayGrant => relay_grant(daemon, conn),
        Rpc::PushResolve { opaque } => push::resolve(daemon, conn, opaque),

        _ => Err(RpcError::unimplemented(&rpc)),
    };
    Box::pin(async move { result })
}

/// A fresh device grant for the calling device (it refreshes before its grant expires). Only a
/// device connected over Noise with its device psk has a device id to put in the claims.
fn relay_grant(daemon: &Daemon, conn: &ConnShared) -> Result<RpcOk, RpcError> {
    use tandem_proto::ErrorCode;
    let tandem_wire::PeerInfo::Noise {
        psk: tandem_wire::PskRef::Device(device_id),
        ..
    } = &conn.peer
    else {
        return Err(RpcError::new(
            ErrorCode::InvalidArgument,
            "relay.grant is for enrolled devices connected through the relay",
        ));
    };
    let identity = daemon
        .identity()
        .ok_or_else(|| RpcError::new(ErrorCode::Unavailable, "this daemon has no keys"))?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    // Never outlive the enrollment (a guest key expires with its invite); fail closed when the
    // directory does not know the device (revoked, expired, or no enrollment records).
    let enrollment_expires_ms = daemon.trust().device_expiry(device_id).ok_or_else(|| {
        RpcError::new(
            ErrorCode::Forbidden,
            "this device's enrollment is not known or has ended",
        )
    })?;
    let exp = tandem_proto::relay::device_grant_exp(now, enrollment_expires_ms);
    if exp <= now {
        return Err(RpcError::new(
            ErrorCode::Forbidden,
            "this device's enrollment has ended",
        ));
    }
    let mut nonce = [0u8; 16];
    nonce[..8].copy_from_slice(&link::random_u64().to_le_bytes());
    nonce[8..].copy_from_slice(&link::random_u64().to_le_bytes());
    let grant = mint_grant(&*identity, GrantKind::Device, device_id, exp, nonce);
    Ok(RpcOk::RelayGrant {
        grant,
        expires_ms: exp.saturating_mul(1000),
    })
}

/// A route grant: `base64url(json(claims)) "." base64url(sig)`, with the signature over
/// `GRANT_CONTEXT || first part` (`tandem_proto::relay::GrantClaims`).
pub fn mint_grant(
    identity: &dyn DaemonIdentity,
    kind: GrantKind,
    id: &str,
    expires_unix_secs: u64,
    nonce: [u8; 16],
) -> String {
    let claims = GrantClaims {
        v: 1,
        d: identity.daemon_id().to_owned(),
        kind,
        id: id.to_owned(),
        exp: expires_unix_secs,
        n: BASE64URL_NOPAD.encode(&nonce),
    };
    // Serializing a struct of strings and integers cannot fail.
    let json = serde_json::to_vec(&claims).unwrap_or_default();
    let head = BASE64URL_NOPAD.encode(&json);
    let mut signed = Vec::with_capacity(GRANT_CONTEXT.len() + head.len());
    signed.extend_from_slice(GRANT_CONTEXT);
    signed.extend_from_slice(head.as_bytes());
    let sig = identity.sign(&signed);
    format!("{head}.{}", BASE64URL_NOPAD.encode(&sig))
}

/// Splits a grant into its claims and signature bytes without verifying it (the relay verifies
/// with the registered key; the daemon re-checks the claims it gets in OPEN against its own
/// records anyway).
pub fn parse_grant(grant: &str) -> Option<(GrantClaims, Vec<u8>)> {
    let (head, sig) = grant.split_once('.')?;
    let claims = serde_json::from_slice(&BASE64URL_NOPAD.decode(head.as_bytes()).ok()?).ok()?;
    Some((claims, BASE64URL_NOPAD.decode(sig.as_bytes()).ok()?))
}

/// Checks a route grant the way the relay does, against this daemon's own Ed25519 key (the
/// direct listener has no relay in front of it): signature, `d` = this daemon, not expired.
pub fn verify_grant(
    identity: &dyn DaemonIdentity,
    grant: &str,
    now_unix_secs: u64,
) -> Result<GrantClaims, tandem_proto::relay::ConnectRefusal> {
    use ed25519_dalek::{Signature, Verifier, VerifyingKey};
    use tandem_proto::relay::ConnectRefusal;
    if grant.len() > 4096 {
        return Err(ConnectRefusal::BadGrant);
    }
    let (head, _) = grant.split_once('.').ok_or(ConnectRefusal::BadGrant)?;
    let (claims, sig) = parse_grant(grant).ok_or(ConnectRefusal::BadGrant)?;
    let key = VerifyingKey::from_bytes(&identity.ed25519_public())
        .map_err(|_| ConnectRefusal::BadGrant)?;
    let sig = Signature::from_slice(&sig).map_err(|_| ConnectRefusal::BadGrant)?;
    let mut signed = Vec::with_capacity(GRANT_CONTEXT.len() + head.len());
    signed.extend_from_slice(GRANT_CONTEXT);
    signed.extend_from_slice(head.as_bytes());
    key.verify(&signed, &sig)
        .map_err(|_| ConnectRefusal::BadGrant)?;
    if claims.v != 1 || claims.d != identity.daemon_id() {
        return Err(ConnectRefusal::BadGrant);
    }
    if claims.exp <= now_unix_secs {
        return Err(ConnectRefusal::Expired);
    }
    Ok(claims)
}

/// The psk a grant names.
pub fn grant_psk_ref(claims: &GrantClaims) -> tandem_wire::PskRef {
    let id = claims.id.clone();
    match claims.kind {
        GrantKind::Device => tandem_wire::PskRef::Device(id),
        GrantKind::Pairing => tandem_wire::PskRef::Pairing(id),
        GrantKind::Invite => tandem_wire::PskRef::Invite(id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixed;
    impl DaemonIdentity for Fixed {
        fn daemon_id(&self) -> &str {
            "D"
        }
        fn ed25519_public(&self) -> [u8; 32] {
            [1; 32]
        }
        fn sign(&self, _m: &[u8]) -> [u8; 64] {
            [9; 64]
        }
        fn x25519_public(&self) -> [u8; 32] {
            [2; 32]
        }
        fn x25519_private(&self) -> [u8; 32] {
            [3; 32]
        }
    }

    #[test]
    fn grants_round_trip() {
        let g = mint_grant(&Fixed, GrantKind::Invite, "I", 100, [4; 16]);
        let (claims, sig) = parse_grant(&g).unwrap();
        assert_eq!(claims.d, "D");
        assert_eq!(claims.kind, GrantKind::Invite);
        assert_eq!(claims.exp, 100);
        assert_eq!(sig, vec![9; 64]);
    }
}
