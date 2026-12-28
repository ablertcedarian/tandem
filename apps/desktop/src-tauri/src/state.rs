//! Process-wide state: the askpass server, SSH environments by alias, live links by
//! environment id, and prompts waiting for the webview.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use serde::Serialize;
use tandem_client::askpass::{Answer, AskpassEvent, AskpassServer, Prompt, PromptKind};
use tandem_client::env::SshEnvironment;
use tandem_client::link::LinkHandle;
use tauri::ipc::Channel;
use tokio::sync::mpsc;

/// A prompt as the webview renders it. `text` is remote-controlled: shown as plain text only.
#[derive(Debug, Clone, Serialize)]
pub struct PromptView {
    pub id: u64,
    pub host: String,
    pub kind: PromptKind,
    pub text: String,
    /// Offer "Remember in Keychain": only passwords whose prompt names the connection's
    /// resolved target (never a bastion's), SPEC §9.
    pub rememberable: bool,
}

/// What the webview's prompt channel carries.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PromptEvent {
    Prompt(PromptView),
    /// The prompt's ssh is gone (or the attach ended): close the dialog.
    Withdrawn {
        id: u64,
    },
}

pub fn view_of(p: &Prompt) -> PromptView {
    PromptView::of(p)
}

impl PromptView {
    fn of(p: &Prompt) -> Self {
        Self {
            id: p.id,
            host: p.host.clone(),
            kind: p.kind.clone(),
            text: p.text.clone(),
            rememberable: p.keychain_key.is_some() && crate::keychain::available(),
        }
    }
}

#[derive(Debug)]
pub struct Conn {
    /// Distinguishes this connect from a later one for the same environment.
    pub generation: u64,
    /// The ssh alias for ssh targets (its port forwards close with the last connection).
    pub alias: Option<String>,
    pub link: Option<LinkHandle>,
    pub task: tauri::async_runtime::JoinHandle<()>,
}

#[derive(Debug)]
pub struct AppState {
    pub askpass: Arc<AskpassServer>,
    pub envs: Mutex<HashMap<String, Arc<SshEnvironment>>>,
    pub conns: Arc<Mutex<HashMap<String, Conn>>>,
    generation: std::sync::atomic::AtomicU64,
    pub prompts: Arc<Mutex<Pending>>,
    /// `~/.tandem` (control sockets must stay short: macOS caps unix paths at 104 bytes).
    pub tandem_home: PathBuf,
    /// The bundled `tandemd` for this Mac (a sidecar, like the askpass helper).
    pub tandemd: PathBuf,
    /// App data/log dir for ssh master logs.
    pub data_dir: PathBuf,
    /// Bundled signed daemons (`resources/daemons`).
    pub daemons_dir: PathBuf,
    /// The bundled phone web app (`resources/web`: `tandem-web.tar` + `tandem-web.version`).
    pub web_dir: PathBuf,
    /// The power assertion while the local daemon runs turns (macOS).
    pub power: crate::power::PlatformKeepAwake,
}

/// Prompts not answered yet and where to show new ones.
#[derive(Default)]
pub struct Pending {
    pub waiting: HashMap<u64, Prompt>,
    pub sink: Option<Channel<PromptEvent>>,
    /// Keychain accounts whose remembered password was already tried this launch (a second
    /// prompt means it was wrong, so it goes to the user).
    pub keychain_tried: std::collections::HashSet<String>,
    /// "Remember" answers by askpass connection, saved only once that connection's attach
    /// succeeds (a wrong password is never stored): conn -> (keychain account, password).
    pub remember: HashMap<String, (String, String)>,
}

impl Pending {
    /// After an attach of `conn` ends: keep the remembered password only if it worked.
    pub fn settle_remember(&mut self, conn: &str, connected: bool) -> Result<(), String> {
        match self.remember.remove(conn) {
            Some((key, pw)) if connected => crate::keychain::set(&key, &pw),
            _ => Ok(()),
        }
    }
}

impl std::fmt::Debug for Pending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pending")
            .field("waiting", &self.waiting.len())
            .field("sink", &self.sink.is_some())
            .finish_non_exhaustive()
    }
}

pub fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl AppState {
    pub fn new(app: &tauri::AppHandle) -> Result<Self, Box<dyn std::error::Error>> {
        use tauri::Manager;
        let home = std::env::var_os("HOME").ok_or("HOME is not set")?;
        let tandem_home = PathBuf::from(home).join(".tandem");
        let data_dir = app.path().app_data_dir()?;
        let resources = app
            .path()
            .resource_dir()
            .unwrap_or_else(|_| data_dir.clone());
        let daemons_dir = resources.join("daemons");
        let web_dir = resources.join("web");
        // Sidecars sit next to the main executable in the bundle (Contents/MacOS) and in
        // `target/<profile>` during development.
        let exe = std::env::current_exe()?;
        let helper = exe
            .parent()
            .ok_or("no executable dir")?
            .join("tandem-askpass");
        let tandemd = helper.with_file_name("tandemd");
        let (askpass, rx) = AskpassServer::start(helper)?;
        let prompts: Arc<Mutex<Pending>> = Arc::default();
        tauri::async_runtime::spawn(route_prompts(rx, prompts.clone()));
        Ok(Self {
            askpass: Arc::new(askpass),
            envs: Mutex::default(),
            conns: Arc::default(),
            generation: std::sync::atomic::AtomicU64::new(1),
            prompts,
            tandem_home,
            tandemd,
            data_dir,
            daemons_dir,
            web_dir,
            power: crate::power::platform(),
        })
    }
}

impl AppState {
    pub fn next_generation(&self) -> u64 {
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }
}

/// Answers from the Keychain when allowed, else parks the prompt for the webview.
async fn route_prompts(
    mut rx: mpsc::UnboundedReceiver<AskpassEvent>,
    pending: Arc<Mutex<Pending>>,
) {
    while let Some(ev) = rx.recv().await {
        let p = match ev {
            AskpassEvent::Prompt(p) => p,
            AskpassEvent::Withdrawn { id } => {
                let mut st = lock(&pending);
                if st.waiting.remove(&id).is_some()
                    && let Some(sink) = &st.sink
                {
                    let _ = sink.send(PromptEvent::Withdrawn { id });
                }
                continue;
            }
        };
        // Only a prompt bound to the target (keychain_key) may be filled from the Keychain.
        if p.kind == PromptKind::Password
            && let Some(key) = p.keychain_key.clone()
        {
            let first_try = lock(&pending).keychain_tried.insert(key.clone());
            if first_try && let Some(pw) = crate::keychain::get(&key) {
                let _ = p.respond(Answer::Secret(pw));
                continue;
            }
        }
        let mut st = lock(&pending);
        let view = PromptView::of(&p);
        st.waiting.insert(p.id, p);
        if let Some(sink) = &st.sink {
            let _ = sink.send(PromptEvent::Prompt(view));
        }
    }
}
