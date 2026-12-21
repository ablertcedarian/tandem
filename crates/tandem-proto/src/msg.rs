//! Top-level L3 messages: what a client sends, what the daemon sends.

use serde::{Deserialize, Serialize};
use specta::Type;

use crate::enums::EnrollState;
use crate::event::EventEnvelope;
use crate::id::*;
use crate::model::*;
use crate::principal::{Principal, RoleGrant};
use crate::rpc::{Rpc, RpcError, RpcOk};

/// Protocol revision this build speaks. Bumped on incompatible L3 changes only; additive
/// changes are capability-gated instead.
pub const PROTO_VERSION: u32 = 1;

/// Optional features negotiated in `Hello`/`Welcome` (the intersection applies).
pub mod caps {
    /// Streaming zstd on this connection (SPEC §3).
    pub const ZSTD: &str = "zstd";
    /// MessagePack L3 codec on channels that ask for it.
    pub const MSGPACK: &str = "msgpack";
    /// Screen diffs instead of raw PTY bytes (phones).
    pub const PTY_SCREEN_DIFFS: &str = "pty_screen_diffs";
    /// The M5 channel plan (`crate::channels`): the daemon opens channels 1 and 2 right after
    /// `Welcome`. Without it everything stays on channel 0 (pre-M5 clients).
    pub const CHANNELS: &str = "channels.v1";
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct ResumeCursor {
    pub thread_id: ThreadId,
    pub from_seq: Seq,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct Hello {
    pub proto_min: u32,
    pub proto_max: u32,
    pub client_version: String,
    pub caps: Vec<String>,
    pub device: DeviceInfo,
    /// Subscriptions to restart immediately, saving a round trip per thread on reconnect.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resume: Vec<ResumeCursor>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct Welcome {
    pub proto: u32,
    pub daemon_version: String,
    /// Stable daemon identity (Crockford base32 of its Ed25519 public key).
    pub daemon_id: String,
    pub caps: Vec<String>,
    /// Who this connection authenticated as; bound by the transport, not claimed.
    pub principal: Principal,
    pub roles: Vec<RoleGrant>,
    // ---- direct connections
    /// Every route this daemon can be reached by right now (direct listener addresses, then
    /// the relay). Enrolled clients replace their stored routes with these (M5 §15).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<crate::model::RouteHint>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum GoawayReason {
    UpgradeRequired,
    ShuttingDown,
    Revoked,
    /// Daemon is restarting for an upgrade; reconnect shortly.
    Restarting,
    /// Reconnect now: after `Enrolled` (with the new device psk), or the relay's hourly cut.
    Reconnect,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct Goaway {
    pub reason: GoawayReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_client: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Client → daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMsg {
    Hello(Hello),
    Call {
        /// Per-connection correlation id, echoed in the reply.
        id: u32,
        /// Required for mutations; re-sent unchanged after reconnect so the daemon can dedup.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        op_id: Option<OpId>,
        rpc: Rpc,
    },
}

/// Sidebar stream changes, ordered by the daemon's global sequence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ShellChange {
    /// Full list; sent first after `shell.subscribe`. Partial lists never imply deletion.
    Snapshot {
        threads: Vec<ThreadSummary>,
        projects: Vec<ProjectInfo>,
    },
    ThreadUpsert {
        thread: ThreadSummary,
    },
    ThreadRemoved {
        thread_id: ThreadId,
    },
    ProjectUpsert {
        project: ProjectInfo,
    },
    ProjectRemoved {
        project_id: ProjectId,
    },
    /// Daemon-wide state that would otherwise need polling (SPEC §6, §7): sign-in results and
    /// auth state, usage meters, MCP server status.
    AccountUpsert {
        account: AccountInfo,
    },
    AccountRemoved {
        account_id: AccountId,
    },
    Usage {
        usage: UsageSnapshot,
    },
    /// A sign-in the daemon is running for `account_id` (SPEC §6 "sign-in from any device"):
    /// every owner client sees the URL and code, and whichever answers first with
    /// `account.sign_in_complete` wins. Sent again with the final state.
    SignIn {
        account_id: AccountId,
        challenge: SignInChallenge,
        state: SignInState,
    },
    McpUpsert {
        server: McpServerInfo,
    },
    /// The full set of listening dev-server ports detected for the daemon's terminals and
    /// agents (SPEC §8), offered to clients as forwards; replaces the previous set.
    Forwards {
        forwards: Vec<ForwardInfo>,
    },
    // ---- M5 (owner-only: the projection drops these for every other principal)
    /// A device claimed a pairing; the owner types the code it shows (`pairing.confirm`).
    PairingPending {
        request: PairingRequest,
    },
    /// Confirmed, cancelled or expired.
    PairingResolved {
        pairing_id: PairingId,
        state: EnrollState,
    },
    DeviceUpsert {
        device: DeviceRecord,
    },
    DeviceRemoved {
        device_id: DeviceId,
    },
    Relay {
        status: RelayStatus,
    },
}

/// Daemon → client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMsg {
    Welcome(Welcome),
    Goaway(Goaway),
    Ok {
        id: u32,
        result: RpcOk,
    },
    Err {
        id: u32,
        error: RpcError,
    },
    Snapshot {
        snapshot: ThreadSnapshot,
    },
    /// A committed durable event.
    Event(EventEnvelope),
    /// Live text, published before commit and without a seq. Apply only if `offset` equals the
    /// local length; otherwise fetch `item.text` from the local length.
    Delta {
        thread_id: ThreadId,
        item_id: ItemId,
        #[specta(type = u32)]
        offset: u64,
        text: String,
    },
    /// The subscriber fell too far behind and its backlog was dropped: resubscribe from
    /// `from_seq`.
    Resync {
        thread_id: ThreadId,
        from_seq: Seq,
    },
    Shell {
        #[specta(type = u32)]
        gseq: u64,
        change: ShellChange,
    },
    /// Ephemeral, never persisted; the full peer list each time (small).
    Presence {
        thread_id: ThreadId,
        peers: Vec<PresencePeer>,
    },
    /// Someone used an invite with knock on; the owner answers with `invite.admit`.
    Knock(Knock),
    /// To a pending connection that was just admitted; secret class (channel 0). A
    /// `Goaway{reconnect}` follows (M5).
    Enrolled(Enrollment),
}
