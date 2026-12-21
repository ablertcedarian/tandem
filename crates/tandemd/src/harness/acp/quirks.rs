//! Audited per-agent quirk table (SPEC §5: orchestration reads `Caps`, never agent names; every
//! agent-specific behaviour lives here, with its source). Agents are matched by the configured
//! agent id first, then by `agentInfo.name` from `initialize`.

use tandem_proto::{InteractionMode, RuntimeMode};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Quirks {
    /// Matched agent ids / `agentInfo.name`s (lowercase substring match).
    pub ids: &'static [&'static str],
    /// Offer protocol v2 in `initialize` (v1 is the default; the answer is shape-sniffed either
    /// way, R3 §3.1).
    pub offer_v2: bool,
    /// `allow_always` persists beyond the session (Kiro saves a workspace rule: T3
    /// `packages/provider-acp/src/server/adapter.ts:8959-8966`), so "for this session" maps to
    /// `allow_once` and "always" is not offered.
    pub allow_always_is_persistent: bool,
    /// Environment variable that relocates the agent's config dir, for shadow homes (SPEC §6:
    /// per-account env from the quirk table; `HOME` isolation only where it doesn't break
    /// keychains, so agents without one cannot use shadow homes).
    pub home_env: Option<&'static str>,
    /// Native mode ids to try, in order, for each tandem mode (first one the agent advertises
    /// wins). Plan interaction is tried before the runtime mode.
    pub modes: ModeIds,
    /// Why this entry exists.
    pub note: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModeIds {
    pub approval_required: &'static [&'static str],
    pub auto_accept_edits: &'static [&'static str],
    pub auto: &'static [&'static str],
    pub full_access: &'static [&'static str],
    pub plan: &'static [&'static str],
}

/// Mode ids seen across ACP agents (Claude Code ACP uses Claude's permission modes; Codex ACP and
/// Gemini use read-only/auto/full-access style names).
pub const DEFAULT_MODES: ModeIds = ModeIds {
    approval_required: &["default", "ask", "read-only", "readonly", "manual"],
    auto_accept_edits: &[
        "acceptEdits",
        "accept-edits",
        "auto-edit",
        "auto_edit",
        "autoEdit",
    ],
    auto: &["auto", "agent"],
    full_access: &[
        "bypassPermissions",
        "full-access",
        "yolo",
        "danger-full-access",
    ],
    plan: &["plan"],
};

pub const DEFAULT: Quirks = Quirks {
    ids: &[],
    offer_v2: false,
    allow_always_is_persistent: false,
    home_env: None,
    modes: DEFAULT_MODES,
    note: "baseline ACP v1 behaviour",
};

pub const TABLE: &[Quirks] = &[
    Quirks {
        ids: &["kiro"],
        allow_always_is_persistent: true,
        note: "allow_always writes a workspace rule (T3 adapter.ts:8959-8966)",
        ..DEFAULT
    },
    Quirks {
        ids: &["antigravity"],
        modes: ModeIds {
            // `agy --mode` ids: "" (default), accept-edits, auto, plan (Antigravity CLI
            // reference); "auto" is the most it grants, so full access falls back to it.
            approval_required: &["", "default", "ask"],
            ..DEFAULT_MODES
        },
        note: "answers protocolVersion 2 with a v1-shaped initialize response; handled by \
               shape sniffing (T3 effect-acp/src/client.ts:1104-1125). Gemini harness \
               (`agy acp`): no config-dir variable, credentials in the OS keychain",
        ..DEFAULT
    },
    Quirks {
        ids: &["claude-code-acp", "claude-agent-acp"],
        home_env: Some("CLAUDE_CONFIG_DIR"),
        note: "Claude Code behind ACP: config dir via CLAUDE_CONFIG_DIR (R2)",
        ..DEFAULT
    },
    Quirks {
        ids: &["codex-acp"],
        home_env: Some("CODEX_HOME"),
        note: "Codex behind ACP: config dir via CODEX_HOME (R2)",
        ..DEFAULT
    },
    Quirks {
        ids: &["dual-version-example", "tandem-acp-v2"],
        offer_v2: true,
        note: "agents known to speak ACP v2 (the SDK's dual-version example)",
        ..DEFAULT
    },
];

/// The entry for an agent id (configured) or `agentInfo.name` (reported).
pub fn lookup(name: &str) -> &'static Quirks {
    let n = name.to_ascii_lowercase();
    TABLE
        .iter()
        .find(|q| q.ids.iter().any(|id| n.contains(id)))
        .unwrap_or(&DEFAULT)
}

/// The native mode id for a tandem mode among `available` (ids the agent advertised).
pub fn mode_id(
    q: &Quirks,
    mode: RuntimeMode,
    interaction: InteractionMode,
    available: &[String],
) -> Option<String> {
    let pick = |cands: &[&str]| {
        cands.iter().find_map(|c| {
            available
                .iter()
                .find(|a| a.eq_ignore_ascii_case(c))
                .cloned()
        })
    };
    if interaction == InteractionMode::Plan
        && let Some(m) = pick(q.modes.plan)
    {
        return Some(m);
    }
    let order: &[&[&str]] = match mode {
        RuntimeMode::ApprovalRequired => &[q.modes.approval_required],
        RuntimeMode::AutoAcceptEdits => &[q.modes.auto_accept_edits, q.modes.approval_required],
        RuntimeMode::Auto => &[
            q.modes.auto,
            q.modes.auto_accept_edits,
            q.modes.approval_required,
        ],
        RuntimeMode::FullAccess => &[
            q.modes.full_access,
            q.modes.auto,
            q.modes.auto_accept_edits,
            q.modes.approval_required,
        ],
    };
    order.iter().find_map(|c| pick(c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_matches_ids_and_falls_back() {
        assert!(lookup("Kiro CLI").allow_always_is_persistent);
        assert_eq!(
            lookup("claude-code-acp").home_env,
            Some("CLAUDE_CONFIG_DIR")
        );
        assert_eq!(lookup("something-new"), &DEFAULT);
        assert!(lookup("dual-version-example").offer_v2);
    }

    #[test]
    fn modes_fall_back_to_the_nearest_lower_mode() {
        let avail = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let a = avail(&["default", "acceptEdits", "plan"]);
        let m = |mode, i| mode_id(&DEFAULT, mode, i, &a);
        assert_eq!(
            m(RuntimeMode::FullAccess, InteractionMode::Default).as_deref(),
            Some("acceptEdits")
        );
        assert_eq!(
            m(RuntimeMode::ApprovalRequired, InteractionMode::Plan).as_deref(),
            Some("plan")
        );
        assert_eq!(
            m(RuntimeMode::ApprovalRequired, InteractionMode::Default).as_deref(),
            Some("default")
        );
        assert_eq!(
            mode_id(&DEFAULT, RuntimeMode::Auto, InteractionMode::Default, &[]),
            None
        );
    }
}
