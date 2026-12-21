//! Link maintenance for shadow homes (SPEC §6, R2 C.3): make `<shadow>/<name>` a symlink to
//! `<shared>/<name>`, and repair whatever a harness or editor left there instead. Drift is
//! repaired, never ignored, and never disables an account: real directories are merged into the
//! shared one, real files replaced by temp+rename (T3 #26811) are reconciled, and anything that
//! would be lost is moved to `<shadow>/.tandem-conflicts/` first.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Where displaced entries go, inside the shadow home (private to the account).
pub const CONFLICTS_DIR: &str = ".tandem-conflicts";

/// One thing materialization changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Repair {
    /// A missing link was created.
    Linked { name: String },
    /// A link pointed elsewhere (or a file was identical to the shared one) and now points at
    /// the shared entry.
    Relinked { name: String },
    /// A real directory stood where the link belongs; its entries moved into the shared one.
    Merged { name: String, moved: usize },
    /// A real file stood where a file link belongs and the shared file did not exist: the file
    /// became the shared copy.
    Adopted { name: String },
    /// Something could not be reconciled automatically; it was moved to `backup`.
    Conflict { name: String, backup: PathBuf },
}

/// What a materialization pass did. Empty when the home was already correct.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    pub repairs: Vec<Repair>,
}

impl Report {
    pub fn changed(&self) -> bool {
        !self.repairs.is_empty()
    }

    pub fn conflicts(&self) -> impl Iterator<Item = (&str, &Path)> {
        self.repairs.iter().filter_map(|r| match r {
            Repair::Conflict { name, backup } => Some((name.as_str(), backup.as_path())),
            _ => None,
        })
    }
}

/// Refuses layouts that would link a home into itself.
pub fn check_layout(shared: &Path, shadow: &Path) -> io::Result<()> {
    let bad = |m: &str| Err(io::Error::new(io::ErrorKind::InvalidInput, m.to_owned()));
    if !shadow.is_absolute() || !shared.is_absolute() {
        return bad("shadow and shared homes must be absolute paths");
    }
    if shadow == shared || shadow.starts_with(shared) || shared.starts_with(shadow) {
        return bad("shadow home must not be, contain or sit inside the shared home");
    }
    Ok(())
}

/// Creates `dir` (and parents) with mode 0700 when missing; existing directories are kept as
/// they are.
pub fn mkdir_private(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    match fs::symlink_metadata(dir) {
        Ok(m) if m.is_dir() => Ok(()),
        Ok(m) if m.file_type().is_symlink() && dir.is_dir() => Ok(()),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} exists and is not a directory", dir.display()),
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir),
        Err(e) => Err(e),
    }
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Moves `path` into the conflicts dir under a unique name and returns where it went.
fn backup(shadow: &Path, path: &Path, label: &str) -> io::Result<PathBuf> {
    let dir = shadow.join(CONFLICTS_DIR);
    mkdir_private(&dir)?;
    let base = format!("{}-{}", now_ms(), label.replace('/', "_"));
    let mut dest = dir.join(&base);
    let mut n = 1;
    while fs::symlink_metadata(&dest).is_ok() {
        dest = dir.join(format!("{base}.{n}"));
        n += 1;
    }
    move_entry(path, &dest)?;
    Ok(dest)
}

/// Copies `src` to `dest` in the conflicts dir without touching `src`.
fn backup_copy(shadow: &Path, src: &Path, label: &str) -> io::Result<PathBuf> {
    let dir = shadow.join(CONFLICTS_DIR);
    mkdir_private(&dir)?;
    let dest = dir.join(format!("{}-{}", now_ms(), label.replace('/', "_")));
    fs::copy(src, &dest)?;
    Ok(dest)
}

/// `rename(2)`, falling back to copy + remove for regular files across filesystems.
fn move_entry(src: &Path, dest: &Path) -> io::Result<()> {
    match fs::rename(src, dest) {
        Ok(()) => Ok(()),
        Err(e) if e.raw_os_error() == Some(18) /* EXDEV */ => {
            let meta = fs::symlink_metadata(src)?;
            if meta.is_file() {
                fs::copy(src, dest)?;
                fs::remove_file(src)
            } else {
                Err(e)
            }
        }
        Err(e) => Err(e),
    }
}

fn same_contents(a: &Path, b: &Path) -> io::Result<bool> {
    let (ma, mb) = (fs::metadata(a)?, fs::metadata(b)?);
    if ma.len() != mb.len() {
        return Ok(false);
    }
    Ok(fs::read(a)? == fs::read(b)?)
}

fn symlink(target: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

/// Moves every entry of `src` into `dst`, recursing into directories both sides have.
/// Identical files are dropped from `src`; differing ones go to the conflicts dir.
fn merge_dir(
    shadow: &Path,
    src: &Path,
    dst: &Path,
    rel: &str,
    report: &mut Report,
) -> io::Result<usize> {
    let mut moved = 0;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        let from = entry.path();
        let to = dst.join(&name);
        let rel_name = format!("{rel}/{}", name.to_string_lossy());
        match fs::symlink_metadata(&to) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => match move_entry(&from, &to) {
                Ok(()) => moved += 1,
                Err(_) => {
                    let backup = backup(shadow, &from, &rel_name)?;
                    report.repairs.push(Repair::Conflict {
                        name: rel_name,
                        backup,
                    });
                }
            },
            Err(e) => return Err(e),
            Ok(dst_meta) => {
                let src_meta = fs::symlink_metadata(&from)?;
                if src_meta.is_dir() && dst_meta.is_dir() {
                    moved += merge_dir(shadow, &from, &to, &rel_name, report)?;
                    // Anything left was backed up already; an empty dir can go.
                    let _ = fs::remove_dir(&from);
                } else if src_meta.is_file()
                    && dst_meta.is_file()
                    && same_contents(&from, &to).unwrap_or(false)
                {
                    fs::remove_file(&from)?;
                } else {
                    let backup = backup(shadow, &from, &rel_name)?;
                    report.repairs.push(Repair::Conflict {
                        name: rel_name,
                        backup,
                    });
                }
            }
        }
    }
    Ok(moved)
}

/// Makes `<shadow>/<name>` a symlink to the directory `<shared>/<name>` (created 0700 when
/// missing).
pub fn ensure_dir_link(
    shared: &Path,
    shadow: &Path,
    name: &str,
    report: &mut Report,
) -> io::Result<()> {
    let target = shared.join(name);
    let link = shadow.join(name);
    mkdir_private(&target)?;
    match fs::symlink_metadata(&link) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            symlink(&target, &link)?;
            report.repairs.push(Repair::Linked { name: name.into() });
        }
        Err(e) => return Err(e),
        Ok(m) if m.file_type().is_symlink() => {
            if fs::read_link(&link)? != target {
                fs::remove_file(&link)?;
                symlink(&target, &link)?;
                report.repairs.push(Repair::Relinked { name: name.into() });
            }
        }
        Ok(m) if m.is_dir() => {
            let moved = merge_dir(shadow, &link, &target, name, report)?;
            if fs::remove_dir(&link).is_err() {
                // Should be empty after the merge; never delete what is left.
                let backup = backup(shadow, &link, name)?;
                report.repairs.push(Repair::Conflict {
                    name: name.into(),
                    backup,
                });
            }
            symlink(&target, &link)?;
            report.repairs.push(Repair::Merged {
                name: name.into(),
                moved,
            });
        }
        Ok(_) => {
            let backup = backup(shadow, &link, name)?;
            symlink(&target, &link)?;
            report.repairs.push(Repair::Conflict {
                name: name.into(),
                backup,
            });
        }
    }
    Ok(())
}

/// Makes `<shadow>/<name>` a symlink to the file `<shared>/<name>` when the shared file exists.
/// A real file in its place (temp+rename by the harness or an editor) is reconciled: adopted as
/// the shared copy when there is none, dropped when identical, otherwise the newer of the two
/// becomes the shared copy and the older is kept in the conflicts dir.
pub fn ensure_file_link(
    shared: &Path,
    shadow: &Path,
    name: &str,
    report: &mut Report,
) -> io::Result<()> {
    let target = shared.join(name);
    let link = shadow.join(name);
    let target_exists = fs::metadata(&target).map(|m| m.is_file()).unwrap_or(false);
    match fs::symlink_metadata(&link) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if target_exists {
                symlink(&target, &link)?;
                report.repairs.push(Repair::Linked { name: name.into() });
            }
        }
        Err(e) => return Err(e),
        Ok(m) if m.file_type().is_symlink() => {
            if fs::read_link(&link)? != target {
                fs::remove_file(&link)?;
                if target_exists {
                    symlink(&target, &link)?;
                }
                report.repairs.push(Repair::Relinked { name: name.into() });
            }
        }
        Ok(m) if m.is_file() => {
            if !target_exists {
                move_entry(&link, &target)?;
                symlink(&target, &link)?;
                report.repairs.push(Repair::Adopted { name: name.into() });
            } else if same_contents(&link, &target)? {
                fs::remove_file(&link)?;
                symlink(&target, &link)?;
                report.repairs.push(Repair::Relinked { name: name.into() });
            } else {
                let link_newer = m.modified()? > fs::metadata(&target)?.modified()?;
                let backup = if link_newer {
                    let b = backup_copy(shadow, &target, &format!("{name}.shared"))?;
                    // A shared file that is itself a symlink (a dotfiles repo) is written
                    // through: the newer copy goes to the file the link resolves to, so the
                    // user's link survives.
                    let real = fs::canonicalize(&target).unwrap_or_else(|_| target.clone());
                    move_entry(&link, &real)?;
                    b
                } else {
                    backup(shadow, &link, name)?
                };
                symlink(&target, &link)?;
                report.repairs.push(Repair::Conflict {
                    name: name.into(),
                    backup,
                });
            }
        }
        Ok(_) => {
            let backup = backup(shadow, &link, name)?;
            if target_exists {
                symlink(&target, &link)?;
            }
            report.repairs.push(Repair::Conflict {
                name: name.into(),
                backup,
            });
        }
    }
    Ok(())
}

/// The entry names `report` touched, for logs (never contents).
pub fn summary(report: &Report) -> String {
    report
        .repairs
        .iter()
        .map(|r| match r {
            Repair::Linked { name } => format!("linked {name}"),
            Repair::Relinked { name } => format!("relinked {name}"),
            Repair::Merged { name, moved } => format!("merged {name} ({moved} moved)"),
            Repair::Adopted { name } => format!("adopted {name}"),
            Repair::Conflict { name, backup } => {
                format!("conflict {name} -> {}", file_name(backup))
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Homes {
        _dir: tempfile::TempDir,
        shared: PathBuf,
        shadow: PathBuf,
    }

    fn homes() -> Homes {
        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join("shared");
        let shadow = dir.path().join("shadow");
        fs::create_dir_all(&shared).unwrap();
        fs::create_dir_all(&shadow).unwrap();
        Homes {
            _dir: dir,
            shared,
            shadow,
        }
    }

    fn is_link_to(link: &Path, target: &Path) -> bool {
        fs::symlink_metadata(link)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
            && fs::read_link(link).unwrap() == target
    }

    #[test]
    fn layout_checks() {
        let h = homes();
        assert!(check_layout(&h.shared, &h.shadow).is_ok());
        assert!(check_layout(&h.shared, &h.shared).is_err());
        assert!(check_layout(&h.shared, &h.shared.join("x")).is_err());
        assert!(check_layout(&h.shadow.join("x"), &h.shadow).is_err());
        assert!(check_layout(Path::new("rel"), &h.shadow).is_err());
    }

    #[test]
    fn dir_link_created_then_idempotent() {
        let h = homes();
        let mut r = Report::default();
        ensure_dir_link(&h.shared, &h.shadow, "projects", &mut r).unwrap();
        assert_eq!(
            r.repairs,
            vec![Repair::Linked {
                name: "projects".into()
            }]
        );
        assert!(h.shared.join("projects").is_dir());
        assert!(is_link_to(
            &h.shadow.join("projects"),
            &h.shared.join("projects")
        ));
        let mut again = Report::default();
        ensure_dir_link(&h.shared, &h.shadow, "projects", &mut again).unwrap();
        assert!(!again.changed());
    }

    #[test]
    fn wrong_dir_link_is_replaced() {
        let h = homes();
        let elsewhere = h.shadow.join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        symlink(&elsewhere, &h.shadow.join("skills")).unwrap();
        let mut r = Report::default();
        ensure_dir_link(&h.shared, &h.shadow, "skills", &mut r).unwrap();
        assert!(matches!(r.repairs[..], [Repair::Relinked { .. }]));
        assert!(is_link_to(
            &h.shadow.join("skills"),
            &h.shared.join("skills")
        ));
    }

    #[test]
    fn real_dir_is_merged_recursively_with_conflicts_kept() {
        let h = homes();
        // Shared already has a project dir with one transcript.
        let shared_proj = h.shared.join("projects/-work");
        fs::create_dir_all(&shared_proj).unwrap();
        fs::write(shared_proj.join("a.jsonl"), "shared a").unwrap();
        fs::write(shared_proj.join("same.jsonl"), "same").unwrap();
        // The harness created a private projects/ before we linked it.
        let priv_proj = h.shadow.join("projects/-work");
        fs::create_dir_all(&priv_proj).unwrap();
        fs::write(priv_proj.join("b.jsonl"), "private b").unwrap();
        fs::write(priv_proj.join("same.jsonl"), "same").unwrap();
        fs::write(priv_proj.join("a.jsonl"), "private a").unwrap();
        fs::create_dir_all(h.shadow.join("projects/-other")).unwrap();

        let mut r = Report::default();
        ensure_dir_link(&h.shared, &h.shadow, "projects", &mut r).unwrap();
        assert!(is_link_to(
            &h.shadow.join("projects"),
            &h.shared.join("projects")
        ));
        assert_eq!(
            fs::read_to_string(shared_proj.join("b.jsonl")).unwrap(),
            "private b"
        );
        assert_eq!(
            fs::read_to_string(shared_proj.join("a.jsonl")).unwrap(),
            "shared a"
        );
        assert!(h.shared.join("projects/-other").is_dir());
        let conflicts: Vec<_> = r.conflicts().collect();
        assert_eq!(conflicts.len(), 1, "{r:?}");
        assert_eq!(conflicts[0].0, "projects/-work/a.jsonl");
        assert_eq!(fs::read_to_string(conflicts[0].1).unwrap(), "private a");
        assert!(r.repairs.iter().any(|x| matches!(
            x,
            Repair::Merged { name, moved: 2 } if name == "projects"
        )));
    }

    #[test]
    fn file_link_only_when_shared_exists() {
        let h = homes();
        let mut r = Report::default();
        ensure_file_link(&h.shared, &h.shadow, "CLAUDE.md", &mut r).unwrap();
        assert!(!r.changed());
        assert!(fs::symlink_metadata(h.shadow.join("CLAUDE.md")).is_err());
        fs::write(h.shared.join("CLAUDE.md"), "rules").unwrap();
        ensure_file_link(&h.shared, &h.shadow, "CLAUDE.md", &mut r).unwrap();
        assert!(is_link_to(
            &h.shadow.join("CLAUDE.md"),
            &h.shared.join("CLAUDE.md")
        ));
    }

    #[test]
    fn replaced_file_is_adopted_relinked_or_reconciled() {
        let h = homes();
        // No shared copy: the private file becomes shared.
        fs::write(h.shadow.join("keybindings.json"), "{}").unwrap();
        let mut r = Report::default();
        ensure_file_link(&h.shared, &h.shadow, "keybindings.json", &mut r).unwrap();
        assert!(matches!(r.repairs[..], [Repair::Adopted { .. }]));
        assert_eq!(
            fs::read_to_string(h.shared.join("keybindings.json")).unwrap(),
            "{}"
        );

        // Temp+rename with identical contents: just relink.
        fs::write(h.shared.join("settings.json"), "{\"a\":1}").unwrap();
        fs::write(h.shadow.join("settings.json"), "{\"a\":1}").unwrap();
        let mut r = Report::default();
        ensure_file_link(&h.shared, &h.shadow, "settings.json", &mut r).unwrap();
        assert!(matches!(r.repairs[..], [Repair::Relinked { .. }]));

        // Different contents, private copy newer: it wins, the old shared copy is kept.
        fs::remove_file(h.shadow.join("settings.json")).unwrap();
        fs::write(h.shadow.join("settings.json"), "{\"a\":2}").unwrap();
        let old = SystemTime::now() - std::time::Duration::from_secs(3600);
        fs::File::options()
            .write(true)
            .open(h.shared.join("settings.json"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        let mut r = Report::default();
        ensure_file_link(&h.shared, &h.shadow, "settings.json", &mut r).unwrap();
        assert_eq!(
            fs::read_to_string(h.shared.join("settings.json")).unwrap(),
            "{\"a\":2}"
        );
        let (_, backup) = r.conflicts().next().unwrap();
        assert_eq!(fs::read_to_string(backup).unwrap(), "{\"a\":1}");
        assert!(is_link_to(
            &h.shadow.join("settings.json"),
            &h.shared.join("settings.json")
        ));
    }

    #[test]
    fn older_private_file_goes_to_conflicts() {
        let h = homes();
        fs::write(h.shadow.join("CLAUDE.md"), "old private").unwrap();
        let old = SystemTime::now() - std::time::Duration::from_secs(3600);
        fs::File::options()
            .write(true)
            .open(h.shadow.join("CLAUDE.md"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        fs::write(h.shared.join("CLAUDE.md"), "shared").unwrap();
        let mut r = Report::default();
        ensure_file_link(&h.shared, &h.shadow, "CLAUDE.md", &mut r).unwrap();
        assert_eq!(
            fs::read_to_string(h.shared.join("CLAUDE.md")).unwrap(),
            "shared"
        );
        let (_, backup) = r.conflicts().next().unwrap();
        assert_eq!(fs::read_to_string(backup).unwrap(), "old private");
    }

    #[test]
    fn newer_private_file_writes_through_a_symlinked_shared_file() {
        let h = homes();
        let dotfiles = h.shared.parent().unwrap().join("dotfiles");
        fs::create_dir_all(&dotfiles).unwrap();
        fs::write(dotfiles.join("settings.json"), "{\"a\":1}").unwrap();
        let old = SystemTime::now() - std::time::Duration::from_secs(3600);
        fs::File::options()
            .write(true)
            .open(dotfiles.join("settings.json"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        symlink(
            &dotfiles.join("settings.json"),
            &h.shared.join("settings.json"),
        )
        .unwrap();
        fs::write(h.shadow.join("settings.json"), "{\"a\":2}").unwrap();
        let mut r = Report::default();
        ensure_file_link(&h.shared, &h.shadow, "settings.json", &mut r).unwrap();
        assert!(is_link_to(
            &h.shared.join("settings.json"),
            &dotfiles.join("settings.json")
        ));
        assert_eq!(
            fs::read_to_string(dotfiles.join("settings.json")).unwrap(),
            "{\"a\":2}"
        );
        assert!(is_link_to(
            &h.shadow.join("settings.json"),
            &h.shared.join("settings.json")
        ));
    }

    #[test]
    fn file_where_dir_link_belongs_is_backed_up() {
        let h = homes();
        fs::write(h.shadow.join("plugins"), "oops").unwrap();
        let mut r = Report::default();
        ensure_dir_link(&h.shared, &h.shadow, "plugins", &mut r).unwrap();
        assert!(is_link_to(
            &h.shadow.join("plugins"),
            &h.shared.join("plugins")
        ));
        assert_eq!(r.conflicts().count(), 1);
    }
}
