//! Remote bootstrap (SPEC §9): probe the host with a POSIX script over stdin, upload the
//! matching signed static `tandemd` over the ControlMaster when the right version is not
//! installed, then `tandemd attach --stdio` splices this connection to the remote daemon.
//!
//! Trust chain: the app verifies the binary's minisign signature with the pinned key
//! ([`crate::sign`]) and takes version, target and SHA-256 from the signed trusted comment;
//! the install script checks the uploaded bytes against that hash (and runs `minisign -V`
//! when the remote has it) and checks `tandemd --version` before moving it into
//! `~/.tandem/bin/<version>/`. The remote `minisign -V` is a second check only: the binding
//! check is the local signature verification plus the remote SHA-256 comparison.
//!
//! The probe hashes an installed binary once per [`crate::env::SshEnvironment`] (i.e. per app
//! launch and alias): later attaches and reconnects reuse that result and exec
//! `~/.tandem/bin/<version>/tandemd` directly until [`crate::env::SshEnvironment::invalidate`]
//! runs (an attach that dies before the daemon speaks). SPEC §9's download-from-release-bucket
//! fallback is not built: the app always uploads its bundled binary.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde::Deserialize;

use crate::sh_quote;
use crate::sign::{self, Attested};
use crate::ssh::{Master, SshError};

pub const PROBE_SCRIPT: &str = include_str!("bootstrap.sh");
pub const INSTALL_SCRIPT: &str = include_str!("install.sh");

/// The probe's one JSON line.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Probe {
    pub os: String,
    pub arch: String,
    pub libc: String,
    pub home: String,
    pub tandem_home: String,
    pub versions: Vec<String>,
    pub running: bool,
    pub sha256_tool: String,
    /// The wanted version is installed and its hash matches.
    pub have: bool,
    #[serde(default)]
    pub minisign: bool,
    /// `gzip` is there to unpack a compressed upload (older probes: not known, so no).
    #[serde(default)]
    pub gzip: bool,
    /// Version of the phone web app in `<tandem_home>/web` (empty: none, or an older probe).
    #[serde(default)]
    pub web: String,
}

impl Probe {
    /// The release target to run there. Linux always gets the static musl build, whatever
    /// its libc.
    pub fn target(&self) -> Option<&'static str> {
        match (self.os.as_str(), self.arch.as_str()) {
            ("Linux", "x86_64" | "amd64") => Some("x86_64-unknown-linux-musl"),
            ("Linux", "aarch64" | "arm64") => Some("aarch64-unknown-linux-musl"),
            ("Darwin", "arm64" | "aarch64") => Some("aarch64-apple-darwin"),
            ("Darwin", "x86_64") => Some("x86_64-apple-darwin"),
            _ => None,
        }
    }
}

/// The probe script with its inputs prepended.
pub fn probe_script(tandem_home: Option<&str>, want: Option<&Attested>) -> String {
    let mut s = String::new();
    if let Some(h) = tandem_home {
        s.push_str(&format!("TANDEM_HOME_OVERRIDE={}\n", sh_quote(h)));
    }
    if let Some(a) = want {
        s.push_str(&format!(
            "WANT_VERSION={}\nWANT_SHA={}\n",
            sh_quote(&a.version),
            sh_quote(&a.sha256)
        ));
    }
    s.push_str(PROBE_SCRIPT);
    s
}

pub fn parse_probe(stdout: &[u8]) -> Result<Probe, SshError> {
    let text = String::from_utf8_lossy(stdout);
    // Login banners or rc-file noise may precede it; the probe line is the last JSON object.
    let line = text
        .lines()
        .rev()
        .find(|l| l.trim_start().starts_with('{'))
        .ok_or_else(|| SshError::Remote(format!(
            "The remote machine did not answer tandem's setup check (it printed {:?}). A login banner or shell startup file may be getting in the way.",
            text.trim()
        )))?;
    serde_json::from_str(line.trim()).map_err(|e| {
        SshError::Remote(format!(
            "The remote machine's answer to tandem's setup check was unreadable ({e}): {line}"
        ))
    })
}

/// Signed daemon binaries the app carries, by target triple.
#[derive(Debug, Clone, Default)]
pub struct Artifacts {
    files: BTreeMap<String, PathBuf>,
}

impl Artifacts {
    /// `dir/tandemd-<target>` with `dir/tandemd-<target>.minisig` beside it.
    pub fn from_dir(dir: &Path) -> Self {
        let mut files = BTreeMap::new();
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if let Some(target) = name.strip_prefix("tandemd-")
                && !target.ends_with(".minisig")
                && e.path().with_file_name(format!("{name}.minisig")).exists()
            {
                files.insert(target.to_string(), e.path());
            }
        }
        Self { files }
    }

    pub fn insert(&mut self, target: &str, path: PathBuf) {
        self.files.insert(target.to_string(), path);
    }

    pub fn targets(&self) -> impl Iterator<Item = &str> {
        self.files.keys().map(String::as_str)
    }

    /// Reads and verifies the binary for `target` with `public_key`.
    pub fn load(&self, target: &str, public_key: &str) -> Result<VerifiedBinary, SshError> {
        let path = self
            .files
            .get(target)
            .ok_or_else(|| SshError::Remote(format!(
                "This app does not include a tandem daemon for {target} machines. Use a build that ships one."
            )))?;
        let bytes = std::fs::read(path)
            .map_err(|e| SshError::Remote(format!("{}: {e}", path.display())))?;
        let sig_path = PathBuf::from(format!("{}.minisig", path.display()));
        let sig = std::fs::read_to_string(&sig_path)
            .map_err(|e| SshError::Remote(format!("{}: {e}", sig_path.display())))?;
        let attested = sign::verify(public_key, &bytes, &sig)
            .map_err(|e| SshError::Remote(format!("{}: {e}", path.display())))?;
        if attested.target != target {
            return Err(SshError::Remote(format!(
                "{} is signed for {}, not {target}",
                path.display(),
                attested.target
            )));
        }
        Ok(VerifiedBinary {
            bytes,
            signature: sig,
            attested,
        })
    }
}

/// A binary whose signature verified.
#[derive(Debug, Clone)]
pub struct VerifiedBinary {
    pub bytes: Vec<u8>,
    pub signature: String,
    pub attested: Attested,
}

/// The remote command that installs a binary arriving on stdin.
pub fn install_command(
    tandem_home: &str,
    bin: &VerifiedBinary,
    public_key: &str,
    gzipped: bool,
) -> String {
    format!(
        "sh -c {} tandem-install {} {} {} {} {} {}",
        sh_quote(INSTALL_SCRIPT),
        sh_quote(tandem_home),
        sh_quote(&bin.attested.version),
        sh_quote(&bin.attested.sha256),
        sh_quote(public_key.trim()),
        sh_quote(&bin.signature),
        if gzipped { "1" } else { "0" },
    )
}

/// The daemon as sent: gzip when the remote can unpack it. The binary is about 24 MB and
/// compresses to under half; over a slow or lossy uplink that is minutes saved, and a stall
/// budget that a crawling (not stopped) transfer never trips.
pub fn upload_payload(bin: &VerifiedBinary, remote_gzip: bool) -> (Vec<u8>, bool) {
    gzip_payload(&bin.bytes, remote_gzip)
}

/// `bytes` as sent: gzip when the remote can unpack it (`gzip -dc` on the other end).
pub fn gzip_payload(bytes: &[u8], remote_gzip: bool) -> (Vec<u8>, bool) {
    if !remote_gzip {
        return (bytes.to_vec(), false);
    }
    use std::io::Write;
    let mut z = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(6));
    match z.write_all(bytes).and_then(|()| z.finish()) {
        Ok(out) => (out, true),
        Err(_) => (bytes.to_vec(), false),
    }
}

/// `exec <bin> --home <home> attach --stdio`.
pub fn attach_command(tandem_home: &str, version: &str) -> String {
    let bin = format!("{tandem_home}/bin/{version}/tandemd");
    format!(
        "exec {} --home {} attach --stdio",
        sh_quote(&bin),
        sh_quote(tandem_home)
    )
}

/// Runs the probe over the master.
pub async fn probe(
    master: &Master,
    tandem_home: Option<&str>,
    want: Option<&Attested>,
) -> Result<Probe, SshError> {
    let out = master
        .run("sh -s", probe_script(tandem_home, want).as_bytes())
        .await?;
    parse_probe(&out)
}

/// Uploads and installs `bin` (stdin of one ssh channel on the master).
pub async fn install(
    master: &Master,
    tandem_home: &str,
    bin: &VerifiedBinary,
    public_key: &str,
    payload: &[u8],
    gzipped: bool,
    progress: Option<crate::ssh::ProgressFn>,
) -> Result<(), SshError> {
    let out = master
        .run_with_progress(
            &install_command(tandem_home, bin, public_key, gzipped),
            payload,
            progress,
        )
        .await?;
    if String::from_utf8_lossy(&out)
        .trim_end()
        .ends_with("installed")
    {
        Ok(())
    } else {
        Err(SshError::Remote(
            "Installing the tandem daemon on the remote machine did not finish. Try connecting again."
                .into(),
        ))
    }
}

/// The attached `tandemd attach --stdio` process: its stdio is the L0 byte stream.
pub fn spawn_attach(
    master: &Master,
    tandem_home: &str,
    version: &str,
) -> Result<AttachedStream, SshError> {
    let mut c = master.command(&attach_command(tandem_home, version));
    c.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = c.spawn().map_err(SshError::Spawn)?;
    let stdout = child.stdout.take().expect("piped");
    let stdin = child.stdin.take().expect("piped");
    let stderr = child.stderr.take().expect("piped");
    // Keep the last few KB of ssh/remote stderr for error reports; never block the child.
    let tail = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let t = tail.clone();
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut stderr = stderr;
        let mut buf = [0u8; 4096];
        while let Ok(n) = stderr.read(&mut buf).await {
            if n == 0 {
                break;
            }
            let mut s = t.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            s.push_str(&String::from_utf8_lossy(&buf[..n]));
            if s.len() > 8192 {
                let cut = s.len() - 8192;
                let cut = (cut..s.len()).find(|i| s.is_char_boundary(*i)).unwrap_or(0);
                s.drain(..cut);
            }
        }
    });
    Ok(AttachedStream {
        io: tandem_wire::Joined::new(stdout, stdin, tandem_wire::PeerInfo::Stdio),
        child,
        stderr: tail,
    })
}

/// stdio of the ssh child running `tandemd attach --stdio`; killing it on drop closes the
/// channel on the master (the master itself stays).
#[derive(Debug)]
pub struct AttachedStream {
    io: tandem_wire::Joined<tokio::process::ChildStdout, tokio::process::ChildStdin>,
    child: tokio::process::Child,
    stderr: std::sync::Arc<std::sync::Mutex<String>>,
}

impl AttachedStream {
    pub fn stderr_tail(&self) -> String {
        self.stderr
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }
}

impl tokio::io::AsyncRead for AttachedStream {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for AttachedStream {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.io).poll_write(cx, buf)
    }
    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.io).poll_flush(cx)
    }
    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_sh(script: &str, home: &Path) -> Vec<u8> {
        use std::io::Write;
        let mut c = std::process::Command::new("sh")
            .arg("-s")
            .env("HOME", home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin
            .take()
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
        c.wait_with_output().unwrap().stdout
    }

    #[test]
    fn probe_reports_this_host() {
        let home = tempfile::tempdir().unwrap();
        let th = home.path().join("t h\"x");
        std::fs::create_dir_all(th.join("bin/0.0.1")).unwrap();
        std::fs::create_dir_all(th.join("bin/bad dir")).unwrap();
        let bin = th.join("bin/0.0.1/tandemd");
        std::fs::write(&bin, b"#!/bin/sh\necho hi\n").unwrap();
        std::fs::write(th.join("bin/bad dir/tandemd"), b"x").unwrap();
        for p in [&bin, &th.join("bin/bad dir/tandemd")] {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let sha = crate::hex(&<sha2::Sha256 as sha2::Digest>::digest(
            b"#!/bin/sh\necho hi\n",
        ));
        let want = Attested {
            version: "0.0.1".into(),
            target: "x".into(),
            sha256: sha,
        };
        let th_s = th.to_str().unwrap();
        let p = parse_probe(&run_sh(&probe_script(Some(th_s), Some(&want)), home.path())).unwrap();
        assert_eq!(
            p.os,
            std::env::consts::OS[..1].to_uppercase() + &std::env::consts::OS[1..]
        );
        assert_eq!(p.tandem_home, th_s);
        assert_eq!(p.versions, ["0.0.1"]);
        assert!(p.have);
        assert!(!p.running);
        assert_eq!(p.target(), Some("x86_64-unknown-linux-musl"));
        assert_eq!(p.libc, "glibc");

        let wrong = Attested {
            sha256: "0".repeat(64),
            ..want
        };
        let p = parse_probe(&run_sh(
            &probe_script(Some(th_s), Some(&wrong)),
            home.path(),
        ))
        .unwrap();
        assert!(!p.have);
        // Default home is $HOME/.tandem.
        let p = parse_probe(&run_sh(&probe_script(None, None), home.path())).unwrap();
        assert_eq!(p.tandem_home, format!("{}/.tandem", home.path().display()));
        assert!(p.versions.is_empty());
    }

    #[test]
    fn probe_reports_the_web_app_version() {
        let home = tempfile::tempdir().unwrap();
        let th = home.path().join("th");
        let th_s = th.to_str().unwrap();
        let p = parse_probe(&run_sh(&probe_script(Some(th_s), None), home.path())).unwrap();
        assert_eq!(p.web, "");
        std::fs::create_dir_all(th.join("web")).unwrap();
        // Only the first line, and nothing that could break the JSON line.
        std::fs::write(th.join("web/.tandem-web-version"), "ab12\"$(x)\nsecond\n").unwrap();
        let p = parse_probe(&run_sh(&probe_script(Some(th_s), None), home.path())).unwrap();
        assert_eq!(p.web, "ab12x");
        assert!(p.gzip);
    }

    #[test]
    fn probe_output_after_banner_noise() {
        let p = parse_probe(b"Welcome to devbox!\n{\"os\":\"Linux\",\"arch\":\"aarch64\",\"libc\":\"musl\",\"home\":\"/h\",\"tandem_home\":\"/h/.tandem\",\"versions\":[],\"running\":true,\"sha256_tool\":\"sha256sum\",\"have\":false}\n").unwrap();
        assert_eq!(p.target(), Some("aarch64-unknown-linux-musl"));
        assert!(parse_probe(b"nothing").is_err());
        let p = Probe {
            os: "SunOS".into(),
            ..p
        };
        assert_eq!(p.target(), None);
    }

    /// The install script, run locally through `sh -c` exactly as the remote would.
    fn install_locally(home: &str, bin: &VerifiedBinary, pk: &str, body: &[u8]) -> (bool, String) {
        install_locally_z(home, bin, pk, body, false)
    }

    fn install_locally_z(
        home: &str,
        bin: &VerifiedBinary,
        pk: &str,
        body: &[u8],
        gzipped: bool,
    ) -> (bool, String) {
        use std::io::Write;
        let cmd = install_command(home, bin, pk, gzipped);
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
            out.status.success(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        )
    }

    #[test]
    fn install_checks_hash_and_version() {
        let (sk, pk) = sign::generate_keypair().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let th = dir.path().join("th");
        let body = b"#!/bin/sh\necho 'tandemd 1.2.3'\n".to_vec();
        let sig = sign::sign(&sk, &body, "1.2.3", "x86_64-unknown-linux-musl").unwrap();
        std::fs::write(dir.path().join("tandemd-x86_64-unknown-linux-musl"), &body).unwrap();
        std::fs::write(
            dir.path().join("tandemd-x86_64-unknown-linux-musl.minisig"),
            &sig,
        )
        .unwrap();
        let arts = Artifacts::from_dir(dir.path());
        assert_eq!(
            arts.targets().collect::<Vec<_>>(),
            ["x86_64-unknown-linux-musl"]
        );
        let bin = arts.load("x86_64-unknown-linux-musl", &pk).unwrap();
        assert!(arts.load("aarch64-unknown-linux-musl", &pk).is_err());

        // Tampered in transit: refused, nothing installed.
        let mut evil = body.clone();
        evil.extend_from_slice(b"rm -rf ~\n");
        let (ok, err) = install_locally(th.to_str().unwrap(), &bin, &pk, &evil);
        assert!(!ok);
        assert!(err.contains("sha256 mismatch"), "{err}");
        assert!(!th.join("bin/1.2.3/tandemd").exists());

        // Sent compressed: unpacked, then checked like any upload.
        let (payload, gzipped) = upload_payload(&bin, true);
        assert!(gzipped && payload.starts_with(&[0x1f, 0x8b]));
        let gz = dir.path().join("gz");
        let (ok, err) = install_locally_z(gz.to_str().unwrap(), &bin, &pk, &payload, true);
        assert!(ok, "{err}");
        assert_eq!(std::fs::read(gz.join("bin/1.2.3/tandemd")).unwrap(), body);
        assert_eq!(upload_payload(&bin, false), (body.clone(), false));

        let (ok, err) = install_locally(th.to_str().unwrap(), &bin, &pk, &body);
        assert!(ok, "{err}");
        assert!(th.join("bin/1.2.3/tandemd").exists());
        let leftovers: Vec<_> = std::fs::read_dir(th.join("bin"))
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".upload"))
            .collect();
        assert!(leftovers.is_empty());

        // A binary whose --version disagrees with the signed version is refused.
        let liar = b"#!/bin/sh\necho 'tandemd 6.6.6'\n".to_vec();
        let sig = sign::sign(&sk, &liar, "1.2.4", "x86_64-unknown-linux-musl").unwrap();
        let a = sign::verify(&pk, &liar, &sig).unwrap();
        let bin = VerifiedBinary {
            bytes: liar.clone(),
            signature: sig,
            attested: a,
        };
        let (ok, err) = install_locally(th.to_str().unwrap(), &bin, &pk, &liar);
        assert!(!ok);
        assert!(err.contains("version check failed"), "{err}");
    }

    #[test]
    fn unsigned_or_mis_targeted_artifacts_are_refused() {
        let (sk, pk) = sign::generate_keypair().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("tandemd-aarch64-apple-darwin");
        std::fs::write(&p, b"bin").unwrap();
        let sig = sign::sign(&sk, b"bin", "1.0.0", "x86_64-unknown-linux-musl").unwrap();
        std::fs::write(dir.path().join("tandemd-aarch64-apple-darwin.minisig"), sig).unwrap();
        let arts = Artifacts::from_dir(dir.path());
        let e = arts.load("aarch64-apple-darwin", &pk).unwrap_err();
        assert!(e.to_string().contains("signed for"), "{e}");
        std::fs::write(dir.path().join("tandemd-x"), b"no sig").unwrap();
        assert!(!Artifacts::from_dir(dir.path()).targets().any(|t| t == "x"));
    }

    #[test]
    fn commands_quote_everything() {
        let c = attach_command("/home/o'neil/.tandem", "0.0.1");
        assert_eq!(
            c,
            "exec '/home/o'\\''neil/.tandem/bin/0.0.1/tandemd' --home '/home/o'\\''neil/.tandem' attach --stdio"
        );
        // The install script must survive fish's single-quote rules too: no backslashes.
        assert!(!INSTALL_SCRIPT.contains('\\'));
    }
}
