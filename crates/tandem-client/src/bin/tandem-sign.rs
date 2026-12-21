//! `tandem-sign`: minisign keys and signatures for the daemon binaries the desktop app uploads.
//!
//! ```text
//! tandem-sign keygen <secret-key-path> <public-key-path>
//! tandem-sign sign <secret-key-path> <file> <version> <target>   # writes <file>.minisig
//! tandem-sign verify <public-key-path> <file>                    # reads <file>.minisig
//! tandem-sign pubkey <secret-key-path>                           # prints its public key
//! tandem-sign pinned                                             # the key this build pins
//! ```
//!
//! Keys are unencrypted minisign boxes, so they belong in a 0600 file outside the repository
//! (the dev key) or in the release machine's keychain (see docs/DESKTOP-RELEASE.md). The secret
//! key is never printed.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let r = match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["keygen", sk, pk] => keygen(sk, pk),
        ["sign", sk, file, version, target] => sign(sk, file, version, target),
        ["verify", pk, file] => verify(pk, file),
        ["pubkey", sk] => pubkey(sk),
        ["pinned"] => Ok(format!(
            "{} {}",
            tandem_client::sign::PINNED_PUBLIC_KEY.trim(),
            tandem_client::sign::PINNED_KEY_SOURCE
        )),
        _ => Err("usage: tandem-sign keygen <sk> <pk> | sign <sk> <file> <version> <target> | verify <pk> <file> | pubkey <sk> | pinned".into()),
    };
    match r {
        Ok(msg) => {
            println!("{msg}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("tandem-sign: {e}");
            ExitCode::FAILURE
        }
    }
}

fn keygen(sk_path: &str, pk_path: &str) -> Result<String, String> {
    let (sk, pk) = tandem_client::sign::generate_keypair()?;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(sk_path)
        .map_err(|e| format!("{sk_path}: {e}"))?;
    f.write_all(sk.as_bytes()).map_err(|e| e.to_string())?;
    std::fs::write(pk_path, format!("{pk}\n")).map_err(|e| format!("{pk_path}: {e}"))?;
    Ok(format!("public key {pk} written to {pk_path}"))
}

fn pubkey(sk_path: &str) -> Result<String, String> {
    let sk = std::fs::read_to_string(sk_path).map_err(|e| format!("{sk_path}: {e}"))?;
    tandem_client::sign::public_key_of(&sk)
}

fn sign(sk_path: &str, file: &str, version: &str, target: &str) -> Result<String, String> {
    let sk = std::fs::read_to_string(sk_path).map_err(|e| format!("{sk_path}: {e}"))?;
    let bin = std::fs::read(file).map_err(|e| format!("{file}: {e}"))?;
    let sig = tandem_client::sign::sign(&sk, &bin, version, target)?;
    let out = format!("{file}.minisig");
    std::fs::write(&out, sig).map_err(|e| format!("{out}: {e}"))?;
    Ok(format!("signed {file} -> {out}"))
}

fn verify(pk_path: &str, file: &str) -> Result<String, String> {
    let pk = std::fs::read_to_string(pk_path).map_err(|e| format!("{pk_path}: {e}"))?;
    let bin = std::fs::read(file).map_err(|e| format!("{file}: {e}"))?;
    let sig_path = format!("{file}.minisig");
    let sig = std::fs::read_to_string(&sig_path).map_err(|e| format!("{sig_path}: {e}"))?;
    let a = tandem_client::sign::verify(&pk, &bin, &sig).map_err(|e| e.to_string())?;
    Ok(format!(
        "ok: tandemd {} for {} (sha256 {})",
        a.version, a.target, a.sha256
    ))
}
