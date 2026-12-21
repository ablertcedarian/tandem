//! Child environments for harness processes (SPEC §5, R2 C.5.6). Every harness, sign-in and
//! status check starts from an **allowlist** of the daemon's environment, never from all of it:
//! an inherited `CLAUDE_CODE_OAUTH_TOKEN` silently overrides every config dir's login (T3
//! #46070), and host-session variables make a child join the parent's session.
//!
//! Secrets never appear in [`AccountEnv::env`] values (it derives `Debug` and travels inside
//! `SessionSpec`). Instead an entry names a 0600 file:
//! - `TANDEM_SECRET_ENV_<NAME>=<file>`: the spawner sets `<NAME>` to the file's contents.
//! - `TANDEM_SECRET_FD_<NAME>=<file>`: the spawner passes the file as an inherited descriptor
//!   and sets [`fd_variable`] (`<NAME>_FILE_DESCRIPTOR` by default) to its number. A spawner
//!   that cannot pass descriptors falls back to the `TANDEM_SECRET_ENV_` behaviour
//!   (short-lived status checks do).
//!
//! [`resolve`] turns entries into the final variable list for spawners in this crate; harness
//! drivers use [`classify`] to do the descriptor passing themselves.

use std::path::{Path, PathBuf};

use crate::harness::AccountEnv;

pub const SECRET_ENV_PREFIX: &str = "TANDEM_SECRET_ENV_";
pub const SECRET_FD_PREFIX: &str = "TANDEM_SECRET_FD_";

/// Inherited variables a harness may see.
pub const ALLOW: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LANGUAGE",
    "TERM",
    "COLORTERM",
    "TZ",
    "TMPDIR",
    "XDG_RUNTIME_DIR",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
    "DBUS_SESSION_BUS_ADDRESS",
    "SSH_AUTH_SOCK",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "all_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
];

/// Inherited prefixes a harness may see (locale categories).
pub const ALLOW_PREFIXES: &[&str] = &["LC_"];

/// Never inherited, even if a future allowlist entry matched (R2 A.6, C.5.6): auth overrides,
/// config-dir overrides and host-session variables.
pub fn is_stripped(name: &str) -> bool {
    const EXACT: &[&str] = &[
        "CLAUDECODE",
        "CLAUDE_CONFIG_DIR",
        "CLAUDE_SECURESTORAGE_CONFIG_DIR",
        "CODEX_HOME",
        "CODEX_SQLITE_HOME",
        "OPENAI_API_KEY",
        "CODEX_API_KEY",
    ];
    EXACT.contains(&name)
        || name.starts_with("CLAUDE_CODE_")
        || name.starts_with("ANTHROPIC_")
        || name.starts_with("TANDEM_SECRET_")
}

/// The allowlisted part of `vars` (normally `std::env::vars()`).
pub fn base_env(vars: impl IntoIterator<Item = (String, String)>) -> Vec<(String, String)> {
    let mut out: Vec<_> = vars
        .into_iter()
        .filter(|(k, _)| {
            (ALLOW.contains(&k.as_str()) || ALLOW_PREFIXES.iter().any(|p| k.starts_with(p)))
                && !is_stripped(k)
        })
        .collect();
    out.sort();
    out
}

/// One entry of [`AccountEnv::env`], with secret references recognized.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvEntry {
    Plain {
        name: String,
        value: String,
    },
    /// Set `name` to the contents of `file`.
    SecretValue {
        name: String,
        file: PathBuf,
    },
    /// Pass `file` as a descriptor and set [`fd_variable`]`(name)` to its number.
    SecretFd {
        name: String,
        file: PathBuf,
    },
}

pub fn secret_env_entry(name: &str, file: &Path) -> (String, String) {
    (
        format!("{SECRET_ENV_PREFIX}{name}"),
        file.to_string_lossy().into_owned(),
    )
}

pub fn secret_fd_entry(name: &str, file: &Path) -> (String, String) {
    (
        format!("{SECRET_FD_PREFIX}{name}"),
        file.to_string_lossy().into_owned(),
    )
}

pub fn classify(env: &[(String, String)]) -> Vec<EnvEntry> {
    env.iter()
        .map(|(k, v)| {
            if let Some(name) = k.strip_prefix(SECRET_ENV_PREFIX) {
                EnvEntry::SecretValue {
                    name: name.into(),
                    file: v.into(),
                }
            } else if let Some(name) = k.strip_prefix(SECRET_FD_PREFIX) {
                EnvEntry::SecretFd {
                    name: name.into(),
                    file: v.into(),
                }
            } else {
                EnvEntry::Plain {
                    name: k.clone(),
                    value: v.clone(),
                }
            }
        })
        .collect()
}

/// `base` plus the account's variables, with secret files read into values (descriptor
/// entries fall back to plain values; see the module docs). Later entries win.
pub fn resolve(
    base: &[(String, String)],
    account: &AccountEnv,
) -> std::io::Result<Vec<(String, String)>> {
    let mut out: Vec<(String, String)> = base.to_vec();
    let mut set = |k: String, v: String| {
        out.retain(|(name, _)| *name != k);
        out.push((k, v));
    };
    for entry in classify(&account.env) {
        match entry {
            EnvEntry::Plain { name, value } => set(name, value),
            EnvEntry::SecretValue { name, file } | EnvEntry::SecretFd { name, file } => {
                let value = std::fs::read_to_string(&file)?;
                set(name, value.trim_end_matches(['\r', '\n']).to_owned());
            }
        }
    }
    Ok(out)
}

/// Resolves the secret references left in a spawner's final environment (`TANDEM_SECRET_ENV_*`
/// and `TANDEM_SECRET_FD_*`, from [`AccountEnv::env`]) into the variables they name, read from
/// their 0600 files. The harness drivers spawn through `jsonl-rpc`/`tandem-shim`, which cannot
/// pass descriptors, so `FD` references take the value fallback described above.
pub fn resolve_refs(env: &mut Vec<(String, String)>) -> std::io::Result<()> {
    let mut os: Vec<(std::ffi::OsString, std::ffi::OsString)> = std::mem::take(env)
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()))
        .collect();
    let r = resolve_refs_os(&mut os);
    *env = os
        .into_iter()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.to_string_lossy().into_owned(),
            )
        })
        .collect();
    r
}

/// First descriptor number [`take_fd_refs_os`] hands out (0-2 are stdio).
pub const FIRST_SECRET_FD: i32 = 3;

/// Takes the `TANDEM_SECRET_FD_<NAME>` references out of a spawner's environment and turns
/// each into a descriptor: the returned `(fd, file)` pairs go to
/// [`jsonl_rpc::ChildSpec::fd_files`], and `<NAME>_FILE_DESCRIPTOR=<fd>` is set in their place
/// (Claude's `CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR`). The token itself is then in no
/// environment, so tool commands the CLI runs do not inherit it (SPEC §6, review A5).
pub fn take_fd_refs_os(
    env: &mut Vec<(std::ffi::OsString, std::ffi::OsString)>,
) -> Vec<(i32, PathBuf)> {
    let mut files = Vec::new();
    let mut announce = Vec::new();
    env.retain(|(k, v)| {
        let Some(name) = k.to_str().and_then(|k| k.strip_prefix(SECRET_FD_PREFIX)) else {
            return true;
        };
        let fd = FIRST_SECRET_FD + files.len() as i32;
        files.push((fd, PathBuf::from(v)));
        announce.push((fd_variable(name), fd.to_string()));
        // The plain variable must not shadow the descriptor (it would win in the CLI).
        announce.push((name.to_owned(), String::new()));
        false
    });
    for (k, v) in announce {
        env.retain(|(ek, _)| ek.to_str() != Some(k.as_str()));
        if !v.is_empty() {
            env.push((k.into(), v.into()));
        }
    }
    files
}

/// The variable that tells the CLI which descriptor holds secret `name`: `<NAME>_FILE_DESCRIPTOR`,
/// except where the CLI names it otherwise (Claude reads its API key from
/// `CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR`, through the same reader as the OAuth token's).
pub fn fd_variable(name: &str) -> String {
    match name {
        "ANTHROPIC_API_KEY" => "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR".into(),
        _ => format!("{name}_FILE_DESCRIPTOR"),
    }
}

/// [`resolve_refs`] over `OsString` pairs.
pub fn resolve_refs_os(
    env: &mut Vec<(std::ffi::OsString, std::ffi::OsString)>,
) -> std::io::Result<()> {
    let mut resolved = Vec::new();
    let mut err = None;
    env.retain(|(k, v)| {
        let Some(k) = k.to_str() else { return true };
        let name = k
            .strip_prefix(SECRET_ENV_PREFIX)
            .or_else(|| k.strip_prefix(SECRET_FD_PREFIX));
        let Some(name) = name else { return true };
        match std::fs::read_to_string(Path::new(v)) {
            Ok(value) => resolved.push((
                name.to_owned(),
                value.trim_end_matches(['\r', '\n']).to_owned(),
            )),
            Err(e) => {
                err.get_or_insert(e);
            }
        }
        false
    });
    if let Some(e) = err {
        return Err(e);
    }
    for (k, v) in resolved {
        env.retain(|(ek, _)| ek.to_str() != Some(k.as_str()));
        env.push((k.into(), v.into()));
    }
    Ok(())
}

/// Applies `vars` to `cmd` from a cleared environment.
pub fn apply(cmd: &mut tokio::process::Command, vars: &[(String, String)]) {
    cmd.env_clear();
    cmd.envs(vars.iter().map(|(k, v)| (k.as_str(), v.as_str())));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::AccountHome;
    use tandem_proto::AccountId;

    fn vars(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn spawner_refs_resolve_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("key");
        std::fs::write(&key, "sk-test\n").unwrap();
        let mut env = vars(&[("PATH", "/bin"), ("ANTHROPIC_API_KEY", "stale")]);
        env.push(secret_env_entry("ANTHROPIC_API_KEY", &key));
        env.push(secret_fd_entry("CLAUDE_CODE_OAUTH_TOKEN", &key));
        resolve_refs(&mut env).unwrap();
        assert_eq!(
            env,
            vars(&[
                ("PATH", "/bin"),
                ("ANTHROPIC_API_KEY", "sk-test"),
                ("CLAUDE_CODE_OAUTH_TOKEN", "sk-test")
            ])
        );
        let mut missing = vec![secret_env_entry("X", &dir.path().join("nope"))];
        assert!(resolve_refs(&mut missing).is_err());
    }

    #[test]
    fn fd_refs_become_descriptors_and_leave_no_value_in_env() {
        let os = |l: &[(&str, &str)]| -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
            l.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect()
        };
        let mut env = os(&[
            ("PATH", "/bin"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "stale"),
            ("TANDEM_SECRET_FD_CLAUDE_CODE_OAUTH_TOKEN", "/s/tok"),
            ("TANDEM_SECRET_ENV_OTHER", "/s/other"),
            ("ANTHROPIC_API_KEY", "stale"),
            ("TANDEM_SECRET_FD_ANTHROPIC_API_KEY", "/s/key"),
        ]);
        let files = take_fd_refs_os(&mut env);
        assert_eq!(
            files,
            vec![(3, PathBuf::from("/s/tok")), (4, PathBuf::from("/s/key"))]
        );
        assert_eq!(
            env,
            os(&[
                ("PATH", "/bin"),
                ("TANDEM_SECRET_ENV_OTHER", "/s/other"),
                ("CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR", "3"),
                ("CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR", "4"),
            ])
        );
    }

    #[test]
    fn base_env_keeps_allowlist_and_drops_overrides() {
        let env = base_env(vars(&[
            ("PATH", "/bin"),
            ("HOME", "/h"),
            ("LC_ALL", "C"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "x"),
            ("CLAUDE_CODE_SESSION_ID", "x"),
            ("CLAUDECODE", "1"),
            ("ANTHROPIC_API_KEY", "x"),
            ("CLAUDE_CONFIG_DIR", "/elsewhere"),
            ("CODEX_HOME", "/elsewhere"),
            ("OPENAI_API_KEY", "x"),
            ("RANDOM_THING", "x"),
        ]));
        assert_eq!(
            env,
            vars(&[("HOME", "/h"), ("LC_ALL", "C"), ("PATH", "/bin")])
        );
    }

    #[test]
    fn secrets_resolve_from_files_and_never_sit_in_the_spec() {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("key");
        std::fs::write(&key, "sk-test\n").unwrap();
        let tok = dir.path().join("tok");
        std::fs::write(&tok, "oat-test").unwrap();
        let account = AccountEnv {
            account_id: AccountId::new(),
            home: AccountHome::Default,
            env: vec![
                ("CLAUDE_CONFIG_DIR".into(), "/s".into()),
                secret_env_entry("ANTHROPIC_API_KEY", &key),
                secret_fd_entry("CLAUDE_CODE_OAUTH_TOKEN", &tok),
            ],
        };
        assert!(!format!("{account:?}").contains("sk-test"));
        let entries = classify(&account.env);
        assert!(
            matches!(&entries[2], EnvEntry::SecretFd { name, .. } if name == "CLAUDE_CODE_OAUTH_TOKEN")
        );
        let out = resolve(
            &vars(&[("PATH", "/bin"), ("CLAUDE_CONFIG_DIR", "/old")]),
            &account,
        )
        .unwrap();
        assert_eq!(
            out,
            vars(&[
                ("PATH", "/bin"),
                ("CLAUDE_CONFIG_DIR", "/s"),
                ("ANTHROPIC_API_KEY", "sk-test"),
                ("CLAUDE_CODE_OAUTH_TOKEN", "oat-test"),
            ])
        );
    }
}
