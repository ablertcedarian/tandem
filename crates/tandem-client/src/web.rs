//! The phone web app on a remote daemon (`network.web.*`, crates/tandemd/src/direct/web.rs):
//! the desktop app carries the browser build of apps/ui as one tar
//! (`resources/web/tandem-web.tar`, made by apps/desktop/scripts/build-web.sh) and installs it
//! into `<tandem_home>/web` the way it installs the daemon: only when the version there
//! differs, and never leaving a half-written directory behind.
//!
//! The version is a content hash of the bundle (`tandem-web.version`, written by the build
//! script; the tar's own SHA-256 when it is missing). The remote one sits in
//! `<tandem_home>/web/.tandem-web-version` (hidden, so the daemon never serves it) and comes
//! back in the bootstrap probe ([`crate::bootstrap::Probe::web`]): deciding costs no extra round
//! trip. An upload goes to a temporary directory under the tandem home, is checked against the
//! tar's SHA-256, unpacked, and then renamed over `web` (the old one is renamed away first and
//! removed afterwards).

use std::path::{Path, PathBuf};

use crate::sh_quote;
use crate::ssh::{Master, SshError};

pub const INSTALL_SCRIPT: &str = include_str!("install_web.sh");
/// Bundle file names under the resource directory.
pub const TAR_NAME: &str = "tandem-web.tar";
pub const VERSION_NAME: &str = "tandem-web.version";

/// The web app bundled with this desktop app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebBundle {
    pub tar: PathBuf,
    pub version: String,
}

impl WebBundle {
    /// `dir/tandem-web.tar` and its version, or `None` when this build carries no web app.
    pub fn from_dir(dir: &Path) -> Option<Self> {
        let tar = dir.join(TAR_NAME);
        if !tar.is_file() {
            return None;
        }
        let version = std::fs::read_to_string(dir.join(VERSION_NAME))
            .ok()
            .map(|v| clean_version(&v))
            .filter(|v| !v.is_empty())
            .or_else(|| {
                let bytes = std::fs::read(&tar).ok()?;
                Some(crate::hex(&<sha2::Sha256 as sha2::Digest>::digest(&bytes)))
            })?;
        Some(Self { tar, version })
    }
}

/// What the probe script keeps of a version file: one line of `[A-Za-z0-9.+-]`, at most 128.
pub fn clean_version(s: &str) -> String {
    s.lines()
        .next()
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | '-'))
        .take(128)
        .collect()
}

/// Whether the remote's web app (its probed version; empty when none) must be replaced.
pub fn needs_install(remote: &str, bundled: &WebBundle) -> bool {
    remote.is_empty() || remote != clean_version(&bundled.version)
}

/// The remote command that installs a tar arriving on stdin into `<tandem_home>/web`.
pub fn install_command(
    tandem_home: &str,
    version: &str,
    tar_sha256: &str,
    gzipped: bool,
) -> String {
    format!(
        "sh -c {} tandem-web {} {} {} {}",
        sh_quote(INSTALL_SCRIPT),
        sh_quote(tandem_home),
        sh_quote(&clean_version(version)),
        sh_quote(tar_sha256),
        if gzipped { "1" } else { "0" },
    )
}

/// What [`sync`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebSync {
    /// The remote already has this version.
    UpToDate { version: String },
    /// Uploaded and swapped in.
    Installed {
        version: String,
        previous: String,
        bytes: u64,
        ms: u64,
    },
}

/// Installs `bundle` into `<tandem_home>/web` over `master` unless `remote` (the probed
/// version) already matches. `remote_gzip`: the probe found `gzip` there.
pub async fn sync(
    master: &Master,
    tandem_home: &str,
    remote: &str,
    remote_gzip: bool,
    bundle: &WebBundle,
) -> Result<WebSync, SshError> {
    let version = clean_version(&bundle.version);
    if !needs_install(remote, bundle) {
        return Ok(WebSync::UpToDate { version });
    }
    let t = std::time::Instant::now();
    let tar = std::fs::read(&bundle.tar)
        .map_err(|e| SshError::Remote(format!("{}: {e}", bundle.tar.display())))?;
    let sha = crate::hex(&<sha2::Sha256 as sha2::Digest>::digest(&tar));
    let (payload, gzipped) = crate::bootstrap::gzip_payload(&tar, remote_gzip);
    let out = master
        .run(
            &install_command(tandem_home, &version, &sha, gzipped),
            &payload,
        )
        .await?;
    if !String::from_utf8_lossy(&out)
        .trim_end()
        .ends_with("installed")
    {
        return Err(SshError::Remote(
            "Installing the phone web app on the remote machine did not finish.".into(),
        ));
    }
    Ok(WebSync::Installed {
        version,
        previous: remote.to_string(),
        bytes: payload.len() as u64,
        ms: t.elapsed().as_millis() as u64,
    })
}

/// Installs `bundle` into `<tandem_home>/web` on this machine (the Mac's own daemon) unless that
/// version is already there: the same script as over ssh, run here.
pub async fn sync_local(tandem_home: &Path, bundle: &WebBundle) -> Result<WebSync, String> {
    use tokio::io::AsyncWriteExt;
    let version = clean_version(&bundle.version);
    let previous = std::fs::read_to_string(tandem_home.join("web/.tandem-web-version"))
        .map(|v| clean_version(&v))
        .unwrap_or_default();
    if !needs_install(&previous, bundle) {
        return Ok(WebSync::UpToDate { version });
    }
    let t = std::time::Instant::now();
    let tar = std::fs::read(&bundle.tar).map_err(|e| format!("{}: {e}", bundle.tar.display()))?;
    let sha = crate::hex(&<sha2::Sha256 as sha2::Digest>::digest(&tar));
    let cmd = install_command(&tandem_home.to_string_lossy(), &version, &sha, false);
    let mut child = tokio::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(cmd)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut stdin = child.stdin.take().ok_or("no stdin")?;
    let write = async {
        let r = stdin.write_all(&tar).await;
        drop(stdin);
        r
    };
    // A script that fails early closes its stdin: its own message says more than the pipe error.
    let (_, out) = tokio::join!(write, child.wait_with_output());
    let out = out.map_err(|e| e.to_string())?;
    if !out.status.success()
        || !String::from_utf8_lossy(&out.stdout)
            .trim_end()
            .ends_with("installed")
    {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(WebSync::Installed {
        version,
        previous,
        bytes: tar.len() as u64,
        ms: t.elapsed().as_millis() as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;

    fn tar_of(files: &[(&str, &[u8])]) -> Vec<u8> {
        let src = tempfile::tempdir().unwrap();
        for (name, body) in files {
            let p = src.path().join(name);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        }
        let out = tempfile::NamedTempFile::new().unwrap().into_temp_path();
        let st = std::process::Command::new("tar")
            .env("COPYFILE_DISABLE", "1")
            .arg("-cf")
            .arg(&out)
            .arg("-C")
            .arg(src.path())
            .arg(".")
            .status()
            .unwrap();
        assert!(st.success());
        std::fs::read(&out).unwrap()
    }

    /// The install script, run locally through `sh -c` exactly as the remote would.
    fn install_locally(
        home: &Path,
        version: &str,
        sha: &str,
        body: &[u8],
        z: bool,
    ) -> (bool, String) {
        use std::io::Write;
        let cmd = install_command(home.to_str().unwrap(), version, sha, z);
        let mut c = std::process::Command::new("sh")
            .arg("-c")
            .arg(&cmd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(body).unwrap();
        let out = c.wait_with_output().unwrap();
        (
            out.status.success()
                && String::from_utf8_lossy(&out.stdout)
                    .trim_end()
                    .ends_with("installed"),
            String::from_utf8_lossy(&out.stderr).to_string(),
        )
    }

    fn sha(b: &[u8]) -> String {
        crate::hex(&<sha2::Sha256 as sha2::Digest>::digest(b))
    }

    #[test]
    fn decides_by_version() {
        let b = WebBundle {
            tar: PathBuf::from("/x"),
            version: "abc123\n".into(),
        };
        assert!(needs_install("", &b), "nothing installed");
        assert!(needs_install("abc124", &b));
        assert!(!needs_install("abc123", &b));
        assert_eq!(clean_version("v1.0+g\"$(rm)\nx"), "v1.0+grm");
    }

    #[test]
    fn bundle_version_from_file_or_tar_hash() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(WebBundle::from_dir(dir.path()), None);
        std::fs::write(dir.path().join(TAR_NAME), b"tarbytes").unwrap();
        let b = WebBundle::from_dir(dir.path()).unwrap();
        assert_eq!(b.version, sha(b"tarbytes"));
        std::fs::write(dir.path().join(VERSION_NAME), "deadbeef\n").unwrap();
        assert_eq!(WebBundle::from_dir(dir.path()).unwrap().version, "deadbeef");
    }

    #[tokio::test]
    async fn installs_on_this_machine_once() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home dir");
        std::fs::create_dir_all(&home).unwrap();
        let tar = dir.path().join(TAR_NAME);
        std::fs::write(&tar, tar_of(&[("index.html", b"<html>")])).unwrap();
        let b = WebBundle {
            tar,
            version: "v1".into(),
        };
        let first = sync_local(&home, &b).await.unwrap();
        assert!(matches!(first, WebSync::Installed { .. }), "{first:?}");
        assert_eq!(
            std::fs::read(home.join("web/index.html")).unwrap(),
            b"<html>"
        );
        let again = sync_local(&home, &b).await.unwrap();
        assert!(matches!(again, WebSync::UpToDate { .. }), "{again:?}");
    }

    #[test]
    fn command_quotes_everything() {
        let c = install_command("/home/o'neil/.tandem", "v1", &"a".repeat(64), true);
        assert!(c.starts_with("sh -c '"), "{c}");
        assert!(
            c.ends_with(&format!(
                " tandem-web '/home/o'\\''neil/.tandem' 'v1' '{}' 1",
                "a".repeat(64)
            )),
            "{c}"
        );
        // Survives fish's single-quote rules too: no backslashes.
        assert!(!INSTALL_SCRIPT.contains('\\'));
    }

    #[test]
    fn install_swaps_whole_directories() {
        let dir = tempfile::tempdir().unwrap();
        let th = dir.path().join("t h");
        let v1 = tar_of(&[
            ("index.html", b"one"),
            ("assets/a.js", b"a1"),
            ("old.js", b"gone"),
        ]);
        let (ok, err) = install_locally(&th, "v1", &sha(&v1), &v1, false);
        assert!(ok, "{err}");
        assert_eq!(std::fs::read(th.join("web/index.html")).unwrap(), b"one");
        assert_eq!(
            std::fs::read_to_string(th.join("web/.tandem-web-version")).unwrap(),
            "v1\n"
        );

        // Tampered in transit: refused, the installed one stays as it was.
        let v2 = tar_of(&[("index.html", b"two"), ("assets/a.js", b"a2")]);
        let (ok, err) = install_locally(&th, "v2", &sha(&v1), &v2, false);
        assert!(!ok);
        assert!(err.contains("sha256 mismatch"), "{err}");
        assert_eq!(std::fs::read(th.join("web/index.html")).unwrap(), b"one");

        // A bundle without index.html is not swapped in.
        let bad = tar_of(&[("nope.txt", b"x")]);
        let (ok, err) = install_locally(&th, "v3", &sha(&bad), &bad, false);
        assert!(!ok);
        assert!(err.contains("index.html"), "{err}");
        assert!(th.join("web/old.js").exists());

        // Compressed: unpacked, checked, swapped whole (files only in the old one are gone).
        let (payload, z) = crate::bootstrap::gzip_payload(&v2, true);
        assert!(z);
        let (ok, err) = install_locally(&th, "v2", &sha(&v2), &payload, true);
        assert!(ok, "{err}");
        assert_eq!(std::fs::read(th.join("web/index.html")).unwrap(), b"two");
        assert_eq!(std::fs::read(th.join("web/assets/a.js")).unwrap(), b"a2");
        assert!(!th.join("web/old.js").exists());
        assert_eq!(
            std::fs::read_to_string(th.join("web/.tandem-web-version")).unwrap(),
            "v2\n"
        );

        // No staging leftovers beside it.
        let names: Vec<String> = std::fs::read_dir(&th)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, ["web"]);
    }

    #[test]
    fn probe_then_decide_round_trip() {
        // What the install writes is what the probe reads back, and then nothing is needed.
        let dir = tempfile::tempdir().unwrap();
        let th = dir.path().join("th");
        let tar = tar_of(&[("index.html", b"x")]);
        let tar_dir = dir.path().join("res");
        std::fs::create_dir_all(&tar_dir).unwrap();
        std::fs::write(tar_dir.join(TAR_NAME), &tar).unwrap();
        std::fs::write(tar_dir.join(VERSION_NAME), "0123abcd\n").unwrap();
        let bundle = WebBundle::from_dir(&tar_dir).unwrap();
        let (ok, err) = install_locally(&th, &bundle.version, &sha(&tar), &tar, false);
        assert!(ok, "{err}");
        let script = crate::bootstrap::probe_script(Some(th.to_str().unwrap()), None);
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(&script)
            .output()
            .unwrap();
        let p = crate::bootstrap::parse_probe(&out.stdout).unwrap();
        assert_eq!(p.web, "0123abcd");
        assert!(!needs_install(&p.web, &bundle));
    }
}
