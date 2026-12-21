//! Push for the tandem phone app (SPEC §10.7, `docs/M5-INTERFACES.md` §3.5), content-free:
//! the APNs payload carries only a phase (`waiting_for_approval`, ...) and a random `opaque`
//! id; the relay renders a fixed alert per phase, and the app resolves `opaque` to a thread
//! over the end-to-end session. Nothing about a thread passes Apple or the relay in clear.
//!
//! - `register`: asks for notification permission, registers with APNs and returns
//!   `{token, environment, app_id}` for `push.register` (the webview sends it to each daemon).
//! - `take_pending_tap`: the tap that launched the app, if any (cold start).
//! - event `tap` (`addPluginListener("tandem-push", "tap")`): a tap while running.
//!
//! The native side is `ios/Sources/TandemPushPlugin` (Swift). Android (FCM) comes after iOS;
//! elsewhere the commands fail with "push is not available on this platform".

use serde::{Deserialize, Serialize};
use tauri::plugin::{Builder, TauriPlugin};
use tauri::{Manager, Runtime, State};

/// What `push.register` needs (`DeviceToken` in `apps/ui/src/features/push/model.ts`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Registration {
    /// APNs device token, lowercase hex.
    pub token: String,
    /// `sandbox` (development signing) or `production` (TestFlight, App Store).
    pub environment: String,
    /// Bundle id: the APNs topic.
    pub app_id: String,
}

/// A notification the user tapped (`PushTap`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tap {
    pub phase: String,
    pub opaque: String,
}

#[derive(Debug, Deserialize)]
#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
struct PendingTap {
    tap: Option<Tap>,
}

#[cfg(target_os = "ios")]
tauri::ios_plugin_binding!(init_plugin_tandem_push);

/// Access to the native side.
#[derive(Debug)]
pub struct Push<R: Runtime> {
    #[cfg(target_os = "ios")]
    handle: tauri::plugin::PluginHandle<R>,
    #[cfg(not(target_os = "ios"))]
    _r: std::marker::PhantomData<fn() -> R>,
}

#[cfg(not(target_os = "ios"))]
const UNAVAILABLE: &str = "push is not available on this platform";

impl<R: Runtime> Push<R> {
    pub fn register(&self) -> Result<Registration, String> {
        #[cfg(target_os = "ios")]
        {
            self.handle
                .run_mobile_plugin("register", ())
                .map_err(|e| e.to_string())
        }
        #[cfg(not(target_os = "ios"))]
        Err(UNAVAILABLE.into())
    }

    pub fn take_pending_tap(&self) -> Result<Option<Tap>, String> {
        #[cfg(target_os = "ios")]
        {
            self.handle
                .run_mobile_plugin::<PendingTap>("take_pending_tap", ())
                .map(|p| p.tap)
                .map_err(|e| e.to_string())
        }
        #[cfg(not(target_os = "ios"))]
        Err(UNAVAILABLE.into())
    }
}

#[tauri::command]
async fn register<R: Runtime>(
    _app: tauri::AppHandle<R>,
    push: State<'_, Push<R>>,
) -> Result<Registration, String> {
    push.register()
}

#[tauri::command]
async fn take_pending_tap<R: Runtime>(
    _app: tauri::AppHandle<R>,
    push: State<'_, Push<R>>,
) -> Result<Option<Tap>, String> {
    push.take_pending_tap()
}

pub fn init<R: Runtime>() -> TauriPlugin<R> {
    Builder::new("tandem-push")
        .invoke_handler(tauri::generate_handler![register, take_pending_tap])
        .setup(|app, api| {
            #[cfg(target_os = "ios")]
            let handle = api.register_ios_plugin(init_plugin_tandem_push)?;
            #[cfg(not(target_os = "ios"))]
            let _ = api;
            app.manage(Push::<R> {
                #[cfg(target_os = "ios")]
                handle,
                #[cfg(not(target_os = "ios"))]
                _r: std::marker::PhantomData,
            });
            Ok(())
        })
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_shapes_match_the_ui() {
        let r: Registration = serde_json::from_str(
            r#"{"token":"ab","environment":"sandbox","app_id":"dev.tandem.mobile"}"#,
        )
        .unwrap();
        assert_eq!(r.app_id, "dev.tandem.mobile");
        let p: PendingTap =
            serde_json::from_str(r#"{"tap":{"phase":"waiting_for_approval","opaque":"x"}}"#)
                .unwrap();
        assert_eq!(p.tap.unwrap().phase, "waiting_for_approval");
        let none: PendingTap = serde_json::from_str("{}").unwrap();
        assert!(none.tap.is_none());
    }
}
