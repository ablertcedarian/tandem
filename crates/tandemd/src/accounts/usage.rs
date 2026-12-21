//! Usage meters per account (SPEC §6). Fed by [`AdapterEvent::RateLimits`] /
//! [`AdapterEvent::Usage`] / usage-limited turn outcomes, whatever the source. The parsers
//! below turn the harnesses' raw shapes into [`UsageWindow`]s with one unit (percent 0-100,
//! epoch milliseconds) for drivers to emit; the two Claude sources disagree on units (R1 §7):
//! `rate_limit_event` is 0-1 with epoch seconds, `get_usage` is 0-100 with ISO 8601.
//!
//! Ported from T3 `apps/server/src/provider/claudeUsageLimits.ts` and `codexUsageLimits.ts`.
//!
//! [`AdapterEvent::RateLimits`]: crate::harness::AdapterEvent::RateLimits
//! [`AdapterEvent::Usage`]: crate::harness::AdapterEvent::Usage

use std::collections::BTreeMap;

use serde_json::Value;
use tandem_proto::{AccountId, TokenUsage, UsageSnapshot, UsageWindow};

pub const LABEL_5H: &str = "5h";
pub const LABEL_WEEKLY: &str = "weekly";
pub const LABEL_MONTHLY: &str = "monthly";
/// The synthetic window recorded when a turn ends with `usage_limit`.
pub const LABEL_LIMIT: &str = "limit";

/// One account's meter.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Meter {
    windows: BTreeMap<String, UsageWindow>,
    tokens: Option<TokenUsage>,
    as_of_ms: u64,
}

impl Meter {
    /// Merges windows by label: updates are partial, so labels not mentioned keep their last
    /// value. Returns whether anything changed.
    pub fn apply_windows(&mut self, windows: &[UsageWindow], now_ms: u64) -> bool {
        let mut changed = false;
        for w in windows {
            if self.windows.get(&w.label) != Some(w) {
                self.windows.insert(w.label.clone(), w.clone());
                changed = true;
            }
        }
        // A fresh report supersedes the synthetic limit marker once nothing is exhausted.
        if changed
            && self.windows.contains_key(LABEL_LIMIT)
            && windows.iter().all(|w| w.used_percent < 100)
            && windows.iter().any(|w| w.label != LABEL_LIMIT)
        {
            self.windows.remove(LABEL_LIMIT);
        }
        if changed {
            self.as_of_ms = now_ms;
        }
        changed
    }

    /// The latest token report (drivers report per turn; it is not summed here).
    pub fn apply_tokens(&mut self, usage: &TokenUsage, now_ms: u64) -> bool {
        if self.tokens.as_ref() == Some(usage) {
            return false;
        }
        self.tokens = Some(usage.clone());
        self.as_of_ms = now_ms;
        true
    }

    /// A turn ended with `usage_limit`.
    pub fn mark_limited(&mut self, reset_ms: Option<u64>, now_ms: u64) -> bool {
        self.apply_windows(
            &[UsageWindow {
                label: LABEL_LIMIT.into(),
                used_percent: 100,
                reset_ms,
            }],
            now_ms,
        )
    }

    /// When the account can run again: `None` if it is not known to be limited, `Some(None)`
    /// if it is limited with no known reset, `Some(Some(ms))` otherwise. All exhausted windows
    /// must reset first, so the latest reset wins (T3 `codexUsageLimitResetAt`).
    pub fn limited(&self, now_ms: u64) -> Option<Option<u64>> {
        let exhausted: Vec<_> = self
            .windows
            .values()
            .filter(|w| w.used_percent >= 100 && w.reset_ms.is_none_or(|r| r > now_ms))
            .collect();
        if exhausted.is_empty() {
            return None;
        }
        if exhausted.iter().any(|w| w.reset_ms.is_none()) {
            return Some(None);
        }
        Some(exhausted.iter().filter_map(|w| w.reset_ms).max())
    }

    pub fn snapshot(&self, account_id: AccountId) -> UsageSnapshot {
        UsageSnapshot {
            account_id,
            windows: self.windows.values().cloned().collect(),
            tokens: self.tokens.clone(),
            as_of_ms: self.as_of_ms,
        }
    }
}

fn clamp_percent(p: f64) -> u32 {
    if p.is_finite() {
        p.round().clamp(0.0, 100.0) as u32
    } else {
        0
    }
}

fn epoch_s_to_ms(v: &Value) -> Option<u64> {
    let s = v.as_f64()?;
    (s.is_finite() && s > 0.0).then_some((s * 1000.0) as u64)
}

fn claude_label(rate_limit_type: &str) -> Option<String> {
    match rate_limit_type {
        "five_hour" => Some(LABEL_5H.into()),
        "seven_day" => Some(LABEL_WEEKLY.into()),
        "seven_day_opus" => Some(format!("{LABEL_WEEKLY} · Opus")),
        "seven_day_sonnet" => Some(format!("{LABEL_WEEKLY} · Sonnet")),
        "seven_day_overage_included" => Some(format!("{LABEL_WEEKLY} · overage included")),
        _ => None,
    }
}

fn info_of(v: &Value) -> &Value {
    v.get("rate_limit_info").unwrap_or(v)
}

/// A stream `rate_limit_event` (or its `rate_limit_info`): utilization 0-1, `resetsAt` epoch
/// seconds. Unnamed overage buckets are dropped (T3 does the same).
pub fn claude_rate_limit_event(v: &Value) -> Option<UsageWindow> {
    let info = info_of(v);
    let label = claude_label(info.get("rateLimitType")?.as_str()?)?;
    let utilization = info.get("utilization")?.as_f64()?;
    Some(UsageWindow {
        label,
        used_percent: clamp_percent(utilization * 100.0),
        reset_ms: info.get("resetsAt").and_then(epoch_s_to_ms),
    })
}

/// Whether a `rate_limit_event` means requests are being refused: rejected and not covered by
/// overage (R1 §7).
pub fn claude_rate_limit_blocked(v: &Value) -> bool {
    let info = info_of(v);
    let rejected = info.get("status").and_then(Value::as_str) == Some("rejected");
    let overage_ok = matches!(
        info.get("overageStatus").and_then(Value::as_str),
        Some("allowed" | "allowed_warning")
    ) || info.get("isUsingOverage").and_then(Value::as_bool) == Some(true)
        || info.get("overageInUse").and_then(Value::as_bool) == Some(true);
    rejected && !overage_ok
}

/// The reset time of a blocking `rate_limit_event`, for `TurnOutcome::UsageLimit`.
pub fn claude_rate_limit_reset_ms(v: &Value) -> Option<u64> {
    info_of(v).get("resetsAt").and_then(epoch_s_to_ms)
}

/// A `get_usage` control response: utilization 0-100, `resets_at` ISO 8601. Empty when
/// `rate_limits_available` is false (API keys, setup tokens without profile scope).
pub fn claude_get_usage(v: &Value) -> Vec<UsageWindow> {
    let v = v.get("response").unwrap_or(v);
    if v.get("rate_limits_available").and_then(Value::as_bool) == Some(false) {
        return Vec::new();
    }
    let Some(limits) = v.get("rate_limits") else {
        return Vec::new();
    };
    let window = |label: String, w: &Value| -> Option<UsageWindow> {
        Some(UsageWindow {
            label,
            used_percent: clamp_percent(w.get("utilization")?.as_f64()?),
            reset_ms: w
                .get("resets_at")
                .and_then(Value::as_str)
                .and_then(parse_rfc3339_ms),
        })
    };
    let mut out = Vec::new();
    for key in [
        "five_hour",
        "seven_day",
        "seven_day_opus",
        "seven_day_sonnet",
    ] {
        if let (Some(label), Some(w)) = (claude_label(key), limits.get(key))
            && let Some(w) = window(label, w)
        {
            out.push(w);
        }
    }
    for entry in limits
        .get("model_scoped")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(name) = entry.get("display_name").and_then(Value::as_str)
            && let Some(w) = window(format!("{LABEL_WEEKLY} · {name}"), entry)
        {
            out.push(w);
        }
    }
    if let Some(extra) = limits.get("extra_usage")
        && extra.get("is_enabled").and_then(Value::as_bool) == Some(true)
    {
        let used = extra.get("used_credits").and_then(Value::as_f64);
        let limit = extra.get("monthly_limit").and_then(Value::as_f64);
        let pct = match (used, limit) {
            (Some(u), Some(l)) if l > 0.0 && u >= 0.0 => Some(u / l * 100.0),
            _ => extra.get("utilization").and_then(Value::as_f64),
        };
        if let Some(p) = pct {
            out.push(UsageWindow {
                label: format!("{LABEL_MONTHLY} spend"),
                used_percent: clamp_percent(p),
                reset_ms: None,
            });
        }
    }
    out
}

fn codex_label(mins: u64) -> String {
    const WEEK: u64 = 7 * 24 * 60;
    const MONTH: u64 = 30 * 24 * 60;
    if mins >= MONTH {
        LABEL_MONTHLY.into()
    } else if mins >= WEEK {
        LABEL_WEEKLY.into()
    } else if mins == 300 {
        LABEL_5H.into()
    } else if mins.is_multiple_of(60) {
        format!("{}h", mins / 60)
    } else {
        format!("{mins}m")
    }
}

/// One Codex `RateLimitSnapshot` (from `account/rateLimits/read` or a partial
/// `account/rateLimits/updated`). `primary`/`secondary` are positions: without
/// `windowDurationMins`, paid plans use 5 h / weekly and Free/Go use monthly. Model-specific
/// snapshots (a `limitId` other than `codex`) never feed the main allowance; they come back
/// labelled with their `limitName`.
pub fn codex_snapshot(snapshot: &Value) -> Vec<UsageWindow> {
    let limit_id = snapshot.get("limitId").and_then(Value::as_str);
    let scoped = limit_id.is_some_and(|id| id != "codex");
    let prefix = if scoped {
        let name = snapshot
            .get("limitName")
            .and_then(Value::as_str)
            .or(limit_id)
            .unwrap_or_default();
        format!("{name} ")
    } else {
        String::new()
    };
    let monthly_plan = matches!(
        snapshot.get("planType").and_then(Value::as_str),
        Some("free" | "go")
    );
    let mut out = Vec::new();
    for (key, fallback) in [
        ("primary", if monthly_plan { 30 * 24 * 60 } else { 300 }),
        ("secondary", 7 * 24 * 60),
    ] {
        let Some(w) = snapshot.get(key).filter(|w| !w.is_null()) else {
            continue;
        };
        let Some(pct) = w.get("usedPercent").and_then(Value::as_f64) else {
            continue;
        };
        let mins = w
            .get("windowDurationMins")
            .and_then(Value::as_u64)
            .unwrap_or(fallback);
        out.push(UsageWindow {
            label: format!("{prefix}{}", codex_label(mins)),
            used_percent: clamp_percent(pct),
            reset_ms: w.get("resetsAt").and_then(epoch_s_to_ms),
        });
    }
    out
}

/// An `account/rateLimits/read` result (`{rateLimits, rateLimitsByLimitId}`) or an
/// `account/rateLimits/updated` params object (`{rateLimits}`), or a bare snapshot.
pub fn codex_rate_limits(v: &Value) -> Vec<UsageWindow> {
    let mut out = Vec::new();
    if let Some(by_id) = v.get("rateLimitsByLimitId").and_then(Value::as_object) {
        for (id, snap) in by_id {
            let mut snap = snap.clone();
            if let Some(o) = snap.as_object_mut() {
                o.entry("limitId")
                    .or_insert_with(|| Value::String(id.clone()));
            }
            out.extend(codex_snapshot(&snap));
        }
        if !out.is_empty() {
            return out;
        }
    }
    let snap = v.get("rateLimits").unwrap_or(v);
    codex_snapshot(snap)
}

/// RFC 3339 / ISO 8601 date-time (`2026-12-03T20:15:00Z`, fractional seconds and numeric
/// offsets allowed) to epoch milliseconds.
pub fn parse_rfc3339_ms(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        std::str::from_utf8(b.get(r)?).ok()?.parse().ok()
    };
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || !matches!(b[10], b'T' | b't' | b' ') {
        return None;
    }
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, sec) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || sec > 60 {
        return None;
    }
    let mut i = 19;
    let mut frac_ms = 0i64;
    if b.get(i) == Some(&b'.') {
        i += 1;
        let start = i;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        let digits = std::str::from_utf8(&b[start..i]).ok()?;
        let padded = format!("{digits:0<3}");
        frac_ms = padded.get(..3)?.parse().ok()?;
    }
    let offset_s = match b.get(i)? {
        b'Z' | b'z' if i + 1 == b.len() => 0,
        sign @ (b'+' | b'-') if i + 6 == b.len() && b[i + 3] == b':' => {
            let off = num(i + 1..i + 3)? * 3600 + num(i + 4..i + 6)? * 60;
            if *sign == b'+' { off } else { -off }
        }
        _ => return None,
    };
    // Days from civil (Howard Hinnant's algorithm).
    let y = if mo <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + h * 3600 + mi * 60 + sec - offset_s;
    u64::try_from(secs * 1000 + frac_ms).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rfc3339() {
        assert_eq!(parse_rfc3339_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_rfc3339_ms("2026-12-03T20:15:00Z"),
            Some(1_796_328_900_000)
        );
        assert_eq!(
            parse_rfc3339_ms("2026-12-03T21:15:00.25+01:00"),
            Some(1_796_328_900_250)
        );
        assert_eq!(
            parse_rfc3339_ms("2024-02-29T12:00:00.123456Z"),
            Some(1_709_208_000_123)
        );
        assert_eq!(parse_rfc3339_ms("2026-13-03T20:15:00Z"), None);
        assert_eq!(parse_rfc3339_ms("yesterday"), None);
        assert_eq!(parse_rfc3339_ms("2026-12-03T20:15:00"), None);
    }

    #[test]
    fn claude_stream_event_is_fraction_and_epoch_seconds() {
        let ev = json!({"type": "rate_limit_event", "rate_limit_info": {
            "status": "allowed_warning", "rateLimitType": "five_hour",
            "utilization": 0.874, "resetsAt": 1_796_328_900}});
        assert_eq!(
            claude_rate_limit_event(&ev),
            Some(UsageWindow {
                label: "5h".into(),
                used_percent: 87,
                reset_ms: Some(1_796_328_900_000)
            })
        );
        assert!(!claude_rate_limit_blocked(&ev));
        let rejected = json!({"rate_limit_info": {"status": "rejected",
            "rateLimitType": "seven_day_opus", "utilization": 1.0, "resetsAt": 10}});
        assert!(claude_rate_limit_blocked(&rejected));
        assert_eq!(claude_rate_limit_reset_ms(&rejected), Some(10_000));
        assert_eq!(
            claude_rate_limit_event(&rejected).unwrap().label,
            "weekly · Opus"
        );
        let overage = json!({"rate_limit_info": {"status": "rejected",
            "overageStatus": "allowed", "rateLimitType": "five_hour", "utilization": 1.0}});
        assert!(!claude_rate_limit_blocked(&overage));
        assert_eq!(
            claude_rate_limit_event(&json!({"rateLimitType": "overage", "utilization": 0.1})),
            None
        );
    }

    #[test]
    fn claude_get_usage_is_percent_and_iso() {
        let resp = json!({"rate_limits_available": true, "rate_limits": {
            "five_hour": {"utilization": 12.4, "resets_at": "2026-12-03T20:15:00Z"},
            "seven_day": {"utilization": 55, "resets_at": null},
            "seven_day_opus": null,
            "model_scoped": [{"display_name": "Fable", "utilization": 99.6,
                              "resets_at": "2026-12-04T00:00:00Z"}, {"utilization": 3}],
            "extra_usage": {"is_enabled": true, "used_credits": 25, "monthly_limit": 100}}});
        let w = claude_get_usage(&resp);
        assert_eq!(
            w,
            vec![
                UsageWindow {
                    label: "5h".into(),
                    used_percent: 12,
                    reset_ms: Some(1_796_328_900_000)
                },
                UsageWindow {
                    label: "weekly".into(),
                    used_percent: 55,
                    reset_ms: None
                },
                UsageWindow {
                    label: "weekly · Fable".into(),
                    used_percent: 100,
                    reset_ms: Some(1_796_342_400_000)
                },
                UsageWindow {
                    label: "monthly spend".into(),
                    used_percent: 25,
                    reset_ms: None
                },
            ]
        );
        assert!(claude_get_usage(&json!({"rate_limits_available": false})).is_empty());
    }

    #[test]
    fn codex_snapshots_and_model_scoped_limits() {
        let read = json!({
            "rateLimits": {"primary": {"usedPercent": 40.0, "windowDurationMins": 300,
                                        "resetsAt": 100}, "secondary": null},
            "rateLimitsByLimitId": {
                "codex": {"primary": {"usedPercent": 41.0, "windowDurationMins": 300},
                          "secondary": {"usedPercent": 7.5, "resetsAt": 200}},
                "gpt-x": {"limitName": "GPT-X", "primary": {"usedPercent": 100.0,
                          "windowDurationMins": 10080}}}});
        let w = codex_rate_limits(&read);
        let labels: Vec<_> = w.iter().map(|w| w.label.as_str()).collect();
        assert_eq!(labels, vec!["5h", "weekly", "GPT-X weekly"]);
        assert_eq!(w[0].used_percent, 41);
        assert_eq!(w[1].reset_ms, Some(200_000));
        // Partial update with only the primary window; free plan falls back to monthly.
        let upd = json!({"rateLimits": {"planType": "free", "primary": {"usedPercent": 3}}});
        assert_eq!(codex_rate_limits(&upd)[0].label, "monthly");
    }

    #[test]
    fn meter_merges_partial_updates_and_tracks_limits() {
        let a = AccountId::new();
        let mut m = Meter::default();
        let w5 = UsageWindow {
            label: "5h".into(),
            used_percent: 50,
            reset_ms: Some(1_000),
        };
        let wk = UsageWindow {
            label: "weekly".into(),
            used_percent: 20,
            reset_ms: Some(9_000),
        };
        assert!(m.apply_windows(&[w5.clone(), wk.clone()], 1));
        assert!(!m.apply_windows(std::slice::from_ref(&w5), 2));
        let w5b = UsageWindow {
            used_percent: 100,
            ..w5.clone()
        };
        assert!(m.apply_windows(std::slice::from_ref(&w5b), 3));
        assert_eq!(m.snapshot(a).windows, vec![w5b, wk.clone()]);
        assert_eq!(m.limited(500), Some(Some(1_000)));
        assert_eq!(m.limited(1_000), None, "past its reset");

        assert!(m.mark_limited(Some(5_000), 4));
        assert_eq!(m.limited(500), Some(Some(5_000)), "latest reset wins");
        assert!(m.mark_limited(None, 5));
        assert_eq!(m.limited(500), Some(None));
        // A fresh, non-exhausted report clears the synthetic marker.
        assert!(m.apply_windows(
            &[UsageWindow {
                used_percent: 10,
                ..w5
            }],
            6
        ));
        assert_eq!(m.limited(500), None);
        assert!(m.apply_tokens(&TokenUsage::default(), 7));
        assert_eq!(m.snapshot(a).as_of_ms, 7);
    }
}
