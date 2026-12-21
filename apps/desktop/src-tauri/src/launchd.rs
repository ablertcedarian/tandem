//! Mac local daemon as a LaunchAgent (SPEC §11.2): the darwin `tandemd` ships inside the app
//! (`Contents/MacOS/tandemd`, a sidecar) with its agent plist at
//! `Contents/Library/LaunchAgents/dev.tandem.daemon.plist`, and is registered through
//! `SMAppService` (macOS 13+) on the first local project. macOS asks the user to allow it in
//! System Settings > General > Login Items the first time; [`Status::RequiresApproval`] tells
//! the UI to say so (and [`open_login_items`] opens that pane).
//!
//! The daemon itself enforces single-instance (flock on `~/.tandem/run/daemon.lock`), so a
//! daemon already started by `tandemd attach` simply wins and the agent's copy exits.

use serde::Serialize;

/// The plist's file name inside `Contents/Library/LaunchAgents`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const AGENT_PLIST: &str = "dev.tandem.daemon.plist";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
// Only SMAppService (macOS) reports the registered states.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub enum Status {
    NotRegistered,
    Enabled,
    /// Registered, waiting for the user in System Settings > Login Items.
    RequiresApproval,
    /// The plist is not in the bundle (a development build run outside the .app).
    NotFound,
    /// Not macOS: there is no LaunchAgent; remote environments only.
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    Unsupported,
}

#[cfg(target_os = "macos")]
mod imp {
    #![allow(unsafe_code)]
    use super::{AGENT_PLIST, Status};
    use objc2_foundation::NSString;
    use objc2_service_management::{SMAppService, SMAppServiceStatus};

    fn service() -> objc2::rc::Retained<SMAppService> {
        let name = NSString::from_str(AGENT_PLIST);
        // SAFETY: a plain class constructor taking a valid NSString; it only records the name.
        unsafe { SMAppService::agentServiceWithPlistName(&name) }
    }

    fn map(s: SMAppServiceStatus) -> Status {
        match s {
            SMAppServiceStatus::Enabled => Status::Enabled,
            SMAppServiceStatus::RequiresApproval => Status::RequiresApproval,
            SMAppServiceStatus::NotFound => Status::NotFound,
            _ => Status::NotRegistered,
        }
    }

    pub fn status() -> Status {
        // SAFETY: querying status of a service object we own.
        map(unsafe { service().status() })
    }

    pub fn register() -> Result<Status, String> {
        let svc = service();
        // SAFETY: documented ServiceManagement call on a valid service object; errors come
        // back as NSError.
        match unsafe { svc.registerAndReturnError() } {
            Ok(()) => Ok(map(unsafe { svc.status() })),
            Err(e) => {
                // "Operation not permitted" (1) means the user must approve it in Login Items;
                // the status says so and the UI shows the hint.
                // SAFETY: as above.
                let st = map(unsafe { svc.status() });
                if st == Status::RequiresApproval {
                    Ok(st)
                } else {
                    Err(format!(
                        "SMAppService register failed: {}",
                        e.localizedDescription()
                    ))
                }
            }
        }
    }

    pub fn unregister() -> Result<Status, String> {
        let svc = service();
        // SAFETY: as above.
        unsafe { svc.unregisterAndReturnError() }
            .map(|()| map(unsafe { svc.status() }))
            .map_err(|e| {
                format!(
                    "SMAppService unregister failed: {}",
                    e.localizedDescription()
                )
            })
    }

    pub fn open_login_items() {
        // SAFETY: class method with no arguments.
        unsafe { SMAppService::openSystemSettingsLoginItems() }
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use super::Status;

    pub fn status() -> Status {
        Status::Unsupported
    }

    pub fn register() -> Result<Status, String> {
        Err("the local daemon LaunchAgent exists only on macOS".into())
    }

    pub fn unregister() -> Result<Status, String> {
        Ok(Status::Unsupported)
    }

    pub fn open_login_items() {}
}

pub use imp::{open_login_items, register, status, unregister};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_in_the_bundle_matches_the_registered_name() {
        let plist = include_str!("../launchd/dev.tandem.daemon.plist");
        assert!(plist.contains("<string>dev.tandem.daemon</string>"));
        assert!(plist.contains("<key>BundleProgram</key>"));
        assert!(plist.contains("Contents/MacOS/tandemd"));
        let conf: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let files = &conf["bundle"]["macOS"]["files"];
        assert!(
            files
                .as_object()
                .unwrap()
                .contains_key(&format!("Library/LaunchAgents/{AGENT_PLIST}"))
        );
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn other_platforms_report_unsupported() {
        assert_eq!(status(), Status::Unsupported);
        assert!(register().is_err());
    }
}
