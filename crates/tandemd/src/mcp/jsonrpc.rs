//! Small JSON-RPC 2.0 helpers for the gateway. Messages stay `serde_json::Value` so the
//! gateway forwards them verbatim (unknown fields and methods included).

use serde_json::{Value, json};

/// Protocol versions the gateway speaks, newest first. Downstream `initialize` negotiates to
/// the client's version when listed, else to the newest.
pub const PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const INTERNAL_ERROR: i64 = -32603;
/// Server-defined: the upstream is unreachable or not signed in.
pub const UPSTREAM_UNAVAILABLE: i64 = -32002;
/// Server-defined: refused by tandem's policy.
pub const POLICY_DENIED: i64 = -32003;

pub fn method(msg: &Value) -> Option<&str> {
    msg.get("method").and_then(Value::as_str)
}

pub fn id(msg: &Value) -> Option<&Value> {
    msg.get("id").filter(|v| !v.is_null())
}

pub fn is_request(msg: &Value) -> bool {
    method(msg).is_some() && id(msg).is_some()
}

pub fn is_notification(msg: &Value) -> bool {
    method(msg).is_some() && id(msg).is_none()
}

pub fn is_response(msg: &Value) -> bool {
    method(msg).is_none() && (msg.get("result").is_some() || msg.get("error").is_some())
}

pub fn result(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

pub fn error(id: &Value, code: i64, message: impl Into<String>) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message.into()}})
}

pub fn request(id: &Value, method: &str, params: Option<Value>) -> Value {
    match params {
        Some(p) => json!({"jsonrpc": "2.0", "id": id, "method": method, "params": p}),
        None => json!({"jsonrpc": "2.0", "id": id, "method": method}),
    }
}

pub fn notification(method: &str, params: Option<Value>) -> Value {
    match params {
        Some(p) => json!({"jsonrpc": "2.0", "method": method, "params": p}),
        None => json!({"jsonrpc": "2.0", "method": method}),
    }
}

/// A `tools/call` result that reports a failure to the model (never a protocol error, which
/// harnesses may treat as a broken server).
pub fn tool_error(text: impl Into<String>) -> Value {
    json!({"content": [{"type": "text", "text": text.into()}], "isError": true})
}

pub fn tool_text(text: impl Into<String>) -> Value {
    json!({"content": [{"type": "text", "text": text.into()}]})
}

/// The protocol version to answer a client asking for `wanted`.
pub fn negotiate(wanted: Option<&str>) -> &'static str {
    wanted
        .and_then(|w| PROTOCOL_VERSIONS.iter().find(|v| **v == w).copied())
        .unwrap_or(PROTOCOL_VERSIONS[0])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify() {
        assert!(is_request(&request(&json!(1), "ping", None)));
        assert!(is_notification(&notification(
            "notifications/initialized",
            None
        )));
        assert!(is_response(&result(&json!(1), json!({}))));
        assert!(is_response(&error(&json!("a"), -1, "x")));
        assert!(!is_request(&json!({"method": "x", "id": null})));
        assert_eq!(negotiate(Some("2025-03-26")), "2025-03-26");
        assert_eq!(negotiate(Some("1999-01-01")), PROTOCOL_VERSIONS[0]);
        assert_eq!(negotiate(None), PROTOCOL_VERSIONS[0]);
    }
}
