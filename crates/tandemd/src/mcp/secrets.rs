//! The gateway's secret store (SPEC §7, §10.6): OAuth tokens, dynamic client registrations and
//! literal secrets moved out of imported configs.
//!
//! - **Secret Service** (Linux, when a session bus exists and `secret-tool` is installed):
//!   items under `service=tandem key=<key>`. Values go through stdin, never argv.
//! - **File**: one 0600 JSON file in a 0700 directory, named and labeled as plaintext at rest.
//!
//! Calls are blocking (a file read or a short `secret-tool` run); async callers go through
//! [`SecretStore::get_async`] and friends, which use the blocking pool.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};

/// Which backend to use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Backend {
    /// Secret Service when available, else the plaintext file.
    Auto,
    File,
    /// `secret-tool` at this path (tests point it at a fake).
    SecretTool(PathBuf),
}

/// The file backend's file name says what it is.
pub const PLAINTEXT_FILE: &str = "secrets.plaintext.json";

#[derive(Debug, Clone)]
enum Imp {
    File {
        path: PathBuf,
    },
    SecretTool {
        bin: PathBuf,
        env: Vec<(String, String)>,
    },
}

/// Thread-safe handle to the chosen backend.
#[derive(Debug, Clone)]
pub struct SecretStore {
    imp: Imp,
    /// Serializes read-modify-write of the plaintext file.
    file_lock: Arc<Mutex<()>>,
}

/// Whether a session bus is reachable: `DBUS_SESSION_BUS_ADDRESS`, or the systemd user bus
/// socket under `XDG_RUNTIME_DIR`.
fn session_bus(env: &[(String, String)]) -> bool {
    let get = |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    if get("DBUS_SESSION_BUS_ADDRESS").is_some_and(|v| !v.is_empty()) {
        return true;
    }
    get("XDG_RUNTIME_DIR").is_some_and(|d| Path::new(d).join("bus").exists())
}

fn find_on_path(bin: &str, env: &[(String, String)]) -> Option<PathBuf> {
    let path = env
        .iter()
        .find(|(n, _)| n == "PATH")
        .map(|(_, v)| v.as_str())?;
    std::env::split_paths(path)
        .map(|d| d.join(bin))
        .find(|p| p.is_file())
}

/// A store/lookup/clear round trip against a Secret Service candidate, bounded in time: a
/// bus with `secret-tool` on PATH does not mean a provider (`org.freedesktop.secrets`) runs
/// or is unlocked, and a locked keyring can block on an unlock prompt.
fn probe(imp: &Imp) -> bool {
    let store = SecretStore {
        imp: imp.clone(),
        file_lock: Arc::default(),
    };
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        const KEY: &str = "tandem-probe";
        let value = format!("probe-{}", std::process::id());
        let ok = store.set(KEY, &value).is_ok()
            && store.get(KEY).ok().flatten().as_deref() == Some(value.as_str());
        let _ = store.delete(KEY);
        let _ = tx.send(ok);
    });
    rx.recv_timeout(std::time::Duration::from_secs(5))
        .unwrap_or(false)
}

impl SecretStore {
    /// Picks the backend. `env` is the daemon's allowlisted environment (for the bus address
    /// and `PATH`).
    pub fn open(backend: &Backend, state_dir: &Path, env: &[(String, String)]) -> Self {
        let file = Imp::File {
            path: state_dir.join(PLAINTEXT_FILE),
        };
        let keep: Vec<(String, String)> = env
            .iter()
            .filter(|(k, _)| {
                matches!(
                    k.as_str(),
                    "PATH" | "HOME" | "DBUS_SESSION_BUS_ADDRESS" | "XDG_RUNTIME_DIR" | "LANG"
                )
            })
            .cloned()
            .collect();
        let imp = match backend {
            Backend::File => file,
            Backend::SecretTool(bin) => Imp::SecretTool {
                bin: bin.clone(),
                env: keep,
            },
            Backend::Auto => {
                match (cfg!(target_os = "linux") && session_bus(env))
                    .then(|| find_on_path("secret-tool", env))
                    .flatten()
                {
                    Some(bin) => {
                        let candidate = Imp::SecretTool { bin, env: keep };
                        if probe(&candidate) {
                            candidate
                        } else {
                            tracing::warn!(
                                "secret-tool is installed but no Secret Service answered \
                                 (no keyring daemon, or it is locked); using the plaintext file"
                            );
                            file
                        }
                    }
                    None => file,
                }
            }
        };
        Self {
            imp,
            file_lock: Arc::default(),
        }
    }

    /// What the UI and `doctor` show.
    pub fn label(&self) -> &'static str {
        match self.imp {
            Imp::File { .. } => "plaintext file (0600)",
            Imp::SecretTool { .. } => "Secret Service",
        }
    }

    pub fn plaintext_at_rest(&self) -> bool {
        matches!(self.imp, Imp::File { .. })
    }

    pub fn get(&self, key: &str) -> io::Result<Option<String>> {
        match &self.imp {
            Imp::File { path } => {
                let _g = self
                    .file_lock
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                Ok(read_file(path)?.remove(key))
            }
            Imp::SecretTool { bin, env } => {
                let out = secret_tool(bin, env)
                    .args(["lookup", "service", "tandem", "key", key])
                    .stdin(Stdio::null())
                    .output()?;
                // `lookup` exits 1 with no output when nothing matches.
                if !out.status.success() {
                    return if out.stdout.is_empty() {
                        Ok(None)
                    } else {
                        Err(io::Error::other("secret-tool lookup failed"))
                    };
                }
                let mut v = String::from_utf8(out.stdout)
                    .map_err(|_| io::Error::other("secret is not UTF-8"))?;
                if v.ends_with('\n') {
                    v.pop();
                }
                Ok(Some(v))
            }
        }
    }

    pub fn set(&self, key: &str, value: &str) -> io::Result<()> {
        match &self.imp {
            Imp::File { path } => {
                let _g = self
                    .file_lock
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let mut all = read_file(path)?;
                all.insert(key.to_owned(), value.to_owned());
                write_file(path, &all)
            }
            Imp::SecretTool { bin, env } => {
                let mut child = secret_tool(bin, env)
                    .args([
                        "store",
                        &format!("--label=tandem: {key}"),
                        "service",
                        "tandem",
                        "key",
                        key,
                    ])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()?;
                if let Some(mut stdin) = child.stdin.take() {
                    stdin.write_all(value.as_bytes())?;
                }
                if child.wait()?.success() {
                    Ok(())
                } else {
                    Err(io::Error::other("secret-tool store failed"))
                }
            }
        }
    }

    pub fn delete(&self, key: &str) -> io::Result<()> {
        match &self.imp {
            Imp::File { path } => {
                let _g = self
                    .file_lock
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let mut all = read_file(path)?;
                if all.remove(key).is_some() {
                    write_file(path, &all)?;
                }
                Ok(())
            }
            Imp::SecretTool { bin, env } => {
                // `clear` succeeds whether or not anything matched.
                let status = secret_tool(bin, env)
                    .args(["clear", "service", "tandem", "key", key])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()?;
                if status.success() {
                    Ok(())
                } else {
                    Err(io::Error::other("secret-tool clear failed"))
                }
            }
        }
    }

    /// The stored keys, sorted. Values are dropped as soon as they are read.
    pub fn keys(&self) -> io::Result<Vec<String>> {
        match &self.imp {
            Imp::File { path } => {
                let _g = self
                    .file_lock
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                Ok(read_file(path)?.into_keys().collect())
            }
            Imp::SecretTool { bin, env } => {
                // Exits 1 when nothing matches. Attributes go to stdout or stderr depending on
                // the libsecret version; secrets go to stdout on a `secret = ` line.
                let out = secret_tool(bin, env)
                    .args(["search", "--all", "service", "tandem"])
                    .stdin(Stdio::null())
                    .output()?;
                let mut keys: Vec<String> = [&out.stdout, &out.stderr]
                    .into_iter()
                    .flat_map(|b| {
                        String::from_utf8_lossy(b)
                            .lines()
                            .filter_map(|l| l.strip_prefix("attribute.key = ").map(str::to_owned))
                            .collect::<Vec<_>>()
                    })
                    .collect();
                keys.sort();
                keys.dedup();
                Ok(keys)
            }
        }
    }

    pub async fn keys_async(&self) -> io::Result<Vec<String>> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.keys())
            .await
            .map_err(io::Error::other)?
    }

    pub async fn get_async(&self, key: &str) -> io::Result<Option<String>> {
        let (this, key) = (self.clone(), key.to_owned());
        tokio::task::spawn_blocking(move || this.get(&key))
            .await
            .map_err(io::Error::other)?
    }

    pub async fn set_async(&self, key: &str, value: &str) -> io::Result<()> {
        let (this, key, value) = (self.clone(), key.to_owned(), value.to_owned());
        tokio::task::spawn_blocking(move || this.set(&key, &value))
            .await
            .map_err(io::Error::other)?
    }

    pub async fn delete_async(&self, key: &str) -> io::Result<()> {
        let (this, key) = (self.clone(), key.to_owned());
        tokio::task::spawn_blocking(move || this.delete(&key))
            .await
            .map_err(io::Error::other)?
    }
}

fn secret_tool(bin: &Path, env: &[(String, String)]) -> Command {
    let mut cmd = Command::new(bin);
    cmd.env_clear().envs(env.iter().map(|(k, v)| (k, v)));
    cmd
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
struct FileDoc {
    #[serde(default)]
    warning: String,
    #[serde(default)]
    secrets: BTreeMap<String, String>,
}

fn read_file(path: &Path) -> io::Result<BTreeMap<String, String>> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice::<FileDoc>(&bytes)
            .map(|d| d.secrets)
            .map_err(|e| io::Error::other(format!("{}: {e}", path.display()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e),
    }
}

fn write_file(path: &Path, secrets: &BTreeMap<String, String>) -> io::Result<()> {
    let doc = FileDoc {
        warning: "PLAINTEXT AT REST: tandem stores MCP tokens here because no Secret Service \
                  (session bus + secret-tool) was available. Protected only by file mode 0600."
            .into(),
        secrets: secrets.clone(),
    };
    let bytes = serde_json::to_vec_pretty(&doc).map_err(io::Error::other)?;
    super::write_private(path, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn file_backend_round_trips_and_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let s = SecretStore::open(&Backend::File, dir.path(), &[]);
        assert!(s.plaintext_at_rest());
        assert_eq!(s.get("a").unwrap(), None);
        s.set("a", "1").unwrap();
        s.set("b/c", "two\nlines").unwrap();
        assert_eq!(s.get("a").unwrap().as_deref(), Some("1"));
        assert_eq!(s.get("b/c").unwrap().as_deref(), Some("two\nlines"));
        assert_eq!(s.keys().unwrap(), ["a", "b/c"]);
        s.delete("a").unwrap();
        assert_eq!(s.get("a").unwrap(), None);
        let p = dir.path().join(PLAINTEXT_FILE);
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(
            std::fs::read_to_string(&p)
                .unwrap()
                .contains("PLAINTEXT AT REST")
        );
    }

    #[test]
    fn auto_without_a_bus_is_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let s = SecretStore::open(
            &Backend::Auto,
            dir.path(),
            &[("PATH".into(), "/nonexistent".into())],
        );
        assert_eq!(s.label(), "plaintext file (0600)");
    }

    /// A fake `secret-tool` in `dir` that keeps items in a directory.
    fn fake_secret_tool(dir: &Path) -> PathBuf {
        let store_dir = dir.join("items");
        std::fs::create_dir_all(&store_dir).unwrap();
        let fake = dir.join("secret-tool");
        std::fs::write(
            &fake,
            format!(
                r#"#!/bin/sh
d="{}"
case "$1" in
  store) shift; case "$1" in --label=*) shift;; *) exit 9;; esac
         [ "$1 $2 $3" = "service tandem key" ] || exit 8
         cat > "$d/$(echo "$4" | tr / _)";;
  lookup) f="$d/$(echo "$5" | tr / _)"; [ -f "$f" ] || exit 1; cat "$f";;
  search) [ "$2 $3 $4" = "--all service tandem" ] || exit 6
         for f in "$d"/*; do [ -f "$f" ] || exit 1; echo "[/1]"; echo "secret = $(cat "$f")"
           echo "attribute.service = tandem" >&2; echo "attribute.key = $(basename "$f")" >&2; done;;
  clear) rm -f "$d/$(echo "$5" | tr / _)";;
  *) exit 7;;
esac
"#,
                store_dir.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        fake
    }

    #[test]
    fn auto_probes_the_secret_service_before_using_it() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let env = vec![
            (
                "PATH".to_string(),
                format!("{}:/usr/bin:/bin", bin.display()),
            ),
            (
                "DBUS_SESSION_BUS_ADDRESS".to_string(),
                "unix:path=/x".to_string(),
            ),
        ];
        // secret-tool installed, but no provider answers: every call fails.
        let broken = bin.join("secret-tool");
        std::fs::write(
            &broken,
            "#!/bin/sh\necho 'no org.freedesktop.secrets' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&broken, std::fs::Permissions::from_mode(0o755)).unwrap();
        let s = SecretStore::open(&Backend::Auto, dir.path(), &env);
        assert!(s.plaintext_at_rest());
        // A working provider is picked.
        std::fs::remove_file(&broken).unwrap();
        fake_secret_tool(&bin);
        let s = SecretStore::open(&Backend::Auto, dir.path(), &env);
        assert_eq!(s.label(), "Secret Service");
        assert_eq!(s.get("tandem-probe").unwrap(), None, "the probe cleans up");
    }

    /// The Secret Service backend against a fake `secret-tool`: checks the argv shape and that
    /// values travel on stdin.
    #[test]
    fn secret_tool_backend_uses_stdin() {
        let dir = tempfile::tempdir().unwrap();
        let fake = fake_secret_tool(dir.path());
        let s = SecretStore::open(&Backend::SecretTool(fake), dir.path(), &[]);
        assert_eq!(s.label(), "Secret Service");
        assert_eq!(s.get("oauth/x").unwrap(), None);
        s.set("oauth/x", "tok en").unwrap();
        assert_eq!(s.get("oauth/x").unwrap().as_deref(), Some("tok en"));
        // The fake keeps `/` as `_`.
        assert_eq!(s.keys().unwrap(), ["oauth_x"]);
        s.delete("oauth/x").unwrap();
        assert_eq!(s.get("oauth/x").unwrap(), None);
        assert!(s.keys().unwrap().is_empty());
        assert!(!dir.path().join(PLAINTEXT_FILE).exists());
    }
}
