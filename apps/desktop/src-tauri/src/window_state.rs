//! The main window's size, position and maximized state across quit and relaunch, through
//! `tauri-plugin-window-state` (`<app_config_dir>/.window-state.json`).
//!
//! Only [`FLAGS`] are saved: never visibility or decorations, which could bring the window back
//! hidden or chromeless. The plugin's automatic restore on window creation is skipped for
//! `main` so [`restore`] can run it while the window is still hidden (no jump from the default
//! frame), log a failure, and then [`fit`] the frame onto a current monitor: the plugin keeps a
//! saved position when any one corner lands on a monitor, which can still leave the title bar
//! out of reach, and keeps a saved size larger than the screen it now opens on.
//!
//! Saving: the plugin tracks moves and resizes as they happen and writes the file on
//! `RunEvent::Exit`, which ⌘Q reaches too (`applicationWillTerminate` → tao `LoopDestroyed`).
//! [`save`] runs on the same event so a failed write is logged instead of swallowed.

use tauri::{AppHandle, Manager as _, PhysicalPosition, PhysicalSize, Runtime, WebviewWindow};
use tauri_plugin_window_state::{AppHandleExt as _, StateFlags, WindowExt as _};

pub const MAIN: &str = "main";

pub const FLAGS: StateFlags = StateFlags::SIZE
    .union(StateFlags::POSITION)
    .union(StateFlags::MAXIMIZED);

/// Physical pixels of the window (from its top edge, where the title bar is) that must stay on a
/// monitor's work area for the saved frame to be kept as is.
const MIN_VISIBLE: i64 = 100;

pub fn plugin<R: Runtime>() -> tauri::plugin::TauriPlugin<R> {
    tauri_plugin_window_state::Builder::new()
        .with_state_flags(FLAGS)
        .skip_initial_state(MAIN)
        .build()
}

/// Restores the saved frame onto `window` (still hidden) and pulls it onto a monitor if needed.
/// Never fails: the window then opens at its configured default frame.
pub fn restore<R: Runtime>(window: &WebviewWindow<R>) {
    log_unreadable_file(window.app_handle());
    if let Err(e) = window.restore_state(FLAGS) {
        tracing::warn!("window state: restore failed: {e}");
    }
    if let Err(e) = keep_on_screen(window) {
        tracing::warn!("window state: on-screen check failed: {e}");
    }
}

/// Writes the window state file, logging a failure. Called on `RunEvent::Exit`.
pub fn save<R: Runtime>(app: &AppHandle<R>) {
    if let Err(e) = app.save_window_state(FLAGS) {
        tracing::warn!("window state: save failed: {e}");
    }
}

/// The plugin treats a missing or corrupt file the same (start fresh) and says nothing; a corrupt
/// one is worth a line in the log.
fn log_unreadable_file<R: Runtime>(app: &AppHandle<R>) {
    let Ok(dir) = app.path().app_config_dir() else {
        return;
    };
    let path = dir.join(app.filename());
    match std::fs::read(&path) {
        Ok(bytes) => {
            if let Err(e) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                tracing::warn!(path = %path.display(), "window state: unreadable, using defaults: {e}");
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!(path = %path.display(), "window state: cannot read: {e}"),
    }
}

fn keep_on_screen<R: Runtime>(window: &WebviewWindow<R>) -> tauri::Result<()> {
    if window.is_maximized()? || window.is_fullscreen()? {
        return Ok(());
    }
    let mut areas: Vec<Rect> = Vec::new();
    // The primary monitor first: an off-screen window is centered there.
    if let Some(m) = window.primary_monitor()? {
        areas.push(Rect::from_monitor(&m));
    }
    for m in window.available_monitors()? {
        let r = Rect::from_monitor(&m);
        if !areas.contains(&r) {
            areas.push(r);
        }
    }
    let pos = window.outer_position()?;
    let size = window.outer_size()?;
    let current = Rect {
        x: pos.x.into(),
        y: pos.y.into(),
        w: size.width.into(),
        h: size.height.into(),
    };
    let Some(fitted) = fit(current, &areas) else {
        return Ok(());
    };
    tracing::info!(from = ?current, to = ?fitted, "window state: moved the window onto a monitor");
    if (fitted.w, fitted.h) != (current.w, current.h) {
        // `outer_size` includes the title bar; `set_size` takes the inner size.
        let inner = window.inner_size()?;
        let chrome_w = current.w - i64::from(inner.width);
        let chrome_h = current.h - i64::from(inner.height);
        window.set_size(PhysicalSize::new(
            to_u32(fitted.w - chrome_w),
            to_u32(fitted.h - chrome_h),
        ))?;
    }
    window.set_position(PhysicalPosition::new(to_i32(fitted.x), to_i32(fitted.y)))?;
    Ok(())
}

fn to_u32(v: i64) -> u32 {
    u32::try_from(v.max(1)).unwrap_or(u32::MAX)
}

fn to_i32(v: i64) -> i32 {
    i32::try_from(v).unwrap_or(if v < 0 { i32::MIN } else { i32::MAX })
}

/// A rectangle in physical pixels; i64 so edge arithmetic cannot overflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Rect {
    x: i64,
    y: i64,
    w: i64,
    h: i64,
}

impl Rect {
    fn from_monitor(m: &tauri::Monitor) -> Self {
        let wa = m.work_area();
        Self {
            x: wa.position.x.into(),
            y: wa.position.y.into(),
            w: wa.size.width.into(),
            h: wa.size.height.into(),
        }
    }

    fn overlap(&self, o: &Rect) -> i64 {
        let w = (self.x + self.w).min(o.x + o.w) - self.x.max(o.x);
        let h = (self.y + self.h).min(o.y + o.h) - self.y.max(o.y);
        w.max(0) * h.max(0)
    }
}

/// Where the window should go, or `None` when `win` is fine where it is. `areas` are the
/// monitors' work areas, the primary one first.
///
/// Kept as is when it fits the work area it overlaps most and its top edge (the title bar, the
/// only handle to drag it by) has [`MIN_VISIBLE`] pixels on it. Otherwise it is shrunk to fit and
/// moved fully inside that area; with no overlap at all, centered on the primary monitor.
fn fit(win: Rect, areas: &[Rect]) -> Option<Rect> {
    let (best, overlap) = areas
        .iter()
        .map(|a| (*a, win.overlap(a)))
        .max_by_key(|(_, o)| *o)?;
    let w = win.w.min(best.w);
    let h = win.h.min(best.h);
    if overlap == 0 {
        let area = areas[0];
        let (w, h) = (win.w.min(area.w), win.h.min(area.h));
        return Some(Rect {
            x: area.x + (area.w - w) / 2,
            y: area.y + (area.h - h) / 2,
            w,
            h,
        });
    }
    let title_on_screen = win.y >= best.y
        && win.y <= best.y + best.h - MIN_VISIBLE.min(best.h)
        && (win.x + win.w).min(best.x + best.w) - win.x.max(best.x) >= MIN_VISIBLE.min(win.w);
    if title_on_screen && w == win.w && h == win.h {
        return None;
    }
    Some(Rect {
        x: win.x.clamp(best.x, best.x + best.w - w),
        y: win.y.clamp(best.y, best.y + best.h - h),
        w,
        h,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAPTOP: Rect = Rect {
        x: 0,
        y: 50,
        w: 3024,
        h: 1840,
    };
    const EXTERNAL: Rect = Rect {
        x: 3024,
        y: 0,
        w: 5120,
        h: 2880,
    };

    fn r(x: i64, y: i64, w: i64, h: i64) -> Rect {
        Rect { x, y, w, h }
    }

    #[test]
    fn keeps_a_window_that_is_on_screen() {
        assert_eq!(fit(r(100, 200, 2560, 1640), &[LAPTOP]), None);
        assert_eq!(fit(r(4000, 100, 2560, 1640), &[LAPTOP, EXTERNAL]), None);
        // Partly under the dock or past the right edge, title bar reachable: left alone.
        assert_eq!(fit(r(1000, 600, 2560, 1640), &[LAPTOP]), None);
    }

    #[test]
    fn centers_a_window_from_an_unplugged_monitor_on_the_primary() {
        let got = fit(r(4000, 100, 2560, 1640), &[LAPTOP]).unwrap();
        assert_eq!(got, r(232, 150, 2560, 1640));
    }

    #[test]
    fn shrinks_a_window_larger_than_the_screen() {
        let got = fit(r(3100, 10, 5000, 2800), &[LAPTOP]).unwrap();
        assert_eq!(got, r(0, 50, 3024, 1840));
        let got = fit(r(0, 50, 5000, 1000), &[LAPTOP]).unwrap();
        assert_eq!(got, r(0, 50, 3024, 1000));
    }

    #[test]
    fn pulls_back_a_title_bar_that_is_out_of_reach() {
        // Above the menu bar.
        assert_eq!(
            fit(r(100, -500, 1000, 800), &[LAPTOP]),
            Some(r(100, 50, 1000, 800))
        );
        // Only a sliver of the bottom-right corner on screen.
        assert_eq!(
            fit(r(-990, 1880, 1000, 800), &[LAPTOP]),
            Some(r(0, 1090, 1000, 800))
        );
        // Mostly off the left edge.
        assert_eq!(
            fit(r(-950, 200, 1000, 800), &[LAPTOP]),
            Some(r(0, 200, 1000, 800))
        );
    }

    #[test]
    fn no_monitors_means_no_change() {
        assert_eq!(fit(r(0, 0, 10, 10), &[]), None);
    }
}
