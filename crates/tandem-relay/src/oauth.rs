//! `GET|POST /v1/oauth/cb/<daemon_id>`: the browser leg of an MCP sign-in started from a client
//! that cannot take a loopback redirect (`M5-INTERFACES.md` §3.6). The relay forwards the
//! opaque query (or `form_post` body) to the daemon and renders a fixed page from its answer.
//! PKCE keeps the code useless to the relay; nothing here is logged.

use std::sync::Arc;

use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use tandem_proto::relay::RelayToDaemon;
use tokio::sync::oneshot;

use crate::state::Relay;

/// Largest query or form body forwarded.
pub const MAX_QUERY: usize = 8 * 1024;

pub async fn forward(relay: Arc<Relay>, daemon_id: &str, query: String) -> Response {
    if query.len() > MAX_QUERY {
        return page(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Sign-in failed",
            "The request was too large.",
        );
    }
    let Some(daemon) = relay.daemon(daemon_id).filter(|d| !d.is_closed()) else {
        return page(
            StatusCode::NOT_FOUND,
            "Sign-in failed",
            "The computer that started this sign-in is not connected. Start the sign-in again.",
        );
    };
    let id = relay.next_oauth_id();
    let (tx, rx) = oneshot::channel();
    daemon.oauth_waiters.lock().insert(id, tx);
    daemon.send_text(&RelayToDaemon::OauthCallback { id, query });
    let result = tokio::time::timeout(relay.config.timers.oauth_timeout, rx).await;
    daemon.oauth_waiters.lock().remove(&id);
    match result {
        Ok(Ok((true, message))) => page(
            StatusCode::OK,
            "Signed in",
            message
                .as_deref()
                .unwrap_or("You can close this tab and go back to tandem."),
        ),
        Ok(Ok((false, message))) => page(
            StatusCode::BAD_REQUEST,
            "Sign-in failed",
            message.as_deref().unwrap_or("Start the sign-in again."),
        ),
        Ok(Err(_)) => page(
            StatusCode::BAD_GATEWAY,
            "Sign-in failed",
            "The computer disconnected. Start the sign-in again.",
        ),
        Err(_) => page(
            StatusCode::GATEWAY_TIMEOUT,
            "Sign-in failed",
            "The computer did not answer in time. Start the sign-in again.",
        ),
    }
}

/// A static page: no scripts, no external resources, not cacheable, not frameable.
pub fn page(status: StatusCode, title: &str, message: &str) -> Response {
    let message: String = message
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(300)
        .collect();
    let body = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>{t}</title></head><body><h1>{t}</h1><p>{m}</p></body></html>",
        t = escape(title),
        m = escape(&message)
    );
    let mut headers = HeaderMap::new();
    for (k, v) in [
        (header::CONTENT_TYPE, "text/html; charset=utf-8"),
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; frame-ancestors 'none'",
        ),
        (header::CACHE_CONTROL, "no-store"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::X_FRAME_OPTIONS, "DENY"),
    ] {
        headers.insert(k, HeaderValue::from_static(v));
    }
    (status, headers, body).into_response()
}

pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_markup() {
        assert_eq!(escape("<b a='1'>&\u{7}"), "&lt;b a=&#39;1&#39;&gt;&amp;");
    }
}
