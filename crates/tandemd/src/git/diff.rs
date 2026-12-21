//! Diffs with hunks computed in the daemon (SPEC §8), so clients render without a git of their
//! own and phones get a bounded payload.
//!
//! Three git outputs are combined per diff: `--raw -z` (status, paths, modes), `--numstat -z`
//! (counts, binary detection) and the patch (hunks). All three come from the same diff queue in
//! the same order, so the patch is split at each `diff --git` header and matched by position;
//! paths are never parsed out of the patch text, which quotes unusual names.
//! Ported from T3's `apps/server/src/checkpointing/Diffs.ts` (numstat parsing) and
//! `CheckpointDiffQuery.ts` (patch limits); hunk parsing is new.

use tandem_proto::{DiffLine, DiffLineKind, FileDiff, FileStatus, Hunk};
use tokio::time::Instant;

use super::cmd::{Git, GitError, Overflow};

/// Patch bytes collected per diff; files past it keep their counts but lose their hunks.
pub const PATCH_MAX_BYTES: usize = 8 * 1024 * 1024;
/// Lines kept per file before its hunks are cut (the counts stay exact).
pub const FILE_MAX_LINES: usize = 20_000;
/// Files listed per diff.
pub const MAX_FILES: usize = 5_000;
/// Mode of a gitlink (submodule commit) entry.
pub const GITLINK_MODE: &str = "160000";

/// One entry of `git diff --raw -z`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawEntry {
    pub old_mode: String,
    pub new_mode: String,
    pub old_oid: String,
    pub new_oid: String,
    /// `A`, `M`, `D`, `R`, `C`, `T`.
    pub status: char,
    pub path: String,
    pub old_path: Option<String>,
}

impl RawEntry {
    pub fn is_gitlink(&self) -> bool {
        self.old_mode == GITLINK_MODE || self.new_mode == GITLINK_MODE
    }
}

/// Parses `git diff --raw -z` (records `:old new oid oid status\0path\0[path\0]`).
pub fn parse_raw(bytes: &[u8]) -> Vec<RawEntry> {
    let fields: Vec<&[u8]> = bytes.split(|b| *b == 0).collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < fields.len() {
        let head = String::from_utf8_lossy(fields[i]);
        i += 1;
        let Some(head) = head.strip_prefix(':') else {
            continue;
        };
        let parts: Vec<&str> = head.split(' ').collect();
        if parts.len() < 5 {
            continue;
        }
        let status = parts[4].chars().next().unwrap_or('M');
        let take = |i: &mut usize| -> String {
            let s = fields
                .get(*i)
                .map(|f| String::from_utf8_lossy(f).into_owned())
                .unwrap_or_default();
            *i += 1;
            s
        };
        let (path, old_path) = if matches!(status, 'R' | 'C') {
            let old = take(&mut i);
            (take(&mut i), Some(old))
        } else {
            (take(&mut i), None)
        };
        out.push(RawEntry {
            old_mode: parts[0].to_owned(),
            new_mode: parts[1].to_owned(),
            old_oid: parts[2].to_owned(),
            new_oid: parts[3].to_owned(),
            status,
            path,
            old_path,
        });
    }
    out
}

/// `(additions, deletions)` per file; `None` counts mean binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NumStat {
    pub path: String,
    pub counts: Option<(u32, u32)>,
}

/// Parses `git diff --numstat -z` (T3 `Diffs.ts:parseTurnDiffFilesFromNumstat`: a rename has an
/// empty path field followed by the old and new paths).
pub fn parse_numstat(bytes: &[u8]) -> Vec<NumStat> {
    let fields: Vec<&[u8]> = bytes.split(|b| *b == 0).collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < fields.len() {
        let rec = String::from_utf8_lossy(fields[i]).into_owned();
        i += 1;
        let mut parts = rec.splitn(3, '\t');
        let (Some(a), Some(d), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let path = if path.is_empty() {
            // Rename: old path, new path follow as their own fields.
            i += 2;
            fields
                .get(i - 1)
                .map(|f| String::from_utf8_lossy(f).into_owned())
                .unwrap_or_default()
        } else {
            path.to_owned()
        };
        let counts = match (a.parse::<u32>(), d.parse::<u32>()) {
            (Ok(a), Ok(d)) => Some((a, d)),
            _ => None,
        };
        out.push(NumStat { path, counts });
    }
    out
}

/// Splits a patch into per-file sections at `diff --git ` headers.
pub fn split_patch(patch: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut at = 0;
    for line in patch.split_inclusive(|b| *b == b'\n') {
        if line.starts_with(b"diff --git ") {
            starts.push(at);
        }
        at += line.len();
    }
    let mut out = Vec::with_capacity(starts.len());
    for (k, s) in starts.iter().enumerate() {
        let end = starts.get(k + 1).copied().unwrap_or(patch.len());
        out.push(&patch[*s..end]);
    }
    out
}

/// Hunks of one file section, plus whether git called it binary and whether lines were cut.
pub fn parse_section(section: &[u8], max_lines: usize) -> (Vec<Hunk>, bool, bool) {
    let mut hunks: Vec<Hunk> = Vec::new();
    let mut binary = false;
    let mut lines = 0usize;
    let mut cut = false;
    for raw in section.split(|b| *b == b'\n') {
        if let Some(rest) = raw.strip_prefix(b"@@ ") {
            if lines >= max_lines {
                cut = true;
                break;
            }
            if let Some(h) = parse_hunk_header(rest) {
                hunks.push(h);
            }
            continue;
        }
        let Some(hunk) = hunks.last_mut() else {
            if raw.starts_with(b"Binary files ") || raw.starts_with(b"GIT binary patch") {
                binary = true;
            }
            continue;
        };
        let (kind, text) = match raw.first() {
            Some(b' ') => (DiffLineKind::Context, &raw[1..]),
            Some(b'+') => (DiffLineKind::Add, &raw[1..]),
            Some(b'-') => (DiffLineKind::Remove, &raw[1..]),
            // "\ No newline at end of file" and the empty tail.
            _ => continue,
        };
        if lines >= max_lines {
            cut = true;
            break;
        }
        lines += 1;
        hunk.lines.push(DiffLine {
            kind,
            text: String::from_utf8_lossy(text).into_owned(),
        });
    }
    (hunks, binary, cut)
}

/// `-a,b +c,d @@ header` (the leading `@@ ` already stripped).
fn parse_hunk_header(rest: &[u8]) -> Option<Hunk> {
    let rest = String::from_utf8_lossy(rest);
    let (ranges, header) = rest.split_once(" @@")?;
    let mut it = ranges.split(' ');
    let old = it.next()?.strip_prefix('-')?;
    let new = it.next()?.strip_prefix('+')?;
    let range = |s: &str| -> Option<(u32, u32)> {
        match s.split_once(',') {
            Some((a, b)) => Some((a.parse().ok()?, b.parse().ok()?)),
            None => Some((s.parse().ok()?, 1)),
        }
    };
    let (old_start, old_lines) = range(old)?;
    let (new_start, new_lines) = range(new)?;
    Some(Hunk {
        old_start,
        old_lines,
        new_start,
        new_lines,
        header: header.trim_start().to_owned(),
        lines: Vec::new(),
    })
}

fn status_of(e: &RawEntry) -> FileStatus {
    match e.status {
        'A' | 'C' => FileStatus::Added,
        'D' => FileStatus::Deleted,
        'R' => FileStatus::Renamed,
        _ => FileStatus::Modified,
    }
}

/// Options shared by the three diff invocations.
fn diff_args(from: &str, to: &str) -> Vec<String> {
    vec![
        "-c".into(),
        "diff.relative=false".into(),
        "-c".into(),
        "diff.noprefix=false".into(),
        "-c".into(),
        "diff.mnemonicPrefix=false".into(),
        "-c".into(),
        "diff.suppressBlankEmpty=false".into(),
        "-c".into(),
        "core.quotePath=false".into(),
        "diff".into(),
        "--no-color".into(),
        "--no-ext-diff".into(),
        "--no-textconv".into(),
        "--submodule=short".into(),
        "-M".into(),
        from.into(),
        to.into(),
    ]
}

/// The complete file diff between two tree-ish revisions, limited to `paths` when given
/// (repository-relative; an empty list means an empty diff).
pub async fn diff_trees(
    git: &Git,
    cwd: &std::path::Path,
    from: &str,
    to: &str,
    paths: Option<&[String]>,
    deadline: Option<Instant>,
) -> Result<(Vec<FileDiff>, bool), GitError> {
    if paths.is_some_and(<[String]>::is_empty) {
        return Ok((Vec::new(), false));
    }
    let pathspec: Vec<String> = match paths {
        Some(p) => std::iter::once("--".to_owned())
            .chain(p.iter().map(|p| format!(":(top,literal){p}")))
            .collect(),
        None => Vec::new(),
    };
    let base = diff_args(from, to);
    let raw = git
        .cmd(cwd)
        .args(&base)
        .args(["--raw", "-z"])
        .args(&pathspec)
        .deadline(deadline)
        .run()
        .await?;
    let numstat = git
        .cmd(cwd)
        .args(&base)
        .args(["--numstat", "-z"])
        .args(&pathspec)
        .deadline(deadline)
        .run()
        .await?;
    let patch = git
        .cmd(cwd)
        .args(&base)
        .args(["--patch", "--src-prefix=a/", "--dst-prefix=b/"])
        .args(&pathspec)
        .max_output(PATCH_MAX_BYTES, Overflow::Truncate)
        .deadline(deadline)
        .run()
        .await?;
    let entries = parse_raw(&raw.stdout);
    let stats = parse_numstat(&numstat.stdout);
    let sections = split_patch(&patch.stdout);
    let mut truncated = patch.truncated || entries.len() > MAX_FILES;
    let complete_sections = if patch.truncated {
        // The last section may be cut mid-hunk.
        sections.len().saturating_sub(1)
    } else {
        sections.len()
    };
    let mut files = Vec::with_capacity(entries.len().min(MAX_FILES));
    for (k, e) in entries.iter().take(MAX_FILES).enumerate() {
        let counts = stats.get(k).filter(|s| s.path == e.path).map(|s| s.counts);
        let (hunks, git_binary, cut) = match sections.get(k) {
            Some(s) if k < complete_sections => parse_section(s, FILE_MAX_LINES),
            _ => (Vec::new(), false, false),
        };
        truncated |= cut;
        let binary = git_binary || matches!(counts, Some(None));
        let (additions, deletions) = counts.flatten().unwrap_or((0, 0));
        files.push(FileDiff {
            path: e.path.clone(),
            old_path: e.old_path.clone(),
            status: status_of(e),
            additions,
            deletions,
            binary,
            hunks: if binary { Vec::new() } else { hunks },
        });
    }
    Ok((files, truncated))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_records_with_renames() {
        let raw = b":100644 100644 aaa bbb M\0src/a.rs\0:000000 100644 000 ccc A\0new file\0:100644 100644 ddd ddd R100\0old.txt\0new.txt\0";
        let e = parse_raw(raw);
        assert_eq!(e.len(), 3);
        assert_eq!(e[0].status, 'M');
        assert_eq!(e[0].path, "src/a.rs");
        assert_eq!(e[1].path, "new file");
        assert_eq!(e[2].status, 'R');
        assert_eq!(e[2].path, "new.txt");
        assert_eq!(e[2].old_path.as_deref(), Some("old.txt"));
    }

    #[test]
    fn numstat_binary_and_renames() {
        let raw = b"3\t1\tsrc/a.rs\0-\t-\timg.png\0\x30\t0\t\0old.txt\0new.txt\0";
        let s = parse_numstat(raw);
        assert_eq!(s.len(), 3);
        assert_eq!(s[0].counts, Some((3, 1)));
        assert_eq!(s[1].counts, None);
        assert_eq!(s[2].path, "new.txt");
        assert_eq!(s[2].counts, Some((0, 0)));
    }

    #[test]
    fn hunks_from_a_section() {
        let section = b"diff --git a/f b/f\nindex 1..2 100644\n--- a/f\n+++ b/f\n@@ -1,2 +1,3 @@ fn main()\n a\n-b\n+c\n+d\n\\ No newline at end of file\n@@ -10 +11 @@\n-x\n+y\n";
        let (h, binary, cut) = parse_section(section, 100);
        assert!(!binary && !cut);
        assert_eq!(h.len(), 2);
        assert_eq!(
            (
                h[0].old_start,
                h[0].old_lines,
                h[0].new_start,
                h[0].new_lines
            ),
            (1, 2, 1, 3)
        );
        assert_eq!(h[0].header, "fn main()");
        let kinds: Vec<_> = h[0].lines.iter().map(|l| l.kind).collect();
        assert_eq!(
            kinds,
            [
                DiffLineKind::Context,
                DiffLineKind::Remove,
                DiffLineKind::Add,
                DiffLineKind::Add
            ]
        );
        assert_eq!((h[1].old_lines, h[1].new_lines), (1, 1));
        let (_, _, cut) = parse_section(section, 3);
        assert!(cut, "line cap marks the file cut");
    }

    #[test]
    fn binary_section() {
        let s = b"diff --git a/i b/i\nindex 1..2\nBinary files a/i and b/i differ\n";
        let (h, binary, _) = parse_section(s, 10);
        assert!(binary && h.is_empty());
    }

    #[test]
    fn sections_split_at_headers() {
        let p =
            b"diff --git a/x b/x\n@@ -1 +1 @@\n-a\n+b\ndiff --git a/y b/y\nnew file mode 100644\n";
        let s = split_patch(p);
        assert_eq!(s.len(), 2);
        assert!(s[1].starts_with(b"diff --git a/y"));
    }
}
