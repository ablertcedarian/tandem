//! Usage meters and turn-outcome classification (R1 §7, after T3
//! `apps/server/src/provider/claudeUsageLimits.ts` and `ClaudeAdapterV2.ts`
//! `terminalStatusFromResult` / `providerFailureFromResult`).
//!
//! Two sources with different units: `rate_limit_event.rate_limit_info` (utilization 0–1,
//! `resetsAt` epoch seconds) and the `get_usage` control reply (utilization 0–100, `resets_at`
//! ISO 8601).

use serde_json::Value;
use tandem_proto::{TokenUsage, UsageWindow};

use crate::harness::TurnOutcome;

/// UI label for a Claude window name.
pub fn window_label(name: &str) -> String {
    match name {
        "five_hour" => "5h".into(),
        "seven_day" => "weekly".into(),
        "seven_day_opus" => "opus weekly".into(),
        "seven_day_sonnet" => "sonnet weekly".into(),
        "seven_day_overage_included" => "weekly (incl. overage)".into(),
        "overage" | "extra_usage" => "overage".into(),
        other => other.replace('_', " "),
    }
}

fn percent(utilization: f64, scale: f64) -> u32 {
    (utilization * scale).round().clamp(0.0, 100.0) as u32
}

/// Windows from a `rate_limit_info` object (stream event or an assistant's
/// `api_error_params.rate_limit_info`). Prefers `unifiedWindows`; falls back to the single
/// `rateLimitType` window.
pub fn windows_from_rate_limit_info(info: &Value) -> Vec<UsageWindow> {
    let mut out = Vec::new();
    if let Some(map) = info.get("unifiedWindows").and_then(Value::as_object) {
        for (name, w) in map {
            if let Some(u) = w.get("utilization").and_then(Value::as_f64) {
                out.push(UsageWindow {
                    label: window_label(name),
                    used_percent: percent(u, 100.0),
                    reset_ms: w.get("resetsAt").and_then(Value::as_u64).map(|s| s * 1000),
                });
            }
        }
    }
    if out.is_empty()
        && let (Some(name), Some(u)) = (
            info.get("rateLimitType").and_then(Value::as_str),
            info.get("utilization").and_then(Value::as_f64),
        )
    {
        out.push(UsageWindow {
            label: window_label(name),
            used_percent: percent(u, 100.0),
            reset_ms: info
                .get("resetsAt")
                .and_then(Value::as_u64)
                .map(|s| s * 1000),
        });
    }
    out
}

/// Windows from a `get_usage` success payload. `None` when the account has no limits to
/// report (`rate_limits_available: false`: API keys, setup tokens, third-party providers).
pub fn windows_from_get_usage(resp: &Value) -> Option<Vec<UsageWindow>> {
    if resp.get("rate_limits_available").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    let limits = resp.get("rate_limits")?.as_object()?;
    let mut out = Vec::new();
    for (name, w) in limits {
        let Some(u) = w.get("utilization").and_then(Value::as_f64) else {
            continue;
        };
        out.push(UsageWindow {
            label: window_label(name),
            used_percent: percent(u, 1.0),
            reset_ms: w
                .get("resets_at")
                .and_then(Value::as_str)
                .and_then(parse_iso8601_ms),
        });
    }
    Some(out)
}

/// Whether a `rate_limit_info` says requests are blocked: rejected, and not running on
/// overage (T3 Adapter ~11800–11840).
pub fn info_blocks(info: &Value) -> bool {
    let rejected = info.get("status").and_then(Value::as_str) == Some("rejected");
    let overage_ok = matches!(
        info.get("overageStatus").and_then(Value::as_str),
        Some("allowed" | "allowed_warning")
    ) || info.get("isUsingOverage").and_then(Value::as_bool) == Some(true)
        || info.get("overageInUse").and_then(Value::as_bool) == Some(true);
    rejected && !overage_ok
}

/// Reset time of a blocking `rate_limit_info`, in ms.
pub fn info_reset_ms(info: &Value) -> Option<u64> {
    info.get("resetsAt")
        .and_then(Value::as_u64)
        .map(|s| s * 1000)
}

/// What the driver saw during one turn that the `result` alone does not say.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TurnSignals {
    /// A blocking rate-limit rejection, with its reset time when known.
    pub rejected: Option<Option<u64>>,
    /// The user asked to stop this turn.
    pub interrupted: bool,
    /// An assistant frame reported `error: "authentication_failed"` (or similar).
    pub auth_error: Option<String>,
}

/// The turn's outcome from its `result` frame (R1 §4.5, §4.6, §7).
pub fn classify_result(result: &Value, signals: &TurnSignals, now_ms: u64) -> TurnOutcome {
    let subtype = result.get("subtype").and_then(Value::as_str).unwrap_or("");
    let is_error = result.get("is_error").and_then(Value::as_bool) == Some(true);
    let terminal = result.get("terminal_reason").and_then(Value::as_str);
    let status = result.get("api_error_status").and_then(Value::as_u64);
    let text = result.get("result").and_then(Value::as_str).unwrap_or("");
    let errors: Vec<&str> = result
        .get("errors")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();

    if let Some(reason) = result.get("startup_failure_reason").and_then(Value::as_str) {
        let detail = errors.first().copied().unwrap_or(text);
        return TurnOutcome::Failed {
            message: startup_failure_message(reason, detail),
        };
    }
    let aborted = terminal.is_some_and(|t| t.starts_with("aborted"));
    if aborted || (signals.interrupted && subtype == "error_during_execution") {
        return TurnOutcome::Interrupted;
    }
    let failed = is_error || subtype != "success";
    if failed
        && let Some(reset) = signals.rejected
        && matches!(status, None | Some(429))
        && matches!(terminal, None | Some("api_error" | "blocking_limit"))
    {
        return TurnOutcome::UsageLimit {
            reset_ms: reset.or_else(|| parse_reset_text(text, now_ms)),
        };
    }
    if let Some(auth) = &signals.auth_error {
        return TurnOutcome::Failed {
            message: format!(
                "Claude reported {auth}: sign in again (`claude auth login` with this account's config dir)"
            ),
        };
    }
    if !failed {
        return if signals.interrupted && terminal != Some("completed") {
            TurnOutcome::Interrupted
        } else {
            TurnOutcome::Completed
        };
    }
    match status {
        Some(429) if looks_like_usage_limit(text) => TurnOutcome::UsageLimit {
            reset_ms: parse_reset_text(text, now_ms),
        },
        Some(429) => TurnOutcome::Failed {
            message: format!("rate limited: {text}"),
        },
        Some(529) => TurnOutcome::Failed {
            message: format!("Claude is overloaded (retry later): {text}"),
        },
        Some(403) => TurnOutcome::Failed {
            message: format!("permission denied by the provider: {text}"),
        },
        _ => {
            let message = if !errors.is_empty() {
                errors.join("; ")
            } else if !text.is_empty() {
                text.to_string()
            } else {
                subtype.replace('_', " ")
            };
            TurnOutcome::Failed { message }
        }
    }
}

/// What Claude prints (stderr, `result.errors`) for a `--resume` of an unknown session.
pub const NO_CONVERSATION: &str = "No conversation found with session ID";

/// The result says the session to resume does not exist: `startup_failure_reason`
/// `resume_target_not_found` (newer CLIs), or the error text older ones put in `errors`.
pub fn resume_target_missing(result: &Value) -> bool {
    result.get("startup_failure_reason").and_then(Value::as_str) == Some("resume_target_not_found")
        || result
            .get("errors")
            .and_then(Value::as_array)
            .is_some_and(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .any(|e| e.contains(NO_CONVERSATION))
            })
}

fn startup_failure_message(reason: &str, detail: &str) -> String {
    let what = match reason {
        "resume_target_not_found" => "the Claude session to resume was not found",
        "cwd_unavailable" => "the working directory is unavailable",
        "bypass_root" => "full access cannot be used as root",
        "config_file_invalid" => "a Claude settings file is invalid",
        "cli_version_too_old" => "the installed Claude Code is too old",
        "consumer_terms_review_in_terminal" => {
            "Claude needs the consumer terms accepted in a terminal first"
        }
        "session_held_by_background" => "the session is held by a background Claude process",
        other => other,
    };
    if detail.is_empty() {
        format!("Claude failed to start: {what}")
    } else {
        format!("Claude failed to start: {what} ({detail})")
    }
}

fn looks_like_usage_limit(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    t.contains("usage limit") || t.contains("limit reached") || t.contains("reset after")
}

/// Reset time from free text, as gateways and proxies put it: "(reset after 1h2m3s)" relative
/// to now, or "resets at <epoch seconds>".
pub fn parse_reset_text(text: &str, now_ms: u64) -> Option<u64> {
    let lower = text.to_ascii_lowercase();
    if let Some(i) = lower.find("reset after ") {
        let rest = &lower[i + "reset after ".len()..];
        let mut total = 0u64;
        let mut num = 0u64;
        let mut any = false;
        for c in rest.chars() {
            if let Some(d) = c.to_digit(10) {
                num = num * 10 + u64::from(d);
                continue;
            }
            let unit = match c {
                'h' => 3600,
                'm' => 60,
                's' => 1,
                _ => break,
            };
            total += num * unit;
            num = 0;
            any = true;
        }
        if any {
            return Some(now_ms + total * 1000);
        }
    }
    if let Some(i) = lower.find("resets at ") {
        let digits: String = lower[i + 10..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        if let Ok(secs) = digits.parse::<u64>() {
            return Some(secs * 1000);
        }
    }
    None
}

/// `2026-12-03T10:00:00.123Z` / `+01:00` offsets → epoch ms. Enough of RFC 3339 for
/// `get_usage`; returns `None` on anything else.
pub fn parse_iso8601_ms(s: &str) -> Option<u64> {
    let s = s.trim();
    let (date, rest) = s.split_once(['T', ' '])?;
    let mut d = date.split('-');
    let year: i64 = d.next()?.parse().ok()?;
    let month: i64 = d.next()?.parse().ok()?;
    let day: i64 = d.next()?.parse().ok()?;
    let (time, offset_secs) = if let Some(t) = rest.strip_suffix('Z') {
        (t, 0i64)
    } else if let Some(i) = rest.rfind(['+', '-']).filter(|i| *i >= 5) {
        let (t, off) = rest.split_at(i);
        let sign = if off.starts_with('-') { -1 } else { 1 };
        let mut hm = off[1..].split(':');
        let h: i64 = hm.next()?.parse().ok()?;
        let m: i64 = hm.next().unwrap_or("0").parse().ok()?;
        (t, sign * (h * 3600 + m * 60))
    } else {
        (rest, 0)
    };
    let mut t = time.split(':');
    let hour: i64 = t.next()?.parse().ok()?;
    let minute: i64 = t.next()?.parse().ok()?;
    let sec_part = t.next().unwrap_or("0");
    let (sec, frac) = sec_part.split_once('.').unwrap_or((sec_part, ""));
    let sec: i64 = sec.parse().ok()?;
    let millis: i64 = format!("{frac:0<3}").get(..3)?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // Days from civil (Howard Hinnant).
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + hour * 3600 + minute * 60 + sec - offset_secs;
    u64::try_from(secs * 1000 + millis).ok()
}

/// Token usage for the turn from a `result` frame: `usage` is per turn (main loop), the
/// context window comes from the cumulative `modelUsage` entry of the model in use.
pub fn token_usage_from_result(result: &Value, model: Option<&str>) -> Option<TokenUsage> {
    let u = result.get("usage")?;
    let n = |v: &Value, k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
    let cache_read = n(u, "cache_read_input_tokens");
    let cache_write = n(u, "cache_creation_input_tokens");
    let input = n(u, "input_tokens") + cache_read + cache_write;
    let output = n(u, "output_tokens");
    let reasoning = u
        .get("output_tokens_details")
        .map(|d| n(d, "thinking_tokens"))
        .unwrap_or(0);
    // Context in use = what the last request of the turn sent plus what it produced.
    let context_used = u
        .get("iterations")
        .and_then(Value::as_array)
        .and_then(|its| its.last())
        .map(|it| {
            n(it, "input_tokens")
                + n(it, "cache_read_input_tokens")
                + n(it, "cache_creation_input_tokens")
                + n(it, "output_tokens")
        });
    let model_usage = result.get("modelUsage").and_then(Value::as_object);
    let context_window = model_usage.and_then(|m| {
        model
            .and_then(|id| m.get(id))
            .or_else(|| (m.len() == 1).then(|| m.values().next()).flatten())
            .and_then(|e| e.get("contextWindow"))
            .and_then(Value::as_u64)
    });
    Some(TokenUsage {
        input,
        output,
        cached_input: cache_read,
        reasoning,
        context_window,
        context_used,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn iso8601() {
        assert_eq!(parse_iso8601_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_iso8601_ms("2026-12-03T20:58:59.533Z"),
            Some(1_796_331_539_533)
        );
        assert_eq!(
            parse_iso8601_ms("2026-12-03T21:58:59.533+01:00"),
            Some(1_796_331_539_533)
        );
        assert_eq!(
            parse_iso8601_ms("2000-02-29T12:00:00Z"),
            Some(951_825_600_000)
        );
        assert_eq!(parse_iso8601_ms("garbage"), None);
    }

    #[test]
    fn reset_text() {
        assert_eq!(
            parse_reset_text("Usage limit reached (reset after 1h2m3s)", 1000),
            Some(1000 + 3723 * 1000)
        );
        assert_eq!(
            parse_reset_text("limit hit; resets at 1796332800", 0),
            Some(1_796_332_800_000)
        );
        assert_eq!(parse_reset_text("nothing here", 0), None);
    }

    #[test]
    fn rate_limit_windows_and_blocking() {
        let info = json!({"status": "allowed", "resetsAt": 1796332800, "rateLimitType": "five_hour",
            "overageStatus": "rejected", "isUsingOverage": false,
            "unifiedWindows": {"five_hour": {"utilization": 0.06, "resetsAt": 1796332800, "status": "allowed"},
                               "seven_day": {"utilization": 0.534, "resetsAt": 1796673600, "status": "allowed"}}});
        let w = windows_from_rate_limit_info(&info);
        assert_eq!(
            w,
            vec![
                UsageWindow {
                    label: "5h".into(),
                    used_percent: 6,
                    reset_ms: Some(1_796_332_800_000)
                },
                UsageWindow {
                    label: "weekly".into(),
                    used_percent: 53,
                    reset_ms: Some(1_796_673_600_000)
                },
            ]
        );
        assert!(!info_blocks(&info));
        assert!(info_blocks(
            &json!({"status": "rejected", "overageStatus": "rejected"})
        ));
        assert!(!info_blocks(
            &json!({"status": "rejected", "overageStatus": "allowed_warning"})
        ));
        assert!(!info_blocks(
            &json!({"status": "rejected", "isUsingOverage": true})
        ));
        let single = json!({"rateLimitType": "seven_day_opus", "utilization": 0.9, "resetsAt": 10});
        assert_eq!(
            windows_from_rate_limit_info(&single),
            vec![UsageWindow {
                label: "opus weekly".into(),
                used_percent: 90,
                reset_ms: Some(10_000)
            }]
        );
    }

    #[test]
    fn get_usage_windows() {
        let resp = json!({"rate_limits": {"five_hour": {"utilization": 12.4, "resets_at": "1970-01-01T00:00:10Z"}}});
        assert_eq!(
            windows_from_get_usage(&resp),
            Some(vec![UsageWindow {
                label: "5h".into(),
                used_percent: 12,
                reset_ms: Some(10_000)
            }])
        );
        assert_eq!(
            windows_from_get_usage(&json!({"rate_limits_available": false})),
            None
        );
    }

    fn outcome(result: Value, signals: TurnSignals) -> TurnOutcome {
        classify_result(&result, &signals, 1_000)
    }

    #[test]
    fn classification() {
        let ok = json!({"subtype": "success", "is_error": false, "terminal_reason": "completed"});
        assert_eq!(outcome(ok, TurnSignals::default()), TurnOutcome::Completed);

        let aborted = json!({"subtype": "success", "is_error": false, "terminal_reason": "aborted_streaming"});
        assert_eq!(
            outcome(aborted, TurnSignals::default()),
            TurnOutcome::Interrupted
        );

        let interrupted = json!({"subtype": "error_during_execution", "is_error": true});
        assert_eq!(
            outcome(
                interrupted,
                TurnSignals {
                    interrupted: true,
                    ..TurnSignals::default()
                }
            ),
            TurnOutcome::Interrupted
        );

        let limited = json!({"subtype": "success", "is_error": true, "api_error_status": 429,
            "terminal_reason": "api_error", "result": "Claude usage limit reached"});
        assert_eq!(
            outcome(
                limited.clone(),
                TurnSignals {
                    rejected: Some(Some(5_000)),
                    ..TurnSignals::default()
                }
            ),
            TurnOutcome::UsageLimit {
                reset_ms: Some(5_000)
            }
        );
        // Without a rejection event, a 429 whose text names a usage limit is still one.
        assert_eq!(
            outcome(limited, TurnSignals::default()),
            TurnOutcome::UsageLimit { reset_ms: None }
        );
        let throttled = json!({"subtype": "success", "is_error": true, "api_error_status": 429, "result": "slow down"});
        assert!(matches!(
            outcome(throttled, TurnSignals::default()),
            TurnOutcome::Failed { message } if message.starts_with("rate limited")
        ));
        let overloaded = json!({"subtype": "success", "is_error": true, "api_error_status": 529, "result": "Overloaded"});
        assert!(matches!(
            outcome(overloaded, TurnSignals::default()),
            TurnOutcome::Failed { message } if message.contains("overloaded")
        ));
        let startup = json!({"subtype": "error_during_execution", "is_error": true,
            "startup_failure_reason": "resume_target_not_found",
            "errors": ["No conversation found with session ID: x"]});
        assert!(resume_target_missing(&startup));
        assert!(matches!(
            outcome(startup, TurnSignals::default()),
            TurnOutcome::Failed { message } if message.contains("to resume was not found")
        ));
        assert!(resume_target_missing(
            &json!({"subtype": "error_during_execution",
            "errors": ["No conversation found with session ID: x"]})
        ));
        assert!(!resume_target_missing(
            &json!({"subtype": "error_during_execution",
            "startup_failure_reason": "cwd_unavailable", "errors": ["gone"]})
        ));
        let signed_out =
            json!({"subtype": "success", "is_error": true, "result": "Invalid API key"});
        assert!(matches!(
            outcome(signed_out, TurnSignals { auth_error: Some("authentication_failed".into()), ..TurnSignals::default() }),
            TurnOutcome::Failed { message } if message.contains("sign in again")
        ));
        let max_turns = json!({"subtype": "error_max_turns", "is_error": true, "errors": []});
        assert_eq!(
            outcome(max_turns, TurnSignals::default()),
            TurnOutcome::Failed {
                message: "error max turns".into()
            }
        );
    }

    #[test]
    fn token_usage() {
        let result = json!({"usage": {"input_tokens": 2, "cache_creation_input_tokens": 100,
            "cache_read_input_tokens": 1000, "output_tokens": 4,
            "output_tokens_details": {"thinking_tokens": 1},
            "iterations": [{"input_tokens": 2, "output_tokens": 4, "cache_read_input_tokens": 1000, "cache_creation_input_tokens": 100}]},
            "modelUsage": {"claude-haiku-5-5": {"contextWindow": 1000000}}});
        assert_eq!(
            token_usage_from_result(&result, Some("claude-haiku-5-5")),
            Some(TokenUsage {
                input: 1102,
                output: 4,
                cached_input: 1000,
                reasoning: 1,
                context_window: Some(1_000_000),
                context_used: Some(1106),
            })
        );
    }
}
