//! System OpenSSH (SPEC §9): the user's full ssh config, agents, FIDO keys, certificates,
//! bastions and SSO wrappers work because we only ever run `ssh <alias>`.
//!
//! - [`resolve`] reads `ssh -G <alias>` (what ssh itself would use).
//! - [`Master`] reuses the user's ControlMaster when `ssh -O check` passes, else starts our own
//!   (`ControlPersist=600`, `ServerAliveInterval=10`). It never overrides the user's
//!   `ConnectTimeout` or `ControlPath`; a ControlPath of ours is only added when the user has
//!   none. Everything else (bootstrap, upload, `tandemd attach --stdio`, port forwards) rides
//!   the master as mux channels of that one SSH connection.
//!
//! The overall connect deadline (60 s, [`CONNECT_DEADLINE`]) is the caller's: every future
//! here kills its ssh child when dropped, so dropping it is the cancel button.
//!
//! Port forwards ([`Master::forward`]) are an interim, ssh-only mechanism: `ssh -O forward
//! -L 127.0.0.1:<port>` on the master, i.e. a loopback TCP listener any local user can reach,
//! no dev-server port detection and nothing for local or relay environments. SPEC §9's
//! daemon-side `forward.open` on Bulk-priority mux channels replaces it (deferred, see
//! `docs/M0-INTERFACES.md` "M3 part 1").

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use tokio::process::Command;

use crate::askpass::{AskpassServer, HostIdentity};

/// Askpass connection id for an alias (what prompts from its ssh children carry).
pub fn conn_id(alias: &str) -> String {
    format!("ssh:{alias}")
}

/// Called with the number of bytes written so far while stdin streams to a remote command.
pub type ProgressFn = Arc<dyn Fn(u64) + Send + Sync>;

/// What one stdin write to ssh may be: progress is reported per chunk.
const STDIN_CHUNK: usize = 64 * 1024;

pub const CONNECT_DEADLINE: Duration = Duration::from_secs(60);
/// What our own master keeps running after its last client leaves.
pub const CONTROL_PERSIST_SECS: u32 = 600;
pub const SERVER_ALIVE_SECS: u32 = 10;

#[derive(Debug, thiserror::Error)]
pub enum SshError {
    #[error("{0:?} is not a valid ssh host alias. Use a Host name from your ~/.ssh/config.")]
    BadAlias(String),
    #[error("Could not run ssh on this computer ({0}). Check that OpenSSH is installed.")]
    Spawn(std::io::Error),
    #[error(
        "Could not confirm the identity (host key) of {host}: {detail}. Connect again and trust its key when asked, or add it to ~/.ssh/known_hosts."
    )]
    HostKey { host: String, detail: String },
    #[error(
        "The host key of {host} CHANGED, so tandem refused to connect. Check with your admin, then fix ~/.ssh/known_hosts."
    )]
    HostKeyChanged { host: String },
    #[error(
        "{host} refused the login: {detail}. Check your ssh key, agent or password, then try again."
    )]
    Auth { host: String, detail: String },
    #[error(
        "Cannot reach {host}: {detail}. Check that the machine is on and that your network or VPN is up."
    )]
    Unreachable { host: String, detail: String },
    #[error("{}", failed_message(status, detail))]
    Failed { status: String, detail: String },
    #[error(
        "Connecting took longer than {} s, so tandem gave up. Check the network and try again.",
        .0.as_secs()
    )]
    Timeout(Duration),
    #[error(
        "Uploading the tandem daemon stalled (no progress for {} s). Check the network and try again.",
        .0.as_secs()
    )]
    UploadStalled(Duration),
    #[error("{0}")]
    Remote(String),
}

/// `Failed`'s text: exit 255 is ssh itself failing to connect or log in, which says more to a
/// user than the bare status.
fn failed_message(status: &str, detail: &str) -> String {
    let detail = if detail.is_empty() {
        String::new()
    } else {
        format!(": {detail}")
    };
    if status.ends_with("255") {
        format!(
            "ssh could not connect or log in ({status}){detail}. Check the host, your network and your ssh key, then try again."
        )
    } else {
        format!("ssh failed ({status}){detail}")
    }
}

/// How we run ssh.
#[derive(Debug, Clone)]
pub struct SshOptions {
    /// `ssh` binary (default: `ssh` from PATH).
    pub program: PathBuf,
    /// `-F <file>` (tests; normally the user's own config applies).
    pub config_file: Option<PathBuf>,
    /// Where our own ControlPath sockets live when the user has none. Keep it short: unix
    /// socket paths are limited to 104 bytes on macOS and ssh appends a 17-byte suffix.
    pub control_dir: PathBuf,
    /// Directory for master logs (`-E`).
    pub log_dir: PathBuf,
}

impl SshOptions {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            program: PathBuf::from("ssh"),
            config_file: None,
            control_dir: state_dir.join("cm"),
            log_dir: state_dir.join("logs"),
        }
    }
}

/// Aliases go on ssh's command line: refuse anything that could be read as an option or
/// smuggle a second argument.
pub fn check_alias(alias: &str) -> Result<(), SshError> {
    let ok = !alias.is_empty()
        && alias.len() <= 255
        && !alias.starts_with('-')
        && alias
            .chars()
            .all(|c| !c.is_whitespace() && !c.is_control() && c != '\'' && c != '"');
    if ok {
        Ok(())
    } else {
        Err(SshError::BadAlias(alias.to_string()))
    }
}

/// The parts of `ssh -G` output we use; everything else stays in `raw`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedHost {
    pub alias: String,
    pub hostname: String,
    pub user: String,
    pub port: u16,
    /// `None` when the user configured no ControlPath.
    pub control_path: Option<String>,
    pub control_master: String,
    pub connect_timeout: Option<u64>,
    pub raw: BTreeMap<String, Vec<String>>,
}

impl ResolvedHost {
    pub fn parse(alias: &str, text: &str) -> Self {
        let mut raw: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let (k, v) = line.split_once(' ').unwrap_or((line, ""));
            raw.entry(k.to_ascii_lowercase())
                .or_default()
                .push(v.trim().to_string());
        }
        let first = |k: &str| raw.get(k).and_then(|v| v.first()).cloned();
        let control_path = first("controlpath").filter(|p| !p.is_empty() && p != "none");
        Self {
            alias: alias.to_string(),
            hostname: first("hostname").unwrap_or_else(|| alias.to_string()),
            user: first("user").unwrap_or_default(),
            port: first("port").and_then(|p| p.parse().ok()).unwrap_or(22),
            control_path,
            control_master: first("controlmaster").unwrap_or_else(|| "false".into()),
            connect_timeout: first("connecttimeout")
                .filter(|t| t != "none")
                .and_then(|t| t.parse().ok()),
            raw,
        }
    }
}

fn base(opts: &SshOptions) -> Command {
    let mut c = Command::new(&opts.program);
    if let Some(f) = &opts.config_file {
        c.arg("-F").arg(f);
    }
    c.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    c
}

/// `ssh -G <alias>`.
pub async fn resolve(opts: &SshOptions, alias: &str) -> Result<ResolvedHost, SshError> {
    check_alias(alias)?;
    let out = base(opts)
        .arg("-G")
        .arg("--")
        .arg(alias)
        .output()
        .await
        .map_err(SshError::Spawn)?;
    if !out.status.success() {
        return Err(SshError::Failed {
            status: out.status.to_string(),
            detail: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        });
    }
    Ok(ResolvedHost::parse(
        alias,
        &String::from_utf8_lossy(&out.stdout),
    ))
}

/// Maps ssh's stderr to an error a user can act on.
pub fn classify_failure(host: &str, status: &str, stderr: &str) -> SshError {
    let detail = stderr
        .lines()
        .filter(|l| !l.trim().is_empty())
        .rfind(|l| !l.starts_with("debug"))
        .unwrap_or("")
        .trim()
        .trim_end_matches('.')
        .to_string();
    let host = host.to_string();
    if stderr.contains("REMOTE HOST IDENTIFICATION HAS CHANGED") {
        SshError::HostKeyChanged { host }
    } else if stderr.contains("Host key verification failed")
        || stderr.contains("No ED25519 host key is known")
        || stderr.contains("host key for") && stderr.contains("has changed")
    {
        SshError::HostKey { host, detail }
    } else if stderr.contains("Permission denied")
        || stderr.contains("Too many authentication failures")
    {
        SshError::Auth { host, detail }
    } else if [
        "Could not resolve hostname",
        "Connection reset by",
        "Connection refused",
        "Connection timed out",
        "Operation timed out",
        "No route to host",
        "Network is unreachable",
        // macOS, when the interface went away under the connection (sleep, Wi-Fi change).
        "Can't assign requested address",
        "Connection closed by",
    ]
    .iter()
    .any(|s| stderr.contains(s))
        || stderr.lines().any(keepalive_gave_up)
    {
        SshError::Unreachable { host, detail }
    } else {
        SshError::Failed {
            status: status.to_string(),
            detail,
        }
    }
}

/// ssh's line when an open connection went silent: "Connection to 192.0.2.1 port 22 timed out".
fn keepalive_gave_up(line: &str) -> bool {
    let line = line.trim().trim_end_matches('.');
    line.starts_with("Connection to ") && line.ends_with(" timed out")
}

/// Whether the master is the user's or ours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MasterKind {
    /// The user's ControlMaster was already up (`ssh -O check` passed).
    Reused,
    /// We started one.
    Started,
}

/// One host's ControlMaster. Clones share the same master (they only hold how to reach it).
#[derive(Debug, Clone)]
pub struct Master {
    opts: SshOptions,
    pub host: ResolvedHost,
    /// Set only when the user has no ControlPath.
    own_control_path: Option<PathBuf>,
    askpass: Arc<AskpassServer>,
    conn: String,
    pub kind: Option<MasterKind>,
}

impl Master {
    /// Resolves `alias` and prepares (does not start) its master.
    pub async fn new(
        opts: SshOptions,
        alias: &str,
        askpass: Arc<AskpassServer>,
    ) -> Result<Self, SshError> {
        let host = resolve(&opts, alias).await?;
        let own_control_path = host
            .control_path
            .is_none()
            .then(|| opts.control_dir.join("%C"));
        let conn = conn_id(alias);
        askpass.register(
            &conn,
            HostIdentity {
                label: alias.to_string(),
                user: host.user.clone(),
                hostname: host.hostname.clone(),
                port: host.port,
                host_key_alias: host
                    .raw
                    .get("hostkeyalias")
                    .and_then(|v| v.first())
                    .filter(|a| !a.is_empty() && *a != "none")
                    .cloned(),
            },
        );
        Ok(Self {
            opts,
            host,
            own_control_path,
            askpass,
            conn,
            kind: None,
        })
    }

    /// The ControlPath option we add, if any (only when the user has none).
    pub fn own_control_path(&self) -> Option<&Path> {
        self.own_control_path.as_deref()
    }

    /// `ssh [-F f] [-o ControlPath=ours]` with the askpass environment.
    fn ssh(&self) -> Command {
        let mut c = base(&self.opts);
        if let Some(p) = &self.own_control_path {
            c.arg("-o").arg(format!("ControlPath={}", p.display()));
        }
        for (k, v) in self.askpass.env(&self.conn) {
            c.env(k, v);
        }
        c
    }

    /// `ssh -O check`: is a master listening on the ControlPath?
    pub async fn check(&self) -> bool {
        if self.host.control_path.is_none() && self.own_control_path.is_none() {
            return false;
        }
        let mut c = self.ssh();
        c.arg("-O").arg("check").arg("--").arg(&self.host.alias);
        matches!(c.output().await, Ok(o) if o.status.success())
    }

    /// Reuses a live master or starts ours. Cancel by dropping the future.
    pub async fn ensure(&mut self) -> Result<MasterKind, SshError> {
        if self.check().await {
            let kind = match self.kind {
                Some(MasterKind::Started) => MasterKind::Started,
                _ => MasterKind::Reused,
            };
            self.kind = Some(kind);
            return Ok(kind);
        }
        if let Some(p) = &self.own_control_path {
            create_private_dir(p.parent().unwrap_or(Path::new("."))).map_err(SshError::Spawn)?;
        }
        create_private_dir(&self.opts.log_dir).map_err(SshError::Spawn)?;
        let log = self.opts.log_dir.join(format!(
            "ssh-master-{}.log",
            sanitize_file_part(&self.host.alias)
        ));
        let _ = std::fs::remove_file(&log);
        let mut c = self.ssh();
        // -f backgrounds after authentication, so the parent's exit status is the verdict;
        // -E keeps the long-lived master from holding a pipe of ours.
        c.args(["-f", "-N", "-M"])
            .arg("-o")
            .arg(format!("ControlPersist={CONTROL_PERSIST_SECS}"))
            .arg("-o")
            .arg(format!("ServerAliveInterval={SERVER_ALIVE_SECS}"))
            .arg("-E")
            .arg(&log)
            .arg("--")
            .arg(&self.host.alias)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let status = c.status().await.map_err(SshError::Spawn)?;
        let log_text = std::fs::read_to_string(&log).unwrap_or_default();
        if !status.success() {
            return Err(classify_failure(
                &self.host.alias,
                &status.to_string(),
                &log_text,
            ));
        }
        self.kind = Some(MasterKind::Started);
        Ok(MasterKind::Started)
    }

    /// A command that runs `remote` over the master (`-T`, no new master).
    pub fn command(&self, remote: &str) -> Command {
        let mut c = self.ssh();
        c.args(["-T", "-o", "ControlMaster=no"])
            .arg("--")
            .arg(&self.host.alias)
            .arg(remote);
        c
    }

    /// Runs `remote` with `stdin` and returns stdout, mapping failures.
    pub async fn run(&self, remote: &str, stdin: &[u8]) -> Result<Vec<u8>, SshError> {
        self.run_with_progress(remote, stdin, None).await
    }

    /// [`Master::run`], reporting how much of `stdin` ssh has taken after every chunk.
    pub async fn run_with_progress(
        &self,
        remote: &str,
        stdin: &[u8],
        progress: Option<ProgressFn>,
    ) -> Result<Vec<u8>, SshError> {
        use tokio::io::AsyncWriteExt;
        let mut c = self.command(remote);
        c.stdin(Stdio::piped());
        let mut child = c.spawn().map_err(SshError::Spawn)?;
        let mut sin = child.stdin.take().expect("piped");
        let data = stdin.to_vec();
        let writer = tokio::spawn(async move {
            let mut sent = 0u64;
            for chunk in data.chunks(STDIN_CHUNK) {
                sin.write_all(chunk).await?;
                sent += chunk.len() as u64;
                if let Some(p) = &progress {
                    p(sent);
                }
            }
            drop(sin);
            Ok::<(), std::io::Error>(())
        });
        let out = child.wait_with_output().await.map_err(SshError::Spawn)?;
        let _ = writer.await;
        if out.status.success() {
            return Ok(out.stdout);
        }
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        // Exit 255 is ssh itself; anything else is the remote command.
        if out.status.code() == Some(255) {
            Err(classify_failure(
                &self.host.alias,
                &out.status.to_string(),
                &stderr,
            ))
        } else {
            Err(SshError::Remote(format!(
                "A command on the remote machine failed ({}): {}",
                out.status,
                stderr.trim()
            )))
        }
    }

    /// Adds a local forward on the master: `127.0.0.1:<local>` → `<host>:<remote_port>` seen from
    /// the remote. `local = 0` picks a free port (ssh only allocates for remote forwards);
    /// returns the bound local port.
    pub async fn forward(
        &self,
        local: u16,
        remote_host: &str,
        remote_port: u16,
    ) -> Result<u16, SshError> {
        check_forward_host(remote_host)?;
        let local = if local == 0 {
            std::net::TcpListener::bind("127.0.0.1:0")
                .and_then(|l| l.local_addr())
                .map_err(SshError::Spawn)?
                .port()
        } else {
            local
        };
        let spec = format!("127.0.0.1:{local}:{remote_host}:{remote_port}");
        let mut c = self.ssh();
        c.args(["-O", "forward", "-L", &spec])
            .arg("--")
            .arg(&self.host.alias);
        let out = c.output().await.map_err(SshError::Spawn)?;
        if !out.status.success() {
            return Err(classify_failure(
                &self.host.alias,
                &out.status.to_string(),
                &String::from_utf8_lossy(&out.stderr),
            ));
        }
        Ok(local)
    }

    /// Removes a forward added with [`Master::forward`] (pass the bound local port).
    pub async fn cancel_forward(
        &self,
        local: u16,
        remote_host: &str,
        remote_port: u16,
    ) -> Result<(), SshError> {
        check_forward_host(remote_host)?;
        let spec = format!("127.0.0.1:{local}:{remote_host}:{remote_port}");
        let mut c = self.ssh();
        c.args(["-O", "cancel", "-L", &spec])
            .arg("--")
            .arg(&self.host.alias);
        let out = c.output().await.map_err(SshError::Spawn)?;
        if out.status.success() {
            Ok(())
        } else {
            Err(classify_failure(
                &self.host.alias,
                &out.status.to_string(),
                &String::from_utf8_lossy(&out.stderr),
            ))
        }
    }

    /// Stops the master, but only one we started: the user's is theirs.
    pub async fn exit_if_ours(&self) {
        if self.kind == Some(MasterKind::Started) {
            let mut c = self.ssh();
            c.args(["-O", "exit", "--"]).arg(&self.host.alias);
            let _ = c.output().await;
        }
    }
}

fn check_forward_host(h: &str) -> Result<(), SshError> {
    let ok = !h.is_empty()
        && h.len() <= 253
        && h.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    if ok {
        Ok(())
    } else {
        Err(SshError::Remote(format!("bad forward host {h:?}")))
    }
}

fn sanitize_file_part(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn create_private_dir(p: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(p)?;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700))
}

/// Host aliases from `~/.ssh/config` (and files it `Include`s), without wildcard patterns, for
/// the "Add machine" picker.
pub fn config_aliases(config: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    collect_aliases(config, &mut out, &mut seen, 0);
    out
}

fn collect_aliases(
    file: &Path,
    out: &mut Vec<String>,
    seen: &mut std::collections::HashSet<PathBuf>,
    depth: u32,
) {
    if depth > 8 || !seen.insert(file.to_path_buf()) {
        return;
    }
    let Ok(text) = std::fs::read_to_string(file) else {
        return;
    };
    let dir = file.parent().unwrap_or(Path::new("."));
    for line in text.lines() {
        let line = line.trim();
        let mut words = line.split_whitespace();
        let Some(key) = words.next() else { continue };
        match key.to_ascii_lowercase().as_str() {
            "host" => {
                for w in words {
                    if !w.contains(['*', '?', '!'])
                        && check_alias(w).is_ok()
                        && !out.iter().any(|a| a == w)
                    {
                        out.push(w.to_string());
                    }
                }
            }
            "include" => {
                for w in words {
                    let p = if let Some(rest) = w.strip_prefix("~/") {
                        std::env::var_os("HOME")
                            .map(|h| Path::new(&h).join(rest))
                            .unwrap_or_else(|| PathBuf::from(w))
                    } else if Path::new(w).is_absolute() {
                        PathBuf::from(w)
                    } else {
                        dir.join(w)
                    };
                    for f in expand_glob(&p) {
                        collect_aliases(&f, out, seen, depth + 1);
                    }
                }
            }
            _ => {}
        }
    }
}

/// `*` in the last path component only (what ssh configs use in practice).
fn expand_glob(p: &Path) -> Vec<PathBuf> {
    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if !name.contains('*') {
        return vec![p.to_path_buf()];
    }
    let (pre, post) = name.split_once('*').unwrap_or((name, ""));
    let dir = p.parent().unwrap_or(Path::new("."));
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|f| {
            f.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(pre) && n.ends_with(post))
        })
        .collect();
    v.sort();
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ssh_g() {
        let text = "host devbox\nhostname 10.0.0.5\nuser alice\nport 2222\ncontrolmaster auto\ncontrolpath /home/alice/.ssh/cm-%C\nconnecttimeout 7\nidentityfile ~/.ssh/id_ed25519\nidentityfile ~/.ssh/id_rsa\n";
        let h = ResolvedHost::parse("devbox", text);
        assert_eq!(h.hostname, "10.0.0.5");
        assert_eq!(h.user, "alice");
        assert_eq!(h.port, 2222);
        assert_eq!(h.control_path.as_deref(), Some("/home/alice/.ssh/cm-%C"));
        assert_eq!(h.control_master, "auto");
        assert_eq!(h.connect_timeout, Some(7));
        assert_eq!(h.raw["identityfile"].len(), 2);

        let h = ResolvedHost::parse("x", "hostname x\ncontrolpath none\nconnecttimeout none\n");
        assert_eq!(h.control_path, None);
        assert_eq!(h.connect_timeout, None);
        assert_eq!(h.port, 22);
    }

    #[test]
    fn aliases_that_look_like_options_are_refused() {
        for bad in ["", "-oProxyCommand=x", "a b", "a\nb", "it's"] {
            assert!(check_alias(bad).is_err(), "{bad:?}");
        }
        for good in ["devbox", "user@host", "host.example.com", "box-2"] {
            check_alias(good).unwrap();
        }
    }

    #[test]
    fn failures_are_classified() {
        assert!(matches!(
            classify_failure(
                "h",
                "255",
                "@@@@\n@    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @\n"
            ),
            SshError::HostKeyChanged { .. }
        ));
        assert!(matches!(
            classify_failure("h", "255", "Host key verification failed.\n"),
            SshError::HostKey { .. }
        ));
        assert!(matches!(
            classify_failure("h", "255", "alice@h: Permission denied (publickey).\n"),
            SshError::Auth { .. }
        ));
        assert!(matches!(
            classify_failure(
                "h",
                "255",
                "ssh: Could not resolve hostname h: Name or service not known\n"
            ),
            SshError::Unreachable { .. }
        ));
        assert!(matches!(
            classify_failure(
                "h",
                "255",
                "ssh_dispatch_run_fatal: Connection to 192.0.2.1 port 22: Can't assign requested address\n"
            ),
            SshError::Unreachable { .. }
        ));
        match classify_failure("h", "1", "debug1: x\nweird thing\n") {
            SshError::Failed { detail, .. } => assert_eq!(detail, "weird thing"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_dropped_connection_is_unreachable_not_a_login_problem() {
        for stderr in [
            "Connection reset by 192.0.2.1 port 22\n",
            "Connection to 192.0.2.1 port 22 timed out\n",
            "Connection to 192.0.2.1 port 2222 timed out.\r\n",
        ] {
            let e = classify_failure("box", "exit status: 255", stderr);
            assert!(matches!(e, SshError::Unreachable { .. }), "{e:?}");
            assert!(e.to_string().starts_with("Cannot reach box: "), "{e}");
        }
    }

    #[test]
    fn failures_read_as_plain_advice() {
        let e = classify_failure(
            "box",
            "exit status: 255",
            "kex_exchange_identification: read: Connection reset\n",
        );
        assert_eq!(
            e.to_string(),
            "ssh could not connect or log in (exit status: 255): kex_exchange_identification: read: Connection reset. Check the host, your network and your ssh key, then try again."
        );
        let e = classify_failure(
            "box",
            "exit status: 255",
            "ssh: connect to host box port 22: Network is unreachable\n",
        );
        assert!(
            e.to_string().starts_with(
                "Cannot reach box: ssh: connect to host box port 22: Network is unreachable."
            ),
            "{e}"
        );
        assert_eq!(
            SshError::UploadStalled(Duration::from_secs(30)).to_string(),
            "Uploading the tandem daemon stalled (no progress for 30 s). Check the network and try again."
        );
        assert_eq!(
            SshError::Timeout(Duration::from_secs(60)).to_string(),
            "Connecting took longer than 60 s, so tandem gave up. Check the network and try again."
        );
    }

    #[test]
    fn aliases_from_config_with_includes() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("conf.d")).unwrap();
        std::fs::write(
            d.path().join("config"),
            "Host devbox gpu-*\n  HostName 1.2.3.4\nInclude conf.d/*.conf\nHost *\n  ServerAliveInterval 5\nMatch host foo\n",
        )
        .unwrap();
        std::fs::write(
            d.path().join("conf.d/a.conf"),
            "Host work !bad\nHost devbox\n",
        )
        .unwrap();
        assert_eq!(config_aliases(&d.path().join("config")), ["devbox", "work"]);
    }
}
