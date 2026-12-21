//! The browser's zstd decoder (`apps/ui/src/protocol/zstd.ts`, fzstd) is checked against frames
//! this crate's streaming encoder produced: one context, flushed per frame, as the daemon sends
//! them (M5-INTERFACES §1.1). `TANDEM_BLESS=1` rewrites the fixture; otherwise the test checks
//! that the stored fixture still decodes with this crate's decoder (the format is stable; the
//! exact bytes may differ between zstd versions, so they are not compared).

use data_encoding::BASE64;
use tandem_wire::zstd_ctx::{DEFAULT_LEVEL, ZstdDecoder, ZstdEncoder};

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../apps/ui/src/protocol/fixtures/zstd-stream.json"
);

fn plains() -> Vec<Vec<u8>> {
    let event = |i: usize| {
        format!(
            "\u{1}{{\"type\":\"event\",\"thread_id\":\"01JD2Z8Q4M5N6P7R8S9T0V1W2X\",\"seq\":{i},\"event\":{{\"type\":\"item.delta\",\"text\":\"streamed token number {i} of the turn\"}}}}"
        )
        .into_bytes()
    };
    let mut v = vec![b"\x01{\"type\":\"ok\",\"id\":1}".to_vec()];
    v.extend((0..20).map(event));
    // A near-full frame that refers back to earlier frames.
    let mut big = Vec::new();
    while big.len() < 16_000 {
        big.extend_from_slice(&event(big.len()));
    }
    big.truncate(16_000);
    v.push(big);
    v.push(event(7));
    v
}

#[test]
fn zstd_stream_fixture_decodes() {
    if std::env::var_os("TANDEM_BLESS").is_some() {
        let mut enc = ZstdEncoder::new(DEFAULT_LEVEL).unwrap();
        let frames: Vec<serde_json::Value> = plains()
            .iter()
            .map(|p| {
                let mut out = Vec::new();
                enc.compress(p, &mut out).unwrap();
                serde_json::json!({ "plain": BASE64.encode(p), "compressed": BASE64.encode(&out) })
            })
            .collect();
        let text = serde_json::to_string_pretty(&serde_json::json!({ "frames": frames })).unwrap();
        std::fs::write(FIXTURE, text + "\n").unwrap();
    }
    let text = std::fs::read_to_string(FIXTURE).expect("fixture (TANDEM_BLESS=1 writes it)");
    let v: serde_json::Value = serde_json::from_str(&text).unwrap();
    let frames = v["frames"].as_array().unwrap();
    assert_eq!(frames.len(), plains().len(), "fixture is stale");
    let mut dec = ZstdDecoder::new().unwrap();
    for (f, want) in frames.iter().zip(plains()) {
        let c = BASE64
            .decode(f["compressed"].as_str().unwrap().as_bytes())
            .unwrap();
        let mut out = Vec::new();
        dec.decompress(&c, &mut out, 16 * 1024).unwrap();
        assert_eq!(out, want);
        assert_eq!(
            BASE64
                .decode(f["plain"].as_str().unwrap().as_bytes())
                .unwrap(),
            want
        );
    }
}
