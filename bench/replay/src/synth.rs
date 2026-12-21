//! A synthetic long stream: one assistant message of `kb` KiB in `delta`-byte deltas at
//! `rate` bytes per second (recorded cadence; scale it with `--speed`). The checked-in fixtures
//! stream 0.1 to 1.6 KB, which says nothing about the per-KB part of the SQLite budget; this
//! one does. Written as a normal `tandem.adapter.v1` fixture so every target can replay it.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

/// Prose-like text (words from a small vocabulary, a newline every ~12 words) so zstd sees
/// realistic redundancy when the final body goes to a blob.
pub fn prose(len: usize, seed: u64) -> String {
    const WORDS: &[&str] = &[
        "the",
        "daemon",
        "commits",
        "each",
        "batch",
        "writer",
        "thread",
        "page",
        "index",
        "stream",
        "text",
        "client",
        "frame",
        "before",
        "after",
        "returns",
        "error",
        "value",
        "file",
        "function",
        "should",
        "because",
        "which",
        "test",
        "query",
        "row",
        "table",
        "and",
        "of",
        "to",
        "in",
        "a",
        "is",
        "that",
        "for",
        "with",
        "`Store::open`",
        "self",
    ];
    let mut x = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    let mut out = String::with_capacity(len + 16);
    let mut n = 0;
    while out.len() < len {
        x = x
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        out.push_str(WORDS[(x >> 33) as usize % WORDS.len()]);
        n += 1;
        out.push(if n % 12 == 0 { '\n' } else { ' ' });
    }
    out.truncate(len);
    out
}

fn emit(frame: Value, after_ms: u64) -> Value {
    json!({ "type": "emit_inbound", "frame": frame, "after_ms": after_ms })
}

/// The fixture as JSON.
pub fn transcript(kb: usize, rate: u64, delta: usize, seed: u64) -> Value {
    let text = prose(kb * 1024, seed);
    let gap_ms = (delta as f64 * 1000.0 / rate as f64).round() as u64;
    let mut entries = vec![
        json!({ "type": "emit_inbound", "frame": {
            "type": "session_started", "native_session_id": "synthetic-1",
            "model": "fake-large", "caps": { "steer": true, "images": true,
            "modes": ["approval-required", "full-access"] } } }),
        json!({ "type": "expect_outbound", "label": "prompt", "frame": {
            "type": "send_turn", "text": "Write a long answer.", "attachments": [],
            "author": "$any", "cap": "approval-required", "interaction": "default" } }),
        emit(
            json!({ "type": "turn_started", "native_turn_id": "t1" }),
            100,
        ),
        emit(
            json!({ "type": "item_started", "key": "msg-1", "kind": "assistant_message" }),
            400,
        ),
    ];
    for piece in text.as_bytes().chunks(delta) {
        let piece = std::str::from_utf8(piece).expect("prose is ASCII");
        entries.push(emit(
            json!({ "type": "text_delta", "key": "msg-1", "text": piece }),
            gap_ms,
        ));
    }
    entries.push(emit(
        json!({ "type": "item_completed", "key": "msg-1", "status": "completed" }),
        10,
    ));
    entries.push(emit(
        json!({ "type": "turn_completed", "outcome": { "type": "completed" } }),
        5,
    ));
    entries
        .push(json!({ "type": "expect_outbound", "label": "close", "frame": { "type": "close" } }));
    entries.push(json!({ "type": "exit", "status": "success" }));
    json!({
        "harness": "fake",
        "protocol": "tandem.adapter.v1",
        "version": "1",
        "scenario": format!("synthetic {kb} KiB stream at {rate} B/s"),
        "metadata": { "synthetic": true, "generated_by": "bench/replay --synthetic" },
        "entries": entries,
    })
}

/// Writes the fixture into `dir` and returns its path. Variants with different `seed`s stream
/// different text of the same shape.
pub fn write(dir: &Path, kb: usize, rate: u64, delta: usize, seed: u64) -> anyhow::Result<PathBuf> {
    let path = dir.join(format!("synthetic-{kb}k-{rate}bps-v{seed}.json"));
    std::fs::write(
        &path,
        serde_json::to_vec_pretty(&transcript(kb, rate, delta, seed))?,
    )?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_synthetic_stream_is_a_valid_fixture_of_the_requested_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path(), 8, 4000, 40, 1).unwrap();
        let other = write(dir.path(), 8, 4000, 40, 2).unwrap();
        assert_ne!(
            std::fs::read(&path).unwrap(),
            std::fs::read(&other).unwrap()
        );
        let t = crate::harness::load(&path).unwrap();
        let shape = crate::harness::shape(&t);
        assert_eq!(shape.streamed_text_bytes, 8 * 1024);
        // 40-byte deltas at 4 KB/s are 10 ms apart: ~2 s of streaming.
        assert!((2_000..2_700).contains(&shape.nominal_ms), "{shape:?}");
        assert_eq!(crate::daemon::unsupported(&t), None);
    }
}
