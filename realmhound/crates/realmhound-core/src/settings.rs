//! User settings persistence.
//!
//! This module handles loading and saving user preferences to disk.
//! Settings are stored as JSON at `settings.json` under the storage root --
//! `%LOCALAPPDATA%\RealmHound` on Windows, `~/Library/Application
//! Support/RealmHound` on macOS, `~/.local/share/RealmHound` on Linux.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Current settings file version for migration support.
pub const SETTINGS_VERSION: u32 = 9;

/// Rename an unparseable data file to a timestamped `.corrupt-<ts>.bak` sibling
/// so a single bad field can't silently wipe the user's data on the next save.
/// Best-effort: failures are logged and otherwise ignored.
pub(crate) fn back_up_corrupt_file(path: &std::path::Path) {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let ext = match path.extension().and_then(|e| e.to_str()) {
        Some(e) => format!("{e}.corrupt-{ts}.bak"),
        None => format!("corrupt-{ts}.bak"),
    };
    let backup = path.with_extension(ext);
    match std::fs::rename(path, &backup) {
        Ok(()) => tracing::warn!(
            "[SETTINGS] Backed up corrupt file to {}",
            crate::logging::redact_path(&backup)
        ),
        Err(e) => tracing::error!(
            "[SETTINGS] Failed to back up corrupt file {}: {}",
            crate::logging::redact_path(path),
            e
        ),
    }
}

/// A non-destructive settings-load failure from [`Settings::load_explicit`].
///
/// Neither variant relocates or replaces the source document.
#[derive(Debug)]
pub enum SettingsLoadError {
    /// The settings file could not be read.
    Read(std::io::Error),
    /// The settings file is present but not valid settings JSON.
    Parse(serde_json::Error),
    /// The settings file was written by a newer version of RealmHound.
    UnsupportedVersion { found: u32, max_supported: u32 },
}

impl std::fmt::Display for SettingsLoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SettingsLoadError::Read(source) => write!(f, "could not read settings: {source}"),
            SettingsLoadError::Parse(source) => write!(f, "settings are not valid: {source}"),
            SettingsLoadError::UnsupportedVersion {
                found,
                max_supported,
            } => write!(
                f,
                "settings version {found} is newer than supported ({max_supported})"
            ),
        }
    }
}

impl std::error::Error for SettingsLoadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            SettingsLoadError::Read(source) => Some(source),
            SettingsLoadError::Parse(source) => Some(source),
            SettingsLoadError::UnsupportedVersion { .. } => None,
        }
    }
}

/// User settings that persist between sessions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    /// Settings file version for future migrations.
    #[serde(default = "default_version")]
    pub version: u32,

    /// Compatibility epoch stamped once migrations and backfills complete.
    #[serde(default)]
    pub compat_epoch: u32,

    /// Window position and size settings.
    #[serde(default)]
    pub window: WindowSettings,

    /// Loot panel filter settings (display filters).
    #[serde(default)]
    pub loot: LootSettings,

    /// Loot tracking/capture settings (what gets stored in DB).
    #[serde(default)]
    pub loot_tracking: LootTrackingSettings,

    /// Chat panel filter settings.
    #[serde(default)]
    pub chat: ChatSettings,

    /// Stamp of the resources.assets file at last extraction.
    /// Used to detect game updates and trigger automatic re-extraction.
    /// Format: file modified time as seconds since Unix epoch.
    #[serde(default)]
    pub assets_stamp: Option<u64>,

    /// Main account settings for multi-client isolation.
    #[serde(default)]
    pub account: AccountSettings,

    /// Treasury tab settings (section display order).
    #[serde(default, rename = "totals")]
    pub treasury: TreasurySettings,

    /// Characters tab toolbar settings (sort, stat display, section toggles).
    #[serde(default)]
    pub characters: CharactersSettings,

    /// Missions tab settings (hidden missions, drag order, collapsed sections).
    #[serde(default)]
    pub missions: MissionsSettings,

    /// Quests tab settings (collapsed sections, disabled sections).
    #[serde(default)]
    pub quests: QuestsSettings,

    /// Sound notification settings.
    #[serde(default)]
    pub sound: SoundSettings,

    /// Live Feed panel settings.
    #[serde(default)]
    pub live_feed: LiveFeedSettings,

    /// Appearance/theme settings for the shadcn-styled UI.
    #[serde(default)]
    pub appearance: AppearanceSettings,

    #[serde(default)]
    pub party: PartySettings,

    /// Combat History tracking/filter settings (which boss groups to record).
    #[serde(default)]
    pub combat_history: CombatHistorySettings,

    /// Shared season / battlepass schedule. Entered once by
    /// the user; drives both the Widget Bar timers and the pinned warnings.
    #[serde(default)]
    pub season: SeasonConfig,

    /// Widget Bar (the account-info bar below the tabs) configuration.
    #[serde(default)]
    pub widget_bar: WidgetBarSettings,

    /// Taskbar (mission/quest progress pills shown below the Widget Bar on every
    /// tab) configuration. Promoted from `live_feed.taskbar` in settings v6.
    #[serde(default)]
    pub taskbar: TaskbarSettings,

    /// Trophy Hall panel settings (tracked-loot data source).
    #[serde(default)]
    pub trophy_hall: TrophyHallSettings,

    /// Floating in-game overlay windows (Live Combat + Live Loot).
    #[serde(default)]
    pub overlays: OverlaySettings,
}

/// Per-window placement and chrome state for one floating overlay.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OverlayWindowSettings {
    /// Whether the overlay window is shown.
    #[serde(default)]
    pub visible: bool,

    /// Locked overlays ignore the mouse entirely: clicks pass through to the
    /// game and the window can no longer be dragged or resized.
    #[serde(default)]
    pub locked: bool,

    /// Collapsed to just its title bar.
    #[serde(default)]
    pub minimized: bool,

    /// Last outer position in logical screen pixels (`None` = let the OS place it).
    #[serde(default)]
    pub x: Option<f32>,

    /// See [`Self::x`].
    #[serde(default)]
    pub y: Option<f32>,

    /// Last inner width in logical pixels.
    pub width: f32,

    /// Last inner height in logical pixels.
    pub height: f32,
}

impl OverlayWindowSettings {
    /// Placement defaults for an overlay of the given size at the given corner
    /// offset. Used by the per-overlay `Default` impls.
    fn at(width: f32, height: f32) -> Self {
        Self {
            visible: false,
            locked: false,
            minimized: false,
            x: None,
            y: None,
            width,
            height,
        }
    }
}

/// Floating always-on-top overlay windows drawn over the game client.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OverlaySettings {
    /// Live Combat overlay window.
    #[serde(default = "default_live_combat_overlay", alias = "dps")]
    pub live_combat: OverlayWindowSettings,

    /// Live Loot overlay window.
    #[serde(default = "default_live_loot_overlay", alias = "loot")]
    pub live_loot: OverlayWindowSettings,

    /// Shared window opacity for every overlay, `0.2`-`1.0`.
    #[serde(default = "default_overlay_opacity")]
    pub opacity: f32,

    /// Pin the local player's Live Combat row above the scrolling list.
    #[serde(default = "default_true", alias = "dps_follow_me")]
    pub live_combat_follow_me: bool,

    /// Draw each Live Combat combatant as their class's default sprite, ignoring
    /// skins and dyes, so the class is unambiguous.
    #[serde(default)]
    pub live_combat_class_icons: bool,

    /// Paint each Live Combat row's damage bar, scaled against the top dealer.
    #[serde(default = "default_true")]
    pub live_combat_share_bars: bool,

    /// Maximum number of Live Combat rows rendered (0 = unlimited).
    ///
    /// Stored as the raw slider value so the settings UI can bind it directly.
    /// Round-tripping through an integer would feed the slider a value it did
    /// not produce, which makes it report a change every frame and walk the
    /// setting to the end of its range.
    #[serde(default = "default_live_combat_rows", alias = "dps_rows")]
    pub live_combat_rows: f32,
}

/// Highest non-zero value of the Live Combat "teammates shown" slider.
pub const MAX_LIVE_COMBAT_ROWS: f32 = 25.0;

fn default_live_combat_overlay() -> OverlayWindowSettings {
    OverlayWindowSettings::at(320.0, 240.0)
}

fn default_live_loot_overlay() -> OverlayWindowSettings {
    OverlayWindowSettings::at(320.0, 180.0)
}

fn default_overlay_opacity() -> f32 {
    0.9
}

fn default_live_combat_rows() -> f32 {
    8.0
}

impl Default for OverlaySettings {
    fn default() -> Self {
        Self {
            live_combat: default_live_combat_overlay(),
            live_loot: default_live_loot_overlay(),
            opacity: default_overlay_opacity(),
            live_combat_follow_me: true,
            live_combat_class_icons: false,
            live_combat_share_bars: true,
            live_combat_rows: default_live_combat_rows(),
        }
    }
}

impl OverlaySettings {
    /// Clamp opacity into the range the overlay windows can actually render at.
    /// A fully transparent overlay would be invisible but still swallow clicks.
    pub fn clamped_opacity(&self) -> f32 {
        self.opacity.clamp(0.2, 1.0)
    }

    /// Maximum Live Combat rows to render (0 = every participant).
    pub fn max_rows(&self) -> usize {
        self.live_combat_rows
            .round()
            .clamp(0.0, MAX_LIVE_COMBAT_ROWS) as usize
    }

    /// Whether any overlay window is currently shown.
    pub fn any_visible(&self) -> bool {
        self.live_combat.visible || self.live_loot.visible
    }

    /// Copy the user-editable preferences from `other`, leaving window geometry
    /// alone.
    ///
    /// The overlay windows own their position and size and update them as the
    /// user drags, so the settings UI must not write back a stale copy it read
    /// several frames ago.
    pub fn apply_preferences(&mut self, other: &Self) {
        self.live_combat.visible = other.live_combat.visible;
        self.live_combat.locked = other.live_combat.locked;
        self.live_loot.visible = other.live_loot.visible;
        self.live_loot.locked = other.live_loot.locked;
        self.opacity = other.opacity;
        self.live_combat_follow_me = other.live_combat_follow_me;
        self.live_combat_class_icons = other.live_combat_class_icons;
        self.live_combat_share_bars = other.live_combat_share_bars;
        self.live_combat_rows = other.live_combat_rows;
    }
}

/// How tab and sub-tab headers display their icon and text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TabLabelMode {
    /// Show both the icon and the text label (default).
    IconsAndText,
    /// Show only the icon; the name moves to the hover tooltip.
    IconsOnly,
    /// Show only the text label; no icon.
    TextOnly,
}

impl Default for TabLabelMode {
    fn default() -> Self {
        Self::IconsAndText
    }
}

/// Appearance settings: which theme preset (or custom primary color + mode) the
/// interface uses.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppearanceSettings {
    /// Theme selector key: a preset key (e.g. `default-dark`, `nord`,
    /// `catppuccin-mocha`) or `custom` to use the fields below.
    #[serde(default = "default_preset")]
    pub preset: String,

    /// Custom brand color as `#rrggbb` (drives toggles, focus rings, active tab).
    #[serde(default = "default_custom_primary")]
    pub custom_primary: String,

    /// Custom surface mode: `dark` or `light`.
    #[serde(default = "default_mode")]
    pub mode: String,

    /// Use compact (smaller) controls in panel toolbars and filter bars.
    #[serde(default = "default_compact_ui")]
    pub compact_ui: bool,

    /// How tab and sub-tab headers display their icon and text.
    #[serde(default)]
    pub tab_labels: TabLabelMode,

    /// Show hover tooltips on tab and sub-tab headers.
    #[serde(default = "default_true")]
    pub tab_tooltips: bool,

    /// Ask for confirmation before closing the application window.
    #[serde(default = "default_true")]
    pub confirm_on_close: bool,
}

impl Default for AppearanceSettings {
    fn default() -> Self {
        Self {
            preset: default_preset(),
            custom_primary: default_custom_primary(),
            mode: default_mode(),
            compact_ui: default_compact_ui(),
            tab_labels: TabLabelMode::default(),
            tab_tooltips: true,
            confirm_on_close: true,
        }
    }
}

fn default_preset() -> String {
    "default-dark".to_string()
}

fn default_compact_ui() -> bool {
    true
}

fn default_custom_primary() -> String {
    "#7c83ff".to_string()
}

fn default_mode() -> String {
    "dark".to_string()
}

/// Live Feed panel settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveFeedSettings {
    /// Disable the Dimitus dungeon clipboard callout. When `false` (default),
    /// entering a Dimitus dungeon produces a clipboard callout with a trailing
    /// `dimitus` tag (e.g. `ddocks dimitus j`). When `true`, Dimitus dungeons
    /// produce no clipboard callout.
    #[serde(default)]
    pub disable_dimitus_callout: bool,

    /// Prefix clipboard callouts with `/p` so they post to the party.
    /// Toggled from the Live Feed tab header. Defaults to `true`.
    #[serde(default = "default_true")]
    pub call_for_party: bool,

    /// Prefix clipboard callouts with the short server name (e.g. `USMW2`).
    /// Toggled from the Live Feed tab header. Defaults to `false`.
    #[serde(default)]
    pub include_server_name: bool,

    /// Include the realm name (e.g. `Medusa`) in clipboard callouts.
    /// Toggled from the Live Feed tab header. Defaults to `false`.
    #[serde(default)]
    pub include_realm_name: bool,

    /// How event/boss calls are rendered in the clipboard. The
    /// Live Feed itself always shows full names; this only affects the copied
    /// text. Defaults to [`EventCallMode::ShortName`].
    #[serde(default)]
    pub event_call_mode: EventCallMode,

    /// Where the join marker `j` is placed in a clipboard callout. `j` is always
    /// positioned immediately after the `/p` prefix when at the beginning.
    /// Defaults to [`JoinPosition::End`].
    #[serde(default)]
    pub join_position: JoinPosition,

    /// Whether dungeon clipboard callouts use the curated short nickname or the
    /// full dungeon name. Defaults to [`DungeonNameStyle::Short`].
    #[serde(default)]
    pub dungeon_name_style: DungeonNameStyle,

    /// Whether reward bonuses in clipboard callouts use the `lb`/`db`
    /// abbreviations or the words `loot`/`dust`. Defaults to
    /// [`RewardLabelStyle::Abbreviated`].
    #[serde(default)]
    pub reward_label_style: RewardLabelStyle,

    /// Whether to include the `%` sign in clipboard callout reward/modifier
    /// values. When `true` (default), callouts read e.g.
    /// `15% lb`; when `false`, they read `15 lb`.
    ///
    /// Deprecated: superseded by [`callout_percent`]. Kept for backward
    /// compatibility and migration of pre-v2 settings files.
    #[serde(default = "default_true")]
    pub include_percent_sign: bool,

    /// Where the join marker `j` is placed in **dungeon** clipboard callouts.
    /// Defaults to [`JoinPosition::End`].
    #[serde(default)]
    pub dungeon_join_position: JoinPosition,

    /// Where the join marker `j` is placed in **event** clipboard callouts.
    /// Defaults to [`JoinPosition::None`].
    #[serde(default = "default_event_join")]
    pub event_join_position: JoinPosition,

    /// How the loot-boost tag is rendered in callouts (`lb`, `loot`, or hidden).
    /// Defaults to [`LootLabel::Lb`].
    #[serde(default)]
    pub loot_label: LootLabel,

    /// How the dust-boost tag is rendered in callouts (`db`, `dust`, or hidden).
    /// Defaults to [`DustLabel::Db`].
    #[serde(default)]
    pub dust_label: DustLabel,

    /// How the XP-boost tag is rendered in callouts (`xp` or hidden).
    /// Defaults to [`XpLabel::None`].
    #[serde(default)]
    pub xp_label: XpLabel,

    /// Minimum loot bonus (percent) for a callout to include the loot tag.
    /// Defaults to 5.
    #[serde(default = "default_loot_threshold")]
    pub loot_threshold: i32,

    /// Minimum dust bonus (percent) for a callout to include the dust tag.
    /// Defaults to 10.
    #[serde(default = "default_dust_threshold")]
    pub dust_threshold: i32,

    /// Minimum XP bonus (percent) for a callout to include the XP tag.
    /// Defaults to 10.
    #[serde(default = "default_xp_threshold")]
    pub xp_threshold: i32,

    /// Whether callouts name the mods the game applies to an instance by itself
    /// during a special event (see
    /// [`is_event_preset_modifier`](crate::dungeon_modifiers::is_event_preset_modifier)),
    /// e.g. `turrets off` on every Kogbold Steamworks run. Defaults to `true`;
    /// turning it off drops those tags, since the group did not roll them (the
    /// numeric loot/dust/xp bonuses they grant are still called).
    #[serde(default = "default_true")]
    pub call_event_mods: bool,

    /// Whether to also recognize event mods from the dungeons the user enters:
    /// a mod carried by the last [`Self::learn_event_mods_runs`] spawns of one
    /// dungeon, in at least one of which it was the only mod, is treated as an
    /// event mod for the rest of the session. This is how an event that shipped
    /// no table update is picked up. Defaults to `true`.
    #[serde(default = "default_true")]
    pub learn_event_mods: bool,

    /// How many consecutive spawns of one dungeon must carry a mod before
    /// [`Self::learn_event_mods`] treats it as an event mod. Three tells an
    /// event mod from a coincidence while still adapting within a session;
    /// higher is stricter. Clamped to 2..=10. Defaults to 3.
    #[serde(default = "default_learn_event_mods_runs")]
    pub learn_event_mods_runs: u32,

    /// How the realm a dungeon was entered from is named in its callout.
    /// Defaults to [`RealmStatusMode::None`].
    #[serde(default)]
    pub realm_status: RealmStatusMode,

    /// Minimum realm score (percent) for [`RealmStatusMode::Score`] to append
    /// `in <n>% realm`. Defaults to 33.
    #[serde(default = "default_realm_status_threshold")]
    pub realm_status_threshold: i32,

    /// What marks a dungeon call as opened in the Nexus (a key popped in the
    /// Nexus, Vault, Guild Hall or Bazaar, or an instance joined into that runs on
    /// the Nexus server). Defaults to [`NexusMarker::None`].
    ///
    /// Independent of [`Self::realm_status`], which covers portals used in a
    /// realm; realm entries reached from a hub keep their own map names and are
    /// never Nexus entries.
    ///
    /// Older files store this as the boolean `opened_in_nexus`, which the load
    /// migration reads as `true` = [`NexusMarker::InNexus`].
    #[serde(default)]
    pub nexus_marker: NexusMarker,

    /// Deprecated: superseded by [`Self::nexus_marker`], whose dropdown replaced
    /// this boolean (on meant `in nex`). Read so an existing file keeps its
    /// choice; never written again.
    #[serde(default, skip_serializing)]
    pub opened_in_nexus: bool,

    /// Whether loot/dust/xp callout values include the `%` sign. Defaults to
    /// `false` (e.g. `15 lb`).
    #[serde(default)]
    pub callout_percent: bool,

    /// Whether entering a joinable dungeon copies its callout to the clipboard
    /// by itself, without the user clicking the feed entry. The clipboard is
    /// cleared again when the dungeon can no longer be joined, when the player
    /// moves on, or when the realm closes. Defaults to `false`.
    #[serde(default)]
    pub auto_clipboard_dungeon_calls: bool,

    /// Whether event clipboard callouts use the curated short nickname or the
    /// full event name. Defaults to [`DungeonNameStyle::Short`].
    #[serde(default)]
    pub event_name_style: DungeonNameStyle,

    /// Whether event callouts append the upcoming-dungeon hint. Defaults to
    /// `true`.
    #[serde(default = "default_true")]
    pub event_add_upcoming: bool,

    /// Editable reward-modifier callout tags. Each entry pairs a canonical
    /// modifier id with the short call to emit; disabled or blank-call entries
    /// are never added to callouts. Seeded with [`default_reward_mods`].
    #[serde(default = "default_reward_mods")]
    pub reward_mods: Vec<RewardModEntry>,

    /// User overrides for dungeon short names, keyed by the dungeon's full
    /// display name. An empty value falls back to the built-in nickname.
    #[serde(default)]
    pub dungeon_name_overrides: std::collections::BTreeMap<String, String>,

    /// User overrides for event short names, keyed by the event's full display
    /// name. An empty value falls back to the built-in nickname.
    #[serde(default)]
    pub event_name_overrides: std::collections::BTreeMap<String, String>,

    /// Callout prefix for Alien Invasion Adept waves. The wave number is
    /// appended (e.g. `adept wave 4`).
    #[serde(default = "default_alien_adept_prefix")]
    pub alien_adept_prefix: String,

    /// Callout prefix for Alien Invasion Veteran waves. The wave number is
    /// appended (e.g. `veteran wave 4`).
    #[serde(default = "default_alien_veteran_prefix")]
    pub alien_veteran_prefix: String,

    /// Append the upcoming boss hint to the wave-4 alien callout ("UFO soon"
    /// for Adept, "calbrik soon" for Veteran). Defaults to `true`.
    #[serde(default = "default_true")]
    pub alien_wave4_boss: bool,

    /// Live Feed loot filters. Independent from the Loot History filters; hides
    /// matching bags from the Live Feed display while loot tracking continues.
    #[serde(default)]
    pub filters: LiveFeedFilterSettings,

    /// How the forge-dust readout lays out the seasonal and regular accounts.
    #[serde(default)]
    pub dust_display_mode: DustDisplayMode,

    /// How the forge-materials readout lays out the seasonal and regular
    /// accounts.
    #[serde(default)]
    pub materials_display_mode: MaterialsDisplayMode,

    /// Show incoming direct messages (whispers) as entries in the Live Feed.
    /// Defaults to `true`.
    #[serde(default = "default_true")]
    pub show_dm_in_live_feed: bool,

    /// Show public dungeon key-pop notifications ("Opened by <player>") as
    /// entries in the Live Feed. Defaults to `true`.
    #[serde(default = "default_true")]
    pub show_key_pops: bool,

    /// Which dungeon difficulty tiers produce a Live Feed key-pop entry. This is
    /// independent of the sound-side [`SoundSettings::keypop_tiers`] filter so
    /// muting a tier's sound never hides its Live Feed entry (and vice versa).
    #[serde(default)]
    pub key_pop_tiers: KeyPopTierFilter,

    /// Show special "area unlock" pops (Wine Cellar Incantation, Lost Halls
    /// Runes, Vial of Pure Darkness) as Live Feed entries. Defaults to `true`.
    #[serde(default = "default_true")]
    pub show_area_unlocks: bool,

    /// Custom "thank you" message copied when the user clicks a key-pop entry.
    /// `[Name]` is replaced with the opener's IGN. Defaults to
    /// [`crate::thanks::DEFAULT_KEY_POP`].
    #[serde(default = "default_key_pop_thanks")]
    pub key_pop_thanks: String,

    /// Custom "thank you" message for Wine Cellar Incantation unlocks.
    /// `[Name]` is replaced with the popper's IGN. Defaults to
    /// [`crate::thanks::DEFAULT_INC`].
    #[serde(default = "default_area_unlock_inc_thanks")]
    pub area_unlock_inc_thanks: String,

    /// Custom "thank you" message for Vial of Pure Darkness unlocks.
    /// `[Name]` is replaced with the popper's IGN. Defaults to
    /// [`crate::thanks::DEFAULT_VIAL`].
    #[serde(default = "default_area_unlock_vial_thanks")]
    pub area_unlock_vial_thanks: String,

    /// Custom "thank you" message for Lost Halls rune unlocks. `[Names]` is
    /// replaced with the popper list and `[Rune]` with the rune type. Defaults
    /// to [`crate::thanks::DEFAULT_RUNES`].
    #[serde(default = "default_area_unlock_runes_thanks")]
    pub area_unlock_runes_thanks: String,

    /// Copy the area-unlock "thank you" message to the clipboard automatically
    /// when someone unlocks an area for the local player. Off by default; there
    /// is deliberately no equivalent for key pops.
    #[serde(default)]
    pub auto_clipboard_area_unlock_thanks: bool,

    /// Show dungeon-entry callouts (created when the user enters a dungeon) in
    /// the Live Feed. Defaults to `true`.
    #[serde(default = "default_true")]
    pub show_dungeon_entries: bool,
    /// Show realm event / boss announcement callouts in the Live Feed.
    /// Defaults to `true`.
    #[serde(default = "default_true")]
    pub show_boss_calls: bool,

    /// Show loot-drop entries (white/red/etc. bags) in the Live Feed. Defaults
    /// to `true`. Disabling only hides them from the feed -- every bag is still
    /// tracked and recorded in Loot History.
    #[serde(default = "default_true")]
    pub show_loot_drops: bool,

    /// Show realm-close and Oryx-lag warnings in the Live Feed. Defaults to
    /// `true`.
    #[serde(default = "default_true")]
    pub show_realm_warnings: bool,

    /// Show forge-dust cap-reached warnings in the Live Feed. Defaults to
    /// `true`.
    #[serde(default = "default_true")]
    pub show_dust_full: bool,

    /// Show exaltation progress gain notifications in the Live Feed. Defaults
    /// to `true`.
    #[serde(default = "default_true")]
    pub show_exaltations: bool,

    /// Capture the server's `/who` reply and show the sorted player roster as a
    /// click-to-copy entry in the Live Feed. Defaults to `true`.
    #[serde(default = "default_true")]
    pub show_who_roster: bool,

    /// User-configurable quick-clipboard buttons shown in the Live Feed header.
    #[serde(default = "default_clip_buttons")]
    pub custom_clip_buttons: Vec<QuickClipButton>,

    /// End-of-cycle pinned warning toggles.
    #[serde(default)]
    pub season_warnings: SeasonWarningSettings,

    /// Legacy Live Feed Taskbar settings. Promoted to the top-level
    /// [`Settings::taskbar`] in settings v6; retained only so pre-v6 files still
    /// deserialize here for the migration. Never written back out.
    #[serde(default, skip_serializing)]
    pub taskbar: TaskbarSettings,
}

/// Live Feed Taskbar settings: the full-width bar of mission/quest progress
/// pills shown between the Filters and Live Feed headers. The mission/quest
/// tracking toggles are master switches (on shows every pill, off hides them
/// all) and the per-card compass buttons record explicit overrides on top.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskbarSettings {
    /// Show the Taskbar on the Live Feed page. Defaults to `true`.
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// Master switch for tracking in-progress missions in the Taskbar. When
    /// toggled, every mission's compass is flipped to match (clearing per-card
    /// overrides); individual cards can still be adjusted afterward via their
    /// compass button. Defaults to `true`.
    #[serde(default = "default_true", alias = "track_missions_by_default")]
    pub track_missions: bool,

    /// Master switch for tracking Daily Quest Chest tasks in the Taskbar. When
    /// toggled, every quest's compass is flipped to match (clearing per-card
    /// overrides); individual cards can still be adjusted afterward. Defaults to
    /// `true`.
    #[serde(default = "default_true", alias = "track_quests_by_default")]
    pub track_quests: bool,

    /// Show remaining seasonal marks (rather than regular) for quest pills.
    /// Defaults to `true`.
    #[serde(default = "default_true")]
    pub prioritize_seasonal_mark_progress: bool,

    /// Show every available choice for multiple-choice (OR) tasks. When `true`
    /// the pill and tooltip always list all matching options; when `false` they
    /// collapse to the single most-progressed option. Defaults to `true`.
    #[serde(default = "default_true")]
    pub show_all_choice_options: bool,

    /// Per-mission tracking overrides keyed by the composite mission uid
    /// (`(tree_id << 32) | mission_id`). Absent means inherit [`track_missions`];
    /// present is an explicit on/off choice.
    #[serde(default)]
    pub mission_overrides: std::collections::BTreeMap<i64, bool>,

    /// Per-quest tracking overrides keyed by quest id. Absent means inherit
    /// [`track_quests`]; present is an explicit on/off choice.
    #[serde(default)]
    pub quest_overrides: std::collections::BTreeMap<String, bool>,
}

impl Default for TaskbarSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            track_missions: true,
            track_quests: true,
            prioritize_seasonal_mark_progress: true,
            show_all_choice_options: true,
            mission_overrides: std::collections::BTreeMap::new(),
            quest_overrides: std::collections::BTreeMap::new(),
        }
    }
}

impl TaskbarSettings {
    /// Whether a mission is currently tracked in the Taskbar: its explicit
    /// override if set, otherwise the mission default.
    pub fn mission_tracked(&self, mission_uid: i64) -> bool {
        self.mission_overrides
            .get(&mission_uid)
            .copied()
            .unwrap_or(self.track_missions)
    }

    /// Whether a quest is currently tracked in the Taskbar: its explicit
    /// override if set, otherwise the quest default.
    pub fn quest_tracked(&self, quest_id: &str) -> bool {
        self.quest_overrides
            .get(quest_id)
            .copied()
            .unwrap_or(self.track_quests)
    }

    /// Record an explicit per-mission tracking choice.
    pub fn set_mission_tracked(&mut self, mission_uid: i64, tracked: bool) {
        self.mission_overrides.insert(mission_uid, tracked);
    }

    /// Record an explicit per-quest tracking choice.
    pub fn set_quest_tracked(&mut self, quest_id: String, tracked: bool) {
        self.quest_overrides.insert(quest_id, tracked);
    }
}

/// Default set of custom clip buttons: a single empty button.
fn default_clip_buttons() -> Vec<QuickClipButton> {
    vec![QuickClipButton::default()]
}

/// A user-configurable quick-clipboard button (label + message).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QuickClipButton {
    /// Display label (max 10 characters).
    #[serde(default)]
    pub label: String,
    /// Message copied to clipboard on click (max 128 characters).
    #[serde(default)]
    pub message: String,
}

impl Default for QuickClipButton {
    fn default() -> Self {
        Self {
            label: String::new(),
            message: String::new(),
        }
    }
}

/// Live Feed loot-filter state: bag-type visibility plus item-property
/// (UT/ST/Shiny) and rarity toggles. Mirrors the Loot History filter bar but is
/// persisted separately so each tab remembers its own selection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveFeedFilterSettings {
    #[serde(default = "default_true")]
    pub show_white: bool,
    #[serde(default = "default_true")]
    pub show_orange: bool,
    #[serde(default = "default_true")]
    pub show_red: bool,
    #[serde(default = "default_true")]
    pub show_gold: bool,
    #[serde(default = "default_true")]
    pub show_blue: bool,
    #[serde(default = "default_true")]
    pub show_egg: bool,
    #[serde(default = "default_true")]
    pub show_teal: bool,
    #[serde(default = "default_true")]
    pub show_purple: bool,
    #[serde(default = "default_true")]
    pub show_pink: bool,
    #[serde(default = "default_true")]
    pub show_brown: bool,
    #[serde(default)]
    pub ut: bool,
    #[serde(default)]
    pub st: bool,
    #[serde(default)]
    pub shiny: bool,
    #[serde(default = "default_true")]
    pub r_none: bool,
    #[serde(default = "default_true")]
    pub r_uncommon: bool,
    #[serde(default = "default_true")]
    pub r_rare: bool,
    #[serde(default = "default_true")]
    pub r_legendary: bool,
    #[serde(default = "default_true")]
    pub r_divine: bool,
    /// Show direct-message entries in the feed.
    #[serde(default = "default_true")]
    pub show_dms: bool,
}

impl Default for LiveFeedFilterSettings {
    fn default() -> Self {
        Self {
            show_white: true,
            show_orange: true,
            show_red: true,
            show_gold: true,
            show_blue: true,
            show_egg: true,
            show_teal: true,
            show_purple: true,
            show_pink: true,
            show_brown: true,
            ut: false,
            st: false,
            shiny: false,
            r_none: true,
            r_uncommon: true,
            r_rare: true,
            r_legendary: true,
            r_divine: true,
            show_dms: true,
        }
    }
}

/// How a dungeon's name is rendered in the clipboard callout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum DungeonNameStyle {
    /// Use the curated short nickname (e.g. `halls`), falling back to the
    /// lowercased full name when no nickname exists.
    #[default]
    Short,
    /// Use the full dungeon name, lowercased (e.g. `lost halls`).
    Full,
    /// Omit the name entirely, calling only the reward/mod tags (for
    /// dungeon-specific parties where the dungeon is already known).
    None,
}

/// How the realm a dungeon was entered from is appended to its callout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum RealmStatusMode {
    /// Never mention the realm.
    #[default]
    None,
    /// Append `in a closing realm` for dungeons entered from a realm that is
    /// past [`CLOSING_REALM_PERCENT`].
    Closing,
    /// Append `in <n>% realm` for dungeons entered from a realm that is at or
    /// past the configured threshold (see
    /// [`LiveFeedSettings::realm_status_threshold`]).
    Score,
}

/// The Nexus marker a dungeon call carries when it was opened in a hub space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum NexusMarker {
    /// Never mention the Nexus (the default).
    #[default]
    None,
    /// Append `nex`.
    Nex,
    /// Append `in nexus`.
    InNexus,
}

impl NexusMarker {
    /// The text appended to the callout, or `None` when no marker is wanted.
    pub fn text(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Nex => Some("nex"),
            Self::InNexus => Some("in nexus"),
        }
    }
}

/// Realm completion (percent) from which a realm counts as closing.
///
/// Above this the realm can no longer be joined from the outside, which is what
/// the "in a closing realm" callout warns about.
pub const CLOSING_REALM_PERCENT: i32 = 90;

/// How reward bonuses are labeled in the clipboard callout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum RewardLabelStyle {
    /// Use the `lb`/`db` abbreviations (e.g. `12% lb 18% db`).
    #[default]
    Abbreviated,
    /// Use the words `loot`/`dust` (e.g. `12% loot 18% dust`).
    Words,
}

/// How event/boss calls are abbreviated in the clipboard callout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum EventCallMode {
    /// Use the event's short name (e.g. `rav rot`).
    #[default]
    ShortName,
    /// Use the event's short name plus the upcoming dungeon hint
    /// (e.g. `rav rot, halls soon`).
    ShortNamePlusUpcoming,
}

/// Placement of the join marker `j` in a clipboard callout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum JoinPosition {
    /// Append ` j` at the end of the callout (e.g. `/p USMW2 rav rot j`).
    #[default]
    End,
    /// Insert `j` right after the `/p` prefix (e.g. `/p j USMW2 rav rot`).
    Beginning,
    /// Do not add a join marker (e.g. `/p USMW2 rav rot`).
    None,
}

/// How the loot-boost tag is rendered in a clipboard callout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum LootLabel {
    /// Abbreviated `lb` (e.g. `12 lb`).
    #[default]
    Lb,
    /// Full word `loot` (e.g. `12 loot`).
    Loot,
    /// Do not emit a loot tag.
    None,
}

/// How the dust-boost tag is rendered in a clipboard callout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum DustLabel {
    /// Abbreviated `db` (e.g. `20 db`).
    #[default]
    Db,
    /// Full word `dust` (e.g. `20 dust`).
    Dust,
    /// Do not emit a dust tag.
    None,
}

/// How the XP-boost tag is rendered in a clipboard callout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum XpLabel {
    /// Emit an `xp` tag (e.g. `15 xp`).
    Xp,
    /// Do not emit an XP tag.
    #[default]
    None,
}

/// A single editable reward-modifier callout tag. Pairs a canonical modifier id
/// with the short call to emit when a dungeon carries that modifier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RewardModEntry {
    /// Canonical modifier id (uppercase alphanumerics only), e.g. `GENEROUS`.
    /// Matched against dungeon modifier tokens (including legacy tier suffixes).
    pub id: String,
    /// Human-readable display name shown in the settings editor.
    pub name: String,
    /// Short call emitted in the callout. Blank means never emitted.
    pub short: String,
    /// Whether this tag is added to callouts.
    pub enabled: bool,
}

/// Default event join marker placement ([`JoinPosition::None`]).
fn default_event_join() -> JoinPosition {
    JoinPosition::None
}

/// Default minimum loot bonus for a callout's loot tag (5%).
fn default_loot_threshold() -> i32 {
    5
}

/// Default minimum dust bonus for a callout's dust tag (10%).
fn default_dust_threshold() -> i32 {
    10
}

/// Default minimum XP bonus for a callout's XP tag (10%).
fn default_xp_threshold() -> i32 {
    10
}

/// Default minimum realm score for the `in <n>% realm` callout tag (33%).
fn default_realm_status_threshold() -> i32 {
    33
}

/// Default key-pop "thank you" message.
fn default_key_pop_thanks() -> String {
    crate::thanks::DEFAULT_KEY_POP.to_string()
}

/// Default Wine Cellar Incantation "thank you" message.
fn default_area_unlock_inc_thanks() -> String {
    crate::thanks::DEFAULT_INC.to_string()
}

/// Default Vial of Pure Darkness "thank you" message.
fn default_area_unlock_vial_thanks() -> String {
    crate::thanks::DEFAULT_VIAL.to_string()
}

/// Default Lost Halls rune "thank you" message.
fn default_area_unlock_runes_thanks() -> String {
    crate::thanks::DEFAULT_RUNES.to_string()
}

/// Default number of consecutive dungeon spawns compared when recognizing an
/// event mod from the user's own runs (3).
fn default_learn_event_mods_runs() -> u32 {
    LEARN_EVENT_MOD_RUNS_DEFAULT
}

/// Shipped [`LiveFeedSettings::learn_event_mods_runs`].
pub const LEARN_EVENT_MOD_RUNS_DEFAULT: u32 = 3;

/// Bounds of [`LiveFeedSettings::learn_event_mods_runs`]: at least two runs are
/// needed to see a pattern at all, and ten is as far back as a session keeps.
pub const LEARN_EVENT_MOD_RUNS_RANGE: std::ops::RangeInclusive<u32> = 2..=10;

/// The default reward-modifier callout tags, in emission order. Named tags are
/// enabled; the rarely-called mods ship disabled with a blank call so users can
/// enable and name them. Dimitus is included as an editable preset.
pub fn default_reward_mods() -> Vec<RewardModEntry> {
    const PRESET: &[(&str, &str, &str, bool)] = &[
        // Popular unique mods that players call by name. Syndicate uses the
        // synthetic id `SYNDICATE` (the engine maps it to the tiered `MERCA`..
        // `MERCD` wire ids); the rest use their canonical `mods.xml` ids. Kept
        // ahead of the boost mods so `synd` precedes `generous` as it did when
        // Syndicate was hardcoded first.
        ("NOBLEBOSS", "Noble Boss", "court", true),
        ("PRISMIMIC", "Prismimic", "prismimic", true),
        ("SPIRITSNAKESWARM", "Spirit Snake Swarm", "snakes", true),
        ("SYNDICATE", "Syndicate Takeover", "synd", true),
        ("NILDROPS", "Nildrops", "nildrop", true),
        ("ALIENWORMHOLES", "Alien Wormholes", "alien portal", true),
        ("LANTERNLIGHT", "Lanternlight", "troom activated", true),
        ("CRABRAVE", "Crab Rave", "crab rave", true),
        ("SOULBOOST", "Soul Boost", "soul boost", true),
        ("SQUARED", "Squared", "squared", true),
        (
            "STEAMWORKSMAINTENANCE",
            "Steamworks Maintenance",
            "turrets off",
            true,
        ),
        ("SHATTERSACCEL", "Lingering Magi", "lingering magi", true),
        ("GENEROUS", "Generous", "generous", true),
        ("FOOUNDTREASURE", "Found Treasure!", "troom", true),
        ("SOUVENIR", "Souvenir", "souv", true),
        ("EXALTEDBANNER", "Exalted Banner", "banner", true),
        ("KEYFAIRY", "Key Fairy", "keyf", true),
        ("SKINHUNTER", "Skin Hunter", "skinhunt", true),
        ("MYSTERYSKIN", "Mystery Skin", "skin token", true),
        ("PETCOLLECTOR", "Pet Collector", "pet egg", true),
        ("AGENTOFORYX", "Agent of Oryx", "AoO shards", true),
        ("WANDERERBOSS", "Wanderer", "wanderer", true),
        ("CHEF", "Chef", "chef", true),
        ("BIS", "BIS", "bis", true),
        // Looting/Rewarding are pure loot/dust/xp boosts, already shown by the
        // numeric `lb`/`db`/`xp` tags; off by default to avoid redundancy, but
        // named so users can opt into an explicit tag.
        ("LOOTING", "Looting", "looting", false),
        ("REWARDING", "Rewarding", "rewarding", false),
        ("DUSTSTORM", "Dust Storm", "", false),
        ("EXPERIENCED", "Experienced", "", false),
        ("MYSTERYSTATPOTION", "Mystery Stat Potion", "", false),
        ("COLORFUL", "Colorful", "", false),
        ("ORYXMANIAPORTAL", "Oryxmania Rumble", "", false),
        ("EASTERLOOTBUNNY", "Loot Bunny", "", false),
        // Dimitus is special: when disabled it suppresses the whole Dimitus
        // dungeon callout (matching the legacy `disable_dimitus_callout`). Off by
        // default; migration re-enables it for users who kept Dimitus callouts.
        ("DIMITUS", "Dimitus", "dimitus", false),
    ];
    PRESET
        .iter()
        .map(|(id, name, short, enabled)| RewardModEntry {
            id: (*id).to_string(),
            name: (*name).to_string(),
            short: (*short).to_string(),
            enabled: *enabled,
        })
        .collect()
}

/// How the forge-dust readout arranges the seasonal and regular accounts.
/// The account matching the current character is always ordered first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum DustDisplayMode {
    /// Both accounts on one line; current character's account leftmost.
    OneLine,
    /// Both accounts stacked on two lines; current character's account on top.
    TwoLines,
    /// Only the account matching the current character, on a single line.
    #[default]
    CurrentOnly,
}

/// How the forge-materials readout arranges the seasonal and regular accounts.
/// The account matching the current character is always ordered first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum MaterialsDisplayMode {
    /// Both accounts on one line; current character's account leftmost.
    OneLine,
    /// Both accounts stacked on two lines; current character's account on top.
    TwoLines,
    /// Only the account matching the current character, on a single line.
    #[default]
    CurrentOnly,
}

impl Default for LiveFeedSettings {
    fn default() -> Self {
        Self {
            disable_dimitus_callout: false,
            call_for_party: true,
            include_server_name: false,
            include_realm_name: false,
            event_call_mode: EventCallMode::default(),
            join_position: JoinPosition::default(),
            dungeon_name_style: DungeonNameStyle::default(),
            reward_label_style: RewardLabelStyle::default(),
            include_percent_sign: true,
            dungeon_join_position: JoinPosition::End,
            event_join_position: JoinPosition::None,
            loot_label: LootLabel::default(),
            dust_label: DustLabel::default(),
            xp_label: XpLabel::default(),
            loot_threshold: default_loot_threshold(),
            dust_threshold: default_dust_threshold(),
            xp_threshold: default_xp_threshold(),
            call_event_mods: true,
            learn_event_mods: true,
            learn_event_mods_runs: default_learn_event_mods_runs(),
            realm_status: RealmStatusMode::default(),
            realm_status_threshold: default_realm_status_threshold(),
            nexus_marker: NexusMarker::None,
            opened_in_nexus: false,
            callout_percent: false,
            auto_clipboard_dungeon_calls: false,
            event_name_style: DungeonNameStyle::default(),
            event_add_upcoming: true,
            reward_mods: default_reward_mods(),
            dungeon_name_overrides: std::collections::BTreeMap::new(),
            event_name_overrides: std::collections::BTreeMap::new(),
            alien_adept_prefix: default_alien_adept_prefix(),
            alien_veteran_prefix: default_alien_veteran_prefix(),
            alien_wave4_boss: true,
            filters: LiveFeedFilterSettings::default(),
            dust_display_mode: DustDisplayMode::default(),
            materials_display_mode: MaterialsDisplayMode::default(),
            show_dm_in_live_feed: true,
            show_who_roster: true,
            show_key_pops: true,
            key_pop_tiers: KeyPopTierFilter::default(),
            show_area_unlocks: true,
            key_pop_thanks: default_key_pop_thanks(),
            area_unlock_inc_thanks: default_area_unlock_inc_thanks(),
            area_unlock_vial_thanks: default_area_unlock_vial_thanks(),
            area_unlock_runes_thanks: default_area_unlock_runes_thanks(),
            auto_clipboard_area_unlock_thanks: false,
            show_dungeon_entries: true,
            show_boss_calls: true,
            show_loot_drops: true,
            show_realm_warnings: true,
            show_dust_full: true,
            show_exaltations: true,
            custom_clip_buttons: default_clip_buttons(),
            season_warnings: SeasonWarningSettings::default(),
            taskbar: TaskbarSettings::default(),
        }
    }
}

impl LiveFeedSettings {
    /// Migrate pre-v2 callout settings into the v2 model. Copies the old shared
    /// join marker, reward-label style, `%`-sign, event-mode, and Dimitus toggle
    /// into their split successors. Idempotent per settings-version gating in
    /// [`Settings::load`]; only run once when upgrading a v1 file.
    pub fn migrate_v2(&mut self) {
        self.dungeon_join_position = self.join_position;
        self.callout_percent = self.include_percent_sign;
        self.event_add_upcoming =
            matches!(self.event_call_mode, EventCallMode::ShortNamePlusUpcoming);
        match self.reward_label_style {
            RewardLabelStyle::Abbreviated => {
                self.loot_label = LootLabel::Lb;
                self.dust_label = DustLabel::Db;
            }
            RewardLabelStyle::Words => {
                self.loot_label = LootLabel::Loot;
                self.dust_label = DustLabel::Dust;
            }
        }
        // Carry the old Dimitus toggle onto its editable preset entry. The old
        // flag `disable_dimitus_callout == false` meant callouts were enabled.
        if let Some(entry) = self.reward_mods.iter_mut().find(|e| e.id == "DIMITUS") {
            entry.enabled = !self.disable_dimitus_callout;
        }
    }

    /// Reconcile the user's saved reward-mod list against the current presets,
    /// keyed by id. Rebuilds the list in canonical [`default_reward_mods`] order
    /// so a migrated config matches a fresh one (e.g. `synd` stays ahead of
    /// `generous`), while preserving each existing entry's `enabled`/`short`
    /// customizations. Any user-added ids not in the presets are kept, placed
    /// just before the trailing Dimitus entry. Idempotent.
    pub fn reconcile_reward_mods(&mut self) {
        use std::collections::HashSet;
        let user: Vec<RewardModEntry> = std::mem::take(&mut self.reward_mods);
        let default_ids: HashSet<String> =
            default_reward_mods().into_iter().map(|e| e.id).collect();

        let mut result = Vec::new();
        for preset in default_reward_mods() {
            if preset.id == "DIMITUS" {
                continue;
            }
            match user.iter().find(|e| e.id == preset.id) {
                Some(existing) => result.push(existing.clone()),
                None => result.push(preset),
            }
        }
        // Preserve any custom user entries not present in the presets.
        for entry in user
            .iter()
            .filter(|e| e.id != "DIMITUS" && !default_ids.contains(&e.id))
        {
            result.push(entry.clone());
        }
        // Dimitus is always last; keep the user's customization if present.
        match user.iter().find(|e| e.id == "DIMITUS") {
            Some(existing) => result.push(existing.clone()),
            None => {
                if let Some(dimitus) = default_reward_mods()
                    .into_iter()
                    .find(|e| e.id == "DIMITUS")
                {
                    result.push(dimitus);
                }
            }
        }
        self.reward_mods = result;
    }
}

fn default_version() -> u32 {
    SETTINGS_VERSION
}

/// A UTC reset instant entered by the user as separate fields (UI-friendly for
/// DragValue inputs). `year == 0` means "unset". Time is interpreted as UTC.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct UtcResetTime {
    #[serde(default)]
    pub year: i32,
    #[serde(default)]
    pub month: u32,
    #[serde(default)]
    pub day: u32,
    #[serde(default)]
    pub hour: u32,
    #[serde(default)]
    pub minute: u32,
}

impl UtcResetTime {
    /// Whether the user has entered a value.
    pub fn is_set(&self) -> bool {
        self.year > 0
    }
}

/// Shared season / battlepass schedule. Entered once per season by the user.
/// The season and battlepass historically end at the same instant, so a single
/// `reset` is shared; `battlepass_reset` is an optional override used only when
/// it `is_set()`.
///
/// The season `reset` can be auto-populated from live `getClientSeasons` /
/// `season/seasonInfo` data (see `apply_live_season_end`). The battlepass window
/// comes from `season/bpInfo` (`apply_live_battlepass_window`); when the server
/// has none, it is estimated from the season span (two equal battlepasses per
/// season, boundaries on Tuesdays; see `season::battlepass_target`). A
/// hand-entered `battlepass_reset` overrides both.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct SeasonConfig {
    /// Display name of the current season (e.g. "Alien Invasion").
    #[serde(default)]
    pub season_name: String,
    /// Display name of the current battlepass (e.g. "The Astral Path").
    #[serde(default)]
    pub battlepass_name: String,
    /// Shared season + battlepass reset instant (UTC).
    #[serde(default)]
    pub reset: UtcResetTime,
    /// Optional battlepass-specific reset (UTC). Used only when `is_set()`;
    /// otherwise the shared `reset` applies to the battlepass too.
    #[serde(default)]
    pub battlepass_reset: UtcResetTime,
    /// Id of the season whose end date was last auto-applied from live
    /// `getClientSeasons` data. `0` means nothing has been auto-applied yet.
    #[serde(default)]
    pub auto_season_id: i32,
    /// The live `endDate` (unix seconds) last auto-applied to `reset`. Provenance
    /// used to avoid clobbering manual overrides on every fetch.
    #[serde(default)]
    pub auto_season_end_unix: i64,
    /// The season start (unix seconds) observed for `auto_season_id`, from
    /// `season/seasonInfo`, else the `getPlayerMissions` pool timestamp (which
    /// keeps reporting the previous cycle's start after a rollover). Anchors the
    /// battlepass-end estimate.
    #[serde(default)]
    pub auto_season_start_unix: i64,
    /// The running battlepass start (unix seconds) from `season/bpInfo`.
    #[serde(default)]
    pub auto_bp_start_unix: i64,
    /// The running battlepass end (unix seconds) from `season/bpInfo`.
    #[serde(default)]
    pub auto_bp_end_unix: i64,
}

impl SeasonConfig {
    /// Auto-populate the season `reset` (and battlepass start anchor) from live
    /// season data.
    ///
    /// Keyed on the season id so a genuine season rollover refreshes the date
    /// while repeated fetches (or mid-season server corrections) leave a manual
    /// override untouched. On the very first observation an existing manual date
    /// is preserved; only the provenance is recorded. `start_unix` is the season
    /// start (pool timestamp) used to estimate the battlepass end. Returns `true`
    /// when anything changed and the settings should be saved.
    pub fn apply_live_season_end(
        &mut self,
        season_id: i32,
        end_unix: i64,
        start_unix: Option<i64>,
    ) -> bool {
        if end_unix <= 0 {
            return false;
        }
        // Already handled this season: keep whatever value is there (manual or
        // auto) and ignore later corrections to the same season's timestamp.
        if season_id == self.auto_season_id {
            return false;
        }
        let first_ever = self.auto_season_id == 0 && self.auto_season_end_unix == 0;
        self.auto_season_id = season_id;
        self.auto_season_end_unix = end_unix;
        if let Some(start) = start_unix {
            // Only ever move the anchor forward: the mission payload's pool
            // timestamp keeps reporting the previous cycle's start after a
            // rollover, and must not undo the exact `season/seasonInfo` start.
            if start > self.auto_season_start_unix {
                self.auto_season_start_unix = start;
            }
        }
        // On first launch after upgrade, don't overwrite a date the user already
        // entered by hand; just record provenance so future rollovers apply.
        if first_ever && self.reset.is_set() {
            return true;
        }
        if let Some(reset) = crate::season::unix_to_reset(end_unix) {
            self.reset = reset;
        }
        true
    }

    /// Refine the season start anchor from `season/seasonInfo`.
    ///
    /// The `getPlayerMissions` pool timestamp keeps reporting the *previous*
    /// cycle's start after a rollover, which put the battlepass estimate's
    /// midpoint behind `now` and collapsed it onto the season end. The live
    /// window is authoritative, so record it whenever it changes.
    pub fn apply_live_season_start(&mut self, start_unix: i64) -> bool {
        // Only ever move the anchor forward, for the same reason.
        if start_unix <= self.auto_season_start_unix {
            return false;
        }
        self.auto_season_start_unix = start_unix;
        true
    }

    /// Record the authoritative season window from `season/seasonInfo`.
    ///
    /// Unlike [`Self::apply_live_season_end`], whose season id and date come from
    /// `getClientSeasons` and may be stale or missing entirely, this endpoint is
    /// allowed to *correct* the end date already on record for the current
    /// season, so a failed or outdated seasons request cannot leave the countdown
    /// wrong. A date the user entered by hand is still preserved on the first
    /// observation, exactly as `apply_live_season_end` does. The start anchor only
    /// ever moves forward. Returns `true` when the settings should be saved.
    pub fn apply_live_season_window(&mut self, start_unix: i64, end_unix: i64) -> bool {
        if end_unix <= 0 || (start_unix > 0 && end_unix <= start_unix) {
            return false;
        }
        let changed = if start_unix > 0 {
            self.apply_live_season_start(start_unix)
        } else {
            false
        };
        if end_unix == self.auto_season_end_unix {
            return changed;
        }
        if self.auto_season_id == 0 && self.auto_season_end_unix == 0 && self.reset.is_set() {
            // First observation after upgrade: keep the hand-entered date and
            // only record provenance, so a later rollover can take over.
            self.auto_season_end_unix = end_unix;
            return true;
        }
        self.auto_season_end_unix = end_unix;
        if let Some(reset) = crate::season::unix_to_reset(end_unix) {
            self.reset = reset;
        }
        true
    }

    /// Record the running battlepass window from `season/bpInfo`, the only live
    /// source of a battlepass boundary.
    pub fn apply_live_battlepass_window(&mut self, start_unix: i64, end_unix: i64) -> bool {
        if start_unix <= 0 || end_unix <= start_unix {
            return false;
        }
        if self.auto_bp_start_unix == start_unix && self.auto_bp_end_unix == end_unix {
            return false;
        }
        self.auto_bp_start_unix = start_unix;
        self.auto_bp_end_unix = end_unix;
        true
    }
}

/// The kinds of widget that can appear in the Widget Bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WidgetKind {
    /// Forge dust (existing behaviour).
    Dust,
    /// Forge fire energy (with a spend warning near cap).
    ForgeFire,
    /// Forge materials total.
    Materials,
    /// Current account fame.
    Fame,
    /// Account gold.
    Gold,
    /// Account rank (stars) with tier colour.
    Rank,
    /// Number of character slots.
    CharSlots,
    /// Number of skins owned.
    Skins,
    /// Cumulative active play time across all characters.
    Playtime,
    /// Season end countdown.
    SeasonTimer,
    /// Battlepass end countdown.
    BattlepassTimer,
    /// Current (live) character: icon + label, with an Attributes tooltip.
    CurrentCharacter,
}

/// Widget Bar configuration: the ordered set of widgets that show in the
/// account-info bar below the tabs. Defaults to all widgets enabled so they are
/// discoverable on first launch.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WidgetBarSettings {
    /// Widgets shown on the first (top) row, in order.
    #[serde(default = "default_widgets")]
    pub widgets: Vec<WidgetKind>,
    /// Widgets the user has explicitly moved to the second (bottom) row, in
    /// order. Empty by default so existing configs keep every widget on row 1.
    #[serde(default)]
    pub widgets_row2: Vec<WidgetKind>,
}

fn default_widgets() -> Vec<WidgetKind> {
    // Default to every widget enabled so new (and upgrading) users can see the
    // full Widget Bar and discover what's available, then trim to taste.
    WidgetBarSettings::ALL.to_vec()
}

impl Default for WidgetBarSettings {
    fn default() -> Self {
        Self {
            widgets: default_widgets(),
            widgets_row2: Vec::new(),
        }
    }
}

impl WidgetBarSettings {
    /// All widget kinds, in canonical display order, for building the settings UI.
    pub const ALL: [WidgetKind; 12] = [
        WidgetKind::CurrentCharacter,
        WidgetKind::Dust,
        WidgetKind::ForgeFire,
        WidgetKind::Materials,
        WidgetKind::Fame,
        WidgetKind::Gold,
        WidgetKind::Rank,
        WidgetKind::CharSlots,
        WidgetKind::Skins,
        WidgetKind::Playtime,
        WidgetKind::SeasonTimer,
        WidgetKind::BattlepassTimer,
    ];

    /// Whether a widget kind is currently enabled (on either row).
    pub fn is_enabled(&self, kind: WidgetKind) -> bool {
        self.widgets.contains(&kind) || self.widgets_row2.contains(&kind)
    }

    /// Enable or disable a widget kind. On enable the widget is appended to the
    /// end of row 1 so any custom drag-reorder the user has applied is preserved.
    /// On disable it is removed from whichever row it lives on.
    pub fn set_enabled(&mut self, kind: WidgetKind, enabled: bool) {
        if enabled {
            if !self.is_enabled(kind) {
                self.widgets.push(kind);
            }
        } else {
            self.widgets.retain(|k| *k != kind);
            self.widgets_row2.retain(|k| *k != kind);
        }
    }
}

/// End-of-cycle pinned warning toggles. Shown fixed at the top of
/// the Live Feed on the last day before each reset.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SeasonWarningSettings {
    /// Daily login calendar warning (fully automatic: last day of the month).
    #[serde(default = "default_true")]
    pub daily_calendar_enabled: bool,
    /// Battlepass end warning (uses the shared season config end date).
    #[serde(default = "default_true")]
    pub battlepass_enabled: bool,
    /// Season end warning (uses the shared season config end date).
    #[serde(default = "default_true")]
    pub season_enabled: bool,
}

impl Default for SeasonWarningSettings {
    fn default() -> Self {
        Self {
            daily_calendar_enabled: true,
            battlepass_enabled: true,
            season_enabled: true,
        }
    }
}

/// Window position and size settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowSettings {
    /// Window width in logical pixels.
    pub width: f32,

    /// Window height in logical pixels.
    pub height: f32,

    /// Window X position (screen coordinates).
    pub x: Option<f32>,

    /// Window Y position (screen coordinates).
    pub y: Option<f32>,

    /// Whether the window is maximized.
    pub maximized: bool,
}

impl Default for WindowSettings {
    fn default() -> Self {
        Self {
            width: 1280.0,
            height: 720.0,
            x: None, // None means centered
            y: None,
            maximized: false,
        }
    }
}

/// Loot panel filter settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LootSettings {
    /// Minimum bag tier to display (0 = show all).
    pub min_bag_tier: u8,

    /// Visibility state for each bag type.
    /// Key is bag type (0-9): brown, pink, purple, teal, blue, gold, orange, white, red, egg.
    pub visible_bags: HashMap<u8, bool>,
}

impl Default for LootSettings {
    fn default() -> Self {
        let mut visible_bags = HashMap::new();
        // All bag tiers visible by default (0-9: brown, pink, purple, teal, blue, gold, orange, white, red, egg)
        for tier in 0..=9 {
            visible_bags.insert(tier, true);
        }

        Self {
            min_bag_tier: 0,
            visible_bags,
        }
    }
}

/// Party panel view mode: how much per-member detail is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PartyViewMode {
    /// Hides guild name, Realmeye link, and Realmscope link.
    Simplified,
    Advanced,
}

impl Default for PartyViewMode {
    fn default() -> Self {
        PartyViewMode::Advanced
    }
}

/// Party panel member list layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PartyListLayout {
    /// Always a single scrolling column (default).
    SingleColumn,
    /// Single column, but automatically splits into two side-by-side
    /// columns (no scrolling) when the full list doesn't fit the visible
    /// height.
    AutoTwoColumn,
}

impl Default for PartyListLayout {
    fn default() -> Self {
        PartyListLayout::SingleColumn
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum BanlistWarningMode {
    OnEveryPortalChange,
    OnlyOnce,
    #[default]
    Off,
}

impl BanlistWarningMode {
    pub fn is_enabled(self) -> bool {
        !matches!(self, Self::Off)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum WatchlistWarningMode {
    OnlyOnce,
    #[default]
    Off,
}

impl WatchlistWarningMode {
    pub fn is_enabled(self) -> bool {
        !matches!(self, Self::Off)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PartySettings {
    #[serde(default)]
    pub mod_tools: bool,

    #[serde(default)]
    pub banlist_warning: BanlistWarningMode,

    #[serde(default)]
    pub watchlist_warning: WatchlistWarningMode,

    #[serde(default)]
    pub view_mode: PartyViewMode,

    #[serde(default)]
    pub list_layout: PartyListLayout,
}

impl PartySettings {
    pub fn banlist_sound_available(&self) -> bool {
        self.mod_tools && self.banlist_warning.is_enabled()
    }

    pub fn watchlist_sound_available(&self) -> bool {
        self.mod_tools && self.watchlist_warning.is_enabled()
    }
}

impl Default for PartySettings {
    fn default() -> Self {
        Self {
            mod_tools: false,
            banlist_warning: BanlistWarningMode::default(),
            watchlist_warning: WatchlistWarningMode::default(),
            view_mode: PartyViewMode::default(),
            list_layout: PartyListLayout::default(),
        }
    }
}

/// Combat History tracking / filter settings: which boss groups are recorded to
/// the combat history database, and whether solo fights are kept. Each toggle
/// gates recording at capture time (see `CombatManager::persist`) and also seeds
/// the default group filter on the Combat History page.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CombatHistorySettings {
    /// Bosses inside 7+ grave-difficulty dungeons.
    #[serde(default = "default_true")]
    pub track_exaltation: bool,
    /// Bosses inside 5-6.5 grave-difficulty dungeons.
    #[serde(default = "default_true")]
    pub track_expert: bool,
    /// Bosses inside 2.5-4.5 grave-difficulty dungeons.
    #[serde(default = "default_true")]
    pub track_adept: bool,
    /// Bosses inside 0-2 grave-difficulty dungeons.
    #[serde(default = "default_true")]
    pub track_beginner: bool,
    /// Bosses carrying the BEACON_GUARDIAN label (Heroes of Oryx beacons).
    #[serde(default = "default_true")]
    pub track_beacon_guardians: bool,
    /// Realm Rookie Heroes of Oryx (curated realm boss list).
    #[serde(default = "default_true")]
    pub track_rookie_heroes: bool,
    /// Realm Adept Heroes of Oryx (curated realm boss list).
    #[serde(default = "default_true")]
    pub track_adept_heroes: bool,
    /// Realm Veteran Heroes of Oryx (curated realm boss list).
    #[serde(default = "default_true")]
    pub track_veteran_heroes: bool,
    /// Realm Adept Encounters (ADEPT_ENCOUNTER label).
    #[serde(default = "default_true")]
    pub track_adept_encounters: bool,
    /// Realm Veteran Encounters (VETERAN_ENCOUNTER label).
    #[serde(default = "default_true")]
    pub track_veteran_encounters: bool,
    /// Seasonal event bosses (Keyper, Gardener, Appetizer, Biff the Buffed
    /// Bunny, Snowy the Frost God, Jack Frost, Permafrost Lord) plus curated
    /// special bosses.
    #[serde(default = "default_true")]
    pub track_seasonal_encounters: bool,
    /// Lootable treasure crates / chests.
    #[serde(default = "default_true")]
    pub track_treasure_crates: bool,
    /// Whether to record fights where the local player is the only participant.
    #[serde(default = "default_true")]
    pub track_solo: bool,
}

impl Default for CombatHistorySettings {
    fn default() -> Self {
        Self {
            track_exaltation: true,
            track_expert: true,
            track_adept: true,
            track_beginner: true,
            track_beacon_guardians: true,
            track_rookie_heroes: true,
            track_adept_heroes: true,
            track_veteran_heroes: true,
            track_adept_encounters: true,
            track_veteran_encounters: true,
            track_seasonal_encounters: true,
            track_treasure_crates: true,
            track_solo: true,
        }
    }
}

impl CombatHistorySettings {
    /// Whether at least one boss group toggle is enabled.
    pub fn tracks_any_group(&self) -> bool {
        crate::assets::BossGroup::ALL
            .iter()
            .any(|group| self.tracks(*group))
    }

    /// Whether the toggle for `group` is enabled.
    pub fn tracks(&self, group: crate::assets::BossGroup) -> bool {
        use crate::assets::BossGroup;
        match group {
            BossGroup::Exaltation => self.track_exaltation,
            BossGroup::Expert => self.track_expert,
            BossGroup::Adept => self.track_adept,
            BossGroup::Beginner => self.track_beginner,
            BossGroup::BeaconGuardian => self.track_beacon_guardians,
            BossGroup::RookieHero => self.track_rookie_heroes,
            BossGroup::AdeptHero => self.track_adept_heroes,
            BossGroup::VeteranHero => self.track_veteran_heroes,
            BossGroup::AdeptEncounter => self.track_adept_encounters,
            BossGroup::VeteranEncounter => self.track_veteran_encounters,
            BossGroup::SeasonalEncounter => self.track_seasonal_encounters,
            BossGroup::TreasureCrate => self.track_treasure_crates,
        }
    }

    /// Mutable access to the toggle for `group` (used by the settings UI).
    pub fn track_mut(&mut self, group: crate::assets::BossGroup) -> &mut bool {
        use crate::assets::BossGroup;
        match group {
            BossGroup::Exaltation => &mut self.track_exaltation,
            BossGroup::Expert => &mut self.track_expert,
            BossGroup::Adept => &mut self.track_adept,
            BossGroup::Beginner => &mut self.track_beginner,
            BossGroup::BeaconGuardian => &mut self.track_beacon_guardians,
            BossGroup::RookieHero => &mut self.track_rookie_heroes,
            BossGroup::AdeptHero => &mut self.track_adept_heroes,
            BossGroup::VeteranHero => &mut self.track_veteran_heroes,
            BossGroup::AdeptEncounter => &mut self.track_adept_encounters,
            BossGroup::VeteranEncounter => &mut self.track_veteran_encounters,
            BossGroup::SeasonalEncounter => &mut self.track_seasonal_encounters,
            BossGroup::TreasureCrate => &mut self.track_treasure_crates,
        }
    }
}

/// Chat panel filter settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatSettings {
    /// Show public/normal chat messages.
    pub show_public: bool,

    /// Show whisper messages.
    pub show_whisper: bool,

    /// Show guild messages.
    pub show_guild: bool,

    /// Show party messages.
    pub show_party: bool,
}

impl Default for ChatSettings {
    fn default() -> Self {
        Self {
            show_public: true,
            show_whisper: true,
            show_guild: true,
            show_party: true,
        }
    }
}

/// Loot tracking/capture settings (what gets stored in DB).
///
/// These settings control which items are captured to the database,
/// separate from the display filters in LootSettings.
///
/// A bag is tracked if its bag type is enabled (Section 1) OR if it
/// contains at least one item matching an enabled content filter (Section 2).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LootTrackingSettings {
    // -- Section 1: Bag types to always track (regardless of contents) --
    /// Always track White bags.
    #[serde(default = "default_true")]
    pub track_white: bool,

    /// Always track Orange bags.
    #[serde(default = "default_true")]
    pub track_orange: bool,

    /// Always track Red bags.
    #[serde(default = "default_true")]
    pub track_red: bool,

    /// Always track Gold bags.
    #[serde(default = "default_true")]
    pub track_gold: bool,

    /// Always track Blue bags.
    #[serde(default = "default_true")]
    pub track_blue: bool,

    /// Always track Egg bags.
    #[serde(default)]
    pub track_egg: bool,

    /// Always track Teal bags.
    #[serde(default)]
    pub track_teal: bool,

    /// Always track Purple bags.
    #[serde(default)]
    pub track_purple: bool,

    /// Always track Pink bags.
    #[serde(default)]
    pub track_pink: bool,

    /// Always track Soulbound bags.
    #[serde(default)]
    pub track_soulbound: bool,

    /// Always track Brown bags.
    #[serde(default)]
    pub track_brown: bool,

    // -- Section 2: Content filters (track any bag containing matching items) --
    /// Track bags containing shiny items.
    #[serde(default = "default_true")]
    pub track_shiny: bool,

    /// Track bags containing items with loot enchants (Lucky Streak, Loot Bonus III/IV).
    #[serde(default = "default_true")]
    pub track_loot_enchants: bool,

    /// Track bags containing items with unique enchants (Candy Coated, Sandstone Resilience, etc.).
    #[serde(default = "default_true")]
    pub track_unique_enchants: bool,

    /// Track bags containing items with awakened enchants.
    #[serde(default = "default_true")]
    pub track_awakened_enchants: bool,

    /// Track Legendary+ rarity items (Legendary and Divine).
    #[serde(default = "default_true")]
    pub track_legendary_plus: bool,

    /// Track UT (Untiered) items.
    #[serde(default = "default_true")]
    pub track_ut_items: bool,

    /// Track bags containing potions (stat potions, greater potions).
    #[serde(default = "default_true")]
    pub track_potions: bool,

    /// Track bags containing marks.
    #[serde(default = "default_true")]
    pub track_marks: bool,

    /// Track bags containing tiered items at or above this tier.
    #[serde(default = "default_true")]
    pub track_tiered_items: bool,

    /// Minimum tier threshold for tiered item tracking (0-14).
    #[serde(default = "default_min_tier")]
    pub min_tiered_tier: i32,

    // -- Legacy field (ignored on load, not written) --
    /// Legacy: replaced by track_loot_enchants + track_unique_enchants + track_awakened_enchants.
    #[serde(default = "default_true", skip_serializing)]
    pub track_special_enchants: bool,
}

fn default_true() -> bool {
    true
}

fn default_alien_adept_prefix() -> String {
    "adept wave".to_string()
}

fn default_alien_veteran_prefix() -> String {
    "veteran wave".to_string()
}

fn default_min_tier() -> i32 {
    10
}

impl Default for LootTrackingSettings {
    fn default() -> Self {
        Self {
            // Bag types
            track_white: true,
            track_orange: true,
            track_red: true,
            track_gold: true,
            track_blue: true,
            track_egg: false,
            track_teal: false,
            track_purple: false,
            track_pink: false,
            track_soulbound: false,
            track_brown: false,
            // Content filters
            track_shiny: true,
            track_loot_enchants: true,
            track_unique_enchants: true,
            track_awakened_enchants: true,
            track_legendary_plus: true,
            track_ut_items: true,
            track_potions: true,
            track_marks: true,
            track_tiered_items: true,
            min_tiered_tier: 10,
            // Legacy
            track_special_enchants: true,
        }
    }
}

impl LootTrackingSettings {
    /// Migrate legacy fields and normalize values after deserialization.
    ///
    /// If old settings had `track_special_enchants: false` but the new granular
    /// enchant fields are missing (defaulted to true), propagate the disabled
    /// state to all three enchant sub-settings.
    pub fn migrate_legacy(&mut self) {
        if !self.track_special_enchants {
            self.track_loot_enchants = false;
            self.track_unique_enchants = false;
            self.track_awakened_enchants = false;
        }
        self.min_tiered_tier = self.min_tiered_tier.clamp(0, 14);
    }
}

/// Main account settings for multi-client connection isolation.
///
/// Stores the user's main account identity so that secondary game clients
/// (mules, alts) are silently ignored.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AccountSettings {
    /// The player's in-game name (from StatType::Name, stat 31).
    #[serde(default)]
    pub account_name: Option<String>,

    /// The player's stable account ID (from StatType::AccountId, stat 38).
    #[serde(default)]
    pub account_id: Option<String>,

    /// Unix seconds of the last time RealmHound observed the game client
    /// contacting the RotMG server (a HELLO/token capture or a live character).
    /// Used to gate account API refreshes so RealmHound never makes the first
    /// server contact of a UTC day on the user's behalf. 0 when never seen.
    #[serde(default)]
    pub last_client_seen_unix: i64,

    /// Unix seconds of the creation time of the main game-client process, as
    /// last confirmed by RealmHound. The daily forge-fire grant only lands on a
    /// fresh client relaunch after 00:00 UTC, so account API refreshes are
    /// gated on this process having started on the current UTC day (a
    /// mid-session area change is not enough). 0 when never confirmed.
    #[serde(default)]
    pub last_client_launch_unix: i64,
}

impl AccountSettings {
    /// Check if a main account has been saved.
    pub fn is_set(&self) -> bool {
        self.account_id.is_some()
    }

    /// Clear the saved account info (used for account reset).
    pub fn clear(&mut self) {
        self.account_name = None;
        self.account_id = None;
        self.last_client_seen_unix = 0;
        self.last_client_launch_unix = 0;
    }
}

/// Trophy Hall tab settings.
///
/// Persists the tracked-loot data source so a RealmShark/Both selection
/// survives restarts instead of resetting to RealmHound.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrophyHallSettings {
    /// Data source key: "realmhound" (default), "realmshark", or "both".
    /// `None` uses the default (RealmHound).
    #[serde(default)]
    pub data_source: Option<String>,
    /// Whether to show dungeons whose collection is intentionally empty
    /// (duplicate drop tables). Off by default.
    #[serde(default)]
    pub show_no_collection_dungeons: bool,
    /// Whether the compact list view (hide name/section columns) is enabled.
    #[serde(default)]
    pub compact_view: bool,
    /// Whether Legacy dungeons (the Time Chamber's retro dungeons and the
    /// Legacy Heroic ones) are listed. On by default.
    #[serde(default = "default_true")]
    pub show_legacy_dungeons: bool,
    /// Whether the dungeon page's collection shows a rarity gem on discovered
    /// items (highest discovered slot count). On by default; the compact
    /// collections on the index page never show gems.
    #[serde(default = "default_true")]
    pub show_item_rarities: bool,
}

impl Default for TrophyHallSettings {
    fn default() -> Self {
        Self {
            data_source: None,
            show_no_collection_dungeons: false,
            compact_view: false,
            show_legacy_dungeons: true,
            show_item_rarities: true,
        }
    }
}

/// Treasury tab settings.
///
/// Stores section display order as string keys for forward-compatibility.
/// Unknown keys are silently ignored on load; missing sections get appended.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TreasurySettings {
    /// Ordered list of section keys (e.g. "seasonal_characters", "regular_vault").
    #[serde(default)]
    pub section_order: Vec<String>,

    /// Sort mode for the treasury header grid: "by_count", "by_category", or "custom".
    #[serde(default)]
    pub sort_mode: Option<String>,

    /// Custom category order as string keys (e.g. "weapons", "armors").
    /// Only used when sort_mode is "custom".
    #[serde(default)]
    pub custom_category_order: Vec<String>,
}

impl Default for TreasurySettings {
    fn default() -> Self {
        Self {
            section_order: Vec::new(),         // empty = use default order
            sort_mode: None,                   // None = use default (ByCount)
            custom_category_order: Vec::new(), // empty = use default order
        }
    }
}

/// Characters tab toolbar settings.
///
/// Persists the card sort mode, the "stats maxed" display mode, and which
/// inventory sections are shown on every character card. String keys are used
/// for forward-compatibility (unknown values fall back to defaults).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CharactersSettings {
    /// Sort mode key: "custom" (default), "fame_desc", "fame_asc",
    /// "maxed_desc", "maxed_asc", "class", "id_asc", "id_desc".
    #[serde(default)]
    pub sort_mode: Option<String>,

    /// Stats-maxed display key: "none" (default), "current", "left",
    /// "current_left".
    #[serde(default)]
    pub stat_display: Option<String>,

    /// Show the main inventory section on cards.
    #[serde(default = "default_true")]
    pub show_inventory: bool,

    /// Show the backpack section on cards.
    #[serde(default = "default_true")]
    pub show_backpack: bool,

    /// Show the backpack-extender section on cards.
    #[serde(default = "default_true")]
    pub show_extender: bool,

    /// Show the potion-belt section on cards.
    #[serde(default = "default_true")]
    pub show_belt: bool,

    /// Last character id seen live, so the Current-Character widget can restore
    /// (dimmed) the last-seen character across app restarts.
    #[serde(default)]
    pub last_live_char_id: Option<i32>,

    /// Stats-page block flow order (indices into the 8 stats blocks). Restored
    /// when the length matches the current block count; legacy 7-block layouts
    /// are upgraded by inserting ITEMS FOUND below STATISTICS.
    #[serde(default)]
    pub stats_block_order: Option<Vec<usize>>,

    /// Stats-page per-block column assignment. Restored only when the length
    /// matches the current block count.
    #[serde(default)]
    pub stats_block_column: Option<Vec<usize>>,

    /// Stats-page per-category visibility (the "Show categories" dropdown).
    /// Restored when the length matches the current category count; legacy
    /// 6-category layouts default the new ITEMS FOUND category to visible.
    #[serde(default)]
    pub stats_category_visible: Option<Vec<bool>>,

    /// Stats-page dungeon sort key: "default", "difficulty_asc",
    /// "difficulty_desc", "most_completed".
    #[serde(default)]
    pub stats_dungeon_sort: Option<String>,

    /// Stats-page "Show stats breakdown" toggle (Gear/Exalts/Crucible columns).
    #[serde(default)]
    pub stats_show_breakdown: bool,
}

impl Default for CharactersSettings {
    fn default() -> Self {
        Self {
            sort_mode: None,
            stat_display: None,
            show_inventory: true,
            show_backpack: true,
            show_extender: true,
            show_belt: true,
            last_live_char_id: None,
            stats_block_order: None,
            stats_block_column: None,
            stats_category_visible: None,
            stats_dungeon_sort: None,
            stats_show_breakdown: false,
        }
    }
}

/// Missions tab settings. Persists the user's hidden missions, manual drag
/// order, collapsed status sections, and the hide-claimed toggle so choices
/// survive app restarts. Ordering is keyed by `mission_id` (stable across
/// resets), so re-arranged cards keep their positions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MissionsSettings {
    /// Mission uids (`(tree_id << 32) | mission_id`) the user has hidden.
    #[serde(default)]
    pub hidden: Vec<i64>,

    /// Mission uids in user-defined (drag) order. Missions not listed here fall
    /// back to most-progressed order within their status section.
    #[serde(default)]
    pub user_order: Vec<i64>,

    /// Collapsed status-section ids (0 in-progress, 1 claimable, 2 cooldown,
    /// 3 claimed, 4 hidden).
    #[serde(default)]
    pub collapsed: Vec<u8>,

    /// Hide claimed non-repeatable missions.
    #[serde(default = "default_true")]
    pub hide_claimed: bool,

    /// Hide the mission icon and name columns (helpful on smaller screens).
    #[serde(default)]
    pub hide_name_icon: bool,
}

impl Default for MissionsSettings {
    fn default() -> Self {
        Self {
            hidden: Vec::new(),
            user_order: Vec::new(),
            collapsed: Vec::new(),
            hide_claimed: true,
            hide_name_icon: false,
        }
    }
}

/// Which storage side's mark progress a quest shows. `Both` keeps the two
/// Seasonal and Regular rows; the single-side modes hide the other row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum QuestMarkProgressMode {
    /// Show both the Seasonal and Regular collected rows (default).
    #[default]
    Both,
    /// Show seasonal mark progress only.
    Seasonal,
    /// Show regular mark progress only.
    Regular,
}

impl QuestMarkProgressMode {
    /// Whether the Seasonal collected row is shown.
    pub fn show_seasonal(self) -> bool {
        !matches!(self, QuestMarkProgressMode::Regular)
    }

    /// Whether the Regular collected row is shown.
    pub fn show_regular(self) -> bool {
        !matches!(self, QuestMarkProgressMode::Seasonal)
    }
}

/// Which storage side(s) can satisfy a Daily Quest Chest for the Quests tab
/// header chest cue. `Any` matches a full set of marks on either side;
/// `Combined` counts Seasonal and Regular marks together.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum QuestChestHeaderMode {
    /// Either storage side on its own (default, previous behaviour).
    #[default]
    Any,
    /// Seasonal marks only.
    Seasonal,
    /// Regular marks only.
    Regular,
    /// Seasonal plus Regular marks counted together.
    Combined,
}

/// Quests tab settings. Persists the sections the user has collapsed and the
/// sections toggled off, keyed by the stable per-section id, so choices survive
/// app restarts.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QuestsSettings {
    /// Collapsed section ids (see `QuestSection` in the quest panel).
    #[serde(default)]
    pub collapsed: Vec<u8>,

    /// Section ids toggled off (hidden entirely).
    #[serde(default)]
    pub disabled: Vec<u8>,

    /// Quest ids the player has hidden (moved to the "Hidden by player" bucket).
    #[serde(default)]
    pub hidden: Vec<String>,

    /// Hide the quest-name column to save horizontal space.
    #[serde(default)]
    pub hide_names: bool,

    /// Which mark-progress row(s) quest cards and task pill tooltips show.
    #[serde(default)]
    pub mark_progress: QuestMarkProgressMode,

    /// Which storage side(s) can show the claimable chest in the tab header.
    #[serde(default)]
    pub header_chest: QuestChestHeaderMode,
}

/// Which dungeon difficulty tiers trigger a public key-pop notification.
/// Mirrors [`realmhound_core::assets::KeyPopTier`]. Defaults to the higher
/// tiers only (Expert and Exaltation) since low-tier pops are frequent and
/// rarely worth a notification.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeyPopTierFilter {
    /// Grave difficulty <= 2.0.
    #[serde(default)]
    pub rookie: bool,
    /// Grave difficulty > 2.0 and <= 4.5.
    #[serde(default)]
    pub adept: bool,
    /// Grave difficulty > 4.5 and <= 6.5.
    #[serde(default = "default_true")]
    pub expert: bool,
    /// Grave difficulty > 6.5.
    #[serde(default = "default_true")]
    pub exaltation: bool,
}

impl Default for KeyPopTierFilter {
    fn default() -> Self {
        Self {
            rookie: false,
            adept: false,
            expert: true,
            exaltation: true,
        }
    }
}

impl KeyPopTierFilter {
    /// Whether the given tier is currently enabled. Dungeons with no known
    /// difficulty rating (`None`) are always allowed so unknown pops are never
    /// silently dropped.
    pub fn allows(&self, tier: Option<crate::assets::KeyPopTier>) -> bool {
        use crate::assets::KeyPopTier;
        match tier {
            Some(KeyPopTier::Rookie) => self.rookie,
            Some(KeyPopTier::Adept) => self.adept,
            Some(KeyPopTier::Expert) => self.expert,
            Some(KeyPopTier::Exaltation) => self.exaltation,
            None => true,
        }
    }
}

/// One custom-chat trigger alert: comma-separated whole-word variants and a
/// stable id that keys its own volume and custom sound file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ChatTriggerAlert {
    /// Stable id used for `custom_chat_{id}` sound/volume keys. Id 0 is the
    /// migrated legacy single trigger and keeps the old `custom_chat` key.
    #[serde(default)]
    pub id: u32,
    /// Comma-separated trigger variants.
    #[serde(default)]
    pub words: String,
    /// Optional user-visible group name shown in the collapsed header.
    #[serde(default)]
    pub name: String,
}

impl ChatTriggerAlert {
    /// `custom_sounds` / `sound_volumes` key for this alert.
    pub fn sound_key(&self) -> String {
        if self.id == 0 {
            "custom_chat".to_string()
        } else {
            format!("custom_chat_{}", self.id)
        }
    }
}

/// Sound notification settings.
///
/// Controls which sounds play and their volume.
/// Public default sound files are from RealmShark under the MIT license.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SoundSettings {
    /// Master volume (0.0 to 1.0).
    #[serde(default = "default_volume")]
    pub volume: f32,

    /// Enable sound for white bag drops.
    #[serde(default = "default_true")]
    pub whitebag: bool,

    /// Enable sound for orange bag (UT) drops.
    #[serde(default)]
    pub orangebag: bool,

    /// Enable sound for red bag (ST) drops.
    #[serde(default)]
    pub redbag: bool,

    /// Enable sound for blue bag drops.
    #[serde(default)]
    pub bluebag: bool,

    /// Enable sound for gold bag drops.
    #[serde(default)]
    pub goldbag: bool,

    /// Enable sound for egg basket drops.
    #[serde(default)]
    pub eggbag: bool,

    /// Enable sound when a loot bag holds a shiny item whose own bag tier is
    /// white (`<BagType>6</BagType>`). Off by default.
    #[serde(default)]
    pub shiny_whitebag: bool,

    /// Enable sound when a loot bag holds a shiny item whose own bag tier is
    /// teal (`<BagType>4</BagType>`). Off by default.
    #[serde(default)]
    pub shiny_tealbag: bool,

    /// Enable sound when a loot bag holds one of the shiny pet stones listed in
    /// [`crate::loot::SHINY_PET_STONE_IDS`]. Off by default.
    #[serde(default)]
    pub shiny_goldbag: bool,

    /// Enable sound for key pops (not yet implemented).
    #[serde(default)]
    pub keypop: bool,

    /// Which dungeon difficulty tiers trigger a public key-pop notification
    /// (sound and Live Feed entry). All tiers enabled by default.
    #[serde(default)]
    pub keypop_tiers: KeyPopTierFilter,

    /// Enable sound for party events (not yet implemented).
    #[serde(default)]
    pub party: bool,

    /// Enable sound for guild messages (not yet implemented).
    #[serde(default)]
    pub guild: bool,

    /// Enable sound for private messages (not yet implemented).
    #[serde(default)]
    pub pm: bool,

    /// Enable sound for trade requests (not yet implemented).
    #[serde(default)]
    pub trade: bool,

    /// Play a sound notification for Live Feed banlist check warning messages.
    #[serde(default)]
    pub banlist_check: bool,

    /// Play a sound notification for Live Feed watchlist check warning messages.
    #[serde(default)]
    pub watchlist_check: bool,

    /// Play a ping when a chat message from another player mentions the local
    /// character name (IGN) as a whole word. Only the message body is searched,
    /// never the author or the whisper recipient. Off by default.
    #[serde(default)]
    pub ign_mention: bool,

    /// Play a ping when a chat message contains any configured custom-chat
    /// trigger variant. Off by default; this is the master switch for
    /// [`Self::custom_chat_alerts`].
    #[serde(default)]
    pub custom_chat: bool,

    /// Legacy single trigger word, read only for migration into
    /// [`Self::custom_chat_alerts`]. Never serialized after migration.
    #[serde(default, skip_serializing)]
    pub custom_chat_text: String,

    /// Configured custom-chat alerts, each with its own variants and sound.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom_chat_alerts: Vec<ChatTriggerAlert>,

    /// Play the Dimitus alert sound when entering a dungeon with the Dimitus
    /// modifier (golden outline). Off by default.
    #[serde(default)]
    pub dimitus_dungeon: bool,

    /// Play the bad-mod warning sound when entering a dungeon with a dangerous
    /// (red outline) modifier set. Off by default.
    #[serde(default)]
    pub bad_mod_warning: bool,

    /// Per-sound custom file overrides. Key is the sound type identifier
    /// (e.g. "whitebag", "dimitus_alert"), value is the filename stored in
    /// `%LOCALAPPDATA%\RealmHound\sounds\custom\`.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub custom_sounds: HashMap<String, String>,

    /// Original (human-readable) filename of each custom sound, keyed by the
    /// same identifier as `custom_sounds`. Used only for display; the on-disk
    /// file is named from the sanitized key (see `custom_sounds`). Absent keys
    /// fall back to the stored on-disk filename.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub custom_sound_names: HashMap<String, String>,

    /// Per-sound playback volume (0.0-1.0), keyed by the same identifier as
    /// `custom_sounds` (e.g. "whitebag", "dimitus_alert"). Scales the master
    /// volume for that sound. Absent keys play at full (1.0 x master).
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub sound_volumes: HashMap<String, f32>,

    /// Realm-event notification sounds (Veteran/Adept/Seasonal encounters and
    /// the Alien Invasion). Each section is off by default.
    #[serde(default)]
    pub realm_events: RealmEventSounds,

    /// Dungeon chat-ping and FOV portal notification sounds. Off by default.
    #[serde(default)]
    pub dungeons: DungeonSounds,

    /// Enchantment notification sounds (tiered enchants and unique/awakened
    /// enchants) that play when a matching enchant appears in a loot bag. Both
    /// categories are off by default.
    #[serde(default)]
    pub enchantments: EnchantmentSounds,
}

fn default_event_volume() -> f32 {
    0.10
}

/// Default volume for enchantment notification categories (50%).
fn default_enchant_volume() -> f32 {
    0.50
}

/// Enchantment notification sounds. Two independent categories, each off by
/// default: tiered enchants (matched by family + minimum tier) and unique /
/// awakened enchants (matched by exact internal id).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnchantmentSounds {
    #[serde(default = "EnchantSection::default_tiered")]
    pub tiered: EnchantSection,
    #[serde(default = "EnchantSection::default_special")]
    pub special: EnchantSection,
}

impl Default for EnchantmentSounds {
    fn default() -> Self {
        Self {
            tiered: EnchantSection::default_tiered(),
            special: EnchantSection::default_special(),
        }
    }
}

/// One enchantment notification category. `entries` is the list of enchants
/// (or enchant families, for the tiered category) that notify; each plays the
/// category default sound unless it carries a custom sound.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnchantSection {
    /// Whether this category notifies at all. Off by default.
    #[serde(default)]
    pub enabled: bool,
    /// Volume (0.0-1.0) used for entries without an explicit override.
    #[serde(default = "default_enchant_volume")]
    pub default_volume: f32,
    /// Configured enchant entries.
    #[serde(default)]
    pub entries: Vec<EnchantEntry>,
}

impl EnchantSection {
    /// Tiered category default: seeded with a Loot Bonus (tier III and above)
    /// example, disabled.
    fn default_tiered() -> Self {
        Self {
            enabled: false,
            default_volume: default_enchant_volume(),
            entries: vec![EnchantEntry {
                key: "LOOT_BONUS".to_string(),
                name: "Loot Bonus".to_string(),
                tier: Some(3),
                volume: default_enchant_volume(),
                icon_id: 0,
            }],
        }
    }

    /// Unique/awakened category default: seeded with a Flurry of Blows example,
    /// disabled.
    fn default_special() -> Self {
        Self {
            enabled: false,
            default_volume: default_enchant_volume(),
            entries: vec![EnchantEntry {
                key: "Flurry of Blows".to_string(),
                name: "Flurry of Blows".to_string(),
                tier: None,
                volume: default_enchant_volume(),
                icon_id: 0,
            }],
        }
    }
}

impl Default for EnchantSection {
    fn default() -> Self {
        Self {
            enabled: false,
            default_volume: default_enchant_volume(),
            entries: Vec::new(),
        }
    }
}

/// One configured enchant notification entry. `key` is a stable internal
/// identity: a family key (e.g. `LOOT_BONUS`) for tiered entries, or an exact
/// internal id (e.g. `FLURRY_OF_BLOWS`) for unique/awakened entries. `tier` is
/// the minimum tier (1-4) for tiered entries and `None` for special entries.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnchantEntry {
    /// Stable match key (family key or internal id).
    pub key: String,
    /// Display name (cached for the settings list; matching uses `key`).
    #[serde(default)]
    pub name: String,
    /// Minimum tier (1-4) for tiered entries; `None` for special entries.
    #[serde(default)]
    pub tier: Option<u8>,
    /// Playback volume (0.0-1.0) for this entry.
    #[serde(default = "default_enchant_volume")]
    pub volume: f32,
    /// Representative enchant type id used only to render the row icon (not
    /// used for matching). Resolved lazily from assets in the settings UI.
    #[serde(default)]
    pub icon_id: u16,
}

/// Which dungeon event triggered a dungeon notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DungeonTriggerKind {
    Ping,
    Portal,
}

/// One selected dungeon in the Dungeons sound section.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DungeonSoundOverride {
    /// Canonical dungeon display name from the Character Stats catalog.
    #[serde(default)]
    pub dungeon: String,
    /// Playback volume (0.0-1.0) for this dungeon.
    #[serde(default = "default_event_volume")]
    pub volume: f32,
    /// Notify when another player pings this dungeon in chat.
    #[serde(default = "default_true")]
    pub ping: bool,
    /// Notify when this dungeon's portal appears in the player's FOV.
    #[serde(default = "default_true")]
    pub portal: bool,
}

/// Dungeon chat-ping / FOV-portal notification settings. Uses the same
/// None/All/Selected semantics as the realm-event sections; per-dungeon
/// `ping`/`portal` flags choose which trigger kinds are active.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DungeonSounds {
    #[serde(default)]
    pub mode: EventMode,
    #[serde(default = "default_event_volume")]
    pub default_volume: f32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overrides: Vec<DungeonSoundOverride>,
}

impl Default for DungeonSounds {
    fn default() -> Self {
        Self {
            mode: EventMode::None,
            default_volume: default_event_volume(),
            overrides: Vec::new(),
        }
    }
}

/// Configuration for the realm-event notification sounds.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RealmEventSounds {
    #[serde(default)]
    pub veteran: EventSection,
    #[serde(default)]
    pub adept: EventSection,
    #[serde(default)]
    pub seasonal: EventSection,
    #[serde(default)]
    pub alien: AlienSection,
}

/// How a catalog-backed realm-event section notifies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EventMode {
    /// No notifications for this category.
    #[default]
    None,
    /// Every encounter in the category notifies (default sound unless a boss
    /// has a custom sound/volume in `overrides`).
    All,
    /// Only the encounters listed in `overrides` notify (default sound unless
    /// that entry has a custom sound).
    Selected,
}

/// One catalog-backed realm-event section (Veteran/Adept/Seasonal). The `mode`
/// selects whether none, all, or only the listed encounters notify; listed
/// encounters play the section default sound at `default_volume` unless the
/// entry carries a custom sound/volume.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventSection {
    /// None / All / Selected. Defaults to None (silent).
    #[serde(default)]
    pub mode: EventMode,
    /// Volume (0.0-1.0) used for encounters without an explicit override.
    #[serde(default = "default_event_volume")]
    pub default_volume: f32,
    /// Per-boss entries: the selection whitelist in `Selected` mode, and
    /// optional customizations (custom volume and/or sound) in `All` mode.
    #[serde(default)]
    pub overrides: Vec<EventOverride>,
}

impl Default for EventSection {
    fn default() -> Self {
        Self {
            mode: EventMode::None,
            default_volume: default_event_volume(),
            overrides: Vec::new(),
        }
    }
}

/// A per-boss override within an [`EventSection`]. A custom sound file (if any)
/// is stored in `SoundSettings::custom_sounds` under the section's key scheme.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventOverride {
    /// Catalog boss object id this override applies to.
    pub boss_id: i32,
    /// Display name (cached for the settings list; matching uses `boss_id`).
    #[serde(default)]
    pub name: String,
    /// Playback volume (0.0-1.0) for this boss.
    #[serde(default = "default_event_volume")]
    pub volume: f32,
}

/// Alien Invasion section: three fixed rows (wave start / UFO / Calbrik), each
/// with its own volume and optional custom sound.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlienSection {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub wave: EventRow,
    #[serde(default)]
    pub ufo: EventRow,
    #[serde(default)]
    pub calbrik: EventRow,
}

impl Default for AlienSection {
    fn default() -> Self {
        Self {
            enabled: false,
            wave: EventRow::default(),
            ufo: EventRow::default(),
            calbrik: EventRow::default(),
        }
    }
}

/// A single fixed alien-invasion row: just a volume (custom sound lives in the
/// `custom_sounds` map under a fixed key).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventRow {
    #[serde(default = "default_event_volume")]
    pub volume: f32,
}

impl Default for EventRow {
    fn default() -> Self {
        Self {
            volume: default_event_volume(),
        }
    }
}

fn default_volume() -> f32 {
    0.5
}

impl Default for SoundSettings {
    fn default() -> Self {
        Self {
            volume: default_volume(),
            // Only white bag enabled by default
            whitebag: true,
            orangebag: false,
            redbag: false,
            bluebag: false,
            goldbag: false,
            eggbag: false,
            // Shiny loot bag notifications are opt-in
            shiny_whitebag: false,
            shiny_tealbag: false,
            shiny_goldbag: false,
            // Social sounds disabled by default (not yet implemented)
            keypop: false,
            // All key-pop difficulty tiers notify by default
            keypop_tiers: KeyPopTierFilter::default(),
            party: false,
            guild: false,
            pm: false,
            trade: false,
            banlist_check: false,
            watchlist_check: false,
            // Extra chat pings (IGN mention, custom trigger) are opt-in
            ign_mention: false,
            custom_chat: false,
            custom_chat_text: String::new(),
            custom_chat_alerts: Vec::new(),
            // Dimitus dungeon alert disabled by default
            dimitus_dungeon: false,
            // Bad-mod warning disabled by default
            bad_mod_warning: false,
            // No custom sounds by default
            custom_sounds: HashMap::new(),
            custom_sound_names: HashMap::new(),
            // No per-sound volume overrides by default (all play at 1.0 x master)
            sound_volumes: HashMap::new(),
            // Realm-event notifications all off by default
            realm_events: RealmEventSounds::default(),
            // Dungeon ping/portal notifications off by default
            dungeons: DungeonSounds::default(),
            // Enchantment notifications off by default (seeded examples)
            enchantments: EnchantmentSounds::default(),
        }
    }
}

impl SoundSettings {
    /// Per-sound playback volume (0.0-1.0) for a sound key, defaulting to full
    /// (1.0) when unset. Scales the master volume for that sound.
    pub fn sound_volume(&self, key: &str) -> f32 {
        self.sound_volumes
            .get(key)
            .copied()
            .unwrap_or(1.0)
            .clamp(0.0, 1.0)
    }

    /// Set the per-sound playback volume for a sound key.
    pub fn set_sound_volume(&mut self, key: &str, volume: f32) {
        self.sound_volumes
            .insert(key.to_string(), volume.clamp(0.0, 1.0));
    }

    /// Move the legacy single trigger word into `custom_chat_alerts` and align
    /// the master switch with the result: on when at least one alert exists,
    /// off when none do. Runs once when upgrading to settings v9.
    pub fn migrate_custom_chat_alerts(&mut self) {
        self.migrate_legacy_custom_chat_text();
        self.custom_chat = !self.custom_chat_alerts.is_empty();
    }

    /// Move the legacy single trigger word into `custom_chat_alerts` while
    /// leaving the master switch untouched.
    fn migrate_legacy_custom_chat_text(&mut self) {
        let legacy = crate::chat_ping::normalize_trigger_words(&self.custom_chat_text);
        if !legacy.is_empty() && self.custom_chat_alerts.is_empty() {
            self.custom_chat_alerts.push(ChatTriggerAlert {
                id: 0,
                words: legacy,
                name: String::new(),
            });
        }
        self.custom_chat_text.clear();
        self.custom_chat_alerts
            .truncate(crate::chat_ping::CUSTOM_CHAT_ALERTS_MAX);
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            version: SETTINGS_VERSION,
            compat_epoch: 0,
            window: WindowSettings::default(),
            loot: LootSettings::default(),
            loot_tracking: LootTrackingSettings::default(),
            chat: ChatSettings::default(),
            assets_stamp: None,
            account: AccountSettings::default(),
            treasury: TreasurySettings::default(),
            characters: CharactersSettings::default(),
            missions: MissionsSettings::default(),
            quests: QuestsSettings::default(),
            sound: SoundSettings::default(),
            live_feed: LiveFeedSettings::default(),
            appearance: AppearanceSettings::default(),
            party: PartySettings::default(),
            combat_history: CombatHistorySettings::default(),
            season: SeasonConfig::default(),
            widget_bar: WidgetBarSettings::default(),
            taskbar: TaskbarSettings::default(),
            trophy_hall: TrophyHallSettings::default(),
            overlays: OverlaySettings::default(),
        }
    }
}

impl Settings {
    /// Get the path to the settings file.
    pub fn settings_path() -> Option<PathBuf> {
        dirs::data_local_dir().map(|d| d.join("RealmHound").join("settings.json"))
    }

    /// Load settings from disk.
    ///
    /// Returns default settings if:
    /// - The settings file doesn't exist
    /// - The file cannot be read
    /// - The JSON is invalid/corrupted
    pub fn load() -> Self {
        Self::load_with_log(true)
    }

    /// Load settings without emitting the debug load-path line (for internal checks).
    pub fn load_quiet() -> Self {
        Self::load_with_log(false)
    }

    fn load_with_log(log_loaded: bool) -> Self {
        let Some(path) = Self::settings_path() else {
            tracing::warn!("[SETTINGS] Could not determine settings path, using defaults");
            return Self::default();
        };

        if !path.exists() {
            tracing::debug!("[SETTINGS] No settings file found, using defaults");
            return Self::default();
        }

        match std::fs::read_to_string(&path) {
            Ok(contents) => match Self::from_json(&contents) {
                Ok(settings) => {
                    if log_loaded {
                        tracing::debug!(
                            "[SETTINGS] Loaded settings from {}",
                            crate::logging::redact_path(&path)
                        );
                    }
                    settings
                }
                Err(SettingsLoadError::UnsupportedVersion {
                    found,
                    max_supported,
                }) => {
                    tracing::warn!(
                        "[SETTINGS] Settings version {} is newer than supported ({}); using defaults without modifying file",
                        found,
                        max_supported
                    );
                    Self::default()
                }
                Err(e) => {
                    tracing::warn!(
                        "[SETTINGS] Failed to parse settings file, backing up and using defaults: {}",
                        e
                    );
                    back_up_corrupt_file(&path);
                    Self::default()
                }
            },
            Err(e) => {
                tracing::warn!(
                    "[SETTINGS] Failed to read settings file, using defaults: {}",
                    e
                );
                Self::default()
            }
        }
    }

    /// Load settings from an explicit file path without ever relocating a
    /// corrupt document.
    ///
    /// Unlike [`Self::load`], this resolves no OS directory and never renames or
    /// replaces a corrupt file: a missing file yields defaults, a present but
    /// malformed file is an error left in place, and a valid file is migrated
    /// forward. Startup uses this so a corrupt document surfaces recovery and
    /// survives retries instead of being backed up before migration reads it.
    pub fn load_explicit(path: &Path) -> Result<Self, SettingsLoadError> {
        match std::fs::read_to_string(path) {
            Ok(contents) => Self::from_json(&contents),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(SettingsLoadError::Read(e)),
        }
    }

    /// Parse a settings document and apply forward migrations. Shared by
    /// [`Self::load`] and [`Self::load_explicit`]; neither relocates the source.
    fn from_json(contents: &str) -> Result<Self, SettingsLoadError> {
        let mut settings: Settings =
            serde_json::from_str(contents).map_err(SettingsLoadError::Parse)?;
        if settings.version > SETTINGS_VERSION {
            return Err(SettingsLoadError::UnsupportedVersion {
                found: settings.version,
                max_supported: SETTINGS_VERSION,
            });
        }
        settings.apply_load_migrations();
        Ok(settings)
    }

    /// Apply forward version migrations to a freshly parsed document.
    fn apply_load_migrations(&mut self) {
        self.loot_tracking.migrate_legacy();
        if self.version < 2 {
            self.live_feed.migrate_v2();
        }
        if self.version < 3 {
            self.live_feed.reconcile_reward_mods();
        }
        if self.version < 4 {
            // The key-pop difficulty filter used to gate both the sound and the
            // Live Feed entry. Carry the old shared filter onto the new Live
            // Feed-only copy so existing users keep their prior visibility.
            self.live_feed.key_pop_tiers = self.sound.keypop_tiers.clone();
        }
        if self.version < 5 {
            // Missions/quests the user has hidden should not appear in the Live
            // Feed Taskbar: turn their compass tracking off (without overriding
            // any explicit prior choice).
            for id in &self.missions.hidden {
                self.live_feed
                    .taskbar
                    .mission_overrides
                    .entry(*id)
                    .or_insert(false);
            }
            for id in &self.quests.hidden {
                self.live_feed
                    .taskbar
                    .quest_overrides
                    .entry(id.clone())
                    .or_insert(false);
            }
        }
        if self.version < 6 {
            // The Taskbar became a global element shown on every tab, so its
            // settings move out of Live Feed to the top level.
            self.taskbar = self.live_feed.taskbar.clone();
        }
        if self.version < 7 {
            // The mission/quest tracking toggles became master switches: on
            // shows every pill, off hides them all. Reset both to on and drop
            // the stale per-card overrides so every compass reads on.
            self.taskbar.track_missions = true;
            self.taskbar.track_quests = true;
            self.taskbar.mission_overrides.clear();
            self.taskbar.quest_overrides.clear();
        }
        if self.version < 8 {
            // The Nexus switch became a dropdown whose default is no marker at
            // all: carry the old boolean across as the `in nexus` text it appended.
            if self.live_feed.opened_in_nexus {
                self.live_feed.nexus_marker = NexusMarker::InNexus;
            }
        }
        if self.version < 9 {
            // 0.22.0's single custom-chat word becomes Alert 1, and the switch
            // follows whether any alerts ended up configured.
            self.sound.migrate_custom_chat_alerts();
        } else if !self.sound.custom_chat_text.is_empty() {
            // Legacy text is never serialized, so only an unsaved/manual edit
            // can reach here; migrate it without touching the switch state.
            self.sound.migrate_legacy_custom_chat_text();
        }
        self.version = SETTINGS_VERSION;
    }

    /// Save settings to disk.
    ///
    /// Errors are logged but don't crash the application.
    pub fn save(&self) {
        if let Err(e) = self.save_result() {
            tracing::error!("[SETTINGS] Failed to save settings: {}", e);
        }
    }

    /// Save settings to disk, returning the error so a relaunch can abort on failure.
    pub fn save_result(&self) -> Result<(), SettingsSaveError> {
        let path = Self::settings_path().ok_or(SettingsSaveError::NoPath)?;

        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(SettingsSaveError::Io)?;
        }

        // Preserve a higher compat_epoch stamped on disk by a background sweep.
        let preserved_epoch = read_on_disk_compat_epoch(&path);
        let json = if preserved_epoch > self.compat_epoch {
            let mut copy = self.clone();
            copy.compat_epoch = preserved_epoch;
            serde_json::to_string_pretty(&copy).map_err(SettingsSaveError::Serialize)?
        } else {
            serde_json::to_string_pretty(self).map_err(SettingsSaveError::Serialize)?
        };
        std::fs::write(&path, json).map_err(SettingsSaveError::Io)?;
        tracing::debug!(
            "[SETTINGS] Saved settings to {}",
            crate::logging::redact_path(&path)
        );
        Ok(())
    }

    /// Atomically save settings to `settings.json` under an explicit storage root.
    pub fn save_to_root(
        &self,
        root: &crate::storage::StorageRoot,
    ) -> Result<(), crate::storage::StorageError> {
        let preserved_epoch = root
            .ensure_no_links("settings.json")
            .ok()
            .map(|path| read_on_disk_compat_epoch(&path))
            .unwrap_or(0);
        if preserved_epoch > self.compat_epoch {
            let mut copy = self.clone();
            copy.compat_epoch = preserved_epoch;
            crate::storage::write_json_atomic(
                root,
                "settings.json",
                &copy,
                crate::storage::BackupPolicy::None,
            )
        } else {
            crate::storage::write_json_atomic(
                root,
                "settings.json",
                self,
                crate::storage::BackupPolicy::None,
            )
        }
    }
}

fn read_on_disk_compat_epoch(path: &Path) -> u32 {
    #[derive(Deserialize)]
    struct EpochOnly {
        #[serde(default)]
        compat_epoch: u32,
    }
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<EpochOnly>(&s).ok())
        .map_or(0, |e| e.compat_epoch)
}

/// Failure while persisting settings to disk.
#[derive(Debug, thiserror::Error)]
pub enum SettingsSaveError {
    /// The settings path could not be determined.
    #[error("could not determine settings path")]
    NoPath,
    /// Serializing settings to JSON failed.
    #[error("failed to serialize settings: {0}")]
    Serialize(#[source] serde_json::Error),
    /// Writing the settings file (or creating its directory) failed.
    #[error("failed to write settings file: {0}")]
    Io(#[source] std::io::Error),
}

#[cfg(test)]
mod tests {
    #[test]
    fn settings_path_matches_storage_root() {
        let root = crate::storage::StorageRoot::default_local().expect("storage root");
        assert_eq!(
            super::Settings::settings_path(),
            Some(root.path().join("settings.json"))
        );
    }
    use super::*;

    #[test]
    fn apply_live_season_end_populates_when_unset() {
        let mut c = SeasonConfig::default();
        assert!(c.apply_live_season_end(52, 1791277199, Some(1785761800)));
        assert_eq!(c.reset.year, 2026);
        assert_eq!(c.reset.month, 10);
        assert_eq!(c.reset.day, 6);
        assert_eq!(c.auto_season_id, 52);
        assert_eq!(c.auto_season_end_unix, 1791277199);
        assert_eq!(c.auto_season_start_unix, 1785761800);
    }

    #[test]
    fn apply_live_season_end_preserves_first_manual_value() {
        let mut c = SeasonConfig::default();
        c.reset = UtcResetTime {
            year: 2025,
            month: 1,
            day: 1,
            hour: 9,
            minute: 0,
        };
        // First-ever observation must not clobber a hand-entered date, but should
        // record provenance so a later rollover applies.
        assert!(c.apply_live_season_end(52, 1791277199, Some(1785761800)));
        assert_eq!(c.reset.year, 2025);
        assert_eq!(c.auto_season_id, 52);
        assert_eq!(c.auto_season_end_unix, 1791277199);
        assert_eq!(c.auto_season_start_unix, 1785761800);
    }

    #[test]
    fn apply_live_season_end_ignores_same_season_repeat_and_correction() {
        let mut c = SeasonConfig::default();
        assert!(c.apply_live_season_end(52, 1791277199, Some(1785761800)));
        // Same id again (even with a corrected timestamp) is a no-op.
        assert!(!c.apply_live_season_end(52, 1791277199, Some(1785761800)));
        assert!(!c.apply_live_season_end(52, 1791280000, Some(1785761800)));
        assert_eq!(c.auto_season_end_unix, 1791277199);
    }

    #[test]
    fn apply_live_season_end_applies_on_new_season() {
        let mut c = SeasonConfig::default();
        c.apply_live_season_end(52, 1791277199, Some(1785761800));
        // A genuine rollover (new id) refreshes the date even if one exists.
        assert!(c.apply_live_season_end(53, 1793000000, Some(1791277199)));
        assert_eq!(c.auto_season_id, 53);
        assert_eq!(c.auto_season_end_unix, 1793000000);
        assert_eq!(c.auto_season_start_unix, 1791277199);
    }

    #[test]
    fn apply_live_season_end_rejects_non_positive() {
        let mut c = SeasonConfig::default();
        assert!(!c.apply_live_season_end(52, 0, Some(1785761800)));
        assert!(!c.apply_live_season_end(52, -5, None));
        assert_eq!(c.auto_season_id, 0);
    }

    #[test]
    fn apply_live_season_start_moves_the_anchor_forward_only() {
        let mut c = SeasonConfig::default();
        assert!(c.apply_live_season_start(1791277199));
        assert!(!c.apply_live_season_start(1791277199), "unchanged start");
        assert!(!c.apply_live_season_start(0));
        // The stale pool timestamp of a previous cycle must not move it back.
        assert!(!c.apply_live_season_start(1785761800));
        assert_eq!(c.auto_season_start_unix, 1791277199);
    }

    #[test]
    fn apply_live_season_window_corrects_a_stale_auto_end() {
        let mut c = SeasonConfig::default();
        // `getClientSeasons` landed first, with an out-of-date end date.
        assert!(c.apply_live_season_end(55, 1796119199, Some(1785761800)));
        // The authoritative endpoint corrects it and fixes the start anchor.
        assert!(c.apply_live_season_window(1791277199, 1793000000));
        assert_eq!(c.auto_season_end_unix, 1793000000);
        assert_eq!(c.auto_season_start_unix, 1791277199);
        assert!(
            !c.apply_live_season_window(1791277199, 1793000000),
            "unchanged"
        );
        // A later correction of the same season is accepted here, unlike the
        // mission payload's id-keyed date.
        assert!(c.apply_live_season_window(1791277199, 1794804000));
        assert_eq!(c.auto_season_end_unix, 1794804000);
        assert_eq!(c.auto_season_id, 55, "the season id stays as recorded");
        // Both ends are required, and the order has to make sense.
        assert!(!c.apply_live_season_window(1791277199, 0));
        assert!(!c.apply_live_season_window(1794804000, 1791277199));
        assert_eq!(c.auto_season_end_unix, 1794804000);
    }

    #[test]
    fn apply_live_season_window_keeps_a_hand_entered_date_on_first_sight() {
        let mut c = SeasonConfig::default();
        c.reset = UtcResetTime {
            year: 2025,
            month: 1,
            day: 1,
            hour: 9,
            minute: 0,
        };
        assert!(c.apply_live_season_window(1791277199, 1794804000));
        assert_eq!(
            c.auto_season_end_unix, 1794804000,
            "the window is recorded as provenance"
        );
        assert_eq!(
            (c.reset.year, c.reset.month, c.reset.day),
            (2025, 1, 1),
            "the date the user entered by hand is kept"
        );
    }

    #[test]
    fn apply_live_season_end_keeps_the_exact_start_over_the_pool_timestamp() {
        let mut c = SeasonConfig::default();
        assert!(c.apply_live_season_start(1791277199));
        // The rollover reports the new season id but still the old pool start.
        assert!(c.apply_live_season_end(55, 1796119199, Some(1785761800)));
        assert_eq!(c.auto_season_id, 55);
        assert_eq!(c.auto_season_start_unix, 1791277199);
    }

    #[test]
    fn apply_live_battlepass_window_records_and_dedups() {
        let mut c = SeasonConfig::default();
        assert!(c.apply_live_battlepass_window(1791277201, 1793698800));
        assert!(!c.apply_live_battlepass_window(1791277201, 1793698800));
        // A window needs both ends, in order.
        assert!(!c.apply_live_battlepass_window(0, 1793698800));
        assert!(!c.apply_live_battlepass_window(1793698800, 1791277201));
        assert_eq!(c.auto_bp_start_unix, 1791277201);
        assert_eq!(c.auto_bp_end_unix, 1793698800);
        // A later battlepass replaces the window.
        assert!(c.apply_live_battlepass_window(1793698801, 1796119199));
        assert_eq!(c.auto_bp_end_unix, 1796119199);
    }

    #[test]
    fn combat_history_tracks_every_boss_group_by_default() {
        // Each group defaults to true and track_mut/tracks stay wired (TreasureCrate added later).
        let mut s = CombatHistorySettings::default();
        for g in crate::assets::BossGroup::ALL {
            assert!(s.tracks(g), "{:?} should default to tracked", g);
            *s.track_mut(g) = false;
            assert!(!s.tracks(g), "{:?} toggle not reflected", g);
        }
        assert!(!s.track_treasure_crates);
    }

    #[test]
    fn realm_event_sounds_default_off_and_survive_missing_json() {
        // Defaults: every section off (None mode), per-event/section volumes at 10%.
        let d = SoundSettings::default();
        assert_eq!(d.realm_events.veteran.mode, EventMode::None);
        assert_eq!(d.realm_events.adept.mode, EventMode::None);
        assert_eq!(d.realm_events.seasonal.mode, EventMode::None);
        assert!(!d.realm_events.alien.enabled);
        assert_eq!(d.realm_events.veteran.default_volume, 0.10);
        assert_eq!(d.realm_events.alien.wave.volume, 0.10);

        // Back-compat: older configs without a `realm_events` block still load.
        let legacy = r#"{ "volume": 0.5, "whitebag": true }"#;
        let parsed: SoundSettings = serde_json::from_str(legacy).unwrap();
        assert_eq!(parsed.realm_events.veteran.mode, EventMode::None);
        assert!(parsed.realm_events.veteran.overrides.is_empty());

        // Round-trip with overrides preserves the data.
        let mut s = SoundSettings::default();
        s.realm_events.veteran.mode = EventMode::Selected;
        s.realm_events.veteran.overrides.push(EventOverride {
            boss_id: 22146,
            name: "Lost Sentry".into(),
            volume: 0.8,
        });
        let json = serde_json::to_string(&s).unwrap();
        let back: SoundSettings = serde_json::from_str(&json).unwrap();
        assert_eq!(back.realm_events.veteran.mode, EventMode::Selected);
        assert_eq!(back.realm_events.veteran.overrides.len(), 1);
        assert_eq!(back.realm_events.veteran.overrides[0].boss_id, 22146);
        assert_eq!(back.realm_events.veteran.overrides[0].volume, 0.8);
    }

    #[test]
    fn dungeon_sounds_default_off_and_round_trip() {
        let d = SoundSettings::default();
        assert_eq!(d.dungeons.mode, EventMode::None);
        assert_eq!(d.dungeons.default_volume, 0.10);
        assert!(d.dungeons.overrides.is_empty());

        let parsed: SoundSettings = serde_json::from_str(r#"{ "volume": 0.5 }"#).unwrap();
        assert_eq!(parsed.dungeons.mode, EventMode::None);

        let mut s = SoundSettings::default();
        s.dungeons.mode = EventMode::Selected;
        s.dungeons.default_volume = 0.4;
        s.dungeons.overrides.push(DungeonSoundOverride {
            dungeon: "Woodland Labyrinth".into(),
            volume: 0.8,
            ping: true,
            portal: false,
        });
        let back: SoundSettings =
            serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back.dungeons.mode, EventMode::Selected);
        assert_eq!(back.dungeons.default_volume, 0.4);
        assert_eq!(back.dungeons.overrides.len(), 1);
        assert_eq!(back.dungeons.overrides[0].dungeon, "Woodland Labyrinth");
        assert!(back.dungeons.overrides[0].ping);
        assert!(!back.dungeons.overrides[0].portal);
    }

    #[test]
    fn live_combat_overlay_loads_pre_rename_keys_and_caps_rows() {
        let legacy = r#"{
            "dps": { "visible": true, "locked": true, "width": 400.0, "height": 300.0 },
            "loot": { "visible": false, "width": 320.0, "height": 180.0 },
            "dps_follow_me": false,
            "dps_rows": 60.0
        }"#;
        let parsed: OverlaySettings = serde_json::from_str(legacy).unwrap();
        assert!(parsed.live_combat.visible && parsed.live_combat.locked);
        assert_eq!(parsed.live_combat.width, 400.0);
        assert!(!parsed.live_combat_follow_me);
        assert_eq!(parsed.max_rows(), 25, "rows saved under the old 85 cap");
    }

    #[test]
    fn quest_mark_and_header_modes_default_and_round_trip() {
        let d = QuestsSettings::default();
        assert_eq!(d.mark_progress, QuestMarkProgressMode::Both);
        assert_eq!(d.header_chest, QuestChestHeaderMode::Any);

        // Configs saved before these options existed still load with defaults.
        let legacy = r#"{ "collapsed": [1], "hide_names": true }"#;
        let parsed: QuestsSettings = serde_json::from_str(legacy).unwrap();
        assert_eq!(parsed.mark_progress, QuestMarkProgressMode::Both);
        assert_eq!(parsed.header_chest, QuestChestHeaderMode::Any);

        let mut s = QuestsSettings::default();
        s.mark_progress = QuestMarkProgressMode::Regular;
        s.header_chest = QuestChestHeaderMode::Combined;
        let back: QuestsSettings =
            serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back.mark_progress, QuestMarkProgressMode::Regular);
        assert_eq!(back.header_chest, QuestChestHeaderMode::Combined);
    }

    #[test]
    fn chat_ping_sounds_default_off_and_survive_missing_json() {
        // Both extra chat pings are opt-in and start with no alerts.
        let d = SoundSettings::default();
        assert!(!d.ign_mention);
        assert!(!d.custom_chat);
        assert!(d.custom_chat_text.is_empty());
        assert!(d.custom_chat_alerts.is_empty());

        // Back-compat: configs saved before these options existed still load.
        let legacy = r#"{ "volume": 0.5, "whitebag": true, "pm": true, "guild": true }"#;
        let parsed: SoundSettings = serde_json::from_str(legacy).unwrap();
        assert!(parsed.pm && parsed.guild);
        assert!(!parsed.ign_mention);
        assert!(!parsed.custom_chat);
        assert!(parsed.custom_chat_text.is_empty());
        assert!(parsed.custom_chat_alerts.is_empty());

        // Round-trip preserves both toggles and the configured alerts.
        let mut s = SoundSettings::default();
        s.ign_mention = true;
        s.custom_chat = true;
        s.custom_chat_alerts.push(ChatTriggerAlert {
            id: 0,
            words: "abyss, abby".into(),
            name: "Abyss".into(),
        });
        let back: SoundSettings =
            serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert!(back.ign_mention && back.custom_chat);
        assert_eq!(back.custom_chat_alerts.len(), 1);
        assert_eq!(back.custom_chat_alerts[0].words, "abyss, abby");
        assert_eq!(back.custom_chat_alerts[0].name, "Abyss");
    }

    #[test]
    fn legacy_single_trigger_migrates_to_an_alert() {
        let mut s = SoundSettings::default();
        s.custom_chat_text = " abyss, ABYSS, abby ".into();
        s.migrate_custom_chat_alerts();

        assert_eq!(s.custom_chat_alerts.len(), 1);
        assert_eq!(s.custom_chat_alerts[0].id, 0);
        assert_eq!(s.custom_chat_alerts[0].words, "abyss, abby");
        assert!(s.custom_chat);
        assert!(s.custom_chat_text.is_empty());

        let json = serde_json::to_string(&s).unwrap();
        assert!(!json.contains("custom_chat_text"));
        assert!(json.contains("custom_chat_alerts"));
    }

    #[test]
    fn chat_trigger_alert_sound_keys_are_stable() {
        assert_eq!(
            ChatTriggerAlert {
                id: 0,
                words: String::new(),
                name: String::new(),
            }
            .sound_key(),
            "custom_chat"
        );
        assert_eq!(
            ChatTriggerAlert {
                id: 3,
                words: String::new(),
                name: String::new(),
            }
            .sound_key(),
            "custom_chat_3"
        );
    }

    #[test]
    fn loading_settings_migrates_the_legacy_trigger() {
        let json = r#"{"sound":{"custom_chat":true,"custom_chat_text":"abyss, abby"}}"#;
        let settings = Settings::from_json(json).unwrap();
        assert_eq!(settings.sound.custom_chat_alerts.len(), 1);
        assert_eq!(settings.sound.custom_chat_alerts[0].words, "abyss, abby");
        assert!(settings.sound.custom_chat_text.is_empty());
    }

    #[test]
    fn v9_migration_enables_custom_chat_for_migrated_words() {
        let json =
            r#"{"version":8,"sound":{"custom_chat":false,"custom_chat_text":"abyss, abby"}}"#;
        let settings = Settings::from_json(json).unwrap();
        assert_eq!(settings.sound.custom_chat_alerts.len(), 1);
        assert_eq!(settings.sound.custom_chat_alerts[0].words, "abyss, abby");
        assert!(settings.sound.custom_chat);
        assert!(settings.sound.custom_chat_text.is_empty());
        assert_eq!(settings.version, SETTINGS_VERSION);
    }

    #[test]
    fn v9_migration_leaves_custom_chat_off_without_alerts() {
        let json = r#"{"version":8,"sound":{"custom_chat":true}}"#;
        let settings = Settings::from_json(json).unwrap();
        assert!(settings.sound.custom_chat_alerts.is_empty());
        assert!(!settings.sound.custom_chat);
    }

    #[test]
    fn v9_migration_enables_custom_chat_when_alerts_already_exist() {
        let json = r#"{"version":8,"sound":{"custom_chat":false,"custom_chat_alerts":[{"id":3,"words":"abyss","name":"Abyss"}]}}"#;
        let settings = Settings::from_json(json).unwrap();
        assert_eq!(settings.sound.custom_chat_alerts.len(), 1);
        assert!(settings.sound.custom_chat);
    }

    #[test]
    fn current_settings_keep_an_explicit_custom_chat_off_choice() {
        let json = r#"{"version":9,"sound":{"custom_chat":false,"custom_chat_alerts":[{"id":3,"words":"abyss","name":"Abyss"}]}}"#;
        let settings = Settings::from_json(json).unwrap();
        assert_eq!(settings.sound.custom_chat_alerts.len(), 1);
        assert!(!settings.sound.custom_chat);
    }

    #[test]
    fn shiny_bag_sounds_default_off_and_survive_missing_json() {
        // All three shiny loot notifications are opt-in.
        let d = SoundSettings::default();
        assert!(!d.shiny_whitebag && !d.shiny_tealbag && !d.shiny_goldbag);

        // Back-compat: configs saved before these options existed still load.
        let legacy = r#"{ "volume": 0.5, "whitebag": true }"#;
        let parsed: SoundSettings = serde_json::from_str(legacy).unwrap();
        assert!(parsed.whitebag);
        assert!(!parsed.shiny_whitebag && !parsed.shiny_tealbag && !parsed.shiny_goldbag);

        // Round-trip preserves the toggles.
        let mut s = SoundSettings::default();
        s.shiny_whitebag = true;
        s.shiny_tealbag = true;
        s.shiny_goldbag = true;
        let back: SoundSettings =
            serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert!(back.shiny_whitebag && back.shiny_tealbag && back.shiny_goldbag);
    }

    #[test]
    fn test_default_settings() {
        let settings = Settings::default();
        assert_eq!(settings.version, SETTINGS_VERSION);
        assert_eq!(settings.window.width, 1280.0);
        assert_eq!(settings.window.height, 720.0);
        assert!(!settings.window.maximized);
        assert_eq!(settings.loot.min_bag_tier, 0);
        assert!(settings.chat.show_public);
        assert!(settings.chat.show_whisper);
        assert!(settings.chat.show_guild);
        assert!(settings.chat.show_party);
    }

    #[test]
    fn test_loot_default_all_visible() {
        let loot = LootSettings::default();
        for tier in 0..=7 {
            assert!(loot.visible_bags.get(&tier).copied().unwrap_or(false));
        }
    }

    #[test]
    fn test_loot_tracking_defaults() {
        let tracking = LootTrackingSettings::default();
        // Bag types: high-tier ON, low-tier OFF
        assert!(tracking.track_white);
        assert!(tracking.track_orange);
        assert!(tracking.track_red);
        assert!(tracking.track_gold);
        assert!(tracking.track_blue);
        assert!(!tracking.track_egg);
        assert!(!tracking.track_teal);
        assert!(!tracking.track_purple);
        assert!(!tracking.track_pink);
        assert!(!tracking.track_soulbound);
        assert!(!tracking.track_brown);
        // Content filters: all ON
        assert!(tracking.track_shiny);
        assert!(tracking.track_loot_enchants);
        assert!(tracking.track_unique_enchants);
        assert!(tracking.track_awakened_enchants);
        assert!(tracking.track_legendary_plus);
        assert!(tracking.track_ut_items);
        assert!(tracking.track_potions);
        assert!(tracking.track_marks);
        assert!(tracking.track_tiered_items);
        assert_eq!(tracking.min_tiered_tier, 10);
    }

    #[test]
    fn live_feed_thanks_messages_have_shipped_defaults() {
        let lf = LiveFeedSettings::default();
        assert_eq!(lf.key_pop_thanks, "Thanks [Name] for the key!");
        assert_eq!(lf.area_unlock_inc_thanks, "Thanks [Name] for the inc!");
        assert_eq!(lf.area_unlock_vial_thanks, "Thanks [Name] for the vial!");
        assert_eq!(
            lf.area_unlock_runes_thanks,
            "Thanks [Names] for the [Rune]!"
        );
        assert!(!lf.auto_clipboard_area_unlock_thanks);
    }

    #[test]
    fn live_feed_thanks_messages_fill_from_missing_json_fields() {
        let lf: LiveFeedSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(lf.key_pop_thanks, crate::thanks::DEFAULT_KEY_POP);
        assert_eq!(lf.area_unlock_runes_thanks, crate::thanks::DEFAULT_RUNES);
        assert!(!lf.auto_clipboard_area_unlock_thanks);
    }

    #[test]
    fn migrate_v2_copies_legacy_callout_fields() {
        let mut lf = LiveFeedSettings {
            join_position: JoinPosition::Beginning,
            include_percent_sign: false,
            event_call_mode: EventCallMode::ShortNamePlusUpcoming,
            reward_label_style: RewardLabelStyle::Words,
            disable_dimitus_callout: true,
            ..LiveFeedSettings::default()
        };
        lf.migrate_v2();
        assert_eq!(lf.dungeon_join_position, JoinPosition::Beginning);
        assert!(!lf.callout_percent);
        assert!(lf.event_add_upcoming);
        assert_eq!(lf.loot_label, LootLabel::Loot);
        assert_eq!(lf.dust_label, DustLabel::Dust);
        let dimitus = lf.reward_mods.iter().find(|e| e.id == "DIMITUS").unwrap();
        assert!(
            !dimitus.enabled,
            "disabled Dimitus toggle migrates to the preset"
        );
    }

    #[test]
    fn migrate_v2_enables_dimitus_when_legacy_callout_was_on() {
        let mut lf = LiveFeedSettings {
            disable_dimitus_callout: false,
            ..LiveFeedSettings::default()
        };
        // Default seeds Dimitus OFF; migration re-enables it for users who kept
        // the legacy Dimitus callout on.
        assert!(
            !lf.reward_mods
                .iter()
                .find(|e| e.id == "DIMITUS")
                .unwrap()
                .enabled
        );
        lf.migrate_v2();
        assert!(
            lf.reward_mods
                .iter()
                .find(|e| e.id == "DIMITUS")
                .unwrap()
                .enabled
        );
    }

    #[test]
    fn v1_settings_file_migrates_reward_mods_and_percent() {
        // A minimal v1 file: no v2 callout fields present. Loading via serde
        // yields defaults; the load-path migration then copies legacy values.
        let old_json = r#"{
            "version": 1,
            "live_feed": { "include_percent_sign": true, "join_position": "End" }
        }"#;
        let mut loaded: Settings = serde_json::from_str(old_json).unwrap();
        assert_eq!(loaded.version, 1);
        // Simulate the load()-path migration.
        if loaded.version < 2 {
            loaded.live_feed.migrate_v2();
        }
        // Reward mods are seeded from defaults for a file that lacked them.
        assert!(!loaded.live_feed.reward_mods.is_empty());
        assert!(loaded
            .live_feed
            .reward_mods
            .iter()
            .any(|e| e.id == "GENEROUS" && e.short == "generous"));
        // Percent sign migrates onto the new callout_percent flag.
        assert!(loaded.live_feed.callout_percent);
    }

    #[test]
    fn callout_extras_default_on_files_that_lack_them() {
        // A file written before the callout options existed: every new field
        // takes its shipped default rather than failing to load.
        let old_json = r#"{
            "version": 7,
            "live_feed": { "loot_label": "Lb", "dust_label": "Db" }
        }"#;
        let loaded: Settings = serde_json::from_str(old_json).unwrap();
        let lf = &loaded.live_feed;
        assert_eq!(lf.loot_threshold, 5);
        assert_eq!(lf.dust_threshold, 10);
        assert_eq!(lf.xp_threshold, 10);
        assert!(
            lf.call_event_mods,
            "event preset mods are called by default"
        );
        assert!(lf.learn_event_mods, "runs are learned from by default");
        assert_eq!(lf.learn_event_mods_runs, 3);
        assert_eq!(lf.realm_status, RealmStatusMode::None);
        assert_eq!(lf.realm_status_threshold, 33);
        assert!(
            lf.nexus_marker == NexusMarker::None,
            "dungeons opened in the nexus carry no marker by default"
        );
        assert!(
            !lf.auto_clipboard_dungeon_calls,
            "auto clipboard is off by default"
        );
        // The name-less dungeon style round-trips.
        let json = serde_json::to_string(&DungeonNameStyle::None).unwrap();
        assert_eq!(json, "\"None\"");
        assert_eq!(
            serde_json::from_str::<DungeonNameStyle>(&json).unwrap(),
            DungeonNameStyle::None
        );
    }

    #[test]
    fn v5_migration_disables_taskbar_tracking_for_hidden() {
        // Hidden missions/quests must have their Taskbar tracking turned off,
        // without clobbering an explicit prior choice.
        let mut s = Settings::default();
        s.version = 4;
        s.missions.hidden = vec![10, 20];
        s.quests.hidden = vec!["qA".to_string(), "qB".to_string()];
        // Pretend the user had explicitly re-enabled tracking on mission 20.
        s.live_feed.taskbar.mission_overrides.insert(20, true);

        // Simulate the load()-path v5 migration.
        if s.version < 5 {
            for id in &s.missions.hidden {
                s.live_feed
                    .taskbar
                    .mission_overrides
                    .entry(*id)
                    .or_insert(false);
            }
            for id in &s.quests.hidden {
                s.live_feed
                    .taskbar
                    .quest_overrides
                    .entry(id.clone())
                    .or_insert(false);
            }
        }

        assert!(!s.live_feed.taskbar.mission_tracked(10));
        assert!(
            s.live_feed.taskbar.mission_tracked(20),
            "explicit choice preserved"
        );
        assert!(!s.live_feed.taskbar.quest_tracked("qA"));
        assert!(!s.live_feed.taskbar.quest_tracked("qB"));
    }

    #[test]
    fn v6_migration_promotes_taskbar_to_top_level() {
        // A pre-v6 file kept Taskbar settings under live_feed; the v6 migration
        // lifts them to the top-level field the app now reads.
        let mut s = Settings::default();
        s.version = 5;
        s.live_feed.taskbar.show_all_choice_options = false;
        s.live_feed.taskbar.mission_overrides.insert(42, true);

        // Simulate the load()-path v6 migration.
        if s.version < 6 {
            s.taskbar = s.live_feed.taskbar.clone();
        }

        assert!(!s.taskbar.show_all_choice_options);
        assert!(s.taskbar.mission_tracked(42));
    }

    #[test]
    fn v7_migration_resets_taskbar_tracking_to_on() {
        // The tracking toggles became master switches; the v7 migration turns
        // both back on and drops the stale per-card overrides so every compass
        // reads on after the update.
        let mut s = Settings::default();
        s.version = 6;
        s.taskbar.track_missions = false;
        s.taskbar.track_quests = false;
        s.taskbar.mission_overrides.insert(7, false);
        s.taskbar.quest_overrides.insert("qX".to_string(), false);

        // Simulate the load()-path v7 migration.
        if s.version < 7 {
            s.taskbar.track_missions = true;
            s.taskbar.track_quests = true;
            s.taskbar.mission_overrides.clear();
            s.taskbar.quest_overrides.clear();
        }

        assert!(s.taskbar.track_missions);
        assert!(s.taskbar.track_quests);
        assert!(
            s.taskbar.mission_tracked(7),
            "override cleared, inherits on"
        );
        assert!(
            s.taskbar.quest_tracked("qX"),
            "override cleared, inherits on"
        );
    }

    #[test]
    fn v8_migration_carries_the_nexus_switch_into_the_dropdown() {
        // Files written before the dropdown store a boolean, where "on" meant the
        // `in nex` text. Loading one keeps that choice as `in nexus`, and the next
        // save writes only the new field.
        let legacy = r#"{ "version": 7, "live_feed": { "opened_in_nexus": true } }"#;
        let loaded = Settings::from_json(legacy).expect("legacy settings parse");
        assert_eq!(loaded.live_feed.nexus_marker, NexusMarker::InNexus);
        assert_eq!(loaded.version, SETTINGS_VERSION);

        let off = r#"{ "version": 7, "live_feed": { "opened_in_nexus": false } }"#;
        assert_eq!(
            Settings::from_json(off).unwrap().live_feed.nexus_marker,
            NexusMarker::None
        );

        let saved = serde_json::to_string(&loaded).unwrap();
        assert!(
            !saved.contains("opened_in_nexus"),
            "the deprecated boolean must not be written back: {saved}"
        );
        assert!(saved.contains("\"nexus_marker\":\"InNexus\""), "{saved}");
    }

    #[test]
    fn nexus_marker_options_name_the_nexus() {
        assert_eq!(NexusMarker::None.text(), None);
        assert_eq!(NexusMarker::Nex.text(), Some("nex"));
        assert_eq!(NexusMarker::InNexus.text(), Some("in nexus"));
    }

    #[test]
    fn reconcile_appends_missing_reward_mods_before_dimitus() {
        // Simulate a v2 user whose saved list predates the new unique mods and
        // customized Generous. Only Generous + Dimitus present.
        let mut lf = LiveFeedSettings::default();
        lf.reward_mods = vec![
            RewardModEntry {
                id: "GENEROUS".to_string(),
                name: "Generous".to_string(),
                short: "gen".to_string(),
                enabled: true,
            },
            RewardModEntry {
                id: "DIMITUS".to_string(),
                name: "Dimitus".to_string(),
                short: "dimitus".to_string(),
                enabled: true,
            },
        ];
        lf.reconcile_reward_mods();

        // New mods are added, existing customization preserved, Dimitus stays last.
        let gen = lf.reward_mods.iter().find(|e| e.id == "GENEROUS").unwrap();
        assert_eq!(gen.short, "gen", "existing customization must be preserved");
        assert!(lf
            .reward_mods
            .iter()
            .any(|e| e.id == "SYNDICATE" && e.short == "synd"));
        assert!(lf.reward_mods.iter().any(|e| e.id == "SHATTERSACCEL"));
        assert_eq!(lf.reward_mods.last().unwrap().id, "DIMITUS");

        // Canonical order: a migrated config matches a fresh one, so `synd`
        // precedes `generous` just like a default install.
        let synd_pos = lf
            .reward_mods
            .iter()
            .position(|e| e.id == "SYNDICATE")
            .unwrap();
        let gen_pos = lf
            .reward_mods
            .iter()
            .position(|e| e.id == "GENEROUS")
            .unwrap();
        assert!(
            synd_pos < gen_pos,
            "synd must precede generous after migration"
        );
        let default_ids: Vec<String> = default_reward_mods().into_iter().map(|e| e.id).collect();
        let got_ids: Vec<String> = lf.reward_mods.iter().map(|e| e.id.clone()).collect();
        assert_eq!(
            got_ids, default_ids,
            "migrated order must match fresh defaults"
        );

        // Idempotent: a second pass adds nothing.
        let len = lf.reward_mods.len();
        lf.reconcile_reward_mods();
        assert_eq!(lf.reward_mods.len(), len);
    }

    #[test]
    fn reconcile_preserves_custom_user_entries() {
        let mut lf = LiveFeedSettings::default();
        lf.reward_mods = vec![
            RewardModEntry {
                id: "MYCUSTOMMOD".to_string(),
                name: "My Custom".to_string(),
                short: "custom".to_string(),
                enabled: true,
            },
            RewardModEntry {
                id: "DIMITUS".to_string(),
                name: "Dimitus".to_string(),
                short: "dimitus".to_string(),
                enabled: false,
            },
        ];
        lf.reconcile_reward_mods();

        // Unknown user id survives, placed just before the trailing Dimitus.
        let custom_pos = lf
            .reward_mods
            .iter()
            .position(|e| e.id == "MYCUSTOMMOD")
            .unwrap();
        assert_eq!(custom_pos, lf.reward_mods.len() - 2);
        assert_eq!(lf.reward_mods.last().unwrap().id, "DIMITUS");
        assert!(
            !lf.reward_mods.last().unwrap().enabled,
            "Dimitus customization preserved"
        );
    }

    #[test]
    fn test_serialization_roundtrip() {
        let settings = Settings::default();
        let json = serde_json::to_string_pretty(&settings).unwrap();
        let loaded: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.version, settings.version);
        assert_eq!(loaded.window.width, settings.window.width);
        assert_eq!(
            loaded.loot_tracking.track_white,
            settings.loot_tracking.track_white
        );
        assert_eq!(
            loaded.loot_tracking.track_loot_enchants,
            settings.loot_tracking.track_loot_enchants
        );
        assert_eq!(
            loaded.loot_tracking.track_potions,
            settings.loot_tracking.track_potions
        );
        assert_eq!(
            loaded.loot_tracking.min_tiered_tier,
            settings.loot_tracking.min_tiered_tier
        );
    }

    #[test]
    fn test_backward_compatibility_missing_loot_tracking() {
        // Simulate old settings file without loot_tracking field
        let old_json = r#"{
            "version": 1,
            "window": { "width": 1280.0, "height": 720.0, "maximized": false },
            "loot": { "min_bag_tier": 0, "visible_bags": {} },
            "chat": { "show_public": true, "show_whisper": true, "show_guild": true, "show_party": true }
        }"#;

        let loaded: Settings = serde_json::from_str(old_json).unwrap();
        // Should get defaults for missing loot_tracking
        assert!(loaded.loot_tracking.track_white);
        assert!(loaded.loot_tracking.track_orange);
        assert!(!loaded.loot_tracking.track_brown);
        assert!(loaded.loot_tracking.track_loot_enchants);
        assert!(loaded.loot_tracking.track_unique_enchants);
        assert!(loaded.loot_tracking.track_awakened_enchants);
        assert!(loaded.loot_tracking.track_legendary_plus);
        assert!(loaded.loot_tracking.track_ut_items);
        assert!(loaded.loot_tracking.track_potions);
        assert!(loaded.loot_tracking.track_marks);
        assert!(loaded.loot_tracking.track_tiered_items);
        assert_eq!(loaded.loot_tracking.min_tiered_tier, 10);
        // Should get None for missing assets_stamp
        assert!(loaded.assets_stamp.is_none());
    }

    #[test]
    fn test_assets_stamp_roundtrip() {
        let mut settings = Settings::default();
        assert!(settings.assets_stamp.is_none());

        settings.assets_stamp = Some(1738800000);
        let json = serde_json::to_string_pretty(&settings).unwrap();
        let loaded: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.assets_stamp, Some(1738800000));
    }

    #[test]
    fn test_backward_compatibility_old_loot_tracking_format() {
        // Simulate old settings with only the legacy track_special_enchants field
        let old_json = r#"{
            "version": 1,
            "window": { "width": 1280.0, "height": 720.0, "maximized": false },
            "loot": { "min_bag_tier": 0, "visible_bags": {} },
            "loot_tracking": {
                "track_special_enchants": true,
                "track_legendary_plus": false,
                "track_ut_items": true
            },
            "chat": { "show_public": true, "show_whisper": true, "show_guild": true, "show_party": true }
        }"#;

        let loaded: Settings = serde_json::from_str(old_json).unwrap();
        // Old fields preserved
        assert!(!loaded.loot_tracking.track_legendary_plus);
        assert!(loaded.loot_tracking.track_ut_items);
        // New fields get defaults
        assert!(loaded.loot_tracking.track_white);
        assert!(!loaded.loot_tracking.track_brown);
        assert!(loaded.loot_tracking.track_loot_enchants);
        assert!(loaded.loot_tracking.track_unique_enchants);
        assert!(loaded.loot_tracking.track_awakened_enchants);
        assert!(loaded.loot_tracking.track_potions);
        assert!(loaded.loot_tracking.track_marks);
        assert!(loaded.loot_tracking.track_tiered_items);
        assert_eq!(loaded.loot_tracking.min_tiered_tier, 10);
    }

    #[test]
    fn test_loot_tracking_legacy_field_not_serialized() {
        // The legacy track_special_enchants field should not be written to new settings
        let settings = LootTrackingSettings::default();
        let json = serde_json::to_string(&settings).unwrap();
        assert!(!json.contains("track_special_enchants"));
    }

    #[test]
    fn test_loot_tracking_migrate_legacy_enchants_disabled() {
        // Old settings with track_special_enchants: false should disable all enchant sub-settings
        let old_json = r#"{
            "version": 1,
            "loot_tracking": {
                "track_special_enchants": false,
                "track_legendary_plus": true,
                "track_ut_items": true
            }
        }"#;

        let mut loaded: Settings = serde_json::from_str(old_json).unwrap();
        loaded.loot_tracking.migrate_legacy();
        assert!(!loaded.loot_tracking.track_loot_enchants);
        assert!(!loaded.loot_tracking.track_unique_enchants);
        assert!(!loaded.loot_tracking.track_awakened_enchants);
        // Other settings unaffected
        assert!(loaded.loot_tracking.track_legendary_plus);
        assert!(loaded.loot_tracking.track_ut_items);
    }

    #[test]
    fn test_loot_tracking_migrate_legacy_enchants_enabled() {
        // Old settings with track_special_enchants: true should not change new defaults
        let old_json = r#"{
            "version": 1,
            "loot_tracking": {
                "track_special_enchants": true,
                "track_legendary_plus": true,
                "track_ut_items": true
            }
        }"#;

        let mut loaded: Settings = serde_json::from_str(old_json).unwrap();
        loaded.loot_tracking.migrate_legacy();
        assert!(loaded.loot_tracking.track_loot_enchants);
        assert!(loaded.loot_tracking.track_unique_enchants);
        assert!(loaded.loot_tracking.track_awakened_enchants);
    }

    #[test]
    fn test_backward_compatibility_missing_live_feed() {
        // Simulate old settings file without the live_feed field.
        let old_json = r#"{
            "version": 1,
            "window": { "width": 1280.0, "height": 720.0, "maximized": false },
            "loot": { "min_bag_tier": 0, "visible_bags": {} },
            "chat": { "show_public": true, "show_whisper": true, "show_guild": true, "show_party": true }
        }"#;

        let loaded: Settings = serde_json::from_str(old_json).unwrap();
        // Should get defaults for missing live_feed (Dimitus callout enabled).
        assert!(!loaded.live_feed.disable_dimitus_callout);
        assert_eq!(
            loaded.live_feed.dungeon_name_style,
            crate::settings::DungeonNameStyle::Short
        );
        assert_eq!(
            loaded.live_feed.reward_label_style,
            crate::settings::RewardLabelStyle::Abbreviated
        );
        assert!(loaded.live_feed.include_percent_sign);
    }

    #[test]
    fn test_backward_compatibility_missing_account() {
        // Simulate old settings file without account field
        let old_json = r#"{
            "version": 1,
            "window": { "width": 1280.0, "height": 720.0, "maximized": false },
            "loot": { "min_bag_tier": 0, "visible_bags": {} },
            "chat": { "show_public": true, "show_whisper": true, "show_guild": true, "show_party": true }
        }"#;

        let loaded: Settings = serde_json::from_str(old_json).unwrap();
        // Should get defaults for missing account
        assert!(loaded.account.account_name.is_none());
        assert!(loaded.account.account_id.is_none());
        assert!(!loaded.account.is_set());
    }

    #[test]
    fn test_account_settings_roundtrip() {
        let mut settings = Settings::default();
        assert!(!settings.account.is_set());

        settings.account.account_name = Some("TestPlayer".to_string());
        settings.account.account_id = Some("ABC123".to_string());
        assert!(settings.account.is_set());

        let json = serde_json::to_string_pretty(&settings).unwrap();
        let loaded: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.account.account_name.as_deref(), Some("TestPlayer"));
        assert_eq!(loaded.account.account_id.as_deref(), Some("ABC123"));
    }

    #[test]
    fn test_account_settings_clear() {
        let mut account = AccountSettings {
            account_name: Some("TestPlayer".to_string()),
            account_id: Some("ABC123".to_string()),
            last_client_seen_unix: 0,
            last_client_launch_unix: 0,
        };
        assert!(account.is_set());

        account.clear();
        assert!(!account.is_set());
        assert!(account.account_name.is_none());
        assert!(account.account_id.is_none());
        assert_eq!(account.last_client_launch_unix, 0);
    }

    #[test]
    fn load_explicit_missing_file_yields_defaults() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.json");
        let settings = Settings::load_explicit(&path).unwrap();
        assert_eq!(settings.version, SETTINGS_VERSION);
    }

    #[test]
    fn load_explicit_applies_forward_migrations() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.json");
        // A legacy v1 document must be migrated to the current version.
        std::fs::write(&path, r#"{"version":1}"#).unwrap();
        let settings = Settings::load_explicit(&path).unwrap();
        assert_eq!(settings.version, SETTINGS_VERSION);
        assert!(settings.taskbar.track_missions);
        assert!(settings.taskbar.track_quests);
    }

    #[test]
    fn load_explicit_corrupt_file_is_error_and_left_in_place() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.json");
        let malformed = b"{ not json";
        std::fs::write(&path, malformed).unwrap();

        assert!(matches!(
            Settings::load_explicit(&path),
            Err(SettingsLoadError::Parse(_))
        ));
        // Non-destructive: the corrupt bytes are untouched and no sibling
        // backup is created, so a retry keeps failing against the original.
        assert_eq!(std::fs::read(&path).unwrap(), malformed);
        let siblings = std::fs::read_dir(temp.path())
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.contains(".corrupt-"))
            });
        assert!(!siblings, "load_explicit must not relocate a corrupt file");
        assert!(matches!(
            Settings::load_explicit(&path),
            Err(SettingsLoadError::Parse(_))
        ));
    }

    #[test]
    fn load_explicit_is_read_only_and_handles_future_versions() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("settings.json");

        // Missing file returns defaults without creating anything on disk.
        let missing = Settings::load_explicit(&path).unwrap();
        assert_eq!(missing.compat_epoch, 0);
        assert!(!path.exists());

        // Legacy v1 file is migrated in memory without writing to disk.
        let v1 = br#"{"version": 1}"#;
        std::fs::write(&path, v1).unwrap();
        let loaded = Settings::load_explicit(&path).unwrap();
        assert_eq!(loaded.version, SETTINGS_VERSION);
        assert_eq!(loaded.compat_epoch, 0);
        assert_eq!(std::fs::read(&path).unwrap(), v1);

        // Future version is rejected cleanly instead of silently downgrading.
        let future = format!(
            r#"{{"version": {}, "compat_epoch": 2}}"#,
            SETTINGS_VERSION + 1
        );
        std::fs::write(&path, &future).unwrap();
        assert!(matches!(
            Settings::load_explicit(&path),
            Err(SettingsLoadError::UnsupportedVersion {
                found,
                max_supported,
            }) if found == SETTINGS_VERSION + 1 && max_supported == SETTINGS_VERSION
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), future);
    }

    #[test]
    fn compat_epoch_round_trips_via_save_to_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = crate::storage::StorageRoot::from_path(temp.path()).unwrap();
        let mut settings = Settings::default();
        settings.compat_epoch = crate::compat::CURRENT_EPOCH;
        settings.save_to_root(&root).unwrap();

        let loaded = Settings::load_explicit(&temp.path().join("settings.json")).unwrap();
        assert_eq!(loaded.compat_epoch, crate::compat::CURRENT_EPOCH);
    }
}
