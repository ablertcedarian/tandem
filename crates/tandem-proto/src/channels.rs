//! The M5 channel plan (SPEC §3, `docs/M5-INTERFACES.md` §1): which L2 channel and scheduler
//! class each L3 message rides, and which messages are secret class (never compressed).
//!
//! Both ends use these classifiers, so the rule lives in one place. They are pure and wasm-safe.
//! The plan applies only when both sides negotiated [`crate::caps::CHANNELS`]; without it every
//! L3 message stays on channel 0, uncompressed (pre-M5 peers).

use crate::msg::{ClientMsg, ServerMsg, ShellChange};
use crate::rpc::{Rpc, RpcOk};

/// Channel 0: implicit, secret class. Hello/Welcome, Goaway, `Enrolled`, every message that
/// [`Rpc::carries_secret`] / [`RpcOk::carries_secret`] marks, and everything on a connection
/// whose principal is `Pending`.
pub const SECRET_CHANNEL: u32 = 0;
/// Channel 1: opened by the daemon right after `Welcome`; RPC calls (client → daemon) and their
/// non-secret replies, knocks.
pub const CONTROL_CHANNEL: u32 = 1;
/// Channel 2: opened by the daemon right after `Welcome`; thread events, deltas, snapshots,
/// resyncs, presence and the shell stream.
pub const EVENTS_CHANNEL: u32 = 2;

/// OPEN labels of the two fixed channels (`OpenParams.label`), so a client can tell them from
/// PTY (label = `ChannelId`) and upload/forward channels (label = JSON) without guessing ids.
pub const CONTROL_LABEL: &str = "tandem.control";
pub const EVENTS_LABEL: &str = "tandem.events";

/// Scheduler class of a message or channel. Order is priority: earlier sends first
/// (SPEC §3: control/secret > approvals+events > PTY > bulk).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ChannelClass {
    /// Channel 0; never compressed.
    Secret,
    /// Channel 1; compressed when `zstd` was negotiated.
    Control,
    /// Channel 2; compressed when `zstd` was negotiated. Approval requests are thread events
    /// (`request.opened`) and keep their order with the rest of the thread here.
    Events,
    /// Per-viewer PTY channels; compressed.
    Pty,
    /// Uploads and port forwards; never compressed (already-compressed payloads).
    Bulk,
}

impl ChannelClass {
    /// Whether frames of this class may carry the COMPRESSED flag.
    pub fn compressible(self) -> bool {
        matches!(self, Self::Control | Self::Events | Self::Pty)
    }

    /// The fixed channel for this class, if it has one.
    pub fn fixed_channel(self) -> Option<u32> {
        match self {
            Self::Secret => Some(SECRET_CHANNEL),
            Self::Control => Some(CONTROL_CHANNEL),
            Self::Events => Some(EVENTS_CHANNEL),
            Self::Pty | Self::Bulk => None,
        }
    }
}

impl Rpc {
    /// The call itself carries secret material (pasted codes, API keys, OAuth callback URLs,
    /// sealed bundles, SAS codes, server headers that may hold tokens): it goes on channel 0.
    pub fn carries_secret(&self) -> bool {
        matches!(
            self,
            Self::AccountSignInComplete { .. }
                | Self::McpSignInComplete { .. }
                | Self::McpSecretSet { .. }
                | Self::McpAdd { .. }
                | Self::McpImportBundle { .. }
                | Self::PairingConfirm { .. }
                | Self::PairingClaim { .. }
                | Self::InviteKnock { .. }
        )
    }

    /// The call's successful reply carries secret material ([`RpcOk::carries_secret`]): the
    /// client sends the call itself on channel 0 too, so the reply comes back on the channel the
    /// call went out on (`docs/M5-INTERFACES.md` §1.2). Every RPC that can answer with a secret
    /// `RpcOk` must be listed here; `tests/golden.rs` checks it against the samples.
    pub fn reply_is_secret(&self) -> bool {
        matches!(
            self,
            Self::AccountSignInStart { .. }
                | Self::McpSignInStart { .. }
                | Self::McpExport { .. }
                | Self::PairingStart { .. }
                | Self::PairingClaim { .. }
                | Self::InviteKnock { .. }
                | Self::InviteCreate { .. }
                | Self::RelayGrant
        )
    }

    /// The call or its reply is secret class: it travels on channel 0.
    pub fn secret_class(&self) -> bool {
        self.carries_secret() || self.reply_is_secret()
    }
}

impl RpcOk {
    /// The reply carries secret material (sign-in codes and URLs, invite and pairing links with
    /// their secret, relay grants, sealed bundles): it goes on channel 0.
    pub fn carries_secret(&self) -> bool {
        match self {
            Self::SignIn { .. }
            | Self::McpBundle { .. }
            | Self::PairingOffer { .. }
            | Self::RelayGrant { .. }
            | Self::Enroll { .. } => true,
            Self::Invite { invite } => invite.link.is_some(),
            _ => false,
        }
    }
}

impl ShellChange {
    /// Sign-in challenges (device codes, URLs) are secret class even on the shell stream.
    pub fn carries_secret(&self) -> bool {
        matches!(self, Self::SignIn { .. })
    }
}

/// The class of a daemon → client message judged by its content alone. Replies are routed by
/// [`reply_class`], which also looks at the call.
pub fn server_class(msg: &ServerMsg) -> ChannelClass {
    match msg {
        ServerMsg::Welcome(_) | ServerMsg::Goaway(_) | ServerMsg::Enrolled(_) => {
            ChannelClass::Secret
        }
        ServerMsg::Ok { result, .. } if result.carries_secret() => ChannelClass::Secret,
        ServerMsg::Ok { .. } | ServerMsg::Err { .. } | ServerMsg::Knock(_) => ChannelClass::Control,
        ServerMsg::Shell { change, .. } if change.carries_secret() => ChannelClass::Secret,
        ServerMsg::Snapshot { .. }
        | ServerMsg::Event(_)
        | ServerMsg::Delta { .. }
        | ServerMsg::Resync { .. }
        | ServerMsg::Shell { .. }
        | ServerMsg::Presence { .. } => ChannelClass::Events,
    }
}

/// The class of a client → daemon message.
pub fn client_class(msg: &ClientMsg) -> ChannelClass {
    match msg {
        ClientMsg::Hello(_) => ChannelClass::Secret,
        ClientMsg::Call { rpc, .. } if rpc.secret_class() => ChannelClass::Secret,
        ClientMsg::Call { .. } => ChannelClass::Control,
    }
}

/// The class of a reply to a call that arrived on `call_class`: a reply goes back on the channel
/// its call came in on (`Ok` and `Err` alike), so a reply to a channel-0 call stays on 0 and a
/// reply to a channel-1 call stays on 1. Clients still match replies by `id` per connection,
/// whatever channel they arrive on (ids are unique per connection). The one exception is
/// defensive: a secret-class result never rides a compressed channel, so if a daemon bug ever
/// answers a channel-1 call with one, it goes on 0 (and the per-connection matching still finds
/// it). [`Rpc::reply_is_secret`] keeps that from happening for every catalogued RPC.
pub fn reply_class(call_class: ChannelClass, reply: &ServerMsg) -> ChannelClass {
    match (call_class, reply) {
        (ChannelClass::Secret, _) => ChannelClass::Secret,
        (_, ServerMsg::Ok { result, .. }) if result.carries_secret() => ChannelClass::Secret,
        _ => ChannelClass::Control,
    }
}

/// Whether a call may be processed when it arrived on a channel of class `arrived`. A call with
/// [`Rpc::carries_secret`] that arrived on a compressed channel has already leaked into the
/// compression context: the daemon answers it `InvalidArgument` (on the same channel) without
/// processing it. Calls whose only secret part is the reply ([`Rpc::reply_is_secret`]) are still
/// processed; their reply goes on channel 0 by [`reply_class`].
pub fn call_allowed_on(arrived: ChannelClass, rpc: &Rpc) -> bool {
    !(rpc.carries_secret() && arrived.compressible())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::*;

    #[test]
    fn secrets_stay_on_channel_zero() {
        let ok = ServerMsg::Ok {
            id: 1,
            result: RpcOk::PairingOffer {
                offer: PairingOffer {
                    pairing_id: PairingId::new(),
                    link: "tandem://pair#x".into(),
                    expires_ms: 1,
                },
            },
        };
        assert_eq!(server_class(&ok), ChannelClass::Secret);
        assert_eq!(
            server_class(&ServerMsg::Ok {
                id: 1,
                result: RpcOk::Ack { seq: None }
            }),
            ChannelClass::Control
        );
        assert_eq!(
            server_class(&ServerMsg::Resync {
                thread_id: ThreadId::new(),
                from_seq: Seq(1)
            }),
            ChannelClass::Events
        );
        let secret_call = ClientMsg::Call {
            id: 1,
            op_id: None,
            rpc: Rpc::McpSecretSet {
                name: "k".into(),
                value: Some("v".into()),
            },
        };
        assert_eq!(client_class(&secret_call), ChannelClass::Secret);
        let err = ServerMsg::Err {
            id: 1,
            error: RpcError::new(ErrorCode::Forbidden, "no"),
        };
        assert_eq!(
            reply_class(ChannelClass::Secret, &err),
            ChannelClass::Secret
        );
        assert_eq!(
            reply_class(ChannelClass::Control, &err),
            ChannelClass::Control
        );
        // A secret result to a channel-1 call is a daemon bug; it still never rides channel 1.
        assert_eq!(
            reply_class(ChannelClass::Control, &ok),
            ChannelClass::Secret
        );
        let start = ClientMsg::Call {
            id: 2,
            op_id: None,
            rpc: Rpc::PairingStart { name_hint: None },
        };
        assert_eq!(client_class(&start), ChannelClass::Secret);
        let set = Rpc::McpSecretSet {
            name: "k".into(),
            value: None,
        };
        assert!(!call_allowed_on(ChannelClass::Control, &set));
        assert!(call_allowed_on(ChannelClass::Secret, &set));
        assert!(call_allowed_on(
            ChannelClass::Control,
            &Rpc::PairingStart { name_hint: None }
        ));
        assert!(!ChannelClass::Secret.compressible());
        assert!(!ChannelClass::Bulk.compressible());
        assert!(ChannelClass::Secret < ChannelClass::Events);
    }
}
