//! tandem client core (SPEC §9, §12): everything the desktop shell does below the webview.
//!
//! - [`ssh`] — system OpenSSH: `ssh -G`, the ControlMaster supervisor, port forwards
//! - [`askpass`] — the askpass server the `tandem-askpass` sidecar talks to
//! - [`bootstrap`] — remote probe, signed `tandemd` upload, `tandemd attach --stdio`
//! - [`sign`] — minisign verification of the bundled daemon binaries
//! - [`link`] — L2 driver that hands L3 payloads up in one batch per frame
//! - [`client`] — typed L3 client and the reconnecting [`client::Session`]
//! - [`env`] — one SSH environment end to end (connect, attach, reconnect)
//! - [`relay`] — relay + Noise transport for phones, guests and remote daemons (M5)
//! - [`routes`] — one daemon over several routes (direct LAN/Tailscale, relay), racing and fallback
//! - [`netwatch`] — network-change detection (re-race routes when the phone changes networks)
//! - [`web`] — installs the bundled phone web app into a remote daemon's home

pub mod askpass;
pub mod bootstrap;
pub mod client;
pub mod env;
pub mod link;
pub mod netwatch;
pub mod relay;
pub mod routes;
pub mod sign;
pub mod ssh;
pub mod web;

/// Lowercase hex.
pub fn hex(bytes: &[u8]) -> String {
    data_encoding::HEXLOWER.encode(bytes)
}

/// Quotes `s` for a POSIX shell (single quotes; embedded quotes as `'\''`).
pub fn sh_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if c == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

/// 32 random bytes from the OS, hex encoded.
pub fn random_token() -> std::io::Result<String> {
    use std::io::Read;
    let mut b = [0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut b)?;
    Ok(hex(&b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting_survives_a_shell() {
        for s in [
            "plain",
            "it's",
            "a b\tc",
            "$(rm -rf /)",
            "'",
            "",
            "back\\slash\n",
        ] {
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg(format!("printf %s {}", sh_quote(s)))
                .output()
                .unwrap();
            assert_eq!(String::from_utf8(out.stdout).unwrap(), s);
        }
    }

    #[test]
    fn tokens_are_random_hex() {
        let a = random_token().unwrap();
        let b = random_token().unwrap();
        assert_eq!(a.len(), 64);
        assert_ne!(a, b);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()));
    }
}
