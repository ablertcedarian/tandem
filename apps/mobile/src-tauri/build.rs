// The phone app's own commands (relay environments and the link they share with the desktop
// shell); declaring them generates the `allow-*` permissions the capability file grants.
const COMMANDS: &[&str] = &[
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
    "env_send",
    "env_upload",
    "env_chan_send",
    "env_chan_ack",
    "env_chan_close",
    "env_disconnect",
    "open_external",
    "take_opened_link",
];

fn main() {
    tauri_build::try_build(
        tauri_build::Attributes::new()
            .app_manifest(tauri_build::AppManifest::new().commands(COMMANDS)),
    )
    .expect("tauri build script");
}
