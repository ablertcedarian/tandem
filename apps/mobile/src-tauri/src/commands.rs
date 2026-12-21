//! The link commands the webview's desktop transport (`apps/ui/src/protocol/tauri.ts`) calls
//! once a relay environment is connected, by environment id; the same contract as the desktop
//! shell's (`apps/desktop/src-tauri/src/commands.rs`), without ssh.

use bytes::Bytes;
use tauri::State;
use tauri::ipc::{InvokeBody, Request, Response};

use crate::state::{AppState, lock};

fn header<'a>(req: &'a Request<'_>, name: &str) -> Result<&'a str, String> {
    req.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| format!("missing {name} header"))
}

fn raw_body(req: &Request<'_>) -> Result<Bytes, String> {
    match req.body() {
        InvokeBody::Raw(b) => Ok(Bytes::copy_from_slice(b)),
        InvokeBody::Json(_) => Err("expected a raw body".into()),
    }
}

fn with_link<R>(
    state: &AppState,
    env: &str,
    f: impl FnOnce(&tandem_client::link::LinkHandle) -> R,
) -> Result<R, String> {
    let conns = lock(&state.conns);
    let link = conns
        .get(env)
        .and_then(|c| c.link.as_ref())
        .ok_or("not connected")?;
    Ok(f(link))
}

/// One L3 payload from the webview (raw body; header `tandem-env`).
#[tauri::command]
pub fn env_send(state: State<'_, AppState>, request: Request<'_>) -> Result<(), String> {
    let env = header(&request, "tandem-env")?;
    let body = raw_body(&request)?;
    if with_link(&state, env, |l| l.send(body))? {
        Ok(())
    } else {
        Err("connection closed".into())
    }
}

/// A bulk upload (attachments): raw body, headers `tandem-env` and `tandem-upload`.
#[tauri::command]
pub async fn env_upload(
    state: State<'_, AppState>,
    request: Request<'_>,
) -> Result<Response, String> {
    let env = header(&request, "tandem-env")?.to_string();
    let label = header(&request, "tandem-upload")?;
    serde_json::from_str::<serde_json::Value>(label)
        .map_err(|e| format!("bad upload label: {e}"))?;
    let label = Bytes::copy_from_slice(label.as_bytes());
    let body = raw_body(&request)?;
    let rx = with_link(&state, &env, |l| l.upload(label, body))?;
    let reply = rx.await.map_err(|_| "connection closed".to_string())??;
    Ok(Response::new(reply.to_vec()))
}

#[tauri::command]
pub fn env_chan_send(state: State<'_, AppState>, request: Request<'_>) -> Result<(), String> {
    let env = header(&request, "tandem-env")?;
    let label = header(&request, "tandem-label")?.to_string();
    let body = raw_body(&request)?;
    if with_link(&state, env, |l| l.channel_send(label, body))? {
        Ok(())
    } else {
        Err("connection closed".into())
    }
}

#[tauri::command]
pub fn env_chan_ack(
    state: State<'_, AppState>,
    env_id: String,
    label: String,
    bytes: u32,
) -> Result<(), String> {
    with_link(&state, &env_id, |l| l.channel_ack(label, bytes)).map(|_| ())
}

#[tauri::command]
pub fn env_chan_close(
    state: State<'_, AppState>,
    env_id: String,
    label: String,
) -> Result<(), String> {
    with_link(&state, &env_id, |l| l.channel_close(label)).map(|_| ())
}

#[tauri::command]
pub fn env_disconnect(state: State<'_, AppState>, env_id: String) {
    if let Some(c) = lock(&state.conns).remove(&env_id) {
        if let Some(l) = c.link {
            l.close();
        }
        c.task.abort();
    }
}

/// Opens an http(s) page in Safari (OAuth sign-in, links from content after confirmation).
#[tauri::command]
pub fn open_external(app: tauri::AppHandle, url: String) -> Result<(), String> {
    let url = check_external_url(&url)?;
    use tauri_plugin_opener::OpenerExt;
    app.opener()
        .open_url(url, None::<&str>)
        .map_err(|e| e.to_string())
}

pub fn check_external_url(url: &str) -> Result<&str, String> {
    let lower = url.trim().to_ascii_lowercase();
    let ok = (lower.starts_with("https://") || lower.starts_with("http://"))
        && !url.chars().any(|c| c.is_control() || c.is_whitespace());
    if ok {
        Ok(url)
    } else {
        Err("only http(s) addresses can be opened".into())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_web_urls_open() {
        assert!(super::check_external_url("https://example.com/a").is_ok());
        for bad in [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "tandem://pair#x",
            "https://a b",
        ] {
            assert!(super::check_external_url(bad).is_err(), "{bad}");
        }
    }
}

/// The last `tandem://pair#…` / `tandem://join#…` link the OS opened the app with, until the page
/// takes it (`take_opened_link`). Kept here because a cold start delivers it before the page runs.
static OPENED_LINK: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Keeps `url` if it is a tandem pairing or invite link; returns whether it was kept.
pub fn keep_opened_link(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    let ok = (lower.starts_with("tandem://pair#") || lower.starts_with("tandem://join#"))
        && url.len() <= 8192
        && !url.chars().any(|c| c.is_control() || c.is_whitespace());
    if ok {
        *OPENED_LINK.lock().unwrap_or_else(|e| e.into_inner()) = Some(url.to_owned());
    }
    ok
}

#[tauri::command]
pub fn take_opened_link() -> Option<String> {
    OPENED_LINK.lock().unwrap_or_else(|e| e.into_inner()).take()
}

#[cfg(test)]
mod opened_link_tests {
    #[test]
    fn keeps_only_tandem_links() {
        assert!(!super::keep_opened_link("https://example.com/#x"));
        assert!(!super::keep_opened_link("tandem://pair#a b"));
        assert!(super::keep_opened_link("tandem://pair#abc"));
        assert_eq!(super::take_opened_link().as_deref(), Some("tandem://pair#abc"));
        assert_eq!(super::take_opened_link(), None);
    }
}
