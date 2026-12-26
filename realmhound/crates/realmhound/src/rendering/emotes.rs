//! Emote parsing and resolution for inline `<sprite name=X>` tags in chat messages.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock};

use eframe::egui;
use realmhound_core::assets::{get_asset_manager, AssetManager};

use crate::rendering::SpriteRenderer;
use crate::ui_ext::HoverTooltipExt;

const SPRITE_TAG_PREFIX: &str = "<sprite name=";
const WARNING_EMOTE_ID: i32 = 49321;

pub(crate) const UNOWNED_EMOTE_TOOLTIP: &str =
    "You inserted an emote you don't own on your account. The game will not display this emote in your callout.";

/// Inline sprite size for emotes in chat text.
pub(crate) const EMOTE_SPRITE_SIZE: f32 = 16.0;

pub(crate) const EMOTE_TOGGLE_BUTTON_WIDTH: f32 = 30.0;

pub(crate) fn insert_emote_code_into_text(
    text: &mut String,
    code: &str,
    char_limit: usize,
) -> bool {
    let addition = format!(":{}:", code);
    if text.chars().count() + addition.chars().count() <= char_limit {
        text.push_str(&addition);
        true
    } else {
        false
    }
}

/// Horizontal padding around inline emote sprites.
pub(crate) const EMOTE_PADDING: f32 = 4.0;

/// A segment of message text: either plain text or an emote sprite reference.
pub(crate) enum EmoteSegment<'a> {
    Text(&'a str),
    Emote(&'a str),
}

/// Returns true if the text contains at least one `<sprite name=...>` tag.
pub(crate) fn has_emote_tags(text: &str) -> bool {
    text.contains(SPRITE_TAG_PREFIX)
}

/// Parse message text containing `<sprite name=X>` tags into segments.
/// Handles quoted (`'name'` or `"name"`) and unquoted attribute values.
pub(crate) fn parse_segments(text: &str) -> Vec<EmoteSegment<'_>> {
    let mut segments = Vec::new();
    let mut rest = text;

    while let Some(start) = rest.find(SPRITE_TAG_PREFIX) {
        if start > 0 {
            segments.push(EmoteSegment::Text(&rest[..start]));
        }
        let after_tag = &rest[start + SPRITE_TAG_PREFIX.len()..];
        if let Some(end) = after_tag.find('>') {
            let name = after_tag[..end].trim_matches(|c| c == '\'' || c == '"');
            segments.push(EmoteSegment::Emote(name));
            rest = &after_tag[end + 1..];
        } else {
            segments.push(EmoteSegment::Text(&rest[start..]));
            rest = "";
            break;
        }
    }

    if !rest.is_empty() {
        segments.push(EmoteSegment::Text(rest));
    }

    segments
}

/// Resolve an emote sprite tag name to an object ID.
/// Handles underscores, case differences, and the " Emote" id_name suffix convention.
pub(crate) fn resolve_emote_id(asset_manager: &AssetManager, name: &str) -> Option<i32> {
    let humanized = name.replace('_', " ");
    let with_suffix = format!("{humanized} Emote");

    if let Some(id) = asset_manager.object_id_for_name(&with_suffix) {
        return Some(id);
    }

    // Title-case fallback for lowercase tag names
    let title_cased: String = with_suffix
        .split_whitespace()
        .map(|w| {
            let mut c = w.chars();
            match c.next() {
                None => String::new(),
                Some(first) => first.to_uppercase().to_string() + c.as_str(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ");

    if title_cased != with_suffix {
        if let Some(id) = asset_manager.object_id_for_name(&title_cased) {
            return Some(id);
        }
    }

    asset_manager.object_id_for_name(name)
}

/// Convert an emote name to a human-readable display string.
pub(crate) fn display_name(name: &str) -> String {
    name.replace('_', " ")
}

/// Fallback text shown when an emote sprite can't be rendered.
pub(crate) fn fallback_text(name: &str) -> String {
    format!(" [{}] ", display_name(name))
}

/// Strip `<sprite name=X>` tags from text, replacing them with `[Name]` for plain-text contexts.
pub(crate) fn strip_tags(text: &str) -> String {
    if !has_emote_tags(text) {
        return text.to_string();
    }
    let segments = parse_segments(text);
    let mut out = String::with_capacity(text.len());
    for seg in segments {
        match seg {
            EmoteSegment::Text(t) => out.push_str(t),
            EmoteSegment::Emote(name) => {
                out.push('[');
                out.push_str(&display_name(name));
                out.push(']');
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Inline callout emote codes (`:code:`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EmoteCatalogEntry {
    pub id: i32,
    pub code: String,
    pub display_name: String,
}

static CATALOG: OnceLock<Mutex<Option<Arc<Vec<EmoteCatalogEntry>>>>> = OnceLock::new();

/// Convert an emote's internal object name (`"Cheeky Possessed Pumpkin Emote"`)
/// into its in-game chat code (`"cheeky_possessed_pumpkin"`).
pub(crate) fn emote_code_from_id_name(id_name: &str) -> Option<String> {
    let trimmed = id_name.trim();
    let base = trimmed
        .strip_suffix(" Emote")
        .or_else(|| trimmed.strip_suffix(" (emote)"))?;
    let code = base
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("_")
        .to_ascii_lowercase();
    (!code.is_empty()).then_some(code)
}

fn clean_display_name(display_name: &str, id_name: &str) -> String {
    let trimmed = display_name.trim();
    let clean = trimmed
        .strip_suffix(" (emote)")
        .or_else(|| trimmed.strip_suffix(" Emote"))
        .unwrap_or(trimmed);
    if clean.is_empty() {
        id_name
            .trim()
            .strip_suffix(" Emote")
            .unwrap_or(id_name)
            .to_string()
    } else {
        clean.to_string()
    }
}

fn build_catalog() -> Vec<EmoteCatalogEntry> {
    let mut entries: Vec<EmoteCatalogEntry> = get_asset_manager()
        .emote_objects()
        .into_iter()
        .filter_map(|(id, id_name, display_name)| {
            let code = emote_code_from_id_name(&id_name)?;
            Some(EmoteCatalogEntry {
                id,
                code,
                display_name: clean_display_name(&display_name, &id_name),
            })
        })
        .collect();
    entries.sort_by(|a, b| a.code.cmp(&b.code).then_with(|| a.id.cmp(&b.id)));
    entries
}

/// Cached catalog of all game emotes. Retries while the asset manager has not
/// finished loading so an early empty result isn't sticky.
pub(crate) fn emote_catalog() -> Arc<Vec<EmoteCatalogEntry>> {
    let lock = CATALOG.get_or_init(|| Mutex::new(None));
    let mut guard = lock.lock().unwrap();
    if let Some(catalog) = guard.as_ref() {
        if !catalog.is_empty() {
            return Arc::clone(catalog);
        }
    }
    let catalog = Arc::new(build_catalog());
    *guard = Some(Arc::clone(&catalog));
    catalog
}

/// Normalize user-entered emote code text for lookup/search.
pub(crate) fn normalize_emote_code(input: &str) -> String {
    input
        .trim()
        .trim_matches(':')
        .trim()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("_")
        .to_ascii_lowercase()
}

pub(crate) fn catalog_lookup<'a>(
    catalog: &'a [EmoteCatalogEntry],
    code: &str,
) -> Option<&'a EmoteCatalogEntry> {
    let normalized = normalize_emote_code(code);
    if normalized.is_empty() {
        return None;
    }
    catalog.iter().find(|entry| entry.code == normalized)
}

pub(crate) fn goofy_emote_id(catalog: &[EmoteCatalogEntry]) -> i32 {
    catalog_lookup(catalog, "goofy")
        .map(|entry| entry.id)
        .unwrap_or(49681)
}

pub(crate) fn owned_emote_matches<'a>(
    catalog: &'a [EmoteCatalogEntry],
    owned: &[i32],
    query: &str,
) -> Vec<&'a EmoteCatalogEntry> {
    let owned_set: HashSet<i32> = owned.iter().copied().collect();
    let raw_query = query.trim().trim_matches(':').trim().to_ascii_lowercase();
    let code_query = normalize_emote_code(query);
    catalog
        .iter()
        .filter(|entry| owned_set.contains(&entry.id))
        .filter(|entry| {
            raw_query.is_empty()
                || entry.code.contains(&code_query)
                || entry.display_name.to_ascii_lowercase().contains(&raw_query)
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CalloutSegment<'a> {
    Text(&'a str),
    EmoteCode { code: &'a str, raw: &'a str },
}

fn is_emote_code_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '\'' | '.')
}

/// Parse `:code:` emote codes alongside plain text.
pub(crate) fn parse_emote_codes(text: &str) -> Vec<CalloutSegment<'_>> {
    let mut segments = Vec::new();
    let mut text_start = 0;
    let mut search_from = 0;

    while let Some(open_rel) = text[search_from..].find(':') {
        let open = search_from + open_rel;
        let after = open + 1;
        let Some(close_rel) = text[after..].find(':') else {
            break;
        };
        let close = after + close_rel;
        let token = &text[after..close];
        let valid = !token.is_empty()
            && token.chars().all(is_emote_code_char)
            && token.chars().any(|c| c.is_ascii_alphabetic());
        if valid {
            if open > text_start {
                segments.push(CalloutSegment::Text(&text[text_start..open]));
            }
            segments.push(CalloutSegment::EmoteCode {
                code: token,
                raw: &text[open..=close],
            });
            text_start = close + 1;
            search_from = text_start;
        } else {
            search_from = after;
        }
    }

    if text_start < text.len() {
        segments.push(CalloutSegment::Text(&text[text_start..]));
    }
    segments
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResolvedEmoteSegment<'a> {
    Text(&'a str),
    OwnedEmote { code: &'a str, id: i32 },
    UnownedEmote { raw: &'a str },
}

pub(crate) fn resolve_callout_segments<'a>(
    text: &'a str,
    catalog: &[EmoteCatalogEntry],
    owned: &[i32],
) -> Vec<ResolvedEmoteSegment<'a>> {
    parse_emote_codes(text)
        .into_iter()
        .map(|segment| match segment {
            CalloutSegment::Text(text) => ResolvedEmoteSegment::Text(text),
            CalloutSegment::EmoteCode { code, raw } => match catalog_lookup(catalog, code) {
                Some(entry) if owned.contains(&entry.id) => {
                    ResolvedEmoteSegment::OwnedEmote { code, id: entry.id }
                }
                _ => ResolvedEmoteSegment::UnownedEmote { raw },
            },
        })
        .collect()
}

pub(crate) fn has_emote_codes(text: &str) -> bool {
    parse_emote_codes(text)
        .iter()
        .any(|segment| matches!(segment, CalloutSegment::EmoteCode { .. }))
}

fn draw_emote_or_fallback(
    ui: &egui::Ui,
    sprite_renderer: &mut SpriteRenderer,
    id: i32,
    rect: egui::Rect,
    fallback: &str,
    fallback_size: f32,
    color: egui::Color32,
) {
    if !sprite_renderer.draw_sprite_in_rect(ui, id, rect) {
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            fallback,
            egui::FontId::proportional(fallback_size),
            color,
        );
    }
}

/// Render text with inline owned-emote sprites and unowned-code warnings in a
/// wrapping UI row. Used in settings previews and saved custom-name rows.
pub(crate) fn render_callout_text_ui(
    ui: &mut egui::Ui,
    text: &str,
    color: egui::Color32,
    font: egui::FontId,
    catalog: &[EmoteCatalogEntry],
    owned: &[i32],
    sprite_renderer: &mut SpriteRenderer,
) {
    let segments = resolve_callout_segments(text, catalog, owned);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        for segment in segments {
            match segment {
                ResolvedEmoteSegment::Text(t) if !t.is_empty() => {
                    ui.label(egui::RichText::new(t).font(font.clone()).color(color));
                }
                ResolvedEmoteSegment::OwnedEmote { code, id } => {
                    ui.add_space(2.0);
                    let (rect, resp) = ui.allocate_exact_size(
                        egui::vec2(EMOTE_SPRITE_SIZE, EMOTE_SPRITE_SIZE),
                        egui::Sense::hover(),
                    );
                    draw_emote_or_fallback(
                        ui,
                        sprite_renderer,
                        id,
                        rect,
                        &format!(":{}:", code),
                        10.0,
                        color,
                    );
                    resp.hover_tip(format!(":{}:", code));
                    ui.add_space(2.0);
                }
                ResolvedEmoteSegment::UnownedEmote { raw } => {
                    let text_resp =
                        ui.label(egui::RichText::new(raw).font(font.clone()).color(color));
                    let (rect, icon_resp) = ui.allocate_exact_size(
                        egui::vec2(EMOTE_SPRITE_SIZE, EMOTE_SPRITE_SIZE),
                        egui::Sense::hover(),
                    );
                    draw_emote_or_fallback(
                        ui,
                        sprite_renderer,
                        WARNING_EMOTE_ID,
                        rect,
                        "❗",
                        14.0,
                        color,
                    );
                    (text_resp | icon_resp).hover_tip(UNOWNED_EMOTE_TOOLTIP);
                }
                _ => {}
            }
        }
    });
}

struct CalloutDrawItem<'a> {
    kind: CalloutDrawKind<'a>,
    width: f32,
}

enum CalloutDrawKind<'a> {
    Text(Arc<egui::Galley>),
    OwnedEmote {
        code: &'a str,
        id: i32,
    },
    UnownedEmote {
        galley: Arc<egui::Galley>,
        raw_width: f32,
    },
}

/// Paint emote-aware text right-aligned to `right` (used by the Live Feed
/// callout preview). Returns the painted bounding rect.
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_callout_text_right_aligned(
    ui: &egui::Ui,
    sprite_renderer: &mut SpriteRenderer,
    right: f32,
    center_y: f32,
    prefix: &str,
    text: &str,
    color: egui::Color32,
    font: egui::FontId,
    catalog: &[EmoteCatalogEntry],
    owned: &[i32],
) -> egui::Rect {
    let mut items: Vec<CalloutDrawItem<'_>> = Vec::new();
    let prefix_galley = ui
        .painter()
        .layout_no_wrap(prefix.to_string(), font.clone(), color);
    let prefix_width = prefix_galley.size().x;
    items.push(CalloutDrawItem {
        kind: CalloutDrawKind::Text(prefix_galley),
        width: prefix_width,
    });

    for segment in resolve_callout_segments(text, catalog, owned) {
        match segment {
            ResolvedEmoteSegment::Text(t) if !t.is_empty() => {
                let galley = ui
                    .painter()
                    .layout_no_wrap(t.to_string(), font.clone(), color);
                let width = galley.size().x;
                items.push(CalloutDrawItem {
                    kind: CalloutDrawKind::Text(galley),
                    width,
                });
            }
            ResolvedEmoteSegment::OwnedEmote { code, id } => {
                items.push(CalloutDrawItem {
                    kind: CalloutDrawKind::OwnedEmote { code, id },
                    width: EMOTE_SPRITE_SIZE + 4.0,
                });
            }
            ResolvedEmoteSegment::UnownedEmote { raw } => {
                let galley = ui
                    .painter()
                    .layout_no_wrap(raw.to_string(), font.clone(), color);
                let raw_width = galley.size().x;
                items.push(CalloutDrawItem {
                    kind: CalloutDrawKind::UnownedEmote { galley, raw_width },
                    width: raw_width + 1.0 + EMOTE_SPRITE_SIZE,
                });
            }
            _ => {}
        }
    }

    let total_width: f32 = items.iter().map(|item| item.width).sum();
    let start_x = right - total_width;
    let mut x = start_x;
    for (idx, item) in items.into_iter().enumerate() {
        match item.kind {
            CalloutDrawKind::Text(galley) => {
                let h = galley.size().y;
                ui.painter()
                    .galley(egui::pos2(x, center_y - h / 2.0), galley, color);
            }
            CalloutDrawKind::OwnedEmote { code, id } => {
                let rect = egui::Rect::from_center_size(
                    egui::pos2(x + 2.0 + EMOTE_SPRITE_SIZE / 2.0, center_y),
                    egui::vec2(EMOTE_SPRITE_SIZE, EMOTE_SPRITE_SIZE),
                );
                draw_emote_or_fallback(
                    ui,
                    sprite_renderer,
                    id,
                    rect,
                    &format!(":{}:", code),
                    10.0,
                    color,
                );
                let resp = ui.interact(
                    rect,
                    egui::Id::new((
                        "lf_callout_emote",
                        rect.min.x.to_bits(),
                        rect.min.y.to_bits(),
                        idx,
                    )),
                    egui::Sense::hover(),
                );
                resp.hover_tip(format!(":{}:", code));
            }
            CalloutDrawKind::UnownedEmote { galley, raw_width } => {
                let h = galley.size().y;
                ui.painter()
                    .galley(egui::pos2(x, center_y - h / 2.0), galley, color);
                let rect = egui::Rect::from_center_size(
                    egui::pos2(x + raw_width + 1.0 + EMOTE_SPRITE_SIZE / 2.0, center_y),
                    egui::vec2(EMOTE_SPRITE_SIZE, EMOTE_SPRITE_SIZE),
                );
                draw_emote_or_fallback(
                    ui,
                    sprite_renderer,
                    WARNING_EMOTE_ID,
                    rect,
                    "❗",
                    14.0,
                    color,
                );
                let resp = ui.interact(
                    rect,
                    egui::Id::new((
                        "lf_callout_emote_warn",
                        rect.min.x.to_bits(),
                        rect.min.y.to_bits(),
                        idx,
                    )),
                    egui::Sense::hover(),
                );
                resp.hover_tip(UNOWNED_EMOTE_TOOLTIP);
            }
        }
        x += item.width;
    }

    egui::Rect::from_min_max(
        egui::pos2(start_x, center_y - EMOTE_SPRITE_SIZE / 2.0),
        egui::pos2(right, center_y + EMOTE_SPRITE_SIZE / 2.0),
    )
}

pub(crate) fn render_emote_toggle_button(
    ui: &mut egui::Ui,
    shadcn: &crate::shadcn_ui::Shadcn,
    sprite_renderer: &mut SpriteRenderer,
    catalog: &[EmoteCatalogEntry],
) -> bool {
    let (fill, stroke) = shadcn.small_button_colors();
    let (rect, resp) = ui.allocate_exact_size(
        egui::vec2(
            EMOTE_TOGGLE_BUTTON_WIDTH,
            crate::shadcn_ui::SMALL_BUTTON_HEIGHT,
        ),
        egui::Sense::click(),
    );
    ui.painter()
        .rect(rect, 4.0, fill, stroke, egui::StrokeKind::Inside);
    let icon_rect = egui::Rect::from_center_size(rect.center(), egui::vec2(18.0, 18.0));
    let goofy_id = goofy_emote_id(catalog);
    if !sprite_renderer.draw_sprite_in_rect(ui, goofy_id, icon_rect) {
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            ":goofy:",
            egui::FontId::proportional(8.0),
            ui.visuals().text_color(),
        );
    }
    resp.hover_tip("Insert emote").clicked()
}

pub(crate) fn render_emote_selector(
    ui: &mut egui::Ui,
    shadcn: &crate::shadcn_ui::Shadcn,
    id_prefix: &str,
    catalog: &[EmoteCatalogEntry],
    owned: &[i32],
    sprite_renderer: &mut SpriteRenderer,
    search: &mut String,
) -> Option<String> {
    let mut chosen = None;
    ui.vertical(|ui| {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Search emotes:").small());
            ui.add(
                egui::TextEdit::singleline(search)
                    .desired_width(220.0)
                    .hint_text("Search emote code..."),
            );
            if !search.is_empty() && shadcn.btn_x(ui).clicked() {
                search.clear();
            }
        });
        ui.add_space(4.0);
        let matches = owned_emote_matches(catalog, owned, search);
        if matches.is_empty() {
            ui.label(
                egui::RichText::new(if owned.is_empty() {
                    "No owned emotes found. Refresh your account data."
                } else {
                    "No matching emotes."
                })
                .weak()
                .small(),
            );
        } else {
            egui::ScrollArea::vertical()
                .id_salt((id_prefix, "emote_matrix"))
                .max_height(148.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                        for entry in matches {
                            let (rect, resp) = ui
                                .allocate_exact_size(egui::vec2(30.0, 30.0), egui::Sense::click());
                            let visuals = ui.style().interact(&resp);
                            ui.painter().rect(
                                rect,
                                4.0,
                                visuals.bg_fill,
                                visuals.bg_stroke,
                                egui::StrokeKind::Inside,
                            );
                            let icon_rect = rect.shrink(3.0);
                            if !sprite_renderer.draw_sprite_in_rect(ui, entry.id, icon_rect) {
                                ui.painter().text(
                                    rect.center(),
                                    egui::Align2::CENTER_CENTER,
                                    format!(":{}:", entry.code),
                                    egui::FontId::proportional(8.0),
                                    visuals.text_color(),
                                );
                            }
                            if resp.hover_tip(format!(":{}:", entry.code)).clicked() {
                                chosen = Some(entry.code.clone());
                            }
                        }
                    });
                });
        }
    });
    chosen
}

pub(crate) fn render_preview_with_emotes(
    ui: &mut egui::Ui,
    lines: &[String],
    catalog: &[EmoteCatalogEntry],
    owned: &[i32],
    sprite_renderer: &mut SpriteRenderer,
) {
    let color = egui::Color32::from_rgb(120, 220, 120);
    ui.label(egui::RichText::new("Preview:").weak().small());
    for line in lines {
        if has_emote_codes(line) {
            render_callout_text_ui(
                ui,
                line,
                color,
                egui::FontId::monospace(13.0),
                catalog,
                owned,
                sprite_renderer,
            );
        } else {
            ui.label(egui::RichText::new(line).monospace().color(color));
        }
    }
    ui.add_space(6.0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_basic() {
        let text = "hello<sprite name=Bunshaker>world";
        let segments = parse_segments(text);
        assert_eq!(segments.len(), 3);
        assert!(matches!(segments[0], EmoteSegment::Text("hello")));
        assert!(matches!(segments[1], EmoteSegment::Emote("Bunshaker")));
        assert!(matches!(segments[2], EmoteSegment::Text("world")));
    }

    #[test]
    fn parse_multiple() {
        let text = "<sprite name=Bunshaker><sprite name=Bunny_Knife>";
        let segments = parse_segments(text);
        assert_eq!(segments.len(), 2);
        assert!(matches!(segments[0], EmoteSegment::Emote("Bunshaker")));
        assert!(matches!(segments[1], EmoteSegment::Emote("Bunny_Knife")));
    }

    #[test]
    fn parse_no_tags() {
        let text = "just normal text";
        let segments = parse_segments(text);
        assert_eq!(segments.len(), 1);
        assert!(matches!(
            segments[0],
            EmoteSegment::Text("just normal text")
        ));
    }

    #[test]
    fn parse_quoted_name() {
        let text = "<sprite name='bunny_butt'>";
        let segments = parse_segments(text);
        assert_eq!(segments.len(), 1);
        assert!(matches!(segments[0], EmoteSegment::Emote("bunny_butt")));
    }

    #[test]
    fn parse_double_quoted_name() {
        let text = "<sprite name=\"Exploding_Head\">";
        let segments = parse_segments(text);
        assert_eq!(segments.len(), 1);
        assert!(matches!(segments[0], EmoteSegment::Emote("Exploding_Head")));
    }

    #[test]
    fn strip_replaces_underscores() {
        let text = "hey<sprite name=Bunny_Knife>look";
        assert_eq!(strip_tags(text), "hey[Bunny Knife]look");
    }

    #[test]
    fn strip_no_tags_unchanged() {
        assert_eq!(strip_tags("hello world"), "hello world");
    }

    #[test]
    fn fallback_text_format() {
        assert_eq!(fallback_text("Bunny_Knife"), " [Bunny Knife] ");
    }

    #[test]
    fn emote_codes_derive_from_internal_names() {
        assert_eq!(
            emote_code_from_id_name("Goofy Emote").as_deref(),
            Some("goofy")
        );
        assert_eq!(
            emote_code_from_id_name("Cheeky Possessed Pumpkin Emote").as_deref(),
            Some("cheeky_possessed_pumpkin")
        );
        assert_eq!(
            emote_code_from_id_name("Disturbed Ivory Wyvern Emote").as_deref(),
            Some("disturbed_ivory_wyvern")
        );
        assert_eq!(
            emote_code_from_id_name("Hero's Bronze Trophy Emote").as_deref(),
            Some("hero's_bronze_trophy")
        );
        assert_eq!(emote_code_from_id_name("Cheeky Possessed Pumpkin"), None);
    }

    #[test]
    fn parse_emote_codes_mixes_text_and_codes() {
        let segments = parse_emote_codes("loot :goofy: :cheeky_possessed_pumpkin: soon");
        assert_eq!(
            segments,
            vec![
                CalloutSegment::Text("loot "),
                CalloutSegment::EmoteCode {
                    code: "goofy",
                    raw: ":goofy:",
                },
                CalloutSegment::Text(" "),
                CalloutSegment::EmoteCode {
                    code: "cheeky_possessed_pumpkin",
                    raw: ":cheeky_possessed_pumpkin:",
                },
                CalloutSegment::Text(" soon"),
            ]
        );
    }

    #[test]
    fn parse_emote_codes_ignores_non_emote_colons() {
        assert_eq!(
            parse_emote_codes("10:30: x :not an emote: :123:"),
            vec![CalloutSegment::Text("10:30: x :not an emote: :123:")]
        );
    }

    #[test]
    fn resolve_callout_segments_checks_catalog_and_ownership() {
        let catalog = vec![
            EmoteCatalogEntry {
                id: 49681,
                code: "goofy".to_string(),
                display_name: "Goofy".to_string(),
            },
            EmoteCatalogEntry {
                id: 64935,
                code: "confused_white_snake".to_string(),
                display_name: "Confused White Snake".to_string(),
            },
        ];
        let owned = [49681];
        let segments = resolve_callout_segments(
            "hi :goofy: :confused_white_snake: :unknown_code:",
            &catalog,
            &owned,
        );
        assert_eq!(
            segments,
            vec![
                ResolvedEmoteSegment::Text("hi "),
                ResolvedEmoteSegment::OwnedEmote {
                    code: "goofy",
                    id: 49681,
                },
                ResolvedEmoteSegment::Text(" "),
                ResolvedEmoteSegment::UnownedEmote {
                    raw: ":confused_white_snake:",
                },
                ResolvedEmoteSegment::Text(" "),
                ResolvedEmoteSegment::UnownedEmote {
                    raw: ":unknown_code:",
                },
            ]
        );
    }

    #[test]
    fn owned_emote_search_matches_code_and_display_name() {
        let catalog = vec![
            EmoteCatalogEntry {
                id: 1,
                code: "goofy".to_string(),
                display_name: "Goofy".to_string(),
            },
            EmoteCatalogEntry {
                id: 2,
                code: "cheeky_possessed_pumpkin".to_string(),
                display_name: "Cheeky Possessed Pumpkin".to_string(),
            },
            EmoteCatalogEntry {
                id: 3,
                code: "confused_white_snake".to_string(),
                display_name: "Confused White Snake".to_string(),
            },
        ];
        let owned = [1, 2];
        let codes = |query: &str| -> Vec<String> {
            owned_emote_matches(&catalog, &owned, query)
                .into_iter()
                .map(|entry| entry.code.clone())
                .collect()
        };
        assert_eq!(codes(""), vec!["goofy", "cheeky_possessed_pumpkin"]);
        assert_eq!(codes("pumpkin"), vec!["cheeky_possessed_pumpkin"]);
        assert_eq!(codes(":goofy:"), vec!["goofy"]);
        assert!(codes("snake").is_empty());
    }

    #[test]
    fn catalog_lookup_resolves_issue_examples_when_assets_are_loaded() {
        let catalog = emote_catalog();
        if catalog.is_empty() {
            return;
        }
        assert_eq!(
            catalog_lookup(&catalog, "goofy").map(|entry| entry.id),
            Some(49681)
        );
        assert!(catalog_lookup(&catalog, "cheeky_possessed_pumpkin").is_some());
        assert!(catalog_lookup(&catalog, "disturbed_ivory_wyvern").is_some());
        assert!(catalog_lookup(&catalog, "confused_white_snake").is_some());
    }

    #[test]
    fn emote_code_insertion_respects_the_character_limit() {
        let mut text = "snake ".to_string();
        assert!(insert_emote_code_into_text(&mut text, "goofy", 50));
        assert_eq!(text, "snake :goofy:");
        assert!(!insert_emote_code_into_text(
            &mut text,
            "cheeky_possessed_pumpkin",
            20
        ));
        assert_eq!(text, "snake :goofy:");
    }
}
