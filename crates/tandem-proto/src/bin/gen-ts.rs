//! Writes the generated TypeScript catalog to `apps/ui/src/gen/proto.ts`.

use std::path::PathBuf;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let out = root.join(tandem_proto::ts::TS_OUT);
    std::fs::create_dir_all(out.parent().ok_or("no parent dir")?)?;
    std::fs::write(&out, tandem_proto::ts::export()?)?;
    println!("wrote {}", out.display());
    Ok(())
}
