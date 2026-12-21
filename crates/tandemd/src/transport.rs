//! Daemon-side transport plumbing: well-known paths, the single-instance lock, the unix socket
//! and `tandemd attach --stdio` (SPEC §4.4, §9).

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use tandem_wire::{Transport, UnixTransport};
use tokio::io::{AsyncRead, AsyncWrite};

/// `~/.tandem` layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TandemPaths {
    pub root: PathBuf,
}

impl TandemPaths {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// `$TANDEM_HOME`, else `$HOME/.tandem`.
    pub fn from_env() -> io::Result<Self> {
        if let Some(home) = std::env::var_os("TANDEM_HOME") {
            return Ok(Self::new(home));
        }
        let home = std::env::var_os("HOME")
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME is not set"))?;
        Ok(Self::new(Path::new(&home).join(".tandem")))
    }

    /// 0700; holds the socket and the lock.
    pub fn run_dir(&self) -> PathBuf {
        self.root.join("run")
    }

    pub fn socket(&self) -> PathBuf {
        self.run_dir().join("daemon.sock")
    }

    pub fn lock(&self) -> PathBuf {
        self.run_dir().join("daemon.lock")
    }

    pub fn db(&self) -> PathBuf {
        self.root.join("state").join("tandem.db")
    }

    pub fn logs(&self) -> PathBuf {
        self.root.join("logs")
    }

    /// Side-by-side installs: `bin/<version>/tandemd`.
    pub fn bin(&self) -> PathBuf {
        self.root.join("bin")
    }

    /// Creates the private directories with owner-only permissions, and enforces both on
    /// directories that already existed: a run dir another user can write lets them replace
    /// the socket and impersonate the daemon. Returns this process's uid.
    pub fn ensure_dirs(&self) -> io::Result<u32> {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
        let dirs = [
            self.root.clone(),
            self.run_dir(),
            self.db().with_file_name(""),
            self.logs(),
        ];
        for dir in &dirs {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
        }
        let uid = process_uid(&self.root)?;
        for dir in &dirs {
            let meta = std::fs::metadata(dir)?;
            if meta.uid() != uid {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "{} is owned by uid {}, not by us",
                        dir.display(),
                        meta.uid()
                    ),
                ));
            }
            if meta.mode() & 0o077 != 0 {
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
            }
        }
        Ok(uid)
    }
}

/// The uid files we create get, read off a file created for the purpose (std has no getuid).
fn process_uid(dir: &Path) -> io::Result<u32> {
    use std::os::unix::fs::MetadataExt;
    let probe = dir.join(format!(".uid-{}", std::process::id()));
    let file = File::options().write(true).create_new(true).open(&probe);
    let uid = file.and_then(|f| f.metadata()).map(|m| m.uid());
    let _ = std::fs::remove_file(&probe);
    uid
}

/// Held for the daemon's lifetime; dropping it releases the lock.
#[derive(Debug)]
pub struct InstanceLock {
    _file: File,
}

/// `flock` on the lock file. Fails with `WouldBlock` when another daemon holds it.
pub fn acquire_instance_lock(path: &Path) -> io::Result<InstanceLock> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(InstanceLock { _file: file }),
        Err(std::fs::TryLockError::WouldBlock) => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "another tandemd holds the lock",
        )),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

/// Copies bytes both ways until either side closes. `tandemd attach --stdio` is exactly this
/// between ssh's stdio and the daemon socket: auth already happened (ssh, then SO_PEERCRED).
pub async fn splice<A, B>(a: &mut A, b: &mut B) -> io::Result<(u64, u64)>
where
    A: AsyncRead + AsyncWrite + Unpin + ?Sized,
    B: AsyncRead + AsyncWrite + Unpin + ?Sized,
{
    tokio::io::copy_bidirectional(a, b).await
}

pub async fn attach_stdio(socket: &Path) -> io::Result<()> {
    let mut daemon = UnixTransport::connect(socket).await?;
    let mut stdio = tandem_wire::transport::stdio();
    tracing::debug!(peer = ?daemon.peer(), "attached stdio to daemon socket");
    splice(&mut stdio, &mut daemon).await.map(|_| ())
}

/// Connects to the daemon socket, starting `tandemd serve` in the background first when nobody
/// is listening. A racing second daemon loses the flock and exits, so concurrent attaches are
/// safe.
pub async fn connect_or_start(paths: &TandemPaths, socket: &Path) -> io::Result<UnixTransport> {
    match UnixTransport::connect(socket).await {
        Ok(t) => return Ok(t),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) => {}
        Err(e) => return Err(e),
    }
    start_daemon(paths)?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        match UnixTransport::connect(socket).await {
            Ok(t) => return Ok(t),
            Err(e) if std::time::Instant::now() >= deadline => return Err(e),
            Err(_) => tokio::time::sleep(std::time::Duration::from_millis(25)).await,
        }
    }
}

/// Spawns `<this binary> --home <root> serve` detached from our terminal, logging to
/// `logs/daemon.log`.
pub fn start_daemon(paths: &TandemPaths) -> io::Result<()> {
    use std::os::unix::process::CommandExt;
    paths.ensure_dirs()?;
    let log = File::options()
        .create(true)
        .append(true)
        .open(paths.logs().join("daemon.log"))?;
    std::process::Command::new(std::env::current_exe()?)
        .arg("--home")
        .arg(&paths.root)
        .arg("serve")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(log)
        // Its own process group: a Ctrl-C at the attaching terminal must not reach the daemon.
        .process_group(0)
        .spawn()?;
    Ok(())
}

/// `tandemd attach --stdio`: splice stdio to the daemon, starting it if needed.
pub async fn attach(paths: &TandemPaths, socket: Option<&Path>) -> io::Result<()> {
    let mut daemon = match socket {
        Some(s) => UnixTransport::connect(s).await?,
        None => connect_or_start(paths, &paths.socket()).await?,
    };
    let mut stdio = tandem_wire::transport::stdio();
    tracing::debug!(peer = ?daemon.peer(), "attached stdio to daemon socket");
    splice(&mut stdio, &mut daemon).await.map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn second_instance_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let paths = TandemPaths::new(dir.path().join("t"));
        paths.ensure_dirs().unwrap();
        let first = acquire_instance_lock(&paths.lock()).unwrap();
        let err = acquire_instance_lock(&paths.lock()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        drop(first);
        acquire_instance_lock(&paths.lock()).unwrap();
    }

    #[test]
    fn dirs_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let paths = TandemPaths::new(dir.path().join("t"));
        paths.ensure_dirs().unwrap();
        let mode = std::fs::metadata(paths.run_dir())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
        assert!(paths.db().parent().unwrap().is_dir());
    }

    #[test]
    fn loose_existing_dirs_are_tightened() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let paths = TandemPaths::new(dir.path().join("t"));
        std::fs::create_dir_all(paths.run_dir()).unwrap();
        for d in [&paths.root, &paths.run_dir()] {
            std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o777)).unwrap();
        }
        paths.ensure_dirs().unwrap();
        for d in [&paths.root, &paths.run_dir()] {
            let mode = std::fs::metadata(d).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", d.display());
        }
        let _lock = acquire_instance_lock(&paths.lock()).unwrap();
        let mode = std::fs::metadata(paths.lock())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[tokio::test]
    async fn splice_relays_both_directions() {
        let (mut client, mut a) = tandem_wire::transport::memory_pair(64);
        let (mut b, mut daemon) = tandem_wire::transport::memory_pair(64);
        let relay = tokio::spawn(async move { splice(&mut a, &mut b).await });
        client.write_all(b"hello").await.unwrap();
        let mut buf = [0u8; 5];
        daemon.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"hello");
        daemon.write_all(b"world").await.unwrap();
        client.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"world");
        client.shutdown().await.unwrap();
        daemon.shutdown().await.unwrap();
        assert_eq!(relay.await.unwrap().unwrap(), (5, 5));
    }
}
