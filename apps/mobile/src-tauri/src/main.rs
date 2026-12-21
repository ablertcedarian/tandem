// Host builds only (cargo check, a desktop preview of the phone shell); the phones start from
// `tandem_mobile_lib::run` through the mobile entry point.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    tandem_mobile_lib::run();
}
