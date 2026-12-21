//! Claude rollback (SPEC §8). Claude has no in-session rewind over stream-json, but it can
//! resume a session cut after one message and continue it as a new session:
//! `--resume S --resume-session-at <assistant uuid> --fork-session` (checked live on claude 2.1:
//! the fork answers from the kept turns only and the source transcript is left as it was). So a
//! revert closes the session and the next one opens as that fork ([`crate::harness::SessionSpec::fork_at`]).
//!
//! Before any file is restored, [`check`] confirms the cut point exists: the kept turn's id (the
//! `uuid` of its last main-loop `assistant` message) must be in the session's transcript,
//! `<config dir>/projects/<sanitized cwd>/<session>.jsonl`.

use std::io::BufRead;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::harness::{HarnessError, KeptTurn, RollbackPlan};

fn refuse(why: impl Into<String>) -> HarnessError {
    HarnessError::Protocol(why.into())
}

/// Claude's config dir for a session environment: `CLAUDE_CONFIG_DIR`, else `$HOME/.claude`.
pub fn config_dir(env: &[(std::ffi::OsString, std::ffi::OsString)]) -> Option<PathBuf> {
    let get = |k: &str| {
        env.iter()
            .rev()
            .find(|(ek, _)| ek == k)
            .map(|(_, v)| PathBuf::from(v))
    };
    get("CLAUDE_CONFIG_DIR").or_else(|| get("HOME").map(|h| h.join(".claude")))
}

/// The session's transcript under `config`, in whichever project directory it was written.
fn transcript(config: &Path, session: &str) -> Option<PathBuf> {
    if session.is_empty() || session.contains(['/', '\\']) || session.starts_with('.') {
        return None;
    }
    let file = format!("{session}.jsonl");
    std::fs::read_dir(config.join("projects"))
        .ok()?
        .flatten()
        .map(|d| d.path().join(&file))
        .find(|p| p.is_file())
}

/// Confirms Claude can cut `plan.session` after the kept turn.
pub fn check(config: &Path, plan: &RollbackPlan) -> Result<(), HarnessError> {
    let id = match &plan.keep {
        // Nothing kept: the next session starts fresh, nothing to cut.
        KeptTurn::Nothing => return Ok(()),
        KeptTurn::Turn(id) if !id.is_empty() => id,
        _ => return Err(refuse("tandem has no Claude id for the newest kept turn")),
    };
    let Some(path) = transcript(config, &plan.session) else {
        return Err(refuse(format!(
            "Claude's transcript for session {} is gone",
            plan.session
        )));
    };
    let file = std::fs::File::open(&path)
        .map_err(|e| refuse(format!("reading Claude's transcript: {e}")))?;
    for line in std::io::BufReader::new(file).lines() {
        let line = line.map_err(|e| refuse(format!("reading Claude's transcript: {e}")))?;
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if v.get("uuid").and_then(Value::as_str) == Some(id.as_str()) {
            let main = v.get("isSidechain").and_then(Value::as_bool) != Some(true);
            return if v.get("type").and_then(Value::as_str) == Some("assistant") && main {
                Ok(())
            } else {
                Err(refuse(format!(
                    "{id} in Claude's transcript is not a main-loop assistant message"
                )))
            };
        }
    }
    Err(refuse(format!(
        "Claude's transcript for session {} has no turn {id}",
        plan.session
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(keep: KeptTurn) -> RollbackPlan {
        RollbackPlan {
            session: "s-1".into(),
            turns: 1,
            drop_turns: vec!["a-2".into()],
            keep,
        }
    }

    #[test]
    fn finds_the_kept_turn_in_the_session_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("projects/-work-repo");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(
            project.join("s-1.jsonl"),
            [
                r#"{"type":"user","uuid":"u-1","parentUuid":null,"isSidechain":false}"#,
                r#"{"type":"assistant","uuid":"a-1","parentUuid":"u-1","isSidechain":false}"#,
                r#"{"type":"assistant","uuid":"side","parentUuid":"a-1","isSidechain":true}"#,
                "not json",
                r#"{"type":"assistant","uuid":"a-2","parentUuid":"a-1","isSidechain":false}"#,
            ]
            .join("\n"),
        )
        .unwrap();
        check(dir.path(), &plan(KeptTurn::Turn("a-1".into()))).unwrap();
        check(dir.path(), &plan(KeptTurn::Nothing)).unwrap();
        for bad in ["u-1", "side", "missing", ""] {
            assert!(
                check(dir.path(), &plan(KeptTurn::Turn(bad.into()))).is_err(),
                "{bad}"
            );
        }
        assert!(check(dir.path(), &plan(KeptTurn::Unknown)).is_err());
        let mut other = plan(KeptTurn::Turn("a-1".into()));
        other.session = "s-2".into();
        assert!(check(dir.path(), &other).is_err(), "no transcript");
        other.session = "../projects/-work-repo/s-1".into();
        assert!(check(dir.path(), &other).is_err(), "no path traversal");
    }

    #[test]
    fn config_dir_prefers_claude_config_dir() {
        let env = |v: &[(&str, &str)]| -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
            v.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect()
        };
        assert_eq!(
            config_dir(&env(&[("HOME", "/h"), ("CLAUDE_CONFIG_DIR", "/c")])),
            Some(PathBuf::from("/c"))
        );
        assert_eq!(
            config_dir(&env(&[("HOME", "/h")])),
            Some(PathBuf::from("/h/.claude"))
        );
        assert_eq!(config_dir(&[]), None);
    }
}
