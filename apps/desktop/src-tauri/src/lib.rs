//! tandem desktop shell (SPEC §9, §11, §12). The webview speaks L3 in its decode Worker; this
//! process owns the transports: ssh (through `tandem-client`) and the local daemon's unix
//! socket. Every connection's daemon payloads leave here as **one raw IPC message per frame**
//! (`tandem_client::link::pack_batch` over a Tauri `ipc::Channel`), and webview sends arrive as
//! raw request bodies, so no JSON re-encoding happens at the IPC boundary.
//!
//! The main window's capability (`capabilities/main.json`) exposes only these typed commands
//! and the updater/process/notification plugins; agent or guest HTML never runs in this window (§10.7).

mod commands;
mod frame_host;
mod keychain;
mod launchd;
mod local;
mod logfile;
mod power;
mod relay_env;
mod state;
mod window_state;

pub use state::AppState;

fn app_menu<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> tauri::Result<tauri::menu::Menu<R>> {
    use tauri::menu::{Menu, MenuItem, PredefinedMenuItem as P, Submenu};
    let name = app.package_info().name.clone();
    Menu::with_items(
        app,
        &[
            &Submenu::with_items(
                app,
                &name,
                true,
                &[
                    &P::about(app, None, None)?,
                    &P::separator(app)?,
                    &P::services(app, None)?,
                    &P::separator(app)?,
                    &P::hide(app, None)?,
                    &P::hide_others(app, None)?,
                    &P::show_all(app, None)?,
                    &P::separator(app)?,
                    &P::quit(app, None)?,
                ],
            )?,
            &Submenu::with_items(
                app,
                "Edit",
                true,
                &[
                    &P::undo(app, None)?,
                    &P::redo(app, None)?,
                    &P::separator(app)?,
                    &P::cut(app, None)?,
                    &P::copy(app, None)?,
                    &P::paste(app, None)?,
                    &P::select_all(app, None)?,
                ],
            )?,
            &Submenu::with_items(app, "View", true, &[&P::fullscreen(app, None)?])?,
            &Submenu::with_items(
                app,
                "Window",
                true,
                &[
                    &P::minimize(app, None)?,
                    &P::maximize(app, None)?,
                    &P::separator(app)?,
                    &MenuItem::with_id(
                        app,
                        "close-window",
                        "Close Window",
                        true,
                        Some("Shift+CmdOrCtrl+W"),
                    )?,
                ],
            )?,
        ],
    )
}

pub fn run() {
    let log_path = logfile::init();
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        os = std::env::consts::OS,
        arch = std::env::consts::ARCH,
        log = ?log_path,
        "tandem desktop starting"
    );
    // A panic otherwise goes only to stderr, which a launched .app does not have.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!("panic: {info}");
        default_hook(info);
    }));
    tauri::Builder::default()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_notification::init())
        // Used from Rust only (`open_external`); the webview has no opener permission. Without
        // its click script: that one takes every `target="_blank"` click first, prevents the
        // default and calls `plugin:opener|open_url`, which the ACL refuses, so the UI's own
        // handler (which skips prevented clicks) never opened the link.
        .plugin(
            tauri_plugin_opener::Builder::new()
                .open_js_links_on_click(false)
                .build(),
        )
        // Rust only too: the window's frame is restored in `main_window` and saved on exit.
        .plugin(window_state::plugin())
        .register_uri_scheme_protocol(frame_host::SCHEME, |_ctx, req| frame_host::respond(&req))
        // The default macOS menu binds ⌘W to Close Window; the UI uses ⌘W (close thread), ⌘N
        // and ⌘B like the Claude app, so Close Window moves to ⇧⌘W.
        .menu(app_menu)
        .on_menu_event(|app, event| {
            if event.id() == "close-window" {
                use tauri::Manager;
                if let Some(w) = app
                    .webview_windows()
                    .values()
                    .find(|w| w.is_focused().unwrap_or(false))
                {
                    let _ = w.close();
                }
            }
        })
        .setup(|app| {
            use tauri::Manager;
            // `setup` runs on the macOS main thread inside applicationDidFinishLaunching, outside
            // any Tokio context; AppState binds the askpass UnixListener and spawns its accept
            // loop, which need the reactor. Without this the panic unwinds into AppKit and aborts.
            let rt = tauri::async_runtime::handle();
            let _guard = rt.inner().enter();
            let state = AppState::new(app.handle())
                .inspect_err(|e| tracing::error!("startup failed: {e}"))?;
            commands::log_bundled_daemons(&state.daemons_dir);
            app.manage(state);
            main_window(app)?;
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::env_connect,
            commands::env_send,
            commands::env_upload,
            commands::env_chan_send,
            commands::env_chan_ack,
            commands::env_chan_close,
            commands::env_disconnect,
            commands::prompts_subscribe,
            commands::prompt_answer,
            commands::ssh_hosts,
            commands::forward_open,
            commands::forward_close,
            commands::open_external,
            commands::artifact_export,
            commands::power_keep_awake,
            commands::set_badge,
            commands::local_daemon_status,
            commands::local_daemon_enable,
            commands::local_daemon_disable,
            commands::local_daemon_open_settings,
            commands::log_webview,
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
        ])
        .build(tauri::generate_context!())
        .inspect_err(|e| tracing::error!("tauri exited: {e}"))
        .expect("error while running tandem")
        .run(|app, event| {
            // ⌘Q, the last window closing and `process::exit` from the webview all end here.
            if let tauri::RunEvent::Exit = event {
                window_state::save(app);
            }
        });
}

/// The main window (`app.windows[0]` with `create: false`), built here so links that leave the
/// app open in the user's browser even when the page's own click handler does not catch them:
/// a `target="_blank"` link or `window.open` (new-window request) and a top-level navigation to
/// a remote page both go to `open_external`'s http(s) check instead of the webview.
///
/// Built hidden and shown once the saved frame is restored (`window_state`), so it does not open
/// at the default frame and then jump.
fn main_window(app: &tauri::App) -> tauri::Result<()> {
    use tauri::webview::NewWindowResponse;
    let config = app
        .config()
        .app
        .windows
        .iter()
        .find(|w| w.label == "main")
        .cloned()
        .ok_or(tauri::Error::WindowNotFound)?;
    let nav_app = app.handle().clone();
    let new_app = app.handle().clone();
    let window = tauri::WebviewWindowBuilder::from_config(app.handle(), &config)?
        .visible(false)
        .on_navigation(move |url| {
            if is_app_url(url) {
                return true;
            }
            let _ = commands::open_external(nav_app.clone(), url.to_string());
            false
        })
        .on_new_window(move |url, _features| {
            let _ = commands::open_external(new_app.clone(), url.to_string());
            NewWindowResponse::Deny
        })
        .build()?;
    window_state::restore(&window);
    window.show()?;
    Ok(())
}

/// The app's own pages: the bundled UI (`tauri://localhost`, `http://tauri.localhost`), the
/// dev server in `tauri dev`, and anything that is not a web address (about:, blob:, data:).
fn is_app_url(url: &tauri::Url) -> bool {
    match url.scheme() {
        "http" | "https" => {
            let host = url.host_str().unwrap_or("");
            host == "tauri.localhost"
                || (cfg!(debug_assertions) && (host == "localhost" || host == "127.0.0.1"))
        }
        _ => true,
    }
}
