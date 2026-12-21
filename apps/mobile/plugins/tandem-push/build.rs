// Commands the webview may call (`plugin:tandem-push|<name>`); each gets an `allow-*` permission.
const COMMANDS: &[&str] = &["register", "take_pending_tap"];

fn main() {
    tauri_plugin::Builder::new(COMMANDS).ios_path("ios").build();
}
