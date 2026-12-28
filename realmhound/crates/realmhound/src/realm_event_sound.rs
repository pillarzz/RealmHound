//! Realm-event notification sound triggering.
//!
//! Maps a Live Feed boss call (see [`crate::sound::EventSound`]) to the
//! configured realm-event notification, applying the section exclusions:
//! Commander Calbrik and the UFO are routed to the Alien Invasion section
//! (not Veteran/Adept), and the dungeon-internal seasonal bosses never notify.

use std::collections::HashMap;

use realmhound_core::assets::{
    encounter_variant_types, get_asset_manager, BossGroup, CatalogEntry,
    SEASONAL_NOTIFY_EXCLUDED_IDS,
};
use realmhound_core::settings::RealmEventSounds;

use crate::processing::realm_discovery::JAILER_TYPE;
use crate::sound::EventSound;

/// A catalog-backed realm-event section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SectionKind {
    Veteran,
    Adept,
    Seasonal,
}

impl SectionKind {
    /// Stable prefix used in `custom_sounds` keys and coalescing.
    pub fn key_prefix(self) -> &'static str {
        match self {
            SectionKind::Veteran => "veteran",
            SectionKind::Adept => "adept",
            SectionKind::Seasonal => "seasonal",
        }
    }

    pub fn default_sound(self) -> EventSound {
        match self {
            SectionKind::Veteran => EventSound::Veteran,
            SectionKind::Adept => EventSound::Adept,
            SectionKind::Seasonal => EventSound::Seasonal,
        }
    }

    fn group(self) -> BossGroup {
        match self {
            SectionKind::Veteran => BossGroup::VeteranEncounter,
            SectionKind::Adept => BossGroup::AdeptEncounter,
            SectionKind::Seasonal => BossGroup::SeasonalEncounter,
        }
    }
}

/// The boss id a catalog entry represents (its sprite sits last, after any
/// dungeon-portal icon).
fn entry_boss_id(entry: &CatalogEntry) -> Option<i32> {
    entry.sprite_ids.last().copied()
}

/// The catalog for a section with the section's exclusions applied. Shared by
/// the settings picker and the trigger sets so both stay in lockstep.
pub fn section_catalog(kind: SectionKind) -> Vec<CatalogEntry> {
    let mut entries = kind.group().catalog_bosses();
    match kind {
        SectionKind::Veteran => {
            entries.retain(|e| {
                let n = e.name.to_lowercase();
                // Calbrik is routed to the Alien section. Behemoth's Egg (20799)
                // spawns paired with the Flying Behemoth boss and shares its
                // VETERAN_ENCOUNTER label, so it's a duplicate callout here; drop
                // it from the sound list (Combat History still tracks it).
                entry_boss_id(e) != Some(20799) && !n.contains("calbrik")
            });
            if !entries
                .iter()
                .any(|entry| entry_boss_id(entry) == Some(JAILER_TYPE))
            {
                entries.push(CatalogEntry {
                    sprite_ids: vec![JAILER_TYPE],
                    name: "Spectral Jailer".to_string(),
                });
                entries.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
            }
        }
        SectionKind::Adept => {
            entries.retain(|e| {
                let n = e.name.to_lowercase();
                // These Adept encounters are excluded from notifications:
                // - UFO is tied to the Alien Invasion and routed to that section
                // - Carp Emperor gets no chat announcement, so it can only be
                //   found in-game (quest marker / minimap).
                !n.contains("ufo") && !n.contains("carp emperor")
            });
        }
        SectionKind::Seasonal => {
            entries.retain(|e| {
                entry_boss_id(e)
                    .map(|id| !SEASONAL_NOTIFY_EXCLUDED_IDS.contains(&id))
                    .unwrap_or(true)
            });
        }
    }
    entries
}

/// Runtime boss-id lookups resolved from the asset catalogs. Built once per
/// boss call (boss calls are rare); kept separate from [`resolve`] so the
/// decision logic is unit-testable without loaded assets.
///
/// Each section map keys every triggering object id (including biome / "New"
/// variants that share a display name) to that encounter's *representative* id
/// -- the same id the settings picker stores for an override. This lets a live
/// spawn arriving under a variant id (e.g. the old Skull Shrine, id 3414) still
/// match the catalog entry and any override (New Skull Shrine, id 22003).
pub struct EventSets {
    pub veteran: HashMap<i32, i32>,
    pub adept: HashMap<i32, i32>,
    pub seasonal: HashMap<i32, i32>,
    /// Commander Calbrik's boss id (excluded from Veteran, routed to Alien).
    pub calbrik: Option<i32>,
    /// UFO's boss id (excluded from Adept, routed to Alien).
    pub ufo: Option<i32>,
}

impl EventSets {
    pub fn from_assets() -> Self {
        let veteran_full = BossGroup::VeteranEncounter.catalog_bosses();
        let adept_full = BossGroup::AdeptEncounter.catalog_bosses();

        let calbrik = veteran_full
            .iter()
            .find(|e| e.name.to_lowercase().contains("calbrik"))
            .and_then(entry_boss_id);
        let ufo = adept_full
            .iter()
            .find(|e| e.name.eq_ignore_ascii_case("UFO"))
            .and_then(entry_boss_id);

        Self {
            veteran: section_id_map(SectionKind::Veteran),
            adept: section_id_map(SectionKind::Adept),
            seasonal: section_id_map(SectionKind::Seasonal),
            calbrik,
            ufo,
        }
    }
}

/// Map every triggering object id in a section to its representative catalog id.
///
/// Seeds each catalog entry's own sprite ids, then expands by display name so
/// re-skinned / biome variants of the same encounter (which the name-deduped
/// catalog drops) still resolve to the representative the picker stored.
fn section_id_map(kind: SectionKind) -> HashMap<i32, i32> {
    let am = get_asset_manager();
    let mut map: HashMap<i32, i32> = HashMap::new();
    for entry in section_catalog(kind) {
        let Some(&rep) = entry.sprite_ids.last() else {
            continue;
        };
        for sid in entry.sprite_ids {
            map.entry(sid).or_insert(rep);
            for vid in am.ids_sharing_display_name(sid) {
                map.entry(vid).or_insert(rep);
            }
            for vid in encounter_variant_types(sid) {
                map.entry(vid).or_insert(rep);
            }
        }
    }
    map
}

/// Sprite ids for the Alien UFO and Commander Calbrik boss icons, resolved by
/// substring from the Adept/Veteran catalogs so the settings rows can show a
/// leading icon. Returns `(ufo, calbrik)`; either may be `None` if the asset
/// catalog has no matching entry.
pub fn alien_icon_ids() -> (Option<i32>, Option<i32>) {
    let icon_from = |group: BossGroup, needle: &str| -> Option<i32> {
        group
            .catalog_bosses()
            .iter()
            .find(|e| e.name.to_lowercase().contains(needle))
            .and_then(|e| e.sprite_ids.last().copied())
    };
    let ufo = icon_from(BossGroup::AdeptEncounter, "ufo");
    let calbrik = icon_from(BossGroup::VeteranEncounter, "calbrik");
    (ufo, calbrik)
}

/// UI state for one section's boss-search autocomplete (adapted from the
/// Treasury dungeon-category picker).
#[derive(Default)]
pub struct EventPickerState {
    pub text: String,
    pub prev_text: String,
    pub popup_open: bool,
    pub selected: Option<usize>,
}

/// The sound + volume to play for a matched boss call.
#[derive(Debug, Clone, PartialEq)]
pub struct EventTrigger {
    pub sound: EventSound,
    /// `custom_sounds` key selecting a per-boss/per-row custom override (may be
    /// absent, in which case the embedded default plays).
    pub custom_key: String,
    /// Per-event volume (0.0-1.0); the audio thread scales it by master.
    pub volume: f32,
}

/// Alien custom-sound / coalescing keys.
pub const ALIEN_WAVE_KEY: &str = "event:alien:wave";
pub const ALIEN_UFO_KEY: &str = "event:alien:ufo";
pub const ALIEN_CALBRIK_KEY: &str = "event:alien:calbrik";

/// The `custom_sounds` key for a per-boss override in a section.
pub fn override_key(kind: SectionKind, boss_id: i32) -> String {
    format!("event:{}:{}", kind.key_prefix(), boss_id)
}

/// Decide which realm-event sound (if any) a boss call should play.
///
/// Alien Invasion is matched first (by callout text / boss id) so Calbrik and
/// the UFO never fall through to the encounter sections they are excluded from.
pub fn resolve(
    events: &RealmEventSounds,
    boss_id: i32,
    text: &str,
    sets: &EventSets,
) -> Option<EventTrigger> {
    use realmhound_core::settings::EventMode;

    // Alien Invasion: wave starts announce as "Alien Invasion ..."; the UFO and
    // Commander Calbrik are identified by id (with a text fallback for the UFO).
    let alien = |sound: EventSound, key: &str, volume: f32| -> Option<EventTrigger> {
        events.alien.enabled.then(|| EventTrigger {
            sound,
            custom_key: key.to_string(),
            volume,
        })
    };
    if text.starts_with("Alien Invasion") {
        return alien(
            EventSound::AlienWave,
            ALIEN_WAVE_KEY,
            events.alien.wave.volume,
        );
    }
    if text == "UFO" || sets.ufo == Some(boss_id) {
        return alien(EventSound::Ufo, ALIEN_UFO_KEY, events.alien.ufo.volume);
    }
    if sets.calbrik == Some(boss_id) {
        return alien(
            EventSound::Calbrik,
            ALIEN_CALBRIK_KEY,
            events.alien.calbrik.volume,
        );
    }

    // Encounter sections. Each map is disjoint, so a spawn id belongs to at
    // most one section.
    let sections = [
        (SectionKind::Veteran, &events.veteran, &sets.veteran),
        (SectionKind::Adept, &events.adept, &sets.adept),
        (SectionKind::Seasonal, &events.seasonal, &sets.seasonal),
    ];
    let Some((kind, section, map, rep)) = sections
        .into_iter()
        .find_map(|(kind, section, map)| map.get(&boss_id).map(|&rep| (kind, section, map, rep)))
    else {
        return None;
    };

    if section.mode == EventMode::None {
        return None;
    }

    // Match the override against the representative id (or any variant that
    // maps to it) so biome/seasonal variants of the same encounter still resolve.
    let over = section
        .overrides
        .iter()
        .find(|o| o.boss_id == rep || map.get(&o.boss_id) == Some(&rep));
    let (volume, custom_key) = match (section.mode, over) {
        // Listed boss (custom sound/volume): honored in both All and Selected.
        (_, Some(o)) => (o.volume, override_key(kind, o.boss_id)),
        // All: unlisted bosses play the section default.
        (EventMode::All, None) => (
            section.default_volume,
            // Per-boss key: no custom file is stored under it (so the embedded
            // default plays), but it keeps the audio thread from coalescing two
            // *different* default bosses into one sound.
            format!("event:{}:default:{}", kind.key_prefix(), rep),
        ),
        // Selected: unlisted bosses are silent.
        (EventMode::Selected, None) => return None,
        (EventMode::None, None) => unreachable!("None handled above"),
    };
    Some(EventTrigger {
        sound: kind.default_sound(),
        custom_key,
        volume,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::processing::realm_discovery::TOTALIA_TYPE;
    use realmhound_core::assets::{
        JACK_FROST_BOSS_ID, JOTUNN_BOSS_ID, PERMAFROST_LORD_BOSS_ID, SNOWY_FROST_GOD_BOSS_ID,
    };
    use realmhound_core::settings::{EventMode, EventOverride, EventSection};

    use crate::processing::realm_discovery::CRYSTAL_TYPE;

    fn sets() -> EventSets {
        EventSets {
            veteran: [100, 101, JAILER_TYPE]
                .into_iter()
                .map(|id| (id, id))
                .collect(),
            adept: [200, CRYSTAL_TYPE].into_iter().map(|id| (id, id)).collect(),
            seasonal: [300].into_iter().map(|id| (id, id)).collect(),
            calbrik: Some(900),
            ufo: Some(901),
        }
    }

    fn events() -> RealmEventSounds {
        let mut e = RealmEventSounds::default();
        e.veteran.mode = EventMode::All;
        e.veteran.default_volume = 0.5;
        e.adept.mode = EventMode::All;
        e.seasonal.mode = EventMode::All;
        e.alien.enabled = true;
        e
    }

    #[test]
    fn veteran_boss_uses_section_default() {
        assert_eq!(
            section_catalog(SectionKind::Veteran)
                .iter()
                .filter(|entry| entry_boss_id(entry) == Some(JAILER_TYPE))
                .count(),
            1
        );
        assert_eq!(
            EventSets::from_assets().veteran.get(&JAILER_TYPE),
            Some(&JAILER_TYPE)
        );
        for (boss_id, name) in [(100, "Lost Sentry"), (JAILER_TYPE, "Spectral Jailer")] {
            let t = resolve(&events(), boss_id, name, &sets()).unwrap();
            assert_eq!(t.sound, EventSound::Veteran);
            assert_eq!(t.volume, 0.5);
            assert_eq!(t.custom_key, format!("event:veteran:default:{boss_id}"));
        }
    }

    #[test]
    fn override_wins_over_default() {
        let mut e = events();
        for (boss_id, name) in [(100, "Lost Sentry"), (JAILER_TYPE, "Spectral Jailer")] {
            e.veteran.overrides.push(EventOverride {
                boss_id,
                name: name.into(),
                volume: 0.9,
            });
            let t = resolve(&e, boss_id, name, &sets()).unwrap();
            assert_eq!(t.volume, 0.9);
            assert_eq!(t.custom_key, format!("event:veteran:{boss_id}"));
        }
    }

    #[test]
    fn variant_id_resolves_to_representative_override() {
        // A biome / "New" variant (id 999) that maps to the catalog
        // representative (id 200) must still hit the override stored on 200
        // (regression for Skull Shrine: live spawn id != catalog id).
        let mut s = sets();
        s.adept.insert(999, 200);
        let mut e = events();
        e.adept.mode = EventMode::Selected;
        e.adept.overrides.push(EventOverride {
            boss_id: 200,
            name: "Skull Shrine".into(),
            volume: 0.8,
        });
        let t = resolve(&e, 999, "Skull Shrine", &s).unwrap();
        assert_eq!(t.sound, EventSound::Adept);
        assert_eq!(t.volume, 0.8);
        assert_eq!(t.custom_key, "event:adept:200");

        // An override stored under a variant id (e.g. Cube God Rework 48027)
        // must also match when the representative id (200) spawns.
        let mut e2 = events();
        e2.adept.mode = EventMode::Selected;
        e2.adept.overrides.push(EventOverride {
            boss_id: 999,
            name: "Cube God".into(),
            volume: 0.6,
        });
        let t2 = resolve(&e2, 200, "Ice Cube God", &s).unwrap();
        assert_eq!(t2.sound, EventSound::Adept);
        assert_eq!(t2.volume, 0.6);
        assert_eq!(t2.custom_key, "event:adept:999");
    }

    #[test]
    fn none_mode_section_is_silent() {
        let mut e = events();
        e.veteran.mode = EventMode::None;
        assert!(resolve(&e, 100, "Lost Sentry", &sets()).is_none());
        assert!(resolve(&e, JAILER_TYPE, "Spectral Jailer", &sets()).is_none());
    }

    #[test]
    fn selected_mode_only_listed_bosses_play() {
        let mut e = events();
        e.veteran.mode = EventMode::Selected;
        // Nothing selected yet: the in-category boss is silent.
        assert!(resolve(&e, 100, "Lost Sentry", &sets()).is_none());
        assert!(resolve(&e, JAILER_TYPE, "Spectral Jailer", &sets()).is_none());
        // Select boss 100: now it plays (default sound unless a custom file is set).
        e.veteran.overrides.push(EventOverride {
            boss_id: 100,
            name: "Lost Sentry".into(),
            volume: 0.7,
        });
        let t = resolve(&e, 100, "Lost Sentry", &sets()).unwrap();
        assert_eq!(t.sound, EventSound::Veteran);
        assert_eq!(t.volume, 0.7);
        assert_eq!(t.custom_key, "event:veteran:100");
        // A different in-category boss that is not selected stays silent.
        assert!(resolve(&e, 101, "Other", &sets()).is_none());
        e.veteran.overrides.push(EventOverride {
            boss_id: JAILER_TYPE,
            name: "Spectral Jailer".into(),
            volume: 0.8,
        });
        let t = resolve(&e, JAILER_TYPE, "Spectral Jailer", &sets()).unwrap();
        assert_eq!(t.sound, EventSound::Veteran);
        assert_eq!(t.volume, 0.8);
        assert_eq!(t.custom_key, format!("event:veteran:{JAILER_TYPE}"));
        e.adept.mode = EventMode::Selected;
        assert!(resolve(&e, CRYSTAL_TYPE, "Mysterious Crystal", &sets()).is_none());
        e.adept.overrides.push(EventOverride {
            boss_id: CRYSTAL_TYPE,
            name: "Mysterious Crystal".into(),
            volume: 0.29,
        });
        let t = resolve(&e, CRYSTAL_TYPE, "Mysterious Crystal", &sets()).unwrap();
        assert_eq!(t.sound, EventSound::Adept);
        assert_eq!(t.volume, 0.29);
        assert_eq!(t.custom_key, format!("event:adept:{CRYSTAL_TYPE}"));
    }

    #[test]
    fn alien_wave_ufo_calbrik_route_to_alien() {
        let e = events();
        let s = sets();
        assert_eq!(
            resolve(&e, 42, "Alien Invasion Adept - Wave 1", &s)
                .unwrap()
                .sound,
            EventSound::AlienWave
        );
        assert_eq!(resolve(&e, 901, "UFO", &s).unwrap().sound, EventSound::Ufo);
        assert_eq!(
            resolve(&e, 900, "Commander Calbrik", &s).unwrap().sound,
            EventSound::Calbrik
        );
    }

    #[test]
    fn calbrik_and_ufo_never_fall_through_when_alien_off() {
        let mut e = events();
        e.alien.enabled = false;
        let s = sets();
        // Even though Veteran/Adept are on, the excluded ids produce nothing.
        assert!(resolve(&e, 900, "Commander Calbrik", &s).is_none());
        assert!(resolve(&e, 901, "UFO", &s).is_none());
    }

    #[test]
    fn totalia_resolves_in_the_seasonal_section() {
        let mut e = events();
        e.seasonal.mode = EventMode::All;
        let mut s = sets();
        s.seasonal.insert(TOTALIA_TYPE, TOTALIA_TYPE);
        let t = resolve(&e, TOTALIA_TYPE, "Totalia the Malevolent", &s).unwrap();
        assert_eq!(t.sound, EventSound::Seasonal);
        assert_eq!(
            t.custom_key,
            format!("event:seasonal:default:{TOTALIA_TYPE}")
        );
    }

    #[test]
    fn jotunn_resolves_in_the_seasonal_section() {
        let mut e = events();
        e.seasonal.mode = EventMode::All;
        let mut s = sets();
        s.seasonal.insert(JOTUNN_BOSS_ID, JOTUNN_BOSS_ID);
        let t = resolve(&e, JOTUNN_BOSS_ID, "Jotunn", &s).unwrap();
        assert_eq!(t.sound, EventSound::Seasonal);
        assert_eq!(
            t.custom_key,
            format!("event:seasonal:default:{JOTUNN_BOSS_ID}")
        );
        assert_eq!(
            EventSets::from_assets().seasonal.get(&JOTUNN_BOSS_ID),
            Some(&JOTUNN_BOSS_ID)
        );
        assert_eq!(EventSets::from_assets().seasonal.get(&19246), Some(&19246));
    }

    #[test]
    fn seasonal_oryxmas_bosses_resolve_in_the_seasonal_section() {
        let mut synthetic = sets();
        let bosses = [
            (SNOWY_FROST_GOD_BOSS_ID, "Snowy The Frost God"),
            (JACK_FROST_BOSS_ID, "Jack Frost"),
            (PERMAFROST_LORD_BOSS_ID, "Permafrost Lord"),
        ];
        for (boss_id, _) in bosses {
            synthetic.seasonal.insert(boss_id, boss_id);
        }
        for (boss_id, name) in bosses {
            let t = resolve(&events(), boss_id, name, &synthetic).unwrap();
            assert_eq!(t.sound, EventSound::Seasonal, "{name}");
            assert_eq!(
                t.custom_key,
                format!("event:seasonal:default:{boss_id}"),
                "{name}"
            );
        }

        let mut selected = events();
        selected.seasonal.mode = EventMode::Selected;
        selected.seasonal.overrides = vec![EventOverride {
            boss_id: JACK_FROST_BOSS_ID,
            name: "Jack Frost".to_string(),
            volume: 0.1,
        }];
        let jack = resolve(&selected, JACK_FROST_BOSS_ID, "Jack Frost", &synthetic).unwrap();
        assert_eq!(
            jack.custom_key,
            format!("event:seasonal:{JACK_FROST_BOSS_ID}")
        );
        assert_eq!(jack.volume, 0.1);
        assert!(resolve(
            &selected,
            SNOWY_FROST_GOD_BOSS_ID,
            "Snowy The Frost God",
            &synthetic
        )
        .is_none());

        let _guard = crate::test_support::asset_manager_guard();
        let mgr = get_asset_manager();
        if let Some(dir) = realmhound_core::assets::find_assets_dir() {
            mgr.set_assets_dir(&dir);
        }
        if mgr.try_load() && mgr.object_labels(SNOWY_FROST_GOD_BOSS_ID).is_some() {
            let assets = EventSets::from_assets();
            for (boss_id, name) in bosses {
                assert_eq!(assets.seasonal.get(&boss_id), Some(&boss_id), "{name}");
            }
        }
    }

    #[test]
    fn unrelated_boss_is_silent() {
        assert!(resolve(&events(), 555, "Some Boss", &sets()).is_none());
    }

    // Guard against the settings default drifting away from "all off".
    #[test]
    fn defaults_are_all_off() {
        let e = RealmEventSounds::default();
        assert!(e.veteran.mode == EventMode::None);
        assert!(e.adept.mode == EventMode::None);
        assert!(e.seasonal.mode == EventMode::None);
        assert!(!e.alien.enabled);
        let _ = EventSection::default();
    }
}
