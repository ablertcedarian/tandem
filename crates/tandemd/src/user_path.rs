//! The `PATH` harness CLIs are found on and run with.
//!
//! The daemon inherits whatever environment started it, which is rarely the user's: `ssh host
//! tandemd attach` runs a non-login, non-interactive shell (no `~/.profile`, so no
//! `~/.local/bin`), and a macOS LaunchAgent gets launchd's `/usr/bin:/bin:/usr/sbin:/sbin`.
//! `claude` and `codex` usually live in `~/.local/bin`, an npm prefix or Homebrew, so both
//! "could not start claude: No such file or directory" although the user's terminal finds them.
//!
//! [`init`] asks the user's login shell for its `PATH` once (`serve` and `doctor` call it), and
//! [`effective`] merges: login-shell entries, then the inherited ones, then the usual install
//! directories that exist. Without [`init`] (tests, other library users) no shell is spawned.

use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

static LOGIN: OnceLock<Option<OsString>> = OnceLock::new();

/// How long a login shell may take to print its environment (nvm and friends are slow).
const LOGIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Install locations for the harness CLIs and their runtimes, relative to `$HOME` or absolute.
const HOME_DIRS: &[&str] = &[
    ".local/bin",
    ".claude/local",
    ".npm-global/bin",
    ".bun/bin",
    ".volta/bin",
    ".cargo/bin",
];
const SYSTEM_DIRS: &[&str] = &["/opt/homebrew/bin", "/usr/local/bin"];

/// Reads the login shell's `PATH` once; later calls return at once. Blocking (up to
/// [`LOGIN_TIMEOUT`]): call it from a blocking context. `TANDEM_LOGIN_PATH=0` skips the shell.
pub fn init() {
    LOGIN.get_or_init(|| {
        if std::env::var_os("TANDEM_LOGIN_PATH").is_some_and(|v| v == "0") {
            return None;
        }
        let shell = login_shell(std::env::var_os("SHELL").map(PathBuf::from));
        let path = login_shell_path(&shell, LOGIN_TIMEOUT);
        match &path {
            Some(p) => tracing::debug!(shell = %shell.display(), path = ?p, "login shell PATH"),
            None => {
                tracing::warn!(shell = %shell.display(), "could not read the login shell's PATH")
            }
        }
        path
    });
}

/// The `PATH` to look harness binaries up on and to give them.
pub fn effective() -> OsString {
    merge(
        LOGIN.get().cloned().flatten(),
        std::env::var_os("PATH"),
        std::env::var_os("HOME").map(PathBuf::from).as_deref(),
        |p| p.is_dir(),
    )
}

/// The daemon's environment as agents and their terminals should inherit it: `PATH` is
/// [`effective`] once [`init`] read the login shell, so a command an agent runs finds what the
/// user's terminal finds (`uv`, `cargo` in `~/.local/bin`, `~/.cargo/bin`), not just the
/// system directories of the `ssh` or launchd environment that started the daemon. Before
/// [`init`] (tests, other library users) it is the environment as is.
pub fn agent_inherited() -> Vec<(OsString, OsString)> {
    let mut vars: Vec<_> = std::env::vars_os().collect();
    if LOGIN.get().is_some() {
        vars.retain(|(k, _)| k != "PATH");
        vars.push(("PATH".into(), effective()));
    }
    vars
}

/// `bin` as an absolute path when it is a bare name found on `path`; otherwise unchanged.
pub fn resolve(bin: PathBuf, path: &OsString) -> PathBuf {
    if bin.components().count() != 1 {
        return bin;
    }
    std::env::split_paths(path)
        .map(|d| d.join(&bin))
        .find(|p| is_executable(p))
        .unwrap_or(bin)
}

fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// `$SHELL`, else the platform's default login shell (launchd sets no `SHELL`).
fn login_shell(shell: Option<PathBuf>) -> PathBuf {
    shell.filter(|s| s.is_absolute()).unwrap_or_else(|| {
        PathBuf::from(if cfg!(target_os = "macos") {
            "/bin/zsh"
        } else {
            "/bin/sh"
        })
    })
}

/// Runs `shell -l -c 'exec /usr/bin/env'` and takes `PATH` from its environment listing, which
/// works for any shell (fish keeps `$PATH` as a list but exports it colon-joined) and ignores
/// whatever profile scripts print. `None` on failure or timeout.
fn login_shell_path(shell: &Path, timeout: Duration) -> Option<OsString> {
    let mut child = Command::new(shell)
        .args(["-l", "-c", "exec /usr/bin/env"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = stdout.read_to_end(&mut out);
        out
    });
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    parse_env_path(&reader.join().ok()?)
}

/// The value of the last `PATH=` line of an `env` listing.
fn parse_env_path(listing: &[u8]) -> Option<OsString> {
    use std::os::unix::ffi::OsStrExt;
    listing
        .split(|b| *b == b'\n')
        .filter_map(|line| line.strip_prefix(b"PATH="))
        .next_back()
        .filter(|v| !v.is_empty())
        .map(|v| std::ffi::OsStr::from_bytes(v).to_os_string())
}

/// Login entries, then inherited ones, then the existing install directories; first wins.
fn merge(
    login: Option<OsString>,
    inherited: Option<OsString>,
    home: Option<&Path>,
    exists: impl Fn(&Path) -> bool,
) -> OsString {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut push = |p: PathBuf| {
        if p.is_absolute() && !out.contains(&p) {
            out.push(p);
        }
    };
    for var in [login, inherited].into_iter().flatten() {
        std::env::split_paths(&var).for_each(&mut push);
    }
    let home_dirs = home
        .into_iter()
        .flat_map(|h| HOME_DIRS.iter().map(move |d| h.join(d)));
    for dir in home_dirs.chain(SYSTEM_DIRS.iter().map(PathBuf::from)) {
        if exists(&dir) {
            push(dir);
        }
    }
    std::env::join_paths(out).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(p: &OsString) -> Vec<String> {
        std::env::split_paths(p)
            .map(|p| p.display().to_string())
            .collect()
    }

    #[test]
    fn login_entries_come_first_then_inherited_then_existing_install_dirs() {
        let got = merge(
            Some("/home/u/.local/bin:/usr/bin".into()),
            Some("/usr/bin:/bin:relative".into()),
            Some(Path::new("/home/u")),
            |p| p == Path::new("/home/u/.bun/bin") || p == Path::new("/usr/local/bin"),
        );
        assert_eq!(
            split(&got),
            [
                "/home/u/.local/bin",
                "/usr/bin",
                "/bin",
                "/home/u/.bun/bin",
                "/usr/local/bin"
            ]
        );
    }

    #[test]
    fn without_a_login_shell_the_install_dirs_still_cover_an_ssh_path() {
        let got = merge(
            None,
            Some("/usr/local/bin:/usr/bin:/bin".into()),
            Some(Path::new("/home/user")),
            |p| p == Path::new("/home/user/.local/bin"),
        );
        assert_eq!(
            split(&got),
            ["/usr/local/bin", "/usr/bin", "/bin", "/home/user/.local/bin"]
        );
    }

    #[test]
    fn env_listing_ignores_profile_noise_and_takes_the_last_path() {
        let listing =
            b"Welcome to box!\nPATH=/early\nHOME=/home/u\nPATH=/home/u/.local/bin:/usr/bin\n";
        assert_eq!(
            parse_env_path(listing),
            Some("/home/u/.local/bin:/usr/bin".into())
        );
        assert_eq!(parse_env_path(b"no path here\n"), None);
    }

    #[test]
    fn reads_path_from_a_login_shell() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let shell = dir.path().join("fake-sh");
        // A "shell" whose profile prints noise before the environment, like a chatty ~/.profile.
        std::fs::write(
            &shell,
            "#!/bin/sh\necho 'motd: hi'\necho PATH=/opt/tools/bin:/usr/bin\n",
        )
        .unwrap();
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            login_shell_path(&shell, Duration::from_secs(5)),
            Some("/opt/tools/bin:/usr/bin".into())
        );
    }

    #[test]
    fn a_hanging_login_shell_times_out() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let shell = dir.path().join("slow-sh");
        std::fs::write(&shell, "#!/bin/sh\nsleep 30\n").unwrap();
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
        let t = Instant::now();
        assert_eq!(login_shell_path(&shell, Duration::from_millis(200)), None);
        assert!(t.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn resolves_bare_names_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("claude");
        std::fs::write(&bin, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path: OsString = format!("/nonexistent:{}", dir.path().display()).into();
        assert_eq!(resolve("claude".into(), &path), bin);
        assert_eq!(resolve("codex".into(), &path), PathBuf::from("codex"));
        assert_eq!(
            resolve("/usr/bin/claude".into(), &path),
            PathBuf::from("/usr/bin/claude")
        );
    }

    #[test]
    fn launchd_gets_a_default_login_shell() {
        assert!(login_shell(None).is_absolute());
        assert_eq!(login_shell(Some("zsh".into())), login_shell(None));
        assert_eq!(
            login_shell(Some("/usr/bin/fish".into())),
            PathBuf::from("/usr/bin/fish")
        );
    }
}
