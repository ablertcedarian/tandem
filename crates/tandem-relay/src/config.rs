//! Relay configuration, read from the environment (Cloud Run sets it from Terraform and Secret
//! Manager; see `infra/relay/README.md`). Secrets (registration token hashes, the APNs `.p8`)
//! arrive as environment variables or mounted files and are never logged.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail};
use tandem_proto::relay::{
    DAEMON_DEAD_AFTER_MS, DAEMON_PING_MS, DUPLICATE_PROBE_MS, GOAWAY_AFTER_MS, IDLE_CLOSE_MS,
    canonical_host,
};

/// Everything the relay needs to run. Build it with [`Config::from_env`] or by hand in tests.
#[derive(Clone)]
pub struct Config {
    pub listen: SocketAddr,
    /// `https://relay.example`. When `None`, the relay uses the `Host` header of each request
    /// (Cloud Run's `*.run.app` name works without configuration).
    pub public_url: Option<String>,
    /// SHA-256 of every valid registration token (the owner allowlist; no database).
    pub token_hashes: HashSet<[u8; 32]>,
    /// A file of more hashes (the Secret Manager volume), re-read every
    /// [`Timers::token_reload`] so adding a token needs no restart (a restart of the single
    /// instance would drop every socket).
    pub token_hashes_file: Option<PathBuf>,
    /// Concurrent client splices per daemon.
    pub max_conns: u32,
    /// Concurrent client splices per grant subject (`kind` + `id`): one device, pairing link or
    /// invite. Non-device grants also share only three quarters of `max_conns`.
    pub max_conns_per_grant: u32,
    /// Per-daemon byte budget, bits per second, both directions together (token bucket).
    pub daemon_bits_per_sec: u64,
    /// Take the client IP from the last `X-Forwarded-For` entry (Cloud Run's front end appends
    /// the address it saw). Off: the TCP peer address.
    pub trust_forwarded_for: bool,
    /// Oldest daemon version the relay registers (`major.minor.patch`); `None` accepts any
    /// well-formed version.
    pub min_daemon_version: Option<(u64, u64, u64)>,
    pub timers: Timers,
    pub limits: Limits,
    pub push: PushConfig,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("listen", &self.listen)
            .field("public_url", &self.public_url)
            .field("token_hashes", &self.token_hashes.len())
            .field("max_conns", &self.max_conns)
            .field("timers", &self.timers)
            .field("limits", &self.limits)
            .field("push", &self.push)
            .finish_non_exhaustive()
    }
}

/// Protocol timers. Production values are the `tandem_proto::relay` constants; the hourly-cycle
/// CI test shrinks them with the `TANDEM_RELAY_TEST_*` variables.
#[derive(Debug, Clone)]
pub struct Timers {
    pub daemon_ping: Duration,
    pub daemon_dead_after: Duration,
    pub duplicate_probe: Duration,
    pub goaway_after: Duration,
    /// `goaway_after` ± up to this much, per socket.
    pub goaway_jitter: Duration,
    /// Upper bound of the `reconnect_in_ms` hint sent with an hourly goaway.
    pub reconnect_spread: Duration,
    /// Close every socket at this age (what Cloud Run's request timeout does at 3600 s). `None`
    /// leaves it to the platform.
    pub socket_cut: Option<Duration>,
    pub idle_close: Duration,
    /// Time a new socket has to send its first control message.
    pub open_timeout: Duration,
    pub oauth_timeout: Duration,
    /// A conn stuck at zero credit or unwritable this long is closed `stalled`.
    pub stall_after: Duration,
    /// How long `serve` keeps going after a drain starts (Cloud Run gives 10 s after SIGTERM).
    pub drain_grace: Duration,
    pub token_reload: Duration,
}

impl Default for Timers {
    fn default() -> Self {
        Self {
            daemon_ping: Duration::from_millis(DAEMON_PING_MS),
            daemon_dead_after: Duration::from_millis(DAEMON_DEAD_AFTER_MS),
            duplicate_probe: Duration::from_millis(DUPLICATE_PROBE_MS),
            goaway_after: Duration::from_millis(GOAWAY_AFTER_MS),
            goaway_jitter: Duration::from_secs(60),
            reconnect_spread: Duration::from_secs(30),
            socket_cut: None,
            idle_close: Duration::from_millis(IDLE_CLOSE_MS),
            open_timeout: Duration::from_secs(10),
            oauth_timeout: Duration::from_secs(30),
            stall_after: Duration::from_millis(DAEMON_DEAD_AFTER_MS),
            drain_grace: Duration::from_secs(8),
            token_reload: Duration::from_secs(60),
        }
    }
}

/// Rate limits (token buckets: `per_min` refill per minute, burst = `per_min`).
#[derive(Debug, Clone)]
pub struct Limits {
    pub register_per_ip_per_min: u32,
    pub connect_per_ip_per_min: u32,
    pub connect_per_grant_per_min: u32,
    pub oauth_per_ip_per_min: u32,
    pub push_per_daemon_per_min: u32,
    pub push_per_token_per_min: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            register_per_ip_per_min: 20,
            connect_per_ip_per_min: 120,
            connect_per_grant_per_min: 30,
            oauth_per_ip_per_min: 30,
            push_per_daemon_per_min: 60,
            push_per_token_per_min: 12,
        }
    }
}

/// Push providers. Each is optional; a push for an unconfigured platform answers
/// `not_configured`.
#[derive(Clone, Default)]
pub struct PushConfig {
    pub apns: Option<ApnsConfig>,
    pub fcm: Option<FcmConfig>,
}

impl std::fmt::Debug for PushConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PushConfig")
            .field("apns", &self.apns.as_ref().map(|a| (&a.key_id, &a.team_id)))
            .field("fcm", &self.fcm.as_ref().map(|c| &c.project_id))
            .finish()
    }
}

/// APNs token-based (JWT) authentication.
#[derive(Clone)]
pub struct ApnsConfig {
    /// The `.p8` file contents (PKCS#8 PEM, P-256), from Secret Manager.
    pub key_pem: String,
    pub key_id: String,
    pub team_id: String,
    /// Bundle ids the relay pushes to (`apns-topic`); empty = any.
    pub topics: Vec<String>,
    pub production_url: String,
    pub sandbox_url: String,
}

impl std::fmt::Debug for ApnsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApnsConfig")
            .field("key_id", &self.key_id)
            .field("team_id", &self.team_id)
            .field("topics", &self.topics)
            .finish_non_exhaustive()
    }
}

/// FCM HTTP v1. The access token comes from the runtime service account through the metadata
/// server (Cloud Run), so no key file is needed.
#[derive(Debug, Clone)]
pub struct FcmConfig {
    pub project_id: String,
    pub send_url: String,
    pub token_url: String,
    /// Android package names the relay pushes to; empty = any.
    pub app_ids: Vec<String>,
}

pub const APNS_PRODUCTION: &str = "https://api.push.apple.com";
pub const APNS_SANDBOX: &str = "https://api.sandbox.push.apple.com";
pub const FCM_SEND: &str = "https://fcm.googleapis.com";
pub const METADATA_TOKEN: &str = "http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token?scopes=https://www.googleapis.com/auth/firebase.messaging";

impl Config {
    /// A config for tests and local runs: loopback, no tokens, default timers.
    pub fn local(token_hashes: HashSet<[u8; 32]>) -> Self {
        Self {
            listen: SocketAddr::from(([127, 0, 0, 1], 0)),
            public_url: None,
            token_hashes,
            token_hashes_file: None,
            max_conns: 64,
            max_conns_per_grant: 8,
            daemon_bits_per_sec: 50_000_000,
            trust_forwarded_for: false,
            min_daemon_version: None,
            timers: Timers::default(),
            limits: Limits::default(),
            push: PushConfig::default(),
        }
    }

    /// The canonical relay host for a request whose `Host` header is `host_header`.
    pub fn relay_host(&self, host_header: Option<&str>) -> Option<String> {
        match &self.public_url {
            Some(url) => canonical_host(url),
            None => canonical_host(host_header?),
        }
    }

    /// Public `https://` base for links the relay hands out (OAuth redirect).
    pub fn public_base(&self, host_header: Option<&str>) -> Option<String> {
        match &self.public_url {
            Some(url) => {
                let host = canonical_host(url)?;
                let scheme = if url.starts_with("http://") || url.starts_with("ws://") {
                    "http"
                } else {
                    "https"
                };
                Some(format!("{scheme}://{host}"))
            }
            None => Some(format!("https://{}", canonical_host(host_header?)?)),
        }
    }

    /// Reads `TANDEM_RELAY_*` (and Cloud Run's `PORT`) through `get`.
    pub fn from_env(get: impl Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        let num = |key: &str| -> anyhow::Result<Option<u64>> {
            get(key)
                .filter(|v| !v.trim().is_empty())
                .map(|v| v.trim().parse::<u64>().with_context(|| key.to_owned()))
                .transpose()
        };
        let ms = |key: &str| -> anyhow::Result<Option<Duration>> {
            Ok(num(key)?.map(Duration::from_millis))
        };
        let list = |key: &str| -> Vec<String> {
            get(key)
                .unwrap_or_default()
                .split([',', '\n', ' '])
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        };

        let listen = match get("TANDEM_RELAY_LISTEN").filter(|v| !v.is_empty()) {
            Some(addr) => addr.parse().context("TANDEM_RELAY_LISTEN")?,
            None => {
                let port = num("PORT")?.unwrap_or(8080);
                let port = u16::try_from(port).context("PORT")?;
                SocketAddr::from(([0, 0, 0, 0], port))
            }
        };
        let public_url = get("TANDEM_RELAY_PUBLIC_URL").filter(|v| !v.trim().is_empty());
        if let Some(url) = &public_url
            && canonical_host(url).is_none()
        {
            bail!("TANDEM_RELAY_PUBLIC_URL is not a valid URL");
        }

        let mut token_hashes = HashSet::new();
        for h in list("TANDEM_RELAY_TOKEN_HASHES") {
            token_hashes.insert(parse_hash(&h).context("TANDEM_RELAY_TOKEN_HASHES")?);
        }
        let token_hashes_file = get("TANDEM_RELAY_TOKEN_HASHES_FILE")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from);
        if let Some(path) = &token_hashes_file {
            token_hashes.extend(load_token_file(path)?);
        }

        let min_daemon_version = match get("TANDEM_RELAY_MIN_DAEMON_VERSION") {
            Some(v) if !v.trim().is_empty() => {
                Some(parse_version(v.trim()).context("TANDEM_RELAY_MIN_DAEMON_VERSION")?)
            }
            _ => None,
        };

        let mut timers = Timers::default();
        let d = &mut timers;
        for (key, slot) in [
            ("TANDEM_RELAY_TEST_DAEMON_PING_MS", &mut d.daemon_ping),
            ("TANDEM_RELAY_TEST_DEAD_AFTER_MS", &mut d.daemon_dead_after),
            (
                "TANDEM_RELAY_TEST_DUPLICATE_PROBE_MS",
                &mut d.duplicate_probe,
            ),
            ("TANDEM_RELAY_TEST_GOAWAY_MS", &mut d.goaway_after),
            ("TANDEM_RELAY_TEST_GOAWAY_JITTER_MS", &mut d.goaway_jitter),
            (
                "TANDEM_RELAY_TEST_RECONNECT_SPREAD_MS",
                &mut d.reconnect_spread,
            ),
            ("TANDEM_RELAY_TEST_IDLE_CLOSE_MS", &mut d.idle_close),
            ("TANDEM_RELAY_TEST_STALL_MS", &mut d.stall_after),
            ("TANDEM_RELAY_TEST_OAUTH_TIMEOUT_MS", &mut d.oauth_timeout),
            ("TANDEM_RELAY_DRAIN_GRACE_MS", &mut d.drain_grace),
            ("TANDEM_RELAY_TOKEN_RELOAD_MS", &mut d.token_reload),
        ] {
            if let Some(v) = ms(key)? {
                *slot = v;
            }
        }
        timers.socket_cut = ms("TANDEM_RELAY_SOCKET_CUT_MS")?;

        let mut limits = Limits::default();
        let l = &mut limits;
        for (key, slot) in [
            (
                "TANDEM_RELAY_REGISTER_PER_IP_PER_MIN",
                &mut l.register_per_ip_per_min,
            ),
            (
                "TANDEM_RELAY_CONNECT_PER_IP_PER_MIN",
                &mut l.connect_per_ip_per_min,
            ),
            (
                "TANDEM_RELAY_CONNECT_PER_GRANT_PER_MIN",
                &mut l.connect_per_grant_per_min,
            ),
            (
                "TANDEM_RELAY_OAUTH_PER_IP_PER_MIN",
                &mut l.oauth_per_ip_per_min,
            ),
            (
                "TANDEM_RELAY_PUSH_PER_DAEMON_PER_MIN",
                &mut l.push_per_daemon_per_min,
            ),
            (
                "TANDEM_RELAY_PUSH_PER_TOKEN_PER_MIN",
                &mut l.push_per_token_per_min,
            ),
        ] {
            if let Some(v) = num(key)? {
                *slot = u32::try_from(v).with_context(|| key.to_owned())?;
            }
        }

        let apns_key = match (
            get("TANDEM_RELAY_APNS_KEY").filter(|v| !v.trim().is_empty()),
            get("TANDEM_RELAY_APNS_KEY_FILE").filter(|v| !v.is_empty()),
        ) {
            (Some(pem), _) => Some(pem),
            (None, Some(path)) => {
                Some(std::fs::read_to_string(path).context("TANDEM_RELAY_APNS_KEY_FILE")?)
            }
            (None, None) => None,
        };
        let apns = match apns_key {
            Some(key_pem) => {
                let key_id = get("TANDEM_RELAY_APNS_KEY_ID").unwrap_or_default();
                let team_id = get("TANDEM_RELAY_APNS_TEAM_ID").unwrap_or_default();
                if key_id.trim().is_empty() || team_id.trim().is_empty() {
                    bail!(
                        "the APNs key is set but TANDEM_RELAY_APNS_KEY_ID or TANDEM_RELAY_APNS_TEAM_ID is not"
                    );
                }
                let cfg = ApnsConfig {
                    key_pem,
                    key_id: key_id.trim().to_owned(),
                    team_id: team_id.trim().to_owned(),
                    topics: list("TANDEM_RELAY_APNS_TOPICS"),
                    production_url: get("TANDEM_RELAY_APNS_URL")
                        .unwrap_or_else(|| APNS_PRODUCTION.to_owned()),
                    sandbox_url: get("TANDEM_RELAY_APNS_SANDBOX_URL")
                        .unwrap_or_else(|| APNS_SANDBOX.to_owned()),
                };
                // Fail at startup, not on the first push.
                crate::push::apns::signing_key(&cfg.key_pem)
                    .context("TANDEM_RELAY_APNS_KEY is not a PKCS#8 P-256 key")?;
                Some(cfg)
            }
            None => None,
        };
        let fcm = get("TANDEM_RELAY_FCM_PROJECT")
            .filter(|p| !p.trim().is_empty())
            .map(|project_id| FcmConfig {
                project_id: project_id.trim().to_owned(),
                send_url: get("TANDEM_RELAY_FCM_URL").unwrap_or_else(|| FCM_SEND.to_owned()),
                token_url: get("TANDEM_RELAY_FCM_TOKEN_URL")
                    .unwrap_or_else(|| METADATA_TOKEN.to_owned()),
                app_ids: list("TANDEM_RELAY_FCM_APP_IDS"),
            });

        Ok(Self {
            listen,
            public_url,
            token_hashes,
            token_hashes_file,
            max_conns: num("TANDEM_RELAY_MAX_CONNS")?
                .map(u32::try_from)
                .transpose()
                .context("TANDEM_RELAY_MAX_CONNS")?
                .unwrap_or(64),
            max_conns_per_grant: num("TANDEM_RELAY_MAX_CONNS_PER_GRANT")?
                .map(u32::try_from)
                .transpose()
                .context("TANDEM_RELAY_MAX_CONNS_PER_GRANT")?
                .unwrap_or(8)
                .max(1),
            daemon_bits_per_sec: num("TANDEM_RELAY_DAEMON_BITS_PER_SEC")?.unwrap_or(50_000_000),
            trust_forwarded_for: matches!(
                get("TANDEM_RELAY_TRUST_FORWARDED_FOR").as_deref(),
                Some("1" | "true" | "yes")
            ),
            min_daemon_version,
            timers,
            limits,
            push: PushConfig { apns, fcm },
        })
    }
}

/// Token hashes from a file: one or more per line (comma or space separated); `#` starts a
/// comment (the secret's first version is a comment-only placeholder created by Terraform).
pub fn load_token_file(path: &Path) -> anyhow::Result<HashSet<[u8; 32]>> {
    let text = std::fs::read_to_string(path).context("TANDEM_RELAY_TOKEN_HASHES_FILE")?;
    let mut out = HashSet::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or_default();
        for h in line
            .split([',', ' ', '\t'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            out.insert(parse_hash(h).context("TANDEM_RELAY_TOKEN_HASHES_FILE")?);
        }
    }
    Ok(out)
}

/// A 64-char hex SHA-256.
pub fn parse_hash(hex: &str) -> anyhow::Result<[u8; 32]> {
    let bytes = data_encoding::HEXLOWER_PERMISSIVE
        .decode(hex.trim().as_bytes())
        .context("token hash is not hex")?;
    bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("token hash is not 32 bytes"))
}

/// `major.minor.patch` with an optional `-suffix`; missing parts are 0.
pub fn parse_version(v: &str) -> Option<(u64, u64, u64)> {
    let core = v.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().map_or(Some(0), |p| p.parse().ok())?;
    let patch = parts.next().map_or(Some(0), |p| p.parse().ok())?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_parsing() {
        let env = |k: &str| -> Option<String> {
            match k {
                "PORT" => Some("9000".into()),
                "TANDEM_RELAY_PUBLIC_URL" => Some("https://Relay.Example".into()),
                "TANDEM_RELAY_TOKEN_HASHES" => {
                    Some(format!("{}, {}", "ab".repeat(32), "CD".repeat(32)))
                }
                "TANDEM_RELAY_TEST_GOAWAY_MS" => Some("250".into()),
                "TANDEM_RELAY_PUSH_PER_TOKEN_PER_MIN" => Some("3".into()),
                "TANDEM_RELAY_TRUST_FORWARDED_FOR" => Some("1".into()),
                "TANDEM_RELAY_FCM_PROJECT" => Some("my-fb".into()),
                _ => None,
            }
        };
        let c = Config::from_env(env).unwrap();
        assert_eq!(c.listen.port(), 9000);
        assert_eq!(c.token_hashes.len(), 2);
        assert_eq!(c.timers.goaway_after, Duration::from_millis(250));
        assert_eq!(c.limits.push_per_token_per_min, 3);
        assert!(c.trust_forwarded_for);
        assert_eq!(
            c.relay_host(Some("ignored")).as_deref(),
            Some("relay.example")
        );
        assert_eq!(
            c.public_base(None).as_deref(),
            Some("https://relay.example")
        );
        assert_eq!(c.push.fcm.unwrap().project_id, "my-fb");
        assert!(c.push.apns.is_none());
        assert!(
            Config::from_env(|k| (k == "TANDEM_RELAY_TOKEN_HASHES").then(|| "zz".into())).is_err()
        );
        assert!(Config::from_env(|k| (k == "TANDEM_RELAY_APNS_KEY").then(|| "x".into())).is_err());
    }

    #[test]
    fn token_hash_file_with_comments() {
        let dir = std::env::temp_dir().join(format!("tandem-relay-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("hashes");
        std::fs::write(
            &path,
            format!("# no tokens yet\n{} # alice laptop\n\n", "ab".repeat(32)),
        )
        .unwrap();
        let p = path.to_string_lossy().into_owned();
        let c = Config::from_env(|k| (k == "TANDEM_RELAY_TOKEN_HASHES_FILE").then(|| p.clone()))
            .unwrap();
        assert_eq!(c.token_hashes.len(), 1);
        std::fs::write(&path, "# placeholder\n").unwrap();
        let c = Config::from_env(|k| (k == "TANDEM_RELAY_TOKEN_HASHES_FILE").then(|| p.clone()))
            .unwrap();
        assert!(c.token_hashes.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn versions() {
        assert_eq!(parse_version("0.0.1"), Some((0, 0, 1)));
        assert_eq!(parse_version("1.2"), Some((1, 2, 0)));
        assert_eq!(parse_version("0.3.0-dev"), Some((0, 3, 0)));
        assert_eq!(parse_version(""), None);
        assert_eq!(parse_version("x"), None);
        assert_eq!(parse_version("1.2.3.4"), None);
    }
}
