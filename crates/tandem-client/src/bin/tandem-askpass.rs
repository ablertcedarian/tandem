//! `SSH_ASKPASS` helper (SPEC §9): ssh runs it with the prompt as its only argument; it asks the
//! desktop app over the per-launch socket and prints the answer on stdout. A cancelled prompt
//! exits 1, which ssh treats as "no answer". It never logs the answer.

use std::io::Write;
use std::process::ExitCode;

fn main() -> ExitCode {
    let prompt = std::env::args().nth(1).unwrap_or_default();
    match tandem_client::askpass::helper_main(&prompt) {
        Ok(Some(answer)) => {
            let mut out = std::io::stdout().lock();
            if out
                .write_all(answer.as_bytes())
                .and_then(|()| out.write_all(b"\n"))
                .is_err()
            {
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Ok(None) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("tandem-askpass: {e}");
            ExitCode::from(2)
        }
    }
}
