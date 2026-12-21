//! "Remember in Keychain" for ssh **passwords only**, keyed by the resolved `user@host:port`
//! ([`tandem_client::askpass::HostIdentity::keychain_key`], SPEC §9), never by alias. Only
//! prompts that name the connection's target are filled or stored. Passphrases, codes and
//! host keys are never stored. Elsewhere than macOS there is no store.

const SERVICE: &str = "dev.tandem.desktop.ssh";

#[cfg(target_os = "macos")]
pub fn available() -> bool {
    true
}

#[cfg(target_os = "macos")]
pub fn get(account: &str) -> Option<String> {
    keyring::Entry::new(SERVICE, account)
        .ok()?
        .get_password()
        .ok()
}

#[cfg(target_os = "macos")]
pub fn set(account: &str, password: &str) -> Result<(), String> {
    keyring::Entry::new(SERVICE, account)
        .and_then(|e| e.set_password(password))
        .map_err(|e| format!("keychain: {e}"))
}

#[cfg(not(target_os = "macos"))]
pub fn available() -> bool {
    false
}

#[cfg(not(target_os = "macos"))]
pub fn get(_account: &str) -> Option<String> {
    let _ = SERVICE;
    None
}

#[cfg(not(target_os = "macos"))]
pub fn set(_account: &str, _password: &str) -> Result<(), String> {
    Err("no keychain on this platform".into())
}
