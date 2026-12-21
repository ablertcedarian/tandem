//! Shared string enums. Wire spellings for the R6 §3.13 policy enums and the push phase are
//! copied verbatim from T3 Code (`packages/contracts/src/providerPolicy.ts`, `relay.ts`), mixed
//! casing included, so recorded transcripts and UI vocabulary carry over unchanged.

use serde::{Deserialize, Serialize};
use specta::Type;

/// How much the agent may do without asking. Ranked: each mode grants everything the previous
/// one does.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, Type,
)]
#[serde(rename_all = "kebab-case")]
pub enum RuntimeMode {
    /// UI label "Supervised".
    ApprovalRequired,
    AutoAcceptEdits,
    /// Model-reviewed auto mode (slower on Codex).
    Auto,
    FullAccess,
}

impl RuntimeMode {
    pub const ALL: [Self; 4] = [
        Self::ApprovalRequired,
        Self::AutoAcceptEdits,
        Self::Auto,
        Self::FullAccess,
    ];

    pub fn rank(self) -> u8 {
        self as u8
    }

    /// Whether `self` grants more than `ceiling`; `None` means no ceiling.
    pub fn is_above(self, ceiling: Option<Self>) -> bool {
        ceiling.is_some_and(|c| self > c)
    }

    /// The turn cap rule (SPEC §10.3): effective mode = min(session mode, initiator cap).
    pub fn capped(self, cap: Option<Self>) -> Self {
        cap.map_or(self, |c| self.min(c))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, Type)]
#[serde(rename_all = "kebab-case")]
pub enum InteractionMode {
    #[default]
    Default,
    Plan,
}

/// What a harness request is asking for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Type)]
#[serde(rename_all = "kebab-case")]
pub enum RequestKind {
    Command,
    FileRead,
    FileChange,
    McpElicitation,
    Permission,
    /// Free-form question(s) to the user (Claude AskUserQuestion, Codex request_user_input).
    UserInput,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub enum ApprovalDecision {
    Accept,
    AcceptForSession,
    AcceptAlways,
    Decline,
    Cancel,
}

/// Why an approval appeared even though the thread runs in full access.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum FullAccessOverride {
    AskRule,
    ProviderCheck,
}

/// Content-free push state per thread (T3 `RelayAgentAwarenessPhase`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum PushPhase {
    Starting,
    Running,
    WaitingForApproval,
    WaitingForInput,
    Completed,
    Failed,
    Stale,
}

/// Native push service a device registered with (SPEC §10.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum PushPlatform {
    Apns,
    Fcm,
}

/// APNs environment of the token (FCM ignores it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum PushEnvironment {
    Sandbox,
    #[default]
    Production,
}

/// One axis of a non-owner's turn cap (SPEC §10.3). Ranked: `Deny < Ask < Allow`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, Type,
)]
#[serde(rename_all = "snake_case")]
pub enum CapLevel {
    /// Refused without asking (auto-declined, audited).
    Deny,
    /// Goes through tandem's approval broker / the harness prompt.
    Ask,
    /// Runs without asking (still bounded by the session mode).
    Allow,
}

/// Where an enrollment (pairing or invite knock) stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum EnrollState {
    /// Pairing: waiting for the owner to type the SAS shown on the new device.
    AwaitingConfirmation,
    /// Invite with knock on: waiting for the owner's `invite.admit`.
    AwaitingOwner,
    /// Enrolled; `ServerMsg::Enrolled` follows on channel 0, then a GOAWAY{reconnect}.
    Admitted,
    Refused,
    Expired,
}

/// The relay link of this daemon (SPEC §10.1, §11.2 per-daemon relay toggle).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum RelayLinkState {
    Off,
    Connecting,
    Online,
    /// The relay refused the registration (bad token, duplicate daemon id, version).
    Refused,
    /// Waiting to reconnect (jittered 1 s -> 30 s).
    Backoff,
}

/// What an audit entry records (SPEC §10.3 "audit log of member actions").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum AuditAction {
    DeviceEnrolled,
    DeviceRevoked,
    PairingRefused,
    InviteCreated,
    InviteRevoked,
    Knocked,
    Admitted,
    Refused,
    Joined,
    Left,
    RoleChanged,
    CapChanged,
    QuotaChanged,
    QuotaExceeded,
    Prompted,
    Steered,
    Stopped,
    Approved,
    Declined,
    Answered,
    TaintCleared,
    PtyViewChanged,
    SharingStopped,
    PortShared,
    /// An RPC `authorize` refused (rate-limited per principal).
    Forbidden,
    /// A non-owner added a line comment.
    Commented,
    /// A non-owner edited, removed or reordered queued prompts.
    QueueEdited,
    /// A non-owner uploaded an attachment to a session.
    Uploaded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum HarnessKind {
    Claude,
    Codex,
    Acp,
    // Gemini on a Google AI subscription, through Antigravity's `agy acp` (an ACP agent with
    // its own sign-in and model catalog).
    Gemini,
}

/// Reasoning effort. Harnesses accept different subsets; the daemon maps or rejects per `Caps`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, Type,
)]
#[serde(rename_all = "snake_case")]
pub enum Effort {
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum AccountKind {
    Subscription,
    ApiKey,
    HeadlessToken,
    Gateway,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum AuthState {
    SignedIn,
    SignedOut,
    Expired,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum ThreadStatus {
    Idle,
    Running,
    WaitingForApproval,
    WaitingForInput,
    /// The harness died or was cut off by a daemon restart; resume is offered.
    Interrupted,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    UserMessage,
    AssistantMessage,
    Reasoning,
    Plan,
    ToolCall,
    Command,
    FileChange,
    McpToolCall,
    WebSearch,
    Subagent,
    Comment,
    Notice,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum ItemStatus {
    InProgress,
    Completed,
    Failed,
    Declined,
    Interrupted,
}

/// Per-thread role (SPEC §10.3). Ordered from most to least privileged.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, Type,
)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Owner,
    Driver,
    Approver,
    Commenter,
    Viewer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum ClientKind {
    Desktop,
    Phone,
    Web,
    Cli,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum NoticeLevel {
    Info,
    Warning,
    Error,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_spellings_match_t3() {
        let s = |v: &dyn erased::Ser| v.json();
        assert_eq!(s(&RuntimeMode::ApprovalRequired), "\"approval-required\"");
        assert_eq!(s(&RuntimeMode::AutoAcceptEdits), "\"auto-accept-edits\"");
        assert_eq!(
            s(&ApprovalDecision::AcceptForSession),
            "\"acceptForSession\""
        );
        assert_eq!(s(&RequestKind::McpElicitation), "\"mcp-elicitation\"");
        assert_eq!(s(&FullAccessOverride::AskRule), "\"ask_rule\"");
        assert_eq!(
            s(&PushPhase::WaitingForApproval),
            "\"waiting_for_approval\""
        );
    }

    #[test]
    fn runtime_mode_rank_and_cap() {
        use RuntimeMode::*;
        assert_eq!(RuntimeMode::ALL.map(RuntimeMode::rank), [0, 1, 2, 3]);
        assert!(FullAccess.is_above(Some(Auto)));
        assert!(!Auto.is_above(Some(Auto)));
        assert!(!FullAccess.is_above(None));
        assert_eq!(FullAccess.capped(Some(ApprovalRequired)), ApprovalRequired);
        assert_eq!(AutoAcceptEdits.capped(Some(FullAccess)), AutoAcceptEdits);
        assert_eq!(Auto.capped(None), Auto);
    }

    mod erased {
        pub trait Ser {
            fn json(&self) -> String;
        }
        impl<T: serde::Serialize> Ser for T {
            fn json(&self) -> String {
                serde_json::to_string(self).unwrap()
            }
        }
    }
}
