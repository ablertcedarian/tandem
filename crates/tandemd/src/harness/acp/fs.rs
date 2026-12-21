//! Client-side `fs/read_text_file` and `fs/write_text_file` (SPEC §5): every path is
//! canonicalized (symlinks resolved) and must stay inside the session's worktree. The cap
//! check (who may write) is the session's job; this module only answers "is this path ours".

use std::io;
use std::path::{Component, Path, PathBuf};

/// Largest file `fs/read_text_file` returns (the agent's own tools handle bigger files).
pub const MAX_READ: u64 = 8 << 20;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum FsError {
    #[error("path must be absolute: {0}")]
    NotAbsolute(String),
    #[error("path is outside the worktree: {0}")]
    Outside(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("file is larger than {MAX_READ} bytes: {0}")]
    TooLarge(String),
    #[error("not a text file: {0}")]
    NotText(String),
    #[error("{0}")]
    Io(String),
}

impl From<io::Error> for FsError {
    fn from(e: io::Error) -> Self {
        Self::Io(e.to_string())
    }
}

/// The worktree a session may touch.
#[derive(Debug, Clone)]
pub struct Confined {
    root: PathBuf,
}

impl Confined {
    pub fn new(root: &Path) -> io::Result<Self> {
        Ok(Self {
            root: root.canonicalize()?,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The canonical form of `path` if it is inside the root. For writes the file may not
    /// exist yet: its nearest existing ancestor is canonicalized and the rest must be plain
    /// names (no `..`).
    pub fn resolve(&self, path: &Path, for_write: bool) -> Result<PathBuf, FsError> {
        let shown = path.display().to_string();
        if !path.is_absolute() {
            return Err(FsError::NotAbsolute(shown));
        }
        let resolved = match path.canonicalize() {
            Ok(p) => p,
            Err(e) if e.kind() == io::ErrorKind::NotFound && for_write => {
                // Walk up to the nearest existing ancestor; the rest must be plain names.
                let mut existing = path.to_path_buf();
                let mut rest = Vec::new();
                let mut base = loop {
                    if let Ok(p) = existing.canonicalize() {
                        break p;
                    }
                    let Some(name) = existing.file_name().map(|n| n.to_owned()) else {
                        return Err(FsError::Outside(shown));
                    };
                    rest.push(name);
                    if !existing.pop() {
                        return Err(FsError::Outside(shown));
                    }
                };
                for name in rest.iter().rev() {
                    let c = Path::new(name).components().next();
                    if !matches!(c, Some(Component::Normal(_))) {
                        return Err(FsError::Outside(shown));
                    }
                    base.push(name);
                }
                base
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(FsError::NotFound(shown)),
            Err(e) => return Err(e.into()),
        };
        if resolved.starts_with(&self.root) {
            Ok(resolved)
        } else {
            Err(FsError::Outside(shown))
        }
    }

    /// `fs/read_text_file`: `line` is 1-based, `limit` counts lines.
    pub fn read(
        &self,
        path: &Path,
        line: Option<u32>,
        limit: Option<u32>,
    ) -> Result<String, FsError> {
        let p = self.resolve(path, false)?;
        let shown = path.display().to_string();
        let meta = std::fs::metadata(&p)?;
        if !meta.is_file() {
            return Err(FsError::NotFound(shown));
        }
        if meta.len() > MAX_READ {
            return Err(FsError::TooLarge(shown));
        }
        let bytes = std::fs::read(&p)?;
        let text = String::from_utf8(bytes).map_err(|_| FsError::NotText(shown))?;
        if line.is_none() && limit.is_none() {
            return Ok(text);
        }
        let skip = line.unwrap_or(1).saturating_sub(1) as usize;
        let take = limit.map_or(usize::MAX, |l| l as usize);
        Ok(text
            .split_inclusive('\n')
            .skip(skip)
            .take(take)
            .collect::<String>())
    }

    /// `fs/write_text_file`: creates missing parent directories inside the root and replaces the
    /// file atomically (temp file + rename), keeping an existing file's permissions.
    pub fn write(&self, path: &Path, content: &str) -> Result<PathBuf, FsError> {
        let p = self.resolve(path, true)?;
        let parent = p
            .parent()
            .ok_or_else(|| FsError::Outside(path.display().to_string()))?;
        std::fs::create_dir_all(parent)?;
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("file");
        let (tmp, mut file) = create_temp(parent, name)?;
        let written = io::Write::write_all(&mut file, content.as_bytes());
        drop(file);
        if let Err(e) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        if let Ok(meta) = std::fs::metadata(&p) {
            let _ = std::fs::set_permissions(&tmp, meta.permissions());
        }
        std::fs::rename(&tmp, &p).inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })?;
        Ok(p)
    }
}

/// Creates a fresh temp file next to the target. `create_new` (O_CREAT|O_EXCL) never follows
/// a symlink planted at the name, and the per-call unique suffix keeps concurrent writes of
/// the same file from sharing a temp file.
fn create_temp(parent: &Path, name: &str) -> io::Result<(PathBuf, std::fs::File)> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let mut last = None;
    for _ in 0..16 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let tmp = parent.join(format!(
            ".{name}.tandem-{}-{}-{nanos:08x}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(f) => return Ok((tmp, f)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => last = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(last.unwrap_or_else(|| io::Error::other("no free temp name")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (tempfile::TempDir, Confined) {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("wt");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.txt"), "one\ntwo\nthree\n").unwrap();
        std::fs::write(d.path().join("secret"), "nope").unwrap();
        let c = Confined::new(&root).unwrap();
        (d, c)
    }

    #[test]
    fn reads_inside_with_line_windows() {
        let (_d, c) = setup();
        let p = c.root().join("src/a.txt");
        assert_eq!(c.read(&p, None, None).unwrap(), "one\ntwo\nthree\n");
        assert_eq!(c.read(&p, Some(2), Some(1)).unwrap(), "two\n");
        assert_eq!(c.read(&p, Some(3), None).unwrap(), "three\n");
    }

    #[test]
    fn refuses_escapes() {
        let (d, c) = setup();
        let root = c.root().to_path_buf();
        assert!(matches!(
            c.read(Path::new("src/a.txt"), None, None),
            Err(FsError::NotAbsolute(_))
        ));
        assert!(matches!(
            c.read(&root.join("../secret"), None, None),
            Err(FsError::Outside(_))
        ));
        std::os::unix::fs::symlink(d.path().join("secret"), root.join("link")).unwrap();
        assert!(matches!(
            c.read(&root.join("link"), None, None),
            Err(FsError::Outside(_))
        ));
        // A symlinked directory cannot smuggle a write out either.
        std::os::unix::fs::symlink(d.path(), root.join("out")).unwrap();
        assert!(matches!(
            c.write(&root.join("out/new.txt"), "x"),
            Err(FsError::Outside(_))
        ));
        assert!(matches!(
            c.write(&root.join("nope/../../escape.txt"), "x"),
            Err(FsError::Outside(_))
        ));
        assert!(!d.path().join("new.txt").exists());
        assert!(!d.path().join("escape.txt").exists());
    }

    #[test]
    fn writes_create_parents_and_keep_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let (_d, c) = setup();
        let root = c.root().to_path_buf();
        let p = c.write(&root.join("new/dir/b.txt"), "hi").unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "hi");
        let a = root.join("src/a.txt");
        std::fs::set_permissions(&a, std::fs::Permissions::from_mode(0o750)).unwrap();
        c.write(&a, "new").unwrap();
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "new");
        assert_eq!(
            std::fs::metadata(&a).unwrap().permissions().mode() & 0o777,
            0o750
        );
    }

    #[test]
    fn temp_files_never_follow_planted_symlinks_and_do_not_collide() {
        let (d, c) = setup();
        let root = c.root().to_path_buf();
        let outside = d.path().join("secret");
        // The old, predictable temp name, planted as a symlink out of the worktree.
        let planted = root.join(format!("src/.a.txt.tandem-{}", std::process::id()));
        std::os::unix::fs::symlink(&outside, &planted).unwrap();
        c.write(&root.join("src/a.txt"), "inside").unwrap();
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "nope");
        assert_eq!(
            std::fs::read_to_string(root.join("src/a.txt")).unwrap(),
            "inside"
        );
        // Concurrent writes of one file each get their own temp file.
        let target = root.join("src/b.txt");
        std::thread::scope(|s| {
            for i in 0..8 {
                let (c, target) = (&c, &target);
                s.spawn(move || c.write(target, &format!("v{i}")).unwrap());
            }
        });
        let got = std::fs::read_to_string(&target).unwrap();
        assert!(got.starts_with('v') && got.len() == 2, "{got}");
        let leftovers: Vec<_> = std::fs::read_dir(root.join("src"))
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".tandem-") && !n.ends_with(&std::process::id().to_string()))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn missing_and_binary_files() {
        let (_d, c) = setup();
        let root = c.root().to_path_buf();
        assert!(matches!(
            c.read(&root.join("missing"), None, None),
            Err(FsError::NotFound(_))
        ));
        std::fs::write(root.join("bin"), [0xff, 0xfe, 0x00]).unwrap();
        assert!(matches!(
            c.read(&root.join("bin"), None, None),
            Err(FsError::NotText(_))
        ));
    }
}
