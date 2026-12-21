//! The loopback HTTP server (SPEC §7 "Downstream"): streamable HTTP at `/mcp/<slug>` and the
//! OAuth redirect at `/oauth/callback`.
//!
//! - **Host** must name this listener on loopback and any **Origin** must be loopback too
//!   (DNS-rebinding defense the MCP spec requires).
//! - **Never 401**: a missing or revoked session token gets 403, so a harness never mistakes
//!   the gateway for an OAuth-protected server; no protected-resource metadata is served.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::Value;

use super::gateway::{McpGateway, PostReply};
use super::jsonrpc;

pub fn router(gw: Arc<McpGateway>) -> Router {
    Router::new()
        .route(
            "/mcp/{slug}",
            axum::routing::post(post_mcp)
                .get(get_mcp)
                .delete(delete_mcp),
        )
        .route("/oauth/callback", get(oauth_callback))
        .with_state(gw)
}

fn plain(status: u16, msg: &str) -> Response {
    let code = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST);
    debug_assert_ne!(
        code,
        StatusCode::UNAUTHORIZED,
        "the gateway never answers 401"
    );
    let body = jsonrpc::error(&Value::Null, jsonrpc::INVALID_REQUEST, msg);
    (
        code,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

/// Host and Origin checks.
fn check_origin(gw: &McpGateway, headers: &HeaderMap) -> Result<(), Response> {
    let port = gw.addr().map_or(0, |a| a.port());
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let ok_host = [
        format!("127.0.0.1:{port}"),
        format!("localhost:{port}"),
        format!("[::1]:{port}"),
    ];
    if !ok_host.iter().any(|h| h.eq_ignore_ascii_case(host)) {
        return Err(plain(403, "forbidden host"));
    }
    if let Some(origin) = headers.get(header::ORIGIN) {
        let o = origin.to_str().unwrap_or("");
        let ok = [
            format!("http://127.0.0.1:{port}"),
            format!("http://localhost:{port}"),
            format!("http://[::1]:{port}"),
        ];
        if !ok.iter().any(|x| x.eq_ignore_ascii_case(o)) {
            return Err(plain(403, "forbidden origin"));
        }
    }
    Ok(())
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    let v = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = v.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim())
}

fn session_id(headers: &HeaderMap) -> Option<&str> {
    headers.get("mcp-session-id").and_then(|v| v.to_str().ok())
}

async fn post_mcp(
    State(gw): State<Arc<McpGateway>>,
    Path(slug): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(r) = check_origin(&gw, &headers) {
        return r;
    }
    let Some(token) = bearer(&headers) else {
        return plain(403, "missing session token");
    };
    let body: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => {
            let e = jsonrpc::error(&Value::Null, jsonrpc::PARSE_ERROR, "parse error");
            return (
                StatusCode::BAD_REQUEST,
                [(header::CONTENT_TYPE, "application/json")],
                e.to_string(),
            )
                .into_response();
        }
    };
    match gw
        .handle_post(&slug, token, session_id(&headers), body)
        .await
    {
        PostReply::Accepted => StatusCode::ACCEPTED.into_response(),
        PostReply::Status(code, msg) => plain(code, msg),
        PostReply::Json { body, session_id } => {
            let mut r = (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/json")],
                body.to_string(),
            )
                .into_response();
            if let Some(sid) = session_id
                && let Ok(v) = HeaderValue::from_str(&sid)
            {
                r.headers_mut().insert("mcp-session-id", v);
            }
            r
        }
    }
}

/// The session's server-to-client stream: `notifications/tools/list_changed` after sign-in or
/// an upstream change, and a comment every 15 s to keep idle proxies from closing it.
async fn get_mcp(
    State(gw): State<Arc<McpGateway>>,
    Path(slug): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = check_origin(&gw, &headers) {
        return r;
    }
    let Some(token) = bearer(&headers) else {
        return plain(403, "missing session token");
    };
    let Some(sid) = session_id(&headers) else {
        return plain(405, "open a session with initialize first");
    };
    let rx = match gw.open_stream(&slug, token, sid) {
        Ok(rx) => rx,
        Err((code, msg)) => return plain(code, msg),
    };
    let stream = futures::stream::unfold(rx, |mut rx| async move {
        tokio::select! {
            msg = rx.recv() => {
                let msg = msg?;
                Some((Ok::<_, Infallible>(Bytes::from(format!("event: message\ndata: {msg}\n\n"))), rx))
            }
            () = tokio::time::sleep(Duration::from_secs(15)) => {
                Some((Ok(Bytes::from_static(b": keepalive\n\n")), rx))
            }
        }
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| plain(500, "stream"))
}

async fn delete_mcp(
    State(gw): State<Arc<McpGateway>>,
    Path(_slug): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = check_origin(&gw, &headers) {
        return r;
    }
    match (bearer(&headers), session_id(&headers)) {
        (Some(t), Some(sid)) if gw.end_session(t, sid) => StatusCode::OK.into_response(),
        _ => plain(404, "unknown MCP session"),
    }
}

fn page(title: &str, text: &str) -> String {
    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    };
    format!(
        "<!doctype html><meta charset=utf-8><title>{t}</title>\
         <body style=\"font-family:system-ui;max-width:32rem;margin:4rem auto\">\
         <h1>{t}</h1><p>{x}</p></body>",
        t = esc(title),
        x = esc(text)
    )
}

async fn oauth_callback(
    State(gw): State<Arc<McpGateway>>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Response {
    if let Err(r) = check_origin(&gw, &headers) {
        return r;
    }
    let (status, html) = match gw.oauth_callback(query.as_deref().unwrap_or("")).await {
        Ok(name) => (
            StatusCode::OK,
            page(
                "Signed in",
                &format!("tandem is signed in to {name}. You can close this tab."),
            ),
        ),
        Err(e) => (StatusCode::BAD_REQUEST, page("Sign-in failed", &e)),
    };
    (
        status,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        html,
    )
        .into_response()
}
