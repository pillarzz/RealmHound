//! Copy rendered panel content to the system clipboard as an image.
//!
//! egui can only screenshot the visible window, so tall/wide panel content is
//! rendered in a dedicated, scrollable clip view and captured a viewport at a
//! time, then stitched back together at the original scale.

use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use eframe::egui::{self, ColorImage, Pos2, Rect, UserData, Vec2, ViewportCommand};
use image::codecs::png::PngEncoder;
use image::imageops::FilterType;
use image::{ExtendedColorType, ImageEncoder};

use crate::panels::vault::{VaultSubTab, VaultTopTab};

/// Hard limits protecting the stitched allocation and the clipboard consumer.
const MAX_IMAGE_DIMENSION: usize = 16_384;
const MAX_IMAGE_PIXELS: usize = 64_000_000;
const SCREENSHOT_TIMEOUT: Duration = Duration::from_secs(3);
const STATUS_DURATION: Duration = Duration::from_millis(2_600);
/// Blank physical-pixel margin kept around clipped content on every side.
pub const TRIM_RIGHT_PAD_PX: usize = 6;
const CLIP_MARGIN_PX: usize = TRIM_RIGHT_PAD_PX;
const FRAME_LINE_PX: usize = 1;
const FRAME_BAND_PX: usize = 10;
const FRAME_INSET_PX: usize = FRAME_LINE_PX + FRAME_BAND_PX + FRAME_LINE_PX;
const SNAPSHOT_INSET_PX: usize = FRAME_INSET_PX + CLIP_MARGIN_PX;
/// Keep clipboard PNGs under Discord's 20 MB attachment cap, with a safety margin.
const DISCORD_PNG_TARGET_BYTES: usize = 19_500_000;

#[derive(Clone, Copy, Debug)]
struct SnapshotFrameStyle {
    background: egui::Color32,
    band: egui::Color32,
    line: egui::Color32,
}

impl SnapshotFrameStyle {
    fn from_visuals(visuals: &egui::Visuals) -> Self {
        let background = visuals.panel_fill;
        Self {
            background,
            band: darken_color(background, 0.55),
            line: visuals.window_stroke.color,
        }
    }
}

fn darken_color(color: egui::Color32, factor: f32) -> egui::Color32 {
    let scale = |c: u8| (c as f32 * factor).round().clamp(0.0, 255.0) as u8;
    egui::Color32::from_rgb(scale(color.r()), scale(color.g()), scale(color.b()))
}

/// Clip a reported panel viewport to the pixels actually present in the window
/// screenshot. Horizontal rows that overflow a narrow window (notably the main
/// tab bar) can expand the parent egui `Ui`, making a `ScrollArea` report a
/// viewport wider than the framebuffer; clipping it keeps the capture tiles
/// sized to real screen pixels while requested scroll offsets still reach the
/// full scrollable content.
fn visible_viewport(viewport: PixelRect, image_size: [usize; 2]) -> Option<PixelRect> {
    if viewport.x >= image_size[0] || viewport.y >= image_size[1] {
        return None;
    }
    let width = viewport.width.min(image_size[0] - viewport.x);
    let height = viewport.height.min(image_size[1] - viewport.y);
    (width > 0 && height > 0).then_some(PixelRect {
        x: viewport.x,
        y: viewport.y,
        width,
        height,
    })
}

fn rgba(color: egui::Color32) -> [u8; 4] {
    [color.r(), color.g(), color.b(), 255]
}

fn fill_rgba_rect(
    pixels: &mut [u8],
    stride: usize,
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
    color: [u8; 4],
) {
    for y in y0..y1 {
        for x in x0..x1 {
            let i = (y * stride + x) * 4;
            pixels[i..i + 4].copy_from_slice(&color);
        }
    }
}

/// What the clip view should render.
#[derive(Clone, Debug)]
pub enum ClipTarget {
    CombatSingle {
        fight_id: i64,
    },
    CombatEncounterPhase {
        run_id: String,
        phase_id: i64,
    },
    TrophyDungeon {
        dungeon: String,
    },
    TrophyIndex,
    Vault {
        top: VaultTopTab,
        sub: VaultSubTab,
    },
    CharacterStats {
        char_id: i32,
    },
    Exaltations,
    /// The currently visible chat rows; scrolled content below the viewport is
    /// deliberately not stitched (chat history can hold up to 100k entries).
    ChatVisible,
}

impl ClipTarget {
    fn single_tile(&self) -> bool {
        matches!(self, Self::ChatVisible)
    }

    /// Targets whose capture viewport scrolls horizontally as well as
    /// vertically. The other clip views are vertical-only, so their content can
    /// never extend past the viewport width.
    fn scrolls_horizontally(&self) -> bool {
        matches!(self, Self::CharacterStats { .. } | Self::Exaltations)
    }
}

/// Metrics reported by a panel's clip view for the frame just rendered.
#[derive(Clone, Copy, Debug)]
pub struct ClipReport {
    /// Screen rect of the content viewport (scrollbar excluded).
    pub viewport_rect: Rect,
    /// Size of `viewport_rect`.
    pub viewport_size: Vec2,
    /// Full scrollable content size in points.
    pub content_size: Vec2,
    /// Scroll offset egui actually applied this frame, in points.
    pub applied_offset: Vec2,
    /// Natural content width in points from the viewport's left edge. When set,
    /// the stitched image is trimmed to it instead of keeping the panel width.
    pub content_width: Option<f32>,
    /// Natural content height in points from the content's top edge. When set,
    /// the stitched image is trimmed to it instead of keeping scroll padding.
    pub content_height: Option<f32>,
}

impl Default for ClipReport {
    fn default() -> Self {
        Self {
            viewport_rect: Rect::NOTHING,
            viewport_size: Vec2::ZERO,
            content_size: Vec2::ZERO,
            applied_offset: Vec2::ZERO,
            content_width: None,
            content_height: None,
        }
    }
}

/// Clip mode data passed to panels through [`crate::panels::PanelContext`].
pub struct ClipRenderState {
    pub target: ClipTarget,
    pub offset: Vec2,
    pub report: ClipReport,
}

struct ClipShotToken {
    generation: u64,
}

struct StitchState {
    width_px: usize,
    height_px: usize,
    ppp: f32,
    viewport_px: PixelRect,
    shot_size: [usize; 2],
    tiles: Vec<Tile>,
    next_tile: usize,
    pixels: Vec<u8>,
}

#[derive(Clone, Copy)]
struct Tile {
    offset_points: Vec2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PixelRect {
    x: usize,
    y: usize,
    width: usize,
    height: usize,
}

struct ActiveClip {
    target: ClipTarget,
    generation: u64,
    render_offset: Vec2,
    last_report: Option<ClipReport>,
    stitch: Option<StitchState>,
    last_progress: Instant,
}

pub struct ImageClipController {
    pending: Option<ClipTarget>,
    active: Option<ActiveClip>,
    generation: u64,
    status: Option<(String, Instant, bool)>,
    clipboard_rx: Option<Receiver<bool>>,
}

impl Default for ImageClipController {
    fn default() -> Self {
        Self {
            pending: None,
            active: None,
            generation: 0,
            status: None,
            clipboard_rx: None,
        }
    }
}

impl ImageClipController {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn request(&mut self, target: ClipTarget) {
        self.pending = Some(target);
    }

    pub fn is_capturing(&self) -> bool {
        self.active.is_some()
    }

    pub fn take_request(&mut self) -> Option<ClipTarget> {
        self.pending.take()
    }

    /// Start a capture. Call after the frame that owns the clicked clip button
    /// has finished rendering; the screenshot is taken from the next frame,
    /// which renders the clip view.
    pub fn start(&mut self, ctx: &egui::Context, target: ClipTarget) {
        if self.active.is_some() {
            return;
        }
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let now = Instant::now();
        self.active = Some(ActiveClip {
            target,
            generation,
            render_offset: Vec2::ZERO,
            last_report: None,
            stitch: None,
            last_progress: now,
        });
        request_screenshot(ctx, generation);
    }

    pub fn frame_state(&self) -> Option<ClipRenderState> {
        self.active.as_ref().map(|active| ClipRenderState {
            target: active.target.clone(),
            offset: active.render_offset,
            report: ClipReport::default(),
        })
    }

    pub fn record_report(&mut self, report: ClipReport) {
        if report.viewport_rect.is_positive() {
            if let Some(active) = &mut self.active {
                active.last_report = Some(report);
            }
        } else if self.active.is_some() {
            // The active panel did not render this clip target (e.g. the user
            // navigated away or switched tabs mid-capture). Cancel cleanly
            // instead of stitching a default/empty report or reporting that
            // the image is too large.
            self.fail("Image copy cancelled: the view changed during capture");
        }
    }

    /// Process clipboard results and screenshot events.
    pub fn poll(&mut self, ctx: &egui::Context) {
        self.poll_clipboard();

        if let Some((_, at, _)) = &self.status {
            if at.elapsed() >= STATUS_DURATION {
                self.status = None;
            } else {
                ctx.request_repaint_after(Duration::from_millis(100));
            }
        }

        let Some(active) = self.active.as_ref() else {
            return;
        };
        let generation = active.generation;

        let mut shot: Option<std::sync::Arc<ColorImage>> = None;
        ctx.input(|input| {
            for event in &input.events {
                if let egui::Event::Screenshot {
                    user_data, image, ..
                } = event
                {
                    let matches = user_data
                        .data
                        .as_ref()
                        .and_then(|data| data.downcast_ref::<ClipShotToken>())
                        .is_some_and(|token| token.generation == generation);
                    if matches {
                        shot = Some(image.clone());
                    }
                }
            }
        });

        if let Some(image) = shot {
            self.handle_screenshot(ctx, image);
        }

        if let Some(active) = &self.active {
            if active.last_progress.elapsed() > SCREENSHOT_TIMEOUT {
                self.fail("Image copy failed: the window did not produce a screenshot");
                return;
            }
            if ctx.input(|input| input.viewport().minimized == Some(true)) {
                self.fail("Image copy cancelled: the window is minimized");
                return;
            }
            // Egui is demand-driven; keep frames coming while capturing so the
            // screenshot event is delivered and the next tile can render.
            ctx.request_repaint();
        }
    }

    fn poll_clipboard(&mut self) {
        let Some(rx) = &self.clipboard_rx else {
            return;
        };
        match rx.try_recv() {
            Ok(true) => {
                self.clipboard_rx = None;
                self.status = Some((
                    "Image copied to clipboard".to_string(),
                    Instant::now(),
                    true,
                ));
            }
            Ok(false) => {
                self.clipboard_rx = None;
                self.status = Some(("Image copy failed".to_string(), Instant::now(), false));
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                self.clipboard_rx = None;
            }
        }
    }

    fn fail(&mut self, message: &str) {
        self.active = None;
        self.status = Some((message.to_string(), Instant::now(), false));
        tracing::warn!("[IMAGE CLIP] {message}");
    }

    fn restart_capture(&mut self, ctx: &egui::Context) {
        let Some(active) = self.active.as_mut() else {
            return;
        };
        self.generation = self.generation.wrapping_add(1);
        active.generation = self.generation;
        active.render_offset = Vec2::ZERO;
        active.last_report = None;
        active.stitch = None;
        request_screenshot(ctx, self.generation);
    }

    fn handle_screenshot(&mut self, ctx: &egui::Context, image: std::sync::Arc<ColorImage>) {
        let Some(report) = self.active.as_ref().and_then(|a| a.last_report) else {
            self.fail("Image copy failed: the clip view did not report its size");
            return;
        };
        let ppp = ctx.pixels_per_point();
        let Some(reported_viewport) = PixelRect::from_points(report.viewport_rect, ppp) else {
            self.fail("Image copy failed: the clip view has no viewport");
            return;
        };
        let Some(viewport) = visible_viewport(reported_viewport, image.size) else {
            self.restart_capture(ctx);
            return;
        };
        let frame_matches = self
            .active
            .as_ref()
            .and_then(|active| active.stitch.as_ref())
            .map_or(true, |stitch| {
                stitch.viewport_px == viewport && stitch.shot_size == image.size
            });
        if !frame_matches {
            self.restart_capture(ctx);
            return;
        }
        let generation = self.generation;
        let target = self
            .active
            .as_ref()
            .map(|active| active.target.clone())
            .expect("active clip");
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.stitch.is_none())
        {
            match StitchState::new(&target, &report, ppp, image.size) {
                Some(stitch) => {
                    if let Some(active) = self.active.as_mut() {
                        active.stitch = Some(stitch);
                    }
                }
                None => {
                    self.fail("Image copy failed: the image is too large to copy");
                    return;
                }
            }
        }

        let needs_next = {
            let Some(active) = self.active.as_mut() else {
                return;
            };
            active.last_progress = Instant::now();
            let requested_offset = active.render_offset;
            let Some(stitch) = active.stitch.as_mut() else {
                return;
            };
            if let Err(message) = stitch.blit(&image, requested_offset) {
                self.fail(message);
                return;
            }
            stitch.next_tile += 1;
            if stitch.next_tile < stitch.tiles.len() {
                active.render_offset = stitch.tiles[stitch.next_tile].offset_points;
                true
            } else {
                false
            }
        };

        if needs_next {
            request_screenshot(ctx, generation);
            return;
        }

        // Final tile: hand the stitched image to a background clipboard writer.
        let Some(active) = self.active.take() else {
            return;
        };
        let Some(stitch) = active.stitch else {
            return;
        };
        let (tx, rx) = mpsc::channel();
        let width = stitch.width_px;
        let height = stitch.height_px;
        let pixels = stitch.pixels;
        let repaint_ctx = ctx.clone();
        let frame_style = SnapshotFrameStyle::from_visuals(&ctx.style().visuals);
        let spawn = std::thread::Builder::new()
            .name("image-clip".to_string())
            .spawn(move || {
                let (width, height, pixels) =
                    normalize_clip_margins(width, height, pixels, frame_style);
                let (width, height, pixels) = fit_image_for_discord(width, height, pixels);
                let ok = crate::clipboard::set_image(width, height, pixels);
                let _ = tx.send(ok);
                repaint_ctx.request_repaint();
            });
        match spawn {
            Ok(_) => {
                self.clipboard_rx = Some(rx);
            }
            Err(error) => {
                self.status = Some((format!("Image copy failed: {error}"), Instant::now(), false));
            }
        }
    }

    /// Draw a short-lived confirmation/error toast.
    pub fn render_status(&mut self, ctx: &egui::Context) {
        let Some((message, at, ok)) = &self.status else {
            return;
        };
        if at.elapsed() >= STATUS_DURATION {
            self.status = None;
            return;
        }
        let message = message.clone();
        let ok = *ok;
        let color = if ok {
            egui::Color32::from_rgb(120, 220, 140)
        } else {
            egui::Color32::from_rgb(255, 120, 120)
        };
        egui::Area::new(egui::Id::new("image_clip_status_toast"))
            .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 52.0))
            .order(egui::Order::Foreground)
            .interactable(false)
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.label(egui::RichText::new(message).color(color));
                });
            });
        ctx.request_repaint_after(Duration::from_millis(100));
    }
}

fn request_screenshot(ctx: &egui::Context, generation: u64) {
    ctx.send_viewport_cmd(ViewportCommand::Screenshot(UserData::new(ClipShotToken {
        generation,
    })));
    ctx.request_repaint();
}

fn png_encoded_size(width: usize, height: usize, rgba: &[u8]) -> Option<usize> {
    let mut buf = Vec::new();
    PngEncoder::new(&mut buf)
        .write_image(rgba, width as u32, height as u32, ExtendedColorType::Rgba8)
        .ok()?;
    Some(buf.len())
}

/// Crop the stitched image to its non-background content and surround it with
/// the selected theme's darker decorative frame. Full-width rule rows are
/// ignored while finding the bounds so separator lines never count as content.
fn normalize_clip_margins(
    width: usize,
    height: usize,
    pixels: Vec<u8>,
    frame_style: SnapshotFrameStyle,
) -> (usize, usize, Vec<u8>) {
    if width == 0 || height == 0 || pixels.len() != width.saturating_mul(height).saturating_mul(4) {
        return (width, height, pixels);
    }
    let bg = [
        frame_style.background.r(),
        frame_style.background.g(),
        frame_style.background.b(),
    ];
    let mut rows: Vec<(usize, usize, bool)> = Vec::with_capacity(height);
    for y in 0..height {
        let base = y * width * 4;
        let mut first = width;
        let mut last = 0usize;
        let mut count = 0usize;
        for x in 0..width {
            let i = base + x * 4;
            let diff = (pixels[i] as i32 - bg[0] as i32).abs()
                + (pixels[i + 1] as i32 - bg[1] as i32).abs()
                + (pixels[i + 2] as i32 - bg[2] as i32).abs();
            if diff > 12 {
                count += 1;
                if first == width {
                    first = x;
                }
                last = x;
            }
        }
        let is_rule = count > 0 && count.saturating_mul(1000) >= width.saturating_mul(995);
        rows.push((first, last, is_rule));
    }

    let mut found = false;
    let mut min_x = width;
    let mut max_x = 0usize;
    let mut min_y = height;
    let mut max_y = 0usize;
    for (y, &(first, last, is_rule)) in rows.iter().enumerate() {
        if is_rule || first == width {
            continue;
        }
        found = true;
        min_x = min_x.min(first);
        max_x = max_x.max(last);
        min_y = min_y.min(y);
        max_y = max_y.max(y);
    }
    if !found {
        return (width, height, pixels);
    }

    let content_w = max_x - min_x + 1;
    let content_h = max_y - min_y + 1;
    let out_w = content_w + SNAPSHOT_INSET_PX * 2;
    let out_h = content_h + SNAPSHOT_INSET_PX * 2;
    let mut out = vec![0u8; out_w.saturating_mul(out_h).saturating_mul(4)];
    let band_px = rgba(frame_style.band);
    for chunk in out.chunks_exact_mut(4) {
        chunk.copy_from_slice(&band_px);
    }
    let line_px = rgba(frame_style.line);
    fill_rgba_rect(&mut out, out_w, 0, 0, out_w, FRAME_LINE_PX, line_px);
    fill_rgba_rect(
        &mut out,
        out_w,
        0,
        out_h - FRAME_LINE_PX,
        out_w,
        out_h,
        line_px,
    );
    fill_rgba_rect(&mut out, out_w, 0, 0, FRAME_LINE_PX, out_h, line_px);
    fill_rgba_rect(
        &mut out,
        out_w,
        out_w - FRAME_LINE_PX,
        0,
        out_w,
        out_h,
        line_px,
    );
    let inner_border = FRAME_LINE_PX + FRAME_BAND_PX;
    let inner_right = out_w - inner_border;
    let inner_bottom = out_h - inner_border;
    fill_rgba_rect(
        &mut out,
        out_w,
        inner_border,
        inner_border,
        inner_right,
        inner_border + FRAME_LINE_PX,
        line_px,
    );
    fill_rgba_rect(
        &mut out,
        out_w,
        inner_border,
        inner_bottom - FRAME_LINE_PX,
        inner_right,
        inner_bottom,
        line_px,
    );
    fill_rgba_rect(
        &mut out,
        out_w,
        inner_border,
        inner_border,
        inner_border + FRAME_LINE_PX,
        inner_bottom,
        line_px,
    );
    fill_rgba_rect(
        &mut out,
        out_w,
        inner_right - FRAME_LINE_PX,
        inner_border,
        inner_right,
        inner_bottom,
        line_px,
    );
    let bg_px = rgba(frame_style.background);
    fill_rgba_rect(
        &mut out,
        out_w,
        FRAME_INSET_PX,
        FRAME_INSET_PX,
        out_w - FRAME_INSET_PX,
        out_h - FRAME_INSET_PX,
        bg_px,
    );
    for y in min_y..=max_y {
        let src_start = (y * width + min_x) * 4;
        let dst_start = ((y - min_y + SNAPSHOT_INSET_PX) * out_w + SNAPSHOT_INSET_PX) * 4;
        out[dst_start..dst_start + content_w * 4]
            .copy_from_slice(&pixels[src_start..src_start + content_w * 4]);
    }
    (out_w, out_h, out)
}

fn fit_image_for_discord(width: usize, height: usize, pixels: Vec<u8>) -> (usize, usize, Vec<u8>) {
    fit_image_for_discord_with_limit(width, height, pixels, DISCORD_PNG_TARGET_BYTES)
}

fn fit_image_for_discord_with_limit(
    width: usize,
    height: usize,
    pixels: Vec<u8>,
    target_bytes: usize,
) -> (usize, usize, Vec<u8>) {
    if width == 0 || height == 0 || pixels.len() != width.saturating_mul(height).saturating_mul(4) {
        return (width, height, pixels);
    }
    if pixels.len() <= target_bytes.saturating_sub(65_536) {
        return (width, height, pixels);
    }
    let original = (width, height);
    let mut width = width;
    let mut height = height;
    let mut pixels = pixels;
    let mut encoded = png_encoded_size(width, height, &pixels);
    while encoded.is_some_and(|size| size > target_bytes) {
        let size = encoded.unwrap_or_default();
        let ratio = (target_bytes as f64 / size as f64).sqrt();
        let scale = (ratio * 0.98).clamp(0.05, 0.99);
        let new_w = ((width as f64 * scale).round() as usize).clamp(1, width);
        let new_h = ((height as f64 * scale).round() as usize).clamp(1, height);
        if new_w == width && new_h == height {
            break;
        }
        let img = image::RgbaImage::from_raw(width as u32, height as u32, pixels)
            .expect("validated RGBA image buffer");
        let resized =
            image::imageops::resize(&img, new_w as u32, new_h as u32, FilterType::Triangle);
        width = new_w;
        height = new_h;
        pixels = resized.into_raw();
        encoded = png_encoded_size(width, height, &pixels);
    }
    if (width, height) != original {
        tracing::info!(
            "[IMAGE CLIP] downscaled {}x{} to {}x{} to fit Discord's attachment size",
            original.0,
            original.1,
            width,
            height
        );
    }
    (width, height, pixels)
}

impl StitchState {
    fn new(
        target: &ClipTarget,
        report: &ClipReport,
        ppp: f32,
        image_size: [usize; 2],
    ) -> Option<Self> {
        if !ppp.is_finite() || ppp <= 0.0 {
            return None;
        }
        let reported = PixelRect::from_points(report.viewport_rect, ppp)?;
        let viewport = visible_viewport(reported, image_size)?;

        let (width_px, height_px) = if target.single_tile() {
            let w = match report.content_width {
                Some(content_width) => ((content_width.max(0.0) * ppp).ceil() as usize)
                    .saturating_add(TRIM_RIGHT_PAD_PX)
                    .clamp(1, viewport.width.max(1)),
                None => viewport.width,
            };
            (w, viewport.height)
        } else {
            let content_w = (report.content_size.x.max(0.0) * ppp).ceil() as usize;
            let content_h = match report.content_height {
                Some(content_height) => ((content_height.max(0.0) * ppp).ceil() as usize)
                    .saturating_add(TRIM_RIGHT_PAD_PX)
                    .max(1),
                None => (report.content_size.y.max(0.0) * ppp).ceil() as usize,
            };
            let w = if let Some(content_width) = report.content_width {
                let trimmed = ((content_width.max(0.0) * ppp).ceil() as usize)
                    .saturating_add(TRIM_RIGHT_PAD_PX)
                    .max(1);
                if target.scrolls_horizontally() {
                    trimmed
                } else {
                    trimmed.min(viewport.width.max(1))
                }
            } else if target.scrolls_horizontally() {
                if matches!(target, ClipTarget::Exaltations) {
                    content_w.max(viewport.width).max(1)
                } else {
                    content_w.max(1)
                }
            } else {
                viewport.width.max(1)
            };
            (w, content_h.max(1))
        };
        if width_px > MAX_IMAGE_DIMENSION
            || height_px > MAX_IMAGE_DIMENSION
            || width_px.saturating_mul(height_px) > MAX_IMAGE_PIXELS
        {
            return None;
        }

        let max_x = width_px.saturating_sub(viewport.width);
        let max_y = height_px.saturating_sub(viewport.height);
        let xs = tile_offsets(max_x, viewport.width);
        let ys = tile_offsets(max_y, viewport.height);
        let mut tiles = Vec::with_capacity(xs.len().saturating_mul(ys.len()));
        for &oy in &ys {
            for &ox in &xs {
                tiles.push(Tile {
                    offset_points: Vec2::new(ox as f32 / ppp, oy as f32 / ppp),
                });
            }
        }

        Some(Self {
            width_px,
            height_px,
            ppp,
            viewport_px: viewport,
            shot_size: image_size,
            tiles,
            next_tile: 0,
            pixels: vec![0_u8; width_px.saturating_mul(height_px).saturating_mul(4)],
        })
    }

    fn blit(&mut self, image: &ColorImage, requested_offset: Vec2) -> Result<(), &'static str> {
        let src_w = image.size[0];
        let src_h = image.size[1];
        let src_bytes = image.as_raw();
        if src_bytes.len() != src_w.saturating_mul(src_h).saturating_mul(4) {
            return Err("Image copy failed: unexpected screenshot layout");
        }
        // The clip view is rendered with the requested offset. egui clamps its
        // reported offset after laying out the content, so the screenshot is
        // positioned by what we asked for, not by the clamped report.
        let dest_x = (requested_offset.x * self.ppp).round().max(0.0) as usize;
        let dest_y = (requested_offset.y * self.ppp).round().max(0.0) as usize;
        let vp = self.viewport_px;
        if vp.x >= src_w || vp.y >= src_h {
            return Err("Image copy failed: screenshot viewport is off-screen");
        }
        let copy_w = vp
            .width
            .min(src_w - vp.x)
            .min(self.width_px.saturating_sub(dest_x));
        let copy_h = vp
            .height
            .min(src_h - vp.y)
            .min(self.height_px.saturating_sub(dest_y));
        if copy_w == 0 || copy_h == 0 {
            return Ok(());
        }

        let src_stride = src_w * 4;
        let dst_stride = self.width_px * 4;
        for row in 0..copy_h {
            let src_start = (vp.y + row) * src_stride + vp.x * 4;
            let dst_start = (dest_y + row) * dst_stride + dest_x * 4;
            self.pixels[dst_start..dst_start + copy_w * 4]
                .copy_from_slice(&src_bytes[src_start..src_start + copy_w * 4]);
        }
        Ok(())
    }
}

impl PixelRect {
    fn from_points(rect: Rect, ppp: f32) -> Option<Self> {
        if !rect.is_positive() || !ppp.is_finite() || ppp <= 0.0 {
            return None;
        }
        let x = (rect.min.x * ppp).round().max(0.0) as usize;
        let y = (rect.min.y * ppp).round().max(0.0) as usize;
        let width = (rect.width() * ppp).round().max(1.0) as usize;
        let height = (rect.height() * ppp).round().max(1.0) as usize;
        Some(Self {
            x,
            y,
            width,
            height,
        })
    }
}

fn tile_offsets(max_offset_px: usize, viewport_px: usize) -> Vec<usize> {
    if max_offset_px == 0 || viewport_px == 0 {
        return vec![0];
    }
    let mut out = Vec::new();
    let mut offset = 0;
    while offset < max_offset_px {
        out.push(offset);
        offset = offset.saturating_add(viewport_px);
    }
    out.push(max_offset_px);
    out
}

/// Draw the framed copy button with its "Copy snapshot" label.
pub fn clip_button_labeled(
    ui: &mut egui::Ui,
    target: ClipTarget,
    controller: &mut ImageClipController,
) -> egui::Response {
    clip_button_impl(ui, target, controller, true)
}

fn clip_button_impl(
    ui: &mut egui::Ui,
    target: ClipTarget,
    controller: &mut ImageClipController,
    labeled: bool,
) -> egui::Response {
    let galley = labeled.then(|| {
        let font = egui::TextStyle::Button.resolve(ui.style());
        ui.painter()
            .layout_no_wrap("Copy snapshot".to_string(), font, egui::Color32::WHITE)
    });
    let icon_w = 11.0_f32;
    let gap = 6.0_f32;
    let content_w = icon_w + galley.as_ref().map_or(0.0, |g| gap + g.size().x);
    let width = content_w + if labeled { 16.0 } else { 13.0 };
    let size = egui::vec2(width, 20.0);
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
    let visuals = ui.style().interact(&resp);
    ui.painter().rect(
        rect,
        4.0,
        visuals.bg_fill,
        visuals.bg_stroke,
        egui::StrokeKind::Inside,
    );
    // Overlapping-squares copy glyph, drawn as vectors so it stays crisp and
    // does not depend on an emoji font.
    let start_x = rect.center().x - content_w * 0.5;
    let center = egui::pos2(start_x + icon_w * 0.5, rect.center().y);
    let stroke = egui::Stroke::new(1.5_f32, egui::Color32::WHITE);
    let back = egui::Rect::from_min_size(center + egui::vec2(-5.5, -5.5), egui::vec2(7.5, 7.5));
    let front = egui::Rect::from_min_size(center + egui::vec2(-2.0, -2.0), egui::vec2(7.5, 7.5));
    ui.painter()
        .rect_stroke(back, 1.25, stroke, egui::StrokeKind::Inside);
    ui.painter().rect_filled(front, 1.25, visuals.bg_fill);
    ui.painter()
        .rect_stroke(front, 1.25, stroke, egui::StrokeKind::Inside);
    if let Some(galley) = galley {
        let pos = egui::pos2(
            start_x + icon_w + gap,
            rect.center().y - galley.size().y * 0.5,
        );
        ui.painter().galley(pos, galley, egui::Color32::WHITE);
    }
    let resp = crate::ui_ext::HoverTooltipExt::hover_tip(resp, "Copy snapshot to clipboard");
    if resp.clicked() {
        controller.request(target);
    }
    resp
}

/// Render `add_contents` inside a fixed-size, hidden-scrollbar capture viewport
/// forced to `offset`, and fill `report` from the scroll area output.
pub fn show_clip_scroll_area(
    ui: &mut egui::Ui,
    report: &mut ClipReport,
    wanted_size: Vec2,
    offset: Vec2,
    both: bool,
    add_contents: impl FnOnce(&mut egui::Ui),
) {
    let available = ui.available_size();
    let size = Vec2::new(
        wanted_size.x.min(available.x).max(1.0),
        wanted_size.y.min(available.y).max(1.0),
    );
    let output = ui
        .allocate_ui_with_layout(size, egui::Layout::top_down(egui::Align::Min), |ui| {
            let mut area = if both {
                egui::ScrollArea::both()
            } else {
                egui::ScrollArea::vertical()
            };
            area = area
                .id_salt("image_clip_scroll_area")
                .max_width(size.x)
                .max_height(size.y)
                .auto_shrink([false, false])
                .scroll_bar_visibility(
                    egui::containers::scroll_area::ScrollBarVisibility::AlwaysHidden,
                );
            area = if both {
                area.scroll_offset(offset)
            } else {
                area.vertical_scroll_offset(offset.y)
            };
            area.show(ui, add_contents)
        })
        .inner;
    report.viewport_rect = output.inner_rect;
    report.viewport_size = output.inner_rect.size();
    report.content_size = output.content_size;
    report.applied_offset = output.state.offset;
}

/// Swallow pointer hover while a clip frame is being rendered so hovered rows,
/// tooltips and card outlines do not leak into the captured image.
pub fn block_pointer_hover(ctx: &egui::Context) {
    let screen = ctx.content_rect();
    egui::Area::new(egui::Id::new("image_clip_pointer_blocker"))
        .order(egui::Order::Foreground)
        .fixed_pos(screen.min)
        .interactable(true)
        .show(ctx, |ui| {
            ui.allocate_rect(screen, egui::Sense::click());
        });
}

/// Small fixed-size child UI matching a previously measured viewport.
pub fn fixed_viewport_size(ui: &egui::Ui, wanted: Vec2) -> Vec2 {
    let available = ui.available_size();
    Vec2::new(
        wanted.x.min(available.x).max(1.0),
        wanted.y.min(available.y).max(1.0),
    )
}

/// A point on screen used by tests to build a deterministic viewport rect.
#[allow(dead_code)]
pub fn rect_from_origin(x: f32, y: f32, w: f32, h: f32) -> Rect {
    Rect::from_min_size(Pos2::new(x, y), Vec2::new(w, h))
}

#[cfg(test)]
mod tests {
    use super::{
        tile_offsets, visible_viewport, ClipReport, ClipTarget, ColorImage, ImageClipController,
        PixelRect, Rect, SnapshotFrameStyle, StitchState, Vec2,
    };
    use crate::panels::vault::{VaultSubTab, VaultTopTab};
    use eframe::egui::Color32;

    #[test]
    fn oversized_viewport_is_clipped_to_the_screenshot() {
        let viewport = PixelRect {
            x: 9,
            y: 16,
            width: 1060,
            height: 950,
        };
        assert_eq!(visible_viewport(viewport, [1077, 1000]), Some(viewport));
        assert_eq!(
            visible_viewport(viewport, [898, 1000]),
            Some(PixelRect {
                x: 9,
                y: 16,
                width: 889,
                height: 950,
            })
        );
        assert_eq!(
            visible_viewport(
                PixelRect {
                    x: 900,
                    y: 16,
                    width: 100,
                    height: 50,
                },
                [898, 1000]
            ),
            None
        );
    }

    #[test]
    fn tiles_cover_the_full_scrollable_range() {
        assert_eq!(tile_offsets(0, 500), vec![0]);
        assert_eq!(tile_offsets(500, 500), vec![0, 500]);
        assert_eq!(tile_offsets(900, 500), vec![0, 500, 900]);
        assert_eq!(tile_offsets(1200, 500), vec![0, 500, 1000, 1200]);
    }

    #[test]
    fn missing_clip_report_cancels_capture_cleanly() {
        let mut controller = ImageClipController::default();
        controller.active = Some(super::ActiveClip {
            target: ClipTarget::Exaltations,
            generation: 1,
            render_offset: Vec2::ZERO,
            last_report: None,
            stitch: None,
            last_progress: std::time::Instant::now(),
        });
        controller.record_report(ClipReport::default());
        assert!(!controller.is_capturing());
        let (message, _, ok) = controller.status.as_ref().expect("cancel status");
        assert!(!*ok);
        assert!(message.contains("cancelled"), "{message}");
        assert!(!message.contains("too large"), "{message}");
    }

    #[test]
    fn zero_viewport_cannot_loop_forever() {
        assert_eq!(tile_offsets(900, 0), vec![0]);
    }

    fn synthetic_screenshot(report: &ClipReport, content_w: usize, content_h: usize) -> ColorImage {
        let vp = PixelRect::from_points(report.viewport_rect, 1.0).unwrap();
        let (shot_w, shot_h) = (vp.x + vp.width + 8, vp.y + vp.height + 8);
        let mut pixels = vec![Color32::BLACK; shot_w * shot_h];
        let base_x = report.applied_offset.x.round() as usize;
        let base_y = report.applied_offset.y.round() as usize;
        for dy in 0..vp.height {
            for dx in 0..vp.width {
                let cx = base_x + dx;
                let cy = base_y + dy;
                let color = if cx < content_w && cy < content_h {
                    Color32::from_rgba_unmultiplied((cx % 256) as u8, (cy % 256) as u8, 77, 255)
                } else {
                    Color32::from_rgb(10, 20, 30)
                };
                let sx = vp.x + dx;
                let sy = vp.y + dy;
                pixels[sy * shot_w + sx] = color;
            }
        }
        ColorImage::new([shot_w, shot_h], pixels)
    }

    #[test]
    fn stitched_image_reassembles_full_content() {
        let target = ClipTarget::Exaltations;
        let (content_w, content_h) = (100usize, 130usize);
        let base_report = ClipReport {
            viewport_rect: Rect::from_min_size(
                eframe::egui::pos2(10.0, 20.0),
                Vec2::new(100.0, 50.0),
            ),
            viewport_size: Vec2::new(100.0, 50.0),
            content_size: Vec2::new(content_w as f32, content_h as f32),
            applied_offset: Vec2::ZERO,
            content_width: None,
            content_height: None,
        };
        let mut stitch = StitchState::new(&target, &base_report, 1.0, [200, 200]).unwrap();
        assert_eq!((stitch.width_px, stitch.height_px), (content_w, content_h));
        assert_eq!(stitch.tiles.len(), 3);

        for tile in stitch.tiles.clone() {
            let mut report = base_report;
            report.applied_offset = tile.offset_points;
            let shot = synthetic_screenshot(&report, content_w, content_h);
            stitch.blit(&shot, tile.offset_points).unwrap();
        }

        for y in 0..content_h {
            for x in 0..content_w {
                let idx = (y * content_w + x) * 4;
                assert_eq!(stitch.pixels[idx], (x % 256) as u8, "x={x} y={y}");
                assert_eq!(stitch.pixels[idx + 1], (y % 256) as u8, "x={x} y={y}");
                assert_eq!(stitch.pixels[idx + 3], 255, "x={x} y={y}");
            }
        }
    }

    #[test]
    fn requested_tile_offset_covers_the_trimmed_width() {
        let target = ClipTarget::CharacterStats { char_id: 0 };
        let base_report = ClipReport {
            viewport_rect: Rect::from_min_size(
                eframe::egui::pos2(10.0, 20.0),
                Vec2::new(60.0, 40.0),
            ),
            viewport_size: Vec2::new(60.0, 40.0),
            content_size: Vec2::new(100.0, 40.0),
            applied_offset: Vec2::ZERO,
            content_width: Some(100.0),
            content_height: None,
        };
        let mut stitch = StitchState::new(&target, &base_report, 1.0, [78, 68]).unwrap();
        assert_eq!(stitch.width_px, 100 + super::TRIM_RIGHT_PAD_PX);
        assert_eq!(stitch.tiles.len(), 2);
        for tile in stitch.tiles.clone() {
            let mut report = base_report;
            report.applied_offset = tile.offset_points;
            let shot = synthetic_screenshot(&report, 100, 40);
            stitch.blit(&shot, tile.offset_points).unwrap();
        }
        for y in 0..40 {
            for x in 0..100 {
                let idx = (y * stitch.width_px + x) * 4;
                assert_eq!(stitch.pixels[idx], (x % 256) as u8, "x={x} y={y}");
                assert_eq!(stitch.pixels[idx + 3], 255, "x={x} y={y}");
            }
        }
    }

    #[test]
    fn captured_content_covers_width_when_viewport_is_wider_than_window() {
        let target = ClipTarget::CharacterStats { char_id: 0 };
        let report = ClipReport {
            viewport_rect: Rect::from_min_size(
                eframe::egui::pos2(0.0, 0.0),
                Vec2::new(120.0, 40.0),
            ),
            viewport_size: Vec2::new(120.0, 40.0),
            content_size: Vec2::new(120.0, 40.0),
            applied_offset: Vec2::ZERO,
            content_width: Some(120.0),
            content_height: None,
        };
        let image_size = [80, 40];
        let mut stitch = StitchState::new(&target, &report, 1.0, image_size).unwrap();
        assert_eq!(stitch.viewport_px.width, 80);
        assert_eq!(stitch.width_px, 120 + super::TRIM_RIGHT_PAD_PX);
        assert_eq!(stitch.tiles.len(), 2);

        for tile in stitch.tiles.clone() {
            let base_x = tile.offset_points.x.round() as usize;
            let mut pixels = vec![Color32::from_rgb(10, 20, 30); image_size[0] * image_size[1]];
            for y in 0..image_size[1] {
                for x in 0..image_size[0] {
                    let cx = base_x + x;
                    if cx < 120 {
                        pixels[y * image_size[0] + x] = Color32::from_rgba_unmultiplied(
                            (cx % 256) as u8,
                            (y % 256) as u8,
                            77,
                            255,
                        );
                    }
                }
            }
            let shot = ColorImage::new(image_size, pixels);
            stitch.blit(&shot, tile.offset_points).unwrap();
        }

        for y in 0..40 {
            for x in 0..stitch.width_px {
                let idx = (y * stitch.width_px + x) * 4;
                assert_eq!(stitch.pixels[idx + 3], 255, "x={x} y={y}");
                if x < 120 {
                    assert_eq!(stitch.pixels[idx], (x % 256) as u8, "x={x} y={y}");
                }
            }
        }
    }

    #[test]
    fn chat_clip_keeps_exactly_the_visible_viewport() {
        let target = ClipTarget::ChatVisible;
        let report = ClipReport {
            viewport_rect: Rect::from_min_size(eframe::egui::pos2(5.0, 6.0), Vec2::new(80.0, 40.0)),
            viewport_size: Vec2::new(80.0, 40.0),
            content_size: Vec2::new(5000.0, 9000.0),
            applied_offset: Vec2::new(123.0, 456.0),
            content_width: None,
            content_height: None,
        };
        let stitch = StitchState::new(&target, &report, 1.0, [200, 200]).unwrap();
        assert_eq!((stitch.width_px, stitch.height_px), (80, 40));
        assert_eq!(stitch.tiles.len(), 1);
    }

    #[test]
    fn trimmed_width_crops_right_edge_and_keeps_margin() {
        let target = ClipTarget::Vault {
            top: VaultTopTab::Regular,
            sub: VaultSubTab::Vault,
        };
        let report = ClipReport {
            viewport_rect: Rect::from_min_size(
                eframe::egui::pos2(0.0, 0.0),
                Vec2::new(100.0, 100.0),
            ),
            viewport_size: Vec2::new(100.0, 100.0),
            content_size: Vec2::new(100.0, 80.0),
            applied_offset: Vec2::ZERO,
            content_width: Some(40.0),
            content_height: None,
        };
        let mut stitch = StitchState::new(&target, &report, 1.0, [108, 108]).unwrap();
        assert_eq!(
            (stitch.width_px, stitch.height_px),
            (40 + super::TRIM_RIGHT_PAD_PX, 80)
        );
        let shot = synthetic_screenshot(&report, 40, 80);
        stitch.blit(&shot, Vec2::ZERO).unwrap();
        for y in 0..stitch.height_px {
            for x in 0..stitch.width_px {
                let idx = (y * stitch.width_px + x) * 4;
                if x < 40 {
                    assert_eq!(stitch.pixels[idx], (x % 256) as u8);
                } else {
                    assert_eq!(&stitch.pixels[idx..idx + 3], &[10, 20, 30]);
                }
            }
        }
    }

    #[test]
    fn margins_are_uniform_and_full_width_rules_are_ignored() {
        let bg = Color32::from_rgb(25, 23, 36);
        let style = SnapshotFrameStyle {
            background: bg,
            band: super::darken_color(bg, 0.55),
            line: Color32::from_rgb(64, 61, 82),
        };
        let (w, h) = (60usize, 50usize);
        let mut pixels = Vec::with_capacity(w * h * 4);
        for _ in 0..w * h {
            pixels.extend_from_slice(&[25, 23, 36, 255]);
        }
        let set = |pixels: &mut Vec<u8>, x: usize, y: usize, color: [u8; 4]| {
            let i = (y * w + x) * 4;
            pixels[i..i + 4].copy_from_slice(&color);
        };
        for y in 5..=30 {
            for x in 4..=24 {
                set(&mut pixels, x, y, [200, 100, 50, 255]);
            }
        }
        for x in 0..w {
            set(&mut pixels, x, 40, [100, 100, 100, 255]);
        }
        let (nw, nh, out) = super::normalize_clip_margins(w, h, pixels, style);
        let content_w = 24 - 4 + 1;
        let content_h = 30 - 5 + 1;
        assert_eq!(nw, content_w + super::SNAPSHOT_INSET_PX * 2);
        assert_eq!(nh, content_h + super::SNAPSHOT_INSET_PX * 2);
        assert_eq!(&out[0..4], &[64, 61, 82, 255]);
        let band = super::rgba(style.band);
        let band_i = (nw + 1) * 4;
        assert_eq!(&out[band_i..band_i + 4], &band);
        let background = super::rgba(bg);
        let background_i = (super::FRAME_INSET_PX * nw + super::FRAME_INSET_PX) * 4;
        assert_eq!(&out[background_i..background_i + 4], &background);
        let inset = super::SNAPSHOT_INSET_PX;
        let first = (inset * nw + inset) * 4;
        assert_eq!(&out[first..first + 3], &[200, 100, 50]);
        let last = ((nh - inset - 1) * nw + (nw - inset - 1)) * 4;
        assert_eq!(&out[last..last + 3], &[200, 100, 50]);
        assert!(style.band.r() < bg.r());
        assert!(style.band.g() < bg.g());
        assert!(style.band.b() < bg.b());
    }

    #[test]
    fn snapshot_frame_uses_darker_theme_background() {
        let mut visuals = eframe::egui::Visuals::dark();
        visuals.panel_fill = Color32::from_rgb(46, 52, 64);
        visuals.window_stroke.color = Color32::from_rgb(76, 86, 106);
        let style = SnapshotFrameStyle::from_visuals(&visuals);
        assert_eq!(style.background, visuals.panel_fill);
        assert_eq!(style.line, visuals.window_stroke.color);
        assert!(style.band.r() < style.background.r());
        assert!(style.band.g() < style.background.g());
        assert!(style.band.b() < style.background.b());
    }

    #[test]
    fn oversized_images_are_downscaled_under_limit() {
        let (w, h) = (128usize, 128usize);
        let mut pixels = Vec::with_capacity(w * h * 4);
        let mut state = 0x1234_5678_u32;
        for _ in 0..w * h {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            pixels.extend_from_slice(&[
                (state >> 24) as u8,
                (state >> 16) as u8,
                (state >> 8) as u8,
                255,
            ]);
        }
        let initial = super::png_encoded_size(w, h, &pixels).unwrap();
        let target = initial / 2;
        let (out_w, out_h, out_pixels) =
            super::fit_image_for_discord_with_limit(w, h, pixels, target);
        let final_size = super::png_encoded_size(out_w, out_h, &out_pixels).unwrap();
        assert!(final_size <= target, "{final_size} <= {target}");
        assert!(out_w < w && out_h < h);
        assert_eq!(out_pixels.len(), out_w * out_h * 4);
    }
}
