//! Thread recaps: three short lines (goal, where it stands, what is next) shown at the bottom of
//! a thread, so someone coming back to it can pick it up without rereading. Made like titles
//! ([`super::title`]): one read-only turn on a throwaway session of the thread's own harness and
//! account, with the cheapest model it offers, over a budgeted selection of the thread's
//! messages. The recap is stored on the thread's summary and never enters the conversation.

use std::path::PathBuf;
use std::time::Duration;

use tandem_proto::{InteractionMode, RunId, RuntimeMode, ThreadId, ThreadRecap};

use super::title::{TitleError, is_bidi_or_control, one_turn};
use super::{AccountEnv, Harness, SandboxProfile, SessionSpec};

/// History given to the model, in tokens: the first and last messages always fit.
pub const TOKEN_CAP: u32 = 8_000;
const TIMEOUT: Duration = Duration::from_secs(120);
const MAX_GOAL: usize = 240;
const MAX_STATE: usize = 600;
const MAX_NEXT: usize = 300;

/// What the model is asked, after the selected history. `previous` keeps the goal of a long
/// thread whose early messages no longer fit.
pub fn prompt(previous: Option<&ThreadRecap>) -> String {
    let previous = previous.map_or_else(String::new, |p| {
        format!(
            "\nThe recap before the latest messages (update it; keep what still holds):\n\
             <previous>\nGOAL: {}\nSTATE: {}\nNEXT: {}\n</previous>\n",
            p.goal,
            p.state,
            p.next.as_deref().unwrap_or("none")
        )
    });
    format!(
        "The conversation above is between a user and a coding agent. The user is coming back to \
         it later and has forgotten the details. Write a recap that lets them pick it up in ten \
         seconds. Do not use any tools, do not continue the work and do not answer the user.\n\
         {previous}\n\
         Answer with exactly these three lines and nothing else:\n\
         GOAL: what they are trying to get done, and why if it is not obvious. One sentence, at \
         most 20 words.\n\
         STATE: where it stands now: the result so far, and anything broken, unverified or not \
         finished. One or two sentences, at most 40 words.\n\
         NEXT: what is waiting on them (a question to answer, something to check or decide), else \
         the next step. One sentence, at most 25 words, or \"none\" when it is finished.\n\
         \n\
         Speak to the user as \"you\"; start GOAL with the verb (\"Fix the login loop\", not \"The \
         user wants to\"). Use plain words and full sentences. Name a pull request, or the one \
         file or number that matters; leave out commit hashes, versions, ids, line numbers and \
         lists of files. Say only what the conversation shows; never claim something works \
         unless it was checked. No markdown."
    )
}

fn clean(s: &str, max: usize) -> String {
    let s: String = s
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|c| !is_bidi_or_control(*c))
        .collect();
    let s = s
        .replace("**", "")
        .replace('`', "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if s.chars().count() <= max {
        return s;
    }
    let cut: String = s.chars().take(max - 1).collect();
    let end = cut.rfind(' ').unwrap_or(cut.len());
    format!("{}…", cut[..end].trim_end())
}

/// Reads the model's answer. Labels may carry markdown or another case, and a section may run
/// over several lines. `None` without a goal and a state.
pub fn parse(raw: &str, run_id: RunId, made_ms: u64) -> Option<ThreadRecap> {
    let mut parts = [String::new(), String::new(), String::new()];
    let mut at: Option<usize> = None;
    for line in raw.lines() {
        let bare = line.trim_start_matches(|c: char| c.is_whitespace() || "*#->".contains(c));
        let label = ["goal", "state", "next"].iter().position(|l| {
            bare.get(..l.len())
                .is_some_and(|h| h.eq_ignore_ascii_case(l))
                && bare[l.len()..].trim_start_matches('*').starts_with(':')
        });
        let text = match label {
            Some(i) => {
                at = Some(i);
                bare.split_once(':').map_or("", |(_, t)| t)
            }
            None => line,
        };
        if let Some(i) = at {
            parts[i].push(' ');
            parts[i].push_str(text);
        }
    }
    let [goal, state, next] = parts;
    let (goal, state) = (clean(&goal, MAX_GOAL), clean(&state, MAX_STATE));
    if goal.is_empty() || state.is_empty() {
        return None;
    }
    let next = clean(&next, MAX_NEXT);
    let nothing = next
        .trim_end_matches('.')
        .trim()
        .eq_ignore_ascii_case("none");
    Some(ThreadRecap {
        goal,
        state,
        next: (!next.is_empty() && !nothing).then_some(next),
        run_id,
        made_ms,
    })
}

/// Runs the recap turn; `text` is [`prompt`] behind the thread's history.
pub async fn generate(
    harness: &dyn Harness,
    account: AccountEnv,
    cwd: PathBuf,
    model: Option<String>,
    text: String,
) -> Result<String, TitleError> {
    let spec = SessionSpec {
        thread_id: ThreadId::new(),
        account,
        cwd,
        model,
        effort: None,
        mode: RuntimeMode::ApprovalRequired,
        interaction: InteractionMode::Plan,
        mcp: Vec::new(),
        sandbox: SandboxProfile::default(),
        resume: None,
        fork_at: None,
    };
    let session = harness.open_ephemeral(spec).await?;
    one_turn(
        session,
        text,
        TIMEOUT,
        "Do not use tools. Answer with the three recap lines only.",
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_three_lines() {
        let run = RunId::new();
        let r = parse(
            "GOAL: Fix the login loop.\nSTATE: The redirect is fixed.\nTests pass.\nNEXT: Review the PR.",
            run,
            7,
        )
        .unwrap();
        assert_eq!(r.goal, "Fix the login loop.");
        assert_eq!(r.state, "The redirect is fixed. Tests pass.");
        assert_eq!(r.next.as_deref(), Some("Review the PR."));
        assert_eq!((r.run_id, r.made_ms), (run, 7));
    }

    #[test]
    fn tolerates_markdown_preamble_and_nothing_next() {
        let r = parse(
            "Here is the recap:\n\n**Goal:** Ship `tandem`.\n- **State**: Done.\n**NEXT:** None.",
            RunId::new(),
            0,
        )
        .unwrap();
        assert_eq!(r.goal, "Ship tandem.");
        assert_eq!(r.state, "Done.");
        assert_eq!(r.next, None);
    }

    #[test]
    fn refuses_an_answer_without_goal_or_state() {
        for raw in ["", "I cannot do that.", "GOAL: x", "STATE: y\nNEXT: z"] {
            assert_eq!(parse(raw, RunId::new(), 0), None, "{raw:?}");
        }
    }

    #[test]
    fn cuts_long_text_at_a_word_and_drops_bidi() {
        let long = format!("GOAL: a\u{202e}b\nSTATE: {}", "wörd ".repeat(400));
        let r = parse(&long, RunId::new(), 0).unwrap();
        assert_eq!(r.goal, "ab");
        assert!(r.state.chars().count() <= MAX_STATE);
        assert!(r.state.ends_with("wörd…"));
    }

    #[test]
    fn the_prompt_carries_the_previous_recap() {
        assert!(!prompt(None).contains("<previous>"));
        let prev = parse("GOAL: g1\nSTATE: s1", RunId::new(), 0).unwrap();
        assert!(prompt(Some(&prev)).contains("GOAL: g1\nSTATE: s1\nNEXT: none"));
    }
}
