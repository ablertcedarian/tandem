//! Who is acting, and the authorization vocabulary every RPC is checked against.

use serde::{Deserialize, Serialize};
use specta::Type;

use crate::enums::Role;
use crate::id::{PrincipalId, ThreadId};

/// How a principal authenticated (R5 §2.5). Bound to the connection by the transport (peer
/// credentials, Noise static key), never claimed by the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum PrincipalKind {
    /// Local uid over the unix socket or `tandemd attach` over ssh.
    Owner,
    /// A device the owner enrolled (phone, second Mac).
    OwnerDevice,
    /// Enrolled through an invite; persistent.
    Member,
    /// Invite-scoped and ephemeral.
    Guest,
    /// An agent acting through tandem's tools (delegation, steering).
    Agent,
    /// The daemon itself.
    System,
    /// Holds a pairing or invite secret (the Noise psk proved it) but is not enrolled yet:
    /// may only call `ActionCategory::Enroll` RPCs (`pairing.claim`, `invite.knock`). M5.
    Pending,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct Principal {
    pub id: PrincipalId,
    pub kind: PrincipalKind,
    /// Display name; one line, no bidi or control characters (validated at enrollment).
    pub name: String,
}

impl Principal {
    /// Owner and owner devices hold every capability.
    pub fn is_owner(&self) -> bool {
        matches!(self.kind, PrincipalKind::Owner | PrincipalKind::OwnerDevice)
    }

    pub fn author_kind(&self) -> AuthorKind {
        match self.kind {
            PrincipalKind::Owner | PrincipalKind::OwnerDevice | PrincipalKind::Member => {
                AuthorKind::Human
            }
            PrincipalKind::Guest | PrincipalKind::Pending => AuthorKind::Guest,
            PrincipalKind::Agent => AuthorKind::Agent,
            PrincipalKind::System => AuthorKind::System,
        }
    }

    pub fn author(&self) -> Author {
        Author {
            principal: self.id,
            kind: self.author_kind(),
            name: Some(self.name.clone()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum AuthorKind {
    Human,
    Agent,
    Guest,
    System,
}

/// Attribution carried on every message and on events caused by a person or agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct Author {
    pub principal: PrincipalId,
    pub kind: AuthorKind,
    /// Display name at the time of the action, so transcripts need no member lookup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// A role grant returned in `Welcome`; `thread_id: None` means daemon-wide.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct RoleGrant {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<ThreadId>,
    pub role: Role,
}

/// What an RPC does, for the single `authorize(principal, session, category)` choke point
/// (SPEC §10.3). Categories are coarse on purpose: roles map onto sets of them, and anything
/// finer (which request kind an answer targets, whether a path is inside the worktree) is checked
/// by the daemon against its own state, never trusted from the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum ActionCategory {
    /// Subscribe, list, snapshot, item text, search.
    Read,
    /// Presence and "mark visited".
    Presence,
    Comment,
    /// Send a prompt or attachment; queued while a turn runs.
    Prompt,
    /// Steer, stop, reorder or force-send the queue.
    Control,
    /// Answer a question or elicitation.
    AnswerInput,
    /// Answer a permission prompt.
    Approve,
    /// Create, rename, pin, archive, delete threads and projects.
    ThreadManage,
    /// Harness, account, model, effort and mode selection (owner-only).
    Select,
    /// List, add, sign in to and meter accounts (owner-only).
    Accounts,
    /// MCP registry and sign-ins (owner-only).
    Mcp,
    /// Checkpoints and diffs, confined to the thread's worktree.
    GitRead,
    /// Worktree creation and reverts.
    GitWrite,
    /// Watch a PTY (owner opt-in per session for non-owners).
    TerminalRead,
    /// Open, type into, resize or close a PTY.
    TerminalWrite,
    /// Open, close or share port forwards.
    Forward,
    SettingsRead,
    SettingsWrite,
    /// Members, roles, invites and knocks.
    Members,
    // ---- M5 (docs/M5-INTERFACES.md §5)
    /// Pairing claim and invite knock: the only calls a `PrincipalKind::Pending` may make.
    Enroll,
    /// The caller's own enrollment: push token registration, relay grant refresh. Allowed for
    /// every enrolled principal, about itself only.
    OwnDevice,
    /// Pair, list, rename and revoke devices (owner-only).
    Devices,
    /// Read the audit log (owner-only).
    Audit,
}

impl ActionCategory {
    /// Categories reserved to the owner no matter what role a member holds (SPEC §10.3).
    pub fn owner_only(self) -> bool {
        matches!(
            self,
            Self::Select
                | Self::Accounts
                | Self::Mcp
                | Self::SettingsWrite
                | Self::Members
                | Self::ThreadManage
                | Self::Devices
                | Self::Audit
        )
    }

    /// Whether `role` may perform this category on a thread it belongs to. Owner-only
    /// categories are excluded here; `authorize` checks principal kind first.
    pub fn allowed_for(self, role: Role) -> bool {
        use ActionCategory::*;
        if self.owner_only() {
            return role == Role::Owner;
        }
        // Enrollment is decided on the principal kind (Pending), never on a role; the own
        // device is not a thread-scoped action.
        if self == Enroll {
            return false;
        }
        if self == OwnDevice {
            return true;
        }
        match role {
            Role::Owner => true,
            // SPEC §10.3: prompt, steer, stop, answer questions. Permission prompts belong to
            // approvers; PTY viewing is a per-session owner opt-in that `authorize` grants on
            // top of the role (M5), never the role alone.
            Role::Driver => matches!(
                self,
                Read | Presence | Comment | Prompt | Control | AnswerInput | GitRead
            ),
            Role::Approver => matches!(self, Read | Presence | Comment | Approve | GitRead),
            Role::Commenter => matches!(self, Read | Presence | Comment | GitRead),
            Role::Viewer => matches!(self, Read | Presence | GitRead),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_only_categories_need_owner_role() {
        for role in [Role::Driver, Role::Approver, Role::Commenter, Role::Viewer] {
            assert!(!ActionCategory::Select.allowed_for(role));
            assert!(!ActionCategory::Accounts.allowed_for(role));
        }
        assert!(ActionCategory::Select.allowed_for(Role::Owner));
    }

    #[test]
    fn role_ladder() {
        assert!(ActionCategory::Control.allowed_for(Role::Driver));
        assert!(!ActionCategory::Control.allowed_for(Role::Approver));
        assert!(ActionCategory::Approve.allowed_for(Role::Approver));
        assert!(!ActionCategory::Prompt.allowed_for(Role::Commenter));
        assert!(ActionCategory::Comment.allowed_for(Role::Commenter));
        assert!(!ActionCategory::Comment.allowed_for(Role::Viewer));
        assert!(!ActionCategory::TerminalWrite.allowed_for(Role::Driver));
        assert!(ActionCategory::AnswerInput.allowed_for(Role::Driver));
        for denied in [
            ActionCategory::Approve,
            ActionCategory::GitWrite,
            ActionCategory::TerminalRead,
        ] {
            assert!(!denied.allowed_for(Role::Driver), "{denied:?}");
        }
    }

    #[test]
    fn author_kind_from_principal() {
        let p = |kind| Principal {
            id: PrincipalId::new(),
            kind,
            name: "a".into(),
        };
        assert_eq!(p(PrincipalKind::Member).author_kind(), AuthorKind::Human);
        assert_eq!(p(PrincipalKind::Guest).author_kind(), AuthorKind::Guest);
        assert!(p(PrincipalKind::OwnerDevice).is_owner());
        assert!(!p(PrincipalKind::Member).is_owner());
    }
}
