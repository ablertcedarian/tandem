//! The single authorization choke point (SPEC §10.3). Every RPC passes through [`authorize`]
//! before its handler runs; clients check only for UX.
//!
//! M5 (`docs/M5-INTERFACES.md` §5): the trust track owns the body of [`authorize`] and the
//! `PeerInfo::Noise` arm of [`resolve_principal`] (through [`crate::trust`]); the sandbox track
//! owns the `PeerInfo::Unix` ancestry check (through [`crate::sandbox`]).

use std::collections::HashMap;

use tandem_proto::{
    ActionCategory, ErrorCode, Principal, PrincipalId, PrincipalKind, Role, RpcError,
    ShareSettings, ThreadId,
};
use tandem_wire::PeerInfo;

use crate::sandbox::SpawnRegistry;
use crate::trust::TrustDirectory;

/// Who may do what on one thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionAcl {
    pub thread_id: ThreadId,
    pub roles: HashMap<PrincipalId, Role>,
    /// Owner switches for the session (M5): `pty_view` adds `TerminalRead` for its members.
    pub share: ShareSettings,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AuthError {
    #[error("{principal:?} may not perform {category:?}")]
    Forbidden {
        principal: PrincipalKind,
        category: ActionCategory,
    },
}

impl From<AuthError> for RpcError {
    fn from(e: AuthError) -> Self {
        RpcError::new(ErrorCode::Forbidden, e.to_string())
    }
}

/// The policy (SPEC §10.3, `docs/M5-INTERFACES.md` §5):
///
/// - Owner and owner devices: everything.
/// - Pending (psk-proven, not enrolled): `Enroll` only.
/// - Member and guest: on a thread (`session` is `Some`), what their role there allows
///   ([`ActionCategory::allowed_for`]), never owner-only categories, `TerminalRead` only when
///   the owner turned on `share.pty_view`, never `TerminalWrite`; daemon-wide (`None`), only
///   `Read` (the dispatcher filters lists to their sessions) and `OwnDevice`.
/// - Agent and System: nothing.
pub fn authorize(
    principal: &Principal,
    session: Option<&SessionAcl>,
    category: ActionCategory,
) -> Result<(), AuthError> {
    let allowed = match principal.kind {
        PrincipalKind::Owner | PrincipalKind::OwnerDevice => true,
        PrincipalKind::Pending => category == ActionCategory::Enroll,
        PrincipalKind::Member | PrincipalKind::Guest => match session {
            None => matches!(category, ActionCategory::Read | ActionCategory::OwnDevice),
            Some(acl) => match acl.roles.get(&principal.id) {
                None => false,
                Some(_) if category.owner_only() || category == ActionCategory::Enroll => false,
                Some(_) if category == ActionCategory::TerminalWrite => false,
                Some(_) if category == ActionCategory::TerminalRead => acl.share.pty_view,
                Some(role) => category.allowed_for(*role),
            },
        },
        PrincipalKind::Agent | PrincipalKind::System => false,
    };
    if allowed {
        Ok(())
    } else {
        Err(AuthError::Forbidden {
            principal: principal.kind,
            category,
        })
    }
}

/// Maps a transport peer to the principal the connection acts as. The unix socket trusts only
/// the daemon's own uid; ssh stdio already authenticated the uid; relay peers are mapped from
/// their Noise static key elsewhere and get `None` here.
pub fn principal_for_peer(peer: &PeerInfo, owner_uid: u32, owner: &Principal) -> Option<Principal> {
    match peer {
        PeerInfo::Unix { uid, .. } if *uid == owner_uid => Some(owner.clone()),
        PeerInfo::Unix { .. } | PeerInfo::Relay | PeerInfo::Noise { .. } => None,
        PeerInfo::Stdio | PeerInfo::DevWebSocket { .. } | PeerInfo::Memory => Some(owner.clone()),
    }
}

/// What [`resolve_principal`] consults besides the peer itself.
#[derive(Clone, Copy)]
pub struct PeerContext<'a> {
    pub owner_uid: u32,
    pub owner: &'a Principal,
    /// Harness process trees (M5 sandbox track): a unix peer descending from one is downgraded.
    pub spawns: &'a dyn SpawnRegistry,
    /// Enrolled devices, pending pairings and invites (M5 trust track).
    pub trust: &'a dyn TrustDirectory,
}

impl std::fmt::Debug for PeerContext<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerContext")
            .field("owner_uid", &self.owner_uid)
            .finish_non_exhaustive()
    }
}

/// M5's peer → principal mapping, called by `Daemon::serve` for every connection.
///
/// - `Unix` with the owner's uid: [`crate::sandbox::principal_for_unix_peer`] decides (owner, or
///   a no-privilege `Agent` principal when the peer descends from a registered harness spawn).
/// - `Noise`: [`TrustDirectory::principal_for_noise`] (enrolled device, pending pairing or
///   invite); `None` refuses the connection.
/// - Everything else as [`principal_for_peer`].
pub fn resolve_principal(peer: &PeerInfo, ctx: &PeerContext<'_>) -> Option<Principal> {
    match peer {
        PeerInfo::Unix { uid, pid, .. } if *uid == ctx.owner_uid => {
            crate::sandbox::principal_for_unix_peer(*pid, ctx.owner, ctx.spawns)
        }
        PeerInfo::Noise {
            remote_static,
            psk,
            handshake_hash,
            route,
        } => ctx
            .trust
            .principal_for_noise(remote_static, psk, handshake_hash, route),
        other => principal_for_peer(other, ctx.owner_uid, ctx.owner),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn principal(kind: PrincipalKind) -> Principal {
        Principal {
            id: PrincipalId::new(),
            kind,
            name: "p".into(),
        }
    }

    #[test]
    fn owners_may_everything_and_strangers_nothing() {
        let owner = principal(PrincipalKind::Owner);
        let device = principal(PrincipalKind::OwnerDevice);
        let guest = principal(PrincipalKind::Guest);
        let agent = principal(PrincipalKind::Agent);
        for c in [
            ActionCategory::Read,
            ActionCategory::Select,
            ActionCategory::TerminalWrite,
        ] {
            assert!(authorize(&owner, None, c).is_ok());
            assert!(authorize(&device, None, c).is_ok());
            assert!(authorize(&agent, None, c).is_err());
        }
        assert_eq!(
            authorize(&guest, None, ActionCategory::Select),
            Err(AuthError::Forbidden {
                principal: PrincipalKind::Guest,
                category: ActionCategory::Select
            })
        );
        let err: RpcError = authorize(&guest, None, ActionCategory::Prompt)
            .unwrap_err()
            .into();
        assert_eq!(err.code, ErrorCode::Forbidden);
    }

    fn acl(p: &Principal, role: Role, pty_view: bool) -> SessionAcl {
        SessionAcl {
            thread_id: ThreadId::new(),
            roles: HashMap::from([(p.id, role)]),
            share: ShareSettings { pty_view },
        }
    }

    #[test]
    fn members_get_their_role_on_their_thread_only() {
        use ActionCategory as C;
        let m = principal(PrincipalKind::Member);
        let other = principal(PrincipalKind::Member);
        let driver = acl(&m, Role::Driver, false);
        for c in [
            C::Read,
            C::Presence,
            C::Comment,
            C::Prompt,
            C::Control,
            C::AnswerInput,
        ] {
            assert!(authorize(&m, Some(&driver), c).is_ok(), "{c:?}");
            assert!(
                authorize(&other, Some(&driver), c).is_err(),
                "not a member: {c:?}"
            );
        }
        for c in [
            C::Approve,
            C::ThreadManage,
            C::Select,
            C::Members,
            C::TerminalRead,
            C::TerminalWrite,
            C::GitWrite,
            C::Enroll,
            C::Mcp,
        ] {
            assert!(authorize(&m, Some(&driver), c).is_err(), "{c:?}");
        }
        let viewer = acl(&m, Role::Viewer, true);
        assert!(
            authorize(&m, Some(&viewer), C::TerminalRead).is_ok(),
            "pty_view on"
        );
        assert!(authorize(&m, Some(&viewer), C::TerminalWrite).is_err());
        assert!(authorize(&m, Some(&viewer), C::Prompt).is_err());
        let approver = acl(&m, Role::Approver, false);
        assert!(authorize(&m, Some(&approver), C::Approve).is_ok());
        assert!(authorize(&m, Some(&approver), C::Prompt).is_err());
        // Daemon-wide: filtered reads and the own device only.
        assert!(authorize(&m, None, C::Read).is_ok());
        assert!(authorize(&m, None, C::OwnDevice).is_ok());
        for c in [
            C::SettingsRead,
            C::TerminalRead,
            C::Prompt,
            C::Devices,
            C::Audit,
        ] {
            assert!(authorize(&m, None, c).is_err(), "{c:?}");
        }
    }

    #[test]
    fn pending_may_only_enroll() {
        let p = principal(PrincipalKind::Pending);
        assert!(authorize(&p, None, ActionCategory::Enroll).is_ok());
        assert!(authorize(&p, None, ActionCategory::Read).is_err());
        assert!(authorize(&p, Some(&acl(&p, Role::Driver, true)), ActionCategory::Read).is_err());
        let g = principal(PrincipalKind::Guest);
        assert!(authorize(&g, None, ActionCategory::Enroll).is_err());
    }

    #[test]
    fn peers_map_to_principals() {
        let owner = principal(PrincipalKind::Owner);
        let me = PeerInfo::Unix {
            uid: 1001,
            gid: 1001,
            pid: Some(1),
        };
        let other = PeerInfo::Unix {
            uid: 0,
            gid: 0,
            pid: Some(1),
        };
        assert_eq!(principal_for_peer(&me, 1001, &owner), Some(owner.clone()));
        assert_eq!(principal_for_peer(&other, 1001, &owner), None);
        assert_eq!(principal_for_peer(&PeerInfo::Relay, 1001, &owner), None);
        let ctx = PeerContext {
            owner_uid: 1001,
            owner: &owner,
            spawns: &crate::sandbox::NoSpawns,
            trust: &crate::trust::NoTrust,
        };
        assert_eq!(resolve_principal(&me, &ctx), Some(owner.clone()));
        assert_eq!(resolve_principal(&other, &ctx), None);
        let noise = PeerInfo::Noise {
            remote_static: [1; 32],
            psk: tandem_wire::PskRef::Device("D".into()),
            handshake_hash: vec![0; 32],
            route: "relay.example".into(),
        };
        assert_eq!(
            resolve_principal(&noise, &ctx),
            None,
            "no trust directory yet"
        );
        assert_eq!(
            principal_for_peer(&PeerInfo::Stdio, 1001, &owner),
            Some(owner)
        );
    }
}
