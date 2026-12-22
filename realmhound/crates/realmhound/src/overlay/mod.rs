//! Floating, always-on-top overlay windows drawn over the game client.
//!
//! Two overlays are provided: Live Combat, showing the boss fight currently in
//! progress, and Live Loot, tallying the bags that have dropped this
//! session. Both are separate native windows (egui *immediate viewports*) so
//! they can sit over a fullscreen game client while the main RealmHound window
//! stays on another monitor or minimized.
//!
//! Shared behaviour, provided here and reused by both overlays:
//!
//! - Undecorated and transparent, with a rounded translucent backdrop so the
//!   game stays visible underneath.
//! - **Locked** overlays pass every mouse event straight through to the game, so
//!   the user can shoot "through" the panel. The title bar, the tab strips, the
//!   scrollbars and the Live Combat rows' name labels are the exceptions: they stay live
//!   so a locked overlay can still be unlocked, navigated, scrolled and copied
//!   from. A locked overlay is also made
//!   non-resizable, because the window manager would otherwise resize it from
//!   the very edges those live regions sit on. Unlocking restores dragging and
//!   resizing via the title bar and the bottom-right grip.
//! - Never takes focus. Clicking an overlay must not pull input away from the
//!   game; the native tweaks in [`platform`] enforce this where the windowing
//!   layer cannot.
//! - Hidden unless a verified linked game window is visible and unminimized,
//!   with either the linked game or RealmHound foreground. Unknown attachment
//!   and inspection errors hide overlays on every platform.
//! - Position, size and chrome state round-trip through
//!   [`realmhound_core::settings::OverlaySettings`].

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
#[cfg(any(windows, target_os = "linux"))]
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, CornerRadius, RichText};
use realmhound_core::combat::LiveFightSnapshot;
#[cfg(test)]
use realmhound_core::loot::ProcessedLootDrop;
use realmhound_core::settings::{OverlaySettings, OverlayWindowSettings, Settings};
use realmhound_core::stream::ConnectionKey;

use crate::panels::loot_filters::{LootFilters, PropertyFilters};
use crate::rendering::SpriteRenderer;

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod game;
mod live_combat;
mod live_loot;
pub mod platform;

/// Window title prefixes. [`platform`] uses them to tell one overlay's windows
/// from the other's, so they must stay unique and stable. The title actually
/// given to a window appends [`next_generation`].
const LIVE_COMBAT_TITLE: &str = "RealmHound Live Combat";
const LIVE_LOOT_TITLE: &str = "RealmHound Live Loot";

/// Source of the per-window suffix that makes every native overlay title
/// unique.
///
/// eframe drops and rebuilds a viewport's window whenever the viewport is
/// pruned or its builder asks for a recreate, and on macOS the outgoing
/// `NSWindow` can outlive that drop: AppKit keeps closed-but-not-yet-released
/// windows in `NSApplication::windows`. Matching on a fixed title therefore
/// risks promoting and raising a dead window, which puts a frozen frame from a
/// previous instance back on screen under the live overlay -- the "ghost"
/// overlay that darkens when clicked, because the click reorders it to the
/// front. Stamping a generation into the title makes "the window we are
/// rendering" unambiguous and lets [`platform::dismiss_stale`] retire the rest.
static WINDOW_GENERATION: AtomicU64 = AtomicU64::new(0);

fn next_generation() -> u64 {
    WINDOW_GENERATION.fetch_add(1, Ordering::Relaxed)
}

/// Height of the chrome row holding the title and its buttons.
pub(super) const TITLE_BAR_H: f32 = 20.0;
/// Side of the square bottom-right resize grip.
const GRIP: f32 = 12.0;
/// Smallest useful overlay size; below this the rows stop being readable.
const MIN_W: f32 = 180.0;
const MIN_H: f32 = 64.0;
/// Inner height of a minimized overlay: the title bar plus the frame margins.
const COLLAPSED_H: f32 = TITLE_BAR_H + 10.0;

/// How often the native promotion is re-applied.
///
/// The window level is not sticky: switching Spaces on macOS, or another app
/// claiming topmost on Windows, can demote the overlay. Re-asserting on a timer
/// is cheap (a title lookup plus a couple of setters) and keeps the overlay up
/// without a per-frame native call.
const PROMOTE_INTERVAL: Duration = Duration::from_secs(2);
const PROMOTE_RETRY_INTERVAL: Duration = Duration::from_millis(100);

/// How often a locked overlay polls the pointer to decide whether to suspend
/// click-through over its title bar.
const CHROME_POLL_INTERVAL: Duration = Duration::from_millis(100);

const DETACHED_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Overlay refresh rate while something on screen is actually moving.
///
/// An overlay is an *immediate* viewport, so one overlay frame is also a full
/// re-layout and repaint of the main window plus a vsynced buffer swap per
/// window. Running that at the display's rate would make an open overlay cost
/// more than the rest of the app put together, on a machine that is
/// simultaneously running the game the overlay sits on top of. 20 fps is far
/// more than a damage readout needs.
const ACTIVE_FRAME_INTERVAL: Duration = Duration::from_millis(50);

/// Keep-alive refresh rate when no fight is running.
///
/// Not zero: the overlays must keep presenting fresh frames rather than
/// whatever the windowing layer last left in the back buffer. Everything that
/// *changes* while idle (a loot drop, a new fight) already wakes the UI through
/// the worker, so this only has to cover the buffers.
const IDLE_FRAME_INTERVAL: Duration = Duration::from_millis(500);

/// Height of the band, measured from the top of the window, that counts as the
/// title bar for pointer hit-testing. Covers the button row plus the frame's
/// top margin.
const CHROME_HIT_H: f32 = TITLE_BAR_H + 10.0;

/// Width of the band, measured from the right edge of a scroll area, that
/// counts as its scrollbar for pointer hit-testing. Covers the solid bar, its
/// inner margin and the frame's right margin.
const SCROLL_HIT_W: f32 = 16.0;

/// Inset of a chrome tooltip from the window edges.
const TOOLTIP_MARGIN: f32 = 6.0;

/// Title-bar glyphs, restricted to characters the app's embedded fonts
/// actually have. Several obvious choices (U+2715 close, U+25A1 and U+2610 for
/// restore, U+21BA for reset) are absent from Noto Sans and Noto Emoji and draw
/// as empty tofu boxes; `chrome_glyphs_render` guards against that returning.
///
/// The lock toggle is the exception: see [`lock_button`].
const CLOSE_GLYPH: &str = "\u{2716}";
const MINIMIZE_GLYPH: &str = "\u{2212}";
const RESTORE_GLYPH: &str = "+";
/// The Live Loot overlay's reset button, guarded by the same test.
pub(super) const RESET_GLYPH: &str = "\u{1F504}";

/// Backdrop color of every overlay, before opacity is applied.
const BACKDROP: Color32 = Color32::from_rgb(15, 15, 18);
/// Divider colour: a faint white wash, so the rule reads as a lift off the
/// backdrop rather than a line drawn on it.
const DIVIDER: Color32 = Color32::from_rgba_premultiplied(20, 20, 20, 20);
/// Scrollbar track and handle. The app theme draws both in the same grey, which
/// is invisible against the overlay's near-black backdrop.
const SCROLL_TRACK: Color32 = Color32::from_rgb(32, 32, 38);
const SCROLL_HANDLE: Color32 = Color32::from_gray(95);
const SCROLL_HANDLE_HOVER: Color32 = Color32::from_gray(130);
const SCROLL_HANDLE_DRAG: Color32 = Color32::from_gray(160);

/// The vertical list every overlay body scrolls.
pub(super) fn scroll_rows<R>(
    ui: &mut egui::Ui,
    id_salt: &str,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::scroll_area::ScrollAreaOutput<R> {
    let area = egui::ScrollArea::vertical()
        .id_salt(id_salt)
        .auto_shrink([false, false]);
    styled_scroll(ui, area, add_contents)
}

/// Virtualized fixed-row-height variant of [`scroll_rows`], preserving the
/// overlay's custom scrollbar colors.
pub(super) fn scroll_rows_virtual<R>(
    ui: &mut egui::Ui,
    id_salt: &str,
    row_height: f32,
    total_rows: usize,
    add_contents: impl FnOnce(&mut egui::Ui, std::ops::Range<usize>) -> R,
) -> egui::scroll_area::ScrollAreaOutput<R> {
    let content_style = ui.style().clone();
    ui.scope(|ui| {
        let visuals = &mut ui.style_mut().visuals;
        visuals.extreme_bg_color = SCROLL_TRACK;
        visuals.widgets.inactive.bg_fill = SCROLL_HANDLE;
        visuals.widgets.hovered.bg_fill = SCROLL_HANDLE_HOVER;
        visuals.widgets.active.bg_fill = SCROLL_HANDLE_DRAG;
        egui::ScrollArea::vertical()
            .id_salt(id_salt)
            .auto_shrink([false, false])
            .show_rows(ui, row_height, total_rows, |ui, range| {
                ui.set_style(content_style);
                add_contents(ui, range)
            })
    })
    .inner
}

/// Viewport-culled variant of [`scroll_rows`], preserving the overlay's custom
/// scrollbar colors.
pub(super) fn scroll_viewport<R>(
    ui: &mut egui::Ui,
    id_salt: &str,
    add_contents: impl FnOnce(&mut egui::Ui, egui::Rect) -> R,
) -> egui::scroll_area::ScrollAreaOutput<R> {
    let content_style = ui.style().clone();
    ui.scope(|ui| {
        let visuals = &mut ui.style_mut().visuals;
        visuals.extreme_bg_color = SCROLL_TRACK;
        visuals.widgets.inactive.bg_fill = SCROLL_HANDLE;
        visuals.widgets.hovered.bg_fill = SCROLL_HANDLE_HOVER;
        visuals.widgets.active.bg_fill = SCROLL_HANDLE_DRAG;
        egui::ScrollArea::vertical()
            .id_salt(id_salt)
            .auto_shrink([false, false])
            .show_viewport(ui, |ui, viewport| {
                ui.set_style(content_style);
                add_contents(ui, viewport)
            })
    })
    .inner
}

/// Show `area` with a scrollbar that is visible against the backdrop. Only the
/// bar is restyled; `add_contents` runs with the caller's style.
pub(super) fn styled_scroll<R>(
    ui: &mut egui::Ui,
    area: egui::ScrollArea,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::scroll_area::ScrollAreaOutput<R> {
    let content_style = ui.style().clone();
    ui.scope(|ui| {
        let visuals = &mut ui.style_mut().visuals;
        visuals.extreme_bg_color = SCROLL_TRACK;
        visuals.widgets.inactive.bg_fill = SCROLL_HANDLE;
        visuals.widgets.hovered.bg_fill = SCROLL_HANDLE_HOVER;
        visuals.widgets.active.bg_fill = SCROLL_HANDLE_DRAG;
        area.show(ui, |ui| {
            ui.set_style(content_style);
            add_contents(ui)
        })
    })
    .inner
}

/// A thin, low-contrast horizontal rule spanning the overlay's width.
pub(super) fn divider(ui: &mut egui::Ui) {
    let (rect, _) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 6.0), egui::Sense::hover());
    ui.painter().hline(
        rect.x_range(),
        rect.center().y,
        egui::Stroke::new(1.0_f32, DIVIDER),
    );
}

/// Per-window runtime state that is deliberately *not* persisted.
struct WindowRuntime {
    title: &'static str,
    /// The title the *current* native window was opened with: [`Self::title`]
    /// plus a generation suffix. Empty until the window is first built.
    native_title: String,
    id: egui::ViewportId,
    /// Built once when the window first opens and then reused verbatim.
    ///
    /// egui diffs the builder against the previous frame's and turns any change
    /// into a viewport command. Rebuilding it each frame from the persisted
    /// geometry would therefore fight the user: they drag the window, we write
    /// the new position into settings, and the next frame's builder shoves the
    /// window back. Freezing the builder keeps the diff empty and leaves
    /// runtime changes to explicit [`egui::ViewportCommand`]s.
    builder: Option<egui::ViewportBuilder>,
    /// Last pass-through state pushed to the backend, so the command is only
    /// sent on an actual change.
    passthrough: Option<bool>,
    /// Last minimized state pushed to the backend, for the same reason.
    minimized: Option<bool>,
    /// Last resizable state pushed to the backend, for the same reason.
    resizable: Option<bool>,
    /// Last native visibility pushed to the backend, for the same reason.
    visible: Option<bool>,
    /// A pass-through or resizable change went out last frame. winit applies
    /// either by rewriting the window's whole native style, which drops the
    /// tweaks [`platform::promote`] added, so they are re-applied next frame
    /// rather than up to [`PROMOTE_INTERVAL`] later. Failed preparation also
    /// keeps this set until a retry succeeds.
    restyled: bool,
    /// Whether the window reported itself covered on the previous promote tick.
    /// [`platform::order_front`] is edge-triggered on it.
    hidden: bool,
    last_promoted: Option<Instant>,
    next_promotion_retry: Option<Instant>,
    promotion_failed_since: Option<Instant>,
    promotion_warned: bool,
    /// Where [`OverlayManager::reset_positions`] wants the open window moved,
    /// in physical pixels so it lands correctly whatever display scale the
    /// window is currently on.
    pending_position: Option<egui::Pos2>,
}

impl WindowRuntime {
    fn new(title: &'static str) -> Self {
        Self {
            title,
            native_title: String::new(),
            id: egui::ViewportId::from_hash_of(title),
            builder: None,
            passthrough: None,
            minimized: None,
            resizable: None,
            visible: None,
            restyled: false,
            hidden: false,
            last_promoted: None,
            next_promotion_retry: None,
            promotion_failed_since: None,
            promotion_warned: false,
            pending_position: None,
        }
    }

    /// Forget the native window so the next open rebuilds it from the persisted
    /// geometry.
    ///
    /// Called every frame the overlay is hidden, so the native teardown is
    /// gated on there having been a window to tear down.
    fn closed(&mut self) {
        if self.builder.is_some() {
            // eframe prunes the viewport after this frame, but on macOS the
            // `NSWindow` can outlive that; take it off screen while we still
            // know which one it is.
            platform::dismiss_stale(self.title, "");
        }
        self.builder = None;
        self.native_title.clear();
        self.passthrough = None;
        self.minimized = None;
        self.resizable = None;
        self.visible = None;
        self.restyled = false;
        self.hidden = false;
        self.last_promoted = None;
        self.next_promotion_retry = None;
        self.promotion_failed_since = None;
        self.promotion_warned = false;
        self.pending_position = None;
    }

    fn record_promotion_result(&mut self, ok: bool, attached: bool) {
        if ok {
            self.last_promoted = Some(Instant::now());
            self.next_promotion_retry = None;
            self.promotion_failed_since = None;
            self.promotion_warned = false;
            return;
        }
        let now = Instant::now();
        self.next_promotion_retry = Some(now + PROMOTE_RETRY_INTERVAL);
        if attached {
            let since = *self.promotion_failed_since.get_or_insert(now);
            if !self.promotion_warned && now.duration_since(since) >= PROMOTE_INTERVAL {
                self.promotion_warned = true;
                tracing::warn!(
                    "[OVERLAY] native promotion still pending for {:?}; overlay may stay hidden",
                    self.native_title
                );
            }
        }
    }

    fn builder_for(&mut self, cfg: &OverlayWindowSettings) -> egui::ViewportBuilder {
        if let Some(builder) = &self.builder {
            return builder.clone();
        }
        // A persisted-minimized overlay opens collapsed, so there is no flash of
        // full-size chrome before `sync_native` sends the resize.
        let (min_h, height) = if cfg.minimized {
            (COLLAPSED_H, COLLAPSED_H)
        } else {
            (MIN_H, cfg.height.max(MIN_H))
        };
        self.native_title = format!("{} #{}", self.title, next_generation());
        tracing::debug!("[OVERLAY] opening window {:?}", self.native_title);
        let mut builder = egui::ViewportBuilder::default()
            .with_title(&self.native_title)
            .with_decorations(false)
            // Native preparation must precede the first map/show.
            .with_visible(false)
            // On Windows, DWM composition is applied natively by
            // `platform::promote`; requesting a transparent window there only
            // trips eframe's WGL probe (see `main`).
            .with_transparent(!cfg!(windows))
            .with_resizable(!cfg.locked)
            .with_always_on_top()
            .with_taskbar(false)
            // Opening the overlay must never pull focus off the game.
            .with_active(false)
            .with_inner_size([cfg.width.max(MIN_W), height])
            .with_min_inner_size([MIN_W, min_h])
            .with_mouse_passthrough(cfg.locked);
        if let (Some(x), Some(y)) = (cfg.x, cfg.y) {
            if x.is_finite() && y.is_finite() {
                builder = builder.with_position([x, y]);
            }
        }
        self.visible = Some(false);
        self.builder.insert(builder).clone()
    }

    fn set_visible(&mut self, ctx: &egui::Context, visible: bool) -> bool {
        if self.visible == Some(visible) {
            return true;
        }
        #[cfg(target_os = "macos")]
        let changed = {
            let _ = ctx;
            platform::set_visible(&self.native_title, visible)
        };
        #[cfg(not(target_os = "macos"))]
        let changed = {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(visible));
            #[cfg(windows)]
            {
                self.restyled = true;
            }
            true
        };
        if changed {
            self.visible = Some(visible);
        }
        changed
    }

    fn show_when_ready(&mut self, ctx: &egui::Context) {
        if self.visible == Some(true) {
            return;
        }
        if self.last_promoted.is_some() && self.next_promotion_retry.is_none() && !self.restyled {
            if self.set_visible(ctx, true) {
                #[cfg(not(target_os = "macos"))]
                {
                    self.hidden = platform::order_front(&self.native_title, false);
                }
                return;
            }
            self.restyled = true;
            self.next_promotion_retry = Some(Instant::now() + PROMOTE_RETRY_INTERVAL);
        }
        ctx.request_repaint_after(PROMOTE_RETRY_INTERVAL);
    }

    /// Push a pass-through change and re-assert the native promotion on a timer.
    fn sync_native(
        &mut self,
        ctx: &egui::Context,
        cfg: &OverlayWindowSettings,
        passthrough: bool,
        attached: bool,
        entered_game: bool,
    ) {
        let restyled = std::mem::take(&mut self.restyled);
        if !attached || !cfg.visible {
            self.set_visible(ctx, false);
        }
        if self.passthrough != Some(passthrough) {
            ctx.send_viewport_cmd(egui::ViewportCommand::MousePassthrough(passthrough));
            self.passthrough = Some(passthrough);
            self.restyled = true;
        }
        if self.minimized != Some(cfg.minimized) {
            // The minimum has to move first, or it would clamp the collapse.
            let (min_h, height) = if cfg.minimized {
                (COLLAPSED_H, COLLAPSED_H)
            } else {
                (MIN_H, cfg.height.max(MIN_H))
            };
            let width = cfg.width.max(MIN_W);
            ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(egui::vec2(
                MIN_W, min_h,
            )));
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(width, height)));
            self.minimized = Some(cfg.minimized);
        }
        // An undecorated window is still resizable from its edges by the window
        // manager itself (winit asks macOS for `Borderless | Resizable`), and
        // the scrollbar gutter a locked overlay keeps live sits right on one.
        // Taking the style bit away is the only way to stop the drag.
        if self.resizable != Some(!cfg.locked) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Resizable(!cfg.locked));
            self.resizable = Some(!cfg.locked);
            self.restyled = true;
        }
        let due = restyled
            || self
                .last_promoted
                .is_none_or(|at| at.elapsed() >= PROMOTE_INTERVAL);
        if due {
            let now = Instant::now();
            if let Some(retry) = self.next_promotion_retry.filter(|&retry| retry > now) {
                self.restyled = true;
                if attached {
                    ctx.request_repaint_after(retry - now);
                }
                return;
            }
            // Retire leftovers first: raising the live window afterwards leaves
            // it on top even if the stale one was in front a moment ago.
            platform::dismiss_stale(self.title, &self.native_title);
            if platform::promote(&self.native_title) {
                if attached && self.visible == Some(true) {
                    self.hidden = platform::order_front(&self.native_title, self.hidden);
                }
                self.record_promotion_result(true, attached);
            } else {
                self.restyled = true;
                self.record_promotion_result(false, attached);
                if attached {
                    ctx.request_repaint_after(PROMOTE_RETRY_INTERVAL);
                }
            }
        } else if entered_game && attached && self.visible == Some(true) {
            #[cfg(not(target_os = "macos"))]
            {
                self.hidden = platform::order_front(&self.native_title, self.hidden);
            }
            #[cfg(target_os = "macos")]
            let _ = entered_game;
        }
        #[cfg(not(target_os = "macos"))]
        if attached && cfg.visible {
            self.show_when_ready(ctx);
        }
    }
}

/// Background cursor hit-tester for locked overlays on Windows and Linux.
///
/// Instead of waking the UI thread at 10 Hz (`CHROME_POLL_INTERVAL`) just to
/// check whether the pointer entered/left a locked overlay's interactive
/// chrome, this thread polls `platform::cursor_position` off the UI thread and
/// calls `ctx.request_repaint()` only when `over_chrome` flips.
#[cfg(any(windows, target_os = "linux"))]
struct ChromePoller {
    shared: Arc<(Mutex<ChromePollState>, Condvar)>,
    join: Option<std::thread::JoinHandle<()>>,
}

#[cfg(any(windows, target_os = "linux"))]
#[derive(Default)]
struct ChromePollState {
    slots: [Option<ChromeTarget>; 2],
    stopped: bool,
}

#[cfg(any(windows, target_os = "linux"))]
#[derive(Clone)]
struct ChromeTarget {
    client: egui::Rect,
    hits: HitRegions,
    pixels_per_point: f32,
    zoom_factor: f32,
    last_over: bool,
}

#[cfg(any(windows, target_os = "linux"))]
impl Default for ChromePoller {
    fn default() -> Self {
        Self {
            shared: Arc::new((Mutex::new(ChromePollState::default()), Condvar::new())),
            join: None,
        }
    }
}

#[cfg(any(windows, target_os = "linux"))]
impl ChromePoller {
    fn ensure_started(&mut self, ctx: &egui::Context) {
        if self.join.is_some() {
            return;
        }
        let shared = Arc::clone(&self.shared);
        let ctx = ctx.clone();
        if let Ok(handle) = std::thread::Builder::new()
            .name("overlay-chrome-poller".into())
            .spawn(move || {
                let (lock, cvar) = &*shared;
                loop {
                    let snapshot = {
                        let mut guard = match lock.lock() {
                            Ok(g) => g,
                            Err(_) => return,
                        };
                        // Sleep until at least one locked overlay is active or shutdown begins.
                        while !guard.stopped && guard.slots.iter().all(Option::is_none) {
                            guard = match cvar.wait(guard) {
                                Ok(g) => g,
                                Err(_) => return,
                            };
                        }
                        if guard.stopped {
                            return;
                        }
                        guard.slots.clone()
                    };

                    // Query OS cursor position outside the lock so X11 IPC does
                    // not block the UI thread's `update_slot` calls.
                    let mut results: [Option<bool>; 2] = [None, None];
                    for (idx, target) in snapshot.iter().enumerate() {
                        if let Some(target) = target {
                            let over = platform::cursor_position(
                                target.pixels_per_point,
                                target.zoom_factor,
                            )
                            .is_some_and(|(x, y)| {
                                target
                                    .hits
                                    .contains_in_viewport(target.client, egui::pos2(x, y))
                            });
                            results[idx] = Some(over);
                        }
                    }

                    let (changed, should_wait) = {
                        let mut guard = match lock.lock() {
                            Ok(g) => g,
                            Err(_) => return,
                        };
                        if guard.stopped {
                            return;
                        }
                        let mut changed = false;
                        for (slot, over) in guard.slots.iter_mut().zip(results) {
                            if let (Some(target), Some(over)) = (slot.as_mut(), over) {
                                if over != target.last_over {
                                    target.last_over = over;
                                    changed = true;
                                }
                            }
                        }
                        (changed, guard.slots.iter().any(Option::is_some))
                    };

                    if changed {
                        ctx.request_repaint();
                    }
                    if should_wait {
                        // Wait for the next poll interval (or an early wake on shutdown).
                        let guard = match lock.lock() {
                            Ok(g) => g,
                            Err(_) => return,
                        };
                        if guard.stopped {
                            return;
                        }
                        let _ = cvar.wait_timeout(guard, CHROME_POLL_INTERVAL);
                    }
                }
            })
        {
            self.join = Some(handle);
        }
    }

    fn update_slot(&mut self, ctx: &egui::Context, slot: usize, target: Option<ChromeTarget>) {
        if target.is_some() {
            self.ensure_started(ctx);
        }
        let (lock, cvar) = &*self.shared;
        if let Ok(mut guard) = lock.lock() {
            let was_empty = guard.slots.iter().all(Option::is_none);
            let is_some = target.is_some();
            guard.slots[slot] = target;
            if was_empty && is_some {
                cvar.notify_one();
            }
        }
    }

    fn clear_all(&mut self) {
        let (lock, _) = &*self.shared;
        if let Ok(mut guard) = lock.lock() {
            guard.slots = [None, None];
        }
    }
}

#[cfg(any(windows, target_os = "linux"))]
impl Drop for ChromePoller {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.shared;
        if let Ok(mut guard) = lock.lock() {
            guard.stopped = true;
            cvar.notify_all();
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// Owns both overlay windows and the state they render from.
pub struct OverlayManager {
    live_combat_window: WindowRuntime,
    live_combat: live_combat::LiveCombatOverlay,
    live_loot_window: WindowRuntime,
    live_loot: live_loot::LiveLootOverlay,
    /// The game client the overlays attach to.
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    game: game::GameWindow,
    #[cfg(any(windows, target_os = "linux"))]
    chrome_poller: ChromePoller,
    /// Only an attached, expanded Live Combat window needs worker projections.
    live_combat_demand: Arc<AtomicBool>,
    /// Set once if the backend turned out not to support real child windows, so
    /// the warning is logged a single time instead of every frame.
    embedded_warned: bool,
}

impl Default for OverlayManager {
    fn default() -> Self {
        Self::new()
    }
}

impl OverlayManager {
    pub fn new() -> Self {
        Self {
            live_combat_window: WindowRuntime::new(LIVE_COMBAT_TITLE),
            live_combat: live_combat::LiveCombatOverlay::default(),
            live_loot_window: WindowRuntime::new(LIVE_LOOT_TITLE),
            live_loot: live_loot::LiveLootOverlay::default(),
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            game: game::GameWindow::default(),
            #[cfg(any(windows, target_os = "linux"))]
            chrome_poller: ChromePoller::default(),
            live_combat_demand: Arc::new(AtomicBool::new(false)),
            embedded_warned: false,
        }
    }

    pub fn live_combat_signal(&self) -> Arc<AtomicBool> {
        self.live_combat_demand.clone()
    }

    /// Sync the Live Loot overlay's counters and recent list from the worker's
    /// lossless `LiveLootSnapshot`.
    pub fn sync_live_loot(&mut self, snap: &crate::processing::contract::LiveLootSnapshot) {
        self.live_loot.sync_from_snapshot(snap);
    }

    /// Take whether the user clicked the Live Loot overlay's Reset button, so
    /// the app can forward `ControlMsg::ResetLiveLoot` to the worker.
    pub fn take_live_loot_reset(&mut self) -> bool {
        self.live_loot.take_worker_reset()
    }

    /// Clear the Live Loot tallies (new session / user reset).
    pub fn reset_live_loot(&mut self) {
        self.live_loot.reset();
    }

    /// Move both overlays inside the main RealmHound window, and so onto the
    /// display it is on, stacked from its top-left corner. Call from the root
    /// viewport with the settings write lock held, then save.
    ///
    /// Open windows are moved on their next frame; closed ones open there.
    /// When the platform cannot report the main window's position, the saved
    /// positions are cleared and the OS places the overlays next time they open.
    pub fn reset_positions(&mut self, ctx: &egui::Context, overlays: &mut OverlaySettings) {
        let zoom = ctx.zoom_factor();
        let main = ctx.input(|i| {
            let info = i.raw.viewports.get(&egui::ViewportId::ROOT)?;
            let area = info.outer_rect.or(info.inner_rect)?;
            let scale = info.native_pixels_per_point? * zoom;
            Some((area, scale))
        });
        let windows = [
            (&mut self.live_combat_window, &mut overlays.live_combat),
            (&mut self.live_loot_window, &mut overlays.live_loot),
        ];
        let Some((area, scale)) = main else {
            tracing::info!("[OVERLAY] main window position unknown; clearing overlay positions");
            for (runtime, cfg) in windows {
                runtime.pending_position = None;
                cfg.x = None;
                cfg.y = None;
            }
            return;
        };
        let sizes = windows.each_ref().map(|(_, cfg)| outer_size(cfg));
        let positions = reset_layout(area, sizes);
        for ((runtime, cfg), position) in windows.into_iter().zip(positions) {
            tracing::info!(
                "[OVERLAY] resetting {} position to ({:.0}, {:.0})",
                runtime.title,
                position.x,
                position.y
            );
            cfg.x = Some(position.x);
            cfg.y = Some(position.y);
            runtime.pending_position = runtime.builder.is_some().then_some(position * scale);
        }
    }

    /// Render whichever overlays are enabled. Call once per frame from the root
    /// `eframe::App::update`, before the main window's panels.
    ///
    /// Requires a visible, unminimized window linked to a verified
    /// `main_connection`, with the game or RealmHound foreground. Returns
    /// whether attached overlays need parent updates, including preparation
    /// before their first show and collapsed windows.
    pub fn render(
        &mut self,
        ctx: &egui::Context,
        settings: &Arc<RwLock<Settings>>,
        sprites: &mut SpriteRenderer,
        live: &[Arc<LiveFightSnapshot>],
        main_connection: Option<ConnectionKey>,
    ) -> bool {
        let Ok(s) = settings.read() else {
            self.live_combat_demand.store(false, Ordering::Relaxed);
            return false;
        };
        if !s.overlays.any_visible() {
            drop(s);
            self.live_combat_demand.store(false, Ordering::Relaxed);
            self.live_combat_window.closed();
            self.live_loot_window.closed();
            #[cfg(any(windows, target_os = "linux"))]
            self.chrome_poller.clear_all();
            return false;
        }
        let mut cfg = s.overlays.clone();
        let tracking_any = s.combat_history.tracks_any_group();
        let loot_filters = cfg.live_loot.visible.then(|| {
            (
                LootFilters::from_live_feed_settings(&s.live_feed.filters),
                PropertyFilters::from_live_feed_settings(&s.live_feed.filters),
            )
        });
        drop(s);

        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        let game_poll = self.game.poll(main_connection);
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        let (attached, entered_game) = (game_poll.attached, game_poll.entered_game);
        #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
        let (attached, entered_game) = {
            let _ = main_connection;
            (false, false)
        };

        // Overlays are *immediate* viewports, which eframe can only paint from
        // inside the parent window's update: asking the overlay's own window to
        // redraw just bounces the request to its parent. An idle main window
        // therefore stops refreshing them, and every buffer swap then presents
        // whichever frame is still sitting in the back buffer -- a long-dead
        // fight drawn over the live one. Driving the parent keeps both buffers
        // current for as long as an overlay is on screen.
        //
        // The rate is deliberate, not "as fast as the display will go": the
        // main window is demand-driven everywhere else, and each overlay frame
        // drags its entire UI along.
        let animating =
            cfg.live_combat.visible && !cfg.live_combat.minimized && live.iter().any(|f| !f.ended);
        ctx.request_repaint_after(if !attached {
            DETACHED_POLL_INTERVAL
        } else if animating {
            ACTIVE_FRAME_INTERVAL
        } else {
            IDLE_FRAME_INTERVAL
        });

        let before = cfg.clone();
        let opacity = cfg.clamped_opacity();
        let max_rows = cfg.max_rows();
        let mut combat_visible = false;
        let mut overlays_active = false;

        if cfg.live_combat.visible {
            let mut content = live_combat::LiveCombatContent {
                overlay: &mut self.live_combat,
                fights: live,
                follow: &mut cfg.live_combat_follow_me,
                share_bars: &mut cfg.live_combat_share_bars,
                class_icons: cfg.live_combat_class_icons,
                tracking_any,
                max_rows,
            };
            let embedded = show_window(
                ctx,
                &mut self.live_combat_window,
                &mut cfg.live_combat,
                opacity,
                attached,
                entered_game,
                sprites,
                &mut content,
                #[cfg(any(windows, target_os = "linux"))]
                (&mut self.chrome_poller, 0),
            );
            let active = attached && !embedded && cfg.live_combat.visible;
            overlays_active |= active;
            combat_visible = active && self.live_combat_window.visible == Some(true);
            self.warn_if_embedded(embedded);
        } else {
            self.live_combat_window.closed();
            #[cfg(any(windows, target_os = "linux"))]
            self.chrome_poller.update_slot(ctx, 0, None);
        }

        if let Some((bag_filters, item_filters)) = loot_filters {
            let mut content = live_loot::LiveLootContent {
                overlay: &mut self.live_loot,
                filters: &bag_filters,
                properties: &item_filters,
            };
            let embedded = show_window(
                ctx,
                &mut self.live_loot_window,
                &mut cfg.live_loot,
                opacity,
                attached,
                entered_game,
                sprites,
                &mut content,
                #[cfg(any(windows, target_os = "linux"))]
                (&mut self.chrome_poller, 1),
            );
            overlays_active |= attached && !embedded && cfg.live_loot.visible;
            self.warn_if_embedded(embedded);
        } else {
            self.live_loot_window.closed();
            #[cfg(any(windows, target_os = "linux"))]
            self.chrome_poller.update_slot(ctx, 1, None);
        }

        if cfg.live_combat != before.live_combat
            || cfg.live_loot != before.live_loot
            || cfg.live_combat_follow_me != before.live_combat_follow_me
            || cfg.live_combat_share_bars != before.live_combat_share_bars
        {
            if let Ok(mut s) = settings.write() {
                // Only the state the windows themselves own. Writing the whole
                // struct back would clobber a preference the settings tab
                // changed after this clone was taken.
                s.overlays.live_combat = cfg.live_combat.clone();
                s.overlays.live_loot = cfg.live_loot.clone();
                s.overlays.live_combat_follow_me = cfg.live_combat_follow_me;
                s.overlays.live_combat_share_bars = cfg.live_combat_share_bars;
            }
        }
        self.live_combat_demand.store(
            combat_visible && !cfg.live_combat.minimized,
            Ordering::Relaxed,
        );
        overlays_active
    }

    fn warn_if_embedded(&mut self, embedded: bool) {
        if embedded && !self.embedded_warned {
            self.embedded_warned = true;
            tracing::warn!(
                "[OVERLAY] this backend cannot open child windows; overlays are unavailable"
            );
        }
    }
}

/// What an individual overlay contributes to the shared window frame.
///
/// A trait rather than a pair of closures because both halves need `&mut` on the
/// same overlay state, which two closures captured at once cannot express.
pub(super) trait OverlayContent {
    /// Buttons unique to this overlay, placed left of the shared
    /// lock / minimize / close trio.
    fn title_extras(&mut self, ui: &mut egui::Ui);

    /// The overlay's contents below the title bar. Anything that has to stay
    /// clickable on a locked overlay (tab strips, scrollbars, clickable labels)
    /// must register itself with `hits`.
    fn body(&mut self, ui: &mut egui::Ui, sprites: &mut SpriteRenderer, hits: &mut HitRegions);
}

/// Parts of the body that must keep receiving the mouse while the overlay is
/// locked, in window-local points.
///
/// A locked overlay passes clicks through, so egui never sees a hover and
/// cannot answer "is the pointer on the scrollbar". The regions are therefore
/// collected from the real layout each frame and hit-tested against the OS
/// cursor.
#[derive(Default, Clone)]
pub(super) struct HitRegions(Vec<egui::Rect>);

impl HitRegions {
    pub(super) fn add(&mut self, rect: egui::Rect) {
        if rect.is_positive() {
            self.0.push(rect);
        }
    }

    fn contains(&self, local: egui::Pos2) -> bool {
        self.0.iter().any(|rect| rect.contains(local))
    }

    fn contains_in_viewport(&self, client: egui::Rect, pointer: egui::Pos2) -> bool {
        client.contains(pointer)
            && (chrome_strip(client).contains(pointer)
                || self.contains(pointer - client.min.to_vec2()))
    }
}

/// Open (or update) one overlay window and render its chrome plus content.
///
/// Returns `true` when the backend could not give us a real child window, in
/// which case nothing was drawn.
#[allow(clippy::too_many_arguments)]
fn show_window(
    ctx: &egui::Context,
    runtime: &mut WindowRuntime,
    cfg: &mut OverlayWindowSettings,
    opacity: f32,
    attached: bool,
    entered_game: bool,
    sprites: &mut SpriteRenderer,
    content: &mut dyn OverlayContent,
    #[cfg(any(windows, target_os = "linux"))] poller: (&mut ChromePoller, usize),
) -> bool {
    let builder = runtime.builder_for(cfg);
    let id = runtime.id;
    let title = runtime.title;
    let mut embedded = false;
    #[cfg(any(windows, target_os = "linux"))]
    let mut poll_target: Option<ChromeTarget> = None;

    ctx.show_viewport_immediate(id, builder, |ctx, class| {
        if class == egui::ViewportClass::Embedded {
            embedded = true;
            return;
        }

        if ctx.input(|i| i.viewport().close_requested()) {
            cfg.visible = false;
        }
        let repositioned = runtime.pending_position.take().map(|physical| {
            let position = physical / ctx.pixels_per_point();
            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(position));
            cfg.x = Some(position.x);
            cfg.y = Some(position.y);
        });
        if !attached {
            // Keep the window alive but off screen while the game is not in
            // front, so reattaching does not pay for a fresh native window.
            runtime.sync_native(ctx, cfg, cfg.locked, attached, false);
            return;
        }
        // The reported geometry still predates the move this frame.
        if repositioned.is_none() {
            persist_geometry(ctx, cfg);
        }

        // The backdrop is painted by hand rather than by the panel's frame so
        // it can be sequenced after `wipe_buffer`; a frame fill is emitted
        // before anything the closure draws.
        let frame = egui::Frame::NONE.inner_margin(egui::Margin::symmetric(6, 4));

        // Only the backdrop takes the opacity. Fading the text along with it
        // (which is all a window-opacity overlay can do) makes the numbers
        // unreadable against a bright game background, which defeats the point.
        let mut hits = HitRegions::default();
        egui::CentralPanel::default().frame(frame).show(ctx, |ui| {
            wipe_buffer(ui);
            ui.painter().rect_filled(
                ui.ctx().viewport_rect(),
                CornerRadius::same(8),
                BACKDROP.gamma_multiply(perceptual_alpha(opacity)),
            );
            // Floating scrollbars only materialize on hover, and a locked
            // overlay never sees a hover, so the user would have nothing to aim
            // at. A solid bar is always there to grab.
            ui.style_mut().spacing.scroll = egui::style::ScrollStyle::solid();
            chrome(ui, title, cfg, content);
            if !cfg.minimized {
                divider(ui);
                content.body(ui, sprites, &mut hits);
                resize_grip(ui, cfg.locked);
            }
        });

        // A locked overlay passes clicks through to the game, but its own title
        // bar must stay usable or the only way back out is the settings window,
        // and its tabs and scrollbars must stay usable without unlocking first.
        // Pass-through is dropped while the pointer is over any of them.
        let over_chrome = cfg.locked && pointer_over_interactive(ctx, &hits);
        #[cfg(any(windows, target_os = "linux"))]
        if cfg.locked {
            if let Some(client) = ctx.input(|i| i.viewport().inner_rect.or(i.viewport().outer_rect))
            {
                poll_target = Some(ChromeTarget {
                    client,
                    hits,
                    pixels_per_point: ctx.pixels_per_point(),
                    zoom_factor: ctx.zoom_factor(),
                    last_over: over_chrome,
                });
            }
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        if cfg.locked {
            // macOS AppKit cursor queries require the main thread, so keep
            // polling on the UI thread there.
            ctx.request_repaint_after(CHROME_POLL_INTERVAL);
        }
        if platform::continue_drag() {
            // A natively driven move/resize follows the pointer frame by frame.
            ctx.request_repaint();
        }

        // Viewport commands target whichever viewport is current, so this has to
        // run inside the callback: from outside it would reconfigure the main
        // window instead. Last, so this frame's chrome clicks are included.
        runtime.sync_native(ctx, cfg, cfg.locked && !over_chrome, attached, entered_game);
    });

    #[cfg(any(windows, target_os = "linux"))]
    poller.0.update_slot(ctx, poller.1, poll_target);

    // Windows rewrites extended styles when queued visibility/style commands
    // are applied. Restore no-activation before returning to the event loop.
    #[cfg(windows)]
    if !embedded && runtime.restyled && runtime.next_promotion_retry.is_none() {
        if platform::promote(&runtime.native_title) {
            runtime.restyled = false;
            runtime.record_promotion_result(true, attached);
        } else {
            runtime.record_promotion_result(false, attached);
            if attached {
                ctx.request_repaint_after(PROMOTE_RETRY_INTERVAL);
            }
        }
    }

    // winit's macOS Visible(true) makes the window key. Order it non-key only
    // after the hidden viewport has painted its first buffer.
    #[cfg(target_os = "macos")]
    if !embedded && attached && cfg.visible {
        runtime.show_when_ready(ctx);
    }

    if !cfg.visible {
        runtime.closed();
    }
    embedded
}

/// Erase the overlay window's colour buffer as the first thing in its draw
/// list.
///
/// eframe clears an immediate viewport before painting it, but that clear is
/// issued straight after a GL context switch and does not reliably survive one
/// on macOS -- the same hazard its own "early clear doesn't take on Mac with
/// multiple viewports" workaround covers for the root window. Whatever the
/// previous swap left behind then shows through the translucent backdrop, which
/// is how a stale "No fight in progress" frame ends up sitting under live rows.
/// A clear submitted as a paint callback runs in the overlay's own command
/// stream, immediately before its first shape, so nothing can reorder it away.
fn wipe_buffer(ui: &egui::Ui) {
    let rect = ui.ctx().viewport_rect();
    ui.painter().add(egui::PaintCallback {
        rect,
        callback: Arc::new(eframe::egui_glow::CallbackFn::new(|_, painter| {
            use eframe::glow::HasContext as _;

            let gl = painter.gl();
            // SAFETY: the painter hands us its current context, and egui_glow
            // re-applies its own render state after the callback returns.
            unsafe {
                gl.disable(eframe::glow::SCISSOR_TEST);
                gl.clear_color(0.0, 0.0, 0.0, 0.0);
                gl.clear(eframe::glow::COLOR_BUFFER_BIT);
            }
        })),
    });
}

/// Whether the OS pointer is over a part of this overlay that has to keep
/// working while locked: the title bar, plus whatever the body registered.
///
/// Asks the platform rather than egui because a click-through window receives
/// no pointer events at all.
fn pointer_over_interactive(ctx: &egui::Context, hits: &HitRegions) -> bool {
    let Some(client) = ctx.input(|i| i.viewport().inner_rect.or(i.viewport().outer_rect)) else {
        return false;
    };
    let Some((x, y)) = platform::cursor_position(ctx.pixels_per_point(), ctx.zoom_factor()) else {
        return false;
    };
    hits.contains_in_viewport(client, egui::pos2(x, y))
}

/// The title-bar band of a window at `outer`, in screen points.
fn chrome_strip(outer: egui::Rect) -> egui::Rect {
    egui::Rect::from_min_max(
        outer.min,
        egui::pos2(outer.max.x, outer.min.y + CHROME_HIT_H),
    )
}

/// The vertical scrollbar gutter of a scroll area, or `None` when its content
/// fit and no bar is in play.
pub(super) fn scrollbar_hit<R>(
    output: &egui::scroll_area::ScrollAreaOutput<R>,
) -> Option<egui::Rect> {
    let inner = output.inner_rect;
    if output.content_size.y <= inner.height() + 0.5 {
        return None;
    }
    Some(egui::Rect::from_min_max(
        egui::pos2(inner.max.x - SCROLL_HIT_W, inner.min.y),
        egui::pos2(inner.max.x + SCROLL_HIT_W, inner.max.y),
    ))
}

/// Gap between a reset overlay and the edge of the main window, and between
/// the two overlays.
const RESET_MARGIN: f32 = 24.0;

/// The size an overlay's window currently takes up on screen.
fn outer_size(cfg: &OverlayWindowSettings) -> egui::Vec2 {
    let height = if cfg.minimized {
        COLLAPSED_H
    } else {
        cfg.height.max(MIN_H)
    };
    egui::vec2(cfg.width.max(MIN_W), height)
}

/// Positions for windows of `sizes` stacked from the top-left of `area`,
/// each kept inside it where it fits so none can end up off that display.
fn reset_layout<const N: usize>(area: egui::Rect, sizes: [egui::Vec2; N]) -> [egui::Pos2; N] {
    let mut y = area.min.y + RESET_MARGIN;
    sizes.map(|size| {
        let max = (area.max - size).max(area.min);
        let position = egui::pos2(area.min.x + RESET_MARGIN, y).clamp(area.min, max);
        y = position.y + size.y + RESET_MARGIN;
        position
    })
}

/// Mirror the window's live geometry into the persisted settings.///
/// Updates are deadbanded to whole pixels: the window manager reports
/// fractional positions on scaled displays, and reacting to that jitter would
/// mark the settings dirty on every frame.
fn persist_geometry(ctx: &egui::Context, cfg: &mut OverlayWindowSettings) {
    fn moved(current: Option<f32>, next: f32) -> bool {
        current.is_none_or(|value| (value - next).abs() >= 1.0)
    }

    let (outer, inner) = ctx.input(|i| (i.viewport().outer_rect, i.viewport().inner_rect));
    if let Some(rect) = outer {
        if rect.min.x.is_finite() && rect.min.y.is_finite() {
            if moved(cfg.x, rect.min.x) {
                cfg.x = Some(rect.min.x);
            }
            if moved(cfg.y, rect.min.y) {
                cfg.y = Some(rect.min.y);
            }
        }
    }
    // A minimized overlay is collapsed to its title bar; persisting that as the
    // window size would lose the restored height.
    if cfg.minimized {
        return;
    }
    if let Some(rect) = inner {
        if rect.width() >= MIN_W && (cfg.width - rect.width()).abs() >= 1.0 {
            cfg.width = rect.width();
        }
        if rect.height() >= MIN_H && (cfg.height - rect.height()).abs() >= 1.0 {
            cfg.height = rect.height();
        }
    }
}

/// The shared title bar: drag handle, overlay-specific buttons, then
/// lock / minimize / close.
fn chrome(
    ui: &mut egui::Ui,
    title: &str,
    cfg: &mut OverlayWindowSettings,
    content: &mut dyn OverlayContent,
) {
    let locked = cfg.locked;
    ui.horizontal(|ui| {
        ui.set_height(TITLE_BAR_H);

        // The whole bar is the drag handle, since dragging is the only way to
        // move an undecorated window. Registered *before* the buttons so they
        // layer on top of it and keep receiving their own clicks. A locked
        // overlay ignores the mouse entirely, so it gets no handle at all.
        if !locked {
            let bar = ui.available_rect_before_wrap();
            let response = ui.interact(bar, ui.id().with("overlay_drag"), egui::Sense::drag());
            if response.drag_started() {
                begin_drag(ui.ctx(), platform::DragKind::Move);
            }
        }

        ui.label(
            RichText::new(short_title(title))
                .size(11.0)
                .color(Color32::from_gray(170)),
        );

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if chrome_button(ui, CLOSE_GLYPH, "Hide this overlay").clicked() {
                cfg.visible = false;
            }
            let (glyph, tip) = if cfg.minimized {
                (RESTORE_GLYPH, "Restore the overlay contents")
            } else {
                (MINIMIZE_GLYPH, "Collapse to the title bar")
            };
            if chrome_button(ui, glyph, tip).clicked() {
                cfg.minimized = !cfg.minimized;
            }
            let tip = if locked {
                "Unlock: stop passing clicks through so the overlay can be moved"
            } else {
                "Lock: freeze the overlay and pass every click through to the game"
            };
            if lock_button(ui, locked, tip).clicked() {
                cfg.locked = !cfg.locked;
            }
            content.title_extras(ui);
        });
    });
}

/// Strip the product prefix: the overlay is only ~300px wide and the user knows
/// which app opened it.
fn short_title(title: &str) -> &str {
    title.strip_prefix("RealmHound ").unwrap_or(title)
}

/// A small flat glyph button sized for the title bar.
fn chrome_button(ui: &mut egui::Ui, glyph: &str, tooltip: &str) -> egui::Response {
    let response = ui.add(
        egui::Button::new(RichText::new(glyph).size(11.0))
            .frame(false)
            .min_size(egui::vec2(16.0, TITLE_BAR_H)),
    );
    overlay_tooltip(ui, &response, tooltip);
    response
}

/// The lock toggle, drawn rather than typed.
///
/// Noto Emoji's padlocks (U+1F512 / U+1F513) are solid pictographs meant to be
/// read at emoji sizes; at the 11px the title bar uses they collapse into an
/// unreadable blob, and the open and closed ones are indistinguishable. A
/// handful of vector shapes stay crisp at the single size this is ever drawn at
/// and make the shackle's open side obvious.
fn lock_button(ui: &mut egui::Ui, locked: bool, tooltip: &str) -> egui::Response {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(16.0, TITLE_BAR_H), egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let color = ui.style().interact(&response).fg_stroke.color;
        paint_padlock(ui.painter(), rect.center(), color, locked);
    }
    overlay_tooltip(ui, &response, tooltip);
    response
}

/// Paint a padlock centred on `center`: a rounded body with a shackle arc above
/// it, whose right leg is missing when `locked` is false.
fn paint_padlock(painter: &egui::Painter, center: egui::Pos2, color: Color32, locked: bool) {
    const RADIUS: f32 = 2.75;
    const LEG: f32 = 1.5;

    let body = egui::Rect::from_center_size(center + egui::vec2(0.0, 2.0), egui::vec2(9.0, 7.0));
    painter.rect_filled(body, CornerRadius::same(1), color);

    // An open shackle hinges on its attached (left) leg, so swing the arc clear
    // of the keyhole rather than just dropping the free leg.
    let hinge_x = body.center().x + if locked { 0.0 } else { 1.25 };
    let arc_y = body.top() - LEG;

    let mut shackle = vec![egui::pos2(hinge_x - RADIUS, body.top())];
    const STEPS: usize = 12;
    for step in 0..=STEPS {
        let angle = std::f32::consts::PI * (1.0 - step as f32 / STEPS as f32);
        shackle.push(egui::pos2(
            hinge_x + RADIUS * angle.cos(),
            arc_y - RADIUS * angle.sin(),
        ));
    }
    if locked {
        shackle.push(egui::pos2(hinge_x + RADIUS, body.top()));
    }
    painter.add(egui::Shape::line(
        shackle,
        egui::Stroke::new(1.3_f32, color),
    ));
}

/// Show `text` for a hovered overlay widget, anchored to the window's left edge
/// and taking the full interior width.
///
/// A tooltip cannot escape its viewport, and an overlay is only a few hundred
/// pixels wide. The default pointer-anchored placement is therefore squeezed
/// into whatever happens to be left of the cursor and wraps to one word per
/// line -- worst of all for the title-bar controls and the right-aligned damage
/// figures, which sit hard against the right edge. Placing it where the width
/// actually is keeps the whole text readable.
///
/// Built from a bare [`egui::Area`] rather than [`egui::Tooltip`] because that
/// one's area is interactable. Near the bottom of the window the tooltip is
/// constrained back up over the very widget it belongs to, and an interactable
/// area there wins the hit test: the row stops being hovered, so the tooltip
/// closes, so the row is hovered again. That is the violent flicker. An area
/// that cannot take the pointer cannot start the loop.
pub(super) fn overlay_tooltip(ui: &egui::Ui, response: &egui::Response, text: &str) {
    if !tooltip_wanted(ui, response) {
        return;
    }
    let window = ui.ctx().content_rect();
    let width = (window.width() - TOOLTIP_MARGIN * 2.0).max(MIN_W * 0.5);
    // egui still hit-tests widgets in a non-interactable area, so a tooltip
    // pushed back over its widget steals the hover. Open on the roomier side.
    let room_below = window.bottom() - response.rect.bottom();
    let room_above = response.rect.top() - window.top();
    let (anchor, pivot) = if room_below >= room_above {
        (
            egui::pos2(
                window.left() + TOOLTIP_MARGIN,
                response.rect.bottom() + TOOLTIP_MARGIN,
            ),
            egui::Align2::LEFT_TOP,
        )
    } else {
        (
            egui::pos2(
                window.left() + TOOLTIP_MARGIN,
                response.rect.top() - TOOLTIP_MARGIN,
            ),
            egui::Align2::LEFT_BOTTOM,
        )
    };
    egui::Area::new(response.id.with("overlay_tooltip"))
        .order(egui::Order::Tooltip)
        .pivot(pivot)
        .fixed_pos(anchor)
        .interactable(false)
        .show(ui.ctx(), |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| {
                ui.set_max_width(width);
                ui.add(egui::Label::new(RichText::new(text).size(11.0)).selectable(false));
            });
        });
}

/// [`overlay_tooltip`] for text that has to be built.
///
/// Every row and tab carries hover text naming the participant and its totals.
/// Formatting those eagerly meant a handful of `String`s per row per frame for
/// something only one widget can ever show -- and a locked overlay, the normal
/// in-game state, shows none of them.
pub(super) fn overlay_tooltip_with(
    ui: &egui::Ui,
    response: &egui::Response,
    text: impl FnOnce() -> String,
) {
    if !tooltip_wanted(ui, response) {
        return;
    }
    overlay_tooltip(ui, response, &text());
}

/// Whether `response` should be showing its hover text this frame.
///
/// Not simply `Response::hovered`: the tooltip is a full-width area in the
/// `Tooltip` layer, so as soon as it is placed over the pointer -- which egui
/// does whenever the widget sits too low in the window for the text to fit
/// below it -- that area wins the hit test, the widget stops being hovered, the
/// tooltip is dropped, and the pointer is uncovered again. The result is a
/// one-frame on/off flicker on exactly the parts of a row that are not already
/// claimed by a child label. egui's own tooltips carry the same hazard and
/// answer it in `Tooltip::should_show_tooltip`; this is that rule, reduced to
/// the one case we need: an open tooltip stays open while the pointer is still
/// inside the widget that owns it.
fn tooltip_wanted(ui: &egui::Ui, response: &egui::Response) -> bool {
    if response.hovered() {
        return true;
    }
    response.is_tooltip_open()
        && ui
            .ctx()
            .pointer_hover_pos()
            .is_some_and(|pos| response.rect.contains(pos))
}

/// Bottom-right drag-to-resize corner, drawn only while the overlay is
/// unlocked (a locked overlay ignores the mouse entirely).
fn resize_grip(ui: &mut egui::Ui, locked: bool) {
    if locked {
        return;
    }
    let rect = egui::Rect::from_min_size(
        ui.max_rect().max - egui::vec2(GRIP, GRIP),
        egui::vec2(GRIP, GRIP),
    );
    let response = ui.interact(rect, ui.id().with("overlay_grip"), egui::Sense::drag());
    if response.drag_started() {
        begin_drag(ui.ctx(), platform::DragKind::Resize);
    }
    let painter = ui.painter();
    let color = Color32::from_gray(110);
    for step in 1..=3 {
        let offset = GRIP * (step as f32 / 4.0);
        painter.line_segment(
            [
                egui::pos2(rect.max.x - offset, rect.max.y),
                egui::pos2(rect.max.x, rect.max.y - offset),
            ],
            egui::Stroke::new(1.0_f32, color),
        );
    }
}

/// Start moving or resizing the current overlay window, natively where the
/// platform needs it and through the windowing layer everywhere else.
fn begin_drag(ctx: &egui::Context, kind: platform::DragKind) {
    if platform::begin_drag(kind, MIN_W, MIN_H, ctx.pixels_per_point()) {
        return;
    }
    ctx.send_viewport_cmd(match kind {
        platform::DragKind::Move => egui::ViewportCommand::StartDrag,
        platform::DragKind::Resize => {
            egui::ViewportCommand::BeginResize(egui::viewport::ResizeDirection::SouthEast)
        }
    });
}

/// Convert a perceptual "how much does this hide the game" fraction into the
/// blend alpha that produces it.
///
/// egui blends in linear space, so a naive 0.9 alpha over a bright background
/// still reads as roughly half-transparent -- the slider would spend most of its
/// travel in a range that all looks the same. Pushing the requested
/// transparency through the sRGB transfer function makes the control behave the
/// way the eye expects.
fn perceptual_alpha(opacity: f32) -> f32 {
    let transparency = (1.0 - opacity).clamp(0.0, 1.0);
    let linear = if transparency <= 0.04045 {
        transparency / 12.92
    } else {
        ((transparency + 0.055) / 1.055).powf(2.4)
    };
    1.0 - linear
}

/// Row font, the proportional face the app's panels use.
const ROW_FONT: egui::FontId = egui::FontId::new(12.0, egui::FontFamily::Proportional);

/// Shared row helper: a compact label in the overlay's row font.
fn row_text(text: impl Into<String>, color: Color32) -> RichText {
    RichText::new(text.into()).font(ROW_FONT).color(color)
}

/// Format a damage figure with thousands separators, which is what makes a
/// seven-digit boss total readable at a glance.
fn thousands(value: i64) -> String {
    let negative = value < 0;
    let digits = value.unsigned_abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    if negative {
        return format!("-{out}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{
        chrome_strip, perceptual_alpha, reset_layout, scrollbar_hit, short_title, thousands,
        HitRegions, OverlayManager, WindowRuntime, CHROME_HIT_H, CLOSE_GLYPH, LIVE_COMBAT_TITLE,
        MINIMIZE_GLYPH, RESET_GLYPH, RESTORE_GLYPH,
    };
    use eframe::egui;
    use realmhound_core::settings::OverlaySettings;

    #[test]
    fn reset_layout_stacks_overlays_inside_the_main_window() {
        let main = egui::Rect::from_min_size(egui::pos2(1512.0, 40.0), egui::vec2(1000.0, 700.0));
        let sizes = [egui::vec2(320.0, 240.0), egui::vec2(320.0, 180.0)];
        assert_eq!(
            reset_layout(main, sizes),
            [egui::pos2(1536.0, 64.0), egui::pos2(1536.0, 328.0)]
        );
        // A short window keeps the second overlay inside it, overlapping.
        let short = egui::Rect::from_min_size(main.min, egui::vec2(1000.0, 300.0));
        assert_eq!(reset_layout(short, sizes)[1], egui::pos2(1536.0, 160.0));
        // Larger than the window: pin to its top-left.
        let tiny = egui::Rect::from_min_size(main.min, egui::vec2(200.0, 100.0));
        assert_eq!(reset_layout(tiny, sizes), [main.min, main.min]);
    }

    #[test]
    fn reset_positions_moves_open_overlays_in_physical_pixels() {
        let mut settings = OverlaySettings::default();
        settings.live_combat.x = Some(5000.0);
        settings.live_combat.y = Some(5000.0);
        let mut overlays = OverlayManager::new();
        overlays
            .live_combat_window
            .builder_for(&settings.live_combat);

        let ctx = egui::Context::default();
        let mut input = egui::RawInput::default();
        input.viewports.insert(
            egui::ViewportId::ROOT,
            egui::ViewportInfo {
                native_pixels_per_point: Some(2.0),
                outer_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(100.0, 50.0),
                    egui::vec2(1000.0, 700.0),
                )),
                ..Default::default()
            },
        );
        let _ = ctx.run(input, |ctx| overlays.reset_positions(ctx, &mut settings));

        assert_eq!(
            (settings.live_combat.x, settings.live_combat.y),
            (Some(124.0), Some(74.0))
        );
        assert_eq!(
            (settings.live_loot.x, settings.live_loot.y),
            (Some(124.0), Some(338.0))
        );
        assert_eq!(
            overlays.live_combat_window.pending_position,
            Some(egui::pos2(248.0, 148.0))
        );
        // Not open yet, so it simply opens at the saved position.
        assert_eq!(overlays.live_loot_window.pending_position, None);

        let _ = ctx.run(Default::default(), |ctx| {
            overlays.reset_positions(ctx, &mut settings)
        });
        assert_eq!(
            (settings.live_combat.x, settings.live_combat.y),
            (None, None)
        );
        assert_eq!(overlays.live_combat_window.pending_position, None);
    }
    #[test]
    fn overlays_stay_hidden_until_preparation_and_pending_styles_finish() {
        let mut cfg = OverlaySettings::default().live_combat;
        cfg.visible = true;
        let mut runtime = WindowRuntime::new("RealmHound hidden preparation test");
        let builder = runtime.builder_for(&cfg);
        assert_eq!(builder.visible, Some(false));
        assert_eq!(runtime.visible, Some(false));
        runtime.native_title = format!("RealmHound missing preparation {}", std::process::id());
        let ctx = egui::Context::default();
        let output = ctx.run(Default::default(), |ctx| {
            runtime.sync_native(ctx, &cfg, cfg.locked, true, false);
        });
        assert_eq!(runtime.visible, Some(false));
        assert!(runtime.last_promoted.is_none());
        assert!(!output.viewport_output[&egui::ViewportId::ROOT]
            .commands
            .iter()
            .any(|command| matches!(command, egui::ViewportCommand::Visible(true))));
        runtime.last_promoted = Some(std::time::Instant::now());
        runtime.next_promotion_retry = None;
        runtime.restyled = true;
        let _ = ctx.run(Default::default(), |ctx| runtime.show_when_ready(ctx));
        assert_eq!(runtime.visible, Some(false));
        #[cfg(not(target_os = "macos"))]
        {
            runtime.restyled = false;
            let output = ctx.run(Default::default(), |ctx| runtime.show_when_ready(ctx));
            assert_eq!(runtime.visible, Some(true));
            assert!(output.viewport_output[&egui::ViewportId::ROOT]
                .commands
                .iter()
                .any(|command| matches!(command, egui::ViewportCommand::Visible(true))));
            let _ = ctx.run(Default::default(), |ctx| {
                runtime.sync_native(ctx, &cfg, cfg.locked, false, false);
            });
            assert_eq!(runtime.visible, Some(false));
        }
    }

    #[test]
    fn hit_regions_use_client_origin_on_negative_and_scaled_displays() {
        let mut hits = HitRegions::default();
        hits.add(egui::Rect::from_min_max(
            egui::pos2(25.0, 35.0),
            egui::pos2(30.0, 40.0),
        ));
        for origin in [
            egui::pos2(108.0, 208.0),
            egui::pos2(-792.0, 108.0),
            egui::pos2(10.5, -499.25),
        ] {
            let client = egui::Rect::from_min_size(origin, egui::vec2(300.0, 200.0));
            let pointer = origin + egui::vec2(27.0, 37.0);
            assert!(hits.contains_in_viewport(client, pointer));
            assert!(!hits.contains_in_viewport(client, pointer + egui::vec2(8.0, 8.0)));
            assert!(hits.contains_in_viewport(client, origin + egui::vec2(10.0, 10.0)));
            assert!(!hits.contains_in_viewport(client, origin - egui::vec2(1.0, 1.0)));
        }
    }

    #[test]
    fn missing_native_window_keeps_initial_and_restyle_preparation_pending() {
        let cfg = OverlaySettings::default().live_combat;
        let ctx = egui::Context::default();
        for last in [None, Some(std::time::Instant::now())] {
            let mut runtime = WindowRuntime::new("RealmHound preparation regression");
            runtime.native_title = format!("RealmHound missing window {}", std::process::id());
            runtime.last_promoted = last;
            runtime.restyled = true;
            runtime.visible = Some(false);
            runtime.passthrough = Some(cfg.locked);
            runtime.minimized = Some(cfg.minimized);
            runtime.resizable = Some(!cfg.locked);
            let _ = ctx.run(Default::default(), |ctx| {
                runtime.sync_native(ctx, &cfg, cfg.locked, false, false);
            });
            assert_eq!(runtime.last_promoted, last);
            assert!(runtime.restyled);
            assert!(runtime.next_promotion_retry.is_some());
            let retry = std::time::Instant::now() + std::time::Duration::from_secs(60);
            runtime.next_promotion_retry = Some(retry);
            let _ = ctx.run(Default::default(), |ctx| {
                runtime.sync_native(ctx, &cfg, cfg.locked, false, false);
            });
            assert_eq!(runtime.last_promoted, last);
            assert_eq!(runtime.next_promotion_retry, Some(retry));
            assert!(runtime.restyled);
            runtime.next_promotion_retry =
                Some(std::time::Instant::now() - super::PROMOTE_RETRY_INTERVAL);
            let _ = ctx.run(Default::default(), |ctx| {
                runtime.sync_native(ctx, &cfg, cfg.locked, false, false);
            });
            assert_eq!(runtime.last_promoted, last);
            assert!(runtime.restyled);
            runtime.closed();
            assert!(runtime.next_promotion_retry.is_none());
            assert!(runtime.last_promoted.is_none());
        }
    }

    #[test]
    fn disabled_and_unattached_overlays_release_worker_demand() {
        use super::{Arc, AtomicBool, Ordering, OverlayManager, RwLock, Settings, SpriteRenderer};

        let settings = Arc::new(RwLock::new(Settings::default()));
        let mut overlays = OverlayManager::new();
        let signal: Arc<AtomicBool> = overlays.live_combat_signal();
        let ctx = egui::Context::default();
        let mut sprites = SpriteRenderer::new();
        for (combat, loot, collapsed) in [
            (false, false, false),
            (false, true, false),
            (true, false, true),
            (true, false, false),
        ] {
            {
                let mut s = settings.write().unwrap();
                s.overlays.live_combat.visible = combat;
                s.overlays.live_combat.minimized = collapsed;
                s.overlays.live_loot.visible = loot;
            }
            signal.store(true, Ordering::Relaxed);
            let _ = ctx.run(Default::default(), |ctx| {
                assert!(!overlays.render(ctx, &settings, &mut sprites, &[], None));
            });
            assert!(!signal.load(Ordering::Relaxed));
        }
    }

    #[test]
    fn reopening_an_overlay_gives_its_window_a_fresh_native_title() {
        let cfg = OverlaySettings::default().live_combat;
        let mut runtime = WindowRuntime::new(LIVE_COMBAT_TITLE);

        runtime.builder_for(&cfg);
        let first = runtime.native_title.clone();
        // The same window must keep its title, or every frame would look like a
        // new generation to `dismiss_stale` and retire the live window.
        runtime.builder_for(&cfg);
        assert_eq!(runtime.native_title, first);

        runtime.closed();
        runtime.builder_for(&cfg);
        assert_ne!(
            runtime.native_title, first,
            "a replacement window must be distinguishable from the one it replaced"
        );
        // `dismiss_stale` finds leftovers by prefix, so both have to carry it.
        assert!(first.starts_with(LIVE_COMBAT_TITLE));
        assert!(runtime.native_title.starts_with(LIVE_COMBAT_TITLE));
    }

    #[test]
    fn perceptual_alpha_spans_the_full_range_monotonically() {
        assert_eq!(perceptual_alpha(1.0), 1.0);
        assert_eq!(perceptual_alpha(0.0), 0.0);
        let mut previous = 0.0;
        for step in 0..=20 {
            let alpha = perceptual_alpha(step as f32 / 20.0);
            assert!(alpha >= previous, "alpha must not decrease");
            previous = alpha;
        }
    }

    #[test]
    fn a_nearly_opaque_request_blends_as_nearly_opaque() {
        // The whole point: 0.9 must not land near 0.9 blend alpha, which in
        // linear space still reads as half-transparent.
        assert!(perceptual_alpha(0.9) > 0.98);
        // Mid-slider stays genuinely see-through.
        let mid = perceptual_alpha(0.5);
        assert!((0.6..0.9).contains(&mid), "unexpected midpoint {mid}");
    }

    #[test]
    fn damage_totals_get_thousands_separators() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1_000), "1,000");
        assert_eq!(thousands(1_234_567), "1,234,567");
        assert_eq!(thousands(-4_200), "-4,200");
    }

    #[test]
    fn window_titles_drop_the_product_prefix() {
        assert_eq!(short_title("RealmHound Live Combat"), "Live Combat");
        // A title without the prefix is left alone.
        assert_eq!(short_title("Live Combat"), "Live Combat");
    }

    #[test]
    fn chrome_glyphs_render_in_the_bundled_fonts() {
        // Must use the fonts the app installs, not egui's defaults: the two
        // stacks disagree, and testing the wrong one is what let U+2715 and
        // U+21BA ship as tofu boxes. Segoe UI Symbol is deliberately left out
        // because it only exists on Windows.
        let mut fonts = egui::FontDefinitions::default();
        fonts.font_data.insert(
            "NotoSans".to_owned(),
            egui::FontData::from_static(crate::app::NOTO_SANS).into(),
        );
        fonts.font_data.insert(
            "NotoEmoji".to_owned(),
            egui::FontData::from_static(crate::app::NOTO_EMOJI).into(),
        );
        for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            if let Some(names) = fonts.families.get_mut(&family) {
                names.clear();
                names.push("NotoSans".to_owned());
                names.push("Hack".to_owned());
                names.push("NotoEmoji".to_owned());
            }
        }

        let ctx = egui::Context::default();
        ctx.set_fonts(fonts);
        let _ = ctx.run(egui::RawInput::default(), |_| {});

        let font = egui::FontId::proportional(11.0);
        ctx.fonts_mut(|fonts| {
            // The lock toggle is painted, not typed, so it is not listed here.
            for glyph in [CLOSE_GLYPH, MINIMIZE_GLYPH, RESTORE_GLYPH, RESET_GLYPH] {
                assert!(
                    fonts.has_glyphs(&font, glyph),
                    "{glyph:?} has no glyph and would render as a tofu box"
                );
            }
        });
    }

    #[test]
    fn the_chrome_strip_covers_the_title_bar_and_nothing_below_it() {
        // This band is what a locked overlay tests the OS pointer against to
        // decide whether to suspend click-through, so it must line up with the
        // buttons and stop before the content.
        let window = egui::Rect::from_min_size(egui::pos2(100.0, 200.0), egui::vec2(320.0, 240.0));
        let strip = chrome_strip(window);

        assert_eq!(strip.min, window.min);
        assert_eq!(strip.max.x, window.max.x);
        assert!(strip.height() < window.height());

        // A point on the button row is inside; the content below is not.
        assert!(strip.contains(egui::pos2(410.0, 205.0)));
        assert!(!strip.contains(egui::pos2(410.0, 200.0 + CHROME_HIT_H + 1.0)));
        // Neither is anything outside the window horizontally.
        assert!(!strip.contains(egui::pos2(99.0, 205.0)));
    }

    #[test]
    fn the_scrollbar_hit_band_hugs_the_gutter_and_only_appears_when_needed() {
        // This band is what lets a locked overlay be scrolled without being
        // unlocked, so it must hug the scrollbar and leave the rest of the body
        // clicking through to the game.
        let inner = egui::Rect::from_min_size(egui::pos2(0.0, 30.0), egui::vec2(320.0, 200.0));
        let output = |content_h: f32| egui::scroll_area::ScrollAreaOutput {
            inner: (),
            id: egui::Id::new("test"),
            state: egui::scroll_area::State::default(),
            content_size: egui::vec2(320.0, content_h),
            inner_rect: inner,
        };

        assert!(scrollbar_hit(&output(150.0)).is_none(), "content fits");

        let band = scrollbar_hit(&output(600.0)).expect("overflowing content has a bar");
        assert!(band.width() < inner.width() / 2.0);
        assert_eq!(band.min.y, inner.min.y);
        // The gutter is inside; the rows themselves keep passing clicks through.
        assert!(band.contains(egui::pos2(inner.max.x - 2.0, 100.0)));
        assert!(!band.contains(egui::pos2(inner.center().x, 100.0)));
        assert!(!band.contains(egui::pos2(inner.max.x - 2.0, 10.0)));
    }

    #[test]
    fn hit_regions_ignore_empty_rects() {
        let mut hits = HitRegions::default();
        hits.add(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::Vec2::ZERO,
        ));
        assert!(!hits.contains(egui::Pos2::ZERO));

        hits.add(egui::Rect::from_min_size(
            egui::pos2(10.0, 10.0),
            egui::vec2(20.0, 20.0),
        ));
        assert!(hits.contains(egui::pos2(15.0, 15.0)));
        assert!(!hits.contains(egui::pos2(5.0, 15.0)));
    }

    #[test]
    fn promotion_warning_triggers_after_interval_and_resets_on_success() {
        let mut runtime = WindowRuntime::new(LIVE_COMBAT_TITLE);
        runtime.record_promotion_result(false, false);
        assert!(runtime.promotion_failed_since.is_none());
        assert!(!runtime.promotion_warned);

        runtime.record_promotion_result(false, true);
        assert!(runtime.promotion_failed_since.is_some());
        assert!(!runtime.promotion_warned);

        runtime.promotion_failed_since = Some(std::time::Instant::now() - super::PROMOTE_INTERVAL);
        runtime.record_promotion_result(false, true);
        assert!(runtime.promotion_warned);

        runtime.record_promotion_result(true, true);
        assert!(runtime.promotion_failed_since.is_none());
        assert!(!runtime.promotion_warned);
        assert!(runtime.next_promotion_retry.is_none());
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn chrome_poller_drops_cleanly_when_idle() {
        let ctx = egui::Context::default();
        for _ in 0..8 {
            let mut poller = super::ChromePoller::default();
            poller.ensure_started(&ctx);
            poller.clear_all();
            drop(poller);
        }
    }
}

#[cfg(test)]
pub(crate) fn bench_overlays_headless(
    fights: &[Arc<LiveFightSnapshot>],
    drops: &[ProcessedLootDrop],
) -> (f64, f64, usize, f64, f64, usize) {
    use crate::panels::loot_filters::{LootFilters, PropertyFilters};

    let make_input = || egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(260.0, 220.0),
        )),
        ..Default::default()
    };
    let pct = |sorted: &[f64], p: usize| -> f64 {
        if sorted.is_empty() {
            return 0.0;
        }
        sorted[(sorted.len() * p / 100).min(sorted.len() - 1)]
    };

    let mut sprites = SpriteRenderer::new();

    // LiveCombatOverlay (60 participants, max_rows = 0 -> all shown)
    let ctx_c = egui::Context::default();
    let mut combat = live_combat::LiveCombatOverlay::default();
    let mut c_times = Vec::with_capacity(200);
    let mut c_draws = 0usize;
    for frame in 0..205 {
        let mut show_ms = 0.0;
        let out = ctx_c.run(make_input(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let mut hits = HitRegions::default();
                let mut follow = true;
                let mut share_bars = true;
                let mut content = live_combat::LiveCombatContent {
                    overlay: &mut combat,
                    fights,
                    follow: &mut follow,
                    share_bars: &mut share_bars,
                    class_icons: true,
                    tracking_any: true,
                    max_rows: 0,
                };
                let t0 = Instant::now();
                content.body(ui, &mut sprites, &mut hits);
                show_ms = t0.elapsed().as_secs_f64() * 1000.0;
            });
        });
        let clipped = ctx_c.tessellate(out.shapes, out.pixels_per_point);
        if frame >= 5 {
            c_times.push(show_ms);
            c_draws = clipped
                .iter()
                .filter(|p| matches!(p.primitive, egui::epaint::Primitive::Mesh(_)))
                .count();
        }
    }
    c_times.sort_by(|a, b| a.total_cmp(b));

    // LiveLootOverlay (100 drops)
    let ctx_l = egui::Context::default();
    let mut loot = live_loot::LiveLootOverlay::default();
    for d in drops {
        loot.push(d);
    }
    let filters = LootFilters::default();
    let properties = PropertyFilters::default();
    let mut l_times = Vec::with_capacity(200);
    let mut l_draws = 0usize;
    for frame in 0..205 {
        let mut show_ms = 0.0;
        let out = ctx_l.run(make_input(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let mut hits = HitRegions::default();
                let mut content = live_loot::LiveLootContent {
                    overlay: &mut loot,
                    filters: &filters,
                    properties: &properties,
                };
                let t0 = Instant::now();
                content.body(ui, &mut sprites, &mut hits);
                show_ms = t0.elapsed().as_secs_f64() * 1000.0;
            });
        });
        let clipped = ctx_l.tessellate(out.shapes, out.pixels_per_point);
        if frame >= 5 {
            l_times.push(show_ms);
            l_draws = clipped
                .iter()
                .filter(|p| matches!(p.primitive, egui::epaint::Primitive::Mesh(_)))
                .count();
        }
    }
    l_times.sort_by(|a, b| a.total_cmp(b));

    (
        pct(&c_times, 50),
        pct(&c_times, 95),
        c_draws,
        pct(&l_times, 50),
        pct(&l_times, 95),
        l_draws,
    )
}
