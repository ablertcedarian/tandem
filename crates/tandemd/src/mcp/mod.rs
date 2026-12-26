//! The MCP gateway (SPEC §7, R2 Part D): tandemd is the MCP client to every upstream server and
//! serves each one to harness sessions on a loopback endpoint, so one sign-in per server covers
//! every account and harness on the machine.
//!
//! - [`registry`] — servers defined once per daemon (global and per project), persisted as a
//!   0600 JSON file; `${VAR}` and `${secret:KEY}` references resolved at use.
//! - [`import`] — reads the user's existing config (project `.mcp.json` behind a trust prompt,
//!   Claude user/local `mcpServers`, plugin MCP definitions, Codex `config.toml`).
//! - [`secrets`] — the secret store: Secret Service when a session bus exists, else a 0600
//!   file honestly labeled as plaintext at rest.
//! - [`upstream`] — JSON-RPC client for stdio children and streamable-HTTP servers.
//! - [`oauth`] — MCP authorization as a client: discovery, CIMD/DCR/manual client, PKCE S256,
//!   paste-back and loopback redirects, refresh with persist-before-use.
//! - [`gateway`] — sessions, bearer tokens bound to `{thread, initiator cap}`, cached tool
//!   lists, policy, sign-in flows.
//! - [`server`] — the loopback HTTP server: `/mcp/<slug>` per upstream, `/mcp/tandem`, and the
//!   OAuth redirect. Host/Origin checks; it never answers 401.
//! - [`tools`] — tandem's own tools (`thread_read`, `request_secret`, `task_status`,
//!   `task_cancel`).
//! - [`deliver`] — how endpoints reach Claude (0600 `--mcp-config` file, strict) and Codex
//!   (per-thread config, native servers the gateway replaces disabled).

pub mod bridge;
pub mod deliver;
pub mod gateway;
pub mod import;
pub mod jsonrpc;
pub mod oauth;
pub mod policy;
pub mod registry;
pub mod search;
pub mod secrets;
pub mod server;
pub mod tools;
pub mod transfer;
pub mod upstream;

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use tandem_proto::ProjectId;

/// The MCP gateway's preferred loopback port, so the OAuth redirect
/// (`http://127.0.0.1:47823/oauth/callback`) is stable; a busy port falls back to any.
pub const DEFAULT_GATEWAY_PORT: u16 = 47823;

pub use gateway::McpGateway;

/// The downstream name of tandem's own tools endpoint (`mcp__tandem__*`).
pub const TANDEM_SERVER: &str = "tandem";

/// Where the gateway keeps its files and which user config it imports.
#[derive(Debug, Clone)]
pub struct McpConfig {
    /// `registry.json`, the tool cache and (without Secret Service) the plaintext secret file.
    pub state_dir: PathBuf,
    /// Per-session bearer token files (0700 directory, 0600 files).
    pub session_dir: PathBuf,
    /// Claude's global config (`~/.claude.json`): user and local `mcpServers`.
    pub claude_json: PathBuf,
    /// The shared Claude home (`~/.claude`): `settings.json`, installed plugins.
    pub claude_home: PathBuf,
    /// The shared Codex config (`~/.codex/config.toml`).
    pub codex_config: PathBuf,
    /// Project roots whose `.mcp.json` the importer reads (behind the trust prompt).
    pub project_roots: Vec<(ProjectId, PathBuf)>,
    /// Preferred loopback port; 0 picks one. A busy preferred port falls back to any port.
    pub port: u16,
    pub secrets: secrets::Backend,
    /// tandem's Client ID Metadata Document URL (hosted by the relay, M5). Without one, the
    /// OAuth client falls back to dynamic registration, then to a manual client id.
    pub cimd_url: Option<String>,
    /// Allowlisted daemon environment: `${VAR}` references and stdio children start from it.
    pub base_env: Vec<(String, String)>,
    /// How long one upstream request may take (tool calls included).
    pub call_timeout: Duration,
    /// How long connecting and `initialize` may take.
    pub connect_timeout: Duration,
    /// Longest `wait` of tandem's own tools for an agent whose MCP client gives up on a call by
    /// itself (Antigravity's Gemini: 3 minutes). Below that, so the agent gets "still working"
    /// and how to go on instead of a timeout error.
    pub short_wait: Duration,
    /// How long a started sign-in stays answerable.
    pub sign_in_ttl: Duration,
    /// Plain `http://` to *non-loopback* upstreams and OAuth endpoints. Always false in
    /// production: `http://` is accepted only for loopback hosts, everything else needs https
    /// (bearer tokens and secret headers must not travel in cleartext).
    pub allow_insecure_http: bool,
}

impl McpConfig {
    /// Derived from the accounts locations, so tests that sandbox accounts sandbox MCP too.
    pub fn from_accounts(accounts: &crate::accounts::AccountsConfig) -> Self {
        let home = accounts
            .claude_shared
            .parent()
            .map_or_else(|| PathBuf::from("/"), Path::to_path_buf);
        let state_dir = accounts.state_root.join("mcp");
        // A fixed default so OAuth apps that need a registered redirect URL (Slack) keep
        // working across restarts; `TANDEM_MCP_PORT=0` asks for any free port.
        let port = std::env::var("TANDEM_MCP_PORT")
            .ok()
            .and_then(|p| p.parse().ok())
            .unwrap_or(DEFAULT_GATEWAY_PORT);
        Self {
            session_dir: state_dir.join("sessions"),
            state_dir,
            claude_json: home.join(".claude.json"),
            claude_home: accounts.claude_shared.clone(),
            codex_config: accounts.codex_shared.join("config.toml"),
            project_roots: Vec::new(),
            port,
            secrets: secrets::Backend::Auto,
            cimd_url: std::env::var("TANDEM_MCP_CIMD_URL")
                .ok()
                .filter(|v| !v.is_empty()),
            base_env: accounts.base_env.clone(),
            call_timeout: Duration::from_secs(600),
            connect_timeout: Duration::from_secs(30),
            short_wait: Duration::from_secs(150),
            sign_in_ttl: Duration::from_secs(600),
            allow_insecure_http: false,
        }
    }

    /// Everything under `root`, plaintext secrets: for tests.
    pub fn sandboxed(root: &Path) -> Self {
        let home = root.join("home");
        let state_dir = root.join("state/mcp");
        Self {
            session_dir: state_dir.join("sessions"),
            state_dir,
            claude_json: home.join(".claude.json"),
            claude_home: home.join(".claude"),
            codex_config: home.join(".codex/config.toml"),
            project_roots: Vec::new(),
            port: 0,
            secrets: secrets::Backend::File,
            cimd_url: None,
            base_env: vec![
                ("PATH".into(), "/usr/bin:/bin".into()),
                ("HOME".into(), home.to_string_lossy().into_owned()),
            ],
            call_timeout: Duration::from_secs(20),
            connect_timeout: Duration::from_secs(10),
            short_wait: Duration::from_secs(150),
            sign_in_ttl: Duration::from_secs(60),
            allow_insecure_http: false,
        }
    }
}

/// Normalizes a server name to `[a-z0-9_-]` (SPEC §7): lowercase, anything else becomes `_`,
/// runs of `_` collapse, and an empty result becomes `server`.
pub fn normalize_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.trim().chars() {
        let c = c.to_ascii_lowercase();
        let c = if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_' {
            c
        } else {
            '_'
        };
        if c == '_' && out.ends_with('_') {
            continue;
        }
        out.push(c);
    }
    let out = out.trim_matches('_').to_owned();
    if out.is_empty() { "server".into() } else { out }
}

/// `N` bytes from the OS RNG.
pub(crate) fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    // /dev/urandom exists on every platform tandemd runs on (Linux, macOS).
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut b))
        .expect("reading /dev/urandom");
    b
}

/// A random URL-safe token of `N` bytes of entropy.
pub(crate) fn random_token<const N: usize>() -> String {
    data_encoding::BASE64URL_NOPAD.encode(&random_bytes::<N>())
}

/// Compares two byte strings in time that depends only on their lengths.
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub(crate) fn sha256(data: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(data).into()
}

/// Creates `dir` (and parents) with mode 0700, tightening an existing one.
pub(crate) fn private_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

/// Writes `data` to `path` atomically with mode 0600: temp file, fsync, rename, fsync of the
/// directory. A failed write leaves the old file in place.
pub(crate) fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = path.parent().unwrap_or(Path::new("."));
    private_dir(dir)?;
    let tmp = dir.join(format!(
        ".{}.{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
        data_encoding::HEXLOWER.encode(&random_bytes::<6>())
    ));
    let result = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)?;
        std::fs::File::open(dir)?.sync_all()
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_normalize() {
        assert_eq!(normalize_name("linear"), "linear");
        assert_eq!(normalize_name("My Server.v2"), "my_server_v2");
        assert_eq!(normalize_name("  GitHub--MCP "), "github--mcp");
        assert_eq!(normalize_name("a..b"), "a_b");
        assert_eq!(normalize_name("..."), "server");
    }

    #[test]
    fn private_files_are_0600_and_atomic() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sub/file.json");
        write_private(&p, b"one").unwrap();
        write_private(&p, b"two").unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"two");
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let dmode = std::fs::metadata(p.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dmode, 0o700);
        assert_eq!(std::fs::read_dir(p.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn tokens_and_compare() {
        let a = random_token::<32>();
        assert_eq!(a.len(), 43);
        assert_ne!(a, random_token::<32>());
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
    }
}
