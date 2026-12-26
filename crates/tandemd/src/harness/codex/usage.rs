//! Codex usage meters and usage-limit classification (R3 §2.9, T3
//! `apps/server/src/provider/codexUsageLimits.ts`, `CodexTurnTokenUsage.ts`).

use serde_json::{Map, Value};
use tandem_proto::{TokenUsage, UsageWindow};

use crate::harness::TurnOutcome;

/// The account's merged rate-limit snapshot. `account/rateLimits/updated` is partial: omitted
/// fields keep earlier values, and model-specific snapshots (a `limitId` other than the main
/// one) never overwrite the main allowance (`codexUsageLimits.ts:59-75,141-187`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RateLimits {
    main: Map<String, Value>,
    main_id: Option<String>,
    by_model: Map<String, Value>,
}

impl RateLimits {
    /// Seeds from `account/rateLimits/read`.
    pub fn from_read(resp: &Value) -> Self {
        let mut s = Self::default();
        if let Some(rl) = resp.get("rateLimits") {
            s.main_id = rl.get("limitId").and_then(Value::as_str).map(str::to_owned);
            s.merge_main(rl);
        }
        s
    }

    /// Applies a (partial) `account/rateLimits/updated` snapshot. Returns whether the main
    /// allowance changed.
    pub fn apply(&mut self, snapshot: &Value) -> bool {
        let id = snapshot.get("limitId").and_then(Value::as_str);
        match (id, &self.main_id) {
            (Some(id), Some(main)) if id != main => {
                let entry = self
                    .by_model
                    .entry(id.to_string())
                    .or_insert_with(|| Value::Object(Map::new()));
                if let (Value::Object(dst), Some(src)) = (entry, snapshot.as_object()) {
                    for (k, v) in src {
                        dst.insert(k.clone(), v.clone());
                    }
                }
                false
            }
            _ => {
                if self.main_id.is_none() {
                    self.main_id = id.map(str::to_owned);
                }
                let before = self.main.clone();
                self.merge_main(snapshot);
                before != self.main
            }
        }
    }

    fn merge_main(&mut self, snapshot: &Value) {
        if let Some(src) = snapshot.as_object() {
            for (k, v) in src {
                self.main.insert(k.clone(), v.clone());
            }
        }
    }

    fn plan_type(&self) -> Option<&str> {
        self.main.get("planType").and_then(Value::as_str)
    }

    /// Meter windows for the main allowance.
    pub fn windows(&self) -> Vec<UsageWindow> {
        let monthly_plan = matches!(self.plan_type(), Some("free" | "go"));
        let mut out = Vec::new();
        for (key, fallback) in [
            ("primary", if monthly_plan { "monthly" } else { "5h" }),
            ("secondary", if monthly_plan { "monthly" } else { "weekly" }),
        ] {
            let Some(w) = self.main.get(key).filter(|w| w.is_object()) else {
                continue;
            };
            let label = w
                .get("windowDurationMins")
                .and_then(Value::as_u64)
                .map(window_label)
                .unwrap_or_else(|| fallback.to_string());
            out.push(UsageWindow {
                label,
                used_percent: w
                    .get("usedPercent")
                    .and_then(Value::as_f64)
                    .map(|p| p.clamp(0.0, 100.0).round() as u32)
                    .unwrap_or(0),
                reset_ms: w.get("resetsAt").and_then(Value::as_u64).map(epoch_ms),
            });
        }
        out
    }

    /// When the allowance that is exhausted resets (for `usage_limit{reset_at}`).
    pub fn reset_ms(&self) -> Option<u64> {
        let windows = self.windows();
        windows
            .iter()
            .filter(|w| w.used_percent >= 100)
            .filter_map(|w| w.reset_ms)
            .max()
            .or_else(|| windows.iter().filter_map(|w| w.reset_ms).min())
    }
}

/// `300` → `5h`, `10080` → `weekly`.
pub fn window_label(mins: u64) -> String {
    match mins {
        10080 => "weekly".into(),
        43200 | 44640 => "monthly".into(),
        m if m % 1440 == 0 => format!("{}d", m / 1440),
        m if m % 60 == 0 => format!("{}h", m / 60),
        m => format!("{m}m"),
    }
}

/// Codex reports seconds; tolerate milliseconds.
pub fn epoch_ms(t: u64) -> u64 {
    if t < 100_000_000_000 { t * 1000 } else { t }
}

/// Token counts of one `TokenUsageBreakdown`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Tokens {
    input: u64,
    output: u64,
    cached_input: u64,
    reasoning: u64,
}

impl Tokens {
    fn read(v: &Value) -> Self {
        let n = |k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
        Self {
            input: n("inputTokens"),
            output: n("outputTokens"),
            cached_input: n("cachedInputTokens"),
            reasoning: n("reasoningOutputTokens"),
        }
    }

    fn since(self, base: Self) -> Self {
        Self {
            input: self.input.saturating_sub(base.input),
            output: self.output.saturating_sub(base.output),
            cached_input: self.cached_input.saturating_sub(base.cached_input),
            reasoning: self.reasoning.saturating_sub(base.reasoning),
        }
    }
}

/// `thread/tokenUsage/updated.tokenUsage` → one turn's meter. Codex's `total` counts the whole
/// thread, so the turn's share is what it grew by since the turn began.
#[derive(Debug, Default)]
pub struct TokenMeter {
    /// The thread's total as last reported.
    seen: Option<Tokens>,
    /// The turn being counted and the thread's total before it.
    turn: Option<(String, Tokens)>,
}

impl TokenMeter {
    /// `turn`: the running turn this update belongs to (`None`: no turn, or an earlier one's
    /// update repeated after a resume), which then only reports the context fill. Codex counts
    /// cache reads inside `inputTokens`; context fill is `last.totalTokens /
    /// modelContextWindow` (`CodexAdapterV2.ts:316-329`).
    pub fn update(&mut self, turn: Option<&str>, tu: &Value) -> Option<TokenUsage> {
        let total = Tokens::read(tu.get("total")?);
        let last = tu.get("last");
        let spent = match (turn, &self.turn) {
            (None, _) => Tokens::default(),
            (Some(id), Some((t, base))) if t == id => total.since(*base),
            (Some(id), _) => {
                // The total before this turn's first model call. An unchanged total is the last
                // one repeated, with nothing spent. The last total is no baseline otherwise: a
                // rollback lowers it without a report.
                let base = if self.seen == Some(total) {
                    total
                } else {
                    total.since(last.map(Tokens::read).unwrap_or_default())
                };
                self.turn = Some((id.to_owned(), base));
                total.since(base)
            }
        };
        self.seen = Some(total);
        Some(TokenUsage {
            input: spent.input,
            output: spent.output,
            cached_input: spent.cached_input,
            reasoning: spent.reasoning,
            context_window: tu.get("modelContextWindow").and_then(Value::as_u64),
            context_used: last
                .and_then(|l| l.get("totalTokens"))
                .and_then(Value::as_u64),
        })
    }
}

/// `codexErrorInfo` values that mean the account's quota is spent.
const QUOTA_ERRORS: &[&str] = &[
    "usageLimitExceeded",
    "rateLimitExceeded",
    "sessionBudgetExceeded",
    "apiKeySpendLimitExceeded",
    "projectSpendLimitExceeded",
    "organizationSpendLimitExceeded",
];

/// Whether an error (a `TurnError`) is a quota error: by `codexErrorInfo`, or by a final-retry
/// 429 (`CodexAdapterV2.ts:7915-7921`), or by text (T3 #38940 classed these as provider
/// errors).
pub fn is_quota_error(error: &Value) -> bool {
    let info = error.get("codexErrorInfo");
    if let Some(s) = info.and_then(Value::as_str)
        && QUOTA_ERRORS.contains(&s)
    {
        return true;
    }
    if let Some(obj) = info.and_then(Value::as_object) {
        for v in obj.values() {
            if v.get("httpStatusCode").and_then(Value::as_u64) == Some(429) {
                return true;
            }
        }
    }
    let msg = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    msg.contains("usage limit") || msg.contains("you've hit your") || msg.contains("quota")
}

/// The outcome of a finished Codex turn.
pub fn outcome(turn: &Value, limits: &RateLimits) -> TurnOutcome {
    let status = turn.get("status").and_then(Value::as_str).unwrap_or("");
    match status {
        "completed" => TurnOutcome::Completed,
        "interrupted" => TurnOutcome::Interrupted,
        _ => {
            let error = turn.get("error").cloned().unwrap_or(Value::Null);
            if is_quota_error(&error) {
                return TurnOutcome::UsageLimit {
                    reset_ms: limits.reset_ms(),
                };
            }
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .filter(|m| !m.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("turn {status}"));
            TurnOutcome::Failed { message }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn partial_updates_keep_earlier_fields_and_model_limits_stay_separate() {
        let mut rl = RateLimits::from_read(&json!({"rateLimits": {
            "limitId": "codex", "planType": "plus",
            "primary": {"usedPercent": 10, "windowDurationMins": 300, "resetsAt": 1_800_000_000},
            "secondary": {"usedPercent": 40, "windowDurationMins": 10080, "resetsAt": 1_800_500_000}
        }}));
        assert!(rl.apply(
            &json!({"primary": {"usedPercent": 55, "windowDurationMins": 300,
            "resetsAt": 1_800_000_000}})
        ));
        // A model-specific snapshot does not touch the main allowance.
        assert!(!rl.apply(&json!({"limitId": "gpt-x", "primary": {"usedPercent": 100}})));
        let w = rl.windows();
        assert_eq!(w.len(), 2);
        assert_eq!((w[0].label.as_str(), w[0].used_percent), ("5h", 55));
        assert_eq!((w[1].label.as_str(), w[1].used_percent), ("weekly", 40));
        assert_eq!(w[0].reset_ms, Some(1_800_000_000_000));
    }

    #[test]
    fn windows_without_duration_use_plan_defaults() {
        let rl = RateLimits::from_read(&json!({"rateLimits": {"planType": "free",
            "primary": {"usedPercent": 100, "resetsAt": 1_700_000_000}}}));
        assert_eq!(rl.windows()[0].label, "monthly");
        assert_eq!(rl.reset_ms(), Some(1_700_000_000_000));
    }

    #[test]
    fn quota_errors_become_usage_limit() {
        let rl = RateLimits::default();
        let t = json!({"status": "failed", "error": {"message": "x", "codexErrorInfo": "usageLimitExceeded"}});
        assert_eq!(outcome(&t, &rl), TurnOutcome::UsageLimit { reset_ms: None });
        let t = json!({"status": "failed", "error": {"message": "x",
            "codexErrorInfo": {"responseTooManyFailedAttempts": {"httpStatusCode": 429}}}});
        assert!(matches!(outcome(&t, &rl), TurnOutcome::UsageLimit { .. }));
        let t = json!({"status": "failed", "error": {"message": "boom", "codexErrorInfo": "serverOverloaded"}});
        assert_eq!(
            outcome(&t, &rl),
            TurnOutcome::Failed {
                message: "boom".into()
            }
        );
        assert_eq!(
            outcome(&json!({"status": "interrupted"}), &rl),
            TurnOutcome::Interrupted
        );
    }

    fn update(total: (u64, u64), last: (u64, u64)) -> Value {
        json!({"total": {"inputTokens": total.0, "outputTokens": total.1},
            "last": {"inputTokens": last.0, "outputTokens": last.1,
                "totalTokens": last.0 + last.1},
            "modelContextWindow": 1000})
    }

    #[test]
    fn token_usage_maps_context_fill() {
        let u = TokenMeter::default()
            .update(
                Some("u1"),
                &json!({"total": {"inputTokens": 100, "cachedInputTokens": 60,
                "outputTokens": 7, "reasoningOutputTokens": 3, "totalTokens": 107},
                "last": {"inputTokens": 100, "cachedInputTokens": 60,
                "outputTokens": 7, "reasoningOutputTokens": 3, "totalTokens": 107},
                "modelContextWindow": 1000}),
            )
            .unwrap();
        assert_eq!((u.input, u.output), (100, 7));
        assert_eq!((u.cached_input, u.reasoning), (60, 3));
        assert_eq!(u.context_used, Some(107));
        assert_eq!(u.context_window, Some(1000));
    }

    /// Codex reports the thread's running total; each turn counts only its own tokens.
    #[test]
    fn a_turn_counts_only_its_own_tokens() {
        let mut m = TokenMeter::default();
        let mut spent = |turn: Option<&str>, total, last| {
            let u = m.update(turn, &update(total, last)).unwrap();
            (u.input, u.output)
        };
        assert_eq!(spent(Some("u1"), (100, 10), (100, 10)), (100, 10));
        assert_eq!(spent(Some("u1"), (250, 30), (150, 20)), (250, 30));
        // The next turn opens with the old total repeated, then makes two model calls.
        assert_eq!(spent(Some("u2"), (250, 30), (150, 20)), (0, 0));
        assert_eq!(spent(Some("u2"), (450, 35), (200, 5)), (200, 5));
        assert_eq!(spent(Some("u2"), (700, 45), (250, 10)), (450, 15));
        assert_eq!(spent(None, (700, 45), (250, 10)), (0, 0));

        // A resumed thread whose earlier total was never reported, then turns after a rollback
        // that left the total below, and just above, the one seen last.
        let mut m = TokenMeter::default();
        let u = m
            .update(Some("u9"), &update((5000, 500), (300, 7)))
            .unwrap();
        assert_eq!((u.input, u.output), (300, 7));
        let u = m
            .update(Some("u10"), &update((4000, 400), (200, 9)))
            .unwrap();
        assert_eq!((u.input, u.output), (200, 9));
        let u = m
            .update(Some("u11"), &update((4004, 400), (210, 9)))
            .unwrap();
        assert_eq!((u.input, u.output), (210, 9));
    }
}
