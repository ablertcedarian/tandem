//! One SSH environment end to end (SPEC §9, §11.1): resolve the alias, get a ControlMaster,
//! probe, upload the signed daemon if needed, and attach. [`SshEnvironment::attach`] is called
//! for the first connect and for every reconnect: the master and the probe result are reused
//! while they stay valid, so a reconnect over a live master is one `ssh -O check` plus the
//! attach channel. The protocol-level resume (Hello cursors, op_id re-send) belongs to whoever
//! speaks L3 on top: the webview's `Environment`, or [`crate::client::Session`].
//!
//! The connect deadline counts network time only: it pauses while an askpass dialog waits for
//! the user (comparing a fingerprint can take minutes), and the daemon upload is exempt from it
//! and has a stall budget instead ([`UPLOAD_STALL`]), so a 9 MB first install over a slow
//! uplink is not cut off and restarted from zero on every retry.

use std::path::PathBuf;
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::sync::{Mutex, mpsc};

use crate::askpass::AskpassServer;
use crate::bootstrap::{self, Artifacts, AttachedStream, Probe, VerifiedBinary};
use crate::ssh::{CONNECT_DEADLINE, Master, MasterKind, SshError, SshOptions};
use crate::web::{WebBundle, WebSync};

/// Longest an upload may go without ssh taking another chunk.
pub const UPLOAD_STALL: Duration = Duration::from_secs(30);
/// How often the deadline clock samples prompt and upload state.
const TICK: Duration = Duration::from_millis(100);

/// While uploading: when ssh last took bytes. `None` outside the upload.
#[derive(Debug, Default)]
struct UploadClock(std::sync::Mutex<Option<Instant>>);

impl UploadClock {
    fn set(&self, v: Option<Instant>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = v;
    }
    fn idle(&self) -> Option<Duration> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .map(|t| t.elapsed())
    }
}

/// Withdraws the connection's leftover askpass dialogs when the attach ends or is dropped.
struct CancelPrompts<'a> {
    askpass: &'a AskpassServer,
    conn: String,
}

impl Drop for CancelPrompts<'_> {
    fn drop(&mut self) {
        self.askpass.cancel_conn(&self.conn);
    }
}

/// Progress for the connect UI and for `bench/ssh` timings.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum Progress {
    Resolving,
    Master {
        reused: bool,
        ms: u64,
    },
    Probing,
    Probed {
        target: Option<String>,
        have: bool,
        ms: u64,
    },
    Uploading {
        bytes: u64,
    },
    /// Bytes of the upload written so far (at most about one event per percent).
    Sent {
        sent: u64,
        total: u64,
    },
    Uploaded {
        ms: u64,
    },
    Attaching,
    Attached {
        total_ms: u64,
    },
}

#[derive(Debug, Clone)]
pub struct SshEnvConfig {
    pub alias: String,
    pub ssh: SshOptions,
    /// Remote state directory (default: the remote's `~/.tandem`).
    pub remote_home: Option<String>,
    pub artifacts: Artifacts,
    /// Pinned minisign public key (base64).
    pub public_key: String,
    pub deadline: Duration,
    /// Upload stall budget (see [`UPLOAD_STALL`]).
    pub upload_stall: Duration,
    /// The phone web app to keep installed there ([`SshEnvironment::sync_web`]).
    pub web: Option<WebBundle>,
}

impl SshEnvConfig {
    pub fn new(alias: &str, ssh: SshOptions, artifacts: Artifacts) -> Self {
        Self {
            alias: alias.to_string(),
            ssh,
            remote_home: None,
            artifacts,
            public_key: crate::sign::PINNED_PUBLIC_KEY.trim().to_string(),
            deadline: CONNECT_DEADLINE,
            upload_stall: UPLOAD_STALL,
            web: None,
        }
    }
}

#[derive(Debug)]
struct Cached {
    master: Option<Master>,
    /// Remote home and installed version from the last successful bootstrap.
    installed: Option<(String, String)>,
    /// What the last probe saw of the web app; `None` until a probe ran.
    web: Option<RemoteWeb>,
}

/// The web app side of a probe.
#[derive(Debug, Clone)]
struct RemoteWeb {
    home: String,
    /// Installed version (empty: none).
    version: String,
    gzip: bool,
}

/// A remote machine reached over ssh.
#[derive(Debug)]
pub struct SshEnvironment {
    cfg: SshEnvConfig,
    askpass: Arc<AskpassServer>,
    state: Mutex<Cached>,
    /// Port forwards on the master this environment opened: remote port → local port.
    forwards: Mutex<std::collections::BTreeMap<u16, u16>>,
    /// One web app sync at a time (two attaches racing must not upload twice).
    web_sync: Mutex<()>,
}

/// Longest a web app upload may take (it runs beside the session, not in the connect path).
pub const WEB_SYNC_TIMEOUT: Duration = Duration::from_secs(600);

/// Which local port a forward may use ([`SshEnvironment::open_forward`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalPort {
    /// Exactly the remote port number: an OAuth loopback redirect names it in `redirect_uri`,
    /// so the browser on this machine must reach the daemon's listener on the same port.
    Same,
    /// The remote port number when it is free here, else any free port (dev servers: the URL
    /// stays recognizable).
    Prefer,
}

impl SshEnvironment {
    pub fn new(cfg: SshEnvConfig, askpass: Arc<AskpassServer>) -> Self {
        Self {
            cfg,
            askpass,
            state: Mutex::new(Cached {
                master: None,
                installed: None,
                web: None,
            }),
            forwards: Mutex::default(),
            web_sync: Mutex::default(),
        }
    }

    pub fn alias(&self) -> &str {
        &self.cfg.alias
    }

    /// Connects (within the deadline, see the module docs) and returns the attached byte
    /// stream. Dropping the future cancels: every ssh child dies with it and its waiting
    /// prompts are withdrawn.
    pub async fn attach(
        &self,
        progress: Option<mpsc::UnboundedSender<Progress>>,
    ) -> Result<AttachedStream, SshError> {
        let conn = crate::ssh::conn_id(&self.cfg.alias);
        let _cancel = CancelPrompts {
            askpass: &self.askpass,
            conn: conn.clone(),
        };
        let upload = Arc::new(UploadClock::default());
        let work = self.attach_inner(progress, upload.clone());
        tokio::pin!(work);
        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut spent = Duration::ZERO;
        let mut last = Instant::now();
        loop {
            tokio::select! {
                r = &mut work => return r,
                _ = tick.tick() => {
                    let now = Instant::now();
                    let dt = now - last;
                    last = now;
                    match upload.idle() {
                        Some(idle) if idle > self.cfg.upload_stall => {
                            return Err(SshError::UploadStalled(self.cfg.upload_stall));
                        }
                        Some(_) => {}
                        None if self.askpass.waiting(&conn) > 0 => {}
                        None => spent += dt,
                    }
                    if spent >= self.cfg.deadline {
                        return Err(SshError::Timeout(self.cfg.deadline));
                    }
                }
            }
        }
    }

    async fn attach_inner(
        &self,
        progress: Option<mpsc::UnboundedSender<Progress>>,
        upload: Arc<UploadClock>,
    ) -> Result<AttachedStream, SshError> {
        let started = Instant::now();
        let report = |p: Progress| {
            if let Some(tx) = &progress {
                let _ = tx.send(p);
            }
        };
        let mut st = self.state.lock().await;
        if st.master.is_none() {
            report(Progress::Resolving);
            st.master = Some(
                Master::new(self.cfg.ssh.clone(), &self.cfg.alias, self.askpass.clone()).await?,
            );
        }
        let t = Instant::now();
        let master = st.master.as_mut().expect("set above");
        let kind = master.ensure().await?;
        report(Progress::Master {
            reused: kind == MasterKind::Reused,
            ms: ms(t),
        });
        // The install outlives masters (it is on the remote disk); a failed attach calls
        // `invalidate` so the next attempt probes again.
        let cached = st.installed.clone();
        let (home, version) = match cached {
            Some(c) => c,
            None => {
                let (home, version, web) = self
                    .bootstrap(
                        st.master.as_ref().expect("set"),
                        &report,
                        progress.clone(),
                        &upload,
                    )
                    .await?;
                st.installed = Some((home.clone(), version.clone()));
                st.web = Some(web);
                (home, version)
            }
        };
        report(Progress::Attaching);
        let master = st.master.as_ref().expect("set");
        let stream = bootstrap::spawn_attach(master, &home, &version)?;
        report(Progress::Attached {
            total_ms: ms(started),
        });
        Ok(stream)
    }

    async fn bootstrap(
        &self,
        master: &Master,
        report: &impl Fn(Progress),
        progress: Option<mpsc::UnboundedSender<Progress>>,
        upload: &Arc<UploadClock>,
    ) -> Result<(String, String, RemoteWeb), SshError> {
        report(Progress::Probing);
        let t = Instant::now();
        // First pass without a wanted version: we need os/arch to pick the binary.
        let first = bootstrap::probe(master, self.cfg.remote_home.as_deref(), None).await?;
        let target = first.target().ok_or_else(|| {
            SshError::Remote(format!(
                "tandem does not support {} {} machines yet",
                first.os, first.arch
            ))
        })?;
        let bin = self.cfg.artifacts.load(target, &self.cfg.public_key)?;
        let have = bin_installed(master, &first, &bin, self.cfg.remote_home.as_deref()).await?;
        report(Progress::Probed {
            target: Some(target.to_string()),
            have,
            ms: ms(t),
        });
        if !have {
            let (payload, gzipped) = bootstrap::upload_payload(&bin, first.gzip);
            report(Progress::Uploading {
                bytes: payload.len() as u64,
            });
            let t = Instant::now();
            upload.set(Some(t));
            let total = payload.len() as u64;
            let clock = upload.clone();
            let last_pct = std::sync::atomic::AtomicU64::new(0);
            // The last chunk hands the clock back to the network deadline (hash + version
            // check on the remote count toward it).
            let on_progress: crate::ssh::ProgressFn = Arc::new(move |sent| {
                clock.set((sent < total).then(Instant::now));
                let pct = sent.saturating_mul(100) / total.max(1);
                let before = last_pct.swap(pct, std::sync::atomic::Ordering::Relaxed);
                if pct != before
                    && let Some(tx) = &progress
                {
                    let _ = tx.send(Progress::Sent { sent, total });
                }
            });
            let r = bootstrap::install(
                master,
                &first.tandem_home,
                &bin,
                &self.cfg.public_key,
                &payload,
                gzipped,
                Some(on_progress),
            )
            .await;
            upload.set(None);
            r?;
            report(Progress::Uploaded { ms: ms(t) });
        }
        let web = RemoteWeb {
            home: first.tandem_home.clone(),
            version: first.web.clone(),
            gzip: first.gzip,
        };
        Ok((first.tandem_home, bin.attested.version, web))
    }

    /// Brings the phone web app in the remote daemon's home up to the bundled version
    /// ([`crate::web`]). Decides from the last probe, so when nothing changed it costs no
    /// remote call; call it after [`Self::attach`] succeeded, beside the session (the upload,
    /// about 2 MB, does not hold up connecting or reconnecting). `Ok(None)`: this build carries
    /// no web app, or no probe ran yet.
    pub async fn sync_web(&self) -> Result<Option<WebSync>, SshError> {
        let Some(bundle) = self.cfg.web.clone() else {
            return Ok(None);
        };
        let _one = self.web_sync.lock().await;
        let (master, remote) = {
            let st = self.state.lock().await;
            match (&st.master, &st.web) {
                (Some(m), Some(w)) => (m.clone(), w.clone()),
                _ => return Ok(None),
            }
        };
        if !crate::web::needs_install(&remote.version, &bundle) {
            return Ok(Some(WebSync::UpToDate {
                version: remote.version,
            }));
        }
        let r = tokio::time::timeout(
            WEB_SYNC_TIMEOUT,
            crate::web::sync(&master, &remote.home, &remote.version, remote.gzip, &bundle),
        )
        .await
        .map_err(|_| SshError::Timeout(WEB_SYNC_TIMEOUT))??;
        if let WebSync::Installed { version, .. } = &r {
            let mut st = self.state.lock().await;
            if let Some(w) = st.web.as_mut().filter(|w| w.home == remote.home) {
                w.version = version.clone();
            }
        }
        Ok(Some(r))
    }

    /// Forgets the cached bootstrap result (call when an attach died before `Welcome`).
    pub async fn invalidate(&self) {
        self.state.lock().await.installed = None;
    }

    /// Adds a local port forward on the master (dev servers, the OAuth loopback redirect).
    pub async fn forward(&self, local: u16, remote_port: u16) -> Result<u16, SshError> {
        let st = self.state.lock().await;
        let m = st
            .master
            .as_ref()
            .ok_or_else(|| SshError::Remote(format!("Not connected to {}", self.cfg.alias)))?;
        m.forward(local, "127.0.0.1", remote_port).await
    }

    pub async fn cancel_forward(&self, local: u16, remote_port: u16) -> Result<(), SshError> {
        let st = self.state.lock().await;
        let m = st
            .master
            .as_ref()
            .ok_or_else(|| SshError::Remote(format!("Not connected to {}", self.cfg.alias)))?;
        m.cancel_forward(local, "127.0.0.1", remote_port).await
    }

    /// Forwards `remote_port` (on the remote's loopback) to a local loopback port over the
    /// master and returns the local port. Idempotent: a forward this environment already holds
    /// is reused while its local listener still answers (a master that died took it along, so
    /// it is opened again).
    pub async fn open_forward(&self, remote_port: u16, local: LocalPort) -> Result<u16, SshError> {
        let mut fwd = self.forwards.lock().await;
        // A `Prefer` forward that fell back to another local port does not serve `Same`
        // (an OAuth redirect names the remote port); it is moved only once that port is free.
        let mut replace = None;
        if let Some(&port) = fwd.get(&remote_port) {
            if !local_listener_answers(port).await {
                fwd.remove(&remote_port);
            } else if local == LocalPort::Prefer || port == remote_port {
                return Ok(port);
            } else {
                replace = Some(port);
            }
        }
        let free_here = std::net::TcpListener::bind(("127.0.0.1", remote_port)).is_ok();
        if let Some(old) = replace.filter(|_| free_here) {
            fwd.remove(&remote_port);
            if let Err(e) = self.cancel_forward(old, remote_port).await {
                tracing::debug!(remote_port, old, error = %e, "cancelling a forward failed");
            }
        }
        let want = match (local, free_here) {
            (_, true) => remote_port,
            (LocalPort::Prefer, false) => 0,
            (LocalPort::Same, false) => {
                return Err(SshError::Remote(format!(
                    "local port {remote_port} is in use on this machine"
                )));
            }
        };
        let port = self.forward(want, remote_port).await?;
        fwd.insert(remote_port, port);
        Ok(port)
    }

    /// Removes the forward of `remote_port`, if this environment holds one.
    pub async fn close_forward(&self, remote_port: u16) -> Result<(), SshError> {
        let Some(local) = self.forwards.lock().await.remove(&remote_port) else {
            return Ok(());
        };
        self.cancel_forward(local, remote_port).await
    }

    /// Removes every forward this environment holds (disconnect, app exit).
    pub async fn close_all_forwards(&self) {
        let all = std::mem::take(&mut *self.forwards.lock().await);
        for (remote, local) in all {
            if let Err(e) = self.cancel_forward(local, remote).await {
                tracing::debug!(remote, local, error = %e, "cancelling a forward failed");
            }
        }
    }

    /// Forwards held now: (remote port, local port).
    pub async fn forwards(&self) -> Vec<(u16, u16)> {
        self.forwards
            .lock()
            .await
            .iter()
            .map(|(r, l)| (*r, *l))
            .collect()
    }

    /// Stops our own master (never the user's).
    pub async fn shutdown(&self) {
        let st = self.state.lock().await;
        if let Some(m) = &st.master {
            m.exit_if_ours().await;
        }
    }

    /// The master's ControlPath option of ours, if we needed one (tests, diagnostics).
    pub async fn own_control_path(&self) -> Option<PathBuf> {
        let st = self.state.lock().await;
        st.master
            .as_ref()
            .and_then(|m| m.own_control_path().map(PathBuf::from))
    }
}

/// When the version is already listed, a second probe with the hash confirms it is intact.
async fn bin_installed(
    master: &Master,
    first: &Probe,
    bin: &VerifiedBinary,
    remote_home: Option<&str>,
) -> Result<bool, SshError> {
    if !first.versions.iter().any(|v| v == &bin.attested.version) {
        return Ok(false);
    }
    Ok(bootstrap::probe(master, remote_home, Some(&bin.attested))
        .await?
        .have)
}

fn ms(t: Instant) -> u64 {
    t.elapsed().as_millis() as u64
}

/// The local daemon's unix socket (the Mac LaunchAgent's `~/.tandem/run/daemon.sock`).
pub async fn connect_local(
    socket: &std::path::Path,
) -> std::io::Result<tandem_wire::UnixTransport> {
    tandem_wire::UnixTransport::connect(socket).await
}

/// Whether something accepts connections on the local loopback `port`.
async fn local_listener_answers(port: u16) -> bool {
    matches!(
        tokio::time::timeout(
            Duration::from_secs(2),
            tokio::net::TcpStream::connect(("127.0.0.1", port)),
        )
        .await,
        Ok(Ok(_))
    )
}
