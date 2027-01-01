//! Object and tile asset definitions.
//!
//! Parses ObjectID.list and TileID.list files generated from RotMG game assets.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use super::stat_bonus::{StatBonuses, StatKind};

/// Display-name overrides, keyed by item ID.
///
/// Some items share an in-game `display_name` with another item despite being
/// distinct:
/// - id 37689: the rare "troll" Fool's Prism variant (id_name "Fooled Prism")
///   shares display_name "Fool's Prism" with the real item.
/// - id 1230: a legacy grey-release Sword of the Colossus Shiny, no longer
///   obtainable, shares display_name with the current Sword of the Colossus Shiny.
/// - id 37518: a legacy non-droppable Trap of the Vile Spirit variant,
///   mistakenly released as a craftable shiny and no longer obtainable,
///   shares display_name with the current Trap of the Vile Spirit.
/// - id 5338: Vial of Soul Extract Shiny shares display_name with non-shiny 23743.
/// - ids 17564/5346/17565: Killer Bee Queen's Beehemoth Quiver (+ shiny) and
///   Armor drop the plain "Beehemoth" display_name in-game, but are commonly
///   known as "Green Beehemoth" (id_name still tags them "EH Green ...").
fn name_override(item_id: i32) -> Option<&'static str> {
    match item_id {
        37689 => Some("Fooled Prism"),
        1230 => Some("Legacy Sword of the Colossus Shiny"),
        37518 => Some("Not Shiny Trap of the Vile Spirit"),
        5338 => Some("Vial of Soul Extract Shiny"),
        17564 => Some("Green Beehemoth Quiver"),
        5346 => Some("Green Beehemoth Quiver (Shiny)"),
        17565 => Some("Green Beehemoth Armor"),
        _ => None,
    }
}

/// Sprite-texture overrides, keyed by object id, for objects whose intended
/// display sprite is NOT their first listed texture.
///
/// RotMG flattens every texture an object references into one list, and
/// RealmHound renders the first entry ([`ObjectAsset::primary_texture`]). A few
/// setpiece bosses list their grave / spawner art first and the actual
/// character sprite last, so the first texture is the wrong art:
/// - id 21943 (New Kage Kami): lists its graveyard/spawner tiles first; the
///   real character sprite is `deadChurchChars16x16` at the end of the list.
/// - ids 22019 / 3423 (New Pentaract / Pentaract encounter): render as the tiny
///   Pentaract Eye by default; show the Pentaract Tower sprite instead
///   (`lofiChar216x16:0x38`, matching object 3422 "Pentaract Tower").
/// - id 23509 (Overseer Eyesmall / SpecPen Overseer Minion 1): its texture list
///   starts with `invisible:0`, so the aggregated row renders blank; show the
///   first real eyesmall body frame (`specPenObjects8x8:316`) instead.
/// - id 33120 (Tablet of the Monarchy / Shatters Gauntlet Objective): its
///   primary texture is the first "Rise" animation frame (a barely-risen
///   sliver, `theShattersObjects16x16:0x2be`); show the fully-risen "Full"
///   frame (`0x2c7`) that matches the tablet's in-game/RealmEye look.
///
/// Returns the `(sheet, index)` to render instead.
pub fn sprite_texture_override(id: i32) -> Option<(&'static str, i32)> {
    match id {
        21943 => Some(("deadChurchChars16x16", 3)),
        22019 | 3423 => Some(("lofiChar216x16", 0x38)),
        23509 => Some(("specPenObjects8x8", 316)),
        33120 => Some(("theShattersObjects16x16", 0x2c7)),
        _ => None,
    }
}

/// Texture reference within a sprite atlas.
#[derive(Debug, Clone)]
pub struct ObjectTexture {
    /// Sprite sheet name (e.g., "lofiObj", "lofiObj2")
    pub name: String,
    /// Index within the sprite sheet
    pub index: i32,
}

/// Projectile damage data for weapons.
#[derive(Debug, Clone)]
pub struct Projectile {
    /// Minimum damage
    pub min_damage: i32,
    /// Maximum damage
    pub max_damage: i32,
    /// Whether projectile pierces armor
    pub armor_piercing: bool,
    /// Slot type for the weapon
    pub slot_type: i32,
    /// Display name from XML `displayId` attribute (summon projectile variants).
    pub display_id: Option<String>,
    /// Whether this projectile is hidden from the in-game tooltip.
    pub ignore_on_tooltip: bool,
}

/// Lethal Strike proc parameters from a cloak's `OnConditionEndActivate`
/// element in equip.xml. Present only on rogue cloaks that grant the buff.
///
/// The buff adds bonus damage to each shot fired during the 2.4s window after
/// exiting sneak, and spawns two side projectiles that each deal that same
/// bonus. The bonus vs a target with defense `d`, at effective wisdom `wis`, is:
///
/// ```text
/// w    = max(0, wis - stat_mod_scaling_min)
/// flat = ignore_flat + stat_mod_flat * w
/// perc = ignore_perc + stat_mod_perc * w
/// bonus = flat + perc * d
/// ```
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LethalStrikeParams {
    pub ignore_flat: f32,
    pub ignore_perc: f32,
    pub stat_mod_flat: f32,
    pub stat_mod_perc: f32,
    pub stat_mod_scaling_min: f32,
    /// The stat that drives the scaling bonus (usually WIS, but some UT cloaks
    /// use DEF or other stats).
    pub scaling_stat: ScalingStat,
    /// Duration of the Lethal Strike window in seconds (from the
    /// `OnConditionEndActivate` `duration` attribute).
    pub duration: f32,
    /// Number of extra projectiles fired per weapon shot during the LS window
    /// (sum of `numShots` across the item's `OnPlayerShootActivate BulletCreate`
    /// entries).
    pub extra_shots: i32,
    /// True when the item grants LS on every shot (`OnPlayerShootActivate
    /// LethalStrike`), rather than only after exiting sneak
    /// (`OnConditionEndActivate LethalStrike`). The on-shoot form is active for
    /// as long as its required condition is held, so it has no separate window.
    pub on_shoot: bool,
    /// Primary condition bit the on-shoot LS requires (`0` = none). Cloak of
    /// the Deep requires Stasis Immune, which is only set while the ability key
    /// is held.
    pub required_condition_bit: i32,
}

/// The player stat that scales an ability effect, from the equip.xml
/// `scalingStat` attribute. Read from assets so stat dependencies are never
/// hardcoded (e.g. tiered orbs scale WIS, Command Cornea scales MAXMP, Orb of
/// Conflict scales ATT, Enchantment Orb scales DEX, Orb of Conquest scales DEF).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScalingStat {
    Wisdom,
    Attack,
    Defense,
    Dexterity,
    Vitality,
    Speed,
    MaxMp,
    MaxHp,
}

impl ScalingStat {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_uppercase().as_str() {
            "WIS" | "WISDOM" => Some(Self::Wisdom),
            "ATT" | "ATTACK" => Some(Self::Attack),
            "DEF" | "DEFENSE" => Some(Self::Defense),
            "DEX" | "DEXTERITY" => Some(Self::Dexterity),
            "VIT" | "VITALITY" => Some(Self::Vitality),
            "SPD" | "SPEED" => Some(Self::Speed),
            "MAXMP" | "MAXMANA" | "MP" => Some(Self::MaxMp),
            // "MAHMP" is not a typo here: it is what five items in the live
            // game data actually declare, and dropping it silently zeroed their
            // scaling.
            "MAXHP" | "MAX_HP" | "HP" | "MAHMP" => Some(Self::MaxHp),
            _ => None,
        }
    }

    /// Short display label matching the stat potion abbreviations.
    pub fn label(self) -> &'static str {
        match self {
            Self::Wisdom => "WIS",
            Self::Attack => "ATT",
            Self::Defense => "DEF",
            Self::Dexterity => "DEX",
            Self::Vitality => "VIT",
            Self::Speed => "SPD",
            Self::MaxMp => "MP",
            Self::MaxHp => "HP",
        }
    }
}

/// `DetonateHex` AoE from an orb's `<Activate>` element. On ability use, every
/// enemy within `radius` of the target takes damage scaled by the hex stacks it
/// carries. This blast is NOT armor-piercing (regular orb AoE respects defense).
///
/// Damage vs an enemy carrying `stacks` hex, at effective scaling stat `s`:
///
/// ```text
/// sb   = max(0, s - stat_mod_scaling_min)
/// base = base_damage  + stat_mod_base_damage  * sb
/// per  = stack_damage + stat_mod_stack_damage * sb
/// dmg  = (base + per * stacks) * (1 + stack_multiplier * stacks)
/// r    = radius + stat_mod_radius * sb
/// ```
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DetonateHexEffect {
    pub radius: f32,
    pub base_damage: f32,
    pub stack_damage: f32,
    pub stack_multiplier: f32,
    pub scaling_stat: Option<ScalingStat>,
    pub stat_mod_scaling_min: f32,
    pub stat_mod_base_damage: f32,
    pub stat_mod_stack_damage: f32,
    pub stat_mod_radius: f32,
}

impl DetonateHexEffect {
    fn stat_bonus(&self, stat: i32) -> f32 {
        (stat as f32 - self.stat_mod_scaling_min).max(0.0)
    }

    /// Effective blast radius (tiles) at scaling stat `stat`.
    pub fn radius_for(&self, stat: i32) -> f32 {
        self.radius + self.stat_mod_radius * self.stat_bonus(stat)
    }

    /// Pre-defense AoE damage to one enemy carrying `stacks` hex.
    pub fn damage_for(&self, stat: i32, stacks: u32) -> i32 {
        let sb = self.stat_bonus(stat);
        let base = self.base_damage + self.stat_mod_base_damage * sb;
        let per = self.stack_damage + self.stat_mod_stack_damage * sb;
        let n = stacks as f32;
        ((base + per * n) * (1.0 + self.stack_multiplier * n))
            .round()
            .max(0.0) as i32
    }

    /// Base blast damage (0 hex stacks) at scaling stat `stat`.
    pub fn base_for(&self, stat: i32) -> i32 {
        (self.base_damage + self.stat_mod_base_damage * self.stat_bonus(stat))
            .round()
            .max(0.0) as i32
    }

    /// Additional blast damage per hex stack at scaling stat `stat` (the
    /// `stackMultiplier` compounding, if any, is not folded in here).
    pub fn per_stack_for(&self, stat: i32) -> i32 {
        (self.stack_damage + self.stat_mod_stack_damage * self.stat_bonus(stat))
            .round()
            .max(0.0) as i32
    }
}

/// `PoisonGrenade` from an orb's `<Activate>` (or `<OnDetonateHexActivate>`)
/// element. `total_damage` is the GRAND total dealt to each enemy in radius,
/// of which `impact_damage` lands immediately and the remainder is a
/// damage-over-time across `duration_s` seconds. Poison is armor-piercing and,
/// if applied before an enemy turns invulnerable, keeps ticking through invuln.
///
/// Stat scaling (verified against Command Cornea's in-game tooltip): the two
/// DAMAGE stat mods are applied at 1/10 per stat point above
/// `stat_mod_scaling_min`, while the radius stat mod is applied directly:
///
/// ```text
/// sb     = max(0, stat - stat_mod_scaling_min)
/// impact = impact_damage + (stat_mod_impact_damage / 10) * sb
/// total  = total_damage  + (stat_mod_damage        / 10) * sb   // impact included
/// dot    = total - impact                                       // over duration_s
/// radius = radius + stat_mod_radius * sb
/// ```
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PoisonGrenadeEffect {
    pub radius: f32,
    pub impact_damage: f32,
    pub total_damage: f32,
    pub duration_s: f32,
    pub scaling_stat: Option<ScalingStat>,
    pub stat_mod_scaling_min: f32,
    pub stat_mod_damage: f32,
    pub stat_mod_impact_damage: f32,
    pub stat_mod_radius: f32,
}

/// Divisor applied to `PoisonGrenade` damage stat mods (per stat point). The
/// game's Command Cornea tooltip computes impact `1000 + 1.5*(MP-300)` from
/// `statModImpactDamage=15` and total `1500 + 5*(MP-300)` from
/// `statModDamage=50`, i.e. the raw XML stat mod divided by 10.
const POISON_STAT_MOD_DIVISOR: f32 = 10.0;

/// Interval between poison damage-over-time ticks (one server game tick).
const POISON_TICK_S: f32 = 0.2;

impl PoisonGrenadeEffect {
    fn stat_bonus(&self, stat: i32) -> f32 {
        (stat as f32 - self.stat_mod_scaling_min).max(0.0)
    }

    pub fn radius_for(&self, stat: i32) -> f32 {
        self.radius + self.stat_mod_radius * self.stat_bonus(stat)
    }

    /// Immediate impact damage (armor-piercing) at scaling stat `stat`.
    pub fn impact_for(&self, stat: i32) -> i32 {
        (self.impact_damage
            + (self.stat_mod_impact_damage / POISON_STAT_MOD_DIVISOR) * self.stat_bonus(stat))
        .round()
        .max(0.0) as i32
    }

    /// Grand total damage (impact + DoT) delivered to one enemy, at stat `stat`.
    pub fn total_for(&self, stat: i32) -> i32 {
        (self.total_damage
            + (self.stat_mod_damage / POISON_STAT_MOD_DIVISOR) * self.stat_bonus(stat))
        .round()
        .max(0.0) as i32
    }

    /// The damage-over-time portion (grand total minus the immediate impact),
    /// spread across `duration_s`.
    pub fn dot_over_time_for(&self, stat: i32) -> i32 {
        (self.total_for(stat) - self.impact_for(stat)).max(0)
    }

    /// Damage a single application actually DELIVERS to one enemy at `stat`.
    ///
    /// The DoT ticks once per 200ms server tick and the final expiry tick never
    /// lands, so a poison of `duration_s` fires `ceil(duration/0.2) - 1` ticks
    /// instead of the nominal `duration/0.2`. A 1.0s poison therefore delivers
    /// only 4 of its 5 nominal DoT ticks (4/5 of the DoT). Verified against live
    /// captures: Toxic Toad at ATT 74 delivers 868, not the nominal 990.
    pub fn delivered_total_for(&self, stat: i32) -> i32 {
        let impact = self.impact_for(stat);
        let dot_nominal = (self.total_for(stat) - impact).max(0);
        if self.duration_s <= 0.0 || dot_nominal == 0 {
            return impact + dot_nominal;
        }
        // Ticks at k*0.2 for k >= 1 while k*0.2 < duration (expiry tick dropped).
        let ticks_fired = ((self.duration_s / POISON_TICK_S) - 1e-4).floor().max(0.0);
        let delivered_dot = dot_nominal as f32 * (POISON_TICK_S * ticks_fired / self.duration_s);
        impact + delivered_dot.round().max(0.0) as i32
    }
}

/// What triggers a native item proc (`OnPlayerShootActivate` /
/// `OnEnemyHitActivate` in equip.xml).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcTrigger {
    /// Fires when the player shoots (`OnPlayerShootActivate`).
    OnShoot,
    /// Fires when a shot hits an enemy (`OnEnemyHitActivate`).
    OnHit,
}

/// A `Bleeding` condition applied by a weapon's projectile: an armor-piercing
/// damage-over-time that drains a fixed `dmg_per_sec` HP while active. Bleeding
/// is a binary on/off condition -- it does NOT stack and does NOT scale with
/// stats -- so under sustained fire (reapplied faster than it expires) it just
/// contributes a flat `dmg_per_sec` to weapon DPS.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BleedingEffect {
    /// HP drained per second while the condition is active (default 20 when the
    /// XML omits `amount`).
    pub dmg_per_sec: f32,
    /// How long a single application keeps the condition active, in seconds.
    pub duration_s: f32,
}

/// The damaging payload of a native item proc. Source-agnostic so the same
/// model can back both native weapon procs (equip.xml) and, later, enchantment
/// procs (the `Add*Activate` mutators in enchantments.xml).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ProcEffect {
    /// A thrown poison burst (armor-piercing impact + DoT).
    Poison(PoisonGrenadeEffect),
    /// A projectile-applied `Bleeding` condition (armor-piercing flat DoT).
    Bleeding(BleedingEffect),
}

/// A native item proc parsed from an `OnPlayerShootActivate` /
/// `OnEnemyHitActivate` element: a damaging effect that fires on a trigger,
/// throttled by `proc_rate` (0..1 activation chance) and `cooldown` (seconds).
#[derive(Debug, Clone, PartialEq)]
pub struct WeaponProc {
    pub trigger: ProcTrigger,
    /// Activation chance per eligible trigger, clamped to `[0, 1]`.
    pub proc_rate: f32,
    /// Seconds between activations; `0` means it can fire on every trigger.
    pub cooldown: f32,
    /// Gating condition (e.g. `LethalStrike`, `Berserk`); `None` for an
    /// unconditional proc. Conditional procs are excluded from steady-state DPS.
    pub required_conditions: Option<String>,
    pub effect: ProcEffect,
}

/// A `PoisonGrenade` that fires only when a `DetonateHex` consumes a hex count in
/// `[min_hex, max_hex]` on an enemy (Command Cornea's per-threshold poison
/// bursts).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HexThresholdPoison {
    pub min_hex: u32,
    pub max_hex: u32,
    pub grenade: PoisonGrenadeEffect,
}

/// A projectile-burst ability (`Shoot` / `BulletNova`) whose per-shot damage is
/// the item's `<Projectile>` range plus a flat stat-mod bonus per point of the
/// scaling stat above a floor. Covers Wizard's spell bomb, orb hex-consume
/// bursts (e.g. Orb of Conquest's spiraling projectiles), etc.
///
/// Per-shot damage at effective scaling stat `s`:
/// ```text
/// sb    = max(0, s - stat_mod_scaling_min)
/// dmg   = base_damage + stat_mod_damage * sb          // base = min..max projectile
/// shots = num_shots  + floor(stat_mod_num_shots * sb)
/// ```
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProjectileBurstEffect {
    pub min_damage: f32,
    pub max_damage: f32,
    pub num_shots: i32,
    pub armor_piercing: bool,
    pub scaling_stat: Option<ScalingStat>,
    pub stat_mod_scaling_min: f32,
    pub stat_mod_damage: f32,
    pub stat_mod_num_shots: f32,
}

impl ProjectileBurstEffect {
    fn sb(&self, s: i32) -> f32 {
        (s as f32 - self.stat_mod_scaling_min).max(0.0)
    }
    /// Minimum per-shot damage at scaling stat `s`.
    pub fn min_for(&self, s: i32) -> i32 {
        (self.min_damage + self.stat_mod_damage * self.sb(s))
            .round()
            .max(0.0) as i32
    }
    /// Maximum per-shot damage at scaling stat `s`.
    pub fn max_for(&self, s: i32) -> i32 {
        (self.max_damage + self.stat_mod_damage * self.sb(s))
            .round()
            .max(0.0) as i32
    }
    /// Number of projectiles fired at scaling stat `s`.
    pub fn shots_for(&self, s: i32) -> i32 {
        (self.num_shots as f32 + (self.stat_mod_num_shots * self.sb(s)).floor()).max(0.0) as i32
    }
}

/// A `Heal` / `Magic` (MP) restore ability. `amount` is the base restore; some
/// tomes/seals scale it by `stat_mod_amount` per point of the scaling stat above
/// `stat_mod_scaling_min` (WIS on nearly all). Unlike poison, the stat mod is
/// applied directly (no /10 divisor), matching in-game tome tooltips.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RestoreEffect {
    pub amount: f32,
    pub is_mp: bool,
    pub scaling_stat: Option<ScalingStat>,
    pub stat_mod_scaling_min: f32,
    pub stat_mod_amount: f32,
}

impl RestoreEffect {
    /// Amount restored at scaling stat `s`.
    pub fn amount_for(&self, s: i32) -> i32 {
        let sb = (s as f32 - self.stat_mod_scaling_min).max(0.0);
        (self.amount + self.stat_mod_amount * sb).round().max(0.0) as i32
    }
}

/// A `Lightning` chain (Sorcerer scepter). It has two damage components:
///
/// - The **chain** ("Lightning") hits up to `max_targets` enemies for
///   `total_damage`, reduced by `decr_damage` per subsequent target. Its damage
///   scales off WIS via `wis_damage_base` (per 10 WIS points) and its target
///   count off WIS via `wis_per_target` (one extra target per that many points
///   above the floor).
/// - The **shockblast** ("aoe") triggers `aoe_activation_count` times, hitting
///   `aoe_max_targets` enemies within `aoe_range` squares for `aoe_damage` each
///   time. Its damage scales off the item's `scaling_stat` via `stat_mod_damage`
///   (per 10 stat points), its target count off WIS via `stat_mod_per_target`
///   (percent per point), and its radius off WIS via `stat_mod_radius`.
///
/// Formulas verified against the in-game Scepter of Fulmination tooltip
/// (effective WIS 79): chain 150 + 60/10*(79-50) = 324 damage over
/// 5 + floor(29/6) = 9 targets; shockblast floor(60 + 14/10*29) = 100 per
/// trigger * 3 = 300, over 2 + floor(29*10/100) = 4 targets within
/// 1.5 + 0.05*29 = 2.95 squares.
///
/// Every scaling component exposes `_base`/`_bonus` accessors so the UI can
/// render the current total plus its stat-colored scaling portion.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LightningEffect {
    pub total_damage: f32,
    pub decr_damage: f32,
    pub max_targets: i32,
    // WIS scaling for the chain component.
    pub wis_damage_base: f32,
    pub wis_min: f32,
    pub wis_per_target: f32,
    // Shockblast (aoe) component.
    pub aoe_damage: f32,
    pub aoe_activation_count: i32,
    pub aoe_max_targets: i32,
    pub aoe_range: f32,
    // scaling_stat drives ONLY the shockblast damage; chain damage, all target
    // counts, and radius always scale off WIS.
    pub scaling_stat: Option<ScalingStat>,
    pub stat_mod_scaling_min: f32,
    pub stat_mod_damage: f32,
    pub stat_mod_per_target: f32,
    pub stat_mod_radius: f32,
}

impl LightningEffect {
    /// WIS points above the chain's floor (`wis_min`, falling back to the shared
    /// `stat_mod_scaling_min` when the item omits an explicit `wisMin`).
    fn wis_sb(&self, wis: i32) -> f32 {
        let floor = if self.wis_min > 0.0 {
            self.wis_min
        } else {
            self.stat_mod_scaling_min
        };
        (wis as f32 - floor).max(0.0)
    }

    /// Scaling-stat points above the shockblast floor.
    fn stat_sb(&self, stat: i32) -> f32 {
        (stat as f32 - self.stat_mod_scaling_min).max(0.0)
    }

    /// Base (unscaled) first-target chain damage.
    pub fn chain_base_damage(&self) -> i32 {
        self.total_damage.round().max(0.0) as i32
    }

    /// WIS scaling bonus to first-target chain damage.
    pub fn chain_damage_bonus(&self, wis: i32) -> i32 {
        (self.wis_damage_base / 10.0 * self.wis_sb(wis))
            .floor()
            .max(0.0) as i32
    }

    /// First-target chain damage at effective WIS (base + bonus).
    pub fn chain_damage(&self, wis: i32) -> i32 {
        self.chain_base_damage() + self.chain_damage_bonus(wis)
    }

    /// Base (unscaled) chain target count.
    pub fn chain_base_targets(&self) -> i32 {
        self.max_targets.max(0)
    }

    /// WIS scaling bonus to the chain target count.
    pub fn chain_targets_bonus(&self, wis: i32) -> i32 {
        if self.wis_per_target > 0.0 {
            (self.wis_sb(wis) / self.wis_per_target).floor() as i32
        } else {
            0
        }
    }

    /// Chain target count at effective WIS.
    pub fn chain_targets(&self, wis: i32) -> i32 {
        self.chain_base_targets() + self.chain_targets_bonus(wis)
    }

    /// Whether this ability has a shockblast (aoe) component.
    pub fn has_shockblast(&self) -> bool {
        self.aoe_damage > 0.0 && self.aoe_activation_count > 0
    }

    fn shock_per_trigger(&self, stat: i32) -> i32 {
        (self.aoe_damage + self.stat_mod_damage / 10.0 * self.stat_sb(stat))
            .floor()
            .max(0.0) as i32
    }

    /// Base (unscaled) total shockblast damage across all triggers.
    pub fn shock_base_damage(&self) -> i32 {
        (self.aoe_damage * self.aoe_activation_count as f32)
            .round()
            .max(0.0) as i32
    }

    /// Scaling-stat bonus to total shockblast damage.
    pub fn shock_damage_bonus(&self, stat: i32) -> i32 {
        (self.shock_per_trigger(stat) * self.aoe_activation_count - self.shock_base_damage()).max(0)
    }

    /// Total shockblast damage across all triggers at the scaling stat.
    pub fn shock_damage(&self, stat: i32) -> i32 {
        self.shock_per_trigger(stat) * self.aoe_activation_count
    }

    /// Total chain damage across every target it can hit, applying the
    /// per-subsequent-target falloff (each target floored at 0). Assumes the
    /// chain reaches its maximum target count.
    pub fn chain_total(&self, wis: i32) -> i32 {
        let d = self.chain_damage(wis);
        let n = self.chain_targets(wis).max(0);
        let decr = self.decr_damage.max(0.0) as i32;
        (0..n).map(|i| (d - decr * i).max(0)).sum()
    }

    /// Total shockblast damage assuming it hits the maximum number of targets.
    /// `stat` is the effective value of the shockblast's `scaling_stat`.
    pub fn shock_total(&self, stat: i32, wis: i32) -> i32 {
        if !self.has_shockblast() {
            return 0;
        }
        self.shock_damage(stat) * self.shock_targets(wis).max(0)
    }

    pub fn shock_triggers(&self) -> i32 {
        self.aoe_activation_count.max(0)
    }

    pub fn shock_base_targets(&self) -> i32 {
        self.aoe_max_targets.max(0)
    }

    /// WIS scaling bonus to the shockblast target count.
    pub fn shock_targets_bonus(&self, wis: i32) -> i32 {
        if self.stat_mod_per_target > 0.0 {
            (self.wis_sb(wis) * self.stat_mod_per_target / 100.0).floor() as i32
        } else {
            0
        }
    }

    pub fn shock_targets(&self, wis: i32) -> i32 {
        self.shock_base_targets() + self.shock_targets_bonus(wis)
    }

    /// Shockblast radius (squares) at effective WIS.
    pub fn shock_radius(&self, wis: i32) -> f32 {
        self.aoe_range + self.stat_mod_radius * self.wis_sb(wis)
    }
}

/// A `Trap` (Huntress). `total_damage` lands when the trap triggers; an optional
/// delayed `bomb_damage` follows. Both scale per point above the floor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrapEffect {
    pub total_damage: f32,
    pub radius: f32,
    pub bomb_damage: f32,
    pub bomb_count: f32,
    pub scaling_stat: Option<ScalingStat>,
    pub stat_mod_scaling_min: f32,
    pub stat_mod_trap_damage: f32,
    pub stat_mod_bomb_damage: f32,
    /// Delay from activation to the trap being placed (`throwTime`).
    pub throw_time_s: f32,
    /// How long the placed trap can remain active (`duration`).
    pub duration_s: f32,
    /// Delay after a trigger before the bomb lands (`bombDelay`).
    pub bomb_delay_s: f32,
    /// How many bomb pulses a trigger can produce (`bombTriggerCount`).
    pub bomb_trigger_count: i32,
    /// Spacing between bomb pulses (`bombTriggerPeriod`).
    pub bomb_trigger_period_s: f32,
}

impl TrapEffect {
    fn sb(&self, s: i32) -> f32 {
        (s as f32 - self.stat_mod_scaling_min).max(0.0)
    }
    pub fn trap_damage_for(&self, s: i32) -> i32 {
        (self.total_damage + self.stat_mod_trap_damage * self.sb(s))
            .round()
            .max(0.0) as i32
    }
    pub fn bomb_damage_for(&self, s: i32) -> i32 {
        (self.bomb_damage + self.stat_mod_bomb_damage * self.sb(s))
            .round()
            .max(0.0) as i32
    }

    /// How long after activation the trap's last server-applied damage packet
    /// can arrive. The trap is thrown after `throwTime`, remains placed for
    /// `duration`, and its bomb lands `bombDelay` after a trigger; additional
    /// bomb pulses are spaced by `bombTriggerPeriod`.
    pub fn server_applied_window_ms(&self) -> i64 {
        let pulses = self.bomb_trigger_count.max(1) as f32 - 1.0;
        let span = self.throw_time_s.max(0.0)
            + self.duration_s.max(0.0)
            + self.bomb_delay_s.max(0.0)
            + (pulses * self.bomb_trigger_period_s.max(0.0));
        (span * 1000.0).round().max(0.0) as i64
    }
}

/// A `VampireBlast` (skull-family). Deals `total_damage` and heals `heal`, both
/// scaling with WIS via the older `wis_damage_base` per point above `wis_min`
/// convention. `ignore_def` is armor ignored by the blast.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VampireBlastEffect {
    pub total_damage: f32,
    pub heal: f32,
    pub ignore_def: f32,
    pub radius: f32,
    pub wis_damage_base: f32,
    pub wis_min: f32,
}

impl VampireBlastEffect {
    /// Blast damage at WIS `wis` (older `wisDamageBase` per-point convention).
    pub fn damage_for(&self, wis: i32) -> i32 {
        let sb = (wis as f32 - self.wis_min).max(0.0);
        (self.total_damage + self.wis_damage_base * sb)
            .round()
            .max(0.0) as i32
    }
}

/// A `DamageNova` ability (Wizard spells, Priest tomes): a burst that emits
/// `activation_count` waves, each dealing `per_hit` damage to every enemy in
/// `radius` tiles. Damage/activations/radius scale off `scaling_stat` past
/// `stat_mod_scaling_min`. Unlike lightning shockblast, `stat_mod_damage` is
/// applied directly (no divide-by-ten).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DamageNovaEffect {
    pub activation_count: f32,
    pub time: f32,
    pub min_damage: f32,
    pub max_damage: f32,
    pub radius: f32,
    pub scaling_stat: Option<ScalingStat>,
    pub stat_mod_scaling_min: f32,
    pub stat_mod_damage: f32,
    pub stat_mod_activation_count: f32,
    pub stat_mod_radius: f32,
}

impl DamageNovaEffect {
    /// Stat points above the scaling threshold (never negative).
    fn stat_bonus(&self, stat: i32) -> f32 {
        (stat as f32 - self.stat_mod_scaling_min).max(0.0)
    }

    /// Damage of a single wave against one enemy at `stat`.
    pub fn per_hit(&self, stat: i32) -> i32 {
        let base = (self.min_damage + self.max_damage) / 2.0;
        (base + self.stat_mod_damage * self.stat_bonus(stat))
            .round()
            .max(0.0) as i32
    }

    /// Per-wave damage gained from scaling above the base average.
    pub fn per_hit_bonus(&self, stat: i32) -> i32 {
        (self.stat_mod_damage * self.stat_bonus(stat))
            .floor()
            .max(0.0) as i32
    }

    /// Number of waves emitted per use at `stat`.
    pub fn activations(&self, stat: i32) -> i32 {
        (self.activation_count + (self.stat_mod_activation_count * self.stat_bonus(stat)).floor())
            .max(0.0) as i32
    }

    /// Blast radius (tiles) at `stat`.
    pub fn radius(&self, stat: i32) -> f32 {
        self.radius + self.stat_mod_radius * self.stat_bonus(stat)
    }

    /// Total damage one enemy takes across every wave of a single use.
    pub fn total(&self, stat: i32) -> i32 {
        self.per_hit(stat) * self.activations(stat)
    }
}

/// A self stat buff (`StatBoostSelf`) or a range stat buff (`StatBoostAura`,
/// which consumable treats use): grants `amount` of `stat` for `duration`
/// seconds. `amount` may be negative (debuff trade-offs).
#[derive(Debug, Clone, PartialEq)]
pub struct StatBoostEffect {
    pub stat: String,
    pub amount: i32,
    pub duration: f32,
}

/// A self condition effect (`ConditionEffectSelf` / `Sneak`): applies `effect`
/// for `duration` seconds (e.g. Berserk, Damaging, Invisible).
#[derive(Debug, Clone, PartialEq)]
pub struct ConditionSelfEffect {
    pub effect: String,
    pub duration: f32,
}

/// An area-of-effect condition blast (`EffectBlast`): applies a condition to
/// enemies in a radius for a WIS-scaled duration (Mystic orbs, some UTs).
#[derive(Debug, Clone, PartialEq)]
pub struct EffectBlastEffect {
    pub condition: String,
    pub base_duration: f32,
    /// WIS per extra second of duration (e.g. 20 = 1s per 20 WIS above floor).
    pub wis_per_duration: f32,
    /// WIS floor below which no scaling applies.
    pub wis_min: f32,
    pub radius: f32,
}

/// A single visible projectile variant of a summoned entity.
#[derive(Debug, Clone, PartialEq)]
pub struct SummonProjectile {
    /// Display name (e.g. "green", "Red") or empty for unnamed.
    pub name: String,
    pub min_damage: f32,
    pub max_damage: f32,
    pub armor_piercing: bool,
}

/// What activates a summoned creature: the item's own use, or one of the
/// `On*Activate` procs the item carries. Mirrors the XML element names, so the
/// UI can say where a summon came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SummonTrigger {
    Use,
    OnAbilityUse,
    OnShoot,
    OnAbilitySwitch,
    OnHitTaken,
    OnEnemyHit,
    OnHexDetonate,
}

impl SummonTrigger {
    /// Short human-readable label for tooltips.
    pub fn label(self) -> &'static str {
        match self {
            SummonTrigger::Use => "on use",
            SummonTrigger::OnAbilityUse => "on ability use",
            SummonTrigger::OnShoot => "on shoot",
            SummonTrigger::OnAbilitySwitch => "on ability switch",
            SummonTrigger::OnHitTaken => "when hit",
            SummonTrigger::OnEnemyHit => "on hitting an enemy",
            SummonTrigger::OnHexDetonate => "on hex detonate",
        }
    }

    /// The XML element that carries this trigger.
    fn from_element(name: &[u8]) -> Option<Self> {
        match name {
            b"Activate" => Some(SummonTrigger::Use),
            b"OnPlayerAbilityActivate" => Some(SummonTrigger::OnAbilityUse),
            b"OnPlayerShootActivate" => Some(SummonTrigger::OnShoot),
            b"OnSwitchAbilityActivate" => Some(SummonTrigger::OnAbilitySwitch),
            b"OnPlayerHitActivate" => Some(SummonTrigger::OnHitTaken),
            b"OnEnemyHitActivate" => Some(SummonTrigger::OnEnemyHit),
            b"OnDetonateHexActivate" => Some(SummonTrigger::OnHexDetonate),
            // The `Add`-prefixed variants stack a summon rather than replacing it,
            // which is the same trigger with a different bookkeeping rule.
            b"AddOnPlayerAbilityActivate" => Some(SummonTrigger::OnAbilityUse),
            b"AddOnPlayerShootActivate" => Some(SummonTrigger::OnShoot),
            b"AddOnPlayerHitActivate" => Some(SummonTrigger::OnHitTaken),
            b"AddOnEnemyHitActivate" => Some(SummonTrigger::OnEnemyHit),
            _ => None,
        }
    }
}

/// One item that spawns a given summoned creature, as declared by the item's own
/// `<Activate>` or `On*Activate` element.
///
/// A summoned creature's object type is its identity, so this is the reverse
/// lookup that names the source of a credited summon: `Summon Bear` (`0x89b1`)
/// comes from Sovereign Mace, `MV Kimono Summon` (`0x500a`) from Flowering Kimono.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SummonSource {
    /// Object type of the item that spawns the creature.
    pub item_type: i32,
    /// The item's display name, or its object id when it has none.
    pub item_name: String,
    /// How the item spawns it.
    pub trigger: SummonTrigger,
    /// Proc chance when the XML declares one (`proc`), otherwise 1.0 for a use.
    pub chance: f32,
    /// Whether the item's own effect text says this summon deals damage.
    ///
    /// The game states a summon's damage in prose, not in an attribute: Sage's
    /// Wakibiki reads "Summon a Friendly Spirit which slows enemies and zaps them
    /// for 150 damage/sec", where the Marble Seal's Eye of Marble is only
    /// "Summon an Eye of Marble for 4.5 seconds" because it buffs allies instead
    /// of hurting anything. This flag is what keeps a buffing totem from taking
    /// credit for a spirit's hits. A summon whose text never claims damage is
    /// simply not credited packet damage -- its figure stays in the fight's
    /// unattributed packet total rather than landing on a row that cannot deal
    /// it.
    pub deals_damage: bool,
    /// How long the summoned creature lives, from the spawning element's own
    /// `lifeTime` (seconds): a Sovereign Mace's bear lives 10, a spirit 6. 0 when
    /// the element does not say, in which case a caller falls back to the shortest
    /// documented lifetime.
    pub lifetime_ms: i64,
}
/// A summoned creature (`SpawnCreep`): spawns an entity that attacks enemies
/// for its lifetime (Summoner maces, some UTs).
#[derive(Debug, Clone, PartialEq)]
pub struct SpawnCreepEffect {
    /// Display name of the summoned entity (e.g. "Bear", "Spider").
    pub display_name: String,
    /// Whether this is an undead (RaiseDead) vs a summon (SpawnCreep).
    pub is_undead: bool,
    /// Summon cost in MP-equivalent resource.
    pub summon_cost: f32,
    /// Visible projectile variants the summon can fire.
    pub projectiles: Vec<SummonProjectile>,
    /// Stat that scales the summon's damage.
    pub scaling_stat: Option<ScalingStat>,
    /// Damage bonus per stat point above the scaling floor.
    pub stat_mod_damage: f32,
    /// Stat floor below which no scaling applies.
    pub stat_mod_scaling_min: f32,
}

/// A parsed ability effect from an item's equip.xml `<Activate>` entries, in
/// addition to the orb-specific hex fields on `AbilityEffects`.
#[derive(Debug, Clone, PartialEq)]
pub enum AbilityEffect {
    /// Projectile burst (`Shoot`/`BulletNova`). For orbs, fired on hex consume
    /// within `[min_hex, max_hex]`; for spells, on every use (`0..=100`).
    ProjectileBurst {
        min_hex: u32,
        max_hex: u32,
        burst: ProjectileBurstEffect,
    },
    Restore(RestoreEffect),
    Lightning(LightningEffect),
    Trap(TrapEffect),
    VampireBlast(VampireBlastEffect),
    DamageNova(DamageNovaEffect),
    StatBoost(StatBoostEffect),
    Condition(ConditionSelfEffect),
    EffectBlast(EffectBlastEffect),
    SpawnCreep(SpawnCreepEffect),
    /// A simple duration-only effect (Decoy) with an optional movement speed.
    Decoy {
        duration: f32,
        speed: f32,
    },
    /// A blink/teleport with a maximum tile distance.
    Teleport {
        max_distance: f32,
    },
    /// Ninja star hold-and-release (`ShurikenAbility`): throws a projectile
    /// whose damage scales with a stat.
    Shuriken(ShurikenEffect),
    /// Kensei sheath dash trail damage (`ChannelDash` + `Dash`).
    DashTrail {
        damage: i32,
    },
}

/// A Ninja star (`ShurikenAbility`): hold to charge, release to throw.
/// Projectile damage = item's base `<Projectile>` range + stat-scaled bonus.
#[derive(Debug, Clone, PartialEq)]
pub struct ShurikenEffect {
    pub min_damage: f32,
    pub max_damage: f32,
    pub num_projectiles: i32,
    pub armor_piercing: bool,
    pub scaling_stat: Option<ScalingStat>,
    pub stat_mod_scaling_min: f32,
    pub stat_mod_damage: f32,
}

impl ShurikenEffect {
    fn sb(&self, s: i32) -> f32 {
        (s as f32 - self.stat_mod_scaling_min).max(0.0)
    }
    /// Minimum per-shot damage at scaling stat `s`.
    pub fn min_for(&self, s: i32) -> i32 {
        (self.min_damage + self.stat_mod_damage * self.sb(s))
            .round()
            .max(0.0) as i32
    }
    /// Maximum per-shot damage at scaling stat `s`.
    pub fn max_for(&self, s: i32) -> i32 {
        (self.max_damage + self.stat_mod_damage * self.sb(s))
            .round()
            .max(0.0) as i32
    }
}

/// A hex-stack-gated condition duration override from `OnDetonateHexActivate
/// ApplyCondition`. When a `DetonateHex` consumes at least `min_hex` stacks,
/// this condition is applied for `duration` seconds (overriding the base
/// EffectBlast duration).
#[derive(Debug, Clone, PartialEq)]
pub struct ConditionHexTier {
    pub condition: String,
    pub min_hex: u32,
    pub duration: f32,
}

/// A `<Meter>` declared by an item (druid sigils, and any other meter-gated
/// gear). The wire reports the live value in the ability slot's
/// `UniqueDataString`; this is the definition it fills against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MeterDef {
    pub id: u32,
    pub max_value: u32,
    pub start_value: u32,
}

/// The event that adds to a meter (`FillMeter`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeterFillTrigger {
    /// `OnPlayerAbilityActivate`: the item's own use.
    AbilityUse,
    /// `OnEnemyHitActivate`: one of the player's hits landed.
    EnemyHit,
    /// `OnPlayerHitActivate`: the player took a hit.
    HitTaken,
}

/// One `FillMeter` rule on an item.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MeterFill {
    pub trigger: MeterFillTrigger,
    pub meter_id: u32,
    /// `amountWorn`: added while the item is worn (the usual sigil value).
    pub amount_worn: f32,
    /// `amount`: added regardless of whether the item is worn.
    pub amount: f32,
    pub cooldown_s: f32,
}

impl MeterFill {
    /// Charge added by one qualifying event while the item is worn.
    pub fn amount_worn(&self) -> f32 {
        self.amount_worn + self.amount
    }
}

/// `BoostRange` on a switch ability: a self speed/life boost for `duration_s`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BoostRangeEffect {
    pub radius: f32,
    pub life_boost: f32,
    pub speed_boost: f32,
    pub duration: f32,
}

/// The alternate "switch" ability a meter-gated item activates when its meter
/// is full (a druid sigil's animal form).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SwitchAbility {
    pub meter_id: u32,
    /// `minimumMeter` the activation requires.
    pub minimum_meter: u32,
    /// `meterCost` the activation consumes.
    pub meter_cost: u32,
    /// `SelfTransform` skin, when the switch transforms the player.
    pub transform_skin: Option<i32>,
    /// `SelfTransform` duration, and the longest declared effect duration.
    pub duration: f32,
    /// `StatBoostSelf` buffs granted for the switch's duration.
    pub stat_boosts: Vec<StatBoostEffect>,
    /// `ConditionEffectSelf`/`Sneak` applied by the switch (e.g. a form's heal
    /// or stealth), kept out of the normal ability's effect list.
    pub conditions: Vec<ConditionSelfEffect>,
    /// `LethalStrike` granted for the switch's own duration.
    pub lethal_strike: Option<LethalStrikeParams>,
    /// `BoostRange` granted on the switch.
    pub boost_range: Option<BoostRangeEffect>,
    /// The switch form's own attack bursts (the animal-form volley), kept apart
    /// from the normal ability's bursts so a hit can be priced by the mode it
    /// was fired in.
    pub bursts: Vec<ProjectileBurstEffect>,
}

/// Locally-computable ability effects parsed from an item's equip.xml entry.
/// Used to self-compute AoE ability damage/heals/buffs that never appear in
/// packets, and to display an ability readout on the character stats page.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AbilityEffects {
    /// Whether equipping this ability applies Hex on the player's enemy hits.
    pub applies_hex: bool,
    /// The on-use `DetonateHex` AoE, if any.
    pub detonate_hex: Option<DetonateHexEffect>,
    /// `PoisonGrenade`s thrown on every ability use.
    pub poison_grenades: Vec<PoisonGrenadeEffect>,
    /// Extra `PoisonGrenade`s fired per-enemy at specific consumed-hex thresholds.
    pub on_detonate_poison: Vec<HexThresholdPoison>,
    /// Hex-stack-gated condition overrides (e.g. Slowed at 25/50 stacks).
    pub condition_hex_tiers: Vec<ConditionHexTier>,
    /// `<Meter>` definitions. Empty for items with no meter.
    pub meters: Vec<MeterDef>,
    /// `FillMeter` rules, one per declaring trigger.
    pub fills: Vec<MeterFill>,
    /// The meter-gated switch ability, when the item has one.
    pub switch: Option<SwitchAbility>,
    /// Bursts fired by the normal (charging-mode) ability. `effects` also holds
    /// them for the readout; this split is what lets a hit be priced by mode.
    pub normal_bursts: Vec<ProjectileBurstEffect>,
    /// Additional typed effects (damage/heal/buff/mobility) for the readout.
    pub effects: Vec<AbilityEffect>,
    /// External object types referenced by this item's `BulletCreate`
    /// activations (`<Activate type="0x...">BulletCreate</Activate>`). Shots
    /// whose packet names one of these containers (Midnight Star's afterimage
    /// proc items, for example) still belong to this ability item.
    pub bullet_create_children: Vec<i32>,
}

impl AbilityEffects {
    /// Whether this item self-computes any attributable damage.
    pub fn deals_damage(&self) -> bool {
        self.detonate_hex.is_some()
            || !self.poison_grenades.is_empty()
            || !self.on_detonate_poison.is_empty()
    }

    /// Whether this item produced any readable effect (damage, heal, buff, etc.).
    pub fn has_readout(&self) -> bool {
        self.deals_damage()
            || !self.effects.is_empty()
            || !self.meters.is_empty()
            || self.switch.is_some()
    }

    /// The item's primary meter, if it declares one.
    pub fn meter(&self) -> Option<&MeterDef> {
        self.meters.first()
    }

    /// Whether this item is meter-gated (a druid sigil or similar).
    pub fn has_meter(&self) -> bool {
        !self.meters.is_empty()
    }

    /// How long the switch ability lasts, in milliseconds.
    pub fn switch_duration_ms(&self) -> Option<i64> {
        self.switch
            .as_ref()
            .map(|s| (s.duration.max(0.0) * 1000.0) as i64)
            .filter(|&ms| ms > 0)
    }

    /// How long after an activation this ability can still be the source of a
    /// bulletless `DamagePacket`, or `None` when the ability declares no
    /// server-applied damage at all -- in which case any packet credited to it
    /// would be a misattribution.
    ///
    /// The wire carries no ability id, so this declared duration is the only
    /// honest way to decide which activation owns a packet: a `DamageNova`
    /// (Sporous Spray's mushroom, for one) runs `activation_count` waves `time`
    /// seconds apart, and a poison ticks for its own duration.
    pub fn server_applied_damage_window_ms(&self) -> Option<i64> {
        /// Grace for network/packet latency beyond the last declared wave.
        const GRACE_MS: i64 = 600;

        let mut window: Option<i64> = None;
        for effect in &self.effects {
            let span = match effect {
                AbilityEffect::DamageNova(nova) => {
                    (nova.activation_count.max(1.0) * nova.time.max(0.0) * 1000.0) as i64
                }
                // A trap's damage is owner-credited packet damage too: the
                // placed trap explodes when an enemy steps on it and its bomb
                // lands later, both as bulletless `DamagePacket`s.
                AbilityEffect::Trap(trap) => trap.server_applied_window_ms(),
                _ => 0,
            };
            if span > 0 {
                window = Some(window.unwrap_or(0).max(span));
            }
        }
        for grenade in &self.poison_grenades {
            let span = (grenade.duration_s.max(0.0) * 1000.0) as i64;
            window = Some(window.unwrap_or(0).max(span));
        }
        if self.detonate_hex.is_some() || !self.on_detonate_poison.is_empty() {
            window = Some(window.unwrap_or(0));
        }
        window.map(|ms| ms + GRACE_MS)
    }
}

/// Asset data for a game object (item, enemy, NPC, etc.).
#[derive(Debug, Clone)]
pub struct ObjectAsset {
    /// Object type ID (hex value from game)
    pub id: i32,
    /// Internal ID name (e.g., "SwordOfExample")
    pub id_name: String,
    /// Display name shown to players (e.g., "Sword of Example")
    pub display_name: String,
    /// Object class (Equipment, Character, Portal, etc.)
    pub class: String,
    /// Object group (Weapon, Armor, Ring, etc.)
    pub group: String,
    /// Labels/tags (UT, ST, etc.)
    pub labels: String,
    /// Texture references for sprite rendering
    pub textures: Vec<ObjectTexture>,
    /// Projectile data for weapons
    pub projectiles: Vec<Projectile>,
    /// Mask texture for dye/cloth rendering (applied with tex1/tex2 color)
    pub mask: Option<ObjectTexture>,
    /// Tex1 color value (clothing dye/cloth pattern, 0 = none)
    pub tex1: u32,
    /// Tex2 color value (accessory dye/cloth pattern, 0 = none)
    pub tex2: u32,
    /// SlotType from game data (determines equipment category: 1=Sword, 9=Ring, etc.)
    pub slot_type: i32,
    /// Base defense from game data (enemy DEF; reduces our self-computed hits, 0 = none/unknown)
    pub defense: i32,
    /// Enemy collision hitbox scale (`CustomHitbox scale` in the object XML;
    /// Deca's per-enemy hitbox multiplier). Defaults to 1.0 when absent. Used to
    /// size the target circle when testing whether Lethal Strike side procs land.
    pub hitbox_scale: f32,
    /// Equipment tier (0-14 for tiered items, None for UT/ST)
    pub tier: Option<i32>,
    /// Feed power value (from XML)
    pub feed_power: i32,
    /// Fame bonus percentage (XPBonus from XML)
    pub fame_bonus: i32,
    /// Bag type for loot drops (1-9)
    pub bag_type: i32,
    /// ST set name (from equip.xml setName attribute)
    pub set_name: Option<String>,
    /// Lethal Strike proc params (rogue cloaks only; from equip.xml)
    pub lethal_strike: Option<LethalStrikeParams>,
    /// Forge/tooltip category icon frame index into the CollectionIcon sheet
    /// (from equip.xml `collectionIcon` attribute). Groups items into in-game
    /// forge categories; `None` if the item has no category icon.
    pub collection_icon: Option<i32>,
    /// Primary-attack fire-rate multiplier (`<RateOfFire>` in equip.xml).
    /// Defaults to 1.0 when absent. 1.0 = the weapon's base rate.
    pub rate_of_fire: f32,
    /// Projectiles fired per shot (`<NumProjectiles>` in equip.xml). Defaults
    /// to 1 when absent.
    pub num_projectiles: i32,
    /// Flat stat bonuses granted while equipped (`<ActivateOnEquip stat=..
    /// amount=..>IncrementStat` in equip.xml).
    pub stat_bonuses: StatBonuses,
    /// Native procs from `OnPlayerShootActivate`/`OnEnemyHitActivate` that add
    /// damage beyond the weapon's base projectiles (e.g. Doku No Ken's poison
    /// burst). Empty for items without damaging procs.
    pub weapon_procs: Vec<WeaponProc>,
}

impl ObjectAsset {
    /// Get the best display name for this object.
    /// Falls back to a humanized `id_name` if `display_name` is empty or is an
    /// unresolved localization key (e.g., `{textiles.Small_Gemsbok_Cloth}`).
    ///
    /// Some item IDs share the same in-game `display_name` as a different,
    /// distinguishable item (e.g. a rare "troll" variant, or a legacy
    /// non-obtainable reskin). `name_override` disambiguates those so they
    /// display correctly everywhere (Trophy Hall, vault, characters, etc.).
    pub fn name(&self) -> &str {
        if let Some(overridden) = name_override(self.id) {
            return overridden;
        }
        if self.display_name.is_empty()
            || (self.display_name.starts_with('{') && self.display_name.ends_with('}'))
        {
            &self.id_name
        } else {
            &self.display_name
        }
    }

    /// Get the primary texture for this object.
    pub fn primary_texture(&self) -> Option<&ObjectTexture> {
        self.textures.first()
    }

    /// Check if this is an equipment item.
    pub fn is_equipment(&self) -> bool {
        self.class == "Equipment"
    }

    /// Check if this is a consumable.
    pub fn is_consumable(&self) -> bool {
        self.class == "Consumable" || self.class == "Potion"
    }

    /// Check if labels contain an exact tag (comma-separated).
    fn has_label(&self, tag: &str) -> bool {
        self.labels.split(',').any(|l| l == tag)
    }

    /// Check if this is a shiny item (has SHINY tag in labels).
    pub fn is_shiny(&self) -> bool {
        self.has_label("SHINY")
    }

    /// Check if this is a Legendary rarity item (has LEGENDARY tag in labels).
    pub fn is_legendary(&self) -> bool {
        self.has_label("LEGENDARY")
    }

    /// Check if this is a Divine rarity item (has DIVINE tag in labels).
    pub fn is_divine(&self) -> bool {
        self.has_label("DIVINE")
    }

    /// Check if this is a Legendary+ rarity item (Legendary or Divine).
    pub fn is_legendary_plus(&self) -> bool {
        self.is_legendary() || self.is_divine()
    }

    /// Check if this is a UT (Untiered) equipment item.
    /// Must have UT tag but NOT be a consumable (ichors, effusions, etc. don't count).
    pub fn is_ut(&self) -> bool {
        self.has_label("UT") && !self.has_label("CONSUMABLE")
    }

    /// Check if this is an ST (Set Tier) equipment item.
    pub fn is_st(&self) -> bool {
        self.has_label("ST")
    }

    /// Check if this is a forge Blueprint. Blueprints unlock/craft forge items
    /// and carry the same `collectionIcon` category as the dungeon they belong
    /// to, so they participate in the forge-category filter alongside UT items.
    /// Detected by the game's `Blueprint_N` id naming.
    pub fn is_blueprint(&self) -> bool {
        self.id_name.to_lowercase().contains("blueprint")
    }

    /// Check if this is a dungeon-specific upgrade material (e.g. Vial of Soul
    /// Extract, Kogbold Enhancement Core) - not UT/ST but still a collectible drop.
    pub fn is_upgrade_material(&self) -> bool {
        self.has_label("UPGRADECORE")
    }

    /// Check if this is a tiered equipment item (T0-T14).
    pub fn is_tiered(&self) -> bool {
        self.has_label("TIERED")
    }

    /// Get the equipment tier (0-14) if this is a tiered item.
    /// Returns None for UT/ST items.
    pub fn get_tier(&self) -> Option<i32> {
        if self.tier.is_some() {
            return self.tier;
        }
        // Fallback: parse from labels (T0, T1, ..., T14)
        if !self.is_tiered() {
            return None;
        }
        for label in self.labels.split(',') {
            if label.starts_with('T') && label.len() <= 3 {
                if let Ok(t) = label[1..].parse::<i32>() {
                    if (0..=14).contains(&t) {
                        return Some(t);
                    }
                }
            }
        }
        None
    }

    /// Check if this item has mask/dye rendering data.
    pub fn has_dye_data(&self) -> bool {
        self.mask.is_some() && (self.tex1 != 0 || self.tex2 != 0)
    }

    /// Decode the primary Tex1/Tex2 value into a [`TexInfo`].
    /// Prefers `tex1` when non-zero, otherwise `tex2`.
    pub fn tex_info(&self) -> TexInfo {
        let tex = if self.tex1 != 0 { self.tex1 } else { self.tex2 };
        decode_tex(tex)
    }
}

/// Asset data for a ground tile.
#[derive(Debug, Clone)]
pub struct TileAsset {
    /// Tile type ID
    pub id: i32,
    /// Internal ID name
    pub id_name: String,
    /// Damage when walking on tile (0 for safe tiles)
    pub damage: i32,
    /// Texture references
    pub textures: Vec<ObjectTexture>,
}

/// Collection of loaded object assets with efficient lookup.
#[derive(Debug, Default)]
pub struct ObjectList {
    /// Map from object ID to asset data
    objects: HashMap<i32, ObjectAsset>,
    /// Map from id_name to object ID for name lookups
    name_to_id: HashMap<String, i32>,
    /// Map from lowercased display_name to object ID. Prefers `Character`-class
    /// objects (enemies) so killer-name lookups resolve to the monster sprite.
    display_to_id: HashMap<String, i32>,
    /// Map from a forge Blueprint's object ID to the internal `id` of the item
    /// it unlocks, parsed from `<Activate id="X">UnlockForgeBlueprint</Activate>`
    /// in equip.xml. Authoritative (the blueprint's display name doesn't always
    /// match the unlocked item's name).
    blueprint_unlock: HashMap<i32, String>,
    /// Map from a cosmetic unlocker item's object ID to the cosmetic object it
    /// unlocks, parsed from `<Activate skinType="N">UnlockSkin</Activate>` in
    /// `equipSkins.xml`. Skin *items* ("Royal Sorcerer Skin", Equipment class)
    /// are a different object from the skin they grant, and char/list's
    /// `OwnedSkins` lists the latter.
    skin_unlock: HashMap<i32, i32>,
    /// Map from a pet-stone item's object ID to the pet-skin type id it unlocks,
    /// parsed from `<Activate skinType="N">UnlockPetSkin</Activate>`. Pet stones
    /// are the "Mini Sphinx Pet Stone" shape: a consumable Equipment item whose
    /// use adds that skin to the Pet Wardrobe. Lives in `pets.xml` (and a few in
    /// `equip.xml`).
    pet_skin_unlock: HashMap<i32, i32>,
    /// Map from ability-item object ID to its locally-computable damaging
    /// effects (DetonateHex / PoisonGrenade), parsed from equip.xml. Only items
    /// that apply hex or deal ability damage are present.
    ability_effects: HashMap<i32, AbilityEffects>,
    /// Map from item object ID to its `IncrementStatRelative` equip effects,
    /// each `(stat, percent, stat_relative_to)`: adds `percent`% of the wearer's
    /// `stat_relative_to` value to `stat`. Only items with such effects appear.
    stat_relatives: HashMap<i32, Vec<(StatKind, f32, StatKind)>>,
    /// Map from a weapon's object ID to the ordered `<Projectile>` index each of
    /// its `<Subattack>` patterns fires (equip.xml `projectileId` attribute). The
    /// client's `PlayerShoot.projectileId` is the *subattack* index, so weapons
    /// with more subattacks than projectiles (longbows: 3 patterns, all firing
    /// projectile 0) need this mapping to resolve their damage. Only weapons
    /// whose subattack list is present and non-trivial appear.
    subattack_projectiles: HashMap<i32, Vec<i32>>,
    /// Items that declare an `OnPlayerShootActivate` proc, i.e. effects that fire
    /// alongside every weapon shot rather than on activation (Tome of Holy
    /// Furor's Holy Barrage, a cloak's Lethal Strike side procs). Their shots
    /// belong to the weapon they fired alongside, not to an ability activation.
    on_shoot_proc_items: std::collections::HashSet<i32>,
    /// Object types whose HP the game keeps off zero (`<AlwaysPositiveHealth />`).
    /// Their HP bar refills mid-fight with no heal behind it.
    always_positive_health_types: std::collections::HashSet<i32>,
    /// Map from a summoned creature's object type to the items that spawn it, from
    /// every item's <Activate> / On*Activate summon effect. One creature can
    /// have several sources (base + (SB) or shiny variants of one item, or a
    /// handful of items sharing a generic summon), so the value is a list.
    summon_sources: HashMap<i32, Vec<SummonSource>>,
    /// Precomputed reverse index of `summon_sources`: item_type -> sorted `(creature_type, source)`.
    summons_by_item: HashMap<i32, Vec<(i32, SummonSource)>>,
    /// Display name per summoned creature, read from the spawning item's effect
    /// text because the creature's own object entry has none (see
    /// [`summon_name_from_text`]).
    summon_names: HashMap<i32, String>,
}

impl ObjectList {
    /// Create a new empty object list.
    pub fn new() -> Self {
        Self {
            objects: HashMap::new(),
            name_to_id: HashMap::new(),
            display_to_id: HashMap::new(),
            blueprint_unlock: HashMap::new(),
            skin_unlock: HashMap::new(),
            pet_skin_unlock: HashMap::new(),
            ability_effects: HashMap::new(),
            stat_relatives: HashMap::new(),
            subattack_projectiles: HashMap::new(),
            on_shoot_proc_items: std::collections::HashSet::new(),
            always_positive_health_types: std::collections::HashSet::new(),
            summon_sources: HashMap::new(),
            summons_by_item: HashMap::new(),
            summon_names: HashMap::new(),
        }
    }

    /// Build the lowercased display_name -> id index.
    ///
    /// A display name is often shared by many objects (the main enemy, spawned
    /// helpers/clones, NPCs, invisible markers, ...). We score each candidate
    /// so the name resolves to the canonical, renderable enemy sprite (matching
    /// what the loot history shows for that mob), preferring `Character`-class
    /// enemies with a visible texture over spawned/invisible variants.
    fn build_display_index(objects: &HashMap<i32, ObjectAsset>) -> HashMap<String, i32> {
        // value = (score, id); higher score wins, lower id breaks ties.
        let mut best: HashMap<String, (i32, i32)> = HashMap::new();
        for asset in objects.values() {
            if asset.id < 0 {
                continue;
            }
            // Index by the real display name when present; otherwise fall back to
            // the internal id_name (via `name()`), so killer-name lookups still
            // resolve bosses the client shipped without a display name -- e.g. the
            // encounter bosses "Towering Perfection" / "Cube Deity" whose sprite
            // and ENCOUNTER label live on an empty-display object, while the
            // display name (if any) belongs to an invisible marker. Fallback keys
            // carry a small penalty so a genuine display name still wins a shared
            // key, but a renderable boss still beats an invisible same-name marker.
            let has_display = !asset.display_name.is_empty()
                && !(asset.display_name.starts_with('{') && asset.display_name.ends_with('}'));
            let key_src = if has_display {
                asset.display_name.as_str()
            } else {
                asset.name()
            };
            if key_src.is_empty() {
                continue;
            }
            let key = key_src.to_lowercase();
            let score = Self::display_candidate_score(asset) - if has_display { 0 } else { 10 };
            match best.get(&key) {
                None => {
                    best.insert(key, (score, asset.id));
                }
                Some(&(best_score, best_id)) => {
                    if score > best_score || (score == best_score && asset.id < best_id) {
                        best.insert(key, (score, asset.id));
                    }
                }
            }
        }
        best.into_iter().map(|(k, (_, id))| (k, id)).collect()
    }

    /// Score how well an object represents the "canonical" sprite for its
    /// display name. Higher is better.
    fn display_candidate_score(asset: &ObjectAsset) -> i32 {
        let mut score = 0;
        if asset.class == "Character" {
            score += 100;
        }
        let labels = asset.labels.to_uppercase();
        if labels.contains("ENEMY") {
            score += 20;
        }
        // The main boss is labelled BOSS; spawned helpers/clones are BOSS_SPAWNED.
        if labels.contains("BOSS_SPAWNED") {
            score -= 15;
        } else if labels.contains("BOSS") {
            score += 10;
        }
        // Prefer objects whose first texture is actually drawable.
        let renderable = asset
            .textures
            .first()
            .map(|t| t.name != "invisible" && !t.name.is_empty())
            .unwrap_or(false);
        if renderable {
            score += 50;
        } else {
            score -= 50;
        }
        // Break ties in favour of the canonical object whose id_name matches
        // its display_name (e.g. "Jotunn" over "Jotunn Shockwave").
        if !asset.display_name.is_empty() && asset.id_name.eq_ignore_ascii_case(&asset.display_name)
        {
            score += 5;
        }
        score
    }

    /// Load object list from a file path.
    ///
    /// File format: `id;display;class;group;projectileData;textureData;labels;idName`
    pub fn load_from_file<P: AsRef<Path>>(path: P) -> Result<Self, std::io::Error> {
        let file = File::open(path)?;
        let reader = BufReader::new(file);
        let mut objects = HashMap::new();
        let mut name_to_id = HashMap::new();

        for line in reader.lines() {
            let line = line?;
            if line.is_empty() || line.starts_with('#') {
                continue;
            }

            if let Some(asset) = Self::parse_object_line(&line) {
                name_to_id.insert(asset.id_name.clone(), asset.id);
                objects.insert(asset.id, asset);
            }
        }

        // Add placeholder for unloaded/unknown items
        objects.insert(
            -1,
            ObjectAsset {
                id: -1,
                id_name: "Unknown".to_string(),
                display_name: "Unknown Item".to_string(),
                class: String::new(),
                group: "Unknown".to_string(),
                labels: String::new(),
                textures: Vec::new(),
                projectiles: Vec::new(),
                mask: None,
                tex1: 0,
                tex2: 0,
                slot_type: 0,
                defense: 0,
                hitbox_scale: 1.0,
                tier: None,
                feed_power: 0,
                fame_bonus: 0,
                bag_type: 0,
                set_name: None,
                lethal_strike: None,
                collection_icon: None,
                rate_of_fire: 1.0,
                num_projectiles: 1,
                stat_bonuses: StatBonuses::default(),
                weapon_procs: Vec::new(),
            },
        );

        let display_to_id = Self::build_display_index(&objects);

        Ok(Self {
            objects,
            name_to_id,
            display_to_id,
            blueprint_unlock: HashMap::new(),
            skin_unlock: HashMap::new(),
            pet_skin_unlock: HashMap::new(),
            ability_effects: HashMap::new(),
            stat_relatives: HashMap::new(),
            subattack_projectiles: HashMap::new(),
            on_shoot_proc_items: std::collections::HashSet::new(),
            always_positive_health_types: std::collections::HashSet::new(),
            summon_sources: HashMap::new(),
            summons_by_item: HashMap::new(),
            summon_names: HashMap::new(),
        })
    }

    /// Parse a single line from ObjectID.list
    /// Format: `id;display;class;group;projectileData;textureData;labels;idName`
    fn parse_object_line(line: &str) -> Option<ObjectAsset> {
        let parts: Vec<&str> = line.split(';').collect();
        if parts.len() < 8 {
            return None;
        }

        let id = parts[0].parse::<i32>().ok()?;
        let display_name = parts[1].to_string();
        let class = parts[2].to_string();
        let group = parts[3].to_string();
        let projectile_data = parts[4];
        let texture_data = parts[5];
        let labels = parts[6].to_string();
        let id_name = parts[7].to_string();

        // Parse projectiles: slotType,min,max,ap,min,max,ap,...
        let projectiles = Self::parse_projectiles(projectile_data);

        // Parse textures: index,name,index,name,...
        let textures = Self::parse_textures(texture_data);

        // Parse mask texture (field 8, optional)
        let mask = if parts.len() > 8 && !parts[8].is_empty() {
            Self::parse_single_texture(parts[8])
        } else {
            None
        };

        // Parse tex1 color (field 9, optional)
        let tex1 = if parts.len() > 9 && !parts[9].is_empty() {
            parse_hex_u32(parts[9])
        } else {
            0
        };

        // Parse tex2 color (field 10, optional)
        let tex2 = if parts.len() > 10 && !parts[10].is_empty() {
            parse_hex_u32(parts[10])
        } else {
            0
        };

        // Parse slot_type (field 11, optional - added for category routing)
        let slot_type = if parts.len() > 11 && !parts[11].is_empty() {
            parts[11].parse::<i32>().unwrap_or(0)
        } else {
            0
        };

        // Parse defense (field 12, optional - enemy base DEF for self-damage calc)
        let defense = if parts.len() > 12 && !parts[12].is_empty() {
            parts[12].parse::<i32>().unwrap_or(0)
        } else {
            0
        };

        // Parse hitbox scale (field 13, optional - CustomHitbox scale for LS proc geometry)
        let hitbox_scale = if parts.len() > 13 && !parts[13].is_empty() {
            parts[13].parse::<f32>().unwrap_or(1.0)
        } else {
            1.0
        };

        Some(ObjectAsset {
            id,
            id_name,
            display_name,
            class,
            group,
            labels,
            textures,
            projectiles,
            mask,
            tex1,
            tex2,
            slot_type,
            defense,
            hitbox_scale,
            tier: None,
            feed_power: 0,
            fame_bonus: 0,
            bag_type: 0,
            set_name: None,
            lethal_strike: None,
            collection_icon: None,
            rate_of_fire: 1.0,
            num_projectiles: 1,
            stat_bonuses: StatBonuses::default(),
            weapon_procs: Vec::new(),
        })
    }

    /// Parse projectile data string.
    /// Supports two formats:
    /// - Original: `slotType,min,max,ap,...`
    /// - New: `min:max:ap,min:max:ap,...`
    fn parse_projectiles(data: &str) -> Vec<Projectile> {
        if data.is_empty() {
            return Vec::new();
        }

        // Check if using new colon-separated format
        if data.contains(':') {
            // New format: min:max:ap,min:max:ap,...
            return data
                .split(',')
                .filter_map(|proj| {
                    let parts: Vec<&str> = proj.split(':').collect();
                    if parts.len() >= 3 {
                        Some(Projectile {
                            min_damage: parts[0].parse().unwrap_or(0),
                            max_damage: parts[1].parse().unwrap_or(0),
                            armor_piercing: parts[2] == "1",
                            slot_type: 0,
                            display_id: None,
                            ignore_on_tooltip: false,
                        })
                    } else {
                        None
                    }
                })
                .collect();
        }

        // Original format: slotType,min,max,ap,...
        let parts: Vec<&str> = data.split(',').collect();
        if parts.is_empty() || parts[0].is_empty() {
            return Vec::new();
        }

        let slot_type = parts[0].parse::<i32>().unwrap_or(0);
        let mut projectiles = Vec::new();

        // Parse groups of 3: min, max, armor_piercing
        let mut i = 1;
        while i + 2 < parts.len() {
            let min = parts[i].parse::<i32>().unwrap_or(0);
            let max = parts[i + 1].parse::<i32>().unwrap_or(0);
            let ap = parts[i + 2] == "1";

            projectiles.push(Projectile {
                min_damage: min,
                max_damage: max,
                armor_piercing: ap,
                slot_type,
                display_id: None,
                ignore_on_tooltip: false,
            });

            i += 3;
        }

        projectiles
    }

    /// Parse texture data string.
    /// Supports two formats:
    /// - Original: `index,name,index,name,...`
    /// - New: `name:index,name:index,...`
    fn parse_textures(data: &str) -> Vec<ObjectTexture> {
        if data.is_empty() {
            return Vec::new();
        }

        // Check if using new colon-separated format (name:index)
        if data.contains(':') {
            return data
                .split(',')
                .filter_map(|tex| {
                    let parts: Vec<&str> = tex.split(':').collect();
                    if parts.len() >= 2 {
                        // Parse hex index like 0x70
                        let index = if parts[1].starts_with("0x") || parts[1].starts_with("0X") {
                            i32::from_str_radix(&parts[1][2..], 16).unwrap_or(0)
                        } else {
                            parts[1].parse().unwrap_or(0)
                        };
                        Some(ObjectTexture {
                            name: parts[0].to_string(),
                            index,
                        })
                    } else {
                        None
                    }
                })
                .collect();
        }

        // Original format: index,name,index,name,...
        let parts: Vec<&str> = data.split(',').collect();
        let mut textures = Vec::new();

        // Parse pairs: index,name,index,name,...
        let mut i = 0;
        while i + 1 < parts.len() {
            let index = parts[i].parse::<i32>().unwrap_or(0);
            let name = parts[i + 1].to_string();

            if !name.is_empty() {
                textures.push(ObjectTexture { name, index });
            }

            i += 2;
        }

        textures
    }

    /// Parse a single `name:index` texture reference.
    fn parse_single_texture(data: &str) -> Option<ObjectTexture> {
        let parts: Vec<&str> = data.split(':').collect();
        if parts.len() >= 2 {
            let index = if parts[1].starts_with("0x") || parts[1].starts_with("0X") {
                i32::from_str_radix(&parts[1][2..], 16).unwrap_or(0)
            } else {
                parts[1].parse().unwrap_or(0)
            };
            Some(ObjectTexture {
                name: parts[0].to_string(),
                index,
            })
        } else {
            None
        }
    }

    /// Look up an object by ID.
    pub fn get(&self, id: i32) -> Option<&ObjectAsset> {
        self.objects.get(&id)
    }

    /// Look up an object by its id_name (internal name like "Sigma_Werewolf").
    pub fn get_by_name(&self, id_name: &str) -> Option<&ObjectAsset> {
        self.name_to_id
            .get(id_name)
            .and_then(|&id| self.objects.get(&id))
    }

    /// Get the object ID for an id_name, or None if not found.
    pub fn id_for_name(&self, id_name: &str) -> Option<i32> {
        self.name_to_id.get(id_name).copied()
    }

    /// Resolve the object ID of the item a forge Blueprint unlocks, from the
    /// authoritative `UnlockForgeBlueprint` activate target parsed from
    /// equip.xml. Returns `None` when `id` isn't a mapped blueprint or the
    /// target internal id doesn't resolve to a known object.
    pub fn blueprint_unlocked_id(&self, id: i32) -> Option<i32> {
        let target = self.blueprint_unlock.get(&id)?;
        self.id_for_name(target)
    }

    /// The pet-skin type id a pet stone unlocks, from the authoritative
    /// `<Activate skinType="N">UnlockPetSkin</Activate>` parsed out of `pets.xml`
    /// and `equip.xml`. Returns `None` when `id` is not a pet stone.
    pub fn pet_skin_unlocked_id(&self, id: i32) -> Option<i32> {
        self.pet_skin_unlock.get(&id).copied()
    }

    /// The skin object id a skin item unlocks, from the authoritative
    /// `<Activate skinType="N">UnlockSkin</Activate>` parsed out of
    /// `equipSkins.xml`. Returns `None` when `id` is not a skin item.
    pub fn skin_unlocked_id(&self, id: i32) -> Option<i32> {
        self.skin_unlock.get(&id).copied()
    }

    /// Merge cosmetic unlock targets from an object XML, accumulating into the
    /// existing maps so it can be called once per file.
    ///
    /// Handles both kinds: `UnlockSkin` (skin items, `equipSkins.xml`) and
    /// `UnlockPetSkin` (pet stones, `pets.xml`). Neither file is read by
    /// [`Self::merge_equipment_xml`], so this walk is deliberately narrow: it
    /// records the `unlocker -> unlocked object` mappings and nothing else.
    pub fn merge_cosmetic_unlocks(&mut self, path: &Path) -> Result<usize, String> {
        use quick_xml::events::Event;
        use quick_xml::Reader;

        let content = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        let mut reader = Reader::from_str(&content);
        reader.config_mut().trim_text(true);
        let mut buf = Vec::new();
        let mut current_type_id: Option<i32> = None;
        let mut in_activate = false;
        let mut pending_target: Option<i32> = None;
        let mut added = 0usize;

        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(ref e)) => match e.name().as_ref() {
                    b"Object" => {
                        current_type_id = e
                            .attributes()
                            .flatten()
                            .find(|a| a.key.as_ref() == b"type")
                            .and_then(|a| parse_hex_type(&String::from_utf8_lossy(&a.value)));
                    }
                    b"Activate" => {
                        in_activate = true;
                        // Both kinds name their target with `skinType`.
                        pending_target = e
                            .attributes()
                            .flatten()
                            .find(|a| a.key.as_ref() == b"skinType")
                            .and_then(|a| String::from_utf8_lossy(&a.value).parse::<i32>().ok());
                    }
                    _ => {}
                },
                Ok(Event::Text(ref text)) => {
                    if in_activate {
                        let map = match text.as_ref() {
                            b"UnlockSkin" => Some(&mut self.skin_unlock),
                            b"UnlockPetSkin" => Some(&mut self.pet_skin_unlock),
                            _ => None,
                        };
                        if let (Some(map), Some(item), Some(target)) =
                            (map, current_type_id, pending_target)
                        {
                            if map.insert(item, target).is_none() {
                                added += 1;
                            }
                        }
                    }
                }
                Ok(Event::End(ref e)) => match e.name().as_ref() {
                    b"Activate" => {
                        in_activate = false;
                        pending_target = None;
                    }
                    b"Object" => current_type_id = None,
                    _ => {}
                },
                Ok(Event::Eof) => break,
                Err(e) => return Err(format!("XML parse error: {}", e)),
                _ => {}
            }
            buf.clear();
        }

        Ok(added)
    }

    /// Get an object ID for a (case-insensitive) display name, or None.
    ///
    /// Prefers `Character`-class objects (enemies), so this resolves a killer
    /// name to the monster sprite where one exists.
    pub fn id_for_display_name(&self, display_name: &str) -> Option<i32> {
        self.display_to_id
            .get(&display_name.to_lowercase())
            .copied()
    }

    /// Locally-computable damaging ability effects for an ability item, if any
    /// were parsed from equip.xml.
    pub fn ability_effects(&self, id: i32) -> Option<&AbilityEffects> {
        self.ability_effects.get(&id)
    }

    /// Primary-attack fire attributes `(rate_of_fire, num_projectiles)` for a
    /// weapon, from equip.xml. Returns `None` if the item is unknown.
    pub fn weapon_fire(&self, id: i32) -> Option<(f32, i32)> {
        self.objects
            .get(&id)
            .map(|o| (o.rate_of_fire, o.num_projectiles))
    }

    /// Native damaging procs (OnPlayerShootActivate/OnEnemyHitActivate) for an
    /// item. Empty slice when the item is unknown or has no such procs.
    pub fn weapon_procs(&self, id: i32) -> &[WeaponProc] {
        self.objects
            .get(&id)
            .map_or(&[], |o| o.weapon_procs.as_slice())
    }

    /// Flat stat bonuses granted while the item is equipped (equip.xml
    /// `ActivateOnEquip` IncrementStat). Returns `None` if the item is unknown.
    pub fn item_stat_bonuses(&self, id: i32) -> Option<StatBonuses> {
        self.objects.get(&id).map(|o| o.stat_bonuses)
    }

    /// Base XP-gain bonus percentage granted while the item is equipped
    /// (equip.xml `<XPBonus>`; shown on tooltips as "XP Bonus: N%"). Returns 0
    /// when the item is unknown or has no XP bonus.
    pub fn item_fame_bonus(&self, id: i32) -> i32 {
        self.objects.get(&id).map(|o| o.fame_bonus).unwrap_or(0)
    }

    /// `IncrementStatRelative` equip effects for an item, each
    /// `(stat, percent, stat_relative_to)`. Empty slice if the item has none or
    /// is unknown.
    pub fn item_stat_relatives(&self, id: i32) -> &[(StatKind, f32, StatKind)] {
        self.stat_relatives
            .get(&id)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    /// Whether an object declares an `OnPlayerShootActivate` proc: an effect
    /// that fires alongside weapon shots rather than on activation (a tome's
    /// barrage, a cloak's Lethal Strike procs).
    pub fn has_on_shoot_proc(&self, id: i32) -> bool {
        self.on_shoot_proc_items.contains(&id)
    }

    /// Whether the game keeps this object's HP number off zero
    /// (`<AlwaysPositiveHealth />`).
    pub fn always_positive_health(&self, id: i32) -> bool {
        self.always_positive_health_types.contains(&id)
    }

    /// Index every object the game marks `<AlwaysPositiveHealth />`.
    ///
    /// The tag lives in the per-dungeon enemy catalogs (`heroes2.xml`,
    /// `theShattersObjects.xml`, ...), which are never merged into the object
    /// list, so it cannot ride along with the equipment merge. Those catalogs are
    /// ~10 MB together, so each file is read once and skipped outright unless it
    /// contains the tag at all, and the parse only records object types.
    ///
    /// It matters for damage accounting: an `<AlwaysPositiveHealth />` boss keeps
    /// its HP number positive and refills it mid-fight without being healed (the
    /// realm's Artificial Sprite God snaps from 12,775 back to 18,500), and a rise
    /// counted as healing inflates the fight's damage pool above what was dealt.
    pub fn index_always_positive_health(&mut self, xml_dir: &std::path::Path) -> usize {
        use quick_xml::events::Event;
        use quick_xml::Reader;

        let entries = match std::fs::read_dir(xml_dir) {
            Ok(entries) => entries,
            Err(_) => return 0,
        };
        let mut found = 0usize;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("xml") {
                continue;
            }
            let content = match std::fs::read_to_string(&path) {
                Ok(content) => content,
                Err(_) => continue,
            };
            if !content.contains("<AlwaysPositiveHealth") {
                continue;
            }
            let mut reader = Reader::from_str(&content);
            reader.config_mut().trim_text(true);
            let mut buf = Vec::new();
            let mut current: Option<i32> = None;
            loop {
                match reader.read_event_into(&mut buf) {
                    Ok(Event::Start(ref e)) | Ok(Event::Empty(ref e)) => match e.name().as_ref() {
                        b"Object" => {
                            current = e
                                .attributes()
                                .flatten()
                                .find(|a| a.key.as_ref() == b"type")
                                .and_then(|a| parse_hex_type(&String::from_utf8_lossy(&a.value)));
                        }
                        b"AlwaysPositiveHealth" => {
                            if let Some(id) = current {
                                if self.always_positive_health_types.insert(id) {
                                    found += 1;
                                }
                            }
                        }
                        _ => {}
                    },
                    Ok(Event::End(ref e)) => {
                        if e.name().as_ref() == b"Object" {
                            current = None;
                        }
                    }
                    Ok(Event::Eof) | Err(_) => break,
                    _ => {}
                }
                buf.clear();
            }
        }
        found
    }

    /// Resolve a weapon's `PlayerShoot.projectileId` to a `<Projectile>` index.
    ///
    /// The client reports the *subattack* index, which for most weapons equals
    /// the projectile index, but not for longbows (3 subattack patterns that all
    /// fire projectile 0). Returns the projectile index the given subattack
    /// fires, or `None` when the weapon has no subattack table or the index is
    /// out of range.
    pub fn subattack_projectile_index(&self, id: i32, subattack_index: usize) -> Option<usize> {
        self.subattack_projectiles
            .get(&id)
            .and_then(|subs| subs.get(subattack_index))
            .and_then(|&proj| usize::try_from(proj).ok())
    }

    /// Every object ID whose display name matches `display_name`
    /// (case-insensitive). Used to group biome / re-skinned variants of the
    /// same encounter (e.g. the old and "New" Skull Shrine both display as
    /// "Skull Shrine") so they trigger the same notification. Skips the -1
    /// placeholder.
    pub fn ids_for_display_name(&self, display_name: &str) -> Vec<i32> {
        let key = display_name.to_lowercase();
        self.objects
            .values()
            .filter(|a| a.id >= 0 && a.name().to_lowercase() == key)
            .map(|a| a.id)
            .collect()
    }

    /// Get the display name for an object ID, or None if not found.
    pub fn name(&self, id: i32) -> Option<&str> {
        self.objects.get(&id).map(|a| a.name())
    }

    /// Get the number of loaded objects.
    pub fn len(&self) -> usize {
        self.objects.len()
    }

    /// Check if the list is empty.
    pub fn is_empty(&self) -> bool {
        self.objects.is_empty()
    }

    /// Check if an item ID is a shiny item.
    pub fn is_shiny(&self, id: i32) -> bool {
        self.objects.get(&id).map(|a| a.is_shiny()).unwrap_or(false)
    }

    /// Check if an item ID is a Legendary rarity item.
    pub fn is_legendary(&self, id: i32) -> bool {
        self.objects
            .get(&id)
            .map(|a| a.is_legendary())
            .unwrap_or(false)
    }

    /// Check if an item ID is a Divine rarity item.
    pub fn is_divine(&self, id: i32) -> bool {
        self.objects
            .get(&id)
            .map(|a| a.is_divine())
            .unwrap_or(false)
    }

    /// Check if an item ID is a Legendary+ rarity item (Legendary or Divine).
    pub fn is_legendary_plus(&self, id: i32) -> bool {
        self.objects
            .get(&id)
            .map(|a| a.is_legendary_plus())
            .unwrap_or(false)
    }

    /// Check if an item ID is a UT (Untiered) item.
    pub fn is_ut(&self, id: i32) -> bool {
        self.objects.get(&id).map(|a| a.is_ut()).unwrap_or(false)
    }

    /// Check if an object ID exists.
    pub fn contains(&self, id: i32) -> bool {
        self.objects.contains_key(&id)
    }

    /// Whether the object ID is a Portal-class object.
    pub fn is_portal(&self, id: i32) -> bool {
        self.objects
            .get(&id)
            .map(|a| a.class == "Portal")
            .unwrap_or(false)
    }

    /// Iterate over all objects.
    pub fn iter(&self) -> impl Iterator<Item = &ObjectAsset> {
        self.objects.values()
    }

    /// Iterate over all objects with their IDs.
    pub fn iter_with_ids(&self) -> impl Iterator<Item = (&i32, &ObjectAsset)> {
        self.objects.iter()
    }

    /// Insert an asset directly. Test-only helper for building small object
    /// lists without parsing XML.
    #[cfg(test)]
    pub fn insert_asset(&mut self, id: i32, asset: ObjectAsset) {
        self.objects.insert(id, asset);
    }

    /// Find all Portal objects.
    pub fn portals(&self) -> impl Iterator<Item = &ObjectAsset> {
        self.objects.values().filter(|a| a.class == "Portal")
    }

    /// Find a portal object ID by dungeon name.
    /// Searches for portals whose display_name matches the dungeon name.
    /// Uses a priority system to avoid false positives from substring matches:
    /// 1. Exact match (portal name == dungeon name, ignoring " Portal" suffix)
    /// 2. Starts-with match, preferring the shortest portal name (most specific)
    /// 3. Contains match, preferring the shortest portal name (most specific)
    ///
    /// For example, searching for "Abyss of Demons" must not match
    /// "Infernal Abyss of Demons Portal" or "Legacy Heroic Abyss of Demons Portal".
    pub fn find_portal_for_dungeon(&self, dungeon_name: &str) -> Option<i32> {
        let dungeon_lower = dungeon_name.to_lowercase();
        let dungeon_trimmed = dungeon_lower
            .trim_end_matches(" portal")
            .trim_end_matches(" entrance");

        // Pass 1: Exact match. Prefer portal whose id_name contains the dungeon name
        // (disambiguates duplicates like "The Tavern Portal" vs "Beer God Encounter Portal").
        let mut exact_match: Option<(i32, bool)> = None;
        for portal in self.portals() {
            let name_lower = portal.display_name.to_lowercase();
            let name_trimmed = name_lower
                .trim_end_matches(" portal")
                .trim_end_matches(" entrance");

            if name_trimmed == dungeon_trimmed {
                let id_name_lower = portal.id_name.to_lowercase();
                let id_name_matches = id_name_lower.contains(dungeon_trimmed);
                match exact_match {
                    None => exact_match = Some((portal.id, id_name_matches)),
                    Some((_, false)) if id_name_matches => {
                        exact_match = Some((portal.id, true));
                    }
                    Some((prev_id, prev_matches))
                        if id_name_matches == prev_matches && portal.id < prev_id =>
                    {
                        exact_match = Some((portal.id, id_name_matches));
                    }
                    _ => {}
                }
            }
        }
        if let Some((id, _)) = exact_match {
            return Some(id);
        }

        // Pass 2: starts_with — pick the shortest (most specific) match
        // "Abyss of Demons Portal" is shorter than "Infernal Abyss of Demons Portal"
        let mut best: Option<(i32, usize)> = None;
        for portal in self.portals() {
            let name_lower = portal.display_name.to_lowercase();
            if name_lower.starts_with(&dungeon_lower) {
                let len = name_lower.len();
                if best.map_or(true, |(_, prev_len)| len < prev_len) {
                    best = Some((portal.id, len));
                }
            }
        }
        if let Some((id, _)) = best {
            return Some(id);
        }

        // Pass 3: contains — pick the shortest (most specific) match
        let mut best: Option<(i32, usize)> = None;
        for portal in self.portals() {
            let name_lower = portal.display_name.to_lowercase();
            if name_lower.contains(&dungeon_lower) {
                let len = name_lower.len();
                if best.map_or(true, |(_, prev_len)| len < prev_len) {
                    best = Some((portal.id, len));
                }
            }
        }
        best.map(|(id, _)| id)
    }

    /// Merge equipment data from XML file into existing objects.
    ///
    /// Extracts tier, feedPower, XPBonus (fame_bonus), and BagType from equipment XML.
    /// Updates objects in-place by matching on object type ID.
    pub fn merge_equipment_xml<P: AsRef<Path>>(&mut self, path: P) -> Result<usize, String> {
        use quick_xml::events::Event;
        use quick_xml::Reader;

        let file = File::open(path.as_ref())
            .map_err(|e| format!("Failed to open equipment XML: {}", e))?;
        let reader = BufReader::new(file);
        let mut xml_reader = Reader::from_reader(reader);
        xml_reader.config_mut().trim_text(true);

        let mut buf = Vec::new();
        let mut merged_count = 0;

        // Current object being parsed
        let mut current_type_id: Option<i32> = None;
        let mut current_tier: Option<i32> = None;
        let mut current_feed_power: i32 = 0;
        let mut current_fame_bonus: i32 = 0;
        let mut current_bag_type: i32 = 0;
        let mut current_set_name: Option<String> = None;
        let mut current_lethal_strike: Option<LethalStrikeParams> = None;
        let mut current_collection_icon: Option<i32> = None;
        let mut current_rate_of_fire: f32 = 1.0;
        let mut current_num_projectiles: i32 = 1;
        let mut rof_seen = false;
        let mut np_seen = false;
        let mut current_stat_bonuses = StatBonuses::default();
        let mut current_stat_relatives: Vec<(StatKind, f32, StatKind)> = Vec::new();
        let mut current_subattacks: Vec<i32> = Vec::new();

        // Element tracking
        let mut in_tier = false;
        let mut in_feed_power = false;
        let mut in_xp_bonus = false;
        let mut in_bag_type = false;
        let mut in_rate_of_fire = false;
        let mut in_num_projectiles = false;
        // Inside an <ActivateOnEquip stat=".." amount=".."> whose text we still
        // need to confirm equals "IncrementStat" before crediting the bonus.
        let mut pending_equip_stat: Option<(StatKind, f32)> = None;
        let mut pending_equip_relative: Option<(StatKind, f32, StatKind)> = None;
        let mut in_activate_on_equip = false;
        // Inside an <OnConditionEndActivate ...> whose text we still need to
        // check equals "LethalStrike" before committing the parsed params.
        let mut in_cond_end_activate = false;
        let mut pending_lethal_strike: Option<LethalStrikeParams> = None;
        // Inside an <Activate id="X">...</Activate> whose text we check for
        // "UnlockForgeBlueprint"; `X` is the unlocked item's internal id.
        let mut in_activate = false;
        let mut pending_activate_id: Option<String> = None;
        let mut current_unlock_target: Option<String> = None;
        let mut unlock_map: HashMap<i32, String> = HashMap::new();
        let mut current_pet_skin_unlock: Option<i32> = None;
        let mut pet_skin_map: HashMap<i32, i32> = HashMap::new();

        // Damaging ability effects (DetonateHex / PoisonGrenade / Hex) for the
        // current object, and the attributes of the effect element currently
        // open (attrs live on the Start event; the effect name arrives as Text).
        let mut current_ability = AbilityEffects::default();
        let mut pending_attrs: HashMap<String, String> = HashMap::new();
        let mut in_on_detonate = false;
        let mut in_on_enemy_hit = false;
        // Meter/switch bookkeeping for druid sigils and other meter-gated gear.
        let mut in_on_player_ability = false;
        let mut in_on_player_hit = false;
        let mut in_switch_activate = false;
        let mut in_switch_ability_block = false;
        let mut ability_map: HashMap<i32, AbilityEffects> = HashMap::new();
        // Ability item `<Projectile>` damage (min, max, armor_piercing) for the
        // current object, used to resolve Shoot/BulletNova per-shot damage.
        let mut pending_proj: Option<(f32, f32, bool)> = None;
        let mut in_projectile = false;
        let mut in_proj_min = false;
        let mut in_proj_max = false;
        let mut proj_ap = false;
        // Deferred Shoot/BulletNova/BulletCreate specs (min_hex, max_hex, attrs,
        // default_shots) resolved against `pending_proj` at Object end (projectile
        // may be parsed after the effect element).
        let mut pending_bursts: Vec<(u32, u32, HashMap<String, String>, i32, bool)> = Vec::new();
        // Deferred BulletCreate entries whose `type` references an external
        // projectile object. Resolved after the full parse loop once all objects
        // (and their projectile data) are loaded.
        // (owner_type_id, external_type_id, attrs, num_shots)
        let mut deferred_bullet_creates: Vec<(i32, i32, HashMap<String, String>, i32, bool)> =
            Vec::new();
        // Deferred SpawnCreep/RaiseDead entries whose objectId/undeadId
        // references an entity by name. Resolved after the full parse loop.
        // (owner_type_id, entity_name, scaling attrs, is_undead)
        let mut deferred_spawn_creeps: Vec<(i32, String, HashMap<String, String>, bool)> =
            Vec::new();
        // Count of OnPlayerShootActivate BulletCreate entries with
        // requiredConditions="LethalStrike" on the current object.
        let mut ls_extra_shots: i32 = 0;
        // Items that declare an OnPlayerShootActivate proc, collected here and
        // merged into the list at the end of the parse.
        let mut on_shoot_proc: std::collections::HashSet<i32> = std::collections::HashSet::new();
        // Deferred ShurikenAbility attrs, resolved at Object end once
        // pending_proj is known. At most one per item.
        let mut pending_shuriken: Option<HashMap<String, String>> = None;
        // Deferred Dash trail damage from `<StartUse><Activate>Dash</Activate></StartUse>`.
        let mut pending_dash_damage: Option<i32> = None;
        let mut in_on_player_shoot = false;
        let mut on_player_shoot_is_ls = false;
        // Set while parsing an `OnPlayerShootActivate` that itself declares
        // `LethalStrike` (Cloak of the Deep), so its BulletCreate entries are
        // counted as LS projectiles too.
        let mut on_player_shoot_grants_ls = false;
        // Native damaging procs (OnPlayerShootActivate / OnEnemyHitActivate) for
        // the current object, committed to `obj.weapon_procs` at Object end.
        let mut current_weapon_procs: Vec<WeaponProc> = Vec::new();

        loop {
            match xml_reader.read_event_into(&mut buf) {
                Ok(Event::Start(ref e)) => {
                    match e.name().as_ref() {
                        b"Object" => {
                            // Reset state for new object
                            current_type_id = None;
                            current_tier = None;
                            current_feed_power = 0;
                            current_fame_bonus = 0;
                            current_bag_type = 0;
                            current_set_name = None;
                            current_lethal_strike = None;
                            current_collection_icon = None;
                            current_unlock_target = None;
                            current_pet_skin_unlock = None;
                            current_ability = AbilityEffects::default();
                            current_rate_of_fire = 1.0;
                            current_num_projectiles = 1;
                            rof_seen = false;
                            np_seen = false;
                            current_stat_bonuses = StatBonuses::default();
                            current_stat_relatives = Vec::new();
                            current_subattacks = Vec::new();
                            pending_proj = None;
                            in_projectile = false;
                            in_proj_min = false;
                            in_proj_max = false;
                            proj_ap = false;
                            pending_bursts.clear();
                            ls_extra_shots = 0;
                            on_player_shoot_grants_ls = false;
                            pending_shuriken = None;
                            pending_dash_damage = None;
                            current_weapon_procs.clear();
                            in_on_player_ability = false;
                            in_on_player_hit = false;
                            in_switch_activate = false;
                            in_switch_ability_block = false;

                            // Parse type and setName attributes
                            for attr in e.attributes().flatten() {
                                match attr.key.as_ref() {
                                    b"type" => {
                                        let type_str = String::from_utf8_lossy(&attr.value);
                                        current_type_id = parse_hex_type(&type_str);
                                    }
                                    b"setName" => {
                                        current_set_name =
                                            Some(String::from_utf8_lossy(&attr.value).to_string());
                                    }
                                    b"collectionIcon" => {
                                        current_collection_icon =
                                            String::from_utf8_lossy(&attr.value).parse().ok();
                                    }
                                    _ => {}
                                }
                            }
                        }
                        b"Tier" => in_tier = true,
                        b"feedPower" => in_feed_power = true,
                        b"XPBonus" => in_xp_bonus = true,
                        b"BagType" => in_bag_type = true,
                        b"RateOfFire" => in_rate_of_fire = true,
                        b"NumProjectiles" => in_num_projectiles = true,
                        b"Projectile" => {
                            in_projectile = true;
                            proj_ap = false;
                        }
                        // A firing pattern; records which `<Projectile>` it fires.
                        // The client's PlayerShoot.projectileId indexes these.
                        b"Subattack" => {
                            for attr in e.attributes().flatten() {
                                if attr.key.as_ref() == b"projectileId" {
                                    let v = String::from_utf8_lossy(&attr.value);
                                    if let Ok(id) = v.trim().parse::<i32>() {
                                        current_subattacks.push(id);
                                    }
                                }
                            }
                        }
                        b"MinDamage" if in_projectile => in_proj_min = true,
                        b"MaxDamage" if in_projectile => in_proj_max = true,
                        b"ArmorPiercing" if in_projectile => proj_ap = true,
                        b"ConditionEffect" if in_projectile => {
                            pending_attrs = attrs_to_map(e);
                        }
                        b"ActivateOnEquip" => {
                            let mut stat: Option<StatKind> = None;
                            let mut amount: f32 = 0.0;
                            let mut rel: Option<StatKind> = None;
                            for attr in e.attributes().flatten() {
                                match attr.key.as_ref() {
                                    b"stat" => {
                                        stat =
                                            StatKind::parse(&String::from_utf8_lossy(&attr.value));
                                    }
                                    b"amount" => {
                                        amount = String::from_utf8_lossy(&attr.value)
                                            .parse()
                                            .unwrap_or(0.0);
                                    }
                                    b"statRelativeTo" => {
                                        rel =
                                            StatKind::parse(&String::from_utf8_lossy(&attr.value));
                                    }
                                    _ => {}
                                }
                            }
                            pending_equip_stat = stat.map(|s| (s, amount));
                            pending_equip_relative = match (stat, rel) {
                                (Some(s), Some(r)) => Some((s, amount, r)),
                                _ => None,
                            };
                            in_activate_on_equip = true;
                        }
                        b"OnConditionEndActivate" => {
                            // Parse the proc params now; only commit them if the
                            // element's text turns out to be "LethalStrike".
                            pending_lethal_strike =
                                Some(parse_lethal_strike_params(&attrs_to_map(e)));
                            in_cond_end_activate = true;
                        }
                        b"Meter" => {
                            let attrs = attrs_to_map(e);
                            current_ability.meters.push(MeterDef {
                                id: au(&attrs, "id", 0),
                                max_value: au(&attrs, "maxValue", 0),
                                start_value: au(&attrs, "startValue", 0),
                            });
                        }
                        b"Ability" => {
                            // Sigils declare a "Normal Ability" and a switch form
                            // (e.g. "Shark Form"). Track which block is open so
                            // duplicated tooltip-only effects can still be read
                            // for the switch block.
                            let name = e
                                .attributes()
                                .flatten()
                                .find(|a| a.key.as_ref() == b"name")
                                .map(|a| String::from_utf8_lossy(&a.value).to_string())
                                .unwrap_or_default();
                            in_switch_ability_block = !name.eq_ignore_ascii_case("Normal Ability");
                        }
                        b"OnSwitchAbilityActivate" => {
                            pending_attrs = attrs_to_map(e);
                            in_switch_activate = true;
                        }
                        b"OnPlayerAbilityActivate" => {
                            pending_attrs = attrs_to_map(e);
                            in_on_player_ability = true;
                        }
                        b"OnPlayerHitActivate" => {
                            pending_attrs = attrs_to_map(e);
                            in_on_player_hit = true;
                        }
                        b"Activate" => {
                            pending_activate_id = e
                                .attributes()
                                .flatten()
                                .find(|a| a.key.as_ref() == b"id")
                                .map(|a| String::from_utf8_lossy(&a.value).to_string());
                            pending_attrs = attrs_to_map(e);
                            in_activate = true;
                        }
                        b"OnDetonateHexActivate" => {
                            pending_attrs = attrs_to_map(e);
                            in_on_detonate = true;
                        }
                        b"OnEnemyHitActivate" => {
                            pending_attrs = attrs_to_map(e);
                            in_on_enemy_hit = true;
                        }
                        b"OnPlayerShootActivate" => {
                            pending_attrs = attrs_to_map(e);
                            on_player_shoot_is_ls = e.attributes().flatten().any(|a| {
                                a.key.as_ref() == b"requiredConditions"
                                    && a.value.as_ref() == b"LethalStrike"
                            });
                            if let Some(tid) = current_type_id {
                                on_shoot_proc.insert(tid);
                            }
                            in_on_player_shoot = true;
                        }
                        _ => {}
                    }
                }
                // Self-closing elements (`<Meter ... />`) arrive as `Empty`
                // rather than as a Start/End pair.
                Ok(Event::Empty(ref e)) if e.name().as_ref() == b"Meter" => {
                    let attrs = attrs_to_map(e);
                    current_ability.meters.push(MeterDef {
                        id: au(&attrs, "id", 0),
                        max_value: au(&attrs, "maxValue", 0),
                        start_value: au(&attrs, "startValue", 0),
                    });
                }
                // Self-closing projectile flags (`<ArmorPiercing />`) are `Empty`
                // events too; without this every such projectile was treated as
                // mitigated by the target's defense.
                Ok(Event::Empty(ref e))
                    if e.name().as_ref() == b"ArmorPiercing" && in_projectile =>
                {
                    proj_ap = true;
                }
                Ok(Event::Text(ref e)) => {
                    let text = e.unescape().unwrap_or_default();
                    if in_tier {
                        current_tier = text.parse().ok();
                    } else if in_feed_power {
                        current_feed_power = text.parse().unwrap_or(0);
                    } else if in_xp_bonus {
                        current_fame_bonus = text.parse().unwrap_or(0);
                    } else if in_bag_type {
                        current_bag_type = text.parse().unwrap_or(0);
                    } else if in_rate_of_fire {
                        if !rof_seen {
                            if let Ok(v) = text.parse::<f32>() {
                                current_rate_of_fire = v;
                                rof_seen = true;
                            }
                        }
                    } else if in_num_projectiles {
                        if !np_seen {
                            if let Ok(v) = text.parse::<i32>() {
                                current_num_projectiles = v;
                                np_seen = true;
                            }
                        }
                    } else if in_proj_min {
                        if let Ok(v) = text.trim().parse::<f32>() {
                            let (_, mx, ap) = pending_proj.unwrap_or((0.0, 0.0, false));
                            pending_proj = Some((v, mx, ap));
                        }
                    } else if in_proj_max {
                        if let Ok(v) = text.trim().parse::<f32>() {
                            let (mn, _, ap) = pending_proj.unwrap_or((0.0, 0.0, false));
                            pending_proj = Some((mn, v, ap));
                        }
                    } else if in_projectile && text.as_ref() == "Bleeding" {
                        // A weapon whose projectile applies `Bleeding` inflicts an
                        // armor-piercing DoT that stacks per landed shot. On a
                        // single target one projectile lands per shot (projectiles
                        // spread), so we model one bleeding source per weapon and
                        // fold the per-hit stacking at DPS time. When a weapon has
                        // several bleeding projectile types, keep the one with the
                        // greatest steady-state contribution (rate x duration).
                        let duration = af(&pending_attrs, "duration", 0.0);
                        // Per-stack HP/s drain: some items specify `bleedDamage`,
                        // others `amount`; RotMG defaults to 20/s when omitted.
                        let dmg_per_sec = if pending_attrs.contains_key("bleedDamage") {
                            af(&pending_attrs, "bleedDamage", 20.0)
                        } else {
                            af(&pending_attrs, "amount", 20.0)
                        };
                        if duration > 0.0 && dmg_per_sec > 0.0 {
                            let bleed = BleedingEffect {
                                dmg_per_sec,
                                duration_s: duration,
                            };
                            if let Some(existing) =
                                current_weapon_procs
                                    .iter_mut()
                                    .find_map(|p| match &mut p.effect {
                                        ProcEffect::Bleeding(b) => Some(b),
                                        _ => None,
                                    })
                            {
                                if bleed.dmg_per_sec * bleed.duration_s
                                    > existing.dmg_per_sec * existing.duration_s
                                {
                                    *existing = bleed;
                                }
                            } else {
                                current_weapon_procs.push(WeaponProc {
                                    trigger: ProcTrigger::OnHit,
                                    proc_rate: 1.0,
                                    cooldown: 0.0,
                                    required_conditions: None,
                                    effect: ProcEffect::Bleeding(bleed),
                                });
                            }
                        }
                    } else if in_activate_on_equip {
                        if text.as_ref() == "IncrementStat" {
                            if let Some((stat, amount)) = pending_equip_stat {
                                current_stat_bonuses.add(stat, amount);
                            }
                        } else if text.as_ref() == "IncrementStatRelative" {
                            if let Some(rel) = pending_equip_relative {
                                current_stat_relatives.push(rel);
                            }
                        }
                    } else if in_cond_end_activate && text.as_ref() == "LethalStrike" {
                        current_lethal_strike = pending_lethal_strike;
                    } else if in_on_player_shoot && text.as_ref() == "LethalStrike" {
                        // On-shoot LS (Cloak of the Deep): every shot while the
                        // required condition holds deals the bonus. Its own
                        // BulletCreate entries are LS projectiles, not the two
                        // invisible side procs of a post-sneak cloak.
                        let mut params = parse_lethal_strike_params(&pending_attrs);
                        params.on_shoot = true;
                        params.required_condition_bit = pending_attrs
                            .get("requiredConditions")
                            .and_then(|v| condition_bit(v))
                            .unwrap_or(0);
                        // The on-shoot XML stores half the tooltip's per-WIS
                        // scaling: Cloak of the Deep lists statModFlat=0.5 and
                        // statModPerc=0.005, while the in-game tooltip is +1 flat
                        // and +1% defense per WIS over 34.
                        params.stat_mod_flat *= 2.0;
                        params.stat_mod_perc *= 2.0;
                        current_lethal_strike = Some(params);
                        on_player_shoot_grants_ls = true;
                    } else if in_switch_activate {
                        // Effects on a meter-gated switch ability (a sigil's
                        // animal form). These are what the switch grants, so
                        // they are both read as effects (for the readout and
                        // stat/condition source checks) and recorded as switch
                        // metadata the tracker times the form with.
                        match text.as_ref() {
                            "StatBoostSelf" | "StatBoostAura" => {
                                let boost = StatBoostEffect {
                                    stat: pending_attrs.get("stat").cloned().unwrap_or_default(),
                                    amount: af(&pending_attrs, "amount", 0.0) as i32,
                                    duration: af(&pending_attrs, "duration", 0.0),
                                };
                                let sw = current_ability
                                    .switch
                                    .get_or_insert_with(SwitchAbility::default);
                                sw.duration = sw.duration.max(boost.duration);
                                sw.stat_boosts.push(boost);
                            }
                            "SelfTransform" => {
                                let duration = af(&pending_attrs, "duration", 0.0);
                                let skin =
                                    pending_attrs.get("skin").and_then(|v| parse_hex_type(v));
                                let sw = current_ability
                                    .switch
                                    .get_or_insert_with(SwitchAbility::default);
                                sw.duration = sw.duration.max(duration);
                                if skin.is_some() {
                                    sw.transform_skin = skin;
                                }
                            }
                            "LethalStrike" => {
                                let params = parse_lethal_strike_params(&pending_attrs);
                                let sw = current_ability
                                    .switch
                                    .get_or_insert_with(SwitchAbility::default);
                                sw.duration = sw.duration.max(params.duration);
                                sw.lethal_strike = Some(params);
                                current_lethal_strike = Some(params);
                            }
                            "BoostRange" => {
                                let boost = BoostRangeEffect {
                                    radius: af(&pending_attrs, "radius", 0.0),
                                    life_boost: af(&pending_attrs, "lifeBoost", 0.0),
                                    speed_boost: af(&pending_attrs, "speedBoost", 0.0),
                                    duration: af(&pending_attrs, "duration", 0.0),
                                };
                                let sw = current_ability
                                    .switch
                                    .get_or_insert_with(SwitchAbility::default);
                                sw.duration = sw.duration.max(boost.duration);
                                sw.boost_range = Some(boost);
                            }
                            "ConditionEffectSelf" | "Sneak" => {
                                let effect = pending_attrs
                                    .get("effect")
                                    .or_else(|| pending_attrs.get("conditionEffect"))
                                    .cloned()
                                    .unwrap_or_else(|| "Invisible".to_string());
                                let condition = ConditionSelfEffect {
                                    effect,
                                    duration: af(&pending_attrs, "duration", 0.0),
                                };
                                let sw = current_ability
                                    .switch
                                    .get_or_insert_with(SwitchAbility::default);
                                sw.conditions.push(condition);
                            }
                            "SpawnCreep" | "RaiseDead" => {
                                let id_key = if text.as_ref() == "SpawnCreep" {
                                    "objectId"
                                } else {
                                    "undeadId"
                                };
                                if let (Some(obj_id), Some(owner)) =
                                    (pending_attrs.get(id_key).cloned(), current_type_id)
                                {
                                    deferred_spawn_creeps.push((
                                        owner,
                                        obj_id,
                                        pending_attrs.clone(),
                                        text.as_ref() == "RaiseDead",
                                    ));
                                }
                            }
                            "BulletCreate" => {
                                let shots = pending_attrs
                                    .get("numShots")
                                    .and_then(|v| v.parse::<i32>().ok())
                                    .unwrap_or(1);
                                match pending_attrs.get("type") {
                                    Some(t) => {
                                        if let (Some(ext), Some(owner)) =
                                            (parse_hex_type(t), current_type_id)
                                        {
                                            deferred_bullet_creates.push((
                                                owner,
                                                ext,
                                                pending_attrs.clone(),
                                                shots,
                                                true,
                                            ));
                                        }
                                    }
                                    None => pending_bursts.push((
                                        0,
                                        100,
                                        pending_attrs.clone(),
                                        shots,
                                        true,
                                    )),
                                }
                            }
                            "Shoot" | "BulletNova" => {
                                pending_bursts.push((
                                    0,
                                    100,
                                    pending_attrs.clone(),
                                    current_num_projectiles.max(1),
                                    true,
                                ));
                            }
                            "Heal" => {
                                current_ability.effects.push(AbilityEffect::Restore(
                                    parse_restore(&pending_attrs, false),
                                ));
                            }
                            _ => {}
                        }
                        // All switch effects share the meter gate; record it on
                        // the first one that declares it.
                        if let Some(sw) = current_ability.switch.as_mut() {
                            let min = au(&pending_attrs, "minimumMeter", 0);
                            if min > 0 {
                                sw.minimum_meter = min;
                            }
                            sw.meter_id = au(&pending_attrs, "idMeter", sw.meter_id);
                            let cost = au(&pending_attrs, "meterCost", 0);
                            if cost > 0 {
                                sw.meter_cost = cost;
                            }
                        }
                    } else if in_on_player_ability && text.as_ref() == "FillMeter" {
                        current_ability.fills.push(parse_meter_fill(
                            &pending_attrs,
                            MeterFillTrigger::AbilityUse,
                        ));
                    } else if in_on_player_ability
                        && (text.as_ref() == "Sneak" || text.as_ref() == "ConditionEffectSelf")
                    {
                        let effect = pending_attrs
                            .get("effect")
                            .or_else(|| pending_attrs.get("conditionEffect"))
                            .cloned()
                            .unwrap_or_else(|| "Invisible".to_string());
                        current_ability.effects.push(AbilityEffect::Condition(
                            ConditionSelfEffect {
                                effect,
                                duration: af(&pending_attrs, "duration", 0.0),
                            },
                        ));
                    } else if in_on_player_hit && text.as_ref() == "FillMeter" {
                        current_ability
                            .fills
                            .push(parse_meter_fill(&pending_attrs, MeterFillTrigger::HitTaken));
                    } else if in_activate && text.as_ref() == "UnlockForgeBlueprint" {
                        current_unlock_target = pending_activate_id.take();
                    } else if in_activate && text.as_ref() == "UnlockPetSkin" {
                        current_pet_skin_unlock = pending_attrs
                            .get("skinType")
                            .and_then(|v| v.parse::<i32>().ok());
                    } else if in_activate && text.as_ref() == "DetonateHex" {
                        current_ability.detonate_hex = Some(parse_detonate_hex(&pending_attrs));
                    } else if in_activate && text.as_ref() == "PoisonGrenade" {
                        current_ability
                            .poison_grenades
                            .push(parse_poison_grenade(&pending_attrs));
                    } else if in_on_detonate && text.as_ref() == "PoisonGrenade" {
                        current_ability.on_detonate_poison.push(HexThresholdPoison {
                            min_hex: au(&pending_attrs, "minHex", 0),
                            max_hex: au(&pending_attrs, "maxHex", 100),
                            grenade: parse_poison_grenade(&pending_attrs),
                        });
                    } else if (in_on_player_shoot || in_on_enemy_hit)
                        && text.as_ref() == "PoisonGrenade"
                    {
                        let trigger = if in_on_player_shoot {
                            ProcTrigger::OnShoot
                        } else {
                            ProcTrigger::OnHit
                        };
                        // `mustWear` gates the proc on wearing a specific item
                        // (set synergy), so treat it like a required condition
                        // and exclude it from steady-state weapon DPS.
                        let required_conditions = pending_attrs
                            .get("requiredConditions")
                            .or_else(|| pending_attrs.get("mustWear"))
                            .cloned();
                        current_weapon_procs.push(WeaponProc {
                            trigger,
                            proc_rate: af(&pending_attrs, "proc", 1.0).clamp(0.0, 1.0),
                            cooldown: af(&pending_attrs, "cooldown", 0.0).max(0.0),
                            required_conditions,
                            effect: ProcEffect::Poison(parse_poison_grenade(&pending_attrs)),
                        });
                    } else if in_on_detonate && text.as_ref() == "BulletNova" {
                        pending_bursts.push((
                            au(&pending_attrs, "minHex", 0),
                            au(&pending_attrs, "maxHex", 100),
                            pending_attrs.clone(),
                            au(&pending_attrs, "numShots", 1) as i32,
                            false,
                        ));
                    } else if in_on_detonate && text.as_ref() == "ApplyCondition" {
                        let condition = pending_attrs.get("effect").cloned().unwrap_or_default();
                        if !condition.is_empty() {
                            current_ability.condition_hex_tiers.push(ConditionHexTier {
                                condition,
                                min_hex: au(&pending_attrs, "minHex", 0),
                                duration: af(&pending_attrs, "duration", 0.0),
                            });
                        }
                    } else if in_activate
                        && (text.as_ref() == "Shoot" || text.as_ref() == "BulletNova")
                    {
                        pending_bursts.push((
                            0,
                            100,
                            pending_attrs.clone(),
                            current_num_projectiles.max(1),
                            in_switch_ability_block,
                        ));
                    } else if in_activate && text.as_ref() == "BulletCreate" {
                        // Record the external container item this activation
                        // creates even when the entry is hidden from the
                        // tooltip (Midnight Star's afterimages), so hits from
                        // it can still be attributed to this ability.
                        if !in_switch_ability_block {
                            if let Some(ext) =
                                pending_attrs.get("type").and_then(|t| parse_hex_type(t))
                            {
                                if !current_ability.bullet_create_children.contains(&ext) {
                                    current_ability.bullet_create_children.push(ext);
                                }
                            }
                        }
                        // `ignoreOnTooltip` hides the line from the in-game
                        // tooltip, not the effect: sigils mark their real
                        // damage bursts with it, so only skip it for items
                        // that are neither meter-gated nor in a switch block.
                        let dominated = !(in_switch_ability_block || current_ability.has_meter())
                            && pending_attrs
                                .get("ignoreOnTooltip")
                                .map(|v| v == "true" || v == "1")
                                .unwrap_or(false);
                        if !dominated {
                            let shots = pending_attrs
                                .get("numShots")
                                .and_then(|v| v.parse::<i32>().ok())
                                .unwrap_or(1);
                            match pending_attrs.get("type") {
                                Some(t) => {
                                    if let (Some(ext), Some(owner)) =
                                        (parse_hex_type(t), current_type_id)
                                    {
                                        deferred_bullet_creates.push((
                                            owner,
                                            ext,
                                            pending_attrs.clone(),
                                            shots,
                                            in_switch_ability_block,
                                        ));
                                    }
                                }
                                None => {
                                    pending_bursts.push((
                                        0,
                                        100,
                                        pending_attrs.clone(),
                                        shots,
                                        in_switch_ability_block,
                                    ));
                                }
                            }
                        }
                    } else if in_activate && text.as_ref() == "Heal" {
                        current_ability
                            .effects
                            .push(AbilityEffect::Restore(parse_restore(&pending_attrs, false)));
                    } else if in_activate && text.as_ref() == "Magic" {
                        current_ability
                            .effects
                            .push(AbilityEffect::Restore(parse_restore(&pending_attrs, true)));
                    } else if in_activate && text.as_ref() == "Lightning" {
                        current_ability
                            .effects
                            .push(AbilityEffect::Lightning(parse_lightning(&pending_attrs)));
                    } else if in_activate && text.as_ref() == "Trap" {
                        current_ability
                            .effects
                            .push(AbilityEffect::Trap(parse_trap(&pending_attrs)));
                    } else if in_activate && text.as_ref() == "VampireBlast" {
                        current_ability.effects.push(AbilityEffect::VampireBlast(
                            parse_vampire_blast(&pending_attrs),
                        ));
                    } else if in_activate && text.as_ref() == "DamageNova" {
                        current_ability
                            .effects
                            .push(AbilityEffect::DamageNova(parse_damage_nova(&pending_attrs)));
                    } else if in_activate && text.as_ref() == "EffectBlast" {
                        let dominated = !(in_switch_ability_block || current_ability.has_meter())
                            && pending_attrs
                                .get("ignoreOnTooltip")
                                .map(|v| v == "true" || v == "1")
                                .unwrap_or(false);
                        if !dominated {
                            let condition = pending_attrs
                                .get("condEffect")
                                .or_else(|| pending_attrs.get("effect"))
                                .cloned()
                                .unwrap_or_default();
                            current_ability.effects.push(AbilityEffect::EffectBlast(
                                EffectBlastEffect {
                                    condition,
                                    base_duration: af(&pending_attrs, "condDuration", 0.0),
                                    wis_per_duration: af(&pending_attrs, "wisPerDuration", 0.0),
                                    wis_min: af(&pending_attrs, "wisMin", 0.0),
                                    radius: af(&pending_attrs, "radius", 0.0),
                                },
                            ));
                        }
                    } else if in_activate && text.as_ref() == "SpawnCreep" {
                        let dominated = !(in_switch_ability_block || current_ability.has_meter())
                            && pending_attrs
                                .get("ignoreOnTooltip")
                                .map(|v| v == "true" || v == "1")
                                .unwrap_or(false);
                        if !dominated {
                            if let (Some(obj_id), Some(owner)) =
                                (pending_attrs.get("objectId").cloned(), current_type_id)
                            {
                                deferred_spawn_creeps.push((
                                    owner,
                                    obj_id,
                                    pending_attrs.clone(),
                                    false,
                                ));
                            }
                        }
                    } else if in_activate && text.as_ref() == "RaiseDead" {
                        let dominated = !(in_switch_ability_block || current_ability.has_meter())
                            && pending_attrs
                                .get("ignoreOnTooltip")
                                .map(|v| v == "true" || v == "1")
                                .unwrap_or(false);
                        if !dominated {
                            if let (Some(undead_id), Some(owner)) =
                                (pending_attrs.get("undeadId").cloned(), current_type_id)
                            {
                                deferred_spawn_creeps.push((
                                    owner,
                                    undead_id,
                                    pending_attrs.clone(),
                                    true,
                                ));
                            }
                        }
                    } else if in_activate && text.as_ref() == "ShurikenAbility" {
                        // Some hold-state items (Bubbly, Rain Maker) use
                        // ShurikenAbility only for the condition it applies and
                        // deal no projectile damage. Others (Cloak of the Deep,
                        // the Armored/Berserk stars) apply a condition *and*
                        // fire real projectiles; dropping those lost their whole
                        // damage. Keep them when the item has projectile damage
                        // or fires more than one projectile.
                        let fires_projectiles = pending_proj
                            .is_some_and(|(min, max, _)| min > 0.0 || max > 0.0)
                            || current_num_projectiles > 1;
                        let is_mechanic_only =
                            pending_attrs.contains_key("effect") && !fires_projectiles;
                        if !is_mechanic_only {
                            pending_shuriken = Some(pending_attrs.clone());
                        }
                    } else if in_activate
                        && (text.as_ref() == "StatBoostSelf" || text.as_ref() == "StatBoostAura")
                    {
                        current_ability
                            .effects
                            .push(AbilityEffect::StatBoost(StatBoostEffect {
                                stat: pending_attrs.get("stat").cloned().unwrap_or_default(),
                                amount: pending_attrs
                                    .get("amount")
                                    .and_then(|v| v.parse().ok())
                                    .unwrap_or(0),
                                duration: af(&pending_attrs, "duration", 0.0),
                            }));
                    } else if in_activate
                        && (text.as_ref() == "ConditionEffectSelf" || text.as_ref() == "Sneak")
                    {
                        let effect = pending_attrs
                            .get("effect")
                            .or_else(|| pending_attrs.get("conditionEffect"))
                            .cloned()
                            .unwrap_or_default();
                        current_ability.effects.push(AbilityEffect::Condition(
                            ConditionSelfEffect {
                                effect,
                                duration: af(&pending_attrs, "duration", 0.0),
                            },
                        ));
                    } else if in_activate && text.as_ref() == "Decoy" {
                        current_ability.effects.push(AbilityEffect::Decoy {
                            duration: af(&pending_attrs, "duration", 0.0),
                            speed: af(&pending_attrs, "speed", 1.0),
                        });
                    } else if in_activate && text.as_ref() == "Teleport" {
                        current_ability.effects.push(AbilityEffect::Teleport {
                            max_distance: af(&pending_attrs, "maxDistance", 0.0),
                        });
                    } else if in_activate && text.as_ref() == "Dash" {
                        if let Some(d) = pending_attrs
                            .get("damage")
                            .and_then(|v| v.parse::<i32>().ok())
                        {
                            pending_dash_damage = Some(d);
                        }
                    } else if in_on_enemy_hit && text.as_ref() == "FillMeter" {
                        current_ability
                            .fills
                            .push(parse_meter_fill(&pending_attrs, MeterFillTrigger::EnemyHit));
                    } else if in_on_enemy_hit
                        && text.as_ref() == "ApplyCondition"
                        && pending_attrs.get("effect").map(|s| s.as_str()) == Some("Hex")
                    {
                        current_ability.applies_hex = true;
                    } else if in_on_player_shoot
                        && (on_player_shoot_is_ls || on_player_shoot_grants_ls)
                        && text.as_ref() == "BulletCreate"
                    {
                        ls_extra_shots += pending_attrs
                            .get("numShots")
                            .and_then(|v| v.parse::<i32>().ok())
                            .unwrap_or(1);
                    }
                }
                Ok(Event::End(ref e)) => {
                    match e.name().as_ref() {
                        b"Object" => {
                            // Resolve deferred Shoot/BulletNova bursts now that the
                            // object's <Projectile> damage is known.
                            let proj = pending_proj.unwrap_or((0.0, 0.0, false));
                            for (min_hex, max_hex, attrs, default_shots, is_switch) in
                                pending_bursts.drain(..)
                            {
                                let burst = parse_projectile_burst(&attrs, proj, default_shots);
                                // Keep the mode's own list so a hit/readout can
                                // price the ability by the mode it fired in.
                                if is_switch {
                                    current_ability
                                        .switch
                                        .get_or_insert_with(SwitchAbility::default)
                                        .bursts
                                        .push(burst);
                                } else {
                                    current_ability
                                        .effects
                                        .push(AbilityEffect::ProjectileBurst {
                                            min_hex,
                                            max_hex,
                                            burst,
                                        });
                                    current_ability.normal_bursts.push(burst);
                                }
                            }
                            // Attach the counted LS extra shots to the params.
                            if let Some(ref mut ls) = current_lethal_strike {
                                ls.extra_shots = ls_extra_shots;
                            }
                            // Resolve deferred ShurikenAbility using the item's
                            // projectile damage + NumProjectiles.
                            if let Some(attrs) = pending_shuriken.take() {
                                let (mn, mx, ap) = proj;
                                current_ability.effects.push(AbilityEffect::Shuriken(
                                    ShurikenEffect {
                                        min_damage: mn,
                                        max_damage: mx,
                                        num_projectiles: current_num_projectiles,
                                        armor_piercing: ap,
                                        scaling_stat: attrs
                                            .get("scalingStat")
                                            .and_then(|s| ScalingStat::parse(s)),
                                        stat_mod_scaling_min: af(&attrs, "statModScalingMin", 0.0),
                                        stat_mod_damage: af(&attrs, "statModDamage", 0.0),
                                    },
                                ));
                            }
                            // Resolve deferred dash trail damage.
                            if let Some(dmg) = pending_dash_damage.take() {
                                current_ability
                                    .effects
                                    .push(AbilityEffect::DashTrail { damage: dmg });
                            }
                            // Merge data into existing object
                            if let Some(type_id) = current_type_id {
                                if let Some(obj) = self.objects.get_mut(&type_id) {
                                    obj.tier = current_tier;
                                    obj.feed_power = current_feed_power;
                                    obj.fame_bonus = current_fame_bonus;
                                    obj.bag_type = current_bag_type;
                                    if current_set_name.is_some() {
                                        obj.set_name = current_set_name.take();
                                    }
                                    obj.lethal_strike = current_lethal_strike;
                                    obj.collection_icon = current_collection_icon;
                                    obj.rate_of_fire = current_rate_of_fire;
                                    obj.num_projectiles = current_num_projectiles;
                                    obj.stat_bonuses = current_stat_bonuses;
                                    obj.weapon_procs = std::mem::take(&mut current_weapon_procs);
                                    merged_count += 1;
                                }
                                if !current_stat_relatives.is_empty() {
                                    self.stat_relatives.insert(
                                        type_id,
                                        std::mem::take(&mut current_stat_relatives),
                                    );
                                }
                                if !current_subattacks.is_empty() {
                                    self.subattack_projectiles
                                        .insert(type_id, std::mem::take(&mut current_subattacks));
                                }
                                if let Some(target) = current_unlock_target.take() {
                                    unlock_map.insert(type_id, target);
                                }
                                if let Some(skin) = current_pet_skin_unlock.take() {
                                    pet_skin_map.insert(type_id, skin);
                                }
                                if current_ability.has_readout()
                                    || current_ability.applies_hex
                                    || !current_ability.bullet_create_children.is_empty()
                                {
                                    ability_map
                                        .insert(type_id, std::mem::take(&mut current_ability));
                                }
                            }
                        }
                        b"Tier" => in_tier = false,
                        b"feedPower" => in_feed_power = false,
                        b"XPBonus" => in_xp_bonus = false,
                        b"BagType" => in_bag_type = false,
                        b"RateOfFire" => in_rate_of_fire = false,
                        b"NumProjectiles" => in_num_projectiles = false,
                        b"Projectile" => {
                            if proj_ap {
                                if let Some((mn, mx, _)) = pending_proj {
                                    pending_proj = Some((mn, mx, true));
                                }
                            }
                            in_projectile = false;
                        }
                        b"MinDamage" => in_proj_min = false,
                        b"MaxDamage" => in_proj_max = false,
                        b"ActivateOnEquip" => {
                            in_activate_on_equip = false;
                            pending_equip_stat = None;
                            pending_equip_relative = None;
                        }
                        b"OnConditionEndActivate" => {
                            in_cond_end_activate = false;
                            pending_lethal_strike = None;
                        }
                        b"Activate" => {
                            in_activate = false;
                            pending_activate_id = None;
                        }
                        b"OnDetonateHexActivate" => in_on_detonate = false,
                        b"OnEnemyHitActivate" => in_on_enemy_hit = false,
                        b"OnPlayerShootActivate" => in_on_player_shoot = false,
                        b"OnPlayerAbilityActivate" => in_on_player_ability = false,
                        b"OnPlayerHitActivate" => in_on_player_hit = false,
                        b"OnSwitchAbilityActivate" => in_switch_activate = false,
                        b"Ability" => in_switch_ability_block = false,
                        _ => {}
                    }
                }
                Ok(Event::Eof) => break,
                Err(e) => {
                    return Err(format!("XML parse error: {}", e));
                }
                _ => {}
            }
            buf.clear();
        }

        // Extend rather than replace: equipment catalogs are merged in
        // sequence (equip.xml, equip_lo.xml, equip_design.xml), and replacing
        // here would drop every blueprint/ability parsed from earlier files.
        self.blueprint_unlock.extend(unlock_map);
        // Extend rather than replace: pet stones are split across equip.xml and
        // pets.xml, and the latter is merged by `merge_pet_skin_unlocks`.
        self.pet_skin_unlock.extend(pet_skin_map);

        // Resolve deferred BulletCreate entries that reference external
        // projectile objects (type="0xNNNN"). Now that every object is loaded we
        // can look up the referenced object's <Projectile> damage.
        for (owner, ext_id, attrs, shots, is_switch) in deferred_bullet_creates {
            let proj = self
                .objects
                .get(&ext_id)
                .and_then(|o| o.projectiles.first())
                .map(|p| (p.min_damage as f32, p.max_damage as f32, p.armor_piercing))
                .unwrap_or((0.0, 0.0, false));
            if proj.0 > 0.0 || proj.1 > 0.0 {
                let burst = parse_projectile_burst(&attrs, proj, shots);
                let entry = ability_map
                    .entry(owner)
                    .or_insert_with(AbilityEffects::default);
                if is_switch {
                    entry
                        .switch
                        .get_or_insert_with(SwitchAbility::default)
                        .bursts
                        .push(burst);
                } else {
                    entry.effects.push(AbilityEffect::ProjectileBurst {
                        min_hex: 0,
                        max_hex: 100,
                        burst,
                    });
                    entry.normal_bursts.push(burst);
                }
            }
        }

        // Resolve deferred SpawnCreep/RaiseDead entries by looking up the
        // summoned entity's projectile damage from name_to_id + objects.
        // Deduplicate: some items have duplicate Ability blocks referencing
        // the same entity (e.g. Bloodsucker Skull has two RaiseDead activates).
        deferred_spawn_creeps.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1);
        for (owner, obj_name, attrs, is_undead) in deferred_spawn_creeps {
            let summon = self
                .name_to_id
                .get(&obj_name)
                .and_then(|&id| self.objects.get(&id));

            // Collect visible projectile variants (skip ignoreOnTooltip).
            let projectiles: Vec<SummonProjectile> = summon
                .map(|o| {
                    // If any projectile has a display_id, only show those
                    // (tooltip-visible variants). Otherwise show all with damage.
                    let has_display_ids = o.projectiles.iter().any(|p| p.display_id.is_some());
                    o.projectiles
                        .iter()
                        .filter(|p| {
                            if has_display_ids {
                                p.display_id.is_some() && !p.ignore_on_tooltip
                            } else {
                                !p.ignore_on_tooltip && (p.min_damage > 0 || p.max_damage > 0)
                            }
                        })
                        .map(|p| SummonProjectile {
                            name: p.display_id.clone().unwrap_or_default(),
                            min_damage: p.min_damage as f32,
                            max_damage: p.max_damage as f32,
                            armor_piercing: p.armor_piercing,
                        })
                        .collect()
                })
                .unwrap_or_default();

            // Skip non-damaging summons (visual, fishing, helper objects).
            if projectiles.is_empty() {
                // Fallback: check if ANY projectile has damage (display metadata
                // may not be loaded from allies.xml yet).
                let any_damage = summon
                    .map(|o| {
                        o.projectiles
                            .iter()
                            .any(|p| p.min_damage > 0 || p.max_damage > 0)
                    })
                    .unwrap_or(false);
                if !any_damage {
                    continue;
                }
                // Use first projectile as fallback when display metadata missing.
                let p = summon.unwrap().projectiles.first().unwrap();
                let fallback = vec![SummonProjectile {
                    name: String::new(),
                    min_damage: p.min_damage as f32,
                    max_damage: p.max_damage as f32,
                    armor_piercing: p.armor_piercing,
                }];

                let display = summon
                    .map(|o| &o.display_name)
                    .filter(|n| !n.trim().is_empty())
                    .cloned()
                    .unwrap_or_else(|| obj_name.clone());

                let scaling_stat = attrs.get("scalingStat").and_then(|s| ScalingStat::parse(s));

                let entry = ability_map
                    .entry(owner)
                    .or_insert_with(AbilityEffects::default);
                entry
                    .effects
                    .push(AbilityEffect::SpawnCreep(SpawnCreepEffect {
                        display_name: display,
                        is_undead,
                        summon_cost: af(&attrs, "summonCost", 0.0),
                        projectiles: fallback,
                        scaling_stat,
                        stat_mod_damage: af(&attrs, "statModDamage", 0.0),
                        stat_mod_scaling_min: af(&attrs, "statModScalingMin", 0.0),
                    }));
                continue;
            }

            let display = summon
                .map(|o| &o.display_name)
                .filter(|n| !n.trim().is_empty())
                .cloned()
                .unwrap_or_else(|| obj_name.clone());

            let scaling_stat = attrs.get("scalingStat").and_then(|s| ScalingStat::parse(s));

            let entry = ability_map
                .entry(owner)
                .or_insert_with(AbilityEffects::default);
            entry
                .effects
                .push(AbilityEffect::SpawnCreep(SpawnCreepEffect {
                    display_name: display,
                    is_undead,
                    summon_cost: af(&attrs, "summonCost", 0.0),
                    projectiles,
                    scaling_stat,
                    stat_mod_damage: af(&attrs, "statModDamage", 0.0),
                    stat_mod_scaling_min: af(&attrs, "statModScalingMin", 0.0),
                }));
        }

        // Extend rather than replace: later supplemental catalogs must not wipe
        // the ability data parsed from equip.xml.
        self.ability_effects.extend(ability_map);
        self.on_shoot_proc_items.extend(on_shoot_proc);
        Ok(merged_count)
    }

    /// Enrich Summon-class objects' projectile metadata (displayId, ignoreOnTooltip)
    /// from allies.xml. Called before merge_equipment_xml so SpawnCreep resolution
    /// can filter to tooltip-visible projectile variants.
    pub fn merge_allies_xml<P: AsRef<Path>>(&mut self, path: P) -> Result<usize, String> {
        use quick_xml::events::Event;
        use quick_xml::Reader;

        let file =
            File::open(path.as_ref()).map_err(|e| format!("Failed to open allies XML: {}", e))?;
        let reader = BufReader::new(file);
        let mut xml_reader = Reader::from_reader(reader);
        xml_reader.config_mut().trim_text(true);

        let mut buf = Vec::new();
        let mut updated = 0usize;
        let mut current_type_id: Option<i32> = None;
        let mut is_summon = false;
        let mut in_class = false;
        let mut proj_index: usize = 0;
        let mut proj_display_id: Option<String> = None;
        let mut proj_ignore: bool = false;

        loop {
            match xml_reader.read_event_into(&mut buf) {
                Ok(Event::Start(ref e)) => match e.name().as_ref() {
                    b"Object" => {
                        current_type_id = None;
                        is_summon = false;
                        proj_index = 0;
                        for attr in e.attributes().flatten() {
                            if attr.key.as_ref() == b"type" {
                                let val = String::from_utf8_lossy(&attr.value).to_string();
                                current_type_id = parse_hex_type(&val);
                            }
                        }
                    }
                    b"Class" => {
                        in_class = true;
                    }
                    b"Projectile" => {
                        proj_display_id = None;
                        proj_ignore = false;
                        for attr in e.attributes().flatten() {
                            if attr.key.as_ref() == b"displayId" {
                                proj_display_id =
                                    Some(String::from_utf8_lossy(&attr.value).to_string());
                            } else if attr.key.as_ref() == b"ignoreOnTooltip" {
                                let v = String::from_utf8_lossy(&attr.value);
                                proj_ignore = v.as_ref() == "true" || v.as_ref() == "1";
                            }
                        }
                    }
                    _ => {}
                },
                Ok(Event::Empty(ref e)) => {
                    if e.name().as_ref() == b"MultiHit" || e.name().as_ref() == b"PassesCover" {
                        // skip empty child elements inside Projectile
                    }
                }
                Ok(Event::Text(ref t)) => {
                    if in_class {
                        let text = t.unescape().unwrap_or_default();
                        is_summon = text.as_ref() == "Summon" || text.as_ref() == "Undead";
                    }
                }
                Ok(Event::End(ref e)) => match e.name().as_ref() {
                    b"Class" => {
                        in_class = false;
                    }
                    b"Projectile" => {
                        if is_summon {
                            if let Some(type_id) = current_type_id {
                                if let Some(obj) = self.objects.get_mut(&type_id) {
                                    if let Some(p) = obj.projectiles.get_mut(proj_index) {
                                        p.display_id = proj_display_id.take();
                                        p.ignore_on_tooltip = proj_ignore;
                                        updated += 1;
                                    }
                                }
                            }
                        }
                        proj_index += 1;
                    }
                    b"Object" => {
                        current_type_id = None;
                        is_summon = false;
                    }
                    _ => {}
                },
                Ok(Event::Eof) => break,
                Err(e) => {
                    return Err(format!("Allies XML parse error: {}", e));
                }
                _ => {}
            }
            buf.clear();
        }

        Ok(updated)
    }

    /// Index every item that spawns a summoned creature, from the item files'
    /// own `<Activate>` / `On*Activate` elements.
    ///
    /// The summoned entity is referenced by name (`objectId` for `SpawnCreep` and
    /// `Pet`, `undeadId` for `RaiseDead`). Single-pass parser with deferred
    /// entity-name resolution: collects each `<Object id="..." type="...">`
    /// mapping alongside each item's summon declarations in one pass over `paths`,
    /// then resolves creature names against both the parsed files and
    /// `self.name_to_id`. Returns the number of item -> creature links added.
    pub fn merge_summon_sources_xml<P: AsRef<Path>>(
        &mut self,
        paths: &[P],
    ) -> Result<usize, String> {
        use quick_xml::events::Event;
        use quick_xml::Reader;

        let mut local_name_to_type: HashMap<String, i32> = HashMap::new();
        let mut deferred: Vec<(String, SummonSource, Option<String>)> = Vec::new();

        for path in paths {
            let file = File::open(path.as_ref())
                .map_err(|e| format!("Failed to open summon XML: {}", e))?;
            let mut reader = Reader::from_reader(BufReader::new(file));
            reader.config_mut().trim_text(true);
            let mut buf = Vec::new();

            let mut in_object = false;
            let mut item_type: Option<i32> = None;
            let mut is_item = false;
            let mut item_name = String::new();
            let mut in_display_id = false;
            let mut mentions_damage = false;
            let mut summoned_name: Option<String> = None;
            let mut pending: Option<(SummonTrigger, f32, String)> = None;
            let mut pending_lifetime_ms = 0i64;
            let mut found: Vec<(String, SummonSource)> = Vec::new();

            loop {
                match reader.read_event_into(&mut buf) {
                    Ok(Event::Empty(ref e)) if e.name().as_ref() == b"Object" => {
                        let mut id = None;
                        let mut typ = None;
                        for attr in e.attributes().flatten() {
                            match attr.key.as_ref() {
                                b"id" => {
                                    id = Some(String::from_utf8_lossy(&attr.value).to_string())
                                }
                                b"type" => {
                                    typ = parse_hex_type(&String::from_utf8_lossy(&attr.value))
                                }
                                _ => {}
                            }
                        }
                        if let (Some(id), Some(typ)) = (id, typ) {
                            local_name_to_type
                                .entry(id.trim().to_string())
                                .or_insert(typ);
                        }
                    }
                    Ok(Event::Start(ref e)) => match e.name().as_ref() {
                        b"Object" => {
                            in_object = true;
                            is_item = false;
                            item_type = None;
                            item_name.clear();
                            found.clear();
                            mentions_damage = false;
                            summoned_name = None;
                            for attr in e.attributes().flatten() {
                                match attr.key.as_ref() {
                                    b"id" => {
                                        item_name = String::from_utf8_lossy(&attr.value).to_string()
                                    }
                                    b"type" => {
                                        item_type =
                                            parse_hex_type(&String::from_utf8_lossy(&attr.value))
                                    }
                                    _ => {}
                                }
                            }
                            if let Some(typ) = item_type {
                                let trimmed = item_name.trim();
                                if !trimmed.is_empty() {
                                    local_name_to_type.entry(trimmed.to_string()).or_insert(typ);
                                }
                            }
                        }
                        b"DisplayId" => in_display_id = true,
                        b"SlotType" => is_item = true,
                        b"EffectInfo" => {
                            for attr in e.attributes().flatten() {
                                if attr.key.as_ref() != b"description" {
                                    continue;
                                }
                                let text = String::from_utf8_lossy(&attr.value);
                                if text.to_ascii_lowercase().contains("damage") {
                                    mentions_damage = true;
                                }
                                if let Some(name) = summon_name_from_text(&text) {
                                    summoned_name = Some(name);
                                }
                            }
                        }
                        name => {
                            if in_object {
                                if let Some(trigger) = SummonTrigger::from_element(name) {
                                    let mut chance = 1.0f32;
                                    let mut entity = String::new();
                                    let mut lifetime_ms = 0i64;
                                    for attr in e.attributes().flatten() {
                                        match attr.key.as_ref() {
                                            b"proc" => {
                                                chance = String::from_utf8_lossy(&attr.value)
                                                    .parse()
                                                    .unwrap_or(1.0)
                                            }
                                            b"objectId" | b"undeadId" => {
                                                entity =
                                                    String::from_utf8_lossy(&attr.value).to_string()
                                            }
                                            // `lifeTime` is in seconds and may be
                                            // fractional ("10.0", "0.5").
                                            b"lifeTime" => {
                                                lifetime_ms = String::from_utf8_lossy(&attr.value)
                                                    .parse::<f64>()
                                                    .map(|s| (s * 1000.0).round() as i64)
                                                    .unwrap_or(0)
                                            }
                                            _ => {}
                                        }
                                    }
                                    pending = Some((trigger, chance, entity));
                                    pending_lifetime_ms = lifetime_ms;
                                }
                            }
                        }
                    },
                    Ok(Event::Empty(ref e)) if e.name().as_ref() == b"EffectInfo" => {
                        for attr in e.attributes().flatten() {
                            if attr.key.as_ref() != b"description" {
                                continue;
                            }
                            let text = String::from_utf8_lossy(&attr.value);
                            if text.to_ascii_lowercase().contains("damage") {
                                mentions_damage = true;
                            }
                            if let Some(name) = summon_name_from_text(&text) {
                                summoned_name = Some(name);
                            }
                        }
                    }
                    Ok(Event::Text(ref t)) => {
                        let text = t.unescape().unwrap_or_default().to_string();
                        if in_display_id {
                            item_name = text.trim().to_string();
                        } else if let Some((trigger, chance, entity)) = pending.take() {
                            if matches!(text.trim(), "SpawnCreep" | "RaiseDead" | "Pet") {
                                let entity_trimmed = entity.trim();
                                if let Some(item_type) = item_type {
                                    if !entity_trimmed.is_empty() {
                                        found.push((
                                            entity_trimmed.to_string(),
                                            SummonSource {
                                                item_type,
                                                item_name: item_name.clone(),
                                                trigger,
                                                chance,
                                                deals_damage: false,
                                                lifetime_ms: pending_lifetime_ms,
                                            },
                                        ));
                                    }
                                }
                            }
                        }
                    }
                    Ok(Event::End(ref e)) => match e.name().as_ref() {
                        b"DisplayId" => in_display_id = false,
                        b"Object" => {
                            in_object = false;
                            pending = None;
                            pending_lifetime_ms = 0;
                            if is_item {
                                for (entity_name, mut source) in found.drain(..) {
                                    source.deals_damage = mentions_damage;
                                    deferred.push((entity_name, source, summoned_name.clone()));
                                }
                            }
                            mentions_damage = false;
                            summoned_name = None;
                        }
                        _ => {}
                    },
                    Ok(Event::Eof) => break,
                    Err(e) => return Err(format!("Summon XML parse error: {}", e)),
                    _ => {}
                }
                buf.clear();
            }
        }

        let mut added = 0usize;
        for (entity_name, source, summoned_name) in deferred {
            let entity_type = local_name_to_type
                .get(&entity_name)
                .copied()
                .or_else(|| self.name_to_id.get(&entity_name).copied());
            let Some(entity_type) = entity_type else {
                continue;
            };
            if let Some(name) = summoned_name {
                self.summon_names.entry(entity_type).or_insert(name);
            }
            let list = self.summon_sources.entry(entity_type).or_default();
            if !list.contains(&source) {
                list.push(source);
                added += 1;
            }
        }

        if added > 0 {
            self.rebuild_summons_by_item();
        }

        Ok(added)
    }

    fn rebuild_summons_by_item(&mut self) {
        self.summons_by_item.clear();
        for (&creature, sources) in &self.summon_sources {
            for source in sources {
                self.summons_by_item
                    .entry(source.item_type)
                    .or_default()
                    .push((creature, source.clone()));
            }
        }
        for entries in self.summons_by_item.values_mut() {
            entries.sort_by_key(|(creature, _)| *creature);
        }
    }

    /// Load derived XML indexes (`always_positive_health_types`, `summon_sources`,
    /// `summon_names`) from a tiny versioned JSON sidecar in `assets_dir`, or
    /// build them from `assets_dir/xml/*.xml` and persist the sidecar atomically.
    ///
    /// Invalidated automatically whenever any XML file in `assets_dir/xml/` is
    /// added, removed, resized, or modified.
    pub fn load_or_build_xml_index(&mut self, assets_dir: &Path) -> (usize, usize) {
        const SCHEMA_VERSION: u32 = 1;
        const SIDECAR_NAME: &str = "xml_index_v1.json";

        #[derive(serde::Serialize, serde::Deserialize)]
        struct XmlIndexSidecar {
            schema_version: u32,
            xml_fingerprint: u64,
            always_positive_health: Vec<i32>,
            summon_sources: Vec<(i32, Vec<SummonSource>)>,
            summon_names: Vec<(i32, String)>,
        }

        let xml_dir = assets_dir.join("xml");
        let fingerprint = Self::xml_dir_fingerprint(assets_dir, &xml_dir);
        let sidecar_path = assets_dir.join(SIDECAR_NAME);

        if let Some(fp) = fingerprint {
            if let Ok(raw) = std::fs::read(&sidecar_path) {
                if let Ok(cache) = serde_json::from_slice::<XmlIndexSidecar>(&raw) {
                    if cache.schema_version == SCHEMA_VERSION && cache.xml_fingerprint == fp {
                        let aphi = cache.always_positive_health.len();
                        self.always_positive_health_types
                            .extend(cache.always_positive_health);
                        let mut summon_count = 0usize;
                        for (creature, sources) in cache.summon_sources {
                            summon_count += sources.len();
                            self.summon_sources.insert(creature, sources);
                        }
                        for (creature, name) in cache.summon_names {
                            self.summon_names.insert(creature, name);
                        }
                        if summon_count > 0 {
                            self.rebuild_summons_by_item();
                        }
                        tracing::debug!(
                            "[ASSETS] Loaded XML index sidecar ({} APH, {} summon links)",
                            aphi,
                            summon_count
                        );
                        return (aphi, summon_count);
                    }
                }
            }
        }

        let aphi = self.index_always_positive_health(&xml_dir);
        let summon_paths: Vec<std::path::PathBuf> = ["equip.xml", "token.xml", "allies.xml"]
            .iter()
            .map(|name| xml_dir.join(name))
            .filter(|path| path.exists())
            .collect();
        let (summon_count, summon_ok) = match self.merge_summon_sources_xml(&summon_paths) {
            Ok(c) => (c, true),
            Err(e) => {
                tracing::warn!("[ASSETS] Failed to index summon sources: {}", e);
                (0, false)
            }
        };

        if summon_ok {
            if let Some(fp) = fingerprint {
                static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                let sidecar = XmlIndexSidecar {
                    schema_version: SCHEMA_VERSION,
                    xml_fingerprint: fp,
                    always_positive_health: self
                        .always_positive_health_types
                        .iter()
                        .copied()
                        .collect(),
                    summon_sources: self
                        .summon_sources
                        .iter()
                        .map(|(&k, v)| (k, v.clone()))
                        .collect(),
                    summon_names: self
                        .summon_names
                        .iter()
                        .map(|(&k, v)| (k, v.clone()))
                        .collect(),
                };
                if let Ok(bytes) = serde_json::to_vec(&sidecar) {
                    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let tmp_path = assets_dir.join(format!(
                        "{}.tmp.{}.{}",
                        SIDECAR_NAME,
                        std::process::id(),
                        seq
                    ));
                    if std::fs::write(&tmp_path, bytes).is_ok()
                        && std::fs::rename(&tmp_path, &sidecar_path).is_err()
                    {
                        let _ = std::fs::remove_file(&tmp_path);
                    }
                }
            }
        }

        (aphi, summon_count)
    }

    fn xml_dir_fingerprint(assets_dir: &Path, xml_dir: &Path) -> Option<u64> {
        use std::hash::{Hash, Hasher};

        let entries = std::fs::read_dir(xml_dir).ok()?;
        let mut meta_list: Vec<(String, u64, u64, u32)> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("xml") {
                continue;
            }
            let Ok(md) = entry.metadata() else {
                continue;
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            let (secs, nanos) = md
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| (d.as_secs(), d.subsec_nanos()))
                .unwrap_or((0, 0));
            meta_list.push((name, md.len(), secs, nanos));
        }
        // Include ObjectID.list metadata because summon resolution also consults
        // `self.name_to_id` loaded from ObjectID.list.
        if let Ok(md) = std::fs::metadata(assets_dir.join("ObjectID.list")) {
            let (secs, nanos) = md
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| (d.as_secs(), d.subsec_nanos()))
                .unwrap_or((0, 0));
            meta_list.push(("..ObjectID.list".to_string(), md.len(), secs, nanos));
        }
        meta_list.sort_by(|a, b| a.0.cmp(&b.0));

        // Deterministic FNV-1a 64-bit hash so fingerprints are stable across
        // process restarts (DefaultHasher uses a random per-process seed).
        struct Fnv1a(u64);
        impl Hasher for Fnv1a {
            fn finish(&self) -> u64 {
                self.0
            }
            fn write(&mut self, bytes: &[u8]) {
                for &b in bytes {
                    self.0 ^= b as u64;
                    self.0 = self.0.wrapping_mul(0x1000_0000_01b3);
                }
            }
        }
        let mut h = Fnv1a(0xcbf2_9ce4_8422_2325);
        meta_list.len().hash(&mut h);
        for item in &meta_list {
            item.hash(&mut h);
        }
        Some(h.finish())
    }

    /// The items that spawn the given summoned creature, in declaration order.
    /// Empty for anything that is not an item-declared summon (pets, and creatures
    /// the game spawns on its own).
    pub fn summon_sources(&self, object_type: i32) -> &[SummonSource] {
        self.summon_sources
            .get(&object_type)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    /// The summoned creature's own display name, as the spawning item's effect
    /// text states it ("Friendly Spirit", "Eye of Marble"). `None` for a creature
    /// no item names, whose row falls back to the object id's own name.
    pub fn summon_name(&self, object_type: i32) -> Option<&str> {
        self.summon_names.get(&object_type).map(|s| s.as_str())
    }

    /// The reverse of [`Self::summon_sources`]: the creatures `item_type` spawns,
    /// each with the entry describing how it does. Lets a summon be traced from an
    /// item that is missing a shoot packet of its own -- a creature spawned by an
    /// ability activation is named only by the item, never by the creature.
    pub fn summoned_by_item(&self, item_type: i32) -> Vec<(i32, SummonSource)> {
        self.summons_by_item
            .get(&item_type)
            .cloned()
            .unwrap_or_default()
    }

    /// Allocation-free check for boss-damaging dungeon mechanics (barrels,
    /// cannons, gunpowder) by display/id name.
    pub fn is_boss_damaging_mechanic(&self, object_type: i32) -> bool {
        let Some(name) = self.objects.get(&object_type).map(|o| o.name()) else {
            return false;
        };
        let bytes = name.as_bytes();
        [
            b"barrel".as_slice(),
            b"cannon".as_slice(),
            b"gunpowder".as_slice(),
        ]
        .iter()
        .any(|needle| {
            bytes
                .windows(needle.len())
                .any(|w| w.eq_ignore_ascii_case(needle))
        })
    }
}

/// The summoned creature's display name, read out of the spawning item's own
/// effect text.
///
/// A summon's object entry carries no `DisplayId` -- `MV Kimono Summon`,
/// `MV Wakibiki Summon` and `MV Happi Summon` are internal ids -- so the only
/// place the game names one is the prose: "Summon a Friendly Spirit which slows
/// enemies and zaps them for 150 damage/sec", "Summon an Eye of Marble for 4.5
/// seconds". Only a sentence that *is* a summon statement counts: a set bonus
/// that merely mentions summoning ("Wearing X along with this ring allows you to
/// summon Blizzard") must not rename the item's real summon.
fn summon_name_from_text(description: &str) -> Option<String> {
    let text = description.trim_start();
    if !text.to_ascii_lowercase().starts_with("summon") {
        return None;
    }
    let mut rest = text["summon".len()..].trim_start();
    // "Summons a mind minion" -- the plural verb reads the same way.
    rest = rest.strip_prefix('s').unwrap_or(rest).trim_start();
    rest = rest
        .strip_prefix("a ")
        .or_else(|| rest.strip_prefix("an "))
        .or_else(|| rest.strip_prefix("the "))
        .unwrap_or(rest);
    let stop = rest.find(['.', ',', '!', ';']).unwrap_or(rest.len());
    let rest = &rest[..stop];
    // Cut at the earliest clause boundary, so "Summon a Friendly Spirit which
    // slows..." yields the name and not the sentence.
    let cut = [
        " which", " that", " who", " for", " to ", " and ", " when", " in ", " with",
    ]
    .iter()
    .filter_map(|c| rest.find(c))
    .min()
    .unwrap_or(rest.len());
    let name = rest[..cut].trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// Parse hex type string (e.g., "0xa00" -> 2560).
fn parse_hex_type(s: &str) -> Option<i32> {
    let s = s.trim();
    if s.starts_with("0x") || s.starts_with("0X") {
        i32::from_str_radix(&s[2..], 16).ok()
    } else {
        s.parse().ok()
    }
}

/// Collect an XML element's attributes into a name -> value map.
fn attrs_to_map(e: &quick_xml::events::BytesStart) -> HashMap<String, String> {
    e.attributes()
        .flatten()
        .map(|a| {
            (
                String::from_utf8_lossy(a.key.as_ref()).to_string(),
                String::from_utf8_lossy(&a.value).to_string(),
            )
        })
        .collect()
}

/// Read a float attribute, defaulting when absent/unparsable.
fn af(m: &HashMap<String, String>, k: &str, d: f32) -> f32 {
    m.get(k).and_then(|v| v.parse().ok()).unwrap_or(d)
}

/// Read a u32 attribute, defaulting when absent/unparsable.
fn au(m: &HashMap<String, String>, k: &str, d: u32) -> u32 {
    m.get(k).and_then(|v| v.parse().ok()).unwrap_or(d)
}

/// Parse `LethalStrike` proc attributes. Shared by the `OnConditionEndActivate`
/// cloak form and the `OnSwitchAbilityActivate` sigil form.
fn parse_lethal_strike_params(m: &HashMap<String, String>) -> LethalStrikeParams {
    let mut p = LethalStrikeParams {
        ignore_flat: 0.0,
        ignore_perc: 0.0,
        stat_mod_flat: 0.0,
        stat_mod_perc: 0.0,
        stat_mod_scaling_min: 0.0,
        scaling_stat: ScalingStat::Wisdom,
        duration: 0.0,
        extra_shots: 0,
        on_shoot: false,
        required_condition_bit: 0,
    };
    for (key, value) in m {
        match key.as_str() {
            "ignoreFlat" => p.ignore_flat = value.parse().unwrap_or(0.0),
            "ignorePerc" => p.ignore_perc = value.parse().unwrap_or(0.0),
            "statModFlat" => p.stat_mod_flat = value.parse().unwrap_or(0.0),
            "statModPerc" => p.stat_mod_perc = value.parse().unwrap_or(0.0),
            "statModScalingMin" => p.stat_mod_scaling_min = value.parse().unwrap_or(0.0),
            "scalingStat" => {
                if let Some(s) = ScalingStat::parse(value) {
                    p.scaling_stat = s;
                }
            }
            "duration" => p.duration = value.parse().unwrap_or(0.0),
            _ => {}
        }
    }
    p
}

/// Primary condition bit for a `requiredConditions` name. Only the bits that
/// gate an on-shoot Lethal Strike need to be mapped; unknown names return
/// `None`, leaving the buff ungated rather than silently disabling it.
fn condition_bit(name: &str) -> Option<i32> {
    match name.trim().to_ascii_lowercase().as_str() {
        "stasis immune" | "stasisimmune" => Some(0x0040_0000),
        "invisible" => Some(0x0000_1000),
        "speedy" => Some(0x0000_4000),
        "damaging" => Some(0x0004_0000),
        "berserk" => Some(0x0008_0000),
        "armored" => Some(0x0200_0000),
        _ => None,
    }
}

/// Parse one `FillMeter` element's attributes.
fn parse_meter_fill(m: &HashMap<String, String>, trigger: MeterFillTrigger) -> MeterFill {
    MeterFill {
        trigger,
        meter_id: au(m, "idMeter", 0),
        amount_worn: af(m, "amountWorn", 0.0),
        amount: af(m, "amount", 0.0),
        cooldown_s: af(m, "cooldown", 0.0),
    }
}

fn parse_detonate_hex(m: &HashMap<String, String>) -> DetonateHexEffect {
    DetonateHexEffect {
        radius: af(m, "radius", 0.0),
        base_damage: af(m, "baseDamage", 0.0),
        stack_damage: af(m, "stackDamage", 0.0),
        stack_multiplier: af(m, "stackMultiplier", 0.0),
        scaling_stat: m.get("scalingStat").and_then(|s| ScalingStat::parse(s)),
        stat_mod_scaling_min: af(m, "statModScalingMin", 0.0),
        stat_mod_base_damage: af(m, "statModBaseDamage", 0.0),
        stat_mod_stack_damage: af(m, "statModStackDamage", 0.0),
        stat_mod_radius: af(m, "statModRadius", 0.0),
    }
}

fn parse_poison_grenade(m: &HashMap<String, String>) -> PoisonGrenadeEffect {
    PoisonGrenadeEffect {
        radius: af(m, "radius", 0.0),
        impact_damage: af(m, "impactDamage", 0.0),
        total_damage: af(m, "totalDamage", 0.0),
        duration_s: af(m, "duration", 0.0),
        scaling_stat: m.get("scalingStat").and_then(|s| ScalingStat::parse(s)),
        stat_mod_scaling_min: af(m, "statModScalingMin", 0.0),
        stat_mod_damage: af(m, "statModDamage", 0.0),
        stat_mod_impact_damage: af(m, "statModImpactDamage", 0.0),
        stat_mod_radius: af(m, "statModRadius", 0.0),
    }
}

/// Build a `ProjectileBurst` from a `Shoot`/`BulletNova` `<Activate>` plus the
/// owning item's `<Projectile>` damage range. `default_shots` is used when the
/// effect element has no `numShots` (e.g. a spell using `<NumProjectiles>`).
fn parse_projectile_burst(
    m: &HashMap<String, String>,
    proj: (f32, f32, bool),
    default_shots: i32,
) -> ProjectileBurstEffect {
    ProjectileBurstEffect {
        min_damage: proj.0,
        max_damage: proj.1,
        num_shots: m
            .get("numShots")
            .and_then(|v| v.parse().ok())
            .unwrap_or(default_shots),
        armor_piercing: proj.2,
        scaling_stat: m.get("scalingStat").and_then(|s| ScalingStat::parse(s)),
        stat_mod_scaling_min: af(m, "statModScalingMin", 0.0),
        stat_mod_damage: af(m, "statModDamage", 0.0),
        stat_mod_num_shots: af(m, "statModNumShots", 0.0),
    }
}

fn parse_restore(m: &HashMap<String, String>, is_mp: bool) -> RestoreEffect {
    RestoreEffect {
        amount: af(m, "amount", 0.0),
        is_mp,
        scaling_stat: m.get("scalingStat").and_then(|s| ScalingStat::parse(s)),
        stat_mod_scaling_min: af(m, "statModScalingMin", 0.0),
        stat_mod_amount: af(m, "statModAmount", 0.0),
    }
}

fn parse_lightning(m: &HashMap<String, String>) -> LightningEffect {
    LightningEffect {
        total_damage: af(m, "totalDamage", 0.0),
        decr_damage: af(m, "decrDamage", 0.0),
        max_targets: m
            .get("maxTargets")
            .and_then(|v| v.parse().ok())
            .unwrap_or(1),
        wis_damage_base: af(m, "wisDamageBase", 0.0),
        wis_min: af(m, "wisMin", 0.0),
        wis_per_target: af(m, "wisPerTarget", 0.0),
        aoe_damage: af(m, "aoeDamage", 0.0),
        aoe_activation_count: m
            .get("aoeActivationCount")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0),
        aoe_max_targets: m
            .get("aoeMaxTargets")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0),
        aoe_range: af(m, "aoeRange", 0.0),
        scaling_stat: m.get("scalingStat").and_then(|s| ScalingStat::parse(s)),
        stat_mod_scaling_min: af(m, "statModScalingMin", 0.0),
        stat_mod_damage: af(m, "statModDamage", 0.0),
        stat_mod_per_target: af(m, "statModPerTarget", 0.0),
        stat_mod_radius: af(m, "statModRadius", 0.0),
    }
}

fn parse_trap(m: &HashMap<String, String>) -> TrapEffect {
    TrapEffect {
        total_damage: af(m, "totalDamage", 0.0),
        radius: af(m, "radius", 0.0),
        bomb_damage: af(m, "bombDamage", 0.0),
        bomb_count: af(m, "bombCount", 0.0),
        scaling_stat: m.get("scalingStat").and_then(|s| ScalingStat::parse(s)),
        stat_mod_scaling_min: af(m, "statModScalingMin", 0.0),
        stat_mod_trap_damage: af(m, "statModTrapDamage", 0.0),
        stat_mod_bomb_damage: af(m, "statModBombDamage", 0.0),
        throw_time_s: af(m, "throwTime", 0.0),
        duration_s: af(m, "duration", 0.0),
        bomb_delay_s: af(m, "bombDelay", 0.0),
        bomb_trigger_count: af(m, "bombTriggerCount", 1.0).round().max(1.0) as i32,
        bomb_trigger_period_s: af(m, "bombTriggerPeriod", 0.0),
    }
}

fn parse_vampire_blast(m: &HashMap<String, String>) -> VampireBlastEffect {
    VampireBlastEffect {
        total_damage: af(m, "totalDamage", 0.0),
        heal: af(m, "heal", 0.0),
        ignore_def: af(m, "ignoreDef", 0.0),
        radius: af(m, "radius", 0.0),
        wis_damage_base: af(m, "wisDamageBase", 0.0),
        wis_min: af(m, "wisMin", 0.0),
    }
}

fn parse_damage_nova(m: &HashMap<String, String>) -> DamageNovaEffect {
    DamageNovaEffect {
        activation_count: af(m, "activationCount", 1.0),
        time: af(m, "time", 0.0),
        min_damage: af(m, "minDamage", 0.0),
        max_damage: af(m, "maxDamage", 0.0),
        radius: af(m, "radius", 0.0),
        scaling_stat: m.get("scalingStat").and_then(|s| ScalingStat::parse(s)),
        stat_mod_scaling_min: af(m, "statModScalingMin", 0.0),
        stat_mod_damage: af(m, "statModDamage", 0.0),
        stat_mod_activation_count: af(m, "statModActivationCount", 0.0),
        stat_mod_radius: af(m, "statModRadius", 0.0),
    }
}

/// Collection of loaded tile assets with efficient lookup.
#[derive(Debug, Default)]
pub struct TileList {
    /// Map from tile ID to asset data
    tiles: HashMap<i32, TileAsset>,
}

impl TileList {
    /// Create a new empty tile list.
    pub fn new() -> Self {
        Self {
            tiles: HashMap::new(),
        }
    }

    /// Load tile list from a file path.
    ///
    /// File format: `id;textureData;damage;idName`
    pub fn load_from_file<P: AsRef<Path>>(path: P) -> Result<Self, std::io::Error> {
        let file = File::open(path)?;
        let reader = BufReader::new(file);
        let mut tiles = HashMap::new();

        for line in reader.lines() {
            let line = line?;
            if line.is_empty() || line.starts_with('#') {
                continue;
            }

            if let Some(asset) = Self::parse_tile_line(&line) {
                tiles.insert(asset.id, asset);
            }
        }

        // Add placeholder for unknown tiles
        tiles.insert(
            -1,
            TileAsset {
                id: -1,
                id_name: "Unknown".to_string(),
                damage: 0,
                textures: Vec::new(),
            },
        );

        Ok(Self { tiles })
    }

    /// Parse a single line from TileID.list
    /// Format: `id;textureData;damageMin,damageMax;idName`
    fn parse_tile_line(line: &str) -> Option<TileAsset> {
        let parts: Vec<&str> = line.split(';').collect();
        if parts.len() < 4 {
            return None;
        }

        let id = parts[0].parse::<i32>().ok()?;
        let texture_data = parts[1];
        let damage_str = parts[2];
        let id_name = parts[3].to_string();

        // Parse damage (min,max - we take min since they're usually equal)
        let damage = if damage_str.is_empty() {
            0
        } else {
            let damage_parts: Vec<&str> = damage_str.split(',').collect();
            damage_parts[0].parse::<i32>().unwrap_or(0)
        };

        // Parse textures
        let textures = ObjectList::parse_textures(texture_data);

        Some(TileAsset {
            id,
            id_name,
            damage,
            textures,
        })
    }

    /// Look up a tile by ID.
    pub fn get(&self, id: i32) -> Option<&TileAsset> {
        self.tiles.get(&id)
    }

    /// Get the name for a tile ID.
    pub fn name(&self, id: i32) -> Option<&str> {
        self.tiles.get(&id).map(|t| t.id_name.as_str())
    }

    /// Get the number of loaded tiles.
    pub fn len(&self) -> usize {
        self.tiles.len()
    }

    /// Check if the list is empty.
    pub fn is_empty(&self) -> bool {
        self.tiles.is_empty()
    }
}

/// Parse a string as a hex (`0x...`) or decimal number into `u32`.
fn parse_hex_u32(s: &str) -> u32 {
    let s = s.trim();
    if s.starts_with("0x") || s.starts_with("0X") {
        u32::from_str_radix(&s[2..], 16).unwrap_or(0)
    } else {
        s.parse().unwrap_or(0)
    }
}

/// Decoded Tex1/Tex2 information.
#[derive(Debug, Clone, PartialEq)]
pub enum TexInfo {
    /// No dye or cloth applied.
    None,
    /// Solid RGB color dye (`0x01RRGGBB`).
    Color(u8, u8, u8),
    /// Textile pattern: sprite sheet name + index within it.
    Textile { sheet: &'static str, index: i32 },
}

/// Decode a RotMG Tex1/Tex2 value.
///
/// Encoding:
/// - `0x00000000` / `0xFFFFFFFF` → [`TexInfo::None`]
/// - `0x01RRGGBB` → [`TexInfo::Color`] (solid dye)
/// - `0x04______` → [`TexInfo::Textile`] (`textile4x4`)
/// - `0x05______` → [`TexInfo::Textile`] (`textile5x5`)
/// - `0x09______` → [`TexInfo::Textile`] (`textile9x9`)
/// - `0x0A______` → [`TexInfo::Textile`] (`textile10x10`)
pub fn decode_tex(tex: u32) -> TexInfo {
    if tex == 0 || tex == 0xFFFF_FFFF {
        return TexInfo::None;
    }

    let high_byte = (tex >> 24) & 0xFF;
    let index = (tex & 0x00FF_FFFF) as i32;

    match high_byte {
        0x01 => TexInfo::Color(
            ((tex >> 16) & 0xFF) as u8,
            ((tex >> 8) & 0xFF) as u8,
            (tex & 0xFF) as u8,
        ),
        0x04 => TexInfo::Textile {
            sheet: "textile4x4",
            index,
        },
        0x05 => TexInfo::Textile {
            sheet: "textile5x5",
            index,
        },
        0x09 => TexInfo::Textile {
            sheet: "textile9x9",
            index,
        },
        0x0A => TexInfo::Textile {
            sheet: "textile10x10",
            index,
        },
        _ => TexInfo::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_scaling_stat_the_game_data_uses_parses() {
        // The eight RotMG stats the live `<Activate>` elements scale off. `MAHMP`
        // is not a typo on this side: Kaiju Skull declares it, and dropping the
        // name silently zeroed the summon's bonus.
        for (name, want) in [
            ("WIS", ScalingStat::Wisdom),
            ("ATT", ScalingStat::Attack),
            ("DEF", ScalingStat::Defense),
            ("DEX", ScalingStat::Dexterity),
            ("VIT", ScalingStat::Vitality),
            ("SPD", ScalingStat::Speed),
            ("MAXMP", ScalingStat::MaxMp),
            ("MAXHP", ScalingStat::MaxHp),
            ("HP", ScalingStat::MaxHp),
            ("MAHMP", ScalingStat::MaxHp),
        ] {
            assert_eq!(ScalingStat::parse(name), Some(want), "{name} must parse");
        }
        assert_eq!(ScalingStat::parse("NOPE"), None);
    }

    #[test]
    fn a_shuriken_scales_its_damage_off_its_stat() {
        let sh = ShurikenEffect {
            min_damage: 400.0,
            max_damage: 500.0,
            num_projectiles: 1,
            armor_piercing: false,
            scaling_stat: Some(ScalingStat::Dexterity),
            stat_mod_scaling_min: 50.0,
            stat_mod_damage: 4.0,
        };
        assert_eq!((sh.min_for(50), sh.max_for(50)), (400, 500), "at the floor");
        assert_eq!((sh.min_for(80), sh.max_for(80)), (520, 620), "+4 per point");
        assert_eq!(
            (sh.min_for(20), sh.max_for(20)),
            (400, 500),
            "below the floor clamps"
        );
    }

    #[test]
    fn test_parse_object_line() {
        let line = "2827;Sword of the Colossus;Equipment;Weapon;1,200,275,1;0,lofiObj5,;UT;SwordOfTheColossus";
        let asset = ObjectList::parse_object_line(line).unwrap();

        assert_eq!(asset.id, 2827);
        assert_eq!(asset.display_name, "Sword of the Colossus");
        assert_eq!(asset.class, "Equipment");
        assert_eq!(asset.group, "Weapon");
        assert_eq!(asset.labels, "UT");
        assert_eq!(asset.id_name, "SwordOfTheColossus");

        assert_eq!(asset.textures.len(), 1);
        assert_eq!(asset.textures[0].name, "lofiObj5");
        assert_eq!(asset.textures[0].index, 0);

        assert_eq!(asset.projectiles.len(), 1);
        assert_eq!(asset.projectiles[0].min_damage, 200);
        assert_eq!(asset.projectiles[0].max_damage, 275);
        assert!(asset.projectiles[0].armor_piercing);
    }

    #[test]
    fn test_parse_object_line_defense_field() {
        // 13-field line: enemy with base defense in the trailing field.
        let line = "4324;Oryx the Mad God;Character;;;chars8x8dObjects:0x10;ENEMY,BOSS;Oryx the Mad God 3;;;;0;40";
        let asset = ObjectList::parse_object_line(line).unwrap();
        assert_eq!(asset.defense, 40);

        // Back-compat: an 8-field line has no defense field and defaults to 0.
        let old = "2827;Sword of the Colossus;Equipment;Weapon;1,200,275,1;0,lofiObj5,;UT;SwordOfTheColossus";
        assert_eq!(ObjectList::parse_object_line(old).unwrap().defense, 0);
    }

    #[test]
    fn summon_sources_indexes_items_and_their_triggers() {
        // The summoned entity is referenced by name, so the pass has to resolve
        // names across the files it is given (the creature lives in allies.xml,
        // the item in equip.xml) and keep the trigger and proc chance.
        let mut list = ObjectList::new();
        let equip = r#"<Objects>
  <Object type="0x3849" id="Sovereign Mace">
    <DisplayId>Sovereign Mace</DisplayId>
    <Class>Equipment</Class>
    <SlotType>19</SlotType>
    <Activate objectId="Summon Bear" summonCost="60" lifeTime="45">SpawnCreep</Activate>
    <EffectInfo description="Summons a Bear that deals damage." name="On Use" />
  </Object>
  <Object type="0x9581" id="Sovereign Mace (SB)">
    <DisplayId>Sovereign Mace</DisplayId>
    <Class>Equipment</Class>
    <SlotType>19</SlotType>
    <Activate objectId="Summon Bear">SpawnCreep</Activate>
  </Object>
  <Object type="0x6102" id="Soul's Guidance">
    <DisplayId>Soul's Guidance</DisplayId>
    <Class>Equipment</Class>
    <SlotType>8</SlotType>
    <Projectile></Projectile>
    <AddOnPlayerShootActivate cooldown="0.4" objectId="Guided Forgotten Soul" proc="0.15">Pet</AddOnPlayerShootActivate>
  </Object>
  <Object type="0xb2b" id="Bloodsucker Skull">
    <DisplayId>Bloodsucker Skull</DisplayId>
    <Class>Equipment</Class>
    <SlotType>19</SlotType>
    <Activate numDead="1" undeadId="Bloodsucker Undead">RaiseDead</Activate>
  </Object>
  <Object type="0x1111" id="Plain Ring">
    <DisplayId>Plain Ring</DisplayId>
    <Class>Equipment</Class>
    <SlotType>9</SlotType>
    <Activate amount="5" stat="ATT">IncrementStat</Activate>
  </Object>
</Objects>"#;
        let allies = r#"<Objects>
  <Object type="0x89b1" id="Summon Bear">
    <DisplayId>Bear</DisplayId>
    <Class>Summon</Class>
  </Object>
  <Object type="0x6101" id="Guided Forgotten Soul">
    <DisplayId>Guided Forgotten Soul</DisplayId>
    <Class>Summon</Class>
  </Object>
  <Object type="0x16b0" id="Bloodsucker Undead">
    <DisplayId>Bloodsucker Undead</DisplayId>
    <Class>Undead</Class>
  </Object>
</Objects>"#;
        let dir = std::env::temp_dir().join(format!("rh_summon_sources_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let equip_path = dir.join("equip.xml");
        let allies_path = dir.join("allies.xml");
        std::fs::write(&equip_path, equip).unwrap();
        std::fs::write(&allies_path, allies).unwrap();

        let added = list
            .merge_summon_sources_xml(&[equip_path.clone(), allies_path.clone()])
            .expect("the fixture parses");
        assert_eq!(added, 4, "two maces, one kick proc and one skull raise");

        let bear = list.summon_sources(0x89b1);
        assert_eq!(bear.len(), 2);
        assert!(bear.iter().all(|s| s.item_name == "Sovereign Mace"));
        assert_eq!(bear[0].item_type, 0x3849);
        assert_eq!(bear[0].trigger, SummonTrigger::Use);
        assert_eq!(bear[0].chance, 1.0);
        // The item's own effect text claims damage, and it says so in an element
        // *after* the Activate that names the creature: the flag is applied to
        // every link an object declares, so element order cannot matter.
        assert!(bear[0].deals_damage);
        // The second mace declares no effect text at all.
        assert!(!bear[1].deals_damage);

        let soul = list.summon_sources(0x6101);
        assert_eq!(soul.len(), 1);
        assert_eq!(soul[0].item_name, "Soul's Guidance");
        assert_eq!(soul[0].trigger, SummonTrigger::OnShoot);
        assert!((soul[0].chance - 0.15).abs() < 1e-6);
        // Nothing claims it deals damage, so it is not credited packet damage.
        assert!(!soul[0].deals_damage);

        let undead = list.summon_sources(0x16b0);
        assert_eq!(undead.len(), 1);
        assert_eq!(undead[0].trigger, SummonTrigger::Use);
        assert!(undead[0].item_name.contains("Bloodsucker"));

        // A non-summon activate contributes nothing, and an object with no
        // `<SlotType>` is not an item even if it spawns something.
        assert!(list.summon_sources(0x1111).is_empty());
        // A creature nothing declares has no source.
        assert!(list.summon_sources(0x4683).is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_parse_object_line_hitbox_scale_field() {
        // 14-field line: enemy with a CustomHitbox scale in the trailing field.
        let line = "3334;Limon the Sprite God;Character;;;spriteWorldChars16x16:0x04;ENEMY,BOSS;Limon the Sprite God;;;;0;16;2";
        let asset = ObjectList::parse_object_line(line).unwrap();
        assert_eq!(asset.defense, 16);
        assert!((asset.hitbox_scale - 2.0).abs() < 1e-6);

        // Back-compat: a 13-field line has no hitbox field and defaults to 1.0.
        let old = "4324;Oryx the Mad God;Character;;;chars8x8dObjects:0x10;ENEMY,BOSS;Oryx the Mad God 3;;;;0;40";
        assert!((ObjectList::parse_object_line(old).unwrap().hitbox_scale - 1.0).abs() < 1e-6);
    }

    #[test]
    fn test_parse_object_line_new_format() {
        // Test new format from XML parser: name:0xHEX
        let line = "1;;Projectile;;;lofiObj2:0x70;;Heavy Crossbow Bolt";
        let asset = ObjectList::parse_object_line(line).unwrap();

        assert_eq!(asset.id, 1);
        assert_eq!(asset.class, "Projectile");
        assert_eq!(asset.id_name, "Heavy Crossbow Bolt");

        assert_eq!(asset.textures.len(), 1);
        assert_eq!(asset.textures[0].name, "lofiObj2");
        assert_eq!(asset.textures[0].index, 0x70);
    }

    #[test]
    fn build_display_index_resolves_shared_name_to_canonical_enemy() {
        // A display name shared by the main boss, an invisible spawned clone,
        // and an NPC should resolve to the visible boss (matching loot history).
        let lines = [
            "23681;Soulwarden Murcian;Character;;;specPenChars16x16:0;ENEMY,BOSS,BOSSFIGHT;SpecPen Soulwarden Murcian",
            "23757;Soulwarden Murcian;Character;;;invisible:0,specPenObjects16x16:693;ENEMY,BOSS_SPAWNED,BOSSFIGHT;SpecPen Murcian Clone",
            "23797;Soulwarden Murcian;Character;;;specPenObjects32x32:477;;SpecPen Admin Murcian NPC",
        ];
        let mut objects = HashMap::new();
        for line in lines {
            let asset = ObjectList::parse_object_line(line).unwrap();
            objects.insert(asset.id, asset);
        }

        let index = ObjectList::build_display_index(&objects);
        assert_eq!(index.get("soulwarden murcian"), Some(&23681));
    }

    #[test]
    fn build_display_index_prefers_visible_texture_over_invisible() {
        // Same name on an invisible marker and a visible decoration: pick the
        // one that can actually be drawn.
        let lines = [
            "100;Thing;GameObject;;;invisible:0;ENEMY;Thing Marker",
            "101;Thing;GameObject;;;lofiObj:5;;Thing Visible",
        ];
        let mut objects = HashMap::new();
        for line in lines {
            let asset = ObjectList::parse_object_line(line).unwrap();
            objects.insert(asset.id, asset);
        }

        let index = ObjectList::build_display_index(&objects);
        assert_eq!(index.get("thing"), Some(&101));
    }

    #[test]
    fn build_display_index_indexes_empty_display_encounter_boss() {
        // New encounter bosses ship with an empty display name (their readable
        // name is the id_name) and carry the real sprite + ENCOUNTER label, while
        // a same-named invisible marker holds the display name. The renderable
        // boss must win the name lookup so mission cards get an icon. Cube Deity
        // has no display-name twin at all and must still resolve via its id_name.
        let lines = [
            "47909;;Character;;;sorcEncountersChars16x16:57;ENEMY,ENCOUNTER,ADEPT_ENCOUNTER;Towering Perfection",
            "47923;Towering Perfection;Character;;;invisible:0;;Tower Pattern",
            "47927;;Character;;;sorcEncountersObjects16x16:298;ENEMY,ENCOUNTER,VETERAN_ENCOUNTER;Cube Deity",
        ];
        let mut objects = HashMap::new();
        for line in lines {
            let asset = ObjectList::parse_object_line(line).unwrap();
            objects.insert(asset.id, asset);
        }

        let index = ObjectList::build_display_index(&objects);
        assert_eq!(index.get("towering perfection"), Some(&47909));
        assert_eq!(index.get("cube deity"), Some(&47927));
    }

    #[test]
    fn build_display_index_prefers_canonical_id_name_over_helper_tie() {
        // Jotunn Shockwave (39840) and Jotunn (42371) are both unlabelled
        // renderable Character objects sharing DisplayId "Jotunn". The canonical
        // boss whose id_name matches its display_name must beat the lower-ID
        // shockwave helper.
        let lines = [
            "39840;Jotunn;Character;;100:100:0;chars8x8rEncounters:10;;Jotunn Shockwave",
            "42371;Jotunn;Character;;100:100:0;d3Chars16x16rEmbed:83,lofiChar16x16:124;;Jotunn",
        ];
        let mut objects = HashMap::new();
        for line in lines {
            let asset = ObjectList::parse_object_line(line).unwrap();
            objects.insert(asset.id, asset);
        }

        let index = ObjectList::build_display_index(&objects);
        assert_eq!(index.get("jotunn"), Some(&42371));
    }

    #[test]
    fn test_parse_textures() {
        let textures = ObjectList::parse_textures("0,lofiObj,1,lofiObj2,");
        assert_eq!(textures.len(), 2);
        assert_eq!(textures[0].index, 0);
        assert_eq!(textures[0].name, "lofiObj");
        assert_eq!(textures[1].index, 1);
        assert_eq!(textures[1].name, "lofiObj2");
    }

    #[test]
    fn test_parse_textures_new_format() {
        // New format: name:index
        let textures = ObjectList::parse_textures("lofiObj:0x70,lofiObj2:0xde");
        assert_eq!(textures.len(), 2);
        assert_eq!(textures[0].name, "lofiObj");
        assert_eq!(textures[0].index, 0x70);
        assert_eq!(textures[1].name, "lofiObj2");
        assert_eq!(textures[1].index, 0xde);
    }

    #[test]
    fn test_parse_projectiles_new_format() {
        // New format: min:max:ap,min:max:ap
        let projectiles = ObjectList::parse_projectiles("100:200:0,150:300:1");
        assert_eq!(projectiles.len(), 2);
        assert_eq!(projectiles[0].min_damage, 100);
        assert_eq!(projectiles[0].max_damage, 200);
        assert!(!projectiles[0].armor_piercing);
        assert_eq!(projectiles[1].min_damage, 150);
        assert_eq!(projectiles[1].max_damage, 300);
        assert!(projectiles[1].armor_piercing);
    }

    #[test]
    fn test_find_portal_prefers_id_name_match() {
        // When multiple portals share the same display_name, prefer the one
        // whose id_name contains the dungeon name (fixes the Tavern wrong-sprite case).
        let mut list = ObjectList::new();
        list.objects.insert(
            17917,
            ObjectAsset {
                id: 17917,
                id_name: "Beer God Encounter Portal".to_string(),
                display_name: "The Tavern".to_string(),
                class: "Portal".to_string(),
                group: String::new(),
                labels: String::new(),
                textures: Vec::new(),
                projectiles: Vec::new(),
                mask: None,
                tex1: 0,
                tex2: 0,
                slot_type: 0,
                defense: 0,
                hitbox_scale: 1.0,
                tier: None,
                feed_power: 0,
                fame_bonus: 0,
                bag_type: 0,
                set_name: None,
                lethal_strike: None,
                collection_icon: None,
                rate_of_fire: 1.0,
                num_projectiles: 1,
                stat_bonuses: StatBonuses::default(),
                weapon_procs: Vec::new(),
            },
        );
        list.objects.insert(
            17744,
            ObjectAsset {
                id: 17744,
                id_name: "The Tavern Portal".to_string(),
                display_name: "The Tavern".to_string(),
                class: "Portal".to_string(),
                group: String::new(),
                labels: String::new(),
                textures: Vec::new(),
                projectiles: Vec::new(),
                mask: None,
                tex1: 0,
                tex2: 0,
                slot_type: 0,
                defense: 0,
                hitbox_scale: 1.0,
                tier: None,
                feed_power: 0,
                fame_bonus: 0,
                bag_type: 0,
                set_name: None,
                lethal_strike: None,
                collection_icon: None,
                rate_of_fire: 1.0,
                num_projectiles: 1,
                stat_bonuses: StatBonuses::default(),
                weapon_procs: Vec::new(),
            },
        );

        // Must always resolve to 17744 ("The Tavern Portal"), not the encounter portal
        assert_eq!(list.find_portal_for_dungeon("The Tavern"), Some(17744));
    }

    #[test]
    fn test_object_name() {
        let asset = ObjectAsset {
            id: 1,
            id_name: "TestItem".to_string(),
            display_name: "Test Item Display".to_string(),
            class: String::new(),
            group: String::new(),
            labels: String::new(),
            textures: Vec::new(),
            projectiles: Vec::new(),
            mask: None,
            tex1: 0,
            tex2: 0,
            slot_type: 0,
            defense: 0,
            hitbox_scale: 1.0,
            tier: None,
            feed_power: 0,
            fame_bonus: 0,
            bag_type: 0,
            set_name: None,
            lethal_strike: None,
            collection_icon: None,
            rate_of_fire: 1.0,
            num_projectiles: 1,
            stat_bonuses: StatBonuses::default(),
            weapon_procs: Vec::new(),
        };
        assert_eq!(asset.name(), "Test Item Display");

        let asset_no_display = ObjectAsset {
            id: 2,
            id_name: "TestItem2".to_string(),
            display_name: String::new(),
            class: String::new(),
            group: String::new(),
            labels: String::new(),
            textures: Vec::new(),
            projectiles: Vec::new(),
            mask: None,
            tex1: 0,
            tex2: 0,
            slot_type: 0,
            defense: 0,
            hitbox_scale: 1.0,
            tier: None,
            feed_power: 0,
            fame_bonus: 0,
            bag_type: 0,
            set_name: None,
            lethal_strike: None,
            collection_icon: None,
            rate_of_fire: 1.0,
            num_projectiles: 1,
            stat_bonuses: StatBonuses::default(),
            weapon_procs: Vec::new(),
        };
        assert_eq!(asset_no_display.name(), "TestItem2");
    }

    #[test]
    #[ignore] // Requires extraction to have run first
    fn test_load_extracted_object_list() {
        let output_dir = std::env::temp_dir().join("RealmHound_test_assets");
        let list_path = output_dir.join("ObjectID.list");

        if !list_path.exists() {
            println!("ObjectID.list not found - run extraction test first");
            return;
        }

        let object_list =
            ObjectList::load_from_file(&list_path).expect("Failed to load ObjectID.list");

        println!("Loaded {} objects", object_list.len());

        // Verify we loaded a reasonable number
        assert!(object_list.len() > 1000, "Should have loaded many objects");

        // Verify we can look up objects by ID
        if let Some(obj) = object_list.get(1) {
            println!("Object 1: {} ({})", obj.name(), obj.class);
            assert!(!obj.textures.is_empty(), "Object should have textures");
        }
    }

    #[test]
    #[ignore] // Requires ObjectID.list in an explicit assets folder
    fn test_list_beacon_sprites() {
        // Load ObjectID.list from an explicitly configured assets folder; never
        // depend on a developer machine's LOCALAPPDATA.
        let Some(assets_dir) =
            std::env::var_os("REALMHOUND_TEST_ASSETS_DIR").map(std::path::PathBuf::from)
        else {
            println!("set REALMHOUND_TEST_ASSETS_DIR to run this manual beacon-sprite test");
            return;
        };
        let list_path = assets_dir.join("ObjectID.list");

        if !list_path.exists() {
            println!("ObjectID.list not found at {:?}", list_path);
            return;
        }

        let object_list =
            ObjectList::load_from_file(&list_path).expect("Failed to load ObjectID.list");

        println!("\n=== Beacon Sprites (beacons32x32) - 1 per object ===\n");

        // Collect unique beacon sprite indices we've seen
        let mut seen_indices: std::collections::HashSet<i32> = std::collections::HashSet::new();
        let mut beacon_entries: Vec<(i32, String, String, i32)> = Vec::new(); // (id, name, display_name, sprite_index)

        for obj in object_list.iter() {
            // Skip captured beacons
            if obj.display_name.to_lowercase().contains("captured")
                || obj.id_name.to_lowercase().contains("captured")
            {
                continue;
            }

            // Check if any texture uses beacons32x32
            for tex in &obj.textures {
                if tex.name == "beacons32x32" {
                    // Only add if we haven't seen this sprite index yet
                    if !seen_indices.contains(&tex.index) {
                        seen_indices.insert(tex.index);
                        beacon_entries.push((
                            obj.id,
                            obj.id_name.clone(),
                            obj.display_name.clone(),
                            tex.index,
                        ));
                    }
                    break; // Only use first texture per object
                }
            }
        }

        // Sort by sprite index
        beacon_entries.sort_by_key(|(_, _, _, idx)| *idx);

        println!("| Sprite Index | Object ID | ID Name | Display Name |");
        println!("|--------------|-----------|---------|--------------|");
        for (id, id_name, display_name, sprite_idx) in &beacon_entries {
            println!(
                "| {:12} | {:9} | {} | {} |",
                sprite_idx, id, id_name, display_name
            );
        }

        println!("\nTotal unique beacon sprites: {}", beacon_entries.len());
    }

    #[test]
    fn test_merge_parses_blueprint_unlock_target() {
        // A blueprint's unlocked item comes from its
        // <Activate id="X">UnlockForgeBlueprint</Activate>, where X is the
        // target item's internal id (not the blueprint's display name).
        let mut list = ObjectList::new();
        list.insert_asset(
            100,
            ObjectAsset {
                id: 100,
                id_name: "Divinity".to_string(),
                display_name: "Divinity".to_string(),
                class: "Equipment".to_string(),
                group: "Weapon".to_string(),
                labels: String::new(),
                textures: Vec::new(),
                projectiles: Vec::new(),
                mask: None,
                tex1: 0,
                tex2: 0,
                slot_type: 0,
                defense: 0,
                hitbox_scale: 1.0,
                tier: None,
                feed_power: 0,
                fame_bonus: 0,
                bag_type: 0,
                set_name: None,
                lethal_strike: None,
                collection_icon: None,
                rate_of_fire: 1.0,
                num_projectiles: 1,
                stat_bonuses: StatBonuses::default(),
                weapon_procs: Vec::new(),
            },
        );
        list.insert_asset(
            200,
            ObjectAsset {
                id: 200,
                id_name: "Blueprint_1".to_string(),
                display_name: "Divinity Blueprint".to_string(),
                class: "Equipment".to_string(),
                group: String::new(),
                labels: String::new(),
                textures: Vec::new(),
                projectiles: Vec::new(),
                mask: None,
                tex1: 0,
                tex2: 0,
                slot_type: 0,
                defense: 0,
                hitbox_scale: 1.0,
                tier: None,
                feed_power: 0,
                fame_bonus: 0,
                bag_type: 0,
                set_name: None,
                lethal_strike: None,
                collection_icon: None,
                rate_of_fire: 1.0,
                num_projectiles: 1,
                stat_bonuses: StatBonuses::default(),
                weapon_procs: Vec::new(),
            },
        );

        let xml = r#"<Objects>
  <Object type="0x00c8" id="Blueprint_1" collectionIcon="18">
    <DisplayId>Divinity Blueprint</DisplayId>
    <Class>Equipment</Class>
    <Activate id="Divinity">UnlockForgeBlueprint</Activate>
  </Object>
  <Object type="0x0064" id="Divinity">
    <DisplayId>Divinity</DisplayId>
    <Class>Equipment</Class>
    <Activate>Shoot</Activate>
  </Object>
</Objects>"#;

        let dir = std::env::temp_dir().join(format!("rh_bp_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("equip.xml");
        std::fs::write(&path, xml).unwrap();

        list.merge_equipment_xml(&path).unwrap();

        // name_to_id is normally built during load_from_file; populate it so the
        // internal-id -> object-id resolution can run.
        list.name_to_id.insert("Divinity".to_string(), 100);

        // 0x00c8 == 200 (blueprint) -> target internal id "Divinity" -> id 100.
        assert_eq!(list.blueprint_unlocked_id(200), Some(100));
        // A non-blueprint item's Shoot activate must not create a mapping.
        assert_eq!(list.blueprint_unlocked_id(100), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn later_equipment_catalogs_extend_blueprints_and_abilities() {
        // Supplemental catalogs are merged after equip.xml. Their local maps
        // must extend the catalog rather than replace it, or every blueprint
        // and ability parsed from equip.xml disappears.
        let mut list = ObjectList::new();
        let dir =
            std::env::temp_dir().join(format!("rh_catalog_extend_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let base = dir.join("equip.xml");
        std::fs::write(
            &base,
            r#"<Objects>
  <Object type="0x00c8" id="Base Blueprint">
    <Class>Equipment</Class>
    <Activate id="Divinity">UnlockForgeBlueprint</Activate>
  </Object>
  <Object type="0x00c9" id="Base Ability">
    <Class>Equipment</Class>
    <Activate radius="4" baseDamage="500">DetonateHex</Activate>
  </Object>
</Objects>"#,
        )
        .unwrap();

        let extra = dir.join("equip_lo.xml");
        std::fs::write(
            &extra,
            r#"<Objects>
  <Object type="0x00ca" id="Extra Blueprint">
    <Class>Equipment</Class>
    <Activate id="Divinity">UnlockForgeBlueprint</Activate>
  </Object>
</Objects>"#,
        )
        .unwrap();

        list.merge_equipment_xml(&base).unwrap();
        list.merge_equipment_xml(&extra).unwrap();
        list.name_to_id.insert("Divinity".to_string(), 100);

        assert_eq!(list.blueprint_unlocked_id(0x00c8), Some(100));
        assert_eq!(list.blueprint_unlocked_id(0x00ca), Some(100));
        let ability = list.ability_effects(0x00c9).expect("base ability survives");
        assert!(ability.detonate_hex.is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_records_subattack_projectile_index() {
        // The client's PlayerShoot.projectileId is the *subattack* index. A
        // longbow has 3 firing patterns (center/left/right) that all fire its
        // single projectile, so indices 1 and 2 must resolve to projectile 0
        // instead of reporting "no data" (which kills self-compute for the map).
        let mut list = ObjectList::new();
        let xml = r#"<Objects>
  <Object type="0x7010" id="Longbow of the Endless Sky">
    <Class>Equipment</Class>
    <Item />
    <Subattack projectileId="0"><NumProjectiles>1</NumProjectiles></Subattack>
    <Subattack projectileId="0"><NumProjectiles>1</NumProjectiles></Subattack>
    <Subattack projectileId="0"><NumProjectiles>1</NumProjectiles></Subattack>
    <Projectile id="0">
      <MinDamage>100</MinDamage>
      <MaxDamage>125</MaxDamage>
    </Projectile>
  </Object>
</Objects>"#;

        let dir = std::env::temp_dir().join(format!("rh_subattack_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("equip.xml");
        std::fs::write(&path, xml).unwrap();
        list.merge_equipment_xml(&path).unwrap();

        // 0x7010 == 28688 (Longbow of the Endless Sky).
        assert_eq!(list.subattack_projectile_index(28688, 0), Some(0));
        assert_eq!(list.subattack_projectile_index(28688, 1), Some(0));
        assert_eq!(list.subattack_projectile_index(28688, 2), Some(0));
        assert_eq!(list.subattack_projectile_index(28688, 3), None);
        assert_eq!(list.subattack_projectile_index(1234, 0), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_parses_cosmetic_unlock_targets() {
        // Cosmetic unlockers name the cosmetic they grant: a skin item and a
        // pet stone both via `<Activate skinType="N">`. Neither equipSkins.xml
        // nor pets.xml is read by the equipment merge.
        let mut list = ObjectList::new();
        let xml = r#"<Objects>
  <Object type="0x2418" id="Minotaur Skin">
    <DisplayId>Minotaur Skin</DisplayId>
    <Class>Equipment</Class>
    <Activate skinType="9226">UnlockSkin</Activate>
  </Object>
  <Object type="0x4ac5" id="Mini Sphinx Pet Stone">
    <DisplayId>Mini Sphinx Pet Skin</DisplayId>
    <Class>Equipment</Class>
    <Activate skinType="19140">UnlockPetSkin</Activate>
  </Object>
  <Object type="0x240a" id="Minotaur">
    <Class>Skin</Class>
    <Activate>Shoot</Activate>
  </Object>
</Objects>"#;

        let dir = std::env::temp_dir().join(format!("rh_cosmetic_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("equipSkins.xml");
        std::fs::write(&path, xml).unwrap();

        assert_eq!(list.merge_cosmetic_unlocks(&path).unwrap(), 2);

        // 0x2418 == 9240 (skin item) -> skin object 9226.
        assert_eq!(list.skin_unlocked_id(9240), Some(9226));
        // 0x4ac5 == 19141 (pet stone) -> pet skin 19140.
        assert_eq!(list.pet_skin_unlocked_id(19141), Some(19140));
        // The unlocked skin object itself is not an unlocker, and an unrelated
        // item has no mapping.
        assert_eq!(list.skin_unlocked_id(9226), None);
        assert_eq!(list.pet_skin_unlocked_id(9226), None);
        assert_eq!(list.skin_unlocked_id(1234), None);

        // Re-merging the same file is idempotent.
        assert_eq!(list.merge_cosmetic_unlocks(&path).unwrap(), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_merge_parses_increment_stat_relative() {
        // Wretched-Rags-shaped entry mixing flat IncrementStat with relative
        // IncrementStatRelative effects.
        let mut list = ObjectList::new();
        list.insert_asset(
            7408,
            ObjectAsset {
                id: 7408,
                id_name: "Wretched Rags Shiny".to_string(),
                display_name: "Wretched Rags Shiny".to_string(),
                class: "Equipment".to_string(),
                group: "Armor".to_string(),
                labels: String::new(),
                textures: Vec::new(),
                projectiles: Vec::new(),
                mask: None,
                tex1: 0,
                tex2: 0,
                slot_type: 0,
                defense: 0,
                hitbox_scale: 1.0,
                tier: None,
                feed_power: 0,
                fame_bonus: 0,
                bag_type: 0,
                set_name: None,
                lethal_strike: None,
                collection_icon: None,
                rate_of_fire: 1.0,
                num_projectiles: 1,
                stat_bonuses: StatBonuses::default(),
                weapon_procs: Vec::new(),
            },
        );

        let xml = r#"<Objects>
  <Object type="0x1CF0" id="Wretched Rags Shiny">
    <Class>Equipment</Class>
    <ActivateOnEquip amount="-50" stat="MAXHP" statRelativeTo="MAXHP">IncrementStatRelative</ActivateOnEquip>
    <ActivateOnEquip amount="100" stat="MAXHP" statRelativeTo="MAXMP">IncrementStatRelative</ActivateOnEquip>
    <ActivateOnEquip amount="5" stat="DEX">IncrementStat</ActivateOnEquip>
    <ActivateOnEquip amount="10" stat="DEF">IncrementStat</ActivateOnEquip>
  </Object>
</Objects>"#;
        let dir = std::env::temp_dir().join(format!("rh_rel_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("equip.xml");
        std::fs::write(&path, xml).unwrap();

        list.merge_equipment_xml(&path).unwrap();

        // Flat stat bonuses parse as before.
        let flat = list.item_stat_bonuses(7408).unwrap();
        assert!((flat.get(StatKind::Dexterity) - 5.0).abs() < 1e-4);
        assert!((flat.get(StatKind::Defense) - 10.0).abs() < 1e-4);

        // Two relative effects, both targeting MaxHp.
        let rel = list.item_stat_relatives(7408);
        assert_eq!(rel.len(), 2);
        assert_eq!(rel[0], (StatKind::MaxHp, -50.0, StatKind::MaxHp));
        assert_eq!(rel[1], (StatKind::MaxHp, 100.0, StatKind::MaxMp));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_merge_parses_detonate_hex_ability() {
        // Command-Cornea-shaped entry: DetonateHex scales per-stack with MAXMP.
        let mut list = ObjectList::new();
        let xml = r#"<Objects>
  <Object type="0x5cbe" id="Command Cornea">
    <Class>Equipment</Class>
    <OnEnemyHitActivate effect="Hex" duration="3">ApplyCondition</OnEnemyHitActivate>
    <Activate radius="5" baseDamage="0" stackDamage="5" stackMultiplier="0" scalingStat="MAXMP" statModScalingMin="300" statModBaseDamage="0" statModStackDamage="0.05" statModRadius="0.005">DetonateHex</Activate>
  </Object>
</Objects>"#;
        let dir = std::env::temp_dir().join(format!("rh_det_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("equip.xml");
        std::fs::write(&path, xml).unwrap();
        list.merge_equipment_xml(&path).unwrap();

        let eff = list.ability_effects(0x5cbe).expect("cornea effects parsed");
        assert!(eff.applies_hex, "on-enemy-hit Hex should be detected");
        assert!(eff.deals_damage());
        let det = eff.detonate_hex.expect("detonate hex parsed");
        assert_eq!(det.scaling_stat, Some(ScalingStat::MaxMp));

        // Realmeye: "5 (+0.05 per MP over 300) damage per stack".
        // At 300 MP (no bonus), 100 stacks -> 100 * 5 = 500.
        assert_eq!(det.damage_for(300, 100), 500);
        // At 1000 MP, per-stack = 5 + 0.05*700 = 40; 100 stacks -> 4000.
        assert_eq!(det.damage_for(1000, 100), 4000);
        // Radius: 5 (+0.005 per MP over 300). At 1000 MP -> 5 + 3.5 = 8.5.
        assert!((det.radius_for(1000) - 8.5).abs() < 1e-4);
        // Below the scaling floor, no negative bonus.
        assert_eq!(det.damage_for(100, 10), 50);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cloak_of_the_deep_parses_bubbles_and_on_shoot_lethal_strike() {
        // Cloak of the Deep hides its projectile behind a ShurikenAbility that
        // also applies Stasis Immune. Treating every `effect` attribute as
        // mechanic-only dropped the bubbles entirely, and the item's LS comes
        // from OnPlayerShootActivate (not the post-sneak OnConditionEnd form),
        // so neither its damage nor its bonus was modelled.
        let mut list = ObjectList::new();
        let xml = r#"<Objects>
  <Object type="0x5193" id="Cloak of the Deep">
    <Class>Equipment</Class>
    <SlotType>13</SlotType>
    <Projectile>
      <ObjectId>Bubble</ObjectId>
      <MinDamage>55</MinDamage>
      <MaxDamage>75</MaxDamage>
      <ArmorPiercing />
      <MultiHit />
    </Projectile>
    <NumProjectiles>4</NumProjectiles>
    <Activate effect="Stasis Immune">ShurikenAbility</Activate>
    <OnPlayerShootActivate proc="1" requiredConditions="Stasis Immune" duration="1.4" ignoreFlat="60" ignorePerc="0.10" scalingStat="WIS" statModScalingMin="34" statModFlat="0.5" statModPerc="0.005">LethalStrike</OnPlayerShootActivate>
    <OnPlayerShootActivate proc="1" numShots="2" type="0x5193">BulletCreate</OnPlayerShootActivate>
    <OnPlayerShootActivate proc="1" numShots="2" type="0x5193">BulletCreate</OnPlayerShootActivate>
    <OnPlayerShootActivate proc="1" numShots="2" type="0x51ad">BulletCreate</OnPlayerShootActivate>
    <OnPlayerShootActivate proc="1" numShots="3" type="0x51ae">BulletCreate</OnPlayerShootActivate>
  </Object>
</Objects>"#;
        let dir = std::env::temp_dir().join(format!("rh_deep_cloak_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("equip.xml");
        std::fs::write(&path, xml).unwrap();
        // Real loads pre-populate the object list from ObjectID.list; merge only
        // attaches equipment data to an existing object.
        list.objects
            .insert(0x5193, weapon_shell(0x5193, "Cloak of the Deep"));
        list.merge_equipment_xml(&path).unwrap();

        let eff = list.ability_effects(0x5193).expect("bubble ability parsed");
        let sh = eff
            .effects
            .iter()
            .find_map(|e| match e {
                AbilityEffect::Shuriken(sh) => Some(sh),
                _ => None,
            })
            .expect("Shuriken despite the effect attribute");
        assert_eq!(sh.min_damage, 55.0);
        assert_eq!(sh.max_damage, 75.0);
        assert_eq!(sh.num_projectiles, 4);
        assert!(sh.armor_piercing);

        let ls = list
            .get(0x5193)
            .and_then(|o| o.lethal_strike)
            .expect("on-shoot Lethal Strike parsed");
        assert!(ls.on_shoot);
        assert_eq!(ls.required_condition_bit, 0x0040_0000);
        assert_eq!(ls.duration, 1.4);
        assert_eq!(ls.ignore_flat, 60.0);
        assert_eq!(ls.ignore_perc, 0.10);
        assert_eq!(ls.stat_mod_flat, 1.0);
        assert_eq!(ls.stat_mod_perc, 0.01);
        assert_eq!(ls.stat_mod_scaling_min, 34.0);
        assert_eq!(ls.extra_shots, 9, "2 + 2 + 2 + 3 BulletCreate shots");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn depthchaser_trap_declares_its_server_applied_window() {
        // Trap damage arrives as owner-credited DamagePackets (bulletId 0),
        // after the throw delay, at trigger time and again when the delayed bomb
        // lands. Without a declared window those packets stay in packet_damage
        // and the ability row reads zero.
        let mut list = ObjectList::new();
        let xml = r#"<Objects>
  <Object type="0x205e" id="Depthchaser Trap">
    <Class>Equipment</Class>
    <SlotType>20</SlotType>
    <Activate radius="5.0" totalDamage="525" scalingStat="WIS" statModScalingMin="34"
              statModTrapDamage="5" throwTime="0.6" duration="8" bombDelay="0.8"
              bombDamage="815" bombCount="1" bombTriggerCount="1" bombTriggerPeriod="2.0"
              statModBombDamage="5">Trap</Activate>
  </Object>
</Objects>"#;
        let dir = std::env::temp_dir().join(format!("rh_trap_window_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("equip.xml");
        std::fs::write(&path, xml).unwrap();
        list.objects
            .insert(0x205e, weapon_shell(0x205e, "Depthchaser Trap"));
        list.merge_equipment_xml(&path).unwrap();

        let eff = list.ability_effects(0x205e).expect("trap parsed");
        let trap = eff
            .effects
            .iter()
            .find_map(|e| match e {
                AbilityEffect::Trap(t) => Some(*t),
                _ => None,
            })
            .expect("Trap effect");
        assert_eq!(trap.throw_time_s, 0.6);
        assert_eq!(trap.duration_s, 8.0);
        assert_eq!(trap.bomb_delay_s, 0.8);
        assert_eq!(trap.bomb_trigger_count, 1);
        // throw 0.6 + lifetime 8.0 + bomb delay 0.8 = 9.4s, plus the 0.6s grace
        // shared by every server-applied ability.
        assert_eq!(eff.server_applied_damage_window_ms(), Some(10_000));
        assert_eq!(trap.trap_damage_for(100), 855);
        assert_eq!(trap.bomb_damage_for(100), 1145);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mechanic_only_shuriken_ability_is_still_ignored() {
        // A hold-state item with no projectile damage and a single projectile
        // must stay out of the ability list.
        let mut list = ObjectList::new();
        let xml = r#"<Objects>
  <Object type="0x9999" id="Mechanic Only">
    <Class>Equipment</Class>
    <SlotType>13</SlotType>
    <Projectile>
      <ObjectId>Bubble</ObjectId>
      <MinDamage>0</MinDamage>
      <MaxDamage>0</MaxDamage>
    </Projectile>
    <NumProjectiles>1</NumProjectiles>
    <Activate effect="Stasis Immune">ShurikenAbility</Activate>
  </Object>
</Objects>"#;
        let dir = std::env::temp_dir().join(format!("rh_mechanic_only_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("equip.xml");
        std::fs::write(&path, xml).unwrap();
        list.merge_equipment_xml(&path).unwrap();
        assert!(list.ability_effects(0x9999).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn weapon_shell(id: i32, id_name: &str) -> ObjectAsset {
        ObjectAsset {
            id,
            id_name: id_name.to_string(),
            display_name: id_name.to_string(),
            class: "Equipment".to_string(),
            group: "Weapon".to_string(),
            labels: String::new(),
            textures: Vec::new(),
            projectiles: Vec::new(),
            mask: None,
            tex1: 0,
            tex2: 0,
            slot_type: 0,
            defense: 0,
            hitbox_scale: 1.0,
            tier: None,
            feed_power: 0,
            fame_bonus: 0,
            bag_type: 0,
            set_name: None,
            lethal_strike: None,
            collection_icon: None,
            rate_of_fire: 1.0,
            num_projectiles: 1,
            stat_bonuses: StatBonuses::default(),
            weapon_procs: Vec::new(),
        }
    }

    #[test]
    fn test_merge_parses_weapon_poison_proc() {
        // Doku-No-Ken-shaped weapon: on-shoot poison burst every 3s.
        let mut list = ObjectList::new();
        list.insert_asset(0xcdc, weapon_shell(0xcdc, "Doku No Ken"));

        let xml = r#"<Objects>
  <Object type="0xcdc" id="Doku No Ken">
    <Class>Equipment</Class>
    <OnPlayerShootActivate proc="1" cooldown="3" radius="6" impactDamage="0" totalDamage="1000" duration="6" throwTime="0">PoisonGrenade</OnPlayerShootActivate>
  </Object>
</Objects>"#;
        let dir = std::env::temp_dir().join(format!("rh_wproc_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("equip.xml");
        std::fs::write(&path, xml).unwrap();
        list.merge_equipment_xml(&path).unwrap();

        let procs = list.weapon_procs(0xcdc);
        assert_eq!(procs.len(), 1);
        let p = &procs[0];
        assert_eq!(p.trigger, ProcTrigger::OnShoot);
        assert!((p.proc_rate - 1.0).abs() < 1e-4);
        assert!((p.cooldown - 3.0).abs() < 1e-4);
        assert!(p.required_conditions.is_none());
        match &p.effect {
            ProcEffect::Poison(g) => {
                assert!((g.total_damage - 1000.0).abs() < 1e-4);
                assert_eq!(g.total_for(0), 1000);
            }
            other => panic!("expected poison, got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_merge_parses_weapon_bleeding_proc() {
        // Chain-Dagger-shaped weapon: projectile applies Bleeding 50/s for 4.5s.
        let mut list = ObjectList::new();
        list.insert_asset(0xc21f, weapon_shell(0xc21f, "Chain Dagger"));

        let xml = r#"<Objects>
  <Object type="0xc21f" id="Chain Dagger">
    <Class>Equipment</Class>
    <Projectile>
      <ObjectId>Chain Dagger Projectile</ObjectId>
      <MinDamage>110</MinDamage>
      <MaxDamage>130</MaxDamage>
      <ConditionEffect duration="4.5" amount="50">Bleeding</ConditionEffect>
    </Projectile>
  </Object>
</Objects>"#;
        let dir = std::env::temp_dir().join(format!("rh_bleed_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("equip.xml");
        std::fs::write(&path, xml).unwrap();
        list.merge_equipment_xml(&path).unwrap();

        let procs = list.weapon_procs(0xc21f);
        assert_eq!(procs.len(), 1);
        let p = &procs[0];
        assert_eq!(p.trigger, ProcTrigger::OnHit);
        assert!(p.required_conditions.is_none());
        match &p.effect {
            ProcEffect::Bleeding(b) => {
                assert!((b.dmg_per_sec - 50.0).abs() < 1e-4);
                assert!((b.duration_s - 4.5).abs() < 1e-4);
            }
            other => panic!("expected bleeding, got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_bleeding_defaults_amount_and_dedups() {
        // No damage attr -> default 20/s. The parser keeps a single strongest-
        // rate Bleeding per weapon; in-game per-hit stacking is modeled later at
        // DPS-derivation time, not by emitting duplicate procs here.
        let mut list = ObjectList::new();
        list.insert_asset(0x5, weapon_shell(0x5, "Bleeder"));

        let xml = r#"<Objects>
  <Object type="0x5" id="Bleeder">
    <Class>Equipment</Class>
    <Projectile>
      <MinDamage>10</MinDamage>
      <MaxDamage>20</MaxDamage>
      <ConditionEffect duration="3">Bleeding</ConditionEffect>
    </Projectile>
    <Projectile>
      <MinDamage>10</MinDamage>
      <MaxDamage>20</MaxDamage>
      <ConditionEffect duration="3" amount="15">Bleeding</ConditionEffect>
    </Projectile>
  </Object>
</Objects>"#;
        let dir = std::env::temp_dir().join(format!("rh_bleed_def_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("equip.xml");
        std::fs::write(&path, xml).unwrap();
        list.merge_equipment_xml(&path).unwrap();

        let procs = list.weapon_procs(0x5);
        assert_eq!(procs.len(), 1, "parser keeps one strongest-rate Bleeding");
        match &procs[0].effect {
            ProcEffect::Bleeding(b) => assert!((b.dmg_per_sec - 20.0).abs() < 1e-4),
            other => panic!("expected bleeding, got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_bleeding_reads_bleeddamage_attr() {
        // Some items specify the drain via `bleedDamage` instead of `amount`;
        // the parser must read it (not fall back to the 20/s default).
        let mut list = ObjectList::new();
        list.insert_asset(0x6, weapon_shell(0x6, "Bleeder2"));

        let xml = r#"<Objects>
  <Object type="0x6" id="Bleeder2">
    <Class>Equipment</Class>
    <Projectile>
      <MinDamage>10</MinDamage>
      <MaxDamage>20</MaxDamage>
      <ArmorPiercing />
      <ConditionEffect bleedDamage="75" duration="4">Bleeding</ConditionEffect>
    </Projectile>
  </Object>
</Objects>"#;
        let dir = std::env::temp_dir().join(format!("rh_bleed_bd_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("equip.xml");
        std::fs::write(&path, xml).unwrap();
        list.merge_equipment_xml(&path).unwrap();

        let procs = list.weapon_procs(0x6);
        assert_eq!(procs.len(), 1);
        match &procs[0].effect {
            ProcEffect::Bleeding(b) => {
                assert!(
                    (b.dmg_per_sec - 75.0).abs() < 1e-4,
                    "bleedDamage=75 -> 75/s"
                );
                assert!((b.duration_s - 4.0).abs() < 1e-4);
            }
            other => panic!("expected bleeding, got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_bleeding_dedup_prefers_highest_damage_seconds() {
        // Two bleeding projectile types: 50/s x 2s (=100 dmg-seconds) vs
        // 40/s x 4s (=160). The longer-lived, lower-rate source contributes more
        // sustained damage, so the parser must keep it despite its lower rate.
        let mut list = ObjectList::new();
        list.insert_asset(0x7, weapon_shell(0x7, "Bleeder3"));

        let xml = r#"<Objects>
  <Object type="0x7" id="Bleeder3">
    <Class>Equipment</Class>
    <Projectile>
      <MinDamage>10</MinDamage>
      <MaxDamage>20</MaxDamage>
      <ConditionEffect duration="2" amount="50">Bleeding</ConditionEffect>
    </Projectile>
    <Projectile>
      <MinDamage>10</MinDamage>
      <MaxDamage>20</MaxDamage>
      <ConditionEffect duration="4" amount="40">Bleeding</ConditionEffect>
    </Projectile>
  </Object>
</Objects>"#;
        let dir = std::env::temp_dir().join(format!("rh_bleed_ds_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("equip.xml");
        std::fs::write(&path, xml).unwrap();
        list.merge_equipment_xml(&path).unwrap();

        let procs = list.weapon_procs(0x7);
        assert_eq!(procs.len(), 1);
        match &procs[0].effect {
            ProcEffect::Bleeding(b) => {
                assert!(
                    (b.dmg_per_sec - 40.0).abs() < 1e-4,
                    "keep 40/s x 4s (more dmg-seconds)"
                );
                assert!((b.duration_s - 4.0).abs() < 1e-4);
            }
            other => panic!("expected bleeding, got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn delivered_total_drops_the_poison_expiry_tick() {
        // Toxic-Toad-shaped poison: impact 350, total 750, ATT-scaled, 1.0s.
        // At ATT 74 the nominal total is 990 (impact 379 + DoT 611), but the
        // DoT ticks every 200ms and drops the expiry tick -> 4 of 5 ticks land,
        // delivering impact 379 + 611*4/5 = 868 (matches live capture).
        let g = PoisonGrenadeEffect {
            radius: 2.0,
            impact_damage: 350.0,
            total_damage: 750.0,
            duration_s: 1.0,
            scaling_stat: Some(ScalingStat::Attack),
            stat_mod_scaling_min: 50.0,
            stat_mod_damage: 100.0,
            stat_mod_impact_damage: 12.0,
            stat_mod_radius: 0.025,
        };
        assert_eq!(g.total_for(74), 990);
        assert_eq!(g.impact_for(74), 379);
        assert_eq!(g.delivered_total_for(74), 868);

        // A 6.0s poison (Doku-shaped, all DoT) fires 29 of 30 ticks.
        let doku = PoisonGrenadeEffect {
            radius: 6.0,
            impact_damage: 0.0,
            total_damage: 1000.0,
            duration_s: 6.0,
            scaling_stat: None,
            stat_mod_scaling_min: 0.0,
            stat_mod_damage: 0.0,
            stat_mod_impact_damage: 0.0,
            stat_mod_radius: 0.0,
        };
        // 1000 * (0.2 * 29 / 6) = 966.67 -> 967.
        assert_eq!(doku.delivered_total_for(0), 967);

        // Zero-duration guard: deliver the full nominal total.
        let instant = PoisonGrenadeEffect {
            duration_s: 0.0,
            ..doku
        };
        assert_eq!(instant.delivered_total_for(0), 1000);
    }

    #[test]
    fn test_weapon_procs_isolated_between_objects() {
        // A proc on the first object must not leak into the second.
        let mut list = ObjectList::new();
        list.insert_asset(0x1, weapon_shell(0x1, "Poison Sword"));
        list.insert_asset(0x2, weapon_shell(0x2, "Plain Sword"));

        let xml = r#"<Objects>
  <Object type="0x1" id="Poison Sword">
    <Class>Equipment</Class>
    <OnPlayerShootActivate proc="1" cooldown="2" totalDamage="500" impactDamage="0" duration="4">PoisonGrenade</OnPlayerShootActivate>
  </Object>
  <Object type="0x2" id="Plain Sword">
    <Class>Equipment</Class>
  </Object>
</Objects>"#;
        let dir = std::env::temp_dir().join(format!("rh_wproc_iso_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("equip.xml");
        std::fs::write(&path, xml).unwrap();
        list.merge_equipment_xml(&path).unwrap();

        assert_eq!(list.weapon_procs(0x1).len(), 1);
        assert!(list.weapon_procs(0x2).is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_weapon_proc_conditional_is_flagged() {
        // A `mustWear`-gated proc is parsed but marked conditional so DPS math
        // can exclude it.
        let mut list = ObjectList::new();
        list.insert_asset(0x3, weapon_shell(0x3, "Set Dagger"));

        let xml = r#"<Objects>
  <Object type="0x3" id="Set Dagger">
    <Class>Equipment</Class>
    <OnPlayerShootActivate proc="0.05" mustWear="0x2257" cooldown="0.4" totalDamage="750" impactDamage="350" duration="1">PoisonGrenade</OnPlayerShootActivate>
  </Object>
</Objects>"#;
        let dir = std::env::temp_dir().join(format!("rh_wproc_cond_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("equip.xml");
        std::fs::write(&path, xml).unwrap();
        list.merge_equipment_xml(&path).unwrap();

        let procs = list.weapon_procs(0x3);
        assert_eq!(procs.len(), 1);
        assert_eq!(procs[0].required_conditions.as_deref(), Some("0x2257"));
        assert!((procs[0].proc_rate - 0.05).abs() < 1e-4);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_merge_parses_sigil_meter_and_switch_ability() {
        let mut list = ObjectList::new();
        let mut sigil = weapon_shell(0x7b73, "Sharktooth Sigil");
        sigil.projectiles = vec![Projectile {
            min_damage: 380,
            max_damage: 450,
            armor_piercing: true,
            slot_type: 7,
            display_id: None,
            ignore_on_tooltip: false,
        }];
        let mut projectile = weapon_shell(0x7b79, "Shark Projectile");
        projectile.projectiles = vec![Projectile {
            min_damage: 285,
            max_damage: 365,
            armor_piercing: false,
            slot_type: 7,
            display_id: None,
            ignore_on_tooltip: false,
        }];
        list.insert_asset(0x7b73, sigil);
        list.insert_asset(0x7b79, projectile);

        let xml = r#"<Objects>
  <Object type="0x7b73" id="Sharktooth Sigil">
    <Class>Equipment</Class>
    <Projectile>
      <MinDamage>380</MinDamage>
      <MaxDamage>450</MaxDamage>
      <ArmorPiercing />
    </Projectile>
    <Meter id="0" maxValue="425" startValue="0" />
    <Ability name="Normal Ability">
      <Activate ignoreOnTooltip="true" numShots="3" type="0x7b73"
        statModDamage="3.5" scalingStat="SPD" statModScalingMin="50">BulletCreate</Activate>
      <OnPlayerAbilityActivate idMeter="0" wornFlat="true" amountWorn="75" amount="0">FillMeter</OnPlayerAbilityActivate>
      <OnEnemyHitActivate idMeter="0" wornFlat="true" amountWorn="1" amount="0">FillMeter</OnEnemyHitActivate>
    </Ability>
    <Ability name="Shark Form">
      <OnSwitchAbilityActivate idMeter="0" minimumMeter="425" meterCost="0" amount="25"
        duration="7.0" stat="DEX">StatBoostSelf</OnSwitchAbilityActivate>
      <OnSwitchAbilityActivate minimumMeter="425" meterCost="0" ignoreFlat="25"
        scalingStat="SPD" statModScalingMin="50" statModFlat="0.33" duration="7">LethalStrike</OnSwitchAbilityActivate>
      <OnSwitchAbilityActivate idMeter="0" minimumMeter="425" meterCost="425"
        duration="7.0" skin="0x7b17">SelfTransform</OnSwitchAbilityActivate>
      <OnSwitchAbilityActivate radius="1" lifeBoost="0.75" speedBoost="1"
        duration="7.0">BoostRange</OnSwitchAbilityActivate>
      <Activate ignoreOnTooltip="true" numShots="3" type="0x7b79"
        statModDamage="2" scalingStat="SPD" statModScalingMin="50">BulletCreate</Activate>
    </Ability>
  </Object>
  <Object type="0x7b79" id="Shark Projectile">
    <Class>Equipment</Class>
    <Projectile>
      <MinDamage>285</MinDamage>
      <MaxDamage>365</MaxDamage>
    </Projectile>
  </Object>
</Objects>"#;
        let dir = std::env::temp_dir().join(format!("rh_sigil_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("equip.xml");
        std::fs::write(&path, xml).unwrap();
        list.merge_equipment_xml(&path).unwrap();

        let eff = list.ability_effects(0x7b73).expect("sigil effects");
        let meter = eff.meter().expect("meter");
        assert_eq!((meter.id, meter.max_value, meter.start_value), (0, 425, 0));
        assert_eq!(eff.fills.len(), 2);
        assert_eq!(eff.fills[0].trigger, MeterFillTrigger::AbilityUse);
        assert!((eff.fills[0].amount_worn() - 75.0).abs() < 1e-4);
        assert_eq!(eff.fills[1].trigger, MeterFillTrigger::EnemyHit);

        let switch = eff.switch.as_ref().expect("switch ability");
        assert_eq!(switch.minimum_meter, 425);
        assert_eq!(switch.meter_cost, 425);
        assert!((switch.duration - 7.0).abs() < 1e-4);
        assert_eq!(switch.transform_skin, Some(0x7b17));
        assert_eq!(switch.stat_boosts.len(), 1);
        assert_eq!(switch.stat_boosts[0].stat, "DEX");
        assert_eq!(switch.stat_boosts[0].amount, 25);
        let ls = switch.lethal_strike.expect("LethalStrike");
        assert!((ls.ignore_flat - 25.0).abs() < 1e-4);
        assert!((ls.duration - 7.0).abs() < 1e-4);
        assert_eq!(ls.extra_shots, 0, "shark form declares no side procs");
        assert!(switch.boost_range.is_some());

        // The tooltip-only normal burst and the form's own burst are split by
        // mode, and both remain in `effects` for the readout.
        assert_eq!(eff.normal_bursts.len(), 1);
        assert_eq!(eff.switch.as_ref().unwrap().bursts.len(), 1);
        assert_eq!(eff.normal_bursts[0].min_damage as i32, 380);
        assert_eq!(eff.normal_bursts[0].num_shots, 3);
        assert_eq!(
            eff.switch.as_ref().unwrap().bursts[0].min_damage as i32,
            285
        );
        assert!(eff
            .effects
            .iter()
            .any(|e| matches!(e, AbilityEffect::ProjectileBurst { .. })));

        // The switch's LethalStrike is also exposed on the object, which is what
        // the tracker snapshots at shoot time.
        assert!(list.get(0x7b73).and_then(|o| o.lethal_strike).is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hidden_bullet_create_children_are_recorded_for_attribution() {
        let mut list = ObjectList::new();
        let projectile = |min_damage, max_damage| Projectile {
            min_damage,
            max_damage,
            armor_piercing: false,
            slot_type: 7,
            display_id: None,
            ignore_on_tooltip: false,
        };
        let mut star = weapon_shell(0x900, "Midnight Test Star");
        star.projectiles = vec![projectile(400, 500)];
        let mut main_proj = weapon_shell(0x901, "Midnight Test Star Main");
        main_proj.projectiles = vec![projectile(400, 500)];
        let mut afterimage = weapon_shell(0x902, "Midnight Test Star Afterimage");
        afterimage.projectiles = vec![projectile(400, 500)];
        list.insert_asset(0x900, star);
        list.insert_asset(0x901, main_proj);
        list.insert_asset(0x902, afterimage);

        let xml = r#"<Objects>
  <Object type="0x900" id="Midnight Test Star">
    <Class>Equipment</Class>
    <Projectile>
      <MinDamage>400</MinDamage>
      <MaxDamage>500</MaxDamage>
    </Projectile>
    <Ability name="Normal Ability">
      <Activate numShots="1" type="0x901" scalingStat="SPD" statModScalingMin="65" statModDamage="12">BulletCreate</Activate>
      <Activate ignoreOnTooltip="true" numShots="1" type="0x902" scalingStat="SPD" statModScalingMin="65" statModDamage="12">BulletCreate</Activate>
    </Ability>
  </Object>
  <Object type="0x901" id="Midnight Test Star Main">
    <Class>Equipment</Class>
    <Projectile>
      <MinDamage>400</MinDamage>
      <MaxDamage>500</MaxDamage>
    </Projectile>
  </Object>
  <Object type="0x902" id="Midnight Test Star Afterimage">
    <Class>Equipment</Class>
    <Projectile>
      <MinDamage>400</MinDamage>
      <MaxDamage>500</MaxDamage>
    </Projectile>
  </Object>
</Objects>"#;
        let dir = std::env::temp_dir().join(format!("rh_star_children_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("equip.xml");
        std::fs::write(&path, xml).unwrap();
        list.merge_equipment_xml(&path).unwrap();

        let eff = list.ability_effects(0x900).expect("ability effects");
        assert_eq!(eff.bullet_create_children, vec![0x901, 0x902]);
        assert_eq!(
            eff.normal_bursts.len(),
            1,
            "the hidden afterimage stays out of the readout"
        );
        assert_eq!(eff.normal_bursts[0].min_damage as i32, 400);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn xml_index_sidecar_round_trip_and_invalidation() {
        let dir = std::env::temp_dir().join(format!("rh_xml_idx_{}", std::process::id()));
        let xml_dir = dir.join("xml");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&xml_dir).unwrap();

        std::fs::write(
            xml_dir.join("boss.xml"),
            r#"<Objects><Object type="0x1111" id="TestBoss"><AlwaysPositiveHealth/></Object></Objects>"#,
        )
        .unwrap();
        std::fs::write(
            xml_dir.join("equip.xml"),
            r#"<Objects>
                <Object type="0x2222" id="TestMace">
                    <DisplayId>Test Mace</DisplayId>
                    <SlotType>28</SlotType>
                    <EffectInfo description="Summon a Friendly Spirit that deals damage."/>
                    <Activate objectId="MissingCreature">SpawnCreep</Activate>
                    <Activate objectId="RealCreature">SpawnCreep</Activate>
                </Object>
            </Objects>"#,
        )
        .unwrap();
        std::fs::write(
            xml_dir.join("allies.xml"),
            r#"<Objects><Object type="0x3333" id="RealCreature"><Class>Summon</Class></Object></Objects>"#,
        )
        .unwrap();

        // Run 1: builds and writes sidecar; also verifies summoned_name survives
        // an unresolvable first summon entry.
        let mut list1 = ObjectList::new();
        let (aphi1, sum1) = list1.load_or_build_xml_index(&dir);
        assert_eq!(aphi1, 1);
        assert_eq!(sum1, 1);
        assert!(list1.always_positive_health(0x1111));
        assert_eq!(list1.summon_name(0x3333), Some("Friendly Spirit"));
        assert!(dir.join("xml_index_v1.json").exists());

        // Run 2: loads from sidecar with identical results.
        let mut list2 = ObjectList::new();
        let (aphi2, sum2) = list2.load_or_build_xml_index(&dir);
        assert_eq!((aphi2, sum2), (1, 1));
        assert!(list2.always_positive_health(0x1111));
        assert_eq!(list2.summon_name(0x3333), Some("Friendly Spirit"));
        assert_eq!(list2.summoned_by_item(0x2222).len(), 1);

        // Corrupt sidecar falls back cleanly to rebuilding.
        std::fs::write(dir.join("xml_index_v1.json"), b"{corrupt").unwrap();
        let mut list3 = ObjectList::new();
        let (aphi3, sum3) = list3.load_or_build_xml_index(&dir);
        assert_eq!((aphi3, sum3), (1, 1));

        // Adding a new XML invalidates the fingerprint and picks up the new boss.
        std::fs::write(
            xml_dir.join("boss2.xml"),
            r#"<Objects><Object type="0x1112" id="TestBoss2"><AlwaysPositiveHealth/></Object></Objects>"#,
        )
        .unwrap();
        let mut list4 = ObjectList::new();
        let (aphi4, _) = list4.load_or_build_xml_index(&dir);
        assert_eq!(aphi4, 2);
        assert!(list4.always_positive_health(0x1112));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
