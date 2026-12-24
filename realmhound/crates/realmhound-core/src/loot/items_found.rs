//! Lifetime rare-item counters for a character, derived from Loot History.

use std::collections::HashMap;

use crate::assets::get_asset_manager;

/// Counts for one ITEMS FOUND row, split by enchant rarity.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ItemFoundGroup {
    pub total: i64,
    pub legendary: i64,
    pub divine: i64,
}

/// Lifetime ITEMS FOUND counters for one character.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ItemsFoundCounters {
    pub white_bag: ItemFoundGroup,
    pub shiny: ItemFoundGroup,
    pub st: ItemFoundGroup,
    pub top_tier: ItemFoundGroup,
}

impl ItemsFoundCounters {
    fn add_item(&mut self, flags: ItemFoundFlags, rarity: u8, count: i64) {
        if count <= 0 {
            return;
        }
        let rarity = rarity.min(4);
        let add = |group: &mut ItemFoundGroup| {
            group.total += count;
            if rarity == 3 {
                group.legendary += count;
            } else if rarity >= 4 {
                group.divine += count;
            }
        };
        if flags.white_bag {
            add(&mut self.white_bag);
        }
        if flags.shiny {
            add(&mut self.shiny);
        }
        if flags.st {
            add(&mut self.st);
        }
        if flags.top_tier {
            add(&mut self.top_tier);
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ItemFoundFlags {
    white_bag: bool,
    shiny: bool,
    st: bool,
    top_tier: bool,
}

impl ItemFoundFlags {
    fn from_metadata(labels: &str, bag_type: i32, tier: Option<i32>) -> Self {
        let has = |tag: &str| labels.split(',').any(|l| l == tag);
        let is_ut = has("UT") && !has("CONSUMABLE");
        let is_st = has("ST") && has("EQUIPMENT");
        let is_shiny = has("SHINY");

        // White-bag event ST reskins carry BagType 6 and belong with the white
        // bag items; ST items found are limited to the regular BagType 8 drops.
        let white_bag = bag_type == 6 && (is_ut || is_st);
        let shiny = is_shiny && matches!(bag_type, 4 | 6);
        let st = is_st && bag_type == 8;
        let top_tier = bag_type == 9
            && match tier {
                Some(13 | 14) if has("WEAPON") || has("ARMOR") => true,
                Some(7) if has("ABILITY") || has("RING") => true,
                _ => false,
            };

        Self {
            white_bag,
            shiny,
            st,
            top_tier,
        }
    }
}

/// Resolves and caches item metadata while accumulating a query result.
pub(super) struct ItemClassifier {
    cache: HashMap<i32, Option<ItemFoundFlags>>,
}

impl ItemClassifier {
    pub(super) fn new() -> Self {
        Self {
            cache: HashMap::new(),
        }
    }

    pub(super) fn accumulate(
        &mut self,
        counters: &mut ItemsFoundCounters,
        item_id: i32,
        rarity: u8,
        count: i64,
    ) {
        let flags = *self.cache.entry(item_id).or_insert_with(|| {
            get_asset_manager().get_object(item_id).map(|asset| {
                ItemFoundFlags::from_metadata(&asset.labels, asset.bag_type, asset.get_tier())
            })
        });
        if let Some(flags) = flags {
            counters.add_item(flags, rarity, count);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags(labels: &str, bag_type: i32, tier: Option<i32>) -> ItemFoundFlags {
        ItemFoundFlags::from_metadata(labels, bag_type, tier)
    }

    #[test]
    fn white_bag_counts_ut_and_white_bag_st_reskins_only() {
        let ut = flags("EQUIPMENT,WEAPON,UT", 6, None);
        assert!(ut.white_bag);
        assert!(!ut.st);

        let st_reskin = flags("EQUIPMENT,ARMOR,ST", 6, None);
        assert!(st_reskin.white_bag);
        assert!(!st_reskin.st);

        let st_regular = flags("EQUIPMENT,ARMOR,ST", 8, None);
        assert!(!st_regular.white_bag);
        assert!(st_regular.st);

        let essence = flags("EQUIPMENT,MARK", 6, None);
        assert!(!essence.white_bag);
    }

    #[test]
    fn shiny_counts_white_and_cyan_bags_only() {
        assert!(flags("EQUIPMENT,UT,SHINY", 6, None).shiny);
        assert!(flags("EQUIPMENT,UT,SHINY", 4, None).shiny);
        assert!(!flags("EQUIPMENT,UT,SHINY", 8, None).shiny);
        assert!(!flags("EQUIPMENT,UT", 6, None).shiny);
    }

    #[test]
    fn top_tier_uses_red_bag_tier_and_slot_rules() {
        assert!(flags("EQUIPMENT,WEAPON", 9, Some(13)).top_tier);
        assert!(flags("EQUIPMENT,ARMOR", 9, Some(14)).top_tier);
        assert!(flags("EQUIPMENT,ABILITY", 9, Some(7)).top_tier);
        assert!(flags("EQUIPMENT,RING", 9, Some(7)).top_tier);

        assert!(!flags("EQUIPMENT,WEAPON", 9, Some(12)).top_tier);
        assert!(!flags("EQUIPMENT,ABILITY", 9, Some(8)).top_tier);
        assert!(!flags("EQUIPMENT,WEAPON", 9, Some(7)).top_tier);
        assert!(!flags("EQUIPMENT,WEAPON", 6, Some(13)).top_tier);
    }

    #[test]
    fn accumulation_splits_legendary_and_divine_and_counts_each_item() {
        let ut = flags("EQUIPMENT,WEAPON,UT,SHINY", 6, None);
        let mut counters = ItemsFoundCounters::default();
        counters.add_item(ut, 0, 2);
        counters.add_item(ut, 3, 1);
        counters.add_item(ut, 4, 3);

        assert_eq!(
            counters.white_bag,
            ItemFoundGroup {
                total: 6,
                legendary: 1,
                divine: 3
            }
        );
        assert_eq!(
            counters.shiny,
            ItemFoundGroup {
                total: 6,
                legendary: 1,
                divine: 3
            }
        );
        assert_eq!(counters.st, ItemFoundGroup::default());
    }
}
