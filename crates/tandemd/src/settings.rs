//! Daemon-side settings schema (SPEC §11.3). Settings are flat dotted keys with JSON values, the
//! same shape as the `settings.get/set` RPCs and the store's `settings` table. Resolution:
//! project > daemon > built-in default. Device settings (theme, keybindings) never reach the
//! daemon.

use std::collections::BTreeMap;

use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scopes {
    DaemonOnly,
    DaemonAndProject,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Bool,
    String,
    /// String or null.
    OptString,
    OneOf(&'static [&'static str]),
    /// One of the listed strings, or null.
    OptOneOf(&'static [&'static str]),
}

#[derive(Debug, Clone, Copy)]
pub struct SettingDef {
    pub key: &'static str,
    pub kind: Kind,
    pub scopes: Scopes,
    pub default: fn() -> Value,
    pub doc: &'static str,
}

const MODES: &[&str] = &[
    "approval-required",
    "auto-accept-edits",
    "auto",
    "full-access",
];
const HARNESSES: &[&str] = &["claude", "codex", "gemini", "acp"];
const EFFORTS: &[&str] = &["minimal", "low", "medium", "high", "xhigh", "max"];

/// Every daemon setting. Features add rows here; the UI renders pages from it.
pub const SETTINGS: &[SettingDef] = &[
    SettingDef {
        key: "defaults.harness",
        kind: Kind::OneOf(HARNESSES),
        scopes: Scopes::DaemonAndProject,
        default: || Value::from("claude"),
        doc: "Harness for new threads.",
    },
    SettingDef {
        key: "defaults.account",
        kind: Kind::OptString,
        scopes: Scopes::DaemonAndProject,
        default: || Value::Null,
        doc: "Account id for new threads; null uses the harness's default account.",
    },
    SettingDef {
        key: "defaults.model",
        kind: Kind::OptString,
        scopes: Scopes::DaemonAndProject,
        default: || Value::Null,
        doc: "Model for new threads; null uses the harness default.",
    },
    SettingDef {
        key: "defaults.effort",
        kind: Kind::OptOneOf(EFFORTS),
        scopes: Scopes::DaemonAndProject,
        default: || Value::Null,
        doc: "Reasoning effort for new threads.",
    },
    SettingDef {
        key: "defaults.mode",
        kind: Kind::OneOf(MODES),
        scopes: Scopes::DaemonAndProject,
        default: || Value::from("auto-accept-edits"),
        doc: "Runtime mode for new threads: edits are accepted, commands and other actions ask (set full-access to never ask).",
    },
    SettingDef {
        key: "members.cap",
        kind: Kind::OneOf(MODES),
        scopes: Scopes::DaemonAndProject,
        default: || Value::from("approval-required"),
        doc: "Turn cap for turns started by non-owners (SPEC §10.3).",
    },
    SettingDef {
        key: "members.attribute_prompts",
        kind: Kind::Bool,
        scopes: Scopes::DaemonAndProject,
        default: || Value::Bool(true),
        doc: "Prefix non-owner prompts with the author's name for the agent.",
    },
    SettingDef {
        key: "worktree.per_thread",
        kind: Kind::Bool,
        scopes: Scopes::DaemonAndProject,
        default: || Value::Bool(false),
        doc: "Create a git worktree for each new thread.",
    },
    SettingDef {
        key: "worktree.branch_prefix",
        kind: Kind::String,
        scopes: Scopes::DaemonAndProject,
        default: || Value::from("tandem/"),
        doc: "Prefix for thread branches.",
    },
    SettingDef {
        key: "worktree.setup_script",
        kind: Kind::OptString,
        scopes: Scopes::DaemonAndProject,
        default: || Value::Null,
        doc: "Command run in a new worktree before the first turn.",
    },
    SettingDef {
        key: "runs.auto_resume",
        kind: Kind::Bool,
        scopes: Scopes::DaemonOnly,
        default: || Value::Bool(false),
        doc: "Resume runs interrupted by a daemon restart (crash-loop cap 3).",
    },
    SettingDef {
        key: "accounts.auto_switch",
        kind: Kind::Bool,
        scopes: Scopes::DaemonOnly,
        default: || Value::Bool(true),
        doc: "When a subscription hits its usage limit, continue on the next signed-in account \
              of the same agent (the existing login first, then added accounts in order).",
    },
    SettingDef {
        key: "accounts.own_login_last",
        kind: Kind::Bool,
        scopes: Scopes::DaemonOnly,
        default: || Value::Bool(false),
        doc: "Use added accounts before the agent's own login on this machine: new threads, \
              delegated tasks and agent switches start on the first added account that can \
              run, and the own login is the last to be switched to.",
    },
    SettingDef {
        key: "threads.recap",
        kind: Kind::Bool,
        scopes: Scopes::DaemonOnly,
        default: || Value::Bool(true),
        doc: "Keep a short recap (goal, state, next step) at the bottom of each thread, written \
              after a turn by the cheapest model of the thread's own agent and account.",
    },
    SettingDef {
        key: "relay.enabled",
        kind: Kind::Bool,
        scopes: Scopes::DaemonOnly,
        default: || Value::Bool(false),
        doc: "Keep a relay link so phones and invitees can reach this daemon.",
    },
    // ---- M5 base (reserved for the relay track; trust reads it to build links)
    SettingDef {
        key: "relay.url",
        kind: Kind::OptString,
        scopes: Scopes::DaemonOnly,
        default: || Value::Null,
        doc: "Relay URL (wss://...) for the relay link, pairing and invite links; null means none configured.",
    },
    // ---- M5 trust (share.*, quota.*)
    SettingDef {
        key: "share.guest_origin",
        kind: Kind::OptString,
        scopes: Scopes::DaemonOnly,
        default: || Value::Null,
        doc: "Origin of the guest web client (https://...) that invite links open; null gives tandem://join links for native clients only.",
    },
    SettingDef {
        key: "share.daemon_name",
        kind: Kind::OptString,
        scopes: Scopes::DaemonOnly,
        default: || Value::Null,
        doc: "Name pairing and invite links show for this daemon; null uses user@host.",
    },
    SettingDef {
        key: "quota.upload_mib_per_day",
        kind: Kind::OneOf(&["16", "64", "256", "1024", "unlimited"]),
        scopes: Scopes::DaemonOnly,
        default: || Value::String("256".into()),
        doc: "Attachment bytes each non-owner may upload per day (MiB).",
    },
    SettingDef {
        key: "power.keep_awake",
        kind: Kind::Bool,
        scopes: Scopes::DaemonOnly,
        default: || Value::Bool(true),
        doc: "Keep the machine awake while runs are active (Linux: systemd-inhibit; macOS: the desktop app).",
    },
    // ---- direct connections (M5 §15)
    SettingDef {
        key: "network.direct.enabled",
        kind: Kind::Bool,
        scopes: Scopes::DaemonOnly,
        default: || Value::Bool(false),
        doc: "Let paired devices and invitees connect straight to this daemon over the LAN or Tailscale (end-to-end encrypted, same pairing as the relay).",
    },
    SettingDef {
        key: "network.direct.bind",
        kind: Kind::String,
        scopes: Scopes::DaemonOnly,
        default: || Value::from("tailscale"),
        doc: "Where the direct listener listens: tailscale, lan, or IP addresses (comma separated). All interfaces only if you list 0.0.0.0 or ::.",
    },
    SettingDef {
        key: "network.direct.port",
        kind: Kind::String,
        scopes: Scopes::DaemonOnly,
        default: || Value::from("47821"),
        doc: "TCP port of the direct listener (0 picks a free port).",
    },
    SettingDef {
        key: "network.direct.tls_cert",
        kind: Kind::OptString,
        scopes: Scopes::DaemonOnly,
        default: || Value::Null,
        doc: "PEM certificate chain for wss:// on the direct port (for example the .crt `tailscale cert` writes); browsers need it. tandem never runs tailscale cert or serve for you.",
    },
    SettingDef {
        key: "network.direct.tls_key",
        kind: Kind::OptString,
        scopes: Scopes::DaemonOnly,
        default: || Value::Null,
        doc: "PEM private key matching network.direct.tls_cert.",
    },
    SettingDef {
        key: "network.web.enabled",
        kind: Kind::Bool,
        scopes: Scopes::DaemonOnly,
        default: || Value::Bool(true),
        doc: "While direct connections are on, also serve the phone web app (the files in <home>/web) on the same addresses, so a phone opens it in its browser. Only static files: everything else still needs pairing.",
    },
    SettingDef {
        key: "network.web.port",
        kind: Kind::String,
        scopes: Scopes::DaemonOnly,
        default: || Value::from("47822"),
        doc: "TCP port of the phone web app (network.web.enabled).",
    },
    // ---- M5 sandbox
    SettingDef {
        key: "sandbox.mode",
        kind: Kind::OneOf(&["auto", "bubblewrap", "landlock", "sandbox-exec", "off"]),
        scopes: Scopes::DaemonOnly,
        default: || Value::from("auto"),
        doc: "OS sandbox around every harness (SPEC §10.6): auto picks bubblewrap, else landlock (Linux) or sandbox-exec (macOS); off runs agents unsandboxed. Applies to harnesses started afterwards.",
    },
    SettingDef {
        key: "sandbox.required",
        kind: Kind::Bool,
        scopes: Scopes::DaemonOnly,
        default: || Value::Bool(false),
        doc: "Refuse to start a harness when no sandbox backend is usable (instead of running it unsandboxed with a warning).",
    },
];

/// The registry as clients see it (`settings.schema`).
pub fn schema() -> Vec<tandem_proto::SettingInfo> {
    use tandem_proto::{SettingInfo, SettingKind};
    let choices = |c: &[&str]| SettingKind::OneOf {
        choices: c.iter().map(|s| (*s).to_owned()).collect(),
    };
    SETTINGS
        .iter()
        .map(|d| {
            let (kind, nullable) = match d.kind {
                Kind::Bool => (SettingKind::Bool, false),
                Kind::String => (SettingKind::String, false),
                Kind::OptString => (SettingKind::String, true),
                Kind::OneOf(c) => (choices(c), false),
                Kind::OptOneOf(c) => (choices(c), true),
            };
            SettingInfo {
                key: d.key.to_owned(),
                kind,
                nullable,
                project: d.scopes == Scopes::DaemonAndProject,
                default: (d.default)(),
                doc: d.doc.to_owned(),
            }
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SettingsError {
    #[error("unknown setting {0}")]
    Unknown(String),
    #[error("{0} cannot be set per project")]
    DaemonOnly(&'static str),
    #[error("invalid value for {key}: {value}")]
    Invalid { key: &'static str, value: Value },
}

pub fn def(key: &str) -> Option<&'static SettingDef> {
    SETTINGS.iter().find(|d| d.key == key)
}

/// Checks a `settings.set`. `Value::Null` clears the key and is always accepted for known keys.
pub fn validate(key: &str, value: &Value, project: bool) -> Result<(), SettingsError> {
    let d = def(key).ok_or_else(|| SettingsError::Unknown(key.to_owned()))?;
    if project && d.scopes == Scopes::DaemonOnly {
        return Err(SettingsError::DaemonOnly(d.key));
    }
    let ok = match (d.kind, value) {
        (_, Value::Null) => true,
        (Kind::Bool, Value::Bool(_)) => true,
        (Kind::String | Kind::OptString, Value::String(_)) => true,
        (Kind::OneOf(opts) | Kind::OptOneOf(opts), Value::String(s)) => opts.contains(&s.as_str()),
        _ => false,
    };
    // Free-form strings with a grammar (checked here so a typo fails at `settings.set`).
    let ok = ok
        && match (d.key, value) {
            ("network.direct.bind", Value::String(s)) => crate::direct::parse_bind(s).is_ok(),
            ("network.direct.port", Value::String(s)) => crate::direct::parse_port(s).is_ok(),
            _ => true,
        };
    if ok {
        Ok(())
    } else {
        Err(SettingsError::Invalid {
            key: d.key,
            value: value.clone(),
        })
    }
}

/// Effective values: project > daemon > default. Unknown stored keys are ignored (a newer
/// daemon may have written them) and project values for daemon-only keys are skipped.
pub fn resolve(
    daemon: &BTreeMap<String, Value>,
    project: Option<&BTreeMap<String, Value>>,
) -> BTreeMap<String, Value> {
    SETTINGS
        .iter()
        .map(|d| {
            let from_project = project
                .filter(|_| d.scopes == Scopes::DaemonAndProject)
                .and_then(|p| p.get(d.key))
                .filter(|v| !v.is_null());
            let value = from_project
                .or_else(|| daemon.get(d.key).filter(|v| !v.is_null()))
                .cloned()
                .unwrap_or_else(d.default);
            (d.key.to_owned(), value)
        })
        .collect()
}

/// The repo settings file at a project's root (SPEC §11.3).
pub const REPO_FILE: &str = "tandem.json";

/// Hidden project-scope key holding the SHA-256 of the trusted `tandem.json`. Keys starting
/// with `_` are bookkeeping: never in the schema, never settable through `settings.set`, and
/// left out of settings documents.
pub const REPO_TRUST_KEY: &str = "_repo.trusted_sha256";

/// Whether a stored key is daemon bookkeeping rather than a setting.
pub fn is_hidden(key: &str) -> bool {
    key.starts_with('_')
}

/// A parsed repo `tandem.json`: the valid project-scoped values it sets and what it ignored.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoFile {
    pub values: BTreeMap<String, Value>,
    pub errors: Vec<String>,
}

/// Parses a repo `tandem.json`. The file is an object of settings, either flat dotted keys
/// (`{"worktree.per_thread": true}`) or nested objects (`{"worktree": {"per_thread": true}}`).
/// Only keys that can be set per project are kept; everything else is reported in `errors`.
pub fn parse_repo(bytes: &[u8]) -> RepoFile {
    let mut out = RepoFile::default();
    let root: Value = match serde_json::from_slice(bytes) {
        Ok(v) => v,
        Err(e) => {
            out.errors.push(format!("not valid JSON: {e}"));
            return out;
        }
    };
    let Value::Object(map) = root else {
        out.errors.push("the file must hold a JSON object".into());
        return out;
    };
    let mut flat = Vec::new();
    flatten("", map, &mut flat);
    for (key, value) in flat {
        if key == "$schema" || is_hidden(&key) {
            continue;
        }
        match validate(&key, &value, true) {
            Ok(()) if value.is_null() => {}
            Ok(()) => {
                out.values.insert(key, value);
            }
            Err(SettingsError::Unknown(k)) => out.errors.push(format!("{k}: unknown setting")),
            Err(SettingsError::DaemonOnly(k)) => {
                out.errors.push(format!("{k}: daemon-only setting"))
            }
            Err(SettingsError::Invalid { key, value }) => {
                out.errors.push(format!("{key}: invalid value {value}"))
            }
        }
    }
    out
}

fn flatten(prefix: &str, map: serde_json::Map<String, Value>, out: &mut Vec<(String, Value)>) {
    for (k, v) in map {
        let key = if prefix.is_empty() {
            k
        } else {
            format!("{prefix}.{k}")
        };
        match v {
            // A nested object names a group unless the whole dotted key is a setting already.
            Value::Object(inner) if def(&key).is_none() => flatten(&key, inner, out),
            v => out.push((key, v)),
        }
    }
}

/// Effective values with the repo layer and where each one came from: per-project override >
/// trusted repo `tandem.json` > daemon > default. Pass `repo` only when the owner trusted it.
pub fn resolve_layers(
    daemon: &BTreeMap<String, Value>,
    repo: Option<&BTreeMap<String, Value>>,
    project: Option<&BTreeMap<String, Value>>,
) -> (
    BTreeMap<String, Value>,
    BTreeMap<String, tandem_proto::SettingSource>,
) {
    use tandem_proto::SettingSource;
    let mut values = BTreeMap::new();
    let mut sources = BTreeMap::new();
    for d in SETTINGS {
        let per_project = d.scopes == Scopes::DaemonAndProject;
        let pick = |m: Option<&BTreeMap<String, Value>>| {
            m.filter(|_| per_project)
                .and_then(|m| m.get(d.key))
                .filter(|v| !v.is_null())
                .cloned()
        };
        let (value, source) = if let Some(v) = pick(project) {
            (v, SettingSource::Project)
        } else if let Some(v) = pick(repo) {
            (v, SettingSource::Repo)
        } else if let Some(v) = daemon.get(d.key).filter(|v| !v.is_null()) {
            (v.clone(), SettingSource::Daemon)
        } else {
            ((d.default)(), SettingSource::Default)
        };
        values.insert(d.key.to_owned(), value);
        sources.insert(d.key.to_owned(), source);
    }
    (values, sources)
}

/// A project's repo `tandem.json` as read now, with trust decided against the project's
/// stored settings. `None` when the file does not exist.
pub fn read_repo(
    project_root: &std::path::Path,
    project_values: &BTreeMap<String, Value>,
) -> Option<tandem_proto::RepoSettings> {
    let path = project_root.join(REPO_FILE);
    let bytes = match read_repo_bytes(&path) {
        RepoRead::Missing => return None,
        RepoRead::Bytes(b) => b,
        // Unreadable files are never parsed, hashed or trusted: the file is repo content the
        // owner has not trusted yet, so a symlink to /dev/zero or a FIFO must not cost memory
        // or a blocked thread (SPEC §11.3).
        RepoRead::Refused(reason) => {
            return Some(tandem_proto::RepoSettings {
                path: path.to_string_lossy().into_owned(),
                sha256: String::new(),
                values: BTreeMap::new(),
                trusted: false,
                errors: vec![reason],
            });
        }
    };
    let sha256 = sha256_hex(&bytes);
    let parsed = parse_repo(&bytes);
    let trusted = project_values
        .get(REPO_TRUST_KEY)
        .and_then(Value::as_str)
        .is_some_and(|t| t == sha256);
    Some(tandem_proto::RepoSettings {
        path: path.to_string_lossy().into_owned(),
        sha256,
        values: parsed.values,
        trusted,
        errors: parsed.errors,
    })
}

/// Largest repo `tandem.json` the daemon reads.
pub const REPO_FILE_MAX_BYTES: u64 = 64 * 1024;

enum RepoRead {
    Missing,
    Bytes(Vec<u8>),
    Refused(String),
}

/// Reads the repo file without following a symlink, without blocking on a FIFO or device,
/// and never more than [`REPO_FILE_MAX_BYTES`].
fn read_repo_bytes(path: &std::path::Path) -> RepoRead {
    use std::io::Read;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    // Checked before opening too, so a symlink is reported as one on every platform.
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return RepoRead::Missing,
        Err(e) => return RepoRead::Refused(format!("cannot read the file: {e}")),
        Ok(m) if m.file_type().is_symlink() => {
            return RepoRead::Refused("the file is a symlink; only a regular file is read".into());
        }
        Ok(m) if !m.is_file() => {
            return RepoRead::Refused("not a regular file".into());
        }
        Ok(_) => {}
    }
    let file = match opts.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return RepoRead::Missing,
        Err(e) => return RepoRead::Refused(format!("cannot read the file: {e}")),
    };
    // The path may have been swapped between the two checks; trust only the opened handle.
    match file.metadata() {
        Ok(m) if m.is_file() => {}
        Ok(_) => return RepoRead::Refused("not a regular file".into()),
        Err(e) => return RepoRead::Refused(format!("cannot read the file: {e}")),
    }
    let mut bytes = Vec::new();
    if let Err(e) = file.take(REPO_FILE_MAX_BYTES + 1).read_to_end(&mut bytes) {
        return RepoRead::Refused(format!("cannot read the file: {e}"));
    }
    if bytes.len() as u64 > REPO_FILE_MAX_BYTES {
        return RepoRead::Refused(format!(
            "the file is larger than {} KiB and is not read",
            REPO_FILE_MAX_BYTES / 1024
        ));
    }
    RepoRead::Bytes(bytes)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    tandem_store::hex(&Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn defaults_validate_against_their_own_kinds() {
        for d in SETTINGS {
            validate(d.key, &(d.default)(), false).unwrap();
        }
        let mut keys: Vec<_> = SETTINGS.iter().map(|d| d.key).collect();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), SETTINGS.len(), "duplicate setting key");
    }

    #[test]
    fn validation() {
        assert!(validate("defaults.mode", &json!("auto"), true).is_ok());
        assert!(matches!(
            validate("defaults.mode", &json!("yolo"), false),
            Err(SettingsError::Invalid { .. })
        ));
        assert!(matches!(
            validate("relay.enabled", &json!(true), true),
            Err(SettingsError::DaemonOnly(_))
        ));
        assert!(matches!(
            validate("nope", &json!(1), false),
            Err(SettingsError::Unknown(_))
        ));
        assert!(validate("defaults.model", &Value::Null, false).is_ok());
        assert!(validate("worktree.per_thread", &json!("yes"), false).is_err());
    }

    #[test]
    fn project_overrides_daemon_overrides_default() {
        let daemon = BTreeMap::from([
            ("defaults.mode".to_owned(), json!("auto")),
            ("relay.enabled".to_owned(), json!(true)),
            ("from.the.future".to_owned(), json!(1)),
        ]);
        let project = BTreeMap::from([
            ("defaults.mode".to_owned(), json!("approval-required")),
            ("relay.enabled".to_owned(), json!(false)),
            ("worktree.per_thread".to_owned(), Value::Null),
        ]);
        let eff = resolve(&daemon, Some(&project));
        assert_eq!(eff["defaults.mode"], json!("approval-required"));
        assert_eq!(
            eff["relay.enabled"],
            json!(true),
            "daemon-only keys ignore project values"
        );
        assert_eq!(
            eff["worktree.per_thread"],
            json!(false),
            "null falls through to default"
        );
        assert!(!eff.contains_key("from.the.future"));
        assert_eq!(resolve(&daemon, None)["defaults.mode"], json!("auto"));
        assert_eq!(
            resolve(&BTreeMap::new(), None)["defaults.mode"],
            json!("auto-accept-edits")
        );
    }

    #[test]
    fn repo_file_flat_and_nested_with_errors() {
        let f = parse_repo(
            br#"{
                "$schema": "https://tandem.dev/schema/tandem.json",
                "worktree": {"per_thread": true, "setup_script": "pnpm i"},
                "defaults.mode": "auto",
                "power.keep_awake": false,
                "defaults": {"effort": "huge"},
                "nope": 1,
                "_repo.trusted_sha256": "self-trust"
            }"#,
        );
        assert_eq!(
            f.values,
            BTreeMap::from([
                ("defaults.mode".to_owned(), json!("auto")),
                ("worktree.per_thread".to_owned(), json!(true)),
                ("worktree.setup_script".to_owned(), json!("pnpm i")),
            ])
        );
        assert_eq!(f.errors.len(), 3, "{:?}", f.errors);
        assert!(f.errors.iter().any(|e| e.contains("daemon-only")));
        assert!(f.errors.iter().any(|e| e.starts_with("defaults.effort")));
        assert!(f.errors.iter().any(|e| e.starts_with("nope")));
        assert_eq!(parse_repo(b"[1]").errors.len(), 1);
        assert!(parse_repo(b"{oops").errors[0].starts_with("not valid JSON"));
    }

    #[test]
    fn repo_file_read_is_bounded_and_never_follows_links() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = root.join(REPO_FILE);
        let none = BTreeMap::new();
        assert!(read_repo(root, &none).is_none(), "missing file");

        // A symlink to an endless device must not be read (it would grow until OOM).
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/dev/zero", &path).unwrap();
            let r = read_repo(root, &none).unwrap();
            assert!(!r.trusted && r.values.is_empty() && r.sha256.is_empty());
            assert!(r.errors[0].contains("symlink"), "{:?}", r.errors);
            std::fs::remove_file(&path).unwrap();

            // A FIFO would block a blocking-pool thread forever.
            let made = std::process::Command::new("mkfifo")
                .arg(&path)
                .status()
                .unwrap();
            assert!(made.success());
            let (tx, rx) = std::sync::mpsc::channel();
            let r2 = root.to_owned();
            std::thread::spawn(move || {
                let _ = tx.send(read_repo(&r2, &BTreeMap::new()));
            });
            let r = rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("reading a FIFO blocked")
                .unwrap();
            assert!(r.errors[0].contains("not a regular file"), "{:?}", r.errors);
            std::fs::remove_file(&path).unwrap();
        }

        // Oversized: refused, never hashed or trusted, even if a matching hash was stored.
        let mut big = br#"{"worktree.per_thread": true, "pad": ""#.to_vec();
        big.resize(REPO_FILE_MAX_BYTES as usize + 10, b' ');
        big.extend_from_slice(br#""}"#);
        std::fs::write(&path, &big).unwrap();
        let stored = BTreeMap::from([(REPO_TRUST_KEY.to_owned(), json!(sha256_hex(&big)))]);
        let r = read_repo(root, &stored).unwrap();
        assert!(!r.trusted && r.values.is_empty());
        assert!(r.errors[0].contains("larger than 64 KiB"), "{:?}", r.errors);

        // At the limit it still reads.
        let mut ok = br#"{"worktree.per_thread": true}"#.to_vec();
        ok.resize(REPO_FILE_MAX_BYTES as usize, b' ');
        std::fs::write(&path, &ok).unwrap();
        let stored = BTreeMap::from([(REPO_TRUST_KEY.to_owned(), json!(sha256_hex(&ok)))]);
        let r = read_repo(root, &stored).unwrap();
        assert!(r.trusted && r.errors.is_empty(), "{:?}", r.errors);
        assert_eq!(r.values["worktree.per_thread"], json!(true));
    }

    #[test]
    fn layers_project_over_repo_over_daemon_over_default() {
        use tandem_proto::SettingSource as S;
        let daemon = BTreeMap::from([
            ("defaults.mode".to_owned(), json!("auto")),
            ("worktree.branch_prefix".to_owned(), json!("d/")),
        ]);
        let repo = BTreeMap::from([
            ("defaults.mode".to_owned(), json!("full-access")),
            ("worktree.per_thread".to_owned(), json!(true)),
            ("worktree.branch_prefix".to_owned(), json!("r/")),
        ]);
        let project = BTreeMap::from([("worktree.branch_prefix".to_owned(), json!("p/"))]);
        let (eff, src) = resolve_layers(&daemon, Some(&repo), Some(&project));
        assert_eq!(eff["worktree.branch_prefix"], json!("p/"));
        assert_eq!(src["worktree.branch_prefix"], S::Project);
        assert_eq!(eff["defaults.mode"], json!("full-access"));
        assert_eq!(src["defaults.mode"], S::Repo);
        assert_eq!(src["worktree.per_thread"], S::Repo);
        assert_eq!(src["power.keep_awake"], S::Default);
        // An untrusted file is passed as None: the daemon value wins.
        let (eff, src) = resolve_layers(&daemon, None, Some(&project));
        assert_eq!(eff["defaults.mode"], json!("auto"));
        assert_eq!(src["defaults.mode"], S::Daemon);
        assert_eq!(eff, resolve(&daemon, Some(&project)));
    }
}
