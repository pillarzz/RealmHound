//! Dungeon chat-ping and FOV-portal notification sound matching.
//!
//! The Dungeons sound section mirrors the realm-event sections: `All` plays the
//! section default (Adept event audio) for every eligible dungeon, `Selected`
//! only plays for added dungeon rows, and each row can independently enable the
//! chat `Ping` and FOV `Portal` triggers.

use std::sync::OnceLock;

use realmhound_core::assets::{get_asset_manager, get_dungeon_portal_map};
use realmhound_core::settings::{DungeonSounds, DungeonTriggerKind, EventMode};
use realmhound_core::stats::{get_dungeon_registry, ALL_DUNGEONS};

use crate::sound::EventSound;

/// Default embedded sound for dungeon notifications: same audio as Adept
/// Encounters.
pub const DUNGEON_SOUND: EventSound = EventSound::Adept;

/// Category-wide custom sound key for the Dungeons section.
pub const DUNGEON_DEFAULT_KEY: &str = "event:dungeon:default";

/// Dungeons intentionally absent from the picker and trigger matching:
/// vault-only solo dungeons plus the Oryx-progression dungeons where a ping is
/// redundant. Some solo names are not in the Character Stats catalog
/// (`ALL_DUNGEONS`) yet, but are listed here defensively.
const EXCLUDED_DUNGEONS: &[&str] = &[
    // Vault-key-only solo dungeons.
    "Santa's Workshop",
    "Stoneborn Memory",
    "Memory of the Infected",
    "Memory of Mimicry",
    "Memory of Sprites",
    "Snowball Rolling",
    "Snowball Rolling (Map 1)",
    "Snowball Rolling (Map 2)",
    // Redundant Oryx progression.
    "Oryx's Castle",
    "Oryx's Chamber",
    "Court of Oryx",
    "Wine Cellar",
    "Oryx's Sanctuary",
];

/// One dungeon row/picker entry with its portal sprite id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DungeonCatalogEntry {
    pub name: &'static str,
    pub portal_id: Option<i32>,
}

/// A resolved dungeon notification sound.
#[derive(Debug, Clone, PartialEq)]
pub struct DungeonTrigger {
    pub custom_key: String,
    pub volume: f32,
}

fn is_excluded(name: &str) -> bool {
    let lower = name.trim().to_lowercase();
    EXCLUDED_DUNGEONS
        .iter()
        .any(|excluded| excluded.to_lowercase() == lower)
}

/// Eligible dungeon names sorted longest-first so `Legacy The Shatters` wins
/// over its shorter suffix when scanning a chat/callout message.
fn eligible_names_longest_first() -> &'static [&'static str] {
    static NAMES: OnceLock<Vec<&'static str>> = OnceLock::new();
    NAMES.get_or_init(|| {
        let mut names: Vec<&'static str> = ALL_DUNGEONS
            .iter()
            .map(|d| d.name)
            .filter(|name| !is_excluded(name))
            .collect();
        names.sort_by(|a, b| b.chars().count().cmp(&a.chars().count()).then(a.cmp(b)));
        names
    })
}

/// The filtered Character Stats dungeon list used by the settings picker and
/// rows, in catalog order, paired with each dungeon's portal sprite id.
pub fn catalog() -> Vec<DungeonCatalogEntry> {
    let portal_map = get_dungeon_portal_map();
    ALL_DUNGEONS
        .iter()
        .map(|d| d.name)
        .filter(|name| !is_excluded(name))
        .map(|name| DungeonCatalogEntry {
            name,
            portal_id: portal_map.get_portal_id(name),
        })
        .collect()
}

/// Portal sprite id for a dungeon name, if known.
pub fn portal_icon_id(dungeon: &str) -> Option<i32> {
    get_dungeon_portal_map().get_portal_id(dungeon)
}

/// The custom-sound / coalescing key for one dungeon override row.
pub fn override_key(dungeon: &str) -> String {
    format!("event:dungeon:{dungeon}")
}

/// Coalescing key for an unlisted dungeon using the section default sound.
pub fn default_instance_key(dungeon: &str) -> String {
    format!("event:dungeon:default:{dungeon}")
}

fn exact_eligible_name(name: &str) -> Option<&'static str> {
    eligible_names_longest_first()
        .iter()
        .copied()
        .find(|candidate| candidate.eq_ignore_ascii_case(name))
}

fn is_word_boundary_before(text: &str, index: usize) -> bool {
    text[..index]
        .chars()
        .next_back()
        .is_none_or(|c| !c.is_alphanumeric())
}

fn is_word_boundary_after(text: &str, index: usize) -> bool {
    text[index..]
        .chars()
        .next()
        .is_none_or(|c| !c.is_alphanumeric())
}

fn contains_phrase_ci(haystack_lower: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return false;
    }
    let mut searched = 0;
    while let Some(offset) = haystack_lower[searched..].find(needle_lower) {
        let start = searched + offset;
        let end = start + needle_lower.len();
        if is_word_boundary_before(haystack_lower, start)
            && is_word_boundary_after(haystack_lower, end)
        {
            return true;
        }
        searched = start
            + haystack_lower[start..]
                .chars()
                .next()
                .map_or(1, char::len_utf8);
    }
    false
}

fn find_eligible_in_text(text_lower: &str) -> Option<&'static str> {
    for &name in eligible_names_longest_first() {
        if contains_phrase_ci(text_lower, &name.to_lowercase()) {
            return Some(name);
        }
    }
    None
}

/// Resolve a raw dungeon/portal/localization name to an eligible canonical
/// Character Stats dungeon name.
pub fn canonical_dungeon_name(raw: &str) -> Option<&'static str> {
    let trimmed = raw.trim().trim_matches('"').trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = get_dungeon_registry().normalize(trimmed);
    let base = normalized
        .strip_suffix(" Portal")
        .unwrap_or(&normalized)
        .trim();
    if is_excluded(&normalized) || is_excluded(base) {
        return None;
    }
    if let Some(name) = exact_eligible_name(&normalized) {
        return Some(name);
    }
    let lower = normalized.to_lowercase().replace('_', " ");
    find_eligible_in_text(&lower)
}

fn find_json_name_field(value: &serde_json::Value) -> Option<&str> {
    match value {
        serde_json::Value::Object(map) => {
            if let Some(serde_json::Value::String(name)) = map.get("name") {
                return Some(name);
            }
            map.values().find_map(find_json_name_field)
        }
        serde_json::Value::Array(values) => values.iter().find_map(find_json_name_field),
        _ => None,
    }
}

/// Extract a matching eligible dungeon from a dungeon ping/callout message.
///
/// Supports the client callout payload (e.g.
/// `{"k":"Dungeon.DropWithGrade","t":{"name":"Woodland Labyrinth","grade":"A"}}`)
/// as well as rendered plain text such as
/// `"Woodland Labyrinth (Grade A) just dropped!"`.
pub fn dungeon_from_ping_message(message: &str) -> Option<&'static str> {
    let lower = message.to_lowercase();
    if !lower.contains("dungeon.drop") && !lower.contains("just dropped") {
        return None;
    }
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(message) {
        if let Some(raw_name) = find_json_name_field(&value) {
            if let Some(canonical) = canonical_dungeon_name(raw_name) {
                return Some(canonical);
            }
        }
    }
    find_eligible_in_text(&lower.replace('_', " "))
}

/// Map a Portal-class object type appearing in the player's FOV to its eligible
/// dungeon. Prefers the portal's display name, then falls back to the primary
/// portal-id mapping (covers legacy portals whose display name is blank).
pub fn dungeon_from_portal_type(object_type: i32) -> Option<&'static str> {
    if let Some(raw) = get_asset_manager().object_name(object_type) {
        if let Some(name) = canonical_dungeon_name(&raw) {
            return Some(name);
        }
    }
    let portal_map = get_dungeon_portal_map();
    for &name in eligible_names_longest_first() {
        if portal_map.get_portal_id(name) == Some(object_type) {
            return Some(name);
        }
    }
    None
}

fn override_for<'a>(
    settings: &'a DungeonSounds,
    canonical: &str,
) -> Option<&'a realmhound_core::settings::DungeonSoundOverride> {
    settings.overrides.iter().find(|ov| {
        ov.dungeon.eq_ignore_ascii_case(canonical)
            || get_dungeon_registry()
                .normalize(&ov.dungeon)
                .eq_ignore_ascii_case(canonical)
    })
}

/// Resolve the sound for a dungeon ping or portal event under the configured
/// None/All/Selected rules and the per-dungeon Ping/Portal trigger flags.
pub fn resolve(
    settings: &DungeonSounds,
    dungeon: &str,
    kind: DungeonTriggerKind,
) -> Option<DungeonTrigger> {
    if settings.mode == EventMode::None {
        return None;
    }
    let canonical = canonical_dungeon_name(dungeon)?;
    let over = override_for(settings, canonical);
    match (settings.mode, over) {
        (EventMode::Selected, None) => None,
        (_, Some(ov)) => {
            let enabled = match kind {
                DungeonTriggerKind::Ping => ov.ping,
                DungeonTriggerKind::Portal => ov.portal,
            };
            enabled.then(|| DungeonTrigger {
                custom_key: override_key(&ov.dungeon),
                volume: ov.volume,
            })
        }
        (EventMode::All, None) => Some(DungeonTrigger {
            custom_key: default_instance_key(canonical),
            volume: settings.default_volume,
        }),
        (EventMode::None, _) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use realmhound_core::settings::DungeonSoundOverride;

    #[test]
    fn catalog_excludes_solo_and_oryx_dungeons() {
        let names: Vec<&str> = catalog().iter().map(|e| e.name).collect();
        assert!(names.contains(&"Woodland Labyrinth"));
        assert!(names.contains(&"Haunted Cemetery"));
        for excluded in EXCLUDED_DUNGEONS.iter().copied().chain([
            "Stoneborn Memory",
            "Memory of the Infected",
            "Memory of Mimicry",
            "Snowball Rolling",
        ]) {
            assert!(!names.contains(&excluded), "{excluded} must be excluded");
        }
    }

    #[test]
    fn parses_json_and_rendered_dungeon_pings() {
        assert_eq!(
            dungeon_from_ping_message(
                r#"{"k":"Dungeon.DropWithGrade","t":{"name":"Woodland Labyrinth","grade":"A"}}"#
            ),
            Some("Woodland Labyrinth")
        );
        assert_eq!(
            dungeon_from_ping_message("Woodland Labyrinth (Grade A) just dropped!"),
            Some("Woodland Labyrinth")
        );
        assert_eq!(
            dungeon_from_ping_message(r#"{"name":"{s.woodland_labyrinth}"}"#),
            None,
            "without a drop marker this is not a dungeon ping"
        );
        assert_eq!(
            dungeon_from_ping_message(
                r#"{"k":"Dungeon.DropWithGrade","t":{"name":"{s.woodland_labyrinth}","grade":"A"}}"#
            ),
            Some("Woodland Labyrinth")
        );
        assert_eq!(
            dungeon_from_ping_message(
                r#"{"k":"Dungeon.DropWithGrade","t":{"name":"{s.cemetery}","grade":"A"}}"#
            ),
            Some("Haunted Cemetery"),
            "localization key alias must resolve to its canonical dungeon"
        );
        assert_eq!(dungeon_from_ping_message("hello Woodland Labyrinth"), None);
        assert_eq!(
            dungeon_from_ping_message("Santa's Workshop just dropped!"),
            None,
            "excluded solo dungeon does not resolve"
        );
    }

    #[test]
    fn portal_names_map_to_canonical_dungeons() {
        assert_eq!(
            canonical_dungeon_name("Snake Pit Portal"),
            Some("Snake Pit")
        );
        assert_eq!(
            canonical_dungeon_name("Halloween Haunted Cemetery"),
            Some("Haunted Cemetery")
        );
        assert_eq!(
            canonical_dungeon_name("Legacy Woodland Labyrinth"),
            Some("Legacy Woodland Labyrinth")
        );
        assert_eq!(canonical_dungeon_name("Vault Portal"), None);
        assert_eq!(canonical_dungeon_name("Santa's Workshop"), None);
        assert_eq!(canonical_dungeon_name("Santa's Workshop Portal"), None);
        assert_eq!(canonical_dungeon_name("Wine Cellar Portal"), None);
        assert_eq!(canonical_dungeon_name("Oryx's Castle"), None);
    }

    #[test]
    fn resolve_honors_modes_and_trigger_toggles() {
        let mut settings = DungeonSounds::default();
        assert!(resolve(&settings, "Woodland Labyrinth", DungeonTriggerKind::Ping).is_none());

        settings.mode = EventMode::All;
        settings.default_volume = 0.4;
        let ping = resolve(&settings, "Woodland Labyrinth", DungeonTriggerKind::Ping).unwrap();
        assert_eq!(ping.custom_key, "event:dungeon:default:Woodland Labyrinth");
        assert_eq!(ping.volume, 0.4);
        assert!(resolve(&settings, "Woodland Labyrinth", DungeonTriggerKind::Portal).is_some());

        settings.overrides.push(DungeonSoundOverride {
            dungeon: "Woodland Labyrinth".into(),
            volume: 0.8,
            ping: true,
            portal: false,
        });
        let ping = resolve(&settings, "Woodland Labyrinth", DungeonTriggerKind::Ping).unwrap();
        assert_eq!(ping.custom_key, "event:dungeon:Woodland Labyrinth");
        assert_eq!(ping.volume, 0.8);
        assert!(resolve(&settings, "Woodland Labyrinth", DungeonTriggerKind::Portal).is_none());
        // Other dungeons keep the section default in All mode.
        assert!(resolve(&settings, "Snake Pit", DungeonTriggerKind::Portal).is_some());

        settings.mode = EventMode::Selected;
        assert!(resolve(&settings, "Snake Pit", DungeonTriggerKind::Ping).is_none());
        assert!(resolve(&settings, "Woodland Labyrinth", DungeonTriggerKind::Ping).is_some());
        settings.mode = EventMode::None;
        assert!(resolve(&settings, "Woodland Labyrinth", DungeonTriggerKind::Ping).is_none());
    }
}
