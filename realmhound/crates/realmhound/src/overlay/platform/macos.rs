//! macOS overlay promotion via AppKit.
//!
//! AppKit requests all-Spaces/fullscreen-auxiliary participation and an elevated
//! window level, which winit cannot express.
//!
//! Native Full Screen is unsupported: the window server keeps a regular app's
//! windows off another app's Full Screen Space regardless of collection
//! behavior or level. Play windowed or in borderless fullscreen instead.
//!
//! All AppKit window mutation must happen on the AppKit main thread. eframe's
//! update callback runs inside the winit event loop, which winit pins to the
//! main thread on macOS, so the [`MainThreadMarker::new`] check below always
//! succeeds from the UI thread and no `libdispatch` hop is needed.

use libproc::{
    bsd_info::BSDInfo,
    proc_pid::pidinfo,
    processes::{pids_by_type, ProcFilter},
};
use objc2::{rc::Retained, runtime::AnyObject, MainThreadMarker};
use objc2_app_kit::{
    NSApplication, NSEvent, NSScreen, NSWindow, NSWindowCollectionBehavior, NSWindowOcclusionState,
    NSWorkspace,
};
use objc2_foundation::{ns_string, NSArray, NSDictionary, NSNumber, NSString};

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGWindowListCopyWindowInfo(
        options: u32,
        relative_to: u32,
    ) -> *mut NSArray<NSDictionary<NSString, AnyObject>>;
}

fn game_windows() -> Result<Retained<NSArray<NSDictionary<NSString, AnyObject>>>, String> {
    // SAFETY: option 0 lists all windows, including minimized ones. The copied
    // CFArray of CFDictionaries is toll-free bridged; Retained owns its +1.
    unsafe { Retained::from_raw(CGWindowListCopyWindowInfo(0, 0)) }
        .ok_or_else(|| "Cannot inspect macOS game windows in this login session.".to_string())
}

fn number(
    info: &NSDictionary<NSString, AnyObject>,
    key: &NSString,
) -> Result<Retained<NSNumber>, String> {
    info.objectForKey(key)
        .and_then(|value| value.downcast::<NSNumber>().ok())
        .ok_or_else(|| format!("Cannot inspect linked macOS window metadata: {key}."))
}

fn window_visible(info: &NSDictionary<NSString, AnyObject>) -> Result<bool, String> {
    if number(info, ns_string!("kCGWindowLayer"))?.as_isize() != 0
        || number(info, ns_string!("kCGWindowAlpha"))?.as_f64() <= 0.0
    {
        return Ok(false);
    }

    match info.objectForKey(ns_string!("kCGWindowIsOnscreen")) {
        None => Ok(false),
        Some(value) => value
            .downcast::<NSNumber>()
            .map(|onscreen| onscreen.as_bool())
            .map_err(|_| {
                "Cannot inspect linked macOS window metadata: kCGWindowIsOnscreen.".to_string()
            }),
    }
}

/// Native Full Screen's titlebar strip is 44pt tall; no playable game window is
/// this short.
const STRIP_MAX_HEIGHT: f64 = 64.0;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Candidate {
    number: isize,
    width: f64,
    height: f64,
}

fn candidate(info: &NSDictionary<NSString, AnyObject>) -> Result<Candidate, String> {
    let bounds = info
        .objectForKey(ns_string!("kCGWindowBounds"))
        .and_then(|value| value.downcast::<NSDictionary>().ok())
        .ok_or_else(|| {
            "Cannot inspect linked macOS window metadata: kCGWindowBounds.".to_string()
        })?;
    // SAFETY: kCGWindowBounds is documented as a CFDictionary keyed by strings.
    let bounds = unsafe { Retained::cast_unchecked::<NSDictionary<NSString, AnyObject>>(bounds) };
    Ok(Candidate {
        number: number(info, ns_string!("kCGWindowNumber"))?.as_isize(),
        width: number(&bounds, ns_string!("Width"))?.as_f64(),
        height: number(&bounds, ns_string!("Height"))?.as_f64(),
    })
}

/// Strips (the Full Screen titlebar while the menu bar is revealed, 0x0 or
/// 1x1 helpers) are never the game. Any other tie is ambiguous and fails closed,
/// naming the candidates so the log shows what blocked attachment.
fn select_game_window(candidates: &[Candidate]) -> Result<Option<isize>, String> {
    let windows: Vec<_> = candidates
        .iter()
        .filter(|window| window.height > STRIP_MAX_HEIGHT)
        .collect();
    match windows.as_slice() {
        [] => Ok(None),
        [window] => Ok(Some(window.number)),
        _ => {
            let list = candidates
                .iter()
                .map(|window| {
                    format!(
                        "#{} {}x{}",
                        window.number, window.width as i64, window.height as i64
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            Err(format!(
                "Multiple windows belong to the linked client; overlay remains hidden. Candidates: {list}."
            ))
        }
    }
}

/// Window-server metadata avoids Accessibility and window-title permissions.
pub(crate) fn game_window(pid: u32) -> Result<Option<isize>, String> {
    let mut candidates = Vec::new();
    for info in game_windows()?.iter() {
        if number(&info, ns_string!("kCGWindowOwnerPID"))?.as_isize() != pid as isize
            || !window_visible(&info)?
        {
            continue;
        }
        candidates.push(candidate(&info)?);
    }
    select_game_window(&candidates)
}

pub(crate) fn game_window_active(
    window: isize,
    pid: u32,
) -> Result<Option<super::WindowFocus>, String> {
    use super::WindowFocus;

    for info in game_windows()?.iter() {
        if number(&info, ns_string!("kCGWindowNumber"))?.as_isize() != window {
            continue;
        }
        if number(&info, ns_string!("kCGWindowOwnerPID"))?.as_isize() != pid as isize {
            return Ok(None);
        }
        // Minimized/hidden windows and windows on an inactive Space are not
        // on screen. Names and pixels are intentionally never requested.
        if !window_visible(&info)? {
            return Ok(Some(WindowFocus::Inactive));
        }
        let foreground = NSWorkspace::sharedWorkspace()
            .frontmostApplication()
            .ok_or_else(|| "Cannot inspect the foreground macOS application.".to_string())?;
        let foreground_pid = foreground.processIdentifier() as u32;
        let focus = if foreground_pid == pid {
            WindowFocus::Game
        } else if foreground_pid == std::process::id() {
            WindowFocus::App
        } else {
            WindowFocus::Inactive
        };
        return Ok(Some(focus));
    }
    Ok(None)
}

/// libproc creation timestamps prevent PID reuse from replacing the client.
pub(crate) struct Process {
    pid: u32,
    start: (u64, u64),
}

impl Process {
    pub fn open(pid: u32) -> Result<Self, String> {
        let info = pidinfo::<BSDInfo>(pid as i32, 0)
            .map_err(|error| format!("Cannot inspect linked macOS process {pid}: {error}"))?;
        Ok(Self {
            pid,
            start: (info.pbi_start_tvsec, info.pbi_start_tvusec),
        })
    }

    pub fn image_name(&self) -> Option<String> {
        None
    }

    pub fn is_alive(&self) -> Result<bool, String> {
        const SZOMB: u32 = 5; // sys/proc.h.
        match pidinfo::<BSDInfo>(self.pid as i32, 0) {
            Ok(info) => Ok(self.start == (info.pbi_start_tvsec, info.pbi_start_tvusec)
                && info.pbi_status != SZOMB),
            Err(error) => {
                let pids = pids_by_type(ProcFilter::All).map_err(|scan| {
                    format!("Cannot check linked macOS process lifetime: {scan}")
                })?;
                if pids.contains(&self.pid) {
                    Err(format!(
                        "Cannot inspect linked macOS process {}: {error}",
                        self.pid
                    ))
                } else {
                    Ok(false)
                }
            }
        }
    }
}

/// `NSScreenSaverWindowLevel`: the highest practical level for a game overlay.
const SCREEN_SAVER_WINDOW_LEVEL: isize = 1000;

/// Run `f` for every matching window, including one created hidden.
fn for_each_matching(title: &str, mut f: impl FnMut(&NSWindow)) -> bool {
    let Some(mtm) = MainThreadMarker::new() else {
        tracing::debug!("[OVERLAY] skipping AppKit promotion off the main thread");
        return false;
    };
    let app = NSApplication::sharedApplication(mtm);
    let mut found = false;
    for window in app.windows().iter() {
        if window.title().to_string() == title {
            f(&window);
            found = true;
        }
    }
    found
}

pub(super) fn promote(title: &str) -> bool {
    // `Transient` and `Stationary` are the same mutually exclusive group:
    // "You may specify at most one of Managed, Transient, or Stationary"
    // (AppKit's NSWindow.h). Setting both left the window server with an
    // undefined Spaces participation, which only bites over a full-screen
    // Space -- it composited a cached copy of an older frame under the live
    // surface there, while the same overlay over the desktop was clean.
    // `Transient` is also the default for a non-normal window level, so this
    // is the conservative half of the pair to keep.
    let behavior = NSWindowCollectionBehavior::CanJoinAllSpaces
        | NSWindowCollectionBehavior::FullScreenAuxiliary
        | NSWindowCollectionBehavior::Transient
        | NSWindowCollectionBehavior::IgnoresCycle;
    let mut prepared = true;
    let found = for_each_matching(title, |window| {
        if window.collectionBehavior() != behavior {
            window.setCollectionBehavior(behavior);
        }
        if window.level() != SCREEN_SAVER_WINDOW_LEVEL {
            window.setLevel(SCREEN_SAVER_WINDOW_LEVEL);
        }
        // Panels default to hiding when their app deactivates, which would make
        // the overlay vanish the moment the game takes focus.
        if window.hidesOnDeactivate() {
            window.setHidesOnDeactivate(false);
        }
        // A borderless window's shadow is derived from the alpha mask of its
        // content and then cached by the window server, which has to be told to
        // recompute it every time that shape changes -- the classic source of
        // smeared leftovers around a transparent window. An overlay over a game
        // wants no shadow at all, so drop the mechanism rather than feed it.
        if window.hasShadow() {
            window.setHasShadow(false);
        }
        prepared &= window.collectionBehavior() == behavior
            && window.level() == SCREEN_SAVER_WINDOW_LEVEL
            && !window.hidesOnDeactivate()
            && !window.hasShadow();
    });
    found && prepared
}

pub(crate) fn set_visible(title: &str, visible: bool) -> bool {
    let mut changed = true;
    let found = for_each_matching(title, |window| {
        if visible {
            window.orderFrontRegardless();
        } else {
            window.orderOut(None);
        }
        changed &= window.isVisible() == visible;
    });
    found && changed
}

/// Raise the overlay if it has just gone from visible to covered, and report
/// its current state so the caller can feed it back next time.
///
/// The edge is the point. `orderFrontRegardless` re-registers a transparent GL
/// window with the window server, and a window sharing another app's
/// full-screen Space reports *not* `Visible` for as long as that Space is up --
/// so the previous "only raise what is covered" rule fired on every one of the
/// promote heartbeats for the entire time the game was running, and never once
/// while the overlay sat over the desktop. That is exactly the split the ghost
/// frame follows.
pub(super) fn order_front(title: &str, was_hidden: bool) -> bool {
    let mut hidden = was_hidden;
    for_each_matching(title, |window| {
        if !window.isVisible() {
            return;
        }
        hidden = !window
            .occlusionState()
            .contains(NSWindowOcclusionState::Visible);
        if !hidden || was_hidden {
            return;
        }
        // Raises without activating and, unlike winit's focus request,
        // preserves the promoted window level.
        window.orderFrontRegardless();
    });
    hidden
}

/// Order out every on-screen window titled `prefix...` other than `keep`.
///
/// `NSApplication::windows` lists windows AppKit has closed but not yet
/// deallocated, and one of those that is still on screen keeps compositing its
/// last frame forever. Because the live overlay window carries a unique
/// generation suffix, anything else under the same prefix is exactly such a
/// leftover and can be retired on sight.
pub(super) fn dismiss_stale(prefix: &str, keep: &str) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    for window in app.windows().iter() {
        let title = window.title().to_string();
        if title == keep || !title.starts_with(prefix) || !window.isVisible() {
            continue;
        }
        if keep.is_empty() {
            tracing::debug!("[OVERLAY] closing overlay window {title:?}");
        } else {
            // A second window under the same prefix means the previous one
            // outlived the viewport that owned it.
            tracing::debug!("[OVERLAY] retiring stale overlay window {title:?}");
        }
        window.orderOut(None);
    }
}

/// Each display's usable area (excluding the menu bar and Dock), converted to
/// the same top-left-origin points as [`cursor_position`].
pub(super) fn displays(zoom_factor: f32) -> Vec<eframe::egui::Rect> {
    use eframe::egui::{pos2, vec2, Rect};

    let Some(mtm) = MainThreadMarker::new() else {
        return Vec::new();
    };
    let screens = NSScreen::screens(mtm);
    let Some(primary) = screens.firstObject() else {
        return Vec::new();
    };
    let primary_height = primary.frame().size.height;
    screens
        .iter()
        .map(|screen| {
            let frame = screen.visibleFrame();
            let min = pos2(
                frame.origin.x as f32,
                (primary_height - frame.origin.y - frame.size.height) as f32,
            );
            let size = vec2(frame.size.width as f32, frame.size.height as f32);
            Rect::from_min_size(min / zoom_factor, size / zoom_factor)
        })
        .collect()
}

pub(super) fn cursor_position(zoom_factor: f32) -> Option<(f32, f32)> {
    let mtm = MainThreadMarker::new()?;
    // AppKit reports screen coordinates in points already, but with the origin
    // at the bottom-left of the *primary* display; winit (and so egui's window
    // geometry) uses a top-left origin.
    let primary = NSScreen::screens(mtm).firstObject()?.frame();
    let point = NSEvent::mouseLocation();
    Some((
        point.x as f32 / zoom_factor,
        (primary.size.height - point.y) as f32 / zoom_factor,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn game_window_selection_ignores_strips_and_fails_closed_on_ties() {
        let window = |number, width, height| Candidate {
            number,
            width,
            height,
        };
        let game = window(504, 1920.0, 1080.0);
        let titlebar = window(689, 1920.0, 44.0);
        assert_eq!(select_game_window(&[]), Ok(None));
        assert_eq!(select_game_window(&[game]), Ok(Some(504)));
        assert_eq!(select_game_window(&[titlebar, game]), Ok(Some(504)));
        assert_eq!(
            select_game_window(&[window(7, 1.0, 1.0), game]),
            Ok(Some(504))
        );
        assert_eq!(select_game_window(&[titlebar]), Ok(None));
        assert_eq!(
            select_game_window(&[window(149, 1800.0, 1126.0), window(151, 1800.0, 1169.0)]),
            Err(
                "Multiple windows belong to the linked client; overlay remains hidden. \
                 Candidates: #149 1800x1126, #151 1800x1169."
                    .to_string()
            )
        );
    }

    #[test]
    fn window_server_visibility_requires_visible_normal_window_metadata() {
        for (onscreen, alpha, layer, expected) in [
            (true, 1.0, 0, true),
            (false, 1.0, 0, false),
            (true, 0.0, 0, false),
            (true, 1.0, 1, false),
        ] {
            let onscreen = NSNumber::new_bool(onscreen);
            let alpha = NSNumber::new_f64(alpha);
            let layer = NSNumber::new_isize(layer);
            let info: Retained<NSDictionary<NSString, AnyObject>> = NSDictionary::from_slices(
                &[
                    ns_string!("kCGWindowIsOnscreen"),
                    ns_string!("kCGWindowAlpha"),
                    ns_string!("kCGWindowLayer"),
                ],
                &[&*onscreen, &*alpha, &*layer],
            );
            assert_eq!(window_visible(&info), Ok(expected));
        }
        let missing = NSDictionary::<NSString, AnyObject>::new();
        assert!(window_visible(&missing).is_err());
        // Off-screen windows omit the optional on-screen key entirely.
        let alpha = NSNumber::new_f64(1.0);
        let layer = NSNumber::new_isize(0);
        let offscreen: Retained<NSDictionary<NSString, AnyObject>> = NSDictionary::from_slices(
            &[ns_string!("kCGWindowAlpha"), ns_string!("kCGWindowLayer")],
            &[&*alpha, &*layer],
        );
        assert_eq!(window_visible(&offscreen), Ok(false));
        let invalid: Retained<NSDictionary<NSString, AnyObject>> =
            NSDictionary::from_slices(&[ns_string!("kCGWindowLayer")], &[ns_string!("unknown")]);
        assert!(window_visible(&invalid).is_err());
    }
}
