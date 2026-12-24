//! Trophy Hall "Skins", "Pet skins" and "Blueprints" pages. Owned entries are
//! drawn in colour, missing ones darkened.
//!
//! Player skins form a matrix with one column per class. Collections come
//! first, one per row; the remaining skins follow in alphabetical order below
//! their class. Pet skins are grouped by family, blueprints by dungeon.

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;

use eframe::egui::{self, Align2, Color32, FontId, RichText, ScrollArea, Sense};
use realmhound_core::api::CharacterClass;
use realmhound_core::assets::{get_asset_manager, PetSkin, PlayerSkin, SkinCatalog};
use realmhound_core::vault::AccountData;

use crate::panels::PanelContext;
use crate::rendering::SpriteRenderer;
use crate::ui_ext::{status_pill, HoverTooltipExt, PILL_GOLD, PILL_GREEN};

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
const GRID_CELL_WIDTH: f32 = 44.0;
const SPRITE_SIZE: f32 = 34.0;
/// Dark enough to read as missing, light enough to recognise the skin.
const MISSING_TINT: Color32 = Color32::from_rgb(65, 65, 65);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CollectionKind {
    Player,
    Pet,
    Blueprint,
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

/// One entry of a grouped grid.
#[derive(Debug, Clone, PartialEq, Eq)]
struct GridItem {
    id: i32,
    name: String,
    /// Heading the item is listed under: a pet family or a dungeon.
    group: String,
    /// Second tooltip line.
    details: String,
}

/// One line of a group.
#[derive(Debug, Clone, PartialEq, Eq)]
struct GridLine {
    /// Group name with its (owned, total), on the group's first line only.
    heading: Option<(String, usize, usize)>,
    /// Indices into the grid's items.
    items: Vec<usize>,
}

#[derive(Debug, Default)]
struct Grid {
    items: Vec<GridItem>,
    lines: Vec<GridLine>,
    owned: HashSet<i32>,
    /// Blueprints also unlocked in the seasonal forge.
    seasonal: HashSet<i32>,
    /// (owned, total), ignoring the filters.
    totals: (usize, usize),
}

/// What a [`Grid`] was built for: kind, account epoch, filters, seasonal only,
/// and items per line.
type GridKey = (CollectionKind, u64, Show, String, bool, usize);

enum Catalog {
    NotLoaded,
    Loading(Receiver<Result<SkinCatalog, String>>),
    Ready(Arc<SkinCatalog>),
    Failed(String),
}

pub(crate) struct SkinsPage {
    catalog: Catalog,
    show: Show,
    search: String,
    matrix: Matrix,
    /// Account epoch and filters `matrix` was built for.
    matrix_key: Option<(u64, Show, String)>,
    grid: Grid,
    grid_key: Option<GridKey>,
    /// Count only the seasonal forge on the Blueprints page.
    seasonal_only: bool,
}

impl SkinsPage {
    pub(crate) fn new() -> Self {
        Self {
            catalog: Catalog::NotLoaded,
            show: Show::All,
            search: String::new(),
            matrix: Matrix::default(),
            matrix_key: None,
            grid: Grid::default(),
            grid_key: None,
            seasonal_only: false,
        }
    }

    /// Filter controls, drawn inside Trophy Hall's header band.
    pub(crate) fn render_controls(
        &mut self,
        ui: &mut egui::Ui,
        shadcn: &crate::shadcn_ui::Shadcn,
        kind: CollectionKind,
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
        if kind == CollectionKind::Blueprint {
            shadcn
                .tgl(ui, &mut self.seasonal_only, "Seasonal forge")
                .hover_tip("Only count blueprints unlocked in the seasonal forge");
        }
        shadcn.band_divider(ui);
        ui.label("🔍");
        ui.add(
            egui::TextEdit::singleline(&mut self.search)
                .desired_width(160.0)
                .hint_text(match kind {
                    CollectionKind::Player => "Skin, collection or class",
                    CollectionKind::Pet => "Pet skin or family",
                    CollectionKind::Blueprint => "Item or dungeon",
                }),
        );
        shadcn.band_divider(ui);
        match kind {
            CollectionKind::Player => {
                let (owned, total) = self
                    .matrix
                    .class_totals
                    .iter()
                    .fold((0, 0), |sum, class| (sum.0 + class.0, sum.1 + class.1));
                if total > 0 {
                    counter(ui, format!("{owned} of {total} skins")).hover_tip(
                        "ST set skins are not counted: they are worn with their set instead \
                             of being unlocked.",
                    );
                }
            }
            CollectionKind::Pet | CollectionKind::Blueprint => {
                // The grid is shared, so it may still hold the other page.
                let current = self.grid_key.as_ref().is_some_and(|key| key.0 == kind);
                let (owned, total) = self.grid.totals;
                let noun = match kind {
                    CollectionKind::Pet => "pet skins",
                    _ => "blueprints",
                };
                if current && total > 0 {
                    counter(ui, format!("{owned} of {total} {noun}"));
                }
            }
        }
    }

    pub(crate) fn render(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &mut PanelContext,
        kind: CollectionKind,
    ) {
        realmhound_core::prof_function!();
        let account = ctx.account_data;
        let loaded = match kind {
            CollectionKind::Player | CollectionKind::Pet => !account.owned_wardrobe_ids.is_empty(),
            CollectionKind::Blueprint => !account.unlocked_blueprints_regular.is_empty(),
        };
        if !loaded {
            ui.label(
                RichText::new("Press Refresh in the top bar to load what you own.")
                    .color(Color32::from_rgb(230, 180, 80)),
            );
        }
        let empty = match kind {
            CollectionKind::Player => {
                let Some(catalog) = self.ready_catalog(ui, ctx.shadcn) else {
                    return;
                };
                let key = (ctx.account_epoch, self.show, self.query());
                if self.matrix_key.as_ref() != Some(&key) {
                    let owned = owned_skins(account);
                    self.matrix = build_matrix(&catalog, owned, self.show, &key.2);
                    self.matrix_key = Some(key);
                }
                if !self.matrix.rows.is_empty() {
                    render_matrix(ui, ctx.sprite_renderer, catalog.skins(), &self.matrix);
                }
                self.matrix.rows.is_empty()
            }
            CollectionKind::Pet | CollectionKind::Blueprint => {
                let catalog = match kind {
                    CollectionKind::Pet => match self.ready_catalog(ui, ctx.shadcn) {
                        Some(catalog) => Some(catalog),
                        None => return,
                    },
                    _ => None,
                };
                let width =
                    ui.available_width() - LABEL_WIDTH - ui.spacing().scroll.allocated_width();
                let per_line = ((width / GRID_CELL_WIDTH) as usize).max(1);
                let key = (
                    kind,
                    ctx.account_epoch,
                    self.show,
                    self.query(),
                    self.seasonal_only,
                    per_line,
                );
                if self.grid_key.as_ref() != Some(&key) {
                    let (items, owned, seasonal) = match &catalog {
                        Some(catalog) => (
                            pet_items(catalog.pet_skins()),
                            owned_pet_skins(account),
                            HashSet::new(),
                        ),
                        None => {
                            let (regular, seasonal) = owned_blueprints(account);
                            let items = blueprint_items(&regular);
                            let owned = if self.seasonal_only {
                                seasonal.clone()
                            } else {
                                regular
                            };
                            (items, owned, seasonal)
                        }
                    };
                    self.grid = build_grid(items, owned, self.show, &key.3, per_line);
                    self.grid.seasonal = seasonal;
                    self.grid_key = Some(key);
                }
                if !self.grid.lines.is_empty() {
                    render_grid(ui, ctx.sprite_renderer, &self.grid);
                }
                self.grid.lines.is_empty()
            }
        };
        if empty {
            ui.centered_and_justified(|ui| ui.label("Nothing matches the current filters."));
        }
    }

    fn query(&self) -> String {
        self.search.trim().to_lowercase()
    }

    /// The skin catalog, or its loading or error state drawn in its place.
    fn ready_catalog(
        &mut self,
        ui: &mut egui::Ui,
        shadcn: &crate::shadcn_ui::Shadcn,
    ) -> Option<Arc<SkinCatalog>> {
        self.poll_catalog(ui.ctx());
        match &self.catalog {
            Catalog::Ready(catalog) => return Some(catalog.clone()),
            Catalog::Failed(error) => {
                let message = format!("Skins could not be loaded.\n{error}");
                let mut retry = false;
                ui.vertical_centered(|ui| {
                    ui.add_space(40.0);
                    ui.label(message);
                    ui.add_space(8.0);
                    retry = shadcn.btn(ui, "Retry").clicked();
                });
                if retry {
                    self.catalog = Catalog::NotLoaded;
                }
            }
            Catalog::NotLoaded | Catalog::Loading(_) => {
                ui.centered_and_justified(|ui| ui.spinner());
            }
        }
        None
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
                self.grid_key = None;
                self.catalog = match result {
                    Ok(catalog) => Catalog::Ready(Arc::new(catalog)),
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

/// Owned/total summary, kept on one line when the header band wraps.
fn counter(ui: &mut egui::Ui, text: String) -> egui::Response {
    ui.add(egui::Label::new(RichText::new(text).strong()).extend())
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

/// Items unlocked in the regular forge and in the seasonal one. A seasonal
/// unlock always includes the regular forge.
fn owned_blueprints(account: &AccountData) -> (HashSet<i32>, HashSet<i32>) {
    let seasonal: HashSet<i32> = account
        .unlocked_blueprints_seasonal
        .iter()
        .copied()
        .collect();
    let regular = account.unlocked_blueprints_regular.iter().copied();
    (regular.chain(seasonal.iter().copied()).collect(), seasonal)
}

fn pet_items(pets: &[PetSkin]) -> Vec<GridItem> {
    pets.iter()
        .map(|pet| GridItem {
            id: pet.id,
            name: pet.name.clone(),
            group: pet.family.clone(),
            details: [pet.rarity.as_str(), pet.family.as_str()]
                .join(" ")
                .trim()
                .to_string(),
        })
        .collect()
}

/// Every item with a blueprint, plus unlocked ones whose blueprint is gone.
fn blueprint_items(unlocked: &HashSet<i32>) -> Vec<GridItem> {
    const OTHER: &str = "Other";
    let manager = get_asset_manager();
    let mut dungeons: HashMap<i32, Option<String>> = manager
        .forge_blueprint_items()
        .into_iter()
        .map(|item| (item.id, item.dungeon))
        .collect();
    for id in unlocked {
        dungeons.entry(*id).or_default();
    }
    let mut items: Vec<GridItem> = dungeons
        .into_iter()
        .map(|(id, dungeon)| {
            let group = dungeon.unwrap_or_else(|| OTHER.to_string());
            GridItem {
                id,
                name: manager
                    .object_name(id)
                    .unwrap_or_else(|| format!("Item 0x{id:04X}")),
                details: group.clone(),
                group,
            }
        })
        .collect();
    items.sort_by_cached_key(|item| {
        (
            item.group == OTHER,
            item.group.clone(),
            item.name.to_lowercase(),
            item.id,
        )
    });
    items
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

/// `items` is sorted by group, so each group is one run.
fn build_grid(
    items: Vec<GridItem>,
    owned: HashSet<i32>,
    show: Show,
    query: &str,
    per_line: usize,
) -> Grid {
    let mut lines = Vec::new();
    let mut totals = (0, 0);
    let mut start = 0;
    for group in items.chunk_by(|a, b| a.group == b.group) {
        let name = &group[0].group;
        let group_owned = group.iter().filter(|item| owned.contains(&item.id)).count();
        totals.0 += group_owned;
        totals.1 += group.len();
        let group_matches = name.to_lowercase().contains(query);
        let visible: Vec<usize> = group
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                show.allows(owned.contains(&item.id))
                    && (group_matches || item.name.to_lowercase().contains(query))
            })
            .map(|(index, _)| start + index)
            .collect();
        for (line, chunk) in visible.chunks(per_line).enumerate() {
            lines.push(GridLine {
                heading: (line == 0).then(|| (name.clone(), group_owned, group.len())),
                items: chunk.to_vec(),
            });
        }
        start += group.len();
    }
    Grid {
        items,
        lines,
        owned,
        seasonal: HashSet::new(),
        totals,
    }
}

fn render_grid(ui: &mut egui::Ui, sprites: &mut SpriteRenderer, grid: &Grid) {
    ui.spacing_mut().item_spacing = egui::Vec2::ZERO;
    let width = ui.available_width() - ui.spacing().scroll.allocated_width();
    ScrollArea::vertical()
        .id_salt("collection_grid")
        .auto_shrink([false, false])
        .show_rows(ui, ROW_HEIGHT, grid.lines.len(), |ui, range| {
            for line in &grid.lines[range] {
                let (rect, _) =
                    ui.allocate_exact_size(egui::vec2(width, ROW_HEIGHT), Sense::hover());
                if let Some((group, owned, total)) = &line.heading {
                    ui.painter().hline(
                        rect.x_range(),
                        rect.top() + 0.5,
                        ui.visuals().widgets.noninteractive.bg_stroke,
                    );
                    render_label(ui, rect, group, Some((*owned, *total)));
                }
                for (column, index) in line.items.iter().enumerate() {
                    let item = &grid.items[*index];
                    let owned = grid.owned.contains(&item.id);
                    let cell = cell_rect(rect, column, GRID_CELL_WIDTH);
                    render_entry(ui, sprites, cell, item.id, owned, |ui| {
                        ui.label(RichText::new(&item.name).strong());
                        ui.label(RichText::new(&item.details).weak());
                        if grid.seasonal.contains(&item.id) {
                            status_pill(ui, "SEASONAL", PILL_GREEN);
                        }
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
        render_entry(ui, sprites, cell, skin.id, owned, |ui| {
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

/// One sprite centred in `cell`, with `details` in its tooltip.
fn render_entry(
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
    let response = ui.interact(rect, ui.id().with(("entry", id)), Sense::hover());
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

    fn items() -> Vec<GridItem> {
        [
            (1, "Black Cat", "Feline"),
            (2, "Grey Cat", "Feline"),
            (3, "Tan Cat", "Feline"),
            (4, "Reaper", "Spooky"),
        ]
        .map(|(id, name, group)| GridItem {
            id,
            name: name.to_string(),
            group: group.to_string(),
            details: String::new(),
        })
        .to_vec()
    }

    #[test]
    fn groups_wrap_and_keep_one_heading() {
        let grid = build_grid(items(), HashSet::from([2]), Show::All, "", 2);
        let line = |heading: Option<(&str, usize, usize)>, items: &[usize]| GridLine {
            heading: heading.map(|(name, owned, total)| (name.to_string(), owned, total)),
            items: items.to_vec(),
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
    fn grid_filters_match_name_or_group() {
        let shown = |show, query: &str| -> Vec<usize> {
            build_grid(items(), HashSet::from([2]), show, query, 10)
                .lines
                .into_iter()
                .flat_map(|line| line.items)
                .collect()
        };
        assert_eq!(shown(Show::Owned, ""), [1]);
        assert_eq!(shown(Show::Missing, "feline"), [0, 2]);
        assert_eq!(shown(Show::All, "reap"), [3]);
    }

    #[test]
    fn a_seasonal_blueprint_also_counts_as_regular() {
        let mut account = AccountData::default();
        account.unlocked_blueprints_regular = Arc::new(vec![1, 2]);
        account.unlocked_blueprints_seasonal = Arc::new(vec![2, 3]);
        assert_eq!(
            owned_blueprints(&account),
            (HashSet::from([1, 2, 3]), HashSet::from([2, 3]))
        );
    }
}
