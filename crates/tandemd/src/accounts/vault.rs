//! Where account tokens and API keys live at rest (SPEC §10.6: "On Linux, secrets use the
//! Secret Service when a session bus exists; otherwise a 0600 file").
//!
//! - **Secret Service** (Linux, a session bus, `secret-tool`, and a provider that answers a
//!   probe round trip; [`crate::mcp::secrets::SecretStore`]): items `service=tandem
//!   key=account/<id>/<name>`. Harness launches still take secrets as file references
//!   ([`crate::accounts::env::secret_fd_entry`]), so the daemon keeps each one in a sealed
//!   memfd and references it as `/proc/self/fd/<n>`: readable by the daemon (which reads it
//!   into the descriptor pipe the harness gets) and by nothing else on disk.
//! - **File**: `<accounts root>/secrets/<id>.<name>`, 0600 in a 0700 directory, plaintext at
//!   rest (macOS, no session bus, no keyring, or `secret-tool` missing). The agent sandbox
//!   denies the directory either way.
//!
//! A file left from before the keyring was available keeps working; the next sign-in moves
//! the secret into the keyring and removes the file.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tandem_proto::AccountId;

use crate::mcp::secrets::{Backend, SecretStore};

/// The keyring item key of one account secret.
pub fn item_key(id: AccountId, name: &str) -> String {
    format!("account/{id}/{name}")
}

/// Account secrets at rest.
#[derive(Debug)]
pub struct Vault {
    keyring: Option<SecretStore>,
    /// Keyring secrets the daemon holds for launches, as memfds.
    held: Mutex<HashMap<String, std::os::fd::OwnedFd>>,
}

impl Vault {
    /// Opens the backend: the Secret Service when `backend` allows it and a provider answers,
    /// else files. Blocking (the probe runs `secret-tool`, bounded at 5 s).
    pub fn open(backend: &Backend, state_root: &Path, env: &[(String, String)]) -> Self {
        let store = match backend {
            Backend::File => None,
            b => Some(SecretStore::open(b, &state_root.join("mcp"), env)),
        };
        Self {
            keyring: store.filter(|s| !s.plaintext_at_rest() && cfg!(target_os = "linux")),
            held: Mutex::default(),
        }
    }

    /// What `doctor` and logs show.
    pub fn label(&self) -> &'static str {
        if self.keyring.is_some() {
            "Secret Service"
        } else {
            "plaintext file (0600)"
        }
    }

    pub fn uses_keyring(&self) -> bool {
        self.keyring.is_some()
    }

    fn held(&self) -> std::sync::MutexGuard<'_, HashMap<String, std::os::fd::OwnedFd>> {
        self.held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Stores `secret`: in the keyring when there is one (removing a `file` from before), else
    /// in `file` (0600). Blocking.
    pub fn store(&self, id: AccountId, name: &str, file: &Path, secret: &str) -> io::Result<()> {
        if let Some(k) = &self.keyring {
            let key = item_key(id, name);
            match k.set(&key, secret) {
                Ok(()) => {
                    let _ = std::fs::remove_file(file);
                    self.hold(&key, secret)?;
                    return Ok(());
                }
                Err(e) => tracing::warn!(
                    error = %e,
                    "the Secret Service refused an account secret; storing it in a 0600 file"
                ),
            }
        }
        if let Some(dir) = file.parent() {
            crate::accounts::links::mkdir_private(dir)?;
        }
        crate::serve::write_private(file, secret.as_bytes())
    }

    /// Loads the keyring secrets of these `(account, name)` pairs into memfds, for
    /// [`Vault::reference`]. Blocking; pairs with no item are skipped.
    pub fn load(&self, wanted: &[(AccountId, &'static str)]) {
        let Some(k) = &self.keyring else { return };
        for (id, name) in wanted {
            let key = item_key(*id, name);
            if self.held().contains_key(&key) {
                continue;
            }
            match k.get(&key) {
                Ok(Some(v)) => {
                    if let Err(e) = self.hold(&key, &v) {
                        tracing::warn!(error = %e, "could not hold an account secret");
                    }
                }
                Ok(None) => {}
                Err(e) => tracing::warn!(error = %e, "reading an account secret failed"),
            }
        }
    }

    /// The path a launch reads the secret from: the 0600 `file` when it exists, else the
    /// held keyring copy (`/proc/self/fd/<n>`), else `None`.
    pub fn reference(&self, id: AccountId, name: &str, file: &Path) -> Option<PathBuf> {
        if file.exists() {
            return Some(file.to_path_buf());
        }
        use std::os::fd::AsRawFd;
        self.held()
            .get(&item_key(id, name))
            .map(|fd| PathBuf::from(format!("/proc/self/fd/{}", fd.as_raw_fd())))
    }

    /// Removes the secret from wherever it is. Blocking.
    pub fn remove(&self, id: AccountId, name: &str, file: &Path) {
        let _ = std::fs::remove_file(file);
        let key = item_key(id, name);
        self.held().remove(&key);
        if let Some(k) = &self.keyring
            && let Err(e) = k.delete(&key)
        {
            tracing::warn!(error = %e, "removing an account secret from the keyring failed");
        }
    }

    /// Keeps `secret` in a sealed, close-on-exec memfd (Linux).
    #[allow(unsafe_code)] // memfd_create, fcntl
    fn hold(&self, key: &str, secret: &str) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        {
            use std::io::Write;
            use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
            let name = c"tandem-account-secret";
            // SAFETY: a valid C string and flags; returns a fresh descriptor or -1.
            let fd = unsafe {
                libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING)
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: fd is a fresh descriptor we own.
            let owned = unsafe { OwnedFd::from_raw_fd(fd) };
            let mut f = std::fs::File::from(owned.try_clone()?);
            f.write_all(secret.as_bytes())?;
            let seals =
                libc::F_SEAL_SEAL | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_WRITE;
            // SAFETY: fcntl on our own descriptor with integer arguments.
            if unsafe { libc::fcntl(owned.as_raw_fd(), libc::F_ADD_SEALS, seals) } != 0 {
                return Err(io::Error::last_os_error());
            }
            self.held().insert(key.to_owned(), owned);
            Ok(())
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (key, secret);
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "keyring-held account secrets are Linux-only",
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake `secret-tool` that keeps items as files in `dir/items` (argv shape as the real
    /// one: `store --label=… service tandem key K` with the value on stdin, `lookup …`,
    /// `clear …`).
    #[cfg(target_os = "linux")]
    fn fake_secret_tool(dir: &Path) -> PathBuf {
        let bin = dir.join("secret-tool");
        let items = dir.join("items");
        std::fs::create_dir_all(&items).unwrap();
        std::fs::write(
            &bin,
            format!(
                "#!/bin/sh\nset -e\nI={items}\ncmd=$1; shift\n\
                 [ \"$cmd\" = store ] && shift\n\
                 k=$(echo \"$4\" | tr / _)\n\
                 case $cmd in\n\
                 store) cat > \"$I/$k\" ;;\n\
                 lookup) [ -f \"$I/$k\" ] && cat \"$I/$k\" || exit 1 ;;\n\
                 clear) rm -f \"$I/$k\" ;;\n\
                 esac\n",
                items = items.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        bin
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn keyring_secrets_leave_no_file_and_reach_launches_through_a_held_memfd() {
        let dir = tempfile::tempdir().unwrap();
        let bin = fake_secret_tool(dir.path());
        let env = vec![("PATH".into(), "/usr/bin:/bin".into())];
        let v = Vault::open(&Backend::SecretTool(bin), dir.path(), &env);
        assert!(v.uses_keyring());
        assert_eq!(v.label(), "Secret Service");
        let id = AccountId::new();
        let file = dir
            .path()
            .join("secrets")
            .join(format!("{id}.claude-oauth-token"));
        // A file from before the keyring: moved in on the next store.
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "old").unwrap();
        v.store(id, "claude-oauth-token", &file, "sk-ant-oat-new")
            .unwrap();
        assert!(!file.exists(), "the plaintext file is gone");
        let r = v.reference(id, "claude-oauth-token", &file).unwrap();
        assert!(r.starts_with("/proc/self/fd/"), "{}", r.display());
        assert_eq!(std::fs::read_to_string(&r).unwrap(), "sk-ant-oat-new");
        // A restarted daemon loads it again from the keyring.
        let v2 = Vault::open(
            &Backend::SecretTool(dir.path().join("secret-tool")),
            dir.path(),
            &env,
        );
        assert!(v2.reference(id, "claude-oauth-token", &file).is_none());
        v2.load(&[(id, "claude-oauth-token")]);
        let r2 = v2.reference(id, "claude-oauth-token", &file).unwrap();
        assert_eq!(std::fs::read_to_string(&r2).unwrap(), "sk-ant-oat-new");
        // The held copy is sealed: nobody rewrites it.
        assert!(
            std::fs::OpenOptions::new()
                .write(true)
                .open(&r2)
                .and_then(|mut f| {
                    use std::io::Write;
                    f.write_all(b"x")
                })
                .is_err()
        );
        v2.remove(id, "claude-oauth-token", &file);
        assert!(v2.reference(id, "claude-oauth-token", &file).is_none());
        v2.load(&[(id, "claude-oauth-token")]);
        assert!(v2.reference(id, "claude-oauth-token", &file).is_none());
    }

    #[test]
    fn without_a_keyring_secrets_are_0600_files() {
        let dir = tempfile::tempdir().unwrap();
        let v = Vault::open(&Backend::File, dir.path(), &[]);
        assert!(!v.uses_keyring());
        let id = AccountId::new();
        let file = dir
            .path()
            .join("secrets")
            .join(format!("{id}.anthropic-api-key"));
        v.store(id, "anthropic-api-key", &file, "sk-ant-api")
            .unwrap();
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            v.reference(id, "anthropic-api-key", &file),
            Some(file.clone())
        );
        v.remove(id, "anthropic-api-key", &file);
        assert!(!file.exists());
    }
}
