//! Process-wide state of the phone app: live relay links by environment id. The same shape as
//! the desktop's `AppState` fields that `relay_env.rs` (shared by `#[path]`) uses.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use tandem_client::link::LinkHandle;

#[derive(Debug)]
pub struct Conn {
    pub generation: u64,
    /// Always `None` here (ssh aliases are a desktop thing); kept for the shared module.
    pub alias: Option<String>,
    pub link: Option<LinkHandle>,
    pub task: tauri::async_runtime::JoinHandle<()>,
}

#[derive(Debug)]
pub struct AppState {
    pub conns: Arc<Mutex<HashMap<String, Conn>>>,
    /// App data dir (the non-Apple key store fallback; on iOS secrets go to the keychain).
    pub data_dir: PathBuf,
    generation: AtomicU64,
}

impl AppState {
    pub fn new(app: &tauri::AppHandle) -> Result<Self, Box<dyn std::error::Error>> {
        use tauri::Manager;
        Ok(Self {
            conns: Arc::default(),
            data_dir: app.path().app_data_dir()?,
            generation: AtomicU64::new(1),
        })
    }

    pub fn next_generation(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::Relaxed)
    }
}

pub fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}
