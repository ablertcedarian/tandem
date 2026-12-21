//! The shell's persistent log: `~/Library/Logs/tandem/desktop.log` on macOS (Console.app shows
//! that folder), the platform's state/log dir elsewhere. A launched `.app` has no terminal, so
//! without this file a blank thread list leaves nothing to read. It carries this process's
//! `tracing` events (and `log` records from Tauri, bridged by tracing-subscriber) plus what the
//! webview forwards through `log_webview` (`apps/ui/src/state/desktoplog.ts`).
//!
//! Bounded by size, not time: the app may run for weeks or a day, and either way the file must
//! stay small enough to attach to a bug report. At [`MAX_BYTES`] the file shifts to
//! `desktop.log.1` (older ones to `.2`, `.3`), so at most `(KEEP + 1) * MAX_BYTES` stays on disk.
//! A small writer here instead of `tracing-appender`, whose rolling is time-based only.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tracing_subscriber::EnvFilter;
use tracing_subscriber::Layer as _;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

pub const FILE_NAME: &str = "desktop.log";
pub const MAX_BYTES: u64 = 5 * 1024 * 1024;
/// Rotated files kept beside the live one.
pub const KEEP: usize = 3;

/// Info for tandem's own crates (and what the webview forwards), warn for dependencies.
/// `TANDEM_LOG` (an `EnvFilter` string) overrides it for both the file and stderr.
const DEFAULT_FILTER: &str = "warn,tandem_desktop=info,tandem_client=info,tandem_wire=info,\
                              tandem_proto=info,webview=info";

/// Where the log lives; `None` when no home directory is known.
pub fn dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    if cfg!(target_vendor = "apple") {
        // Not Tauri's `app_log_dir` (`~/Library/Logs/dev.tandem.desktop`): the product name is
        // what a user finds in Console.app, and the path is known before the app is built.
        return home.map(|h| h.join("Library/Logs/tandem"));
    }
    if cfg!(windows) {
        return std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("tandem\\logs"));
    }
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| home.map(|h| h.join(".local/state")))
        .map(|d| d.join("tandem"))
}

/// A log file that rotates by size. Each `write` is one formatted event (the fmt layer
/// buffers a whole line first), so a line never straddles two files.
#[derive(Debug)]
pub struct RotatingFile {
    path: PathBuf,
    max_bytes: u64,
    keep: usize,
    inner: Mutex<Option<(File, u64)>>,
}

impl RotatingFile {
    pub fn open(path: PathBuf, max_bytes: u64, keep: usize) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = append(&path)?;
        let len = file.metadata()?.len();
        Ok(Self {
            path,
            max_bytes,
            keep,
            inner: Mutex::new(Some((file, len))),
        })
    }

    fn rotated(&self, n: usize) -> PathBuf {
        let mut name = self.path.clone().into_os_string();
        name.push(format!(".{n}"));
        PathBuf::from(name)
    }

    /// `desktop.log.{keep-1}` -> `.{keep}`, ..., `desktop.log` -> `.1`, then a fresh file.
    fn rotate(&self) -> io::Result<File> {
        for n in (1..self.keep).rev() {
            let from = self.rotated(n);
            if from.exists() {
                std::fs::rename(&from, self.rotated(n + 1))?;
            }
        }
        if self.keep > 0 {
            std::fs::rename(&self.path, self.rotated(1))?;
        } else {
            std::fs::remove_file(&self.path)?;
        }
        append(&self.path)
    }

    fn write_event(&self, buf: &[u8]) -> io::Result<()> {
        let mut slot = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let len = buf.len() as u64;
        let full = slot
            .as_ref()
            .is_some_and(|(_, size)| *size > 0 && size + len > self.max_bytes);
        if full || slot.is_none() {
            // A failed rotation (or reopen) leaves the slot empty; the next event retries rather
            // than writing past the bound or giving up on the file for the rest of the run.
            *slot = None;
            let file = if full {
                self.rotate()?
            } else {
                append(&self.path)?
            };
            let size = file.metadata()?.len();
            *slot = Some((file, size));
        }
        let (file, size) = slot.as_mut().expect("slot filled above");
        file.write_all(buf)?;
        *size += len;
        Ok(())
    }
}

fn append(path: &Path) -> io::Result<File> {
    OpenOptions::new().create(true).append(true).open(path)
}

/// One event's writer; `tracing_subscriber` formats into a buffer and writes it whole.
#[derive(Debug)]
pub struct EventWriter<'a>(&'a RotatingFile);

impl Write for EventWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write_event(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for RotatingFile {
    type Writer = EventWriter<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        EventWriter(self)
    }
}

/// Installs the global subscriber: stderr (as before, for `tauri dev`) and the log file.
/// Returns the file's path, or `None` if it could not be opened (logging then goes to stderr
/// only; the app must still start).
pub fn init() -> Option<PathBuf> {
    let filter =
        || EnvFilter::try_from_env("TANDEM_LOG").unwrap_or_else(|_| EnvFilter::new(DEFAULT_FILTER));
    let path = dir().map(|d| d.join(FILE_NAME));
    let opened = path
        .as_ref()
        .map(|p| RotatingFile::open(p.clone(), MAX_BYTES, KEEP));
    let (file_layer, open_error) = match opened {
        Some(Ok(file)) => (
            Some(
                tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_writer(file)
                    .with_filter(filter()),
            ),
            None,
        ),
        Some(Err(e)) => (None, Some(e.to_string())),
        None => (None, Some("no home directory".to_string())),
    };
    let stderr = tracing_subscriber::fmt::layer()
        .with_writer(io::stderr)
        .with_filter(filter());
    let _ = tracing_subscriber::registry()
        .with(stderr)
        .with(file_layer)
        .try_init();
    match open_error {
        None => path,
        Some(e) => {
            tracing::warn!("no log file: {e}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_at_the_bound_and_keeps_only_the_newest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let f = RotatingFile::open(path.clone(), 10, 2).unwrap();
        for line in ["aaaaaa\n", "bbbbbb\n", "cccccc\n", "dddddd\n"] {
            f.make_writer().write_all(line.as_bytes()).unwrap();
        }
        let read = |p: PathBuf| std::fs::read_to_string(p).unwrap();
        assert_eq!(read(path.clone()), "dddddd\n");
        assert_eq!(read(f.rotated(1)), "cccccc\n");
        assert_eq!(read(f.rotated(2)), "bbbbbb\n");
        assert!(!f.rotated(3).exists());
    }

    #[test]
    fn appends_to_an_existing_file_and_counts_its_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        std::fs::write(&path, "12345678\n").unwrap();
        let f = RotatingFile::open(path.clone(), 10, 1).unwrap();
        f.make_writer().write_all(b"x\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "x\n");
        assert_eq!(std::fs::read_to_string(f.rotated(1)).unwrap(), "12345678\n");
    }

    #[test]
    fn an_oversized_line_still_lands_in_an_empty_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let f = RotatingFile::open(path.clone(), 4, 1).unwrap();
        f.make_writer().write_all(b"longer than four\n").unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "longer than four\n"
        );
        assert!(!f.rotated(1).exists());
    }
}
