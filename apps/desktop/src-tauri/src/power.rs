//! Power assertion while turns run on the Mac's local daemon (SPEC §11.2, daemon setting
//! `power.keep_awake`). The webview decides when (`apps/ui/src/features/power`: a local
//! environment has a turn in flight and the setting is on) and calls `power_keep_awake`; this
//! module holds one `IOPMAssertion` of type `PreventUserIdleSystemSleep` per busy stretch. The
//! display may still sleep; the Mac does not, so turns keep running with the lid open.
//!
//! Elsewhere it is a no-op: on Linux the daemon itself holds `systemd-inhibit`
//! (`crates/tandemd/src/power.rs`). The macOS FFI is compiled only for macOS; verify on the
//! Mac with `pmset -g assertions` while a turn runs (docs/DESKTOP-RELEASE.md §7).

use std::sync::Mutex;

/// Something held while turns run; dropping it releases it.
pub trait Hold: Send {}

/// One active stretch at most: `set(true)` takes the hold once, `set(false)` drops it.
pub struct KeepAwake<F> {
    acquire: F,
    held: Mutex<Option<Box<dyn Hold>>>,
}

impl<F> std::fmt::Debug for KeepAwake<F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeepAwake")
            .field("held", &self.is_held())
            .finish()
    }
}

impl<F> KeepAwake<F>
where
    F: Fn() -> Result<Box<dyn Hold>, String> + Send + Sync,
{
    pub fn new(acquire: F) -> Self {
        Self {
            acquire,
            held: Mutex::new(None),
        }
    }

    /// Returns whether a hold is in place afterwards.
    pub fn set(&self, active: bool) -> Result<bool, String> {
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        match (active, held.is_some()) {
            (true, false) => *held = Some((self.acquire)()?),
            (false, true) => *held = None,
            _ => {}
        }
        Ok(held.is_some())
    }
}

impl<F> KeepAwake<F> {
    pub fn is_held(&self) -> bool {
        self.held
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }
}

/// The platform's hold: an IOPMAssertion on macOS, nothing elsewhere.
pub fn acquire() -> Result<Box<dyn Hold>, String> {
    #[cfg(target_os = "macos")]
    {
        mac::Assertion::take("tandem: an agent turn is running")
            .map(|a| Box::new(a) as Box<dyn Hold>)
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err("power assertions are taken by the daemon on this platform".into())
    }
}

pub type PlatformKeepAwake = KeepAwake<fn() -> Result<Box<dyn Hold>, String>>;

pub fn platform() -> PlatformKeepAwake {
    KeepAwake::new(acquire as fn() -> Result<Box<dyn Hold>, String>)
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod mac {
    //! `IOPMAssertionCreateWithName` / `IOPMAssertionRelease` (IOKit/pwr_mgt/IOPMLib.h).
    use std::ffi::{CString, c_char, c_void};

    type CFStringRef = *const c_void;
    type IOPMAssertionID = u32;
    type IOReturn = i32;
    const K_IOPM_ASSERTION_LEVEL_ON: u32 = 255;
    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const K_IO_RETURN_SUCCESS: IOReturn = 0;

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOPMAssertionCreateWithName(
            assertion_type: CFStringRef,
            level: u32,
            name: CFStringRef,
            id: *mut IOPMAssertionID,
        ) -> IOReturn;
        fn IOPMAssertionRelease(id: IOPMAssertionID) -> IOReturn;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithCString(
            alloc: *const c_void,
            c_str: *const c_char,
            encoding: u32,
        ) -> CFStringRef;
        fn CFRelease(cf: *const c_void);
    }

    /// An owned CFString, released on drop.
    struct CfString(CFStringRef);

    impl CfString {
        fn new(s: &str) -> Result<Self, String> {
            let c = CString::new(s).map_err(|e| e.to_string())?;
            // SAFETY: `c` is a valid NUL-terminated string for the duration of the call; a
            // null allocator means the default one.
            let r = unsafe {
                CFStringCreateWithCString(std::ptr::null(), c.as_ptr(), K_CF_STRING_ENCODING_UTF8)
            };
            if r.is_null() {
                Err("CFStringCreateWithCString failed".into())
            } else {
                Ok(Self(r))
            }
        }
    }

    impl Drop for CfString {
        fn drop(&mut self) {
            // SAFETY: we own the one reference CFStringCreateWithCString returned.
            unsafe { CFRelease(self.0) }
        }
    }

    #[derive(Debug)]
    pub struct Assertion(IOPMAssertionID);

    impl Assertion {
        pub fn take(reason: &str) -> Result<Self, String> {
            let kind = CfString::new("PreventUserIdleSystemSleep")?;
            let name = CfString::new(reason)?;
            let mut id: IOPMAssertionID = 0;
            // SAFETY: both CFStrings live across the call and `id` is a valid out pointer.
            let r = unsafe {
                IOPMAssertionCreateWithName(kind.0, K_IOPM_ASSERTION_LEVEL_ON, name.0, &mut id)
            };
            if r == K_IO_RETURN_SUCCESS {
                Ok(Self(id))
            } else {
                Err(format!("IOPMAssertionCreateWithName failed: {r:#x}"))
            }
        }
    }

    impl Drop for Assertion {
        fn drop(&mut self) {
            // SAFETY: `self.0` came from a successful IOPMAssertionCreateWithName and is
            // released exactly once.
            unsafe {
                IOPMAssertionRelease(self.0);
            }
        }
    }

    impl super::Hold for Assertion {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Counted(Arc<AtomicUsize>);
    impl Hold for Counted {}
    impl Drop for Counted {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn one_hold_per_busy_stretch() {
        let live = Arc::new(AtomicUsize::new(0));
        let taken = Arc::new(AtomicUsize::new(0));
        let ka = KeepAwake::new({
            let (live, taken) = (live.clone(), taken.clone());
            move || {
                live.fetch_add(1, Ordering::SeqCst);
                taken.fetch_add(1, Ordering::SeqCst);
                Ok(Box::new(Counted(live.clone())) as Box<dyn Hold>)
            }
        });
        assert_eq!(ka.set(true), Ok(true));
        assert_eq!(ka.set(true), Ok(true));
        assert_eq!(live.load(Ordering::SeqCst), 1);
        assert_eq!(ka.set(false), Ok(false));
        assert_eq!(live.load(Ordering::SeqCst), 0);
        assert_eq!(ka.set(false), Ok(false));
        assert_eq!(ka.set(true), Ok(true));
        assert_eq!(taken.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_failed_assertion_is_reported_not_held() {
        let ka = KeepAwake::new(|| Err::<Box<dyn Hold>, _>("denied".to_string()));
        assert_eq!(ka.set(true), Err("denied".into()));
        assert!(!ka.is_held());
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn linux_leaves_it_to_the_daemon() {
        assert!(platform().set(true).is_err());
    }
}
