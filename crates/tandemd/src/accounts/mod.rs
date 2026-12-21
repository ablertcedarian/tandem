//! Accounts and multiple subscriptions per harness (SPEC §6, R2).
//!
//! - [`service::Accounts`] — the registry persisted in the store, sign-in flows, identity
//!   checks, usage meters, and the account environment every session spawns with.
//! - [`claude_home`] / [`codex_home`] / [`links`] — default-private shadow homes, materialized
//!   before every spawn and repaired by [`watch`] when a link is replaced.
//! - [`lease`] — one live process per native session id, across accounts.
//! - [`signin`] / [`identity`] — the CLIs' own login and status commands, run by the daemon.
//! - [`usage`] — meters and the parsers drivers use for `rate_limit_event`, `get_usage` and
//!   Codex rate-limit snapshots.
//! - [`handoff`] — the portable transcript for "continue on another account".
//! - [`env`] — allowlisted child environments and secret-file indirection.

pub mod claude_home;
pub mod codex_home;
pub mod env;
pub mod handoff;
pub mod identity;
pub mod lease;
pub mod links;
pub mod rotation;
pub mod service;
pub mod signin;
pub mod usage;
pub mod vault;
pub mod watch;

use std::path::{Path, PathBuf};
use std::time::Duration;

use tandem_proto::{AccountId, HarnessKind, HarnessRef};

pub use codex_home::CodexOptions;
pub use service::Accounts;

use std::sync::{Arc, OnceLock, Weak};

use crate::harness::{AccountResolver, HarnessError};
use tandem_proto::AccountInfo;

/// The daemon's account manager, for drivers built before it exists (`serve` builds the
/// drivers, then the daemon that owns the manager, then fills the slot).
#[derive(Clone, Default)]
pub struct AccountsSlot(Arc<OnceLock<Weak<Accounts>>>);

impl std::fmt::Debug for AccountsSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("AccountsSlot")
            .field(&self.0.get().is_some())
            .finish()
    }
}

impl AccountsSlot {
    pub fn set(&self, accounts: &Arc<Accounts>) {
        let _ = self.0.set(Arc::downgrade(accounts));
    }

    /// The drivers' resolver: every account's real home and quirk env from the manager
    /// ([`Accounts::env_for`]). Until the slot is filled (or after the daemon is gone) it
    /// fails instead of guessing account 0's login.
    pub fn resolver(&self) -> AccountResolver {
        let slot = self.0.clone();
        Arc::new(move |account: &AccountInfo| {
            let accounts = slot.get().and_then(Weak::upgrade);
            let account = account.clone();
            Box::pin(async move {
                match accounts {
                    Some(a) => a.env_for(&account).await,
                    None => Err(HarnessError::Unavailable(
                        "the account manager is not running".into(),
                    )),
                }
            })
        })
    }
}

/// The all-zero id: accepted everywhere as an alias for "account 0 of the selected harness"
/// (the M3 desktop's "Default account" sends it; see M0-INTERFACES.md "Account 0").
pub fn is_default_alias(id: AccountId) -> bool {
    id == AccountId::from_parts(0, [0; 10])
}

/// The account a thread selection runs on: its account, or account 0 of its harness when it
/// names none (or names the zero-id alias).
pub fn effective_account(selected: Option<AccountId>, harness: &HarnessRef) -> AccountId {
    selected
        .filter(|id| !is_default_alias(*id))
        .unwrap_or_else(|| default_account_id(harness))
}

/// Account 0 of a harness: a stable id per harness (kind + ACP agent), so its auth state and
/// meters survive restarts without a stored row.
pub fn default_account_id(harness: &HarnessRef) -> AccountId {
    // FNV-1a over the harness name; ms = 0 keeps account-0 ids recognizable.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let kind = match harness.kind {
        HarnessKind::Claude => "claude",
        HarnessKind::Codex => "codex",
        HarnessKind::Acp => "acp",
        HarnessKind::Gemini => "gemini",
    };
    for b in kind
        .bytes()
        .chain(*b":")
        .chain(harness.agent.as_deref().unwrap_or("").bytes())
    {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    let mut rand = [0u8; 10];
    rand[..8].copy_from_slice(&h.to_be_bytes());
    rand[8] = 0xac;
    rand[9] = 0x00;
    AccountId::from_parts(0, rand)
}

/// Where accounts live and which binaries the daemon runs for them.
#[derive(Debug, Clone)]
pub struct AccountsConfig {
    /// Shadow homes go under `<state_root>/<harness>/<account id>`; secrets under
    /// `<state_root>/secrets`.
    pub state_root: PathBuf,
    /// The shared Claude home (`~/.claude`), which account 0 uses directly.
    pub claude_shared: PathBuf,
    /// The shared Codex home (`~/.codex`).
    pub codex_shared: PathBuf,
    pub claude_bin: PathBuf,
    pub codex_bin: PathBuf,
    /// Antigravity's CLI (`agy`), which the Gemini harness drives as `agy acp` and signs in
    /// with `agy acp --login`.
    pub gemini_bin: PathBuf,
    /// Allowlisted daemon environment every child starts from ([`env::base_env`]).
    pub base_env: Vec<(String, String)>,
    pub codex: CodexOptions,
    /// Watch shadow homes and repair drift as it happens.
    pub watch: bool,
    /// Re-check auth state in the background when `account.list` finds it this stale.
    pub auto_refresh: Option<Duration>,
    /// How long a sign-in stays answerable when the CLI does not say.
    pub sign_in_ttl: Duration,
    /// How long a login CLI gets to print its URL.
    pub start_timeout: Duration,
    pub status_timeout: Duration,
    /// How long an open waits for a closing session of the same id to let go of its lease.
    pub lease_wait: Duration,
    /// "Resume at reset" fires this long after the reported reset, so the provider's clock
    /// has certainly passed it.
    pub resume_slack: Duration,
    /// Allow accounts beyond account 0 for ACP agents. Off in production: the quirk table
    /// (`harness::acp::quirks`) names a config-dir variable only for claude-code-acp and
    /// codex-acp, other agents would run on account 0's login, and there is no ACP identity
    /// check to catch that. Tests with the fake ACP harness turn it on.
    pub extra_acp_accounts: bool,
    /// Where account tokens and API keys live at rest ([`vault`]): the Secret Service when one
    /// answers (`Auto`), else 0600 files.
    pub secret_backend: crate::mcp::secrets::Backend,
}

impl AccountsConfig {
    /// Platform defaults (SPEC §6): `~/.local/state/tandem` (or `$XDG_STATE_HOME/tandem`) on
    /// Linux, `~/Library/Application Support/tandem` on macOS. Overrides for tests and the
    /// verification scripts: `TANDEM_ACCOUNTS_ROOT`, `TANDEM_CLAUDE_BIN`, `TANDEM_CODEX_BIN`,
    /// `TANDEM_AGY_BIN`.
    pub fn from_env() -> Self {
        let var = |k: &str| {
            std::env::var_os(k)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        };
        let home = var("HOME").unwrap_or_else(|| PathBuf::from("/"));
        let state_root = var("TANDEM_ACCOUNTS_ROOT").unwrap_or_else(|| {
            if cfg!(target_os = "macos") {
                home.join("Library/Application Support/tandem")
            } else {
                var("XDG_STATE_HOME")
                    .filter(|p| p.is_absolute())
                    .unwrap_or_else(|| home.join(".local/state"))
                    .join("tandem")
            }
        });
        let path = crate::user_path::effective();
        let bin = |k: &str, name: &str| {
            crate::user_path::resolve(var(k).unwrap_or_else(|| name.into()), &path)
        };
        let vars = std::env::vars()
            .filter(|(k, _)| k != "PATH")
            .chain(path.to_str().map(|p| ("PATH".to_string(), p.to_string())));
        Self {
            state_root,
            claude_shared: home.join(".claude"),
            codex_shared: home.join(".codex"),
            claude_bin: bin("TANDEM_CLAUDE_BIN", "claude"),
            codex_bin: bin("TANDEM_CODEX_BIN", "codex"),
            gemini_bin: bin("TANDEM_AGY_BIN", "agy"),
            base_env: env::base_env(vars),
            codex: CodexOptions::default(),
            watch: true,
            auto_refresh: Some(Duration::from_secs(300)),
            sign_in_ttl: Duration::from_secs(600),
            start_timeout: Duration::from_secs(30),
            status_timeout: Duration::from_secs(25),
            lease_wait: Duration::from_secs(30),
            resume_slack: Duration::from_secs(30),
            extra_acp_accounts: false,
            secret_backend: crate::mcp::secrets::Backend::Auto,
        }
    }

    /// Everything under `root`, with fake binaries: for tests that must never touch the real
    /// homes or logins.
    pub fn sandboxed(root: &Path, claude_bin: PathBuf, codex_bin: PathBuf) -> Self {
        let home = root.join("home");
        Self {
            state_root: root.join("state/tandem"),
            claude_shared: home.join(".claude"),
            codex_shared: home.join(".codex"),
            claude_bin,
            codex_bin,
            gemini_bin: root.join("bin/agy"),
            base_env: vec![
                ("PATH".into(), "/usr/bin:/bin".into()),
                ("HOME".into(), home.to_string_lossy().into_owned()),
            ],
            codex: CodexOptions::default(),
            watch: false,
            auto_refresh: None,
            sign_in_ttl: Duration::from_secs(60),
            start_timeout: Duration::from_secs(10),
            status_timeout: Duration::from_secs(10),
            lease_wait: Duration::from_secs(2),
            resume_slack: Duration::ZERO,
            extra_acp_accounts: true,
            secret_backend: crate::mcp::secrets::Backend::File,
        }
    }

    pub fn secrets_dir(&self) -> PathBuf {
        self.state_root.join("secrets")
    }

    /// The literal shadow-home path of an account (never canonicalized: macOS hashes it).
    pub fn shadow_home(&self, harness: HarnessKind, account_id: AccountId) -> Option<PathBuf> {
        let dir = match harness {
            HarnessKind::Claude => "claude",
            HarnessKind::Codex => "codex",
            // `agy` has no config-dir variable: Gemini runs on its own login (account 0).
            HarnessKind::Acp | HarnessKind::Gemini => return None,
        };
        Some(self.state_root.join(dir).join(account_id.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_ids_are_stable_and_distinct() {
        let c = HarnessRef {
            kind: HarnessKind::Claude,
            agent: None,
        };
        let x = HarnessRef {
            kind: HarnessKind::Codex,
            agent: None,
        };
        let g = HarnessRef {
            kind: HarnessKind::Acp,
            agent: Some("gemini".into()),
        };
        assert_eq!(default_account_id(&c), default_account_id(&c.clone()));
        assert_ne!(default_account_id(&c), default_account_id(&x));
        assert_ne!(default_account_id(&x), default_account_id(&g));
        assert_eq!(default_account_id(&c).unix_ms(), 0);
    }

    #[test]
    fn the_zero_id_aliases_the_selected_harness_default() {
        let c = HarnessRef {
            kind: HarnessKind::Claude,
            agent: None,
        };
        let x = HarnessRef {
            kind: HarnessKind::Codex,
            agent: None,
        };
        let zero = AccountId::from_parts(0, [0; 10]);
        assert!(is_default_alias(zero));
        assert!(!is_default_alias(default_account_id(&c)));
        assert_eq!(effective_account(Some(zero), &c), default_account_id(&c));
        assert_eq!(effective_account(Some(zero), &x), default_account_id(&x));
        assert_eq!(effective_account(None, &x), default_account_id(&x));
        let other = AccountId::from_parts(5, [5; 10]);
        assert_eq!(effective_account(Some(other), &c), other);
    }

    #[test]
    fn shadow_paths() {
        let cfg = AccountsConfig::sandboxed(Path::new("/r"), "c".into(), "x".into());
        let a = AccountId::from_parts(1, [1; 10]);
        assert_eq!(
            cfg.shadow_home(HarnessKind::Claude, a),
            Some(PathBuf::from(format!("/r/state/tandem/claude/{a}")))
        );
        assert_eq!(cfg.shadow_home(HarnessKind::Acp, a), None);
    }
}
