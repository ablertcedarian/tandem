//! Loopback sshd for the SSH tests and `bench/ssh`: a user-level `sshd` on a free high port
//! with a temporary host key, an `authorized_keys` holding a passphrase-protected client key,
//! and an ssh client config (`-F`) that uses nothing from the user's own `~/.ssh` (no agent,
//! empty known_hosts, no ControlPath, so the supervisor must add its own).
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tandem_client::askpass::{Answer, AskpassEvent, AskpassServer, PromptKind};
use tandem_client::bootstrap::Artifacts;
use tandem_client::ssh::SshOptions;
use tokio::sync::mpsc;

pub const ALIAS: &str = "tandem-test";
pub const PASSPHRASE: &str = "correct horse battery staple";
pub const TARGET: &str = "x86_64-unknown-linux-musl";

pub struct Sshd {
    pub dir: tempfile::TempDir,
    pub port: u16,
    child: Child,
    pub host_fingerprint: String,
}

impl Drop for Sshd {
    fn drop(&mut self) {
        // Also stop what the tests started through it, even when a test panicked: the
        // daemon `attach` spawned in this test's remote home and any master on its paths.
        let _ = Command::new("pkill")
            .args(["-f", "--"])
            .arg(format!("--home {}", self.remote_home()))
            .status();
        let _ = Command::new("pkill")
            .arg("-f")
            .arg(format!(
                "ssh -F {}",
                self.path().join("ssh_config").display()
            ))
            .status();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn sshd_binary() -> Option<PathBuf> {
    ["/usr/sbin/sshd", "/usr/local/sbin/sshd"]
        .iter()
        .map(PathBuf::from)
        .find(|p| p.exists())
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn keygen(path: &Path, passphrase: &str) {
    let st = Command::new("ssh-keygen")
        .args([
            "-q",
            "-t",
            "ed25519",
            "-N",
            passphrase,
            "-C",
            "tandem-test",
            "-f",
        ])
        .arg(path)
        .status()
        .expect("ssh-keygen");
    assert!(st.success());
}

pub fn whoami() -> String {
    std::env::var("USER").unwrap_or_else(|_| {
        String::from_utf8(Command::new("id").arg("-un").output().unwrap().stdout)
            .unwrap()
            .trim()
            .to_string()
    })
}

impl Sshd {
    /// Starts sshd; `None` when this machine has no sshd (the caller skips).
    pub fn start() -> Option<Self> {
        let sshd = sshd_binary()?;
        // Short base path: ControlPath sockets must stay under 104-108 bytes.
        let dir = tempfile::Builder::new()
            .prefix("tsh")
            .tempdir_in("/tmp")
            .unwrap();
        let d = dir.path();
        keygen(&d.join("host_key"), "");
        keygen(&d.join("id"), PASSPHRASE);
        std::fs::copy(d.join("id.pub"), d.join("authorized_keys")).unwrap();
        let port = free_port();
        std::fs::write(
            d.join("sshd_config"),
            format!(
                "Port {port}\nListenAddress 127.0.0.1\nHostKey {d}/host_key\nPidFile {d}/sshd.pid\n\
                 AuthorizedKeysFile {d}/authorized_keys\nStrictModes no\nUsePAM no\n\
                 PasswordAuthentication no\nKbdInteractiveAuthentication no\nPubkeyAuthentication yes\n\
                 LogLevel ERROR\nMaxStartups 100\nMaxSessions 100\n",
                d = d.display()
            ),
        )
        .unwrap();
        std::fs::write(
            d.join("ssh_config"),
            format!(
                "Host {ALIAS}\n  HostName 127.0.0.1\n  Port {port}\n  User {user}\n  IdentityFile {d}/id\n\
                 \x20 IdentitiesOnly yes\n  IdentityAgent none\n  UserKnownHostsFile {d}/known_hosts\n\
                 \x20 GlobalKnownHostsFile /dev/null\n  StrictHostKeyChecking ask\n  PasswordAuthentication no\n\
                 \x20 KbdInteractiveAuthentication no\n  LogLevel ERROR\n",
                user = whoami(),
                d = d.display()
            ),
        )
        .unwrap();
        let child = Command::new(sshd)
            .args(["-D", "-e", "-f"])
            .arg(d.join("sshd_config"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            // Not inherited: sshd's session children would hold the test runner's pipe open.
            .stderr(std::fs::File::create(d.join("sshd.log")).unwrap())
            .spawn()
            .expect("sshd");
        let fp = String::from_utf8(
            Command::new("ssh-keygen")
                .arg("-lf")
                .arg(d.join("host_key.pub"))
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let host_fingerprint = fp.split_whitespace().nth(1).unwrap().to_string();
        let deadline = Instant::now() + Duration::from_secs(10);
        while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(Instant::now() < deadline, "sshd did not start");
            std::thread::sleep(Duration::from_millis(20));
        }
        Some(Self {
            dir,
            port,
            child,
            host_fingerprint,
        })
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    pub fn ssh_options(&self) -> SshOptions {
        let mut o = SshOptions::new(&self.path().join("client"));
        o.config_file = Some(self.path().join("ssh_config"));
        o
    }

    /// Remote tandem home for this test (same machine, so a local path).
    pub fn remote_home(&self) -> String {
        self.path().join("remote").display().to_string()
    }

    pub fn known_hosts(&self) -> String {
        std::fs::read_to_string(self.path().join("known_hosts")).unwrap_or_default()
    }
}

/// Where this build puts binaries (`target/<profile>`): next to our own askpass helper.
pub fn target_dir() -> PathBuf {
    Path::new(env!("CARGO_BIN_EXE_tandem-askpass"))
        .parent()
        .unwrap()
        .to_path_buf()
}

/// The `tandemd` built by this workspace (glibc on this host, which is fine for a loopback
/// test), or the musl build named by `TANDEM_TEST_TANDEMD`.
pub fn tandemd_binary() -> PathBuf {
    if let Some(p) = std::env::var_os("TANDEM_TEST_TANDEMD") {
        return PathBuf::from(p);
    }
    let p = target_dir().join("tandemd");
    assert!(
        p.exists(),
        "{} not found: run `cargo build -p tandemd` (cargo test --workspace builds it)",
        p.display()
    );
    p
}

/// Signs `tandemd` with a fresh test key; returns the artifacts and the public key to pin.
pub fn signed_artifacts(dir: &Path) -> (Artifacts, String) {
    let (sk, pk) = tandem_client::sign::generate_keypair().unwrap();
    let bin = std::fs::read(tandemd_binary()).unwrap();
    let version = env!("CARGO_PKG_VERSION");
    let sig = tandem_client::sign::sign(&sk, &bin, version, TARGET).unwrap();
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join(format!("tandemd-{TARGET}"));
    std::fs::write(&path, &bin).unwrap();
    std::fs::write(dir.join(format!("tandemd-{TARGET}.minisig")), sig).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    (Artifacts::from_dir(dir), pk)
}

pub fn askpass_helper() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_tandem-askpass"))
}

/// What the scripted "user" saw.
#[derive(Debug, Default, Clone)]
pub struct PromptLog {
    pub host_keys: Vec<(String, Option<String>)>,
    pub passphrases: usize,
    pub other: Vec<String>,
}

/// Plays the user: accepts the host key only when its fingerprint matches `expected_fp`
/// (the compare dialog), types the passphrase, cancels anything else.
pub fn scripted_user(
    prompts: mpsc::UnboundedReceiver<AskpassEvent>,
    expected_fp: Option<String>,
) -> Arc<std::sync::Mutex<PromptLog>> {
    slow_scripted_user(prompts, expected_fp, Duration::ZERO)
}

/// [`scripted_user`] that thinks for `think` before answering each prompt.
pub fn slow_scripted_user(
    mut prompts: mpsc::UnboundedReceiver<AskpassEvent>,
    expected_fp: Option<String>,
    think: Duration,
) -> Arc<std::sync::Mutex<PromptLog>> {
    let log = Arc::new(std::sync::Mutex::new(PromptLog::default()));
    let l = log.clone();
    tokio::spawn(async move {
        while let Some(ev) = prompts.recv().await {
            let AskpassEvent::Prompt(p) = ev else {
                continue;
            };
            tokio::time::sleep(think).await;
            let answer = match &p.kind {
                PromptKind::HostKey { fingerprint, .. } => {
                    l.lock()
                        .unwrap()
                        .host_keys
                        .push((p.host.clone(), fingerprint.clone()));
                    if expected_fp.is_some() && fingerprint == &expected_fp {
                        Answer::AcceptHostKey
                    } else {
                        Answer::Cancel
                    }
                }
                PromptKind::Passphrase => {
                    l.lock().unwrap().passphrases += 1;
                    Answer::Secret(PASSPHRASE.into())
                }
                _ => {
                    l.lock().unwrap().other.push(p.text.clone());
                    Answer::Cancel
                }
            };
            p.respond(answer).unwrap();
        }
    });
    log
}

pub fn start_askpass(base: &Path) -> (Arc<AskpassServer>, mpsc::UnboundedReceiver<AskpassEvent>) {
    let (s, rx) = AskpassServer::start_in(base, askpass_helper()).unwrap();
    (Arc::new(s), rx)
}

/// A running local `tandemd serve` with fixtures (for the bench's approval scenario).
pub struct LocalDaemon {
    child: Child,
}

impl Drop for LocalDaemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap()
        .to_path_buf()
}

pub fn start_daemon(home: &str, fixtures: &[&str]) -> LocalDaemon {
    let mut c = Command::new(tandemd_binary());
    c.args(["--home", home, "serve", "--replay-speed", "inf"]);
    for f in fixtures {
        c.arg("--fixture").arg(workspace_root().join(f));
    }
    let child = c
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let sock = Path::new(home).join("run/daemon.sock");
    let deadline = Instant::now() + Duration::from_secs(20);
    while std::os::unix::net::UnixStream::connect(&sock).is_err() {
        assert!(Instant::now() < deadline, "tandemd did not start");
        std::thread::sleep(Duration::from_millis(20));
    }
    LocalDaemon { child }
}
