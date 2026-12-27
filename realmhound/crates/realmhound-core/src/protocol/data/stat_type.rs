//! Stat type enumeration for RotMG protocol.

/// Stat type IDs used in StatData.
///
/// These identify what stat is being reported in an ObjectStatusData.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum StatType {
    MaxHP = 0,
    HP = 1,
    Size = 2,
    MaxMP = 3,
    MP = 4,
    NextLevelExp = 5,
    Exp = 6,
    Level = 7,
    Inventory0 = 8,
    Inventory1 = 9,
    Inventory2 = 10,
    Inventory3 = 11,
    Inventory4 = 12,
    Inventory5 = 13,
    Inventory6 = 14,
    Inventory7 = 15,
    Inventory8 = 16,
    Inventory9 = 17,
    Inventory10 = 18,
    Inventory11 = 19,
    Attack = 20,
    Defense = 21,
    Speed = 22,
    Discoverable = 23,
    /// Seasonal character flag: 1 = seasonal, 0 = regular
    Seasonal = 24,
    SkinId = 25,
    Vitality = 26,
    Wisdom = 27,
    Dexterity = 28,
    Condition = 29,
    Stars = 30,
    Name = 31,
    Texture1 = 32,
    Texture2 = 33,
    MerchantMerchandiseType = 34,
    Credits = 35,
    SellablePrice = 36,
    Activatable = 37,
    AccountId = 38,
    Fame = 39,
    MerchantCurrency = 40,
    Connect = 41,
    MerchantCountdown = 42,
    MerchantMinsLeft = 43,
    MerchantDiscount = 44,
    MerchantRankReq = 45,
    MaxHPBoost = 46,
    MaxMPBoost = 47,
    AttackBoost = 48,
    DefenseBoost = 49,
    SpeedBoost = 50,
    VitalityBoost = 51,
    WisdomBoost = 52,
    DexterityBoost = 53,
    OwnerAccountId = 54,
    RankRequired = 55,
    NameChosen = 56,
    /// Current character fame
    CurrFame = 57,
    NextClassQuestFame = 58,
    LegendaryRank = 59,
    SinkLevel = 60,
    AltTexture = 61,
    GuildName = 62,
    GuildRank = 63,
    OxygenBar = 64,
    XpBoosted = 65,
    XpTimer = 66,
    /// Loot drop timer (seconds remaining)
    LootDropTimer = 67,
    /// Loot tier timer (seconds remaining)
    LootTierTimer = 68,
    /// Secondary condition bitmask (Cursed/Exposed/Petrified). The current
    /// protocol broadcasts it on id 69; the legacy id 96 is no longer sent.
    ConditionNew = 69,
    MagicPotionStack = 70,
    Material = 71,
    MaterialCap = 72,
    BackPack0 = 73,
    BackPack1 = 74,
    BackPack2 = 75,
    BackPack3 = 76,
    BackPack4 = 77,
    /// String data observed as pipe-delimited player names on player objects.
    Unknown78 = 78,
    BackPack6 = 79,
    UniqueDataString = 80,
    PetInstanceId = 81,
    PetName = 82,
    PetType = 83,
    PetRarity = 84,
    PetMaxAbilityPower = 85,
    PetFamily = 86,
    PetFirstAbilityPoint = 87,
    PetSecondAbilityPoint = 88,
    PetThirdAbilityPoint = 89,
    PetFirstAbilityPower = 90,
    PetSecondAbilityPower = 91,
    PetThirdAbilityPower = 92,
    PetFirstAbilityType = 93,
    PetSecondAbilityType = 94,
    PetThirdAbilityType = 95,
    FortuneToken = 97,
    SupporterPoints = 98,
    Supporter = 99,
    TimeJoined = 101,
    ProjectileSpeedMult = 102,
    ProjectileLifeMult = 103,
    OpenedAtTimestamp = 104,
    ExaltedAtk = 105,
    ExaltedDef = 106,
    ExaltedSpd = 107,
    ExaltedVit = 108,
    ExaltedWis = 109,
    ExaltedDex = 110,
    ExaltedHP = 111,
    ExaltedMP = 112,
    ExaltationBonusDamage = 113,
    /// On a pet entity, holds the owner player's world `object_id`.
    PetOwnerObjectId = 114,
    GraveAccountId = 115,
    PotionOneType = 116,
    PotionTwoType = 117,
    PotionThreeType = 118,
    PotionBelt = 119,
    ForgeFire = 120,
    Modifiers = 121,
    Difficulty = 122,
    ObjectIsActive = 123,
    PowerLevel = 124,
    Animation = 125,
    AnimationTimestamp = 126,
    Dust = 127,
    Crucible = 128,
    Shader = 129,
    BackpackSlots = 130,
    /// First backpack slot 0 (IDs 131-138 are backpack slots 0-7)
    Backpack2_0 = 131,
    Backpack2_1 = 132,
    Backpack2_2 = 133,
    Backpack2_3 = 134,
    Backpack2_4 = 135,
    Backpack2_5 = 136,
    Backpack2_6 = 137,
    Backpack2_7 = 138,
    /// Backpack extender slot 0 (IDs 139-146 are extender slots 0-7)
    BackpackExt0 = 139,
    BackpackExt1 = 140,
    BackpackExt2 = 141,
    BackpackExt3 = 142,
    BackpackExt4 = 143,
    BackpackExt5 = 144,
    BackpackExt6 = 145,
    BackpackExt7 = 146,
    DustAmount = 147,
    PetBackpackSlots = 148,
    BloodRitual = 155,
    /// Unknown stat type
    Unknown = 255,
}

impl StatType {
    /// Get StatType from raw ID.
    pub fn from_id(id: u8) -> Self {
        match id {
            0 => StatType::MaxHP,
            1 => StatType::HP,
            2 => StatType::Size,
            3 => StatType::MaxMP,
            4 => StatType::MP,
            5 => StatType::NextLevelExp,
            6 => StatType::Exp,
            7 => StatType::Level,
            8 => StatType::Inventory0,
            9 => StatType::Inventory1,
            10 => StatType::Inventory2,
            11 => StatType::Inventory3,
            12 => StatType::Inventory4,
            13 => StatType::Inventory5,
            14 => StatType::Inventory6,
            15 => StatType::Inventory7,
            16 => StatType::Inventory8,
            17 => StatType::Inventory9,
            18 => StatType::Inventory10,
            19 => StatType::Inventory11,
            20 => StatType::Attack,
            21 => StatType::Defense,
            22 => StatType::Speed,
            23 => StatType::Discoverable,
            24 => StatType::Seasonal,
            25 => StatType::SkinId,
            26 => StatType::Vitality,
            27 => StatType::Wisdom,
            28 => StatType::Dexterity,
            29 => StatType::Condition,
            30 => StatType::Stars,
            31 => StatType::Name,
            32 => StatType::Texture1,
            33 => StatType::Texture2,
            34 => StatType::MerchantMerchandiseType,
            35 => StatType::Credits,
            36 => StatType::SellablePrice,
            37 => StatType::Activatable,
            38 => StatType::AccountId,
            39 => StatType::Fame,
            40 => StatType::MerchantCurrency,
            41 => StatType::Connect,
            42 => StatType::MerchantCountdown,
            43 => StatType::MerchantMinsLeft,
            44 => StatType::MerchantDiscount,
            45 => StatType::MerchantRankReq,
            46 => StatType::MaxHPBoost,
            47 => StatType::MaxMPBoost,
            48 => StatType::AttackBoost,
            49 => StatType::DefenseBoost,
            50 => StatType::SpeedBoost,
            51 => StatType::VitalityBoost,
            52 => StatType::WisdomBoost,
            53 => StatType::DexterityBoost,
            54 => StatType::OwnerAccountId,
            55 => StatType::RankRequired,
            56 => StatType::NameChosen,
            57 => StatType::CurrFame,
            58 => StatType::NextClassQuestFame,
            59 => StatType::LegendaryRank,
            60 => StatType::SinkLevel,
            61 => StatType::AltTexture,
            62 => StatType::GuildName,
            63 => StatType::GuildRank,
            64 => StatType::OxygenBar,
            65 => StatType::XpBoosted,
            66 => StatType::XpTimer,
            67 => StatType::LootDropTimer,
            68 => StatType::LootTierTimer,
            69 => StatType::ConditionNew,
            70 => StatType::MagicPotionStack,
            71 => StatType::Material,
            72 => StatType::MaterialCap,
            73 => StatType::BackPack0,
            74 => StatType::BackPack1,
            75 => StatType::BackPack2,
            76 => StatType::BackPack3,
            77 => StatType::BackPack4,
            78 => StatType::Unknown78,
            79 => StatType::BackPack6,
            80 => StatType::UniqueDataString,
            81 => StatType::PetInstanceId,
            82 => StatType::PetName,
            83 => StatType::PetType,
            84 => StatType::PetRarity,
            85 => StatType::PetMaxAbilityPower,
            86 => StatType::PetFamily,
            87 => StatType::PetFirstAbilityPoint,
            88 => StatType::PetSecondAbilityPoint,
            89 => StatType::PetThirdAbilityPoint,
            90 => StatType::PetFirstAbilityPower,
            91 => StatType::PetSecondAbilityPower,
            92 => StatType::PetThirdAbilityPower,
            93 => StatType::PetFirstAbilityType,
            94 => StatType::PetSecondAbilityType,
            95 => StatType::PetThirdAbilityType,
            97 => StatType::FortuneToken,
            98 => StatType::SupporterPoints,
            99 => StatType::Supporter,
            101 => StatType::TimeJoined,
            102 => StatType::ProjectileSpeedMult,
            103 => StatType::ProjectileLifeMult,
            104 => StatType::OpenedAtTimestamp,
            105 => StatType::ExaltedAtk,
            106 => StatType::ExaltedDef,
            107 => StatType::ExaltedSpd,
            108 => StatType::ExaltedVit,
            109 => StatType::ExaltedWis,
            110 => StatType::ExaltedDex,
            111 => StatType::ExaltedHP,
            112 => StatType::ExaltedMP,
            113 => StatType::ExaltationBonusDamage,
            114 => StatType::PetOwnerObjectId,
            115 => StatType::GraveAccountId,
            116 => StatType::PotionOneType,
            117 => StatType::PotionTwoType,
            118 => StatType::PotionThreeType,
            119 => StatType::PotionBelt,
            120 => StatType::ForgeFire,
            121 => StatType::Modifiers,
            122 => StatType::Difficulty,
            123 => StatType::ObjectIsActive,
            124 => StatType::PowerLevel,
            125 => StatType::Animation,
            126 => StatType::AnimationTimestamp,
            127 => StatType::Dust,
            128 => StatType::Crucible,
            129 => StatType::Shader,
            130 => StatType::BackpackSlots,
            131 => StatType::Backpack2_0,
            132 => StatType::Backpack2_1,
            133 => StatType::Backpack2_2,
            134 => StatType::Backpack2_3,
            135 => StatType::Backpack2_4,
            136 => StatType::Backpack2_5,
            137 => StatType::Backpack2_6,
            138 => StatType::Backpack2_7,
            139 => StatType::BackpackExt0,
            140 => StatType::BackpackExt1,
            141 => StatType::BackpackExt2,
            142 => StatType::BackpackExt3,
            143 => StatType::BackpackExt4,
            144 => StatType::BackpackExt5,
            145 => StatType::BackpackExt6,
            146 => StatType::BackpackExt7,
            147 => StatType::DustAmount,
            148 => StatType::PetBackpackSlots,
            155 => StatType::BloodRitual,
            _ => StatType::Unknown,
        }
    }

    /// Check if this stat type uses a string value instead of integer.
    pub fn is_string_stat(id: u8) -> bool {
        matches!(
            id,
            6   // EXP_STAT
            | 31  // NAME_STAT
            | 38  // ACCOUNT_ID_STAT
            | 54  // OWNER_ACCOUNT_ID_STAT
            | 62  // GUILD_NAME_STAT
            | 71  // MATERIAL_STAT
            | 72  // MATERIAL_CAP_STAT
            | 78  // Unknown string stat observed on player objects
            | 80  // UNIQUE_DATA_STRING
            | 82  // PET_NAME_STAT
            | 115 // GRAVE_ACCOUNT_ID
            | 121 // MODIFIERS_STAT
            | 127 // DUST_STAT
            | 128 // CRUCIBLE_STAT
            | 147 // DUST_AMOUNT_STAT
            | 155 // BloodRitualStat
        )
    }
}

#[cfg(test)]
mod tests {
    use super::StatType;

    #[test]
    fn condition_new_is_stat_id_69() {
        // The current protocol carries ConditionNew (Cursed/Exposed/Petrified)
        // on id 69; the legacy id 96 is no longer sent.
        assert_eq!(StatType::ConditionNew as u8, 69);
        assert_eq!(StatType::from_id(69), StatType::ConditionNew);
        assert_eq!(StatType::from_id(96), StatType::Unknown);
    }

    #[test]
    fn pet_stat_ids_match_protocol() {
        assert_eq!(StatType::PetInstanceId as u8, 81);
        assert_eq!(StatType::from_id(81), StatType::PetInstanceId);
        assert_eq!(StatType::PetOwnerObjectId as u8, 114);
        assert_eq!(StatType::from_id(114), StatType::PetOwnerObjectId);
        assert_eq!(StatType::PetBackpackSlots as u8, 148);
        assert_eq!(StatType::from_id(148), StatType::PetBackpackSlots);
    }
}
