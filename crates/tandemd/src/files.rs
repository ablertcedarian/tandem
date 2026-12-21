//! `file.read`: one file of a thread's worktree or project checkout, for the Files panel.
//!
//! Confinement: the requested path is joined to the root (or taken as is when absolute),
//! canonicalized (which resolves every symlink), and must still lie under the canonical root.
//! A path into `.git` is refused, so a viewer with read access cannot pull hooks, config or
//! credentials helpers out of the repository metadata. Only regular files are read, and never
//! more than [`MAX_BYTES`].

use std::io::Read;
use std::path::{Component, Path, PathBuf};

use tandem_proto::{ErrorCode, FileBody, FileContent, RpcError};

/// Hard cap on what one `file.read` returns.
pub const MAX_BYTES: u64 = 2 * 1024 * 1024;

fn err(code: ErrorCode, msg: impl Into<String>) -> RpcError {
    RpcError::new(code, msg)
}

/// Reads `path` inside `root`; see the module docs for the rules.
pub fn read_confined(
    root: &Path,
    path: &str,
    max_bytes: Option<u64>,
) -> Result<FileContent, RpcError> {
    read_in(root, &[], &[], path, max_bytes)
}

/// Like [`read_confined`], but an absolute `path` may also lie under one of `extra` and none
/// of `deny` (see [`owner_read_dirs`]). Such a file is returned under its absolute canonical path, so links
/// inside it resolve against where it really is.
pub fn read_in(
    root: &Path,
    extra: &[PathBuf],
    deny: &[PathBuf],
    path: &str,
    max_bytes: Option<u64>,
) -> Result<FileContent, RpcError> {
    if path.is_empty() || path.contains('\0') {
        return Err(err(ErrorCode::InvalidArgument, "empty or invalid path"));
    }
    let root = root
        .canonicalize()
        .map_err(|e| err(ErrorCode::Unavailable, format!("thread directory: {e}")))?;
    let requested = Path::new(path);
    let joined = if requested.is_absolute() {
        requested.to_path_buf()
    } else {
        root.join(requested)
    };
    let real = match joined.canonicalize() {
        Ok(p) => p,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(err(ErrorCode::NotFound, format!("no file {path}")));
        }
        Err(e) => return Err(err(ErrorCode::Forbidden, format!("{path}: {e}"))),
    };
    let (rel, absolute) = match real.strip_prefix(&root) {
        Ok(rel) => (rel.to_path_buf(), false),
        Err(_) => {
            let inside_extra = requested.is_absolute()
                && extra
                    .iter()
                    .filter_map(|d| d.canonicalize().ok())
                    .any(|d| real.starts_with(&d))
                && !deny.iter().any(|d| {
                    real.starts_with(d) || d.canonicalize().is_ok_and(|d| real.starts_with(d))
                });
            if !inside_extra {
                return Err(err(
                    ErrorCode::Forbidden,
                    format!("{path} is outside the thread's directory"),
                ));
            }
            (real.clone(), true)
        }
    };
    if rel
        .components()
        .any(|c| matches!(c, Component::Normal(n) if n == ".git"))
    {
        return Err(err(
            ErrorCode::Forbidden,
            "files under .git are not readable",
        ));
    }
    let meta =
        std::fs::metadata(&real).map_err(|e| err(ErrorCode::NotFound, format!("{path}: {e}")))?;
    if !meta.is_file() {
        return Err(err(
            ErrorCode::InvalidArgument,
            format!("{path} is not a regular file"),
        ));
    }
    let rel_str = if absolute {
        rel.to_string_lossy().into_owned()
    } else {
        rel.components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/")
    };
    let limit = max_bytes.unwrap_or(MAX_BYTES).min(MAX_BYTES);
    let mime = mime_of(&rel_str).to_owned();
    let size = meta.len();
    if size > limit {
        return Ok(FileContent {
            path: rel_str,
            size,
            mime,
            body: FileBody::TooLarge { limit },
        });
    }
    let mut buf = Vec::with_capacity(size as usize);
    std::fs::File::open(&real)
        .and_then(|f| f.take(limit + 1).read_to_end(&mut buf))
        .map_err(|e| err(ErrorCode::Unavailable, format!("{path}: {e}")))?;
    // The file may have grown between stat and read.
    let body = if buf.len() as u64 > limit {
        FileBody::TooLarge { limit }
    } else if buf.contains(&0) {
        FileBody::Binary
    } else {
        match String::from_utf8(buf) {
            Ok(text) => FileBody::Text { text },
            Err(_) => FileBody::Binary,
        }
    };
    Ok(FileContent {
        path: rel_str,
        size,
        mime,
        body,
    })
}

/// A MIME type from the extension; unknown extensions are `application/octet-stream` and the
/// UI decides from the body whether to show them as text.
pub fn mime_of(path: &str) -> &'static str {
    let name = path.rsplit('/').next().unwrap_or(path);
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "md" | "markdown" | "mdx" => "text/markdown",
        "html" | "htm" => "text/html",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "pdf" => "application/pdf",
        "json" => "application/json",
        "css" => "text/css",
        "js" | "mjs" | "cjs" => "text/javascript",
        "ts" | "tsx" => "text/typescript",
        "csv" => "text/csv",
        "xml" => "application/xml",
        "yaml" | "yml" => "application/yaml",
        "toml" => "application/toml",
        "txt" | "log" | "rs" | "py" | "go" | "c" | "h" | "cpp" | "java" | "rb" | "sh" | "sql" => {
            "text/plain"
        }
        _ => "application/octet-stream",
    }
}

/// What the owner may open by absolute path besides the thread's directory: their home on
/// this machine (agents link to artifacts in their own folders, like Antigravity's
/// `~/.gemini/antigravity-cli/brain/…`, and to other checkouts), minus folders holding
/// credentials.
pub fn owner_read_dirs(home: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let deny = [
        ".ssh",
        ".gnupg",
        ".aws",
        ".azure",
        ".kube",
        ".docker",
        ".tandem",
        ".netrc",
        ".git-credentials",
        ".config/gh",
        ".config/gcloud",
        ".password-store",
    ]
    .iter()
    .map(|d| home.join(d))
    .collect();
    (vec![home.to_path_buf()], deny)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> (tempfile::TempDir, std::path::PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("repo");
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join("docs/PLAN.md"), "# Plan\n").unwrap();
        std::fs::write(root.join(".git/config"), "[core]\n").unwrap();
        std::fs::write(root.join("bin.dat"), [0u8, 159, 146, 150]).unwrap();
        std::fs::write(d.path().join("secret.txt"), "outside").unwrap();
        (d, root)
    }

    #[test]
    fn extra_folders_open_by_absolute_path_only() {
        let (d, root) = tree();
        let brain = d.path().join("brain/conv1");
        std::fs::create_dir_all(&brain).unwrap();
        std::fs::write(brain.join("walkthrough.md"), "# Done\n").unwrap();
        let extra = vec![d.path().join("brain")];
        let abs = brain.join("walkthrough.md");
        let f = read_in(&root, &extra, &[], abs.to_str().unwrap(), None).unwrap();
        assert_eq!(
            f.path,
            abs.canonicalize().unwrap().to_string_lossy(),
            "returned under its real path"
        );
        // Relative escapes and other folders stay out.
        let e = read_in(&root, &extra, &[], "../brain/conv1/walkthrough.md", None).unwrap_err();
        assert_eq!(e.code, ErrorCode::Forbidden);
        let secret = d.path().join("secret.txt");
        let e = read_in(&root, &extra, &[], secret.to_str().unwrap(), None).unwrap_err();
        assert_eq!(e.code, ErrorCode::Forbidden);
        // Without the extra folders (a viewer), the artifact is refused.
        assert!(read_in(&root, &[], &[], abs.to_str().unwrap(), None).is_err());
        // A denied folder inside an allowed one stays closed.
        let deny = vec![d.path().join("brain/conv1")];
        let e = read_in(&root, &extra, &deny, abs.to_str().unwrap(), None).unwrap_err();
        assert_eq!(e.code, ErrorCode::Forbidden);
    }

    #[test]
    fn reads_relative_and_absolute_inside() {
        let (_d, root) = tree();
        let f = read_confined(&root, "docs/PLAN.md", None).unwrap();
        assert_eq!(f.path, "docs/PLAN.md");
        assert_eq!(f.mime, "text/markdown");
        assert_eq!(
            f.body,
            FileBody::Text {
                text: "# Plan\n".into()
            }
        );
        let abs = root.join("docs/PLAN.md");
        let f = read_confined(&root, abs.to_str().unwrap(), None).unwrap();
        assert_eq!(f.path, "docs/PLAN.md");
        // `..` that comes back inside is fine.
        assert!(read_confined(&root, "docs/../docs/PLAN.md", None).is_ok());
    }

    #[test]
    fn refuses_escapes() {
        let (d, root) = tree();
        for p in ["../secret.txt", "docs/../../secret.txt"] {
            assert_eq!(
                read_confined(&root, p, None).unwrap_err().code,
                ErrorCode::Forbidden,
                "{p}"
            );
        }
        let abs = d.path().join("secret.txt");
        assert_eq!(
            read_confined(&root, abs.to_str().unwrap(), None)
                .unwrap_err()
                .code,
            ErrorCode::Forbidden
        );
        assert_eq!(
            read_confined(&root, "/etc/hosts", None).unwrap_err().code,
            ErrorCode::Forbidden
        );
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlinks_out_but_follows_ones_inside() {
        let (d, root) = tree();
        std::os::unix::fs::symlink(d.path().join("secret.txt"), root.join("link-out")).unwrap();
        std::os::unix::fs::symlink(d.path(), root.join("dir-out")).unwrap();
        std::os::unix::fs::symlink(root.join("docs/PLAN.md"), root.join("link-in.md")).unwrap();
        assert_eq!(
            read_confined(&root, "link-out", None).unwrap_err().code,
            ErrorCode::Forbidden
        );
        assert_eq!(
            read_confined(&root, "dir-out/secret.txt", None)
                .unwrap_err()
                .code,
            ErrorCode::Forbidden
        );
        let f = read_confined(&root, "link-in.md", None).unwrap();
        assert_eq!(f.path, "docs/PLAN.md");
    }

    #[test]
    fn refuses_git_dir_dirs_and_missing() {
        let (_d, root) = tree();
        assert_eq!(
            read_confined(&root, ".git/config", None).unwrap_err().code,
            ErrorCode::Forbidden
        );
        assert_eq!(
            read_confined(&root, "docs", None).unwrap_err().code,
            ErrorCode::InvalidArgument
        );
        assert_eq!(
            read_confined(&root, "nope.md", None).unwrap_err().code,
            ErrorCode::NotFound
        );
        assert_eq!(
            read_confined(&root, "", None).unwrap_err().code,
            ErrorCode::InvalidArgument
        );
    }

    #[test]
    fn binary_and_too_large_have_no_content() {
        let (_d, root) = tree();
        assert_eq!(
            read_confined(&root, "bin.dat", None).unwrap().body,
            FileBody::Binary
        );
        let f = read_confined(&root, "docs/PLAN.md", Some(3)).unwrap();
        assert_eq!(f.body, FileBody::TooLarge { limit: 3 });
        assert_eq!(f.size, 7);
        // A caller cannot raise the cap.
        let big = root.join("big.txt");
        std::fs::write(&big, vec![b'a'; (MAX_BYTES + 1) as usize]).unwrap();
        let f = read_confined(&root, "big.txt", Some(u64::MAX)).unwrap();
        assert_eq!(f.body, FileBody::TooLarge { limit: MAX_BYTES });
    }
}
