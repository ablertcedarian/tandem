//! Replay transcripts for harness drivers (SPEC §5, R3 §6.8), in the shape T3 Code records
//! (`packages/effect-codex-app-server/src/replay.ts:16-45`, MIT): a driver under test talks to a
//! [`Replayer`] instead of a real CLI. Each outbound frame the driver writes must match the next
//! `expect_outbound` entry; `emit_inbound` entries are what the fake CLI writes back; `exit`
//! ends the process. CI drives every driver this way, with no accounts or network.
//!
//! Matching is exact JSON equality, except that the string `"$any"` in an expected frame matches
//! any value at that position (session ids, timestamps and other per-run values).

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Wildcard accepted anywhere inside an expected frame.
pub const ANY: &str = "$any";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Transcript {
    /// `claude`, `codex`, `acp:<agent>`.
    pub harness: String,
    /// `claude.stream-json`, `codex.app-server`, `acp.v1`, ...
    pub protocol: String,
    /// CLI version the transcript was recorded against.
    pub version: String,
    pub scenario: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
    pub entries: Vec<Entry>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Entry {
    ExpectOutbound {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        frame: Value,
    },
    EmitInbound {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        frame: Value,
        /// Delay before emitting, to reproduce streaming cadence in benches.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after_ms: Option<u64>,
    },
    /// T3 calls this `runtime_exit`.
    #[serde(alias = "runtime_exit")]
    Exit {
        status: ExitStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<Value>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExitStatus {
    Success,
    Error,
    Cancelled,
}

#[derive(Debug, thiserror::Error)]
pub enum FixtureError {
    #[error("parse: {0}")]
    Parse(#[from] serde_json::Error),
    #[error(
        "entry {index}{label}: outbound frame mismatch at {path}\n expected: {expected}\n   actual: {actual}"
    )]
    Mismatch {
        index: usize,
        label: String,
        path: String,
        // Boxed: keeps `Result<_, FixtureError>` small (clippy::result_large_err).
        expected: Box<Value>,
        actual: Box<Value>,
    },
    #[error("entry {index}: driver wrote {actual} but the transcript expected no more output")]
    Unexpected { index: usize, actual: Value },
    #[error("transcript ended with {remaining} outbound frame(s) still expected")]
    Incomplete { remaining: usize },
}

impl Transcript {
    pub fn from_json(s: &str) -> Result<Self, FixtureError> {
        Ok(serde_json::from_str(s)?)
    }
}

/// First line of an NDJSON transcript: everything but the entries.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct NdjsonHeader {
    /// Always `"transcript"`, so the header is recognisable among entry lines.
    #[serde(rename = "type")]
    kind: String,
    harness: String,
    protocol: String,
    version: String,
    scenario: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    metadata: Option<Value>,
}

impl Transcript {
    /// NDJSON form (one entry per line after a header line), as T3 stores recorded
    /// transcripts (`*_transcript.ndjson`): diff-friendly and appendable while recording.
    pub fn to_ndjson(&self) -> Result<String, FixtureError> {
        let mut out = serde_json::to_string(&NdjsonHeader {
            kind: "transcript".into(),
            harness: self.harness.clone(),
            protocol: self.protocol.clone(),
            version: self.version.clone(),
            scenario: self.scenario.clone(),
            metadata: self.metadata.clone(),
        })?;
        out.push('\n');
        for e in &self.entries {
            out.push_str(&serde_json::to_string(e)?);
            out.push('\n');
        }
        Ok(out)
    }

    pub fn from_ndjson(s: &str) -> Result<Self, FixtureError> {
        let mut lines = s.lines().filter(|l| !l.trim().is_empty());
        let header: NdjsonHeader = serde_json::from_str(lines.next().unwrap_or("{}"))?;
        let entries = lines
            .map(serde_json::from_str)
            .collect::<Result<Vec<Entry>, _>>()?;
        Ok(Self {
            harness: header.harness,
            protocol: header.protocol,
            version: header.version,
            scenario: header.scenario,
            metadata: header.metadata,
            entries,
        })
    }
}

/// What the fake process does next.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    Emit {
        frame: Value,
        after_ms: Option<u64>,
    },
    Exit {
        status: ExitStatus,
        error: Option<Value>,
    },
    /// Waiting for the driver to write the next expected frame.
    AwaitOutbound,
}

/// Cursor over a transcript.
#[derive(Debug, Clone)]
pub struct Replayer {
    entries: Vec<Entry>,
    pos: usize,
}

impl Replayer {
    pub fn new(t: Transcript) -> Self {
        Self {
            entries: t.entries,
            pos: 0,
        }
    }

    /// Next action for the fake process. Advances past emits and exit; stays put at an
    /// `expect_outbound` until [`Replayer::outbound`] consumes it.
    pub fn next_step(&mut self) -> Option<Step> {
        let step = match self.entries.get(self.pos)? {
            Entry::ExpectOutbound { .. } => return Some(Step::AwaitOutbound),
            Entry::EmitInbound {
                frame, after_ms, ..
            } => Step::Emit {
                frame: frame.clone(),
                after_ms: *after_ms,
            },
            Entry::Exit { status, error } => Step::Exit {
                status: *status,
                error: error.clone(),
            },
        };
        self.pos += 1;
        Some(step)
    }

    /// Checks a frame the driver wrote against the next expected one.
    pub fn outbound(&mut self, actual: &Value) -> Result<(), FixtureError> {
        let index = self.pos;
        match self.entries.get(index) {
            Some(Entry::ExpectOutbound { label, frame }) => {
                if let Some((path, expected, got)) =
                    first_mismatch(frame, actual, String::from("$"))
                {
                    return Err(FixtureError::Mismatch {
                        index,
                        label: label
                            .as_ref()
                            .map(|l| format!(" ({l})"))
                            .unwrap_or_default(),
                        path,
                        expected: Box::new(expected.clone()),
                        actual: Box::new(got.clone()),
                    });
                }
                self.pos += 1;
                Ok(())
            }
            _ => Err(FixtureError::Unexpected {
                index,
                actual: actual.clone(),
            }),
        }
    }

    /// Fails if the driver never wrote frames the transcript still expects.
    pub fn finish(&self) -> Result<(), FixtureError> {
        let remaining = self.entries[self.pos..]
            .iter()
            .filter(|e| matches!(e, Entry::ExpectOutbound { .. }))
            .count();
        match remaining {
            0 => Ok(()),
            remaining => Err(FixtureError::Incomplete { remaining }),
        }
    }
}

/// First position where `actual` differs from `expected`, honouring the `"$any"` wildcard.
pub fn first_mismatch<'a>(
    expected: &'a Value,
    actual: &'a Value,
    path: String,
) -> Option<(String, &'a Value, &'a Value)> {
    match (expected, actual) {
        (Value::String(s), _) if s == ANY => None,
        (Value::Object(e), Value::Object(a)) => {
            for (k, ev) in e {
                match a.get(k) {
                    Some(av) => {
                        if let Some(m) = first_mismatch(ev, av, format!("{path}.{k}")) {
                            return Some(m);
                        }
                    }
                    None => return Some((format!("{path}.{k}"), ev, &Value::Null)),
                }
            }
            a.iter()
                .find(|(k, _)| !e.contains_key(*k))
                .map(|(k, av)| (format!("{path}.{k}"), &Value::Null, av))
        }
        (Value::Array(e), Value::Array(a)) if e.len() == a.len() => e
            .iter()
            .zip(a)
            .enumerate()
            .find_map(|(i, (ev, av))| first_mismatch(ev, av, format!("{path}[{i}]"))),
        _ if expected == actual => None,
        _ => Some((path, expected, actual)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn transcript() -> Transcript {
        Transcript::from_json(
            r#"{
              "harness": "codex", "protocol": "codex.app-server", "version": "0.171.0",
              "scenario": "hello turn",
              "entries": [
                {"type": "expect_outbound", "label": "initialize",
                 "frame": {"method": "initialize", "id": 0, "params": {"clientInfo": "$any"}}},
                {"type": "emit_inbound", "frame": {"id": 0, "result": {"userAgent": "codex/0.171.0"}}},
                {"type": "emit_inbound", "frame": {"method": "turn/started"}, "after_ms": 5},
                {"type": "expect_outbound", "frame": {"method": "turn/interrupt", "id": 1}},
                {"type": "runtime_exit", "status": "success"}
              ]
            }"#,
        )
        .unwrap()
    }

    #[test]
    fn drives_a_transcript_end_to_end() {
        let mut r = Replayer::new(transcript());
        assert_eq!(r.next_step(), Some(Step::AwaitOutbound));
        r.outbound(
            &json!({"method": "initialize", "id": 0, "params": {"clientInfo": {"name": "tandem"}}}),
        )
        .unwrap();
        assert!(matches!(
            r.next_step(),
            Some(Step::Emit { after_ms: None, .. })
        ));
        assert!(matches!(
            r.next_step(),
            Some(Step::Emit {
                after_ms: Some(5),
                ..
            })
        ));
        assert_eq!(r.next_step(), Some(Step::AwaitOutbound));
        assert!(r.finish().is_err());
        r.outbound(&json!({"method": "turn/interrupt", "id": 1}))
            .unwrap();
        assert_eq!(
            r.next_step(),
            Some(Step::Exit {
                status: ExitStatus::Success,
                error: None
            })
        );
        assert_eq!(r.next_step(), None);
        r.finish().unwrap();
    }

    #[test]
    fn reports_where_frames_differ() {
        let mut r = Replayer::new(transcript());
        let err = r
            .outbound(&json!({"method": "initialize", "id": 7, "params": {"clientInfo": 1}}))
            .unwrap_err();
        let FixtureError::Mismatch { path, label, .. } = err else {
            panic!("{err}")
        };
        assert_eq!(path, "$.id");
        assert_eq!(label, " (initialize)");
        // Extra fields the transcript does not mention are a mismatch too.
        let extra = json!({"method": "initialize", "id": 0, "params": {"clientInfo": 1}, "x": 1});
        assert!(matches!(
            r.outbound(&extra),
            Err(FixtureError::Mismatch { .. })
        ));
    }

    #[test]
    fn output_after_the_transcript_is_unexpected() {
        let mut r = Replayer::new(Transcript {
            entries: vec![Entry::Exit {
                status: ExitStatus::Error,
                error: Some(json!("boom")),
            }],
            ..transcript()
        });
        assert!(matches!(
            r.outbound(&json!({})),
            Err(FixtureError::Unexpected { index: 0, .. })
        ));
    }

    #[test]
    fn transcripts_round_trip() {
        let t = transcript();
        let back = Transcript::from_json(&serde_json::to_string(&t).unwrap()).unwrap();
        assert_eq!(back, t);
        assert!(
            serde_json::to_string(&t)
                .unwrap()
                .contains(r#""type":"exit""#)
        );
    }

    #[test]
    fn ndjson_round_trip() {
        let t = Transcript {
            harness: "claude".into(),
            protocol: "claude.stream-json".into(),
            version: "2.1.332".into(),
            scenario: "ok".into(),
            metadata: Some(serde_json::json!({"script": []})),
            entries: vec![
                Entry::ExpectOutbound {
                    label: None,
                    frame: serde_json::json!({"type": "user"}),
                },
                Entry::EmitInbound {
                    label: None,
                    frame: serde_json::json!({"type": "result", "text": "a\nb"}),
                    after_ms: Some(5),
                },
                Entry::Exit {
                    status: ExitStatus::Success,
                    error: None,
                },
            ],
        };
        let text = t.to_ndjson().unwrap();
        assert_eq!(text.lines().count(), 4);
        assert_eq!(Transcript::from_ndjson(&text).unwrap(), t);
    }
}
