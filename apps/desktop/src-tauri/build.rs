// Declaring the app's commands generates their `allow-*` permissions, so the capability file
// grants each one explicitly instead of every command being reachable by default.
const COMMANDS: &[&str] = &[
    "env_connect",
    "env_send",
    "env_upload",
    "env_chan_send",
    "env_chan_ack",
    "env_chan_close",
    "env_disconnect",
    "prompts_subscribe",
    "prompt_answer",
    "ssh_hosts",
    "forward_open",
    "forward_close",
    "open_external",
    "artifact_export",
    "power_keep_awake",
    "set_badge",
    "local_daemon_status",
    "local_daemon_enable",
    "local_daemon_disable",
    "local_daemon_open_settings",
    "log_webview",
    "relay_env_connect",
    "relay_env_sas",
    "enrollment_store",
    "enrollment_load",
    "enrollment_forget",
    "enrollment_grant_expires",
    "enrollment_set_grant",
    "enrollment_set_routes",
    "enrollment_routes",
    "enrollment_set_route_prefs",
    "route_probe",
];

fn main() {
    // A release app must pin the release minisign key. tandem-client's build script picks the
    // key (TANDEM_MINISIGN_PUBKEY, else the developer's ~/.config/tandem/tandemd-dev.pub, else
    // the committed dev key) and reports which through `links` metadata. A release-profile app
    // pinning a dev key would trust every daemon that key ever signed, so it needs an explicit
    // TANDEM_ALLOW_DEV_KEY=1 (local builds: scripts/setup-dev.sh sets it). See
    // docs/DESKTOP-RELEASE.md, "Which daemon key a build trusts".
    println!("cargo:rerun-if-env-changed=TANDEM_MINISIGN_PUBKEY");
    println!("cargo:rerun-if-env-changed=TANDEM_ALLOW_DEV_KEY");
    let release = std::env::var("PROFILE").as_deref() == Ok("release");
    let source = std::env::var("DEP_TANDEM_DAEMON_KEY_SOURCE").unwrap_or_default();
    let origin = std::env::var("DEP_TANDEM_DAEMON_KEY_ORIGIN").unwrap_or_default();
    let pubkey = std::env::var("DEP_TANDEM_DAEMON_KEY_PUBKEY").unwrap_or_default();
    let allow_dev = std::env::var("TANDEM_ALLOW_DEV_KEY").as_deref() == Ok("1");
    if release && source != "env" {
        if !allow_dev {
            panic!(
                "release build would pin the development daemon key {pubkey} ({origin}); set \
                 TANDEM_MINISIGN_PUBKEY to the release key (docs/DESKTOP-RELEASE.md) or \
                 TANDEM_ALLOW_DEV_KEY=1 for a local build"
            );
        }
        println!(
            "cargo:warning=this app trusts daemons signed by the dev key {pubkey} ({origin}); \
             not for distribution"
        );
    }
    tauri_build::try_build(
        tauri_build::Attributes::new()
            .app_manifest(tauri_build::AppManifest::new().commands(COMMANDS)),
    )
    .expect("tauri build script");
}
