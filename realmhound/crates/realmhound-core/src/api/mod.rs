//! RotMG API client for fetching character data.
//!
//! This module provides functions to call RotMG's web API using an access token
//! captured from game traffic.

pub mod blood_ritual;
pub mod character;
mod client;
pub mod crucible;
pub mod missions;
pub mod pet_skins;
pub mod season;
pub mod token;

pub use blood_ritual::{parse_blood_ritual_defs, BloodRitualDef};
pub use character::{
    accelerator_info, debug_order_alignment, decode_pcstats, decode_pcstats_debug,
    get_unmapped_pcstats, parse_accelerators, parse_account_data, parse_char_list,
    pet_ability_name, AcceleratorInfo, AccountAccelerator, AccountData, AccountVault, BiomeStats,
    CharacterClass, CharacterStats, ClassExaltation, DungeonStats, ExaltationStat,
    ExaltationStatChange, GiftStorage, MaterialStorage,
    Pet, PetAbility, PetInventoryItem, PotionStorage, RealmCharacter, StorageItem, VaultChest,
};
pub use client::{ApiError, RotmgApiClient};
pub use crucible::{parse_crucible_defs, CrucibleDef, CrucibleEffect, CrucibleStatMod};
pub use missions::{
    is_vortex_target, parse_client_seasons, parse_player_missions, parse_prog_string,
    ClientSeasons, Cond, CondKind, MissionDef, MissionState, PlayerMission, PlayerMissions,
    ProgEntry, Reward, Season, WornRestriction,
};
pub use pet_skins::parse_owned_pet_skins;
pub use season::{parse_battlepass_info, parse_season_info, BattlePassWindow, SeasonInfo};
pub use token::{is_token_expired, token_age, token_expiry_message, TOKEN_VALIDITY_HOURS};
