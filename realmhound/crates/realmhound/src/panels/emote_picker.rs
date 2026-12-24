//! Emote codes (`:white_bag:`) in custom callout names: a picker for the emotes
//! the account owns, and a preview that shows codes as the game will.

use std::collections::{HashMap, HashSet};

use eframe::egui::{self, RichText, ScrollArea, Sense};
use realmhound_core::assets::AssetManager;

use crate::rendering::SpriteRenderer;
use crate::ui_ext::HoverTooltipExt;

const TILE_SIZE: f32 = 30.0;
const TILE_SPRITE_SIZE: f32 = 24.0;
const PICKER_HEIGHT: f32 = 160.0;
const INLINE_SPRITE_SIZE: f32 = 16.0;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Emote {
    id: i32,
    /// Chat code including the colons.
    code: String,
}

/// Every emote in the game, sorted by code.
#[derive(Debug, Default)]
pub(crate) struct EmoteCatalog {
    emotes: Vec<Emote>,
    by_code: HashMap<String, i32>,
}

impl EmoteCatalog {
    pub(crate) fn load(assets: &AssetManager) -> Self {
        Self::new(assets.objects_of_class("Emote"))
    }

    fn new(objects: Vec<(i32, String)>) -> Self {
        let mut emotes: Vec<Emote> = objects
            .into_iter()
            .map(|(id, name)| Emote {
                id,
                code: emote_code(&name),
            })
            .collect();
        emotes.sort_by(|a, b| a.code.cmp(&b.code).then(a.id.cmp(&b.id)));
        emotes.dedup_by(|a, b| a.code == b.code);
        let by_code = emotes.iter().map(|e| (e.code.clone(), e.id)).collect();
        Self { emotes, by_code }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.emotes.is_empty()
    }

    fn id(&self, code: &str) -> Option<i32> {
        self.by_code.get(&code.to_lowercase()).copied()
    }
}

/// "Cheeky Possessed Pumpkin Emote" is typed `:cheeky_possessed_pumpkin:`.
fn emote_code(object_name: &str) -> String {
    let name = object_name.trim();
    let name = name.strip_suffix(" Emote").unwrap_or(name);
    format!(":{}:", name.to_lowercase().replace(' ', "_"))
}

#[derive(Debug, PartialEq, Eq)]
enum Part<'a> {
    Text(&'a str),
    Emote { code: &'a str, id: i32 },
}

/// Split `text` at the emote codes the game knows. Other colons stay text.
fn split_codes<'a>(catalog: &EmoteCatalog, text: &'a str) -> Vec<Part<'a>> {
    let mut parts = Vec::new();
    let mut text_start = 0;
    let mut open = None;
    for (at, _) in text.match_indices(':') {
        if let Some(start) = open {
            let code = &text[start..=at];
            if let Some(id) = catalog.id(code) {
                if text_start < start {
                    parts.push(Part::Text(&text[text_start..start]));
                }
                parts.push(Part::Emote { code, id });
                text_start = at + 1;
                open = None;
                continue;
            }
        }
        open = Some(at);
    }
    if text_start < text.len() {
        parts.push(Part::Text(&text[text_start..]));
    }
    parts
}

/// `text` with `code` appended as its own word, or `None` when it would exceed
/// `limit` characters.
pub(crate) fn append_code(text: &str, code: &str, limit: usize) -> Option<String> {
    let separator = if text.is_empty() || text.ends_with(' ') {
        ""
    } else {
        " "
    };
    let joined = format!("{text}{separator}{code}");
    (joined.chars().count() <= limit).then_some(joined)
}

/// Draw `text` with owned emotes as images. The game sends emotes the account
/// does not own as plain text, so those keep their code and get a warning.
pub(crate) fn render_text(
    ui: &mut egui::Ui,
    sprites: &mut SpriteRenderer,
    catalog: &EmoteCatalog,
    owned: &HashSet<i32>,
    text: &str,
) {
    for part in split_codes(catalog, text) {
        match part {
            Part::Text(text) => {
                ui.label(RichText::new(text.trim()).small());
            }
            Part::Emote { code, id } if owned.contains(&id) => {
                let size = egui::Vec2::splat(INLINE_SPRITE_SIZE);
                let (rect, response) = ui.allocate_exact_size(size, Sense::hover());
                sprites.draw_sprite_in_rect(ui, id, rect);
                response.hover_tip(code);
            }
            Part::Emote { code, .. } => {
                ui.label(RichText::new(format!("{code} ⚠")).small())
                    .hover_tip(
                        "You inserted an emote you don't own on your account. The game will not \
                         display this emote in your callout.",
                    );
            }
        }
    }
}

/// Button that opens the picker, showing the Goofy emote.
pub(crate) fn render_button(
    ui: &mut egui::Ui,
    sprites: &mut SpriteRenderer,
    catalog: &EmoteCatalog,
    open: bool,
) -> egui::Response {
    let button = egui::Button::new("")
        .selected(open)
        .min_size(egui::Vec2::splat(TILE_SIZE));
    let response = ui.add(button);
    if let Some(id) = catalog.id(":goofy:") {
        let size = egui::Vec2::splat(20.0);
        let rect = egui::Rect::from_center_size(response.rect.center(), size);
        sprites.draw_sprite_in_rect(ui, id, rect);
    }
    response.hover_tip("Insert an emote")
}

/// Search box and grid of owned emotes. Returns the code that was clicked.
pub(crate) fn render_picker(
    ui: &mut egui::Ui,
    sprites: &mut SpriteRenderer,
    catalog: &EmoteCatalog,
    owned: &HashSet<i32>,
    search: &mut String,
) -> Option<String> {
    let mut picked = None;
    ui.horizontal(|ui| {
        ui.label("🔍");
        ui.add(
            egui::TextEdit::singleline(search)
                .desired_width(220.0)
                .hint_text("Search your emotes..."),
        );
    });
    ui.add_space(4.0);
    let found = matching_emotes(catalog, owned, search);
    if found.is_empty() {
        let message = if owned.is_empty() {
            "Press Refresh in the top bar to load the emotes you own."
        } else {
            "You own no emote with this name."
        };
        ui.label(RichText::new(message).weak());
        return None;
    }
    ScrollArea::vertical()
        .id_salt("emote_picker")
        .max_height(PICKER_HEIGHT)
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                for emote in found {
                    let tile = egui::Button::new("").min_size(egui::Vec2::splat(TILE_SIZE));
                    let response = ui.add(tile);
                    let size = egui::Vec2::splat(TILE_SPRITE_SIZE);
                    let rect = egui::Rect::from_center_size(response.rect.center(), size);
                    sprites.draw_sprite_in_rect(ui, emote.id, rect);
                    if response.hover_tip(&emote.code).clicked() {
                        picked = Some(emote.code.clone());
                    }
                }
            });
        });
    picked
}

fn matching_emotes<'a>(
    catalog: &'a EmoteCatalog,
    owned: &HashSet<i32>,
    search: &str,
) -> Vec<&'a Emote> {
    let search = search.trim().to_lowercase().replace(' ', "_");
    catalog
        .emotes
        .iter()
        .filter(|emote| owned.contains(&emote.id) && emote.code.contains(&search))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> EmoteCatalog {
        EmoteCatalog::new(vec![
            (1, "White Bag Emote".to_string()),
            (2, "Goofy Emote".to_string()),
            (3, "Cheeky Possessed Pumpkin Emote".to_string()),
        ])
    }

    #[test]
    fn codes_follow_the_games_spelling() {
        let codes: Vec<_> = catalog().emotes.into_iter().map(|e| e.code).collect();
        assert_eq!(
            codes,
            [":cheeky_possessed_pumpkin:", ":goofy:", ":white_bag:"]
        );
    }

    #[test]
    fn known_codes_split_out_of_the_text() {
        let emote = |code, id| Part::Emote { code, id };
        assert_eq!(
            split_codes(&catalog(), "shatts :goofy: go:White_Bag:"),
            [
                Part::Text("shatts "),
                emote(":goofy:", 2),
                Part::Text(" go"),
                emote(":White_Bag:", 1),
            ]
        );
    }

    #[test]
    fn other_colons_stay_text() {
        for text in ["ends at 10:30:15", ":unknown:", "::", "a:"] {
            assert_eq!(split_codes(&catalog(), text), [Part::Text(text)]);
        }
        // A stray colon does not hide the code right after it.
        assert_eq!(
            split_codes(&catalog(), "x::goofy:"),
            [
                Part::Text("x:"),
                Part::Emote {
                    code: ":goofy:",
                    id: 2
                }
            ]
        );
    }

    #[test]
    fn codes_are_appended_as_words_within_the_limit() {
        assert_eq!(append_code("", ":goofy:", 7).as_deref(), Some(":goofy:"));
        assert_eq!(
            append_code("hi", ":goofy:", 10).as_deref(),
            Some("hi :goofy:")
        );
        assert_eq!(
            append_code("hi ", ":goofy:", 10).as_deref(),
            Some("hi :goofy:")
        );
        assert_eq!(append_code("hey", ":goofy:", 10), None);
    }

    #[test]
    fn picker_lists_owned_emotes_matching_the_search() {
        let owned = HashSet::from([1, 2]);
        let found = |search| -> Vec<i32> {
            matching_emotes(&catalog(), &owned, search)
                .iter()
                .map(|e| e.id)
                .collect()
        };
        assert_eq!(found(""), [2, 1]);
        assert_eq!(found("White bag"), [1]);
        assert!(found("pumpkin").is_empty());
    }
}
