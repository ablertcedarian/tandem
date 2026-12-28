//! Typed commands the main window may call (and nothing else; see `capabilities/main.json`).

use std::sync::Arc;

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use tandem_client::askpass::Answer;
use tandem_client::bootstrap::Artifacts;
use tandem_client::env::{LocalPort, Progress, SshEnvConfig, SshEnvironment};
use tandem_client::link::{self, LinkEvent, pack_batch};
use tandem_client::ssh::SshOptions;
use tandem_client::web::{WebBundle, WebSync};
use tauri::State;
use tauri::ipc::{Channel, InvokeBody, InvokeResponseBody, Request, Response};
use tokio::sync::mpsc;

use crate::state::{AppState, Conn, PromptEvent, lock};

/// Where an environment lives.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Target {
    /// A machine from the user's ssh config.
    Ssh {
        alias: String,
        #[serde(default)]
        remote_home: Option<String>,
    },
    /// The Mac's own daemon (LaunchAgent) on `~/.tandem/run/daemon.sock`.
    Local,
}

/// Connection status for the webview's `Environment` (it owns retry and resume).
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StatusEvent {
    Progress { progress: Progress },
    Open,
    Rtt { millis: u64 },
    Closed { reason: String },
}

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

fn ssh_env(state: &AppState, alias: &str, remote_home: Option<String>) -> Arc<SshEnvironment> {
    let mut envs = lock(&state.envs);
    envs.entry(alias.to_string())
        .or_insert_with(|| {
            let mut ssh = SshOptions::new(&state.data_dir);
            ssh.control_dir = state.tandem_home.join("cm");
            let mut cfg = SshEnvConfig::new(alias, ssh, Artifacts::from_dir(&state.daemons_dir));
            cfg.remote_home = remote_home;
            cfg.web = WebBundle::from_dir(&state.web_dir);
            match &cfg.web {
                Some(w) => tracing::info!(alias, version = %w.version, "phone web app bundled"),
                None => tracing::info!(
                    alias,
                    dir = %state.web_dir.display(),
                    "no phone web app in this build; not installing one on the remote"
                ),
            }
            Arc::new(SshEnvironment::new(cfg, state.askpass.clone()))
        })
        .clone()
}

/// Raw-channel events for `on_chan` (`apps/ui/src/protocol/tauri.ts` `decodeChanEvent`):
/// `u8 kind | u32 LE label length | label | data`.
pub mod chan {
    pub const OPENED: u8 = 0;
    pub const DATA: u8 = 1;
    pub const CLOSED: u8 = 2;

    pub fn encode(kind: u8, label: &str, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(5 + label.len() + data.len());
        out.push(kind);
        out.extend_from_slice(&(label.len() as u32).to_le_bytes());
        out.extend_from_slice(label.as_bytes());
        out.extend_from_slice(data);
        out
    }
}

/// Opens one connection for `env_id`. Returns at once; progress, payload batches, raw channel
/// bytes (PTY views) and the end arrive on the channels. Called again by the webview for every
/// reconnect.
#[tauri::command]
pub async fn env_connect(
    state: State<'_, AppState>,
    env_id: String,
    target: Target,
    on_batch: Channel<InvokeResponseBody>,
    on_status: Channel<StatusEvent>,
    on_chan: Channel<InvokeResponseBody>,
) -> Result<(), String> {
    let ssh = match &target {
        Target::Ssh { alias, remote_home } => {
            tandem_client::ssh::check_alias(alias).map_err(|e| e.to_string())?;
            Some(ssh_env(&state, alias, remote_home.clone()))
        }
        Target::Local => None,
    };
    let home = state.tandem_home.clone();
    let tandemd = state.tandemd.clone();
    let web = WebBundle::from_dir(&state.web_dir);
    // Names the target only: aliases come from ~/.ssh/config, never credentials.
    let what = match &target {
        Target::Ssh { alias, .. } => format!("ssh {alias}"),
        Target::Local => "local daemon".to_string(),
    };
    tracing::info!(env = %env_id, "connecting to {what}");
    let conns = state.conns.clone();
    let prompts = state.prompts.clone();
    let generation = state.next_generation();
    let id = env_id.clone();
    // Hold the map while spawning so the task cannot look for its slot before it exists.
    let mut all = lock(&state.conns);
    let task = tauri::async_runtime::spawn(async move {
        let status = |s: StatusEvent| {
            let _ = on_status.send(s);
        };
        let (ptx, mut prx) = mpsc::unbounded_channel();
        let forward_progress = {
            let on_status = on_status.clone();
            tauri::async_runtime::spawn(async move {
                while let Some(p) = prx.recv().await {
                    log_progress(&p);
                    let _ = on_status.send(StatusEvent::Progress { progress: p });
                }
            })
        };
        let stream: Result<Box<dyn tandem_client::client::StreamBox>, String> = match &ssh {
            Some(env) => env
                .attach(Some(ptx))
                .await
                .map(|s| Box::new(s) as Box<dyn tandem_client::client::StreamBox>)
                .map_err(|e| e.to_string()),
            None => {
                // No progress to report; an open sender would keep `forward_progress` waiting.
                drop(ptx);
                // The LaunchAgent's daemon, or one the app starts when macOS runs none.
                let agent = crate::launchd::status() == crate::launchd::Status::Enabled;
                crate::local::connect(&home, &tandemd, agent)
                    .await
                    .map(|s| Box::new(s) as Box<dyn tandem_client::client::StreamBox>)
            }
        };
        let _ = forward_progress.await;
        if let Some(env) = &ssh {
            let conn = tandem_client::ssh::conn_id(env.alias());
            if let Err(e) = lock(&prompts).settle_remember(&conn, stream.is_ok()) {
                tracing::warn!("could not remember the password: {e}");
            }
        }
        let stream = match stream {
            Ok(s) => s,
            Err(reason) => {
                tracing::warn!(env = %id, "connect to {what} failed: {reason}");
                return status(StatusEvent::Closed { reason });
            }
        };
        let (handle, mut events) = link::spawn(stream);
        match lock(&conns).get_mut(&id) {
            Some(c) if c.generation == generation => c.link = Some(handle),
            // Superseded by a newer connect or disconnected meanwhile.
            _ => return handle.close(),
        }
        tracing::info!(env = %id, "connected to {what}");
        status(StatusEvent::Open);
        if let Some(env) = &ssh {
            tauri::async_runtime::spawn(sync_web(env.clone()));
        } else if let Some(web) = web {
            tauri::async_runtime::spawn(sync_web_local(home, web));
        }
        let mut got_any = false;
        while let Some(ev) = events.recv().await {
            match ev {
                LinkEvent::Batch(payloads) => {
                    got_any = true;
                    let _ = on_batch.send(InvokeResponseBody::Raw(pack_batch(&payloads)));
                }
                LinkEvent::Rtt(millis) => status(StatusEvent::Rtt { millis }),
                LinkEvent::ChannelOpened(label) => {
                    let _ = on_chan.send(InvokeResponseBody::Raw(chan::encode(
                        chan::OPENED,
                        &label,
                        &[],
                    )));
                }
                LinkEvent::ChannelData(label, data) => {
                    let _ = on_chan.send(InvokeResponseBody::Raw(chan::encode(
                        chan::DATA,
                        &label,
                        &data,
                    )));
                }
                LinkEvent::ChannelClosed(label) => {
                    let _ = on_chan.send(InvokeResponseBody::Raw(chan::encode(
                        chan::CLOSED,
                        &label,
                        &[],
                    )));
                }
                LinkEvent::Closed(reason) => {
                    if got_any {
                        tracing::info!(env = %id, "connection to {what} closed: {reason}");
                    } else {
                        // Before the daemon said anything: an attach or daemon start problem.
                        tracing::warn!(env = %id, "{what} closed before any reply: {reason}");
                    }
                    if !got_any && let Some(env) = &ssh {
                        // Died before the daemon said anything: re-probe next time.
                        env.invalidate().await;
                    }
                    status(StatusEvent::Closed { reason });
                    break;
                }
            }
        }
    });
    let alias = match &target {
        Target::Ssh { alias, .. } => Some(alias.clone()),
        Target::Local => None,
    };
    if let Some(old) = all.insert(
        env_id,
        Conn {
            generation,
            alias,
            link: None,
            task,
        },
    ) {
        if let Some(l) = old.link {
            l.close();
        }
        old.task.abort();
    }
    Ok(())
}

/// Keeps the phone web app in the remote daemon's home at the bundled version, beside the
/// session (see `SshEnvironment::sync_web`: no remote call when it already matches).
async fn sync_web(env: Arc<SshEnvironment>) {
    let alias = env.alias().to_string();
    match env.sync_web().await {
        Ok(None) => {}
        Ok(Some(WebSync::UpToDate { version })) => {
            tracing::info!(alias, version, "phone web app up to date");
        }
        Ok(Some(WebSync::Installed {
            version,
            previous,
            bytes,
            ms,
        })) => {
            let previous = if previous.is_empty() {
                "none"
            } else {
                previous.as_str()
            };
            tracing::info!(
                alias,
                version,
                previous,
                bytes,
                ms,
                "installed the phone web app"
            );
        }
        Err(e) => tracing::warn!(alias, "installing the phone web app failed: {e}"),
    }
}

/// [`sync_web`] for this Mac's own daemon, so a phone can open it too.
async fn sync_web_local(home: std::path::PathBuf, web: WebBundle) {
    match tandem_client::web::sync_local(&home, &web).await {
        Ok(WebSync::UpToDate { version }) => {
            tracing::info!(version, "phone web app up to date on this Mac");
        }
        Ok(WebSync::Installed { version, ms, .. }) => {
            tracing::info!(version, ms, "installed the phone web app on this Mac");
        }
        Err(e) => tracing::warn!("installing the phone web app on this Mac failed: {e}"),
    }
}

/// The bootstrap steps worth keeping: which binary the remote needed and how its upload went
/// (the step where a stale or unsigned bundled daemon shows up). The rest is debug.
fn log_progress(p: &Progress) {
    match p {
        Progress::Probed { target, have, ms } => {
            tracing::info!(target = ?target, installed = have, ms, "probed remote");
        }
        Progress::Uploading { bytes } => tracing::info!(bytes, "uploading tandemd"),
        Progress::Sent { .. } => {}
        Progress::Uploaded { ms } => tracing::info!(ms, "uploaded tandemd"),
        Progress::Attached { total_ms } => tracing::info!(total_ms, "attached"),
        other => tracing::debug!(progress = ?other, "connect progress"),
    }
}

/// One L3 payload from the webview (raw body; header `tandem-env`).
#[tauri::command]
pub fn env_send(state: State<'_, AppState>, request: Request<'_>) -> Result<(), String> {
    let env = header(&request, "tandem-env")?;
    let body = raw_body(&request)?;
    let conns = lock(&state.conns);
    let link = conns
        .get(env)
        .and_then(|c| c.link.as_ref())
        .ok_or("not connected")?;
    if link.send(body) {
        Ok(())
    } else {
        Err("connection closed".into())
    }
}

/// A bulk upload (raw body; headers `tandem-env` and `tandem-upload` = JSON UploadRequest).
/// Returns the daemon's reply payload raw.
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
    let rx = {
        let conns = lock(&state.conns);
        let link = conns
            .get(&env)
            .and_then(|c| c.link.as_ref())
            .ok_or("not connected")?;
        link.upload(label, body)
    };
    let reply = rx.await.map_err(|_| "connection closed".to_string())??;
    Ok(Response::new(reply.to_vec()))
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

/// Input on a daemon-opened raw channel (raw body; headers `tandem-env`, `tandem-label`).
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

/// Credit for raw-channel bytes the webview rendered.
#[tauri::command]
pub fn env_chan_ack(
    state: State<'_, AppState>,
    env_id: String,
    label: String,
    bytes: u32,
) -> Result<(), String> {
    with_link(&state, &env_id, |l| l.channel_ack(label, bytes)).map(|_| ())
}

/// Detaches from a raw channel.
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
    let removed = lock(&state.conns).remove(&env_id);
    if let Some(c) = removed {
        if let Some(l) = c.link {
            l.close();
        }
        c.task.abort();
        // Port forwards ride the master; close them with the last connection to the alias.
        if let Some(alias) = c.alias
            && !lock(&state.conns)
                .values()
                .any(|o| o.alias.as_deref() == Some(alias.as_str()))
            && let Some(env) = lock(&state.envs).get(&alias).cloned()
        {
            tauri::async_runtime::spawn(async move { env.close_all_forwards().await });
        }
    }
}

/// Where askpass prompts go; prompts already waiting are sent at once.
#[tauri::command]
pub fn prompts_subscribe(state: State<'_, AppState>, on_prompt: Channel<PromptEvent>) {
    let mut p = lock(&state.prompts);
    for prompt in p.waiting.values() {
        let _ = on_prompt.send(PromptEvent::Prompt(crate::state::view_of(prompt)));
    }
    p.sink = Some(on_prompt);
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AnswerView {
    Secret {
        value: String,
        #[serde(default)]
        remember: bool,
    },
    AcceptHostKey,
    /// "Yes" to a confirm prompt.
    Confirm,
    Cancel,
}

#[tauri::command]
pub fn prompt_answer(
    state: State<'_, AppState>,
    id: u64,
    answer: AnswerView,
) -> Result<(), String> {
    let prompt = lock(&state.prompts)
        .waiting
        .remove(&id)
        .ok_or("no such prompt")?;
    let conn = prompt.conn.clone();
    // Only prompts bound to the target carry a Keychain account (never a bastion's).
    let key = prompt
        .keychain_key
        .clone()
        .filter(|_| prompt.kind.rememberable());
    let (answer, remember) = match answer {
        AnswerView::Secret { value, remember } => {
            let keep = key.filter(|_| remember).map(|k| (k, value.clone()));
            (Answer::Secret(value), keep)
        }
        AnswerView::AcceptHostKey => (Answer::AcceptHostKey, None),
        AnswerView::Confirm => (Answer::Confirm, None),
        AnswerView::Cancel => (Answer::Cancel, None),
    };
    match prompt.respond(answer) {
        Ok(()) => {
            // Saved by env_connect once this connection's attach succeeds.
            if let Some(r) = remember {
                lock(&state.prompts).remember.insert(conn, r);
            }
            Ok(())
        }
        Err(rejected) => {
            let (prompt, e) = *rejected;
            // Wrong answer type for this prompt: keep it waiting.
            lock(&state.prompts).waiting.insert(prompt.id, prompt);
            Err(e.to_string())
        }
    }
}

/// Host aliases from `~/.ssh/config` for the "Add machine" picker.
#[tauri::command]
pub fn ssh_hosts() -> Vec<String> {
    std::env::var_os("HOME")
        .map(|h| tandem_client::ssh::config_aliases(&std::path::Path::new(&h).join(".ssh/config")))
        .unwrap_or_default()
}

/// Forwards a port on the remote's loopback (a detected dev server, the MCP gateway's OAuth
/// redirect) to this machine over the ssh master; returns the local port. Idempotent per
/// remote port. `local: "same"` insists on the same port number (OAuth `redirect_uri`),
/// `"prefer"` (default) falls back to any free port.
#[tauri::command]
pub async fn forward_open(
    state: State<'_, AppState>,
    alias: String,
    remote_port: u16,
    local: Option<LocalPort>,
) -> Result<u16, String> {
    let env = lock(&state.envs)
        .get(&alias)
        .cloned()
        .ok_or("not connected")?;
    env.open_forward(remote_port, local.unwrap_or(LocalPort::Prefer))
        .await
        .map_err(|e| e.to_string())
}

/// Closes the forward of `remote_port` (chip dismissed, server gone, sign-in finished).
#[tauri::command]
pub async fn forward_close(
    state: State<'_, AppState>,
    alias: String,
    remote_port: u16,
) -> Result<(), String> {
    let Some(env) = lock(&state.envs).get(&alias).cloned() else {
        return Ok(());
    };
    env.close_forward(remote_port)
        .await
        .map_err(|e| e.to_string())
}

/// Opens a web page in the user's browser: a forwarded dev server or an OAuth sign-in page.
/// Only `http:`/`https:` URLs; the webview never gets the opener plugin itself.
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

/// What `artifact_export` does with an artifact (`features/artifacts` in the UI).
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactAction {
    /// Save into `~/Downloads` (a new name if one is taken).
    Save,
    /// Write to a private temp folder and open it in the default app (the browser for HTML/SVG),
    /// outside the app entirely.
    Open,
}

/// The most an artifact may hold; agents' pages are far smaller.
const ARTIFACT_MAX: usize = 32 << 20;

/// A safe file name: the stem's letters, digits, `.`, `-`, `_`, and an allowed extension.
pub fn artifact_file_name(name: &str) -> String {
    const EXTS: &[&str] = &["html", "htm", "svg", "md", "markdown", "txt"];
    let base = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let (stem, ext) = match base.rsplit_once('.') {
        Some((s, e)) if EXTS.contains(&e.to_ascii_lowercase().as_str()) => {
            (s, e.to_ascii_lowercase())
        }
        _ => (base, "txt".to_string()),
    };
    let stem: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .take(80)
        .collect();
    let stem = stem.trim_matches(['.', '-']);
    format!("{}.{ext}", if stem.is_empty() { "artifact" } else { stem })
}

/// `dir/name`, or `dir/stem-2.ext`, ... when taken.
fn free_path(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    let (stem, ext) = name.rsplit_once('.').unwrap_or((name, "txt"));
    let mut path = dir.join(name);
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("{stem}-{n}.{ext}"));
        n += 1;
    }
    path
}

/// Saves an artifact to Downloads, or opens it in the default browser/app. Returns the path.
#[tauri::command]
pub fn artifact_export(
    app: tauri::AppHandle,
    name: String,
    content: String,
    action: ArtifactAction,
) -> Result<String, String> {
    if content.len() > ARTIFACT_MAX {
        return Err(format!(
            "This artifact is too large to export (the limit is {} MB).",
            ARTIFACT_MAX >> 20
        ));
    }
    let name = artifact_file_name(&name);
    let path = match action {
        ArtifactAction::Save => {
            let home = std::env::var_os("HOME").ok_or("no home folder")?;
            let dir = std::path::PathBuf::from(home).join("Downloads");
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            free_path(&dir, &name)
        }
        ArtifactAction::Open => {
            let dir = std::env::temp_dir().join("tandem-artifacts");
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
            }
            free_path(&dir, &name)
        }
    };
    std::fs::write(&path, content.as_bytes()).map_err(|e| e.to_string())?;
    if action == ArtifactAction::Open {
        use tauri_plugin_opener::OpenerExt;
        app.opener()
            .open_path(path.to_string_lossy(), None::<&str>)
            .map_err(|e| e.to_string())?;
    }
    Ok(path.to_string_lossy().into_owned())
}

/// Holds (or releases) the power assertion while the local daemon runs turns. Returns whether
/// one is held; `false` where the daemon holds its own (Linux).
#[tauri::command]
pub fn power_keep_awake(state: State<'_, AppState>, active: bool) -> Result<bool, String> {
    if !cfg!(target_os = "macos") {
        return Ok(false);
    }
    state.power.set(active)
}

/// Dock badge: threads waiting on the user plus turns that finished unseen. `0` clears it.
#[tauri::command]
pub fn set_badge(app: tauri::AppHandle, count: u32) -> Result<(), String> {
    use tauri::Manager;
    let Some(w) = app.get_webview_window("main") else {
        return Ok(());
    };
    w.set_badge_count((count > 0).then_some(i64::from(count)))
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn local_daemon_status() -> crate::launchd::Status {
    crate::launchd::status()
}

#[tauri::command]
pub fn local_daemon_enable() -> Result<crate::launchd::Status, String> {
    crate::launchd::register()
}

#[tauri::command]
pub fn local_daemon_disable() -> Result<crate::launchd::Status, String> {
    crate::launchd::unregister()
}

#[tauri::command]
pub fn local_daemon_open_settings() {
    crate::launchd::open_login_items();
}

/// Startup line per bundled daemon: the signed trusted comment names version, target and
/// SHA-256, so the log says which `tandemd` this build uploads without hashing the binaries.
/// Read unverified here; `Artifacts::load` verifies before any upload.
pub fn log_bundled_daemons(dir: &std::path::Path) {
    let mut found = 0;
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = e.path();
        if path.extension().is_none_or(|x| x != "minisig") {
            continue;
        }
        let comment = std::fs::read_to_string(&path).ok().and_then(|sig| {
            sig.lines()
                .find_map(|l| l.strip_prefix("trusted comment: ").map(str::to_owned))
        });
        found += 1;
        match comment {
            Some(c) => tracing::info!("bundled {c}"),
            None => tracing::warn!("bundled {}: no trusted comment", path.display()),
        }
    }
    if found == 0 {
        tracing::warn!("no bundled daemons in {}", dir.display());
    }
}

/// Severity of a webview log line (`apps/ui/src/state/desktoplog.ts`).
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebLevel {
    Error,
    Warn,
    Info,
}

/// Longest webview line kept; a runaway message must not fill the log in a few calls.
const WEB_LINE_MAX: usize = 8 * 1024;

/// Console errors, uncaught exceptions and failed RPCs from the webview, into the log file
/// (target `webview`). The webview sends no message bodies or secrets, only what it would print
/// to its own console.
#[tauri::command]
pub fn log_webview(level: WebLevel, message: String) {
    let message = web_line(&message);
    match level {
        WebLevel::Error => tracing::error!(target: "webview", "{message}"),
        WebLevel::Warn => tracing::warn!(target: "webview", "{message}"),
        WebLevel::Info => tracing::info!(target: "webview", "{message}"),
    }
}

/// Clips to [`WEB_LINE_MAX`] on a char boundary and indents continuation lines, so a stack
/// trace reads as one entry and cannot forge a line that looks like the shell's own.
fn web_line(message: &str) -> String {
    let mut end = message.len().min(WEB_LINE_MAX);
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = message[..end].trim_end().replace('\n', "\n    ");
    if end < message.len() {
        out.push_str(" [clipped]");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The JSON shapes `apps/ui/src/protocol/tauri.ts` relies on.
    #[test]
    fn ipc_shapes_match_the_webview_types() {
        let t: Target = serde_json::from_value(json!({"kind": "ssh", "alias": "devbox"})).unwrap();
        assert!(matches!(t, Target::Ssh { ref alias, remote_home: None } if alias == "devbox"));
        let t: Target = serde_json::from_value(json!({"kind": "local"})).unwrap();
        assert!(matches!(t, Target::Local));
        assert!(serde_json::from_value::<Target>(json!({"kind": "relay"})).is_err());

        let s = StatusEvent::Progress {
            progress: Progress::Master {
                reused: true,
                ms: 3,
            },
        };
        assert_eq!(
            serde_json::to_value(&s).unwrap(),
            json!({"type": "progress", "progress": {"step": "master", "reused": true, "ms": 3}})
        );
        assert_eq!(
            serde_json::to_value(StatusEvent::Closed { reason: "x".into() }).unwrap(),
            json!({"type": "closed", "reason": "x"})
        );

        let a: AnswerView =
            serde_json::from_value(json!({"type": "secret", "value": "pw", "remember": true}))
                .unwrap();
        assert!(matches!(a, AnswerView::Secret { remember: true, .. }));
        let a: AnswerView = serde_json::from_value(json!({"type": "accept_host_key"})).unwrap();
        assert!(matches!(a, AnswerView::AcceptHostKey));

        let kind = tandem_client::askpass::PromptKind::HostKey {
            fingerprint: Some("SHA256:x".into()),
            key_type: Some("ED25519".into()),
        };
        assert_eq!(
            serde_json::to_value(&kind).unwrap(),
            json!({"type": "host_key", "fingerprint": "SHA256:x", "key_type": "ED25519"})
        );
        assert_eq!(
            serde_json::to_value(crate::launchd::Status::RequiresApproval).unwrap(),
            json!("requires_approval")
        );

        let l: LocalPort = serde_json::from_value(json!("same")).unwrap();
        assert_eq!(l, LocalPort::Same);
        let l: LocalPort = serde_json::from_value(json!("prefer")).unwrap();
        assert_eq!(l, LocalPort::Prefer);

        // The raw-channel event layout `decodeChanEvent` reads.
        assert_eq!(
            chan::encode(chan::DATA, "pty:7", b"hi"),
            [&[1u8, 5, 0, 0, 0][..], b"pty:7", b"hi"].concat()
        );
    }

    #[test]
    fn webview_lines_are_clipped_and_indented() {
        assert_eq!(web_line("a\nb\n"), "a\n    b");
        let long = "é".repeat(WEB_LINE_MAX);
        let out = web_line(&long);
        assert!(out.ends_with(" [clipped]"));
        assert!(out.len() <= WEB_LINE_MAX + " [clipped]".len());
        let l: WebLevel = serde_json::from_value(json!("warn")).unwrap();
        assert!(matches!(l, WebLevel::Warn));
    }

    #[test]
    fn only_web_addresses_open_externally() {
        assert!(check_external_url("http://localhost:5173/").is_ok());
        assert!(check_external_url("https://auth.example.com/authorize?x=1").is_ok());
        assert!(check_external_url("HTTPS://EXAMPLE.COM").is_ok());
        for bad in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "x-apple.systempreferences:com.apple",
            "https://a b",
            "http://x\n",
            "",
        ] {
            assert!(check_external_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn artifact_names_stay_plain_files() {
        assert_eq!(artifact_file_name("report.html"), "report.html");
        assert_eq!(artifact_file_name("../../etc/passwd"), "passwd.txt");
        assert_eq!(artifact_file_name("Todo app v2.HTML"), "Todo-app-v2.html");
        assert_eq!(artifact_file_name("x.app"), "x.app.txt");
        assert_eq!(artifact_file_name("..."), "artifact.txt");
        assert_eq!(artifact_file_name("a\\b.svg"), "b.svg");
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("r.html"), "").unwrap();
        assert_eq!(free_path(dir.path(), "r.html"), dir.path().join("r-2.html"));
        assert_eq!(free_path(dir.path(), "s.svg"), dir.path().join("s.svg"));
    }
}
