//! Daemon-owned terminals (SPEC §8). ACP `terminal/*` (M1) and the terminal pane (M4) both go
//! through [`PtyService`], so every viewer of a session sees the same PTY.
//!
//! - [`manager`] — [`PtyManager`], the real service: `portable-pty` processes, fan-out to
//!   viewers, exit tracking
//! - [`screen`] — daemon-side VT state and re-attach snapshots
//! - [`ports`] — dev-server port detection from `/proc`
//! - [`acp`] — ACP `terminal/*` methods on top of [`PtyService`]
//! - [`reap`] — finding every process a closed terminal left behind
//! - [`ops`] — in-memory op_id dedup for `pty.*` mutations
//!
//! Clients reach a PTY through a mux channel per viewer (`tandem_proto::pty_wire`); the
//! connection loop in [`crate::conn`] pumps it.

pub mod acp;
pub mod manager;
pub mod ops;
pub mod ports;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub mod ports_macos;
pub mod reap;
pub mod screen;
#[cfg(target_os = "linux")]
mod sockdiag;
#[cfg(test)]
mod tests;

pub use manager::{PtyConfig, PtyManager, Viewer, ViewerMsg, resolve_cwd};

use std::path::PathBuf;

use futures::future::BoxFuture;
use tandem_proto::{PtyId, ThreadId};
use tokio::sync::mpsc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtySpec {
    pub thread_id: Option<ThreadId>,
    pub cwd: PathBuf,
    pub cols: u16,
    pub rows: u16,
    /// `None` runs the user's login shell.
    pub command: Option<Vec<String>>,
    pub env: Vec<(String, String)>,
    /// Started for an agent (ACP `terminal/create`), not by a person (`pty.open`). Only agent
    /// PTYs are shared with a session's members under `share.pty_view` ([`PtyService::thread_of`]):
    /// the owner's own shells stay owner-only even when opened beside a thread.
    pub agent: bool,
}

/// Rendered screen for re-attach: the client paints this, then applies live bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenSnapshot {
    pub cols: u16,
    pub rows: u16,
    /// VT sequence that reproduces the screen, cursor and modes on a blank terminal.
    pub vt: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PtyExit {
    Code(i32),
    Signal(i32),
}

#[derive(Debug)]
pub struct PtyHandle {
    pub id: PtyId,
    /// Raw output; bounded so a flooding program is paced by the mux's byte credits.
    pub output: mpsc::Receiver<Vec<u8>>,
}

#[derive(Debug, thiserror::Error)]
pub enum PtyError {
    #[error("no such pty")]
    NotFound,
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("terminals are not built yet (M4)")]
    NotBuilt,
}

pub trait PtyService: Send + Sync {
    fn open(&self, spec: PtySpec) -> BoxFuture<'_, Result<PtyHandle, PtyError>>;
    /// Another output receiver for an existing PTY, starting after `snapshot`.
    fn attach(&self, id: PtyId) -> BoxFuture<'_, Result<(ScreenSnapshot, PtyHandle), PtyError>>;
    fn write(&self, id: PtyId, data: &[u8]) -> Result<(), PtyError>;
    fn resize(&self, id: PtyId, cols: u16, rows: u16) -> Result<(), PtyError>;
    /// Hangs up the process group; resolves with its exit status.
    fn close(&self, id: PtyId) -> BoxFuture<'_, Result<PtyExit, PtyError>>;
    /// Live PTYs of `thread_id` (all of them for `None`), for `pty.list`.
    fn list(&self, thread_id: Option<ThreadId>) -> Vec<PtyId> {
        let _ = thread_id;
        Vec::new()
    }
    /// The agent thread an agent PTY (an ACP terminal, [`PtySpec::agent`]) belongs to; `None`
    /// for the owner's own PTYs (`pty.open`, with or without a thread: an interactive login
    /// shell whose output is never projected) and unknown ids. Dispatch resolves `pty.attach`/
    /// `pty.input`/`pty.resize`/`pty.close` through this before `authorize`, and `pty.list`
    /// filters a member's answer with it (M5 §5): everything else stays owner-only.
    fn thread_of(&self, id: PtyId) -> Option<ThreadId> {
        let _ = id;
        None
    }
    /// Resolves when the process exits on its own or after `close` (a PTY whose output channel
    /// closed has exited; this says how).
    fn wait(&self, id: PtyId) -> BoxFuture<'_, Result<PtyExit, PtyError>> {
        let _ = id;
        Box::pin(async { Err(PtyError::NotBuilt) })
    }
    /// Keeps the port scan running while the guard lives: held by a thread actor for as long
    /// as its harness session is open. `pid` is the session's harness process (the CLI, or the
    /// Codex app-server shared by an account's threads), whose descendants are scanned; its
    /// own sockets are not offered (SPEC §8).
    fn watch_ports(&self, thread: ThreadId, pid: Option<u32>) -> Option<PortWatchGuard> {
        let _ = (thread, pid);
        None
    }
}

/// See [`PtyService::watch_ports`]; dropping it lets the scan idle again.
pub struct PortWatchGuard(Option<Box<dyn FnOnce() + Send + Sync>>);

impl PortWatchGuard {
    pub fn new(on_drop: impl FnOnce() + Send + Sync + 'static) -> Self {
        Self(Some(Box::new(on_drop)))
    }
}

impl Drop for PortWatchGuard {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f();
        }
    }
}

impl std::fmt::Debug for PortWatchGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PortWatchGuard")
    }
}

/// Stand-in until M4: every operation fails cleanly, so ACP agents get a terminal error
/// instead of a hang.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoPty;

impl PtyService for NoPty {
    fn open(&self, _spec: PtySpec) -> BoxFuture<'_, Result<PtyHandle, PtyError>> {
        Box::pin(async { Err(PtyError::NotBuilt) })
    }

    fn attach(&self, _id: PtyId) -> BoxFuture<'_, Result<(ScreenSnapshot, PtyHandle), PtyError>> {
        Box::pin(async { Err(PtyError::NotBuilt) })
    }

    fn write(&self, _id: PtyId, _data: &[u8]) -> Result<(), PtyError> {
        Err(PtyError::NotBuilt)
    }

    fn resize(&self, _id: PtyId, _cols: u16, _rows: u16) -> Result<(), PtyError> {
        Err(PtyError::NotBuilt)
    }

    fn close(&self, _id: PtyId) -> BoxFuture<'_, Result<PtyExit, PtyError>> {
        Box::pin(async { Err(PtyError::NotBuilt) })
    }
}
