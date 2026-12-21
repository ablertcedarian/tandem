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

/// `thread/tokenUsage/updated.tokenUsage` → meter. Codex counts cache reads inside
/// `inputTokens`; context fill is `last.totalTokens / modelContextWindow`
/// (`CodexAdapterV2.ts:316-329`).
pub fn token_usage(tu: &Value) -> Option<TokenUsage> {
    let total = tu.get("total")?;
    let n = |v: &Value, k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
    Some(TokenUsage {
        input: n(total, "inputTokens"),
        output: n(total, "outputTokens"),
        cached_input: n(total, "cachedInputTokens"),
        reasoning: n(total, "reasoningOutputTokens"),
        context_window: tu.get("modelContextWindow").and_then(Value::as_u64),
        context_used: tu
            .get("last")
            .and_then(|l| l.get("totalTokens"))
            .and_then(Value::as_u64),
    })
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

    #[test]
    fn token_usage_maps_context_fill() {
        let u = token_usage(
            &json!({"total": {"inputTokens": 100, "cachedInputTokens": 60,
            "outputTokens": 7, "reasoningOutputTokens": 3, "totalTokens": 107},
            "last": {"totalTokens": 50}, "modelContextWindow": 1000}),
        )
        .unwrap();
        assert_eq!(u.input, 100);
        assert_eq!(u.cached_input, 60);
        assert_eq!(u.context_used, Some(50));
        assert_eq!(u.context_window, Some(1000));
    }
}
