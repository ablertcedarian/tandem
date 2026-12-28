//! Where each RPC goes. [`crate::daemon::Daemon::dispatch`] authorizes every call first, then
//! routes by [`route`]. Calls of later milestones are planned stubs that answer
//! `Unimplemented` without touching any state.

use tandem_proto::Rpc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// Subscription plumbing handled by the thread actor outside `decide`.
    Stream,
    /// Decided by the thread's actor.
    Actor,
    /// Handled by the daemon without loading a thread.
    Daemon,
    /// Handled by the relay track (`crate::relay::handle`): `push.*`, `relay.*`.
    Relay,
    // ---- M5 trust
    /// Handled by the trust track (`crate::trust::handle`): pairing, devices, invites, members,
    /// sharing switches, presence, audit.
    Trust,
    /// Pull requests through `gh` (`crate::pr::handle`): `pr.*`.
    Pr,
    /// In the catalog, not built yet.
    Planned,
}

pub fn route(rpc: &Rpc) -> Route {
    match rpc {
        Rpc::Subscribe { .. } | Rpc::Unsubscribe { .. } | Rpc::ItemText { .. } => Route::Stream,
        Rpc::ThreadRename { .. }
        | Rpc::ThreadPin { .. }
        | Rpc::ThreadArchive { .. }
        | Rpc::ThreadDelete { .. }
        | Rpc::ThreadClearTaint { .. }
        | Rpc::ThreadSelect { .. }
        | Rpc::TurnSend { .. }
        | Rpc::TurnSteer { .. }
        | Rpc::TurnStop { .. }
        | Rpc::TaskStop { .. }
        | Rpc::CommandList { .. }
        | Rpc::QueueEdit { .. }
        | Rpc::QueueRemove { .. }
        | Rpc::QueueReorder { .. }
        | Rpc::QueueSendNow { .. }
        | Rpc::CommentAdd { .. }
        | Rpc::RequestAnswer { .. }
        | Rpc::SelectHarness { .. }
        | Rpc::SelectAccount { .. }
        | Rpc::SelectModel { .. }
        | Rpc::SelectEffort { .. }
        | Rpc::SelectMode { .. }
        | Rpc::SelectInteraction { .. }
        | Rpc::GitRevert { .. }
        | Rpc::ThreadRewind { .. }
        | Rpc::GitWorktreeCreate { .. } => Route::Actor,
        Rpc::ShellSubscribe
        | Rpc::ThreadCreate { .. }
        | Rpc::ThreadFork { .. }
        | Rpc::ThreadAside { .. }
        | Rpc::ThreadList { .. }
        | Rpc::ThreadHistory { .. }
        | Rpc::SettingsGet { .. }
        | Rpc::SettingsSet { .. }
        | Rpc::SettingsTrustRepo { .. }
        | Rpc::HarnessList
        | Rpc::ProjectCreate { .. }
        | Rpc::ProjectList
        | Rpc::ProjectRename { .. }
        | Rpc::ProjectDelete { .. }
        | Rpc::GitCheckpoints { .. }
        | Rpc::GitDiff { .. }
        | Rpc::FileRead { .. }
        | Rpc::PtyOpen { .. }
        | Rpc::PtyAttach { .. }
        | Rpc::PtyInput { .. }
        | Rpc::PtyResize { .. }
        | Rpc::PtyClose { .. }
        | Rpc::PtyList
        | Rpc::ForwardList
        | Rpc::SettingsSchema
        | Rpc::Diagnostics
        | Rpc::ThreadSearch { .. }
        | Rpc::BlobPut { .. }
        | Rpc::ModelList { .. }
        | Rpc::AccountList
        | Rpc::AccountAdd { .. }
        | Rpc::AccountRemove { .. }
        | Rpc::AccountSignInStart { .. }
        | Rpc::AccountSignInComplete { .. }
        | Rpc::AccountUsage { .. }
        | Rpc::TurnUsageLimit { .. }
        | Rpc::McpList
        | Rpc::McpSecretList
        | Rpc::McpAdd { .. }
        | Rpc::McpRemove { .. }
        | Rpc::McpSignInStart { .. }
        | Rpc::McpSignInComplete { .. }
        | Rpc::McpImport { .. }
        | Rpc::McpSecretSet { .. }
        | Rpc::McpTransferKey
        | Rpc::McpExport { .. }
        | Rpc::McpImportBundle { .. } => Route::Daemon,
        Rpc::PushRegister { .. }
        | Rpc::PushUnregister
        | Rpc::RelayGrant
        | Rpc::RelayStatus
        | Rpc::PushResolve { .. }
        // Direct connections: answered next to the relay's status.
        | Rpc::NetworkStatus => Route::Relay,
        // ---- M5 trust
        Rpc::MemberList { .. }
        | Rpc::MemberSetRole { .. }
        | Rpc::MemberRemove { .. }
        | Rpc::InviteCreate { .. }
        | Rpc::InviteList
        | Rpc::InviteRevoke { .. }
        | Rpc::InviteAdmit { .. }
        | Rpc::PresenceUpdate { .. }
        | Rpc::PairingStart { .. }
        | Rpc::PairingClaim { .. }
        | Rpc::PairingConfirm { .. }
        | Rpc::PairingCancel { .. }
        | Rpc::DeviceList
        | Rpc::DeviceRename { .. }
        | Rpc::DeviceRevoke { .. }
        | Rpc::InviteKnock { .. }
        | Rpc::MemberListAll
        | Rpc::MemberSetCap { .. }
        | Rpc::MemberSetQuota { .. }
        | Rpc::ShareStop { .. }
        | Rpc::SharePtyView { .. }
        | Rpc::AuditList { .. } => Route::Trust,
        Rpc::PrStatus { .. }
        | Rpc::PrSetAutofix { .. }
        | Rpc::PrMarkReady { .. }
        | Rpc::PrAdd { .. }
        | Rpc::PrBind { .. } => Route::Pr,
        _ => Route::Planned,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tandem_proto::{SettingsScope, ThreadId};

    #[test]
    fn routes() {
        let t = ThreadId::new();
        assert_eq!(
            route(&Rpc::Subscribe {
                thread_id: t,
                from_seq: None
            }),
            Route::Stream
        );
        let pin = Rpc::ThreadPin {
            thread_id: t,
            pinned: true,
        };
        assert_eq!(route(&pin), Route::Actor);
        assert!(pin.thread_id().is_some(), "actor routes need a thread");
        assert_eq!(
            route(&Rpc::SettingsGet {
                scope: SettingsScope::Daemon
            }),
            Route::Daemon
        );
        // Git reads are answered from the repository without loading the thread.
        assert_eq!(route(&Rpc::GitCheckpoints { thread_id: t }), Route::Daemon);
        let revert = Rpc::GitRevert {
            thread_id: t,
            to_ordinal: 0,
        };
        assert_eq!(route(&revert), Route::Actor);
        let rewind = Rpc::ThreadRewind {
            thread_id: t,
            item_id: tandem_proto::ItemId::new(),
            files: false,
        };
        assert_eq!(route(&rewind), Route::Actor);
        assert_eq!(route(&Rpc::McpList), Route::Daemon);
        assert_eq!(route(&Rpc::PtyList), Route::Daemon);
        assert_eq!(route(&Rpc::ForwardList), Route::Daemon);
        // Tunnels need a client-side listener (desktop / CLI), which lands with them.
        assert_eq!(
            route(&Rpc::ForwardOpen {
                port: 3000,
                host: None
            }),
            Route::Planned
        );
        assert_eq!(route(&Rpc::ProjectList), Route::Daemon);
        assert_eq!(
            route(&Rpc::ProjectRename {
                project_id: tandem_proto::ProjectId::new(),
                name: "x".into()
            }),
            Route::Daemon
        );
        // The PR tab's "add another" button.
        assert_eq!(
            route(&Rpc::PrAdd {
                thread_id: t,
                pr: "1".into()
            }),
            Route::Pr
        );
    }
}
