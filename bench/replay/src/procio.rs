//! `/proc/self/io` counters (SPEC §13: "SQLite bytes written via `/proc/self/io`").
//! `write_bytes` counts what this process caused to reach the block layer, so it includes WAL
//! appends and checkpoints but not page-cache churn that never hits storage; `wchar` counts every
//! `write(2)` byte. The budget (§0: ≤ 3 KB written per KB streamed) is checked on `write_bytes`.

use serde::Serialize;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct IoCounters {
    pub wchar: u64,
    pub write_bytes: u64,
    pub cancelled_write_bytes: u64,
}

impl IoCounters {
    pub fn parse(text: &str) -> Option<Self> {
        let mut out = Self::default();
        let mut seen = 0;
        for line in text.lines() {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            let slot = match key.trim() {
                "wchar" => &mut out.wchar,
                "write_bytes" => &mut out.write_bytes,
                "cancelled_write_bytes" => &mut out.cancelled_write_bytes,
                _ => continue,
            };
            *slot = value.trim().parse().ok()?;
            seen += 1;
        }
        (seen == 3).then_some(out)
    }

    /// `None` where the kernel does not expose per-process I/O accounting (macOS, some
    /// containers); the bench then refuses to report a byte count rather than print zero.
    pub fn read_self() -> Option<Self> {
        Self::parse(&std::fs::read_to_string("/proc/self/io").ok()?)
    }

    /// Bytes that actually reached storage between two snapshots. Truncated-before-writeback
    /// bytes are subtracted, matching how `iotop` reports.
    pub fn written_since(&self, before: &Self) -> u64 {
        let w = self.write_bytes.saturating_sub(before.write_bytes);
        let c = self
            .cancelled_write_bytes
            .saturating_sub(before.cancelled_write_bytes);
        w.saturating_sub(c)
    }
}

/// Checks that block-layer accounting actually moves here: an fsynced write in `dir` must show
/// up in `write_bytes`. It does not on tmpfs or where the kernel hides task I/O, and a byte
/// budget measured there would pass vacuously.
pub fn self_test(dir: &std::path::Path) -> Result<(), String> {
    use std::io::Write;
    const PROBE: usize = 256 * 1024;
    let before = IoCounters::read_self().ok_or("readable /proc/self/io")?;
    let mut f = tempfile::tempfile_in(dir).map_err(|e| e.to_string())?;
    f.write_all(&[0x5a; PROBE]).map_err(|e| e.to_string())?;
    f.sync_all().map_err(|e| e.to_string())?;
    let after = IoCounters::read_self().ok_or("readable /proc/self/io")?;
    if after.written_since(&before) < PROBE as u64 {
        return Err(format!(
            "block-layer write accounting in {} (an fsynced {PROBE} B write did not show up in \
             /proc/self/io write_bytes; tmpfs?)",
            dir.display()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "rchar: 4292\nwchar: 1200\nsyscr: 9\nsyscw: 3\nread_bytes: 0\n\
                          write_bytes: 8192\ncancelled_write_bytes: 4096\n";

    #[test]
    fn parses_the_kernel_format() {
        let c = IoCounters::parse(SAMPLE).unwrap();
        assert_eq!(
            c,
            IoCounters {
                wchar: 1200,
                write_bytes: 8192,
                cancelled_write_bytes: 4096
            }
        );
        assert_eq!(c.written_since(&IoCounters::default()), 4096);
        assert_eq!(IoCounters::parse("wchar: 1\n"), None);
        assert_eq!(
            IoCounters::parse("wchar: x\nwrite_bytes: 1\ncancelled_write_bytes: 0"),
            None
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn counts_this_process_writing() {
        use std::io::Write;
        let before = IoCounters::read_self().expect("/proc/self/io");
        let mut f = tempfile::tempfile().unwrap();
        f.write_all(&[7u8; 64 * 1024]).unwrap();
        let after = IoCounters::read_self().unwrap();
        assert!(after.wchar - before.wchar >= 64 * 1024);
    }
}
