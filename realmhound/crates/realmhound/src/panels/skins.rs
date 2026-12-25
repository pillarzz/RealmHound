//! Trophy Hall "Skins" and "Pet skins" pages. Owned skins are drawn in colour,
//! missing ones darkened.
//!
//! Player skins form a matrix with one column per class. Collections come
//! first, one per row; the remaining skins follow in alphabetical order below
//! their class. Pet skins are grouped by family.

use std::collections::HashSet;
use std::sync::mpsc::{self, Receiver, TryRecvError};

use eframe::egui::{self, Align2, Color32, FontId, RichText, ScrollArea, Sense};
use realmhound_core::api::CharacterClass;
use realmhound_core::assets::{get_asset_manager, PetSkin, PlayerSkin, SkinCatalog};
use realmhound_core::vault::AccountData;

use crate::panels::PanelContext;
use crate::rendering::SpriteRenderer;
use crate::ui_ext::{status_pill, HoverTooltipExt, PILL_GOLD};

const CLASS_COUNT: usize = 19;

/// Class columns grouped by weapon, like the Exaltations tab.
const CLASSES: [CharacterClass; CLASS_COUNT] = [
    CharacterClass::Rogue,
    CharacterClass::Assassin,
    CharacterClass::Trickster,
    CharacterClass::Archer,
    CharacterClass::Huntress,
    CharacterClass::Bard,
    CharacterClass::Wizard,
    CharacterClass::Necromancer,
    CharacterClass::Mystic,
    CharacterClass::Priest,
    CharacterClass::Sorcerer,
    CharacterClass::Summoner,
    CharacterClass::Druid,
    CharacterClass::Warrior,
    CharacterClass::Knight,
    CharacterClass::Paladin,
    CharacterClass::Ninja,
    CharacterClass::Samurai,
    CharacterClass::Kensei,
];

const LABEL_WIDTH: f32 = 170.0;
const HEADER_HEIGHT: f32 = 60.0;
/// Narrower class columns leave their name to the tooltip.
const NAMED_CELL_WIDTH: f32 = 64.0;
const ROW_HEIGHT: f32 = 42.0;
const MIN_CELL_WIDTH: f32 = 40.0;
const MAX_CELL_WIDTH: f32 = 72.0;
const PET_CELL_WIDTH: f32 = 44.0;
const SPRITE_SIZE: f32 = 34.0;
/// Dark enough to read as missing, light enough to recognise the skin.
const MISSING_TINT: Color32 = Color32::from_rgb(65, 65, 65);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SkinKind {
    Player,
    Pet,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Show {
    All,
    Owned,
    Missing,
}

impl Show {
    fn allows(self, owned: bool) -> bool {
        match self {
            Show::All => true,
            Show::Owned => owned,
            Show::Missing => !owned,
        }
    }
}

/// One matrix row: the catalog index of each class's skin.
type Cells = [Option<usize>; CLASS_COUNT];

#[derive(Debug, Clone, PartialEq, Eq)]
enum Row {
    Collection {
        name: String,
        owned: usize,
        total: usize,
        cells: Cells,
    },
    /// Heading above the skins that belong to no collection.
    OthersHeading,
    Others {
        cells: Cells,
    },
}

/// Rows and totals for one combination of account state and filters.
#[derive(Debug, Default)]
struct Matrix {
    rows: Vec<Row>,
    owned: HashSet<i32>,
    /// (owned, total) per class column, ignoring the filters.
    class_totals: [(usize, usize); CLASS_COUNT],
}

/// One line of a pet family's grid.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PetLine {
    /// Family name with its (owned, total), on the family's first line only.
    heading: Option<(String, usize, usize)>,
    /// Indices into the catalog's pet skins.
    pets: Vec<usize>,
}

#[derive(Debug, Default)]
struct PetGrid {
    lines: Vec<PetLine>,
    owned: HashSet<i32>,
    /// (owned, total), ignoring the filters.
    totals: (usize, usize),
}

enum Catalog {
    NotLoaded,
    Loading(Receiver<Result<SkinCatalog, String>>),
    Ready(SkinCatalog),
    Failed(String),
}

pub(crate) struct SkinsPage {
    catalog: Catalog,
    show: Show,
    search: String,
    matrix: Matrix,
    /// Account epoch and filters `matrix` was built for.
    matrix_key: Option<(u64, Show, String)>,
    pets: PetGrid,
    /// Like `matrix_key`, plus the number of pets per line.
    pets_key: Option<(u64, Show, String, usize)>,
}

impl SkinsPage {
    pub(crate) fn new() -> Self {
        Self {
            catalog: Catalog::NotLoaded,
            show: Show::All,
            search: String::new(),
            matrix: Matrix::default(),
            matrix_key: None,
            pets: PetGrid::default(),
            pets_key: None,
        }
    }

    /// Filter controls, drawn inside Trophy Hall's header band.
    pub(crate) fn render_controls(
        &mut self,
        ui: &mut egui::Ui,
        shadcn: &crate::shadcn_ui::Shadcn,
        kind: SkinKind,
    ) {
        ui.label("Show:");
        for (show, label) in [
            (Show::All, "All"),
            (Show::Owned, "Owned"),
            (Show::Missing, "Missing"),
        ] {
            let mut selected = self.show == show;
            if shadcn.tgl(ui, &mut selected, label).clicked() {
                self.show = show;
            }
        }
        shadcn.band_divider(ui);
        ui.label("🔍");
        ui.add(
            egui::TextEdit::singleline(&mut self.search)
                .desired_width(160.0)
                .hint_text(match kind {
                    SkinKind::Player => "Skin, collection or class",
                    SkinKind::Pet => "Pet skin or family",
                }),
        );
        shadcn.band_divider(ui);
        match kind {
            SkinKind::Player => {
                let (owned, total) = self
                    .matrix
                    .class_totals
                    .iter()
                    .fold((0, 0), |sum, class| (sum.0 + class.0, sum.1 + class.1));
                if total > 0 {
                    ui.label(RichText::new(format!("{owned} of {total} skins")).strong())
                        .hover_tip(
                            "ST set skins are not counted: they are worn with their set instead \
                             of being unlocked.",
                        );
                }
            }
            SkinKind::Pet => {
                let (owned, total) = self.pets.totals;
                if total > 0 {
                    ui.label(RichText::new(format!("{owned} of {total} pet skins")).strong());
                }
            }
        }
    }

    pub(crate) fn render(&mut self, ui: &mut egui::Ui, ctx: &mut PanelContext, kind: SkinKind) {
        realmhound_core::prof_function!();
        self.poll_catalog(ui.ctx());
        let catalog = match &self.catalog {
            Catalog::Ready(catalog) => catalog,
            Catalog::Failed(error) => {
                let message = format!("Skins could not be loaded.\n{error}");
                let mut retry = false;
                ui.vertical_centered(|ui| {
                    ui.add_space(40.0);
                    ui.label(message);
                    ui.add_space(8.0);
                    retry = ctx.shadcn.btn(ui, "Retry").clicked();
                });
                if retry {
                    self.catalog = Catalog::NotLoaded;
                }
                return;
            }
            Catalog::NotLoaded | Catalog::Loading(_) => {
                ui.centered_and_justified(|ui| ui.spinner());
                return;
            }
        };

        if ctx.account_data.owned_wardrobe_ids.is_empty() {
            ui.label(
                RichText::new("Press Refresh in the top bar to load the skins you own.")
                    .color(Color32::from_rgb(230, 180, 80)),
            );
        }
        let query = self.search.trim().to_lowercase();
        let empty = match kind {
            SkinKind::Player => {
                let key = (ctx.account_epoch, self.show, query);
                if self.matrix_key.as_ref() != Some(&key) {
                    let owned = owned_skins(ctx.account_data);
                    self.matrix = build_matrix(catalog, owned, self.show, &key.2);
                    self.matrix_key = Some(key);
                }
                self.matrix.rows.is_empty()
            }
            SkinKind::Pet => {
                let width =
                    ui.available_width() - LABEL_WIDTH - ui.spacing().scroll.allocated_width();
                let per_line = ((width / PET_CELL_WIDTH) as usize).max(1);
                let key = (ctx.account_epoch, self.show, query, per_line);
                if self.pets_key.as_ref() != Some(&key) {
                    let owned = owned_pet_skins(ctx.account_data);
                    self.pets =
                        build_pet_grid(catalog.pet_skins(), owned, self.show, &key.2, per_line);
                    self.pets_key = Some(key);
                }
                self.pets.lines.is_empty()
            }
        };
        if empty {
            ui.centered_and_justified(|ui| ui.label("No skins match the current filters."));
            return;
        }
        match kind {
            SkinKind::Player => {
                render_matrix(ui, ctx.sprite_renderer, catalog.skins(), &self.matrix)
            }
            SkinKind::Pet => {
                render_pet_grid(ui, ctx.sprite_renderer, catalog.pet_skins(), &self.pets)
            }
        }
    }

    /// Parse the game files off the UI thread the first time the page opens.
    fn poll_catalog(&mut self, ctx: &egui::Context) {
        match &self.catalog {
            Catalog::NotLoaded => {
                let Some(dir) = get_asset_manager().assets_dir() else {
                    self.catalog = Catalog::Failed("Game assets are not available yet.".into());
                    return;
                };
                let (tx, rx) = mpsc::channel();
                let repaint = ctx.clone();
                let spawned = std::thread::Builder::new()
                    .name("skin-catalog".to_string())
                    .spawn(move || {
                        let _ = tx.send(SkinCatalog::load(&dir));
                        repaint.request_repaint();
                    });
                self.catalog = match spawned {
                    Ok(_) => Catalog::Loading(rx),
                    Err(error) => Catalog::Failed(error.to_string()),
                };
            }
            Catalog::Loading(rx) => {
                let result = match rx.try_recv() {
                    Ok(result) => result,
                    Err(TryRecvError::Empty) => return,
                    Err(TryRecvError::Disconnected) => Err("The loader stopped.".to_string()),
                };
                self.matrix_key = None;
                self.pets_key = None;
                self.catalog = match result {
                    Ok(catalog) => Catalog::Ready(catalog),
                    Err(error) => {
                        tracing::warn!("[SKINS] {error}");
                        Catalog::Failed(error)
                    }
                };
            }
            Catalog::Ready(_) | Catalog::Failed(_) => {}
        }
    }
}

/// Unlocked skins plus any skin a character is wearing.
fn owned_skins(account: &AccountData) -> HashSet<i32> {
    account
        .owned_wardrobe_ids
        .iter()
        .copied()
        .chain(account.characters.characters.iter().map(|c| c.skin))
        .collect()
}

/// Unlocked pet skins plus any skin a pet is wearing.
fn owned_pet_skins(account: &AccountData) -> HashSet<i32> {
    let characters = &account.characters;
    account
        .owned_wardrobe_ids
        .iter()
        .copied()
        .chain(characters.regular_pets.values().map(|pet| pet.skin))
        .chain(characters.seasonal_pets.values().map(|pet| pet.skin))
        .collect()
}

fn class_column(class: CharacterClass) -> Option<usize> {
    CLASSES.iter().position(|column| *column == class)
}

fn matches_search(skin: &PlayerSkin, query: &str) -> bool {
    query.is_empty()
        || skin.name.to_lowercase().contains(query)
        || skin.class.name().to_lowercase() == query
        || skin
            .collection
            .as_ref()
            .is_some_and(|name| name.to_lowercase().contains(query))
}

fn build_matrix(catalog: &SkinCatalog, owned: HashSet<i32>, show: Show, query: &str) -> Matrix {
    struct Collection {
        name: String,
        owned: usize,
        total: usize,
        cells: Cells,
        visible: Cells,
    }
    let mut collections: Vec<Collection> = Vec::new();
    let mut others: [Vec<usize>; CLASS_COUNT] = Default::default();
    let mut class_totals = [(0, 0); CLASS_COUNT];

    for (index, skin) in catalog.skins().iter().enumerate() {
        let is_owned = owned.contains(&skin.id);
        // Skins nobody can unlock only matter to the accounts that have them.
        if !skin.obtainable && !is_owned {
            continue;
        }
        let Some(column) = class_column(skin.class) else {
            continue;
        };
        class_totals[column].0 += usize::from(is_owned);
        class_totals[column].1 += 1;
        let visible = matches_search(skin, query) && show.allows(is_owned);

        if let Some(name) = &skin.collection {
            let position = collections
                .iter()
                .position(|c| c.name == *name)
                .unwrap_or_else(|| {
                    collections.push(Collection {
                        name: name.clone(),
                        owned: 0,
                        total: 0,
                        cells: Cells::default(),
                        visible: Cells::default(),
                    });
                    collections.len() - 1
                });
            let row = &mut collections[position];
            // A class with two skins of the same collection keeps the second
            // one in its own column below.
            if row.cells[column].is_none() {
                row.cells[column] = Some(index);
                row.owned += usize::from(is_owned);
                row.total += 1;
                if visible {
                    row.visible[column] = Some(index);
                }
                continue;
            }
        }
        if visible {
            others[column].push(index);
        }
    }

    // Widest collections first, so complete 19-class sets lead.
    collections.sort_by(|a, b| b.total.cmp(&a.total).then_with(|| a.name.cmp(&b.name)));
    let mut rows: Vec<Row> = collections
        .into_iter()
        .filter(|row| row.visible.iter().any(Option::is_some))
        .map(|row| Row::Collection {
            name: row.name,
            owned: row.owned,
            total: row.total,
            cells: row.visible,
        })
        .collect();

    let depth = others.iter().map(Vec::len).max().unwrap_or(0);
    if depth > 0 {
        rows.push(Row::OthersHeading);
        rows.extend((0..depth).map(|line| Row::Others {
            cells: std::array::from_fn(|column| others[column].get(line).copied()),
        }));
    }
    Matrix {
        rows,
        owned,
        class_totals,
    }
}

/// `pets` is sorted by family, so each family is one run.
fn build_pet_grid(
    pets: &[PetSkin],
    owned: HashSet<i32>,
    show: Show,
    query: &str,
    per_line: usize,
) -> PetGrid {
    let mut lines = Vec::new();
    let mut totals = (0, 0);
    let mut start = 0;
    for family in pets.chunk_by(|a, b| a.family == b.family) {
        let name = &family[0].family;
        let family_owned = family.iter().filter(|pet| owned.contains(&pet.id)).count();
        totals.0 += family_owned;
        totals.1 += family.len();
        let family_matches = name.to_lowercase().contains(query);
        let visible: Vec<usize> = family
            .iter()
            .enumerate()
            .filter(|(_, pet)| {
                show.allows(owned.contains(&pet.id))
                    && (family_matches || pet.name.to_lowercase().contains(query))
            })
            .map(|(index, _)| start + index)
            .collect();
        for (line, chunk) in visible.chunks(per_line).enumerate() {
            lines.push(PetLine {
                heading: (line == 0).then(|| (name.clone(), family_owned, family.len())),
                pets: chunk.to_vec(),
            });
        }
        start += family.len();
    }
    PetGrid {
        lines,
        owned,
        totals,
    }
}

fn render_pet_grid(
    ui: &mut egui::Ui,
    sprites: &mut SpriteRenderer,
    pets: &[PetSkin],
    grid: &PetGrid,
) {
    ui.spacing_mut().item_spacing = egui::Vec2::ZERO;
    let width = ui.available_width() - ui.spacing().scroll.allocated_width();
    ScrollArea::vertical()
        .id_salt("pet_skin_rows")
        .auto_shrink([false, false])
        .show_rows(ui, ROW_HEIGHT, grid.lines.len(), |ui, range| {
            for line in &grid.lines[range] {
                let (rect, _) =
                    ui.allocate_exact_size(egui::vec2(width, ROW_HEIGHT), Sense::hover());
                if let Some((family, owned, total)) = &line.heading {
                    ui.painter().hline(
                        rect.x_range(),
                        rect.top() + 0.5,
                        ui.visuals().widgets.noninteractive.bg_stroke,
                    );
                    render_label(ui, rect, family, Some((*owned, *total)));
                }
                for (column, pet) in line.pets.iter().map(|index| &pets[*index]).enumerate() {
                    let owned = grid.owned.contains(&pet.id);
                    let cell = cell_rect(rect, column, PET_CELL_WIDTH);
                    render_skin(ui, sprites, cell, pet.id, owned, |ui| {
                        ui.label(RichText::new(&pet.name).strong());
                        let details = [pet.rarity.as_str(), pet.family.as_str()].join(" ");
                        ui.label(RichText::new(details.trim()).weak());
                    });
                }
            }
        });
}

fn render_matrix(
    ui: &mut egui::Ui,
    sprites: &mut SpriteRenderer,
    skins: &[PlayerSkin],
    matrix: &Matrix,
) {
    ui.spacing_mut().item_spacing = egui::Vec2::ZERO;
    let scrollbar = ui.spacing().scroll.allocated_width();
    let cell_width = ((ui.available_width() - LABEL_WIDTH - scrollbar) / CLASS_COUNT as f32)
        .floor()
        .clamp(MIN_CELL_WIDTH, MAX_CELL_WIDTH);
    let width = LABEL_WIDTH + cell_width * CLASS_COUNT as f32;

    ScrollArea::horizontal()
        .id_salt("skins_columns")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.set_width(width + scrollbar);
            render_header(ui, sprites, matrix, cell_width, width);
            ScrollArea::vertical()
                .id_salt("skins_rows")
                .auto_shrink([false, false])
                .show_rows(ui, ROW_HEIGHT, matrix.rows.len(), |ui, range| {
                    for index in range {
                        render_row(ui, sprites, skins, matrix, index, cell_width, width);
                    }
                });
        });
}

fn cell_rect(row: egui::Rect, column: usize, cell_width: f32) -> egui::Rect {
    egui::Rect::from_min_size(
        egui::pos2(
            row.left() + LABEL_WIDTH + cell_width * column as f32,
            row.top(),
        ),
        egui::vec2(cell_width, row.height()),
    )
}

fn render_header(
    ui: &mut egui::Ui,
    sprites: &mut SpriteRenderer,
    matrix: &Matrix,
    cell_width: f32,
    width: f32,
) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, HEADER_HEIGHT), Sense::hover());
    for (column, class) in CLASSES.iter().enumerate() {
        let cell = cell_rect(rect, column, cell_width);
        let icon = egui::Rect::from_center_size(
            egui::pos2(cell.center().x, cell.top() + 18.0),
            egui::vec2(28.0, 28.0),
        );
        sprites.draw_outlined_sprite_in_rect(ui, *class as i32, icon);
        if cell_width >= NAMED_CELL_WIDTH {
            ui.painter().text(
                egui::pos2(cell.center().x, cell.bottom() - 21.0),
                Align2::CENTER_CENTER,
                class.name(),
                FontId::proportional(10.0),
                ui.visuals().strong_text_color(),
            );
        }
        let (owned, total) = matrix.class_totals[column];
        ui.painter().text(
            egui::pos2(cell.center().x, cell.bottom() - 9.0),
            Align2::CENTER_CENTER,
            format!("{owned}/{total}"),
            FontId::proportional(10.0),
            ui.visuals().weak_text_color(),
        );
        ui.interact(cell, ui.id().with(("skin_class", column)), Sense::hover())
            .hover_tip(format!("{}: {owned} of {total} skins", class.name()));
    }
    ui.painter().hline(
        rect.x_range(),
        rect.bottom() - 0.5,
        ui.visuals().widgets.noninteractive.bg_stroke,
    );
}

fn render_row(
    ui: &mut egui::Ui,
    sprites: &mut SpriteRenderer,
    skins: &[PlayerSkin],
    matrix: &Matrix,
    index: usize,
    cell_width: f32,
    width: f32,
) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, ROW_HEIGHT), Sense::hover());
    if index % 2 == 0 {
        ui.painter()
            .rect_filled(rect, 0.0, ui.visuals().faint_bg_color);
    }
    let cells = match &matrix.rows[index] {
        Row::Collection {
            name,
            owned,
            total,
            cells,
        } => {
            render_label(ui, rect, name, Some((*owned, *total)));
            cells
        }
        Row::OthersHeading => {
            render_label(ui, rect, "Other skins", None);
            return;
        }
        Row::Others { cells } => cells,
    };

    for (column, skin) in cells.iter().enumerate() {
        let Some(skin) = skin.map(|index| &skins[index]) else {
            continue;
        };
        let owned = matrix.owned.contains(&skin.id);
        let cell = cell_rect(rect, column, cell_width);
        render_skin(ui, sprites, cell, skin.id, owned, |ui| {
            ui.label(RichText::new(&skin.name).strong());
            let mut details = skin.class.name().to_string();
            if let Some(tier) = skin.tier {
                details.push_str(&format!(", tier {tier}"));
            }
            ui.label(RichText::new(details).weak());
            if let Some(collection) = &skin.collection {
                ui.label(RichText::new(format!("Collection: {collection}")).weak());
            }
            if let Some(note) = &skin.note {
                ui.set_max_width(260.0);
                ui.label(RichText::new(note).weak());
            }
        });
    }
}

/// Row name at the left edge, with its (owned, total) below.
fn render_label(ui: &egui::Ui, row: egui::Rect, name: &str, count: Option<(usize, usize)>) {
    let clip = egui::Rect::from_min_size(row.min, egui::vec2(LABEL_WIDTH, row.height()));
    let painter = ui.painter().with_clip_rect(clip.intersect(ui.clip_rect()));
    let text = |offset: f32, text: &str, size: f32, color: Color32| {
        painter.text(
            egui::pos2(row.left() + 8.0, row.center().y + offset),
            Align2::LEFT_CENTER,
            text,
            FontId::proportional(size),
            color,
        );
    };
    let Some((owned, total)) = count else {
        text(0.0, name, 14.0, ui.visuals().strong_text_color());
        return;
    };
    text(-7.0, name, 13.0, ui.visuals().strong_text_color());
    let color = if owned == total {
        PILL_GOLD
    } else {
        ui.visuals().weak_text_color()
    };
    text(9.0, &format!("{owned}/{total}"), 11.0, color);
}

/// One skin centred in `cell`, with `details` in its tooltip.
fn render_skin(
    ui: &mut egui::Ui,
    sprites: &mut SpriteRenderer,
    cell: egui::Rect,
    id: i32,
    owned: bool,
    details: impl FnOnce(&mut egui::Ui),
) {
    let rect = egui::Rect::from_center_size(cell.center(), egui::Vec2::splat(SPRITE_SIZE));
    if owned {
        sprites.draw_outlined_sprite_in_rect(ui, id, rect);
    } else {
        sprites.draw_outlined_sprite_in_rect_tinted(ui, id, rect, MISSING_TINT);
    }
    let response = ui.interact(rect, ui.id().with(("skin", id)), Sense::hover());
    // egui's own hover tooltips wait until the pointer rests. These follow it, so
    // the grid can be scanned.
    if response.hovered() {
        egui::Tooltip::for_widget(&response).show(|ui| {
            ui.horizontal(|ui| {
                let (rect, _) = ui.allocate_exact_size(egui::vec2(64.0, 64.0), Sense::hover());
                sprites.draw_outlined_sprite_in_rect(ui, id, rect);
                ui.vertical(|ui| {
                    details(ui);
                    if owned {
                        status_pill(ui, "OWNED", PILL_GOLD);
                    } else {
                        ui.label(RichText::new("Not owned").weak());
                    }
                });
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// Four "Exalted" skins, one lone Rogue skin, a placeholder nobody can
    /// unlock and a second Exalted Rogue.
    fn catalog() -> SkinCatalog {
        let skin = |id: i32, name: &str, class: i32, extra: &str| {
            format!(
                r#"<Object type="{id}" id="{name}"><PlayerClassType>{class}</PlayerClassType>{extra}</Object>"#
            )
        };
        let level = "<UnlockLevel>1</UnlockLevel>";
        let skins = [
            skin(1, "Exalted Rogue", 768, level),
            skin(2, "Exalted Archer", 775, level),
            skin(3, "Exalted Wizard", 782, level),
            skin(4, "Exalted Priest", 784, level),
            skin(5, "Bandit", 768, level),
            skin(6, "Placeholder", 768, ""),
            skin(7, "Rogue Exalted", 768, level),
        ]
        .concat();
        SkinCatalog::parse(
            &format!("<Objects>{skins}</Objects>"),
            "<a/>",
            "<a/>",
            "<a/>",
        )
        .unwrap()
    }

    fn matrix(owned: &[i32], show: Show, query: &str) -> Matrix {
        build_matrix(&catalog(), owned.iter().copied().collect(), show, query)
    }

    /// Skin ids in each row, in column order.
    fn ids(matrix: &Matrix) -> Vec<Vec<i32>> {
        let catalog = catalog();
        matrix
            .rows
            .iter()
            .map(|row| match row {
                Row::Collection { cells, .. } | Row::Others { cells } => cells
                    .iter()
                    .flatten()
                    .map(|index| catalog.skins()[*index].id)
                    .collect(),
                Row::OthersHeading => Vec::new(),
            })
            .collect()
    }

    #[test]
    fn collections_lead_and_other_skins_follow_by_class() {
        let matrix = matrix(&[2], Show::All, "");
        assert_eq!(ids(&matrix), [vec![1, 2, 3, 4], vec![], vec![5], vec![7]]);
        let Row::Collection {
            name, owned, total, ..
        } = &matrix.rows[0]
        else {
            panic!("collection row expected");
        };
        assert_eq!((name.as_str(), *owned, *total), ("Exalted", 1, 4));
        let totals = |class| matrix.class_totals[class_column(class).unwrap()];
        assert_eq!(totals(CharacterClass::Rogue), (0, 3));
        assert_eq!(totals(CharacterClass::Archer), (1, 1));
    }

    #[test]
    fn unobtainable_skins_only_show_when_owned() {
        assert!(!ids(&matrix(&[], Show::All, "")).concat().contains(&6));
        assert!(ids(&matrix(&[6], Show::All, "")).concat().contains(&6));
    }

    #[test]
    fn filters_hide_cells_but_keep_collection_totals() {
        let owned = matrix(&[2], Show::Owned, "");
        assert_eq!(ids(&owned), [vec![2]]);
        assert!(matches!(
            owned.rows[0],
            Row::Collection {
                owned: 1,
                total: 4,
                ..
            }
        ));
        let missing = matrix(&[1, 2, 3, 4], Show::Missing, "");
        assert_eq!(ids(&missing), [vec![], vec![5], vec![7]]);
    }

    #[test]
    fn search_matches_name_collection_and_whole_class() {
        assert_eq!(ids(&matrix(&[], Show::All, "band")), [vec![], vec![5]]);
        assert_eq!(ids(&matrix(&[], Show::All, "archer")), [vec![2]]);
        assert_eq!(
            ids(&matrix(&[], Show::All, "exalted")),
            [vec![1, 2, 3, 4], vec![], vec![7]]
        );
        assert!(matrix(&[], Show::All, "nothing").rows.is_empty());
    }

    #[test]
    fn worn_skins_count_as_owned() {
        let mut account = AccountData::default();
        account.owned_wardrobe_ids = Arc::new(vec![2]);
        let worn = serde_json::from_str(
            r#"{"char_id":1,"class_id":768,"level":20,"fame":0,"skin":5,"seasonal":false,"has_backpack":false,"equipment":[],"inventory":[],"backpack":[],"backpack_ext":[],"belt":[],"stats":{"max_hp":1,"max_mp":1,"attack":1,"defense":1,"speed":1,"dexterity":1,"vitality":1,"wisdom":1},"maxed_count":0}"#,
        )
        .expect("character fixture");
        account.characters_mut().characters.push(worn);
        assert_eq!(owned_skins(&account), HashSet::from([2, 5]));
    }

    fn pets() -> Vec<PetSkin> {
        [
            (1, "Black Cat", "Feline"),
            (2, "Grey Cat", "Feline"),
            (3, "Tan Cat", "Feline"),
            (4, "Reaper", "Spooky"),
        ]
        .map(|(id, name, family)| PetSkin {
            id,
            name: name.to_string(),
            family: family.to_string(),
            rarity: "Common".to_string(),
        })
        .to_vec()
    }

    #[test]
    fn pet_families_wrap_and_keep_one_heading() {
        let grid = build_pet_grid(&pets(), HashSet::from([2]), Show::All, "", 2);
        let line = |heading: Option<(&str, usize, usize)>, pets: &[usize]| PetLine {
            heading: heading.map(|(name, owned, total)| (name.to_string(), owned, total)),
            pets: pets.to_vec(),
        };
        assert_eq!(
            grid.lines,
            [
                line(Some(("Feline", 1, 3)), &[0, 1]),
                line(None, &[2]),
                line(Some(("Spooky", 0, 1)), &[3]),
            ]
        );
        assert_eq!(grid.totals, (1, 4));
    }

    #[test]
    fn pet_filters_match_name_or_family() {
        let shown = |show, query: &str| -> Vec<usize> {
            build_pet_grid(&pets(), HashSet::from([2]), show, query, 10)
                .lines
                .into_iter()
                .flat_map(|line| line.pets)
                .collect()
        };
        assert_eq!(shown(Show::Owned, ""), [1]);
        assert_eq!(shown(Show::Missing, "feline"), [0, 2]);
        assert_eq!(shown(Show::All, "reap"), [3]);
    }
}
