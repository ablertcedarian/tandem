//! Write-amplification diagnostics: which tables and indexes the WAL bytes of each commit
//! belong to (SPEC §0 budget: ≤ 3 KB written per KB streamed).
//!
//! Every WAL frame is one page image plus a 24-byte header naming the page number, and the last
//! frame of a transaction carries the database size (its "commit" mark). [`read_wal`] parses
//! the committed frames of a WAL file, checksums included, so it can run against a live store
//! (a frame still being written fails its checksum and ends the log). [`page_map`] asks
//! `dbstat` which b-tree owns every page, and [`attribute`] joins the two.
//!
//! Ownership is read after the frames were written, so a page that changed hands in between
//! (a chunk page freed and reused by an index) is charged to its new owner. Each frame's own
//! page-type byte is checked against the owner's kind (table or index b-tree) and disagreements
//! are counted in [`Attribution::mismatched`], which bounds that error. Pages on the freelist
//! when the map was read show up as [`FREE`].
//!
//! Diagnostics only: nothing on the commit path calls this module.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{self, Read};
use std::path::Path;

use rusqlite::Connection;

use crate::StoreError;

/// Bytes of a WAL file header and of each frame header.
pub const WAL_HEADER: u64 = 32;
pub const FRAME_HEADER: u64 = 24;

/// Owner name of a page that no b-tree holds (freed by the time the map was read).
pub const FREE: &str = "<free>";

/// One committed WAL frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalFrame {
    pub pgno: u32,
    /// The last frame of its transaction.
    pub commit: bool,
    /// B-tree page type byte of the image (0x02/0x05 interior index/table, 0x0a/0x0d leaf
    /// index/table; anything else for overflow, freelist and pointer pages).
    pub page_type: u8,
}

/// The committed frames of a WAL file, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalLog {
    pub page_size: u32,
    /// Salts from the header; they change every time the WAL restarts from its first frame.
    pub salt: [u32; 2],
    pub frames: Vec<WalFrame>,
}

impl WalLog {
    /// Bytes the frames took in the WAL file, headers included.
    pub fn frame_bytes(&self, frames: usize) -> u64 {
        frames as u64 * (FRAME_HEADER + u64::from(self.page_size))
    }

    /// Frames grouped per transaction (each slice ends with its commit frame).
    pub fn commits(&self) -> impl Iterator<Item = &[WalFrame]> {
        self.frames.split_inclusive(|f| f.commit)
    }
}

/// Parses the committed frames of the WAL at `path`. `Ok(None)` when there is no WAL or it
/// holds no header yet.
pub fn read_wal(path: &Path) -> io::Result<Option<WalLog>> {
    let mut bytes = Vec::new();
    match std::fs::File::open(path) {
        Ok(mut f) => f.read_to_end(&mut bytes)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    Ok(parse_wal(&bytes))
}

fn be(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// The WAL checksum (sqlite `walChecksumBytes`): pairs of 32-bit words in the byte order the
/// magic number names, folded into two running sums.
fn checksum(big_endian: bool, data: &[u8], mut s: [u32; 2]) -> [u32; 2] {
    for pair in data.as_chunks::<8>().0 {
        let word = |at: usize| {
            let w = [pair[at], pair[at + 1], pair[at + 2], pair[at + 3]];
            if big_endian {
                u32::from_be_bytes(w)
            } else {
                u32::from_le_bytes(w)
            }
        };
        s[0] = s[0].wrapping_add(word(0)).wrapping_add(s[1]);
        s[1] = s[1].wrapping_add(word(4)).wrapping_add(s[0]);
    }
    s
}

fn parse_wal(b: &[u8]) -> Option<WalLog> {
    if b.len() < WAL_HEADER as usize {
        return None;
    }
    let big_endian = match be(b, 0) {
        0x377f_0682 => false,
        0x377f_0683 => true,
        _ => return None,
    };
    let page_size = be(b, 8);
    let salt = [be(b, 16), be(b, 20)];
    let mut sum = checksum(big_endian, &b[..24], [0, 0]);
    if sum != [be(b, 24), be(b, 28)] {
        return None;
    }
    let frame_len = FRAME_HEADER as usize + page_size as usize;
    let mut frames = Vec::new();
    let mut committed = 0;
    let mut at = WAL_HEADER as usize;
    while at + frame_len <= b.len() {
        let h = &b[at..at + FRAME_HEADER as usize];
        if [be(h, 8), be(h, 12)] != salt {
            break;
        }
        let page = &b[at + FRAME_HEADER as usize..at + frame_len];
        sum = checksum(big_endian, &h[..8], sum);
        sum = checksum(big_endian, page, sum);
        if sum != [be(h, 16), be(h, 20)] {
            break;
        }
        let pgno = be(h, 0);
        let commit = be(h, 4) != 0;
        // Page 1 starts with the 100-byte database header.
        let page_type = page[if pgno == 1 { 100 } else { 0 }];
        frames.push(WalFrame {
            pgno,
            commit,
            page_type,
        });
        if commit {
            committed = frames.len();
        }
        at += frame_len;
    }
    frames.truncate(committed);
    Some(WalLog {
        page_size,
        salt,
        frames,
    })
}

/// Whether a b-tree stores rows by rowid (table pages) or by key (index pages; `WITHOUT ROWID`
/// tables are index b-trees).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BtreeKind {
    Table,
    Index,
}

/// Which b-tree owns each page, as of the snapshot `page_map` read.
#[derive(Debug, Clone, Default)]
pub struct PageMap {
    owners: HashMap<u32, (String, bool)>,
    kinds: HashMap<String, BtreeKind>,
}

impl PageMap {
    /// Owner of `pgno`, or [`FREE`].
    pub fn owner(&self, pgno: u32) -> &str {
        self.owners.get(&pgno).map_or(FREE, |(n, _)| n.as_str())
    }

    pub fn kind(&self, name: &str) -> Option<BtreeKind> {
        self.kinds.get(name).copied()
    }

    /// Pages each b-tree holds.
    pub fn sizes(&self) -> BTreeMap<String, u64> {
        let mut out = BTreeMap::new();
        for (name, _) in self.owners.values() {
            *out.entry(name.clone()).or_default() += 1;
        }
        out
    }

    /// Whether a frame's page-type byte contradicts its owner's b-tree kind.
    fn contradicts(&self, f: &WalFrame) -> bool {
        let Some((name, overflow)) = self.owners.get(&f.pgno) else {
            return false;
        };
        let found = match f.page_type {
            0x05 | 0x0d => BtreeKind::Table,
            0x02 | 0x0a => BtreeKind::Index,
            _ => return !overflow && f.pgno != 1,
        };
        !overflow && self.kind(name).is_some_and(|k| k != found)
    }
}

/// Reads every page's owner from `dbstat` on `conn` (a snapshot of the latest commit).
pub fn page_map(conn: &Connection) -> Result<PageMap, StoreError> {
    let mut map = PageMap::default();
    let mut stmt = conn.prepare("SELECT type, name, sql FROM sqlite_schema")?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let ty: String = r.get(0)?;
        let name: String = r.get(1)?;
        let sql: Option<String> = r.get(2)?;
        let without_rowid = sql
            .as_deref()
            .is_some_and(|s| s.to_ascii_uppercase().contains("WITHOUT ROWID"));
        let kind = match ty.as_str() {
            "table" if !without_rowid => BtreeKind::Table,
            "table" | "index" => BtreeKind::Index,
            _ => continue,
        };
        map.kinds.insert(name, kind);
    }
    map.kinds.insert("sqlite_schema".into(), BtreeKind::Table);
    let mut stmt = conn.prepare("SELECT name, pageno, pagetype FROM dbstat")?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let name: String = r.get(0)?;
        let pgno: u32 = r.get(1)?;
        let ty: Option<String> = r.get(2)?;
        map.owners
            .insert(pgno, (name, ty.as_deref() == Some("overflow")));
    }
    Ok(map)
}

/// Frames and distinct pages charged to one b-tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BtreeWrites {
    /// WAL frames (each a page image): what the WAL itself costs.
    pub frames: u64,
    /// Distinct pages: what one checkpoint at the end copies to the main file.
    pub pages: u64,
}

/// One transaction's frames per b-tree.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CommitShape {
    pub frames: u64,
    pub by_btree: BTreeMap<String, u64>,
}

impl CommitShape {
    /// The b-trees this commit touched, joined with `+`: a label for grouping commits.
    pub fn label(&self) -> String {
        self.by_btree
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("+")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Attribution {
    pub commits: Vec<CommitShape>,
    pub by_btree: BTreeMap<String, BtreeWrites>,
    pub frames: u64,
    pub distinct_pages: u64,
    /// Frames whose page type contradicts the owner `map` names (the page changed hands).
    pub mismatched: u64,
}

/// Charges `frames` (whole transactions) to the b-trees `map` names.
pub fn attribute(frames: &[WalFrame], map: &PageMap) -> Attribution {
    let mut out = Attribution::default();
    let mut distinct: BTreeMap<String, BTreeSet<u32>> = BTreeMap::new();
    for commit in frames.split_inclusive(|f| f.commit) {
        let mut shape = CommitShape::default();
        for f in commit {
            let owner = map.owner(f.pgno).to_owned();
            shape.frames += 1;
            *shape.by_btree.entry(owner.clone()).or_default() += 1;
            out.by_btree.entry(owner.clone()).or_default().frames += 1;
            distinct.entry(owner).or_default().insert(f.pgno);
            out.mismatched += u64::from(map.contradicts(f));
        }
        out.frames += shape.frames;
        out.commits.push(shape);
    }
    for (name, pages) in distinct {
        out.by_btree.entry(name).or_default().pages = pages.len() as u64;
    }
    let all: BTreeSet<u32> = frames.iter().map(|f| f.pgno).collect();
    out.distinct_pages = all.len() as u64;
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wal_path(db: &Path) -> std::path::PathBuf {
        let mut p = db.as_os_str().to_owned();
        p.push("-wal");
        p.into()
    }

    fn open(db: &Path) -> Connection {
        let c = Connection::open(db).unwrap();
        c.pragma_update(None, "journal_mode", "WAL").unwrap();
        c.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        c
    }

    #[test]
    fn frames_are_charged_to_the_btrees_a_commit_touched() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.db");
        let c = open(&db);
        c.execute_batch(
            "CREATE TABLE a(id INTEGER PRIMARY KEY, v TEXT);
             CREATE INDEX a_v ON a(v);
             CREATE TABLE b(k BLOB PRIMARY KEY, v TEXT) WITHOUT ROWID;",
        )
        .unwrap();
        c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)").unwrap();

        c.execute("INSERT INTO a(v) VALUES ('x')", []).unwrap();
        c.execute("INSERT INTO b VALUES (x'01', 'y')", []).unwrap();
        // A 3-page value spills into overflow pages, still charged to `a`.
        c.execute("INSERT INTO a(v) VALUES (?1)", ["z".repeat(10_000)])
            .unwrap();

        let log = read_wal(&wal_path(&db)).unwrap().unwrap();
        assert_eq!(log.page_size, 4096);
        assert_eq!(log.commits().count(), 3);
        let map = page_map(&c).unwrap();
        assert_eq!(map.kind("b"), Some(BtreeKind::Index));
        assert_eq!(map.kind("a"), Some(BtreeKind::Table));
        let at = attribute(&log.frames, &map);
        assert_eq!(at.commits[0].label(), "a+a_v");
        assert_eq!(at.commits[1].label(), "b");
        assert!(at.commits[2].by_btree["a"] >= 3, "{:?}", at.commits[2]);
        assert_eq!(at.frames, log.frames.len() as u64);
        assert_eq!(at.mismatched, 0);
        // `a` was written by two commits but its leaf is one page.
        assert!(at.by_btree["a"].frames > at.by_btree["a"].pages);
    }

    #[test]
    fn an_unfinished_transaction_and_stale_frames_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.db");
        let c = open(&db);
        c.execute_batch("CREATE TABLE a(id INTEGER PRIMARY KEY, v TEXT)")
            .unwrap();
        for i in 0..5 {
            c.execute("INSERT INTO a(v) VALUES (?1)", [i.to_string()])
                .unwrap();
        }
        let full = std::fs::read(wal_path(&db)).unwrap();
        let log = parse_wal(&full).unwrap();
        assert_eq!(log.commits().count(), 6);

        // Cut mid-frame: the last transaction is incomplete and dropped.
        let cut = parse_wal(&full[..full.len() - 100]).unwrap();
        assert_eq!(cut.commits().count(), 5);
        // A corrupted page fails its checksum; nothing after it counts.
        let mut bad = full.clone();
        let second = (WAL_HEADER + FRAME_HEADER + 4096 + FRAME_HEADER + 10) as usize;
        bad[second] ^= 0xff;
        assert!(parse_wal(&bad).unwrap().frames.len() <= 1);

        // After a checkpoint the next commit restarts the WAL with new salts; the old frames
        // left behind it no longer count.
        c.execute_batch("PRAGMA wal_checkpoint(PASSIVE)").unwrap();
        c.execute("INSERT INTO a(v) VALUES ('new')", []).unwrap();
        let restarted = read_wal(&wal_path(&db)).unwrap().unwrap();
        assert_ne!(restarted.salt, log.salt);
        assert_eq!(restarted.commits().count(), 1);
    }

    #[test]
    fn missing_or_empty_wal_reads_as_none() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_wal(&dir.path().join("nope-wal")).unwrap(), None);
        assert_eq!(parse_wal(&[0; 10]), None);
    }
}
