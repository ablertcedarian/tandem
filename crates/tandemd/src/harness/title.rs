//! Thread titles from a cheap model, run through the thread's own harness (SPEC §12 M1, R6 #45:
//! "use the thread's own harness or a small API model"). tandem never calls a provider API
//! itself (SPEC §6), so a title is one short read-only turn on a throwaway session of the same
//! harness and account, with the cheapest model that harness offers.
//!
//! Ported from T3 Code (MIT): the prompt's editorial rules from
//! `packages/provider-core/src/server/textGenerationPrompts.ts` (`initialThreadTitlePrompt`), the
//! clean-up from `textGenerationUtils.ts` (`sanitizeThreadTitle`), the placeholder check from
//! `textGenerationOperations.ts`, and the fixed working directory from
//! `apps/server/src/textGeneration/ClaudeTextGeneration.ts` (Claude keeps a projects entry per
//! cwd, so every title session runs in one directory).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

use tandem_proto::{
    ApprovalDecision, Author, AuthorKind, Effort, ElicitationAction, HarnessKind, InteractionMode,
    ItemKind, ModelInfo, PrincipalId, RequestAnswer, RequestKind, RuntimeMode, ThreadId,
};

use super::{
    AccountEnv, AdapterEvent, Harness, HarnessError, NativeKey, SandboxProfile, SessionCommand,
    SessionHandle, SessionSpec, TurnOutcome, TurnSpec,
};

/// Longest title kept, in characters.
pub const MAX_TITLE_CHARS: usize = 50;
/// The first message is cut to this many bytes in the prompt.
const MAX_MESSAGE_BYTES: usize = 4_000;
/// How long the session may take to exit after `Close`.
const CLOSE_GRACE: Duration = Duration::from_secs(5);

/// Name tokens that mark a harness's cheap tier, best first (whole tokens: "gemini" is not
/// "mini").
const CHEAP_MARKERS: &[&str] = &["haiku", "luna", "nano", "mini", "lite", "flash", "small"];

fn tokens(id: &str) -> impl Iterator<Item = String> + '_ {
    id.split(|c: char| !c.is_ascii_alphanumeric())
        .map(str::to_ascii_lowercase)
}

/// The cheapest model `models` offers, by name. Claude falls back to its `haiku` alias, which
/// every Claude Code release accepts; other harnesses fall back to their default model.
pub fn cheap_model(kind: HarnessKind, models: &[ModelInfo]) -> Option<String> {
    for marker in CHEAP_MARKERS {
        if let Some(m) = models.iter().find(|m| tokens(&m.id).any(|t| t == *marker)) {
            return Some(m.id.clone());
        }
    }
    (kind == HarnessKind::Claude).then(|| "haiku".to_owned())
}

/// The title prompt (T3 `initialThreadTitlePrompt`, trimmed to what a plain-text answer needs).
pub fn title_prompt(message: &str, project: Option<&str>) -> String {
    let avoid = match project.map(str::trim).filter(|p| !p.is_empty()) {
        Some(p) => format!(
            "- Never include the project name ({p:?}); the UI already shows it. Avoid quotes, labels, filler and trailing punctuation."
        ),
        None => "- Avoid quotes, labels, filler and trailing punctuation.".to_owned(),
    };
    let mut msg = super::handoff::head(message, MAX_MESSAGE_BYTES).to_owned();
    if msg.len() < message.len() {
        msg.push_str(" [...]");
    }
    format!(
        "Write a title that will help the user recognize this coding thread weeks later.\n\
         Answer with the title only, on one line. Do not use any tools and do not do the task.\n\
         \n\
         Title the subject and the outcome the user wants; discard instructions about how the \
         agent should work.\n\
         - 3-8 words, fewer than 40 characters.\n\
         - A compact noun phrase or clear action phrase.\n\
         - Capture the umbrella goal when the request lists several steps.\n\
         - Do not claim the work is complete. Do not copy and truncate the message.\n\
         {avoid}\n\
         \n\
         The user's first message:\n\
         <message>\n{msg}\n</message>"
    )
}

pub(super) fn is_bidi_or_control(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{200e}' | '\u{200f}' | '\u{061c}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// Cleans a model answer into a title (T3 `sanitizeThreadTitle`): unwraps `{"title": ...}`,
/// keeps the first line, strips matching quotes, a `Title:` label and trailing periods,
/// collapses whitespace, removes control and bidi characters (SPEC §10.4), and cuts to
/// [`MAX_TITLE_CHARS`]. `None` when nothing usable is left, or the model echoed "title".
pub fn sanitize(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let unwrapped = serde_json::from_str::<serde_json::Value>(raw)
        .ok()
        .and_then(|v| v.get("title").and_then(|t| t.as_str()).map(str::to_owned))
        .unwrap_or_else(|| raw.to_owned());
    let line = unwrapped
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    let mut s: String = line.chars().filter(|c| !is_bidi_or_control(*c)).collect();
    for label in ["title:", "Title:", "TITLE:"] {
        if let Some(rest) = s.strip_prefix(label) {
            s = rest.trim().to_owned();
        }
    }
    s = s.trim_end_matches('.').trim_end().to_owned();
    for q in ['"', '\'', '`', '*'] {
        while s.len() >= 2 && s.starts_with(q) && s.ends_with(q) {
            s = s[q.len_utf8()..s.len() - q.len_utf8()].trim().to_owned();
        }
    }
    let s = s
        .trim_end_matches('.')
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if s.is_empty() || s.eq_ignore_ascii_case("title") {
        return None;
    }
    if s.chars().count() <= MAX_TITLE_CHARS {
        return Some(s);
    }
    let cut: String = s.chars().take(MAX_TITLE_CHARS - 3).collect();
    Some(format!("{}...", cut.trim_end()))
}

/// A title without a model: the first line of the message, cleaned and cut. Used until the
/// generated one arrives, and when generation fails.
pub fn fallback(message: &str) -> String {
    sanitize(message).unwrap_or_else(|| "New thread".to_owned())
}

#[derive(Debug, Clone)]
pub struct TitleOptions {
    /// `None`: [`cheap_model`] without a model list (Claude `haiku`, else the default model).
    pub model: Option<String>,
    pub effort: Option<Effort>,
    pub project: Option<String>,
    pub timeout: Duration,
}

impl Default for TitleOptions {
    fn default() -> Self {
        Self {
            model: None,
            effort: None,
            project: None,
            timeout: Duration::from_secs(60),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TitleError {
    #[error(transparent)]
    Harness(#[from] HarnessError),
    #[error("the agent took too long to answer")]
    Timeout,
    /// The agent's own words for why the turn failed.
    #[error("the turn failed: {0}")]
    Failed(String),
    /// The turn stopped (interrupted) before any answer arrived.
    #[error("the agent stopped before answering")]
    Interrupted,
    /// The agent's process ended or stopped sending events without saying why.
    #[error("the agent stopped responding")]
    Gone,
    #[error("the account's usage limit was reached")]
    UsageLimit,
    #[error("the model gave no usable title")]
    Empty,
}

/// Runs one read-only title turn on `harness` for `account`. `cwd` should be one fixed,
/// tandem-owned directory (not the project), so title sessions neither touch the worktree nor
/// add a history entry per project. The session is opened with
/// [`Harness::open_ephemeral`], so it leaves no entry in the harness's own history. It is
/// closed whatever happens.
pub async fn generate(
    harness: &dyn Harness,
    account: AccountEnv,
    cwd: PathBuf,
    message: &str,
    opts: &TitleOptions,
) -> Result<String, TitleError> {
    let kind = harness.harness().kind;
    let model = opts.model.clone().or_else(|| cheap_model(kind, &[]));
    let spec = SessionSpec {
        thread_id: ThreadId::new(),
        account,
        cwd,
        model,
        effort: opts.effort,
        mode: RuntimeMode::ApprovalRequired,
        interaction: InteractionMode::Plan,
        mcp: Vec::new(),
        sandbox: SandboxProfile::default(),
        resume: None,
        fork_at: None,
    };
    // Nothing of the title session lands in the user's own harness history.
    let session = harness.open_ephemeral(spec).await?;
    let text = one_turn(
        session,
        title_prompt(message, opts.project.as_deref()),
        opts.timeout,
        "Do not use tools. Answer with the title only.",
    )
    .await?;
    sanitize(&text).ok_or(TitleError::Empty)
}

/// Sends `prompt` as the one turn of a throwaway `session` and answers with the last top-level
/// assistant message. Every tool approval is declined with `decline`, a question for the user
/// ends the turn; text that arrived before an interrupt still counts. The session is closed
/// whatever happens. Shared by titles and side questions (`thread.aside`).
pub(crate) async fn one_turn(
    mut session: SessionHandle,
    prompt: String,
    timeout: Duration,
    decline: &str,
) -> Result<String, TitleError> {
    let interaction = if session.caps.plan_mode {
        InteractionMode::Plan
    } else {
        InteractionMode::Default
    };
    let turn = TurnSpec {
        text: prompt,
        attachments: Vec::new(),
        author: Author {
            principal: PrincipalId::new(),
            kind: AuthorKind::System,
            name: Some("tandem".into()),
        },
        cap: RuntimeMode::ApprovalRequired,
        interaction,
        turn_cap: None,
    };

    let run = async {
        session.send_turn(turn).await?;
        let mut texts: HashMap<NativeKey, String> = HashMap::new();
        // Top-level assistant messages in order: the answer is the last one with text, since
        // the last message of a turn can be a bare tool call (no text of its own).
        let mut order: Vec<NativeKey> = Vec::new();
        let mut plan_items: HashSet<NativeKey> = HashSet::new();
        // A submitted plan (Claude ExitPlanMode in plan mode) is the answer: the turn's reply
        // lives in the plan, not in an assistant message. Kept with how many messages came first.
        let mut plan: Option<(usize, String)> = None;
        // The harness's own explanation, if it gave one before ending (a signed-out agent).
        let mut error: Option<String> = None;
        // Declines whose feedback the harness sends as a new prompt (no steering, e.g. ACP):
        // agy cancels its turn on a decline, so the answer comes in the turn after.
        let mut follow_ups = 0usize;
        let steer = session.caps.steer;
        let outcome = loop {
            let Some(ev) = session.next_event().await else {
                break Err(TitleError::Gone);
            };
            match ev {
                AdapterEvent::ItemStarted {
                    key,
                    kind: ItemKind::AssistantMessage,
                    parent: None,
                    ..
                } => {
                    texts.insert(key.clone(), String::new());
                    order.push(key);
                }
                AdapterEvent::ItemStarted {
                    key,
                    kind: ItemKind::Plan,
                    parent: None,
                    ..
                } => {
                    plan_items.insert(key);
                }
                AdapterEvent::TextDelta { key, text } => {
                    if let Some(t) = texts.get_mut(&key) {
                        t.push_str(&text);
                    }
                }
                AdapterEvent::ItemCompleted {
                    key,
                    final_text: Some(text),
                    ..
                } => {
                    if let Some(t) = texts.get_mut(&key) {
                        *t = text;
                    }
                }
                AdapterEvent::RequestOpened {
                    key,
                    kind,
                    detail,
                    item,
                    ..
                } => {
                    if let Some(text) = detail.filter(|t| !t.trim().is_empty())
                        && item.as_ref().is_some_and(|i| plan_items.contains(i))
                    {
                        // The plan is the reply; approving it would end plan mode, and
                        // declining makes the agent try again. Stop here with it.
                        plan = Some((order.len(), text));
                        session.interrupt(true).await?;
                        continue;
                    }
                    // A one-shot turn never gets tools that need approval: refuse them.
                    let answer = match kind {
                        RequestKind::McpElicitation => RequestAnswer::Elicitation {
                            action: ElicitationAction::Decline,
                            content: None,
                        },
                        RequestKind::UserInput => {
                            session.interrupt(true).await?;
                            continue;
                        }
                        _ => {
                            if !steer {
                                follow_ups += 1;
                            }
                            RequestAnswer::Approval {
                                decision: ApprovalDecision::Decline,
                                feedback: Some(decline.to_owned()),
                            }
                        }
                    };
                    session.answer(key, answer).await?;
                }
                AdapterEvent::TurnCompleted { .. }
                    if follow_ups > 0
                        && plan.is_none()
                        && texts.values().all(|t| t.trim().is_empty()) =>
                {
                    // Cut short by the decline: the declined-feedback turn carries the answer.
                    follow_ups -= 1;
                }
                AdapterEvent::TurnCompleted { outcome } => break Ok(outcome),
                AdapterEvent::Error { message, .. } => error = Some(message),
                AdapterEvent::Exited { .. } => {
                    break Err(error.take().map_or(TitleError::Gone, TitleError::Failed));
                }
                _ => {}
            }
        };
        let text = pick_answer(&order, &mut texts, plan);
        match outcome? {
            TurnOutcome::Completed => {}
            // Text that arrived before an interrupt is still an answer.
            TurnOutcome::Interrupted if !text.trim().is_empty() => {}
            TurnOutcome::Interrupted => return Err(TitleError::Interrupted),
            TurnOutcome::Failed { message } => return Err(TitleError::Failed(message)),
            TurnOutcome::UsageLimit { .. } => return Err(TitleError::UsageLimit),
        }
        Ok(text)
    };
    let result = match tokio::time::timeout(timeout, run).await {
        Ok(r) => r,
        Err(_) => {
            let _ = session.interrupt(true).await;
            Err(TitleError::Timeout)
        }
    };
    let _ = session.send_command(SessionCommand::Close).await;
    let _ = tokio::time::timeout(CLOSE_GRACE, async {
        while let Some(ev) = session.next_event().await {
            if matches!(ev, AdapterEvent::Exited { .. }) {
                break;
            }
        }
    })
    .await;
    result
}

/// The turn's answer: the last top-level assistant message with text, unless a plan was
/// submitted after it (then the plan).
fn pick_answer(
    order: &[NativeKey],
    texts: &mut HashMap<NativeKey, String>,
    plan: Option<(usize, String)>,
) -> String {
    let last_text = order
        .iter()
        .enumerate()
        .rev()
        .find(|(_, k)| texts.get(*k).is_some_and(|t| !t.trim().is_empty()));
    match (last_text, plan) {
        (Some((i, _)), Some((before, plan))) if i < before => plan,
        (Some((_, k)), _) => texts.remove(k).unwrap_or_default(),
        (None, Some((_, plan))) => plan,
        (None, None) => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use futures::future::BoxFuture;
    use parking_lot::Mutex;
    use tandem_proto::{AccountId, AccountInfo, HarnessRef, ItemMeta, ItemStatus};

    use super::*;
    use crate::harness::{AccountHome, Caps, SessionHandle};

    #[derive(Default)]
    struct Log {
        specs: Vec<SessionSpec>,
        commands: Vec<SessionCommand>,
    }

    /// Plays `events` after the turn; records what tandem sent.
    struct Scripted {
        kind: HarnessKind,
        events: Vec<AdapterEvent>,
        /// Hold the turn open (never complete) to test the timeout.
        hang: bool,
        log: Arc<Mutex<Log>>,
    }

    impl Harness for Scripted {
        fn harness(&self) -> HarnessRef {
            HarnessRef {
                kind: self.kind,
                agent: None,
            }
        }
        fn capabilities(&self, _: &AccountInfo) -> Caps {
            Caps {
                plan_mode: true,
                ..Caps::default()
            }
        }
        fn open(&self, spec: SessionSpec) -> BoxFuture<'_, Result<SessionHandle, HarnessError>> {
            self.log.lock().specs.push(spec);
            let (handle, mut end) = SessionHandle::pair(Caps {
                plan_mode: true,
                ..Caps::default()
            });
            let events = self.events.clone();
            let hang = self.hang;
            let log = self.log.clone();
            tokio::spawn(async move {
                while let Some(cmd) = end.commands.recv().await {
                    log.lock().commands.push(cmd.clone());
                    match cmd {
                        SessionCommand::SendTurn(_) => {
                            for e in &events {
                                let _ = end.events.send(e.clone()).await;
                            }
                            if !hang {
                                let _ = end
                                    .events
                                    .send(AdapterEvent::TurnCompleted {
                                        outcome: TurnOutcome::Completed,
                                    })
                                    .await;
                            }
                        }
                        SessionCommand::Interrupt { .. } => {
                            let _ = end
                                .events
                                .send(AdapterEvent::TurnCompleted {
                                    outcome: TurnOutcome::Interrupted,
                                })
                                .await;
                        }
                        SessionCommand::Close => {
                            let _ = end
                                .events
                                .send(AdapterEvent::Exited {
                                    code: Some(0),
                                    signal: None,
                                })
                                .await;
                            break;
                        }
                        _ => {}
                    }
                }
            });
            Box::pin(async move { Ok(handle) })
        }
    }

    fn account() -> AccountEnv {
        AccountEnv {
            account_id: AccountId::new(),
            home: AccountHome::Default,
            env: vec![],
        }
    }

    fn key(s: &str) -> NativeKey {
        NativeKey(s.into())
    }

    fn started(k: &str, kind: ItemKind) -> AdapterEvent {
        AdapterEvent::ItemStarted {
            key: key(k),
            kind,
            meta: ItemMeta::default(),
            parent: None,
            raw: None,
        }
    }

    fn delta(k: &str, t: &str) -> AdapterEvent {
        AdapterEvent::TextDelta {
            key: key(k),
            text: t.into(),
        }
    }

    fn scripted(kind: HarnessKind, events: Vec<AdapterEvent>) -> (Scripted, Arc<Mutex<Log>>) {
        let log = Arc::new(Mutex::new(Log::default()));
        (
            Scripted {
                kind,
                events,
                hang: false,
                log: log.clone(),
            },
            log,
        )
    }

    #[tokio::test]
    async fn a_title_turn_is_read_only_cheap_and_closed() {
        let (h, log) = scripted(
            HarnessKind::Claude,
            vec![
                started("r", ItemKind::Reasoning),
                delta("r", "thinking about it"),
                started("m", ItemKind::AssistantMessage),
                delta("m", "\"Verbose flag "),
                delta("m", "for the CLI.\"\n"),
            ],
        );
        let dir = PathBuf::from("/tmp/tandem-titles");
        let title = generate(
            &h,
            account(),
            dir.clone(),
            "Please add a --verbose flag to the CLI, then run the tests",
            &TitleOptions {
                project: Some("tandem".into()),
                ..TitleOptions::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(title, "Verbose flag for the CLI");
        let log = log.lock();
        let spec = &log.specs[0];
        assert_eq!(spec.model.as_deref(), Some("haiku"));
        assert_eq!(spec.mode, RuntimeMode::ApprovalRequired);
        assert_eq!(spec.interaction, InteractionMode::Plan);
        assert_eq!(spec.cwd, dir);
        assert!(spec.mcp.is_empty() && spec.resume.is_none());
        let SessionCommand::SendTurn(turn) = &log.commands[0] else {
            panic!("first command is the turn")
        };
        assert_eq!(turn.cap, RuntimeMode::ApprovalRequired);
        assert_eq!(turn.author.kind, AuthorKind::System);
        assert!(turn.text.contains("--verbose flag"));
        assert!(
            turn.text
                .contains("Never include the project name (\"tandem\")")
        );
        assert!(matches!(log.commands.last(), Some(SessionCommand::Close)));
    }

    #[tokio::test]
    async fn final_text_wins_and_requests_are_refused() {
        let (h, log) = scripted(
            HarnessKind::Codex,
            vec![
                started("m", ItemKind::AssistantMessage),
                delta("m", "Let me look"),
                AdapterEvent::RequestOpened {
                    key: key("req"),
                    kind: RequestKind::Command,
                    title: "ls".into(),
                    detail: None,
                    options: vec![],
                    questions: vec![],
                    full_access_override: None,
                    item: None,
                    raw: None,
                },
                AdapterEvent::ItemCompleted {
                    key: key("m"),
                    status: ItemStatus::Completed,
                    final_text: Some("{\"title\": \"Parser port to Rust\"}".into()),
                    raw: None,
                },
            ],
        );
        let opts = TitleOptions {
            model: Some("gpt-5.6-luna".into()),
            effort: Some(Effort::Low),
            ..TitleOptions::default()
        };
        let title = generate(&h, account(), "/tmp/t".into(), "port the parser", &opts)
            .await
            .unwrap();
        assert_eq!(title, "Parser port to Rust");
        let log = log.lock();
        assert_eq!(log.specs[0].model.as_deref(), Some("gpt-5.6-luna"));
        assert_eq!(log.specs[0].effort, Some(Effort::Low));
        assert!(log.commands.iter().any(|c| matches!(
            c,
            SessionCommand::Answer {
                key: k,
                answer: RequestAnswer::Approval { decision: ApprovalDecision::Decline, .. }
            } if k.0 == "req"
        )));
    }

    /// agy cancels its turn when a request is declined; the decline's feedback goes as the
    /// next prompt, and that turn holds the answer.
    #[tokio::test]
    async fn a_turn_cut_short_by_a_decline_waits_for_the_follow_up() {
        let (h, _) = scripted(
            HarnessKind::Gemini,
            vec![
                AdapterEvent::RequestOpened {
                    key: key("req"),
                    kind: RequestKind::Command,
                    title: "grep -n dynamo contracts.py".into(),
                    detail: None,
                    options: vec![],
                    questions: vec![],
                    full_access_override: None,
                    item: None,
                    raw: None,
                },
                AdapterEvent::TurnCompleted {
                    outcome: TurnOutcome::Interrupted,
                },
                started("m", ItemKind::AssistantMessage),
                delta("m", "It is \"dynamo\", a third engine."),
            ],
        );
        let session = h
            .open(SessionSpec {
                thread_id: tandem_proto::ThreadId::new(),
                account: account(),
                cwd: "/tmp/t".into(),
                model: None,
                effort: None,
                mode: RuntimeMode::ApprovalRequired,
                interaction: InteractionMode::Plan,
                mcp: Vec::new(),
                sandbox: Default::default(),
                resume: None,
                fork_at: None,
            })
            .await
            .unwrap();
        let text = one_turn(session, "q".into(), Duration::from_secs(5), "read only")
            .await
            .unwrap();
        assert_eq!(text, "It is \"dynamo\", a third engine.");
    }

    #[tokio::test]
    async fn failures_and_timeouts_are_errors_and_still_close() {
        let (h, _) = scripted(
            HarnessKind::Codex,
            vec![
                started("m", ItemKind::AssistantMessage),
                delta("m", "title"),
            ],
        );
        let r = generate(
            &h,
            account(),
            "/tmp/t".into(),
            "x",
            &TitleOptions::default(),
        )
        .await;
        assert!(matches!(r, Err(TitleError::Empty)), "{r:?}");

        let (mut h, log) = scripted(HarnessKind::Codex, vec![]);
        h.hang = true;
        let opts = TitleOptions {
            timeout: Duration::from_millis(50),
            ..TitleOptions::default()
        };
        let r = generate(&h, account(), "/tmp/t".into(), "x", &opts).await;
        assert!(matches!(r, Err(TitleError::Timeout)), "{r:?}");
        let log = log.lock();
        assert!(
            log.commands
                .iter()
                .any(|c| matches!(c, SessionCommand::Interrupt { .. }))
        );
        assert!(matches!(log.commands.last(), Some(SessionCommand::Close)));
        assert_eq!(
            log.specs[0].model, None,
            "no cheap model known: harness default"
        );
    }

    #[test]
    fn cheap_models_by_name() {
        let m = |id: &str| ModelInfo {
            id: id.into(),
            label: id.into(),
            efforts: vec![],
            default_effort: None,
            images: false,
        };
        let codex = [m("gpt-5.6"), m("gpt-5.6-mini"), m("gpt-5.6-luna")];
        assert_eq!(
            cheap_model(HarnessKind::Codex, &codex).as_deref(),
            Some("gpt-5.6-luna")
        );
        assert_eq!(cheap_model(HarnessKind::Codex, &[m("gpt-5.6")]), None);
        assert_eq!(
            cheap_model(HarnessKind::Claude, &[m("opus"), m("sonnet")]).as_deref(),
            Some("haiku")
        );
        assert_eq!(
            cheap_model(HarnessKind::Acp, &[m("gemini-3-pro"), m("gemini-3-flash")]).as_deref(),
            Some("gemini-3-flash")
        );
        assert_eq!(cheap_model(HarnessKind::Acp, &[m("gemini-3-pro")]), None);
        assert_eq!(
            cheap_model(
                HarnessKind::Claude,
                &[m("claude-sonnet-4-6"), m("claude-haiku-4-5")]
            )
            .as_deref(),
            Some("claude-haiku-4-5")
        );
    }

    #[test]
    fn sanitizing() {
        assert_eq!(
            sanitize("  Title: `Fix login`.\nextra").as_deref(),
            Some("Fix login")
        );
        assert_eq!(
            sanitize("Fix\u{202e} login\u{2066} redirect").as_deref(),
            Some("Fix login redirect")
        );
        assert_eq!(sanitize("\"title\""), None);
        assert_eq!(sanitize("   \n  "), None);
        let long = sanitize(&"word ".repeat(30)).unwrap();
        assert_eq!(long.chars().count(), MAX_TITLE_CHARS);
        assert!(long.ends_with("..."));
        assert_eq!(fallback(""), "New thread");
        assert_eq!(
            fallback("make the build green\nthanks"),
            "make the build green"
        );
        let p = title_prompt(&"é".repeat(5_000), None);
        assert!(p.contains("[...]"));
    }

    fn answers(msgs: &[&str], plan: Option<(usize, &str)>) -> String {
        let order: Vec<NativeKey> = (0..msgs.len())
            .map(|i| NativeKey(format!("m{i}")))
            .collect();
        let mut texts: HashMap<NativeKey, String> = order
            .iter()
            .cloned()
            .zip(msgs.iter().map(|t| (*t).to_owned()))
            .collect();
        super::pick_answer(&order, &mut texts, plan.map(|(n, t)| (n, t.to_owned())))
    }

    #[test]
    fn the_answer_skips_a_trailing_message_with_no_text() {
        // "Let me look", a read, the answer, then a bare tool call: the answer wins.
        assert_eq!(
            answers(&["Let me look.", "The router is X.", ""], None),
            "The router is X."
        );
    }

    #[test]
    fn a_plan_submitted_after_the_last_text_is_the_answer() {
        assert_eq!(
            answers(&["Let me look.", ""], Some((2, "It routes CPU requests."))),
            "It routes CPU requests."
        );
        assert_eq!(answers(&[], Some((0, "Plan text"))), "Plan text");
        // Text written after the plan (a later message) is newer than it.
        assert_eq!(
            answers(&["Plan was rejected; here it is plainly."], Some((0, "p"))),
            "Plan was rejected; here it is plainly."
        );
        assert_eq!(answers(&["", ""], None), "");
    }
}
