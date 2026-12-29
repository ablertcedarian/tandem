//! Side questions ("btw", `thread.aside`): one read-only turn with the thread's context that
//! leaves the thread alone. Where the harness can fork its session at a turn
//! ([`super::Caps::rollback_by_fork`], Claude `--resume S --resume-session-at U --fork-session`),
//! the aside runs on a throwaway fork of the thread's own conversation cut after its latest
//! finished turn, so it sees everything the agent saw. Elsewhere it runs on a fresh throwaway
//! session whose prompt carries a portable handoff of the thread's history (SPEC §5).
//!
//! Either way the session is ephemeral (no entry in the harness's own history), runs in the
//! thread's directory, and declines every tool that needs an approval: an aside reads, it
//! never edits the worktree under the running turn.

use std::path::PathBuf;
use std::time::Duration;

use tandem_proto::{Effort, InteractionMode, RuntimeMode, ThreadId};

use super::title::{TitleError, one_turn};
use super::{AccountEnv, Harness, HarnessError, SandboxProfile, SessionSpec};

/// Longest accepted question, in bytes. A follow-up carries the side chat's earlier exchanges.
pub const MAX_QUESTION: usize = 512 * 1024;
/// How long an aside may take before it is cut off.
pub const ASIDE_TIMEOUT: Duration = Duration::from_secs(300);

const DECLINE: &str = "This is a side question: do not change files or run commands. Answer \
                       from the conversation and by reading only.";

/// Wraps the user's question so the agent answers it instead of resuming the thread's task.
pub fn prompt(question: &str) -> String {
    format!(
        "Side question (\"btw\"), asked while this conversation's work continues elsewhere. \
         Answer it directly and briefly from what you know of the conversation and the code. \
         You may read files, but do not edit anything, run commands, or carry on with the main \
         task; the answer is shown to the user beside the thread, not in it.\n\
         \n\
         <question>\n{}\n</question>",
        question.trim()
    )
}

/// Where the aside's context comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Context {
    /// Fork native session `session` after its turn `turn`.
    Fork { session: String, turn: String },
    /// A fresh session; the prompt already carries the history.
    Fresh,
}

#[derive(Debug)]
pub struct AsideRequest {
    pub account: AccountEnv,
    pub cwd: PathBuf,
    pub model: Option<String>,
    pub effort: Option<Effort>,
    pub context: Context,
    /// The full prompt: [`prompt`], behind a handoff for [`Context::Fresh`].
    pub text: String,
    pub timeout: Duration,
}

#[derive(Debug, thiserror::Error)]
pub enum AsideError {
    #[error("{agent} could not take the side question: {error}")]
    Harness { agent: String, error: HarnessError },
    /// Shown as the side question's answer area: the agent's own words, or what stopped it.
    #[error("{0}")]
    Turn(String),
    #[error(
        "{agent} ended without answering. Try asking again, or rephrase so it can answer without running commands."
    )]
    Empty { agent: String },
}

/// What the side question's answer area says when the turn ended without an answer.
fn turn_error(agent: &str, e: TitleError) -> AsideError {
    match e {
        TitleError::Harness(error) => AsideError::Harness {
            agent: agent.to_owned(),
            error,
        },
        // The agent's own words, no prefix.
        TitleError::Failed(m) => AsideError::Turn(m),
        TitleError::Interrupted => AsideError::Turn(format!(
            "{agent} stopped before answering. Try asking again, or rephrase so it can answer without running commands."
        )),
        TitleError::Gone => AsideError::Turn(format!(
            "{agent} stopped responding before it answered. Try asking again."
        )),
        TitleError::Timeout => AsideError::Turn(format!(
            "{agent} took more than {} minutes, so the side question was stopped. Try a narrower question.",
            ASIDE_TIMEOUT.as_secs() / 60
        )),
        TitleError::UsageLimit => AsideError::Turn(format!(
            "{agent} hit this account's usage limit. Try again once it resets, or switch accounts."
        )),
        TitleError::Empty => AsideError::Empty {
            agent: agent.to_owned(),
        },
    }
}

/// Runs one aside turn and answers with the agent's reply.
pub async fn ask(harness: &dyn Harness, req: AsideRequest) -> Result<String, AsideError> {
    let (resume, fork_at) = match req.context {
        Context::Fork { session, turn } => (Some(session), Some(turn)),
        Context::Fresh => (None, None),
    };
    let spec = SessionSpec {
        thread_id: ThreadId::new(),
        account: req.account,
        cwd: req.cwd,
        model: req.model,
        effort: req.effort,
        mode: RuntimeMode::ApprovalRequired,
        interaction: InteractionMode::Plan,
        mcp: Vec::new(),
        sandbox: SandboxProfile::default(),
        resume,
        fork_at,
    };
    let agent = super::agent_name(&harness.harness());
    let session = harness
        .open_ephemeral(spec)
        .await
        .map_err(|e| turn_error(&agent, TitleError::Harness(e)))?;
    let text = one_turn(session, req.text, req.timeout, DECLINE)
        .await
        .map_err(|e| turn_error(&agent, e))?;
    let text = text.trim();
    if text.is_empty() {
        return Err(AsideError::Empty { agent });
    }
    Ok(text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_answer_names_the_agent_and_what_to_try() {
        assert_eq!(
            AsideError::Empty {
                agent: "Codex".into()
            }
            .to_string(),
            "Codex ended without answering. Try asking again, or rephrase so it can answer without running commands."
        );
        assert_eq!(
            turn_error("Claude", TitleError::Interrupted).to_string(),
            "Claude stopped before answering. Try asking again, or rephrase so it can answer without running commands."
        );
        assert_eq!(
            turn_error("Gemini", TitleError::Failed("quota exceeded".into())).to_string(),
            "quota exceeded"
        );
        assert_eq!(
            turn_error("Claude", TitleError::Harness(HarnessError::SignedOut)).to_string(),
            "Claude could not take the side question: the account is signed out. Sign it in again under Settings → Accounts."
        );
    }

    #[test]
    fn the_prompt_carries_the_question_and_forbids_edits() {
        let p = prompt("  which file has the router?\n");
        assert!(p.contains("<question>\nwhich file has the router?\n</question>"));
        assert!(p.contains("do not edit anything"));
    }
}
