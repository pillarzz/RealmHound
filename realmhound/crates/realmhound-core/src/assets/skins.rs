//! Player and pet skin catalog parsed from the game's own XML.
//!
//! `skins.xml` lists every player skin with its class. It has no notion of a
//! collection, so collections are read from the names: "Exalted Rogue" and
//! "Exalted Bard" differ only by class and therefore belong to "Exalted".

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;

use crate::api::character::CharacterClass;

/// Fewer classes than this sharing a name is a coincidence ("Bunny Rogue"),
/// not a collection.
const MIN_COLLECTION_CLASSES: usize = 4;

/// One player skin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayerSkin {
    /// Skin object id, as listed in the account's wardrobe.
    pub id: i32,
    pub name: String,
    pub class: CharacterClass,
    /// The game's numeric skin tier, when it declares one.
    pub tier: Option<u8>,
    /// The game's own note on how the skin is earned.
    pub note: Option<String>,
    /// Collection shared with the same skin of other classes.
    pub collection: Option<String>,
    /// Whether the game files show a way to unlock it. Placeholders and
    /// staff-granted skins have none.
    pub obtainable: bool,
}

/// One pet skin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PetSkin {
    /// Skin object id, as listed in the account's wardrobe.
    pub id: i32,
    pub name: String,
    pub family: String,
    pub rarity: String,
}

/// Every pet skin, and every player skin except ST set skins, which are worn
/// with their set rather than unlocked in the wardrobe.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkinCatalog {
    skins: Vec<PlayerSkin>,
    pet_skins: Vec<PetSkin>,
}

impl SkinCatalog {
    /// Load the catalog from an extracted assets directory.
    pub fn load(assets_dir: &Path) -> Result<Self, String> {
        let read = |name: &str| {
            std::fs::read_to_string(assets_dir.join("xml").join(name))
                .map_err(|e| format!("Failed to read {name}: {e}"))
        };
        Self::parse(
            &read("skins.xml")?,
            &read("equipSkins.xml")?,
            &read("equipmentsets.xml")?,
            &read("pets.xml")?,
        )
    }

    /// Build the catalog from the skin list, the items that unlock skins, the
    /// ST set definitions and the pet list.
    pub fn parse(skins: &str, unlockers: &str, sets: &str, pets: &str) -> Result<Self, String> {
        let unlockable = skin_type_ids(unlockers)?;
        let set_skins = skin_type_ids(sets)?;
        let mut skins = parse_objects(skins)?;
        skins.retain(|raw| !set_skins.contains(&raw.id) && raw.note.as_deref() != Some("Set Skin"));

        let mut skins: Vec<PlayerSkin> = skins
            .into_iter()
            .filter_map(|raw| {
                Some(PlayerSkin {
                    obtainable: unlockable.contains(&raw.id) || raw.has_level || raw.note.is_some(),
                    id: raw.id,
                    name: raw.name,
                    class: raw.class?,
                    tier: raw.tier,
                    note: raw.note,
                    collection: None,
                })
            })
            .collect();
        skins.sort_by_cached_key(|skin| (skin.name.to_lowercase(), skin.id));
        assign_collections(&mut skins);

        let mut pet_skins: Vec<PetSkin> = parse_objects(pets)?
            .into_iter()
            .filter(|raw| raw.is_pet_skin)
            .map(|raw| PetSkin {
                id: raw.id,
                name: raw.name,
                family: raw.family.unwrap_or_else(|| "Other".to_string()),
                rarity: raw.rarity.unwrap_or_default(),
            })
            .collect();
        pet_skins.sort_by_cached_key(|pet| {
            (
                // The game's own catch-all family, "? ? ? ?", goes last.
                pet.family.starts_with('?'),
                pet.family.clone(),
                rarity_rank(&pet.rarity),
                pet.name.to_lowercase(),
                pet.id,
            )
        });
        Ok(Self { skins, pet_skins })
    }

    /// All skins, sorted by name.
    pub fn skins(&self) -> &[PlayerSkin] {
        &self.skins
    }

    /// All pet skins, grouped by family, then sorted by rarity and name.
    pub fn pet_skins(&self) -> &[PetSkin] {
        &self.pet_skins
    }
}

fn rarity_rank(rarity: &str) -> usize {
    ["Common", "Uncommon", "Rare", "Legendary", "Divine"]
        .iter()
        .position(|known| *known == rarity)
        .unwrap_or(usize::MAX)
}

#[derive(Default)]
struct RawSkin {
    id: i32,
    name: String,
    class: Option<CharacterClass>,
    tier: Option<u8>,
    note: Option<String>,
    has_level: bool,
    is_pet_skin: bool,
    family: Option<String>,
    rarity: Option<String>,
}

fn parse_id(text: &str) -> Option<i32> {
    let text = text.trim();
    match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        Some(hex) => i32::from_str_radix(hex, 16).ok(),
        None => text.parse().ok(),
    }
}

fn attribute(element: &BytesStart, name: &str) -> Option<String> {
    let attribute = element.try_get_attribute(name).ok()??;
    Some(attribute.unescape_value().ok()?.into_owned())
}

/// Ids named by any `skinType` attribute.
fn skin_type_ids(xml: &str) -> Result<HashSet<i32>, String> {
    let mut reader = Reader::from_str(xml);
    let mut ids = HashSet::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                ids.extend(attribute(&e, "skinType").as_deref().and_then(parse_id));
            }
            Ok(Event::Eof) => return Ok(ids),
            Ok(_) => {}
            Err(e) => return Err(format!("XML parse error: {e}")),
        }
    }
}

fn parse_objects(xml: &str) -> Result<Vec<RawSkin>, String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut skins = Vec::new();
    let mut current: Option<RawSkin> = None;
    let mut tag = Vec::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                tag = e.name().as_ref().to_vec();
                if tag == b"Object" {
                    current = attribute(&e, "type")
                        .as_deref()
                        .and_then(parse_id)
                        .map(|id| RawSkin {
                            id,
                            name: clean_name(&attribute(&e, "id").unwrap_or_default()),
                            ..Default::default()
                        });
                }
            }
            Ok(Event::Text(text)) => {
                let Some(skin) = current.as_mut() else {
                    continue;
                };
                let text = text.unescape().map_err(|e| e.to_string())?;
                match tag.as_slice() {
                    b"DisplayId" if !text.starts_with('{') => skin.name = clean_name(&text),
                    b"PlayerClassType" => {
                        skin.class = parse_id(&text)
                            .and_then(|id| u16::try_from(id).ok())
                            .map(CharacterClass::from_id)
                            .filter(|class| *class != CharacterClass::Unknown);
                    }
                    b"ItemTier" => skin.tier = text.parse().ok(),
                    b"UnlockSpecial" => skin.note = Some(text.into_owned()),
                    b"UnlockLevel" => skin.has_level = true,
                    b"Class" => skin.is_pet_skin = text == "PetSkin",
                    b"Family" => skin.family = Some(text.into_owned()),
                    b"Rarity" => skin.rarity = Some(text.into_owned()),
                    _ => {}
                }
            }
            Ok(Event::End(e)) => {
                tag.clear();
                if e.name().as_ref() == b"Object" {
                    skins.extend(current.take());
                }
            }
            Ok(Event::Eof) => return Ok(skins),
            Ok(_) => {}
            Err(e) => return Err(format!("XML parse error: {e}")),
        }
    }
}

fn clean_name(name: &str) -> String {
    let name = name.replace('_', " ");
    let name = name.trim();
    let name = name.strip_suffix(" Skin").unwrap_or(name);
    name.strip_suffix(" Pet").unwrap_or(name).to_string()
}

/// What is left of a skin name once its class is removed, or `None` when the
/// name does not mention the class.
fn collection_name(name: &str, class: CharacterClass) -> Option<String> {
    let mut words: Vec<&str> = name.split_whitespace().collect();
    let position = words
        .iter()
        .position(|word| word.eq_ignore_ascii_case(class.name()))?;
    words.remove(position);
    let connector = |word: &&str| matches!(word.to_lowercase().as_str(), "of" | "the" | "-");
    while words.last().is_some_and(connector) {
        words.pop();
    }
    while words.first().is_some_and(connector) {
        words.remove(0);
    }
    (!words.is_empty()).then(|| words.join(" "))
}

fn assign_collections(skins: &mut [PlayerSkin]) {
    let names: Vec<Option<String>> = skins
        .iter()
        .map(|skin| collection_name(&skin.name, skin.class))
        .collect();
    let mut classes: HashMap<String, BTreeSet<u16>> = HashMap::new();
    let mut spelling: HashMap<String, String> = HashMap::new();
    for (skin, name) in skins.iter().zip(&names) {
        if let Some(name) = name {
            let key = name.to_lowercase();
            classes
                .entry(key.clone())
                .or_default()
                .insert(skin.class as u16);
            spelling.entry(key).or_insert_with(|| name.clone());
        }
    }
    for (skin, name) in skins.iter_mut().zip(names) {
        let Some(key) = name.map(|name| name.to_lowercase()) else {
            continue;
        };
        if classes[&key].len() >= MIN_COLLECTION_CLASSES {
            skin.collection = Some(spelling[&key].clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skin_xml(id: &str, name: &str, class: &str, extra: &str) -> String {
        format!(
            r#"<Object type="{id}" id="{name}"><Skin/><Class>Skin</Class>
            <PlayerClassType>{class}</PlayerClassType>{extra}</Object>"#
        )
    }

    fn unlocker(id: i32) -> String {
        format!(r#"<Object type="0x1"><Activate skinType="{id}">UnlockSkin</Activate></Object>"#)
    }

    fn parse(skins: &[String], unlockers: &str, sets: &str) -> SkinCatalog {
        let wrap = |body: &str| format!("<Objects>{body}</Objects>");
        SkinCatalog::parse(
            &wrap(&skins.concat()),
            &wrap(unlockers),
            &wrap(sets),
            &wrap(""),
        )
        .unwrap()
    }

    fn named<'a>(catalog: &'a SkinCatalog, name: &str) -> &'a PlayerSkin {
        catalog
            .skins()
            .iter()
            .find(|skin| skin.name == name)
            .unwrap_or_else(|| panic!("{name} missing"))
    }

    #[test]
    fn reads_class_tier_note_and_display_name() {
        let catalog = parse(
            &[
                skin_xml(
                    "0x10",
                    "Olive Gladiator",
                    "0x0300",
                    "<ItemTier>3</ItemTier>",
                ),
                skin_xml(
                    "0x11",
                    "April Fools Bard",
                    "796",
                    "<DisplayId>Mystery Bard Skin</DisplayId><UnlockSpecial>Gift &amp; more</UnlockSpecial>",
                ),
            ],
            &unlocker(16),
            "",
        );
        let gladiator = named(&catalog, "Olive Gladiator");
        assert_eq!(gladiator.id, 16);
        assert_eq!(gladiator.class, CharacterClass::Rogue);
        assert_eq!(gladiator.tier, Some(3));
        assert!(gladiator.obtainable);
        let mystery = named(&catalog, "Mystery Bard");
        assert_eq!(mystery.note.as_deref(), Some("Gift & more"));
    }

    #[test]
    fn pet_skins_sort_by_family_and_rarity() {
        let pet = |id: i32, class: &str, name: &str, details: &str| {
            format!(
                r#"<Object type="{id}" id="x"><DisplayId>{name}</DisplayId><Class>{class}</Class>{details}</Object>"#
            )
        };
        let kind = |family: &str, rarity: &str| {
            format!("<Family>{family}</Family><Rarity>{rarity}</Rarity>")
        };
        let pets = [
            pet(1, "PetSkin", "Reaper Pet Skin", &kind("Spooky", "Divine")),
            pet(2, "PetSkin", "Tan Cat", &kind("Feline", "Divine")),
            pet(3, "PetSkin", "Black Cat", &kind("Feline", "Common")),
            pet(4, "PetSkin", "Mystery", ""),
            pet(6, "PetSkin", "Jelly", &kind("? ? ? ?", "Common")),
            pet(5, "Pet", "Real Pet", &kind("Feline", "Common")),
        ]
        .concat();
        let empty = "<Objects/>";
        let catalog =
            SkinCatalog::parse(empty, empty, empty, &format!("<Objects>{pets}</Objects>")).unwrap();
        let names: Vec<_> = catalog
            .pet_skins()
            .iter()
            .map(|pet| (pet.family.as_str(), pet.name.as_str()))
            .collect();
        assert_eq!(
            names,
            [
                ("Feline", "Black Cat"),
                ("Feline", "Tan Cat"),
                ("Other", "Mystery"),
                ("Spooky", "Reaper"),
                ("? ? ? ?", "Jelly"),
            ]
        );
    }

    #[test]
    fn set_skins_and_classless_transforms_are_left_out() {
        let catalog = parse(
            &[
                skin_xml(
                    "0x20",
                    "Geb",
                    "0x0310",
                    "<UnlockSpecial>Set Skin</UnlockSpecial>",
                ),
                skin_xml("0x21", "Loaded Core Archer", "0x0307", ""),
                skin_xml("0x22", "Bat Transform", "0xffff", ""),
                skin_xml(
                    "0x23",
                    "Robin Hood",
                    "0x0307",
                    "<UnlockLevel>5</UnlockLevel>",
                ),
            ],
            "",
            r#"<ActivateOnEquipAll skinType="0x0021">ChangeSkin</ActivateOnEquipAll>"#,
        );
        let names: Vec<_> = catalog.skins().iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["Robin Hood"]);
    }

    #[test]
    fn a_skin_without_any_unlock_is_not_obtainable() {
        let catalog = parse(
            &[skin_xml("0x30", "Placeholder Paladin", "0x031f", "")],
            "",
            "",
        );
        assert!(!catalog.skins()[0].obtainable);
    }

    #[test]
    fn names_shared_by_enough_classes_form_a_collection() {
        let mut skins = vec![
            skin_xml("1", "Exalted Rogue", "768", ""),
            skin_xml("2", "Exalted Archer", "775", ""),
            skin_xml("3", "exalted Wizard", "782", ""),
            skin_xml("4", "Exalted Priest Skin", "784", ""),
            skin_xml("5", "Bunny Rogue", "768", ""),
            skin_xml("6", "Bunny Archer", "775", ""),
        ];
        let catalog = parse(&skins, "", "");
        for name in [
            "Exalted Rogue",
            "Exalted Archer",
            "exalted Wizard",
            "Exalted Priest",
        ] {
            assert_eq!(
                named(&catalog, name).collection.as_deref(),
                Some("Exalted"),
                "{name}"
            );
        }
        assert_eq!(named(&catalog, "Bunny Rogue").collection, None);

        // The same class twice is still only one class.
        skins.push(skin_xml("7", "Bunny Rogue", "768", ""));
        skins.push(skin_xml("8", "Rogue Bunny", "768", ""));
        assert_eq!(
            named(&parse(&skins, "", ""), "Bunny Archer").collection,
            None
        );
    }

    #[test]
    fn collection_names_drop_the_class_and_dangling_connectors() {
        let name = |name| collection_name(name, CharacterClass::Knight);
        assert_eq!(name("Glory of the Knight").as_deref(), Some("Glory"));
        assert_eq!(
            name("Echoes of Destiny Knight").as_deref(),
            Some("Echoes of Destiny")
        );
        assert_eq!(name("Knight"), None);
        assert_eq!(name("Swoll Paladin"), None);
    }
}
