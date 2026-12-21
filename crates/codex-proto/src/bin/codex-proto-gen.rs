//! Regenerates `src/gen/v<version>.rs` from a schema bundle.
//!
//! `cargo run -p codex-proto --bin codex-proto-gen -- <schemas.json> <version> <out.rs>`
//! (defaults: the committed 0.173.0 bundle and `src/gen/v0_173.rs`).

use std::path::PathBuf;

fn main() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut args = std::env::args().skip(1);
    let schema = args
        .next()
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("schema/v0_173/codex_app_server_protocol.schemas.json"));
    let version = args.next().unwrap_or_else(|| "0.173.0".into());
    let out = args
        .next()
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("src/gen/v0_173.rs"));
    let text =
        std::fs::read_to_string(&schema).unwrap_or_else(|e| panic!("{}: {e}", schema.display()));
    let bundle: serde_json::Value = serde_json::from_str(&text).expect("schema is JSON");
    let code = codex_proto::generator::generate(&bundle, &version).expect("generate");
    std::fs::write(&out, code).unwrap_or_else(|e| panic!("{}: {e}", out.display()));
    eprintln!("wrote {}", out.display());
}
