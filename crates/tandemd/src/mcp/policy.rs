//! Policy the gateway enforces itself (SPEC §7), because any process the harness spawns can
//! call the loopback endpoint with the session's token:
//!
//! - **Sharing**: upstream servers are usable by turns a non-owner started only when the owner
//!   shared them (default off). An invited guest's agent must not use the owner's Linear.
//! - **Initiator cap**: a non-owner turn capped below `auto` needs an approval for every
//!   upstream tool that does not declare itself read-only. Owner turns are already gated by the
//!   harness's own permission prompts at the session mode.
//! - **Dangerous tandem tools** (`request_secret`, `delegate_task`, later worktree writes)
//!   always go through tandem's approval broker; both are refused outright for non-owner and
//!   tainted turns (a delegated task runs on the owner's accounts and may get its own
//!   worktree at the owner's mode).

use serde_json::Value;
use tandem_proto::{Author, CapLevel, PrincipalId, RuntimeMode, TurnCap};

/// Who started the turn the session is running, and that turn's cap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Initiator {
    pub owner: bool,
    pub principal: Option<PrincipalId>,
    pub cap: RuntimeMode,
    // ---- M5 trust
    /// The turn's per-axis cap (SPEC §10.3): set for non-owner turns and for owner turns on a
    /// tainted thread; `None` for an uncapped owner turn.
    pub turn_cap: Option<TurnCap>,
}

impl Initiator {
    pub fn owner(cap: RuntimeMode) -> Self {
        Self {
            owner: true,
            principal: None,
            cap,
            turn_cap: None,
        }
    }

    /// An owner turn no non-owner input reached: may read other threads.
    pub fn unconfined(&self) -> bool {
        self.owner && self.turn_cap.is_none()
    }

    /// From a turn's author: the owner is the daemon's owner principal.
    pub fn from_turn(
        author: &Author,
        owner: PrincipalId,
        cap: RuntimeMode,
        turn_cap: Option<TurnCap>,
    ) -> Self {
        Self {
            owner: author.principal == owner,
            principal: Some(author.principal),
            cap,
            turn_cap,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow,
    /// Ask through the approval broker with this title.
    Ask(String),
    Deny(String),
}

/// Whether the server's tools are visible at all to this initiator.
/// A tainted owner turn (owner, but capped) is confined like a member's: what a non-owner
/// wrote is in its context.
pub fn server_visible(initiator: &Initiator, shared_with_members: bool) -> bool {
    initiator.unconfined() || shared_with_members
}

/// A tool whose MCP annotations say it only reads.
pub fn read_only(tool: Option<&Value>) -> bool {
    tool.and_then(|t| t.get("annotations"))
        .and_then(|a| a.get("readOnlyHint"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// An upstream `tools/call`.
pub fn upstream_call(
    initiator: &Initiator,
    shared_with_members: bool,
    server: &str,
    tool_name: &str,
    tool: Option<&Value>,
) -> Decision {
    if !server_visible(initiator, shared_with_members) {
        return Decision::Deny(format!(
            "the owner has not shared the `{server}` MCP server with turns other people start"
        ));
    }
    // M5: the network axis gates upstream tools that do not declare themselves read-only.
    if let Some(cap) = &initiator.turn_cap
        && !read_only(tool)
    {
        return match crate::trust::cap::decide(cap, initiator.cap, crate::trust::cap::Axis::Network)
        {
            CapLevel::Allow => Decision::Allow,
            CapLevel::Ask => Decision::Ask(format!(
                "Allow {server} tool `{tool_name}` for this capped turn?"
            )),
            CapLevel::Deny => Decision::Deny(format!(
                "`{server}` tools that change things are not allowed in this session"
            )),
        };
    }
    if !initiator.unconfined() && initiator.cap < RuntimeMode::Auto && !read_only(tool) {
        return Decision::Ask(format!(
            "Allow {server} tool `{tool_name}` for a member's turn?"
        ));
    }
    Decision::Allow
}

/// A call to one of tandem's own tools.
pub fn tandem_call(initiator: &Initiator, tool: &str) -> Decision {
    match tool {
        "request_secret" if !initiator.unconfined() => {
            Decision::Deny("secrets are only handed to turns the owner started".into())
        }
        "request_secret" => Decision::Ask("Share a secret with the agent?".into()),
        "delegate_task" if !initiator.unconfined() => {
            Decision::Deny("only turns the owner started can delegate tasks to other agents".into())
        }
        "thread_list" | "thread_send" if !initiator.unconfined() => Decision::Deny(
            "only turns the owner started can see or message the owner's other threads".into(),
        ),
        // The owner's full-access turn runs without approvals, delegation included.
        "delegate_task"
            if initiator.cap == RuntimeMode::FullAccess && initiator.turn_cap.is_none() =>
        {
            Decision::Allow
        }
        // The tool builds a more specific title (harness, model, workspace) for the prompt.
        "delegate_task" => Decision::Ask("Let the agent delegate a task to another agent?".into()),
        "task_cancel"
            if !initiator.unconfined() && initiator.cap < RuntimeMode::AutoAcceptEdits =>
        {
            Decision::Ask("Allow the agent to stop a background task?".into())
        }
        _ => Decision::Allow,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn member(cap: RuntimeMode) -> Initiator {
        Initiator {
            owner: false,
            principal: Some(PrincipalId::from_parts(1, [1; 10])),
            cap,
            turn_cap: None,
        }
    }

    #[test]
    fn full_access_delegates_without_asking_but_secrets_still_ask() {
        let full = Initiator::owner(RuntimeMode::FullAccess);
        assert_eq!(tandem_call(&full, "delegate_task"), Decision::Allow);
        assert!(matches!(
            tandem_call(&full, "request_secret"),
            Decision::Ask(_)
        ));
        let asks = Initiator::owner(RuntimeMode::ApprovalRequired);
        assert!(matches!(
            tandem_call(&asks, "delegate_task"),
            Decision::Ask(_)
        ));
    }

    #[test]
    fn sharing_defaults_off_for_members() {
        let o = Initiator::owner(RuntimeMode::ApprovalRequired);
        assert_eq!(
            upstream_call(&o, false, "linear", "create", None),
            Decision::Allow
        );
        assert!(matches!(
            upstream_call(
                &member(RuntimeMode::FullAccess),
                false,
                "linear",
                "create",
                None
            ),
            Decision::Deny(_)
        ));
        assert_eq!(
            upstream_call(
                &member(RuntimeMode::FullAccess),
                true,
                "linear",
                "create",
                None
            ),
            Decision::Allow
        );
    }

    #[test]
    fn capped_members_ask_unless_read_only() {
        let ro = json!({"name": "list", "annotations": {"readOnlyHint": true}});
        let m = member(RuntimeMode::ApprovalRequired);
        assert!(matches!(
            upstream_call(&m, true, "linear", "create", None),
            Decision::Ask(_)
        ));
        assert_eq!(
            upstream_call(&m, true, "linear", "list", Some(&ro)),
            Decision::Allow
        );
    }

    /// A tainted owner turn (owner, capped) is confined the same way every time, whether or
    /// not the MCP binding was already downgraded.
    #[test]
    fn tainted_owner_turns_are_confined_like_members() {
        use tandem_proto::{CapLevel, TurnCap};
        let tainted = Initiator {
            turn_cap: Some(TurnCap::NON_OWNER_DEFAULT),
            ..Initiator::owner(RuntimeMode::FullAccess)
        };
        assert!(matches!(
            tandem_call(&tainted, "request_secret"),
            Decision::Deny(_)
        ));
        assert!(!server_visible(&tainted, false));
        assert!(matches!(
            upstream_call(&tainted, false, "linear", "create", None),
            Decision::Deny(_)
        ));
        // Network axis on shared upstream servers: ask / deny / allow, read-only tools pass.
        let ro = json!({"name": "list", "annotations": {"readOnlyHint": true}});
        assert!(matches!(
            upstream_call(&tainted, true, "linear", "create", None),
            Decision::Ask(_)
        ));
        assert_eq!(
            upstream_call(&tainted, true, "linear", "list", Some(&ro)),
            Decision::Allow
        );
        let deny = Initiator {
            turn_cap: Some(TurnCap {
                network: CapLevel::Deny,
                ..TurnCap::NON_OWNER_DEFAULT
            }),
            ..member(RuntimeMode::FullAccess)
        };
        assert!(matches!(
            upstream_call(&deny, true, "linear", "create", None),
            Decision::Deny(_)
        ));
        let allow = Initiator {
            turn_cap: Some(TurnCap {
                mode: RuntimeMode::FullAccess,
                network: CapLevel::Allow,
                ..TurnCap::NON_OWNER_DEFAULT
            }),
            ..member(RuntimeMode::FullAccess)
        };
        assert_eq!(
            upstream_call(&allow, true, "linear", "create", None),
            Decision::Allow
        );
    }

    #[test]
    fn delegation_asks_below_full_access_and_is_owner_only() {
        for mode in RuntimeMode::ALL {
            let owner = tandem_call(&Initiator::owner(mode), "delegate_task");
            if mode == RuntimeMode::FullAccess {
                assert_eq!(owner, Decision::Allow);
            } else {
                assert!(matches!(owner, Decision::Ask(_)));
            }
            assert!(matches!(
                tandem_call(&member(mode), "delegate_task"),
                Decision::Deny(_)
            ));
        }
        let tainted = Initiator {
            turn_cap: Some(TurnCap::NON_OWNER_DEFAULT),
            ..Initiator::owner(RuntimeMode::FullAccess)
        };
        assert!(matches!(
            tandem_call(&tainted, "delegate_task"),
            Decision::Deny(_)
        ));
    }

    #[test]
    fn thread_messaging_is_owner_only() {
        for tool in ["thread_list", "thread_send"] {
            for mode in RuntimeMode::ALL {
                assert!(matches!(
                    tandem_call(&Initiator::owner(mode), tool),
                    Decision::Allow
                ));
                assert!(matches!(
                    tandem_call(&member(mode), tool),
                    Decision::Deny(_)
                ));
            }
            let tainted = Initiator {
                turn_cap: Some(TurnCap::NON_OWNER_DEFAULT),
                ..Initiator::owner(RuntimeMode::FullAccess)
            };
            assert!(matches!(tandem_call(&tainted, tool), Decision::Deny(_)));
        }
    }

    #[test]
    fn secrets() {
        assert!(matches!(
            tandem_call(&Initiator::owner(RuntimeMode::FullAccess), "request_secret"),
            Decision::Ask(_)
        ));
        assert!(matches!(
            tandem_call(&member(RuntimeMode::FullAccess), "request_secret"),
            Decision::Deny(_)
        ));
        assert_eq!(
            tandem_call(&member(RuntimeMode::ApprovalRequired), "thread_read"),
            Decision::Allow
        );
    }
}
