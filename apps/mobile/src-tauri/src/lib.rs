//! tandem phone app (SPEC §10.7, §12; `docs/M5-INTERFACES.md` §10): the `apps/ui` bundle in
//! its phone shell (forced by the initialization script below), connected to daemons over
//! their direct routes (Tailscale, LAN, manual; the relay is one more route type, deferred).
//! The Rust side is the desktop's route connector and frame host, shared by `#[path]`, plus the
//! link commands. Sockets are native tokio TCP, so App Transport Security does not apply to
//! them (ATS governs URLSession/WKWebView loads only, and the Noise handshake is the security);
//! LAN addresses need the Local Network permission (`NSLocalNetworkUsageDescription` in
//! `Info.ios.plist`), Tailscale and MagicDNS routes need the Tailscale app's VPN on the phone.
//! Payloads cross the IPC boundary as packed batches on a Tauri `ipc::Channel`, as on desktop.
//!
//! Plugins: `tandem-push` (content-free APNs), `barcode-scanner` (pair-by-QR), `opener`
//! (Rust-side only, behind `open_external`'s http(s) check).

mod commands;
#[path = "../../../desktop/src-tauri/src/frame_host.rs"]
mod frame_host;
#[path = "../../../desktop/src-tauri/src/relay_env.rs"]
mod relay_env;
mod state;

pub use state::AppState;

/// Runs before the bundle: the phone shell, the platform (push, scanner), the frame host.
fn init_script() -> String {
    let platform = if cfg!(target_os = "android") {
        "android"
    } else {
        "ios"
    };
    let script = format!(
        "window.__TANDEM_LAYOUT__='phone';window.__TANDEM_PLATFORM__='{platform}';window.__TANDEM_FRAME_HOST__='{}';",
        if cfg!(target_os = "android") {
            "http://tandem-frame.localhost/frame-host.html"
        } else {
            "tandem-frame://localhost/frame-host.html"
        }
    );
    #[cfg(feature = "bench-recorder")]
    let script = script + include_str!("../../../../bench/device/recorder.js");
    script
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    use tracing_subscriber::EnvFilter;
    let _ = tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_env("TANDEM_LOG").unwrap_or_else(|_| "warn".into()))
        .with_writer(std::io::stderr)
        .try_init();
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_tandem_push::init());
    #[cfg(mobile)]
    let builder = builder.plugin(tauri_plugin_barcode_scanner::init());
    builder
        .register_uri_scheme_protocol(frame_host::SCHEME, |_ctx, req| frame_host::respond(&req))
        .setup(|app| {
            use tauri::Manager;
            app.manage(AppState::new(app.handle())?);
            let window = tauri::WebviewWindowBuilder::new(app, "main", tauri::WebviewUrl::default())
                .initialization_script(init_script())
                .build()?;
            // Paint the theme's background (apps/ui/src/styles/theme.css `--bg`) before the page
            // does, so launch is not a white flash.
            let bg = match window.theme() {
                Ok(tauri::Theme::Dark) => tauri::window::Color(0x18, 0x21, 0x2d, 0xff),
                _ => tauri::window::Color(0xfd, 0xfd, 0xf6, 0xff),
            };
            let _ = window.set_background_color(Some(bg));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            relay_env::relay_env_connect,
            relay_env::relay_env_sas,
            relay_env::enrollment_store,
            relay_env::enrollment_load,
            relay_env::enrollment_forget,
            relay_env::enrollment_grant_expires,
            relay_env::enrollment_set_grant,
            relay_env::enrollment_set_routes,
            relay_env::enrollment_routes,
            relay_env::enrollment_set_route_prefs,
            relay_env::route_probe,
            commands::env_send,
            commands::env_upload,
            commands::env_chan_send,
            commands::env_chan_ack,
            commands::env_chan_close,
            commands::env_disconnect,
            commands::open_external,
            commands::take_opened_link,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tandem")
        .run(|app, event| {
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            if let tauri::RunEvent::Opened { urls } = &event {
                use tauri::Manager;
                for url in urls {
                    let kept = commands::keep_opened_link(url.as_str());
                    tracing::debug!(kept, scheme = url.scheme(), "opened with a link");
                    if kept && let Some(w) = app.get_webview_window("main") {
                        // The page picks it up through `take_opened_link`; a cold start (no page
                        // yet) does the same once the page mounts.
                        let _ = w.eval("window.dispatchEvent(new Event('tandem:opened-link'))");
                    }
                }
            }
            let _ = (app, event);
        });
}

#[cfg(test)]
mod tests {
    #[test]
    fn init_script_forces_the_phone_shell() {
        let s = super::init_script();
        assert!(s.contains("__TANDEM_LAYOUT__='phone'"));
        assert!(s.contains("__TANDEM_FRAME_HOST__='tandem-frame://localhost/frame-host.html'"));
    }
}
