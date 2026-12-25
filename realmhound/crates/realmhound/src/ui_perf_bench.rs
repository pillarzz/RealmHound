//! Headless `--release` UI performance benchmark harness.
//!
//! Run in release mode to measure widget bar, Live Feed, and overlay frame times:
//! ```text
//! cargo test -p RealmHound --release ui_perf_benchmark -- --ignored --nocapture
//! ```
//!
//! Recorded `--release` before/after measurements on `perf/143-gameplay-cpu-overhead`:
//! - Widget bar chip x1000 (hover closed): 2.05 ms (2.05 us/f) -> 0.041 ms (0.041 us/f) [50x]
//! - Fame-tick cascade x200: 3.22 ms (16.12 us/tick) -> 0.008 ms (0.041 us/tick) [400x]
//! - LiveFeed (81 entries, running dungeon): med 0.395 ms / p95 0.657 ms -> med 0.137 ms / p95 0.209 ms [2.9x]
//! - LiveFeed dungeon repaint delay: 83.3 ms (~10 FPS) -> ~923 ms (1 FPS whole-second boundary) [~10x]
//! - LiveFeed AreaUnlock idle repaint delay: 183.3 ms (~5 FPS forever) -> sleeping (Duration::MAX)
//! - LiveCombatOverlay (60 players): med 0.158 ms / p95 0.214 ms -> med 0.026 ms / p95 0.041 ms [6.1x]
//! - LiveLootOverlay (100 drops): med 0.269 ms / p95 0.362 ms -> med 0.031 ms / p95 0.057 ms [8.7x]

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use eframe::egui;
use realmhound_core::combat::{
    DamageProvenance, DamageTakenProvenance, FightParticipant, LiveFightSnapshot,
    ParticipantEndStatus,
};
use realmhound_core::loot::{LootBagType, PlayerSnapshot, ProcessedLootDrop, ProcessedLootItem};
use realmhound_core::settings::{DungeonNameStyle, DustLabel, LootLabel, XpLabel};
use realmhound_core::thanks::AreaUnlockKind;
use realmhound_core::vault::{
    AccountData, CachedCharacter, CharacterItem, LiveVaultItem, LiveVaultStorage,
};

use crate::panels::characters::CharactersPanel;
use crate::panels::dungeon_callout::DungeonCalloutParams;
use crate::panels::live_feed::{AreaUnlockEntry, DungeonEntry, FeedEntry, LiveFeedPanel};
use crate::panels::{Panel, PanelContext};
use crate::processing::MissionView;
use crate::rendering::SpriteRenderer;
use crate::shadcn_ui::Shadcn;

fn percentile(sorted: &[f64], pct: usize) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = (sorted.len() * pct / 100).min(sorted.len() - 1);
    sorted[idx]
}

fn synthetic_account_data(num_chars: usize, vault_items: usize) -> AccountData {
    let mut data = AccountData::new();
    for c in 0..num_chars {
        let mut ch = CachedCharacter::default();
        ch.char_id = (c + 1) as i32;
        ch.class_id = 798; // Knight
        ch.level = 20;
        ch.fame = 10_000 + (c as i64) * 500;
        ch.stats.max_hp = 770;
        ch.stats.max_mp = 252;
        ch.stats.attack = 50;
        ch.stats.defense = 40;
        ch.stats.speed = 50;
        ch.stats.dexterity = 50;
        ch.stats.vitality = 75;
        ch.stats.wisdom = 50;
        ch.seasonal = c % 2 == 0;
        ch.equipment = vec![
            CharacterItem::new(2600 + (c as i32 % 10)),
            CharacterItem::new(2650 + (c as i32 % 10)),
            CharacterItem::new(2700 + (c as i32 % 10)),
            CharacterItem::new(2750 + (c as i32 % 10)),
        ];
        for slot in 0..16 {
            ch.inventory
                .push(CharacterItem::new(2800 + ((c * 16 + slot) as i32 % 200)));
        }
        data.characters_mut().characters.push(ch);
    }

    let mut storage = LiveVaultStorage::default();
    for i in 0..vault_items {
        storage.vault_items.push(LiveVaultItem {
            item_id: 2600 + (i as i32 % 400),
            enchant_ids: Vec::new(),
            empty_enchant_slots: 0,
            locked_enchant_slots: 0,
        });
    }
    let storage = Arc::new(storage);
    data.regular_vault = Arc::clone(&storage);
    data.seasonal_vault = storage;
    data
}

fn synthetic_loot_drop(i: usize) -> ProcessedLootDrop {
    let player = PlayerSnapshot {
        char_id: 1,
        object_id: 100,
        class_id: 798,
        name: "Knight".to_string(),
        skin_id: 0,
        tex1: 0,
        tex2: 0,
        fame: 10_000,
        is_seasonal: true,
        exalt_bonus: 25,
        loot_drop_active: true,
        loot_tier_active: false,
        dungeon: "Oryx's Sanctuary".to_string(),
        map_seed: 12345,
    };
    ProcessedLootDrop {
        timestamp: Utc::now().timestamp_millis() - (i as i64 * 1000),
        player,
        bag_type: if i % 10 == 0 {
            LootBagType::White
        } else {
            LootBagType::Blue
        },
        mob_type: 9000,
        mob_name: "Oryx the Mad God 3".to_string(),
        fabricated_attribution: false,
        items: vec![
            ProcessedLootItem {
                slot: 0,
                item_id: 2600 + (i as i32 % 50),
                item_name: format!("Item {}", i),
                enchant_ids: Vec::new(),
            },
            ProcessedLootItem {
                slot: 1,
                item_id: 2650 + (i as i32 % 50),
                item_name: format!("Potion {}", i),
                enchant_ids: Vec::new(),
            },
        ],
    }
}

fn synthetic_live_fight(num_participants: usize) -> Arc<LiveFightSnapshot> {
    let participants = (0..num_participants)
        .map(|i| FightParticipant {
            object_id: i as i32 + 100,
            object_type: 798,
            skin_id: 0,
            tex1: 0,
            tex2: 0,
            name: format!("Player{:02}", i + 1),
            equipment: [2600, 2650, 2700, 2750],
            equipment_enchants: Default::default(),
            damage: ((num_participants - i) as i64) * 12_345,
            hits: 150,
            is_local: i == 5,
            provenance: DamageProvenance::Observed,
            end_status: ParticipantEndStatus::Present,
            pet: None,
            damage_taken: Some(500),
            damage_taken_provenance: DamageTakenProvenance::Observed,
            damage_taken_hits: Some(5),
            damage_blocked: None,
            guarded_damage: Some(0),
            guarded_hits: Some(0),
            summon_damage: 0,
            summon_hits: 0,
            summons: Vec::new(),
            weapons: Vec::new(),
            packet_damage: 0,
            packet_hits: 0,
        })
        .collect();
    Arc::new(LiveFightSnapshot {
        boss_object_id: 9999,
        boss_object_type: 9000,
        boss_name: "Oryx the Mad God 3".to_string(),
        dungeon: "Oryx's Sanctuary".to_string(),
        boss_hp: 500_000,
        boss_max_hp: 1_000_000,
        started_at: 1_000,
        last_local_hit_at: 45_900,
        elapsed_ms: 45_000,
        boss_seen_at: 1_000,
        participants,
        ended: false,
        boss_gone: false,
    })
}

fn make_raw_input() -> egui::RawInput {
    egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(1280.0, 800.0),
        )),
        ..Default::default()
    }
}

#[test]
#[ignore]
fn ui_perf_benchmark() {
    let account_data = synthetic_account_data(20, 500);
    let labels: HashMap<i32, String> = HashMap::new();
    let mission_view = MissionView::default();
    let shadcn = Shadcn::default();

    // ------------------------------------------------------------------
    // 1. Widget bar `current_char_chip` (1,000 frames hover-closed)
    // ------------------------------------------------------------------
    {
        let chars_panel = CharactersPanel::with_account_data(Arc::new(account_data.clone()));
        let t0 = Instant::now();
        let mut checksum = 0usize;
        for _ in 0..1_000 {
            if let Some(chip) = chars_panel.current_char_chip(1) {
                checksum = checksum.wrapping_add(chip.label.len());
            }
        }
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        println!(
            "[BENCH 1] current_char_chip x1000: {:.3} ms ({:.3} us/frame) [chk={}]",
            elapsed_ms, elapsed_ms, checksum
        );
    }

    // ------------------------------------------------------------------
    // 2. Fame-tick cascade x200 (zero-copy sync_from_account + inventory/unlocks_gen gated)
    // ------------------------------------------------------------------
    {
        let mut chars_panel = CharactersPanel::with_account_data(Arc::new(account_data.clone()));
        let mut sprites = SpriteRenderer::new();
        let acct = Arc::new(account_data.clone());
        // Seed initial build once (as happens on startup).
        sprites.update_owned_rarities(&acct, (0, 0, 0));
        sprites.update_owned_unlocks_with_gen(&acct, 0);
        let t0 = Instant::now();
        for _tick in 1u64..=200 {
            chars_panel.sync_from_account(Arc::clone(&acct), Some(1));
            // Fame tick does NOT bump inventory_gen or unlocks_gen.
            sprites.update_owned_rarities(&acct, (0, 0, 0));
            sprites.update_owned_unlocks_with_gen(&acct, 0);
        }
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        println!(
            "[BENCH 2] fame-tick cascade x200: {:.3} ms ({:.3} us/tick)",
            elapsed_ms,
            elapsed_ms * 1000.0 / 200.0
        );
    }

    // ------------------------------------------------------------------
    // 3. Live Feed 81 entries (80 loot + 1 expired running dungeon)
    // ------------------------------------------------------------------
    {
        let mut feed = LiveFeedPanel::new();
        for i in 0..80 {
            feed.push_loot(&synthetic_loot_drop(i));
        }
        let overrides = BTreeMap::new();
        let params = DungeonCalloutParams {
            name_style: DungeonNameStyle::Short,
            name_overrides: &overrides,
            loot_label: LootLabel::Loot,
            dust_label: DustLabel::Dust,
            xp_label: XpLabel::Xp,
            loot_threshold: 0,
            dust_threshold: 0,
            xp_threshold: 0,
            call_event_mods: false,
            percent: true,
            reward_mods: &[],
            learned_event_mods: &[],
            origin_status: None,
        };
        let dungeon = DungeonEntry::new(
            "Oryx's Sanctuary".to_string(),
            None,
            &[],
            None,
            &params,
            Some("USWest4".to_string()),
            Some("Medusa".to_string()),
            Some(95),
            Instant::now() - Duration::from_secs(60),
            false,
        );
        feed.push_entry(FeedEntry::Dungeon(dungeon));

        let ctx = egui::Context::default();
        let mut sprites = SpriteRenderer::new();
        let mut show_times = Vec::with_capacity(200);
        let mut last_shapes = 0usize;
        let mut last_draw_calls = 0usize;
        let mut dungeon_repaint_ms = f64::INFINITY;

        for frame in 0..205 {
            let mut show_ms = 0.0;
            let out = ctx.run(make_raw_input(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut image_clip = crate::image_clip::ImageClipController::default();
                    let mut pctx = PanelContext {
                        sprite_renderer: &mut sprites,
                        access_token: &None,
                        token_captured_at: None,
                        labels: &labels,
                        loot_database: None,
                        combat_database: None,
                        account_data: &account_data,
                        account_epoch: 1,
                        data_revs: crate::panels::DataRevisions { combat: 1, loot: 1 },
                        shadcn: &shadcn,
                        client_launch_unix: 0,
                        account_verified: true,
                        mission_view: &mission_view,
                        live_char_id: Some(1),
                        api_refresh_allowed: false,
                        image_clip: &mut image_clip,
                        clip: None,
                    };
                    let s0 = Instant::now();
                    let _ = feed.show(ui, &mut pctx);
                    show_ms = s0.elapsed().as_secs_f64() * 1000.0;
                });
            });
            let clipped = ctx.tessellate(out.shapes, out.pixels_per_point);
            if frame >= 5 {
                show_times.push(show_ms);
                last_shapes = clipped.len();
                last_draw_calls = clipped
                    .iter()
                    .filter(|p| matches!(p.primitive, egui::epaint::Primitive::Mesh(_)))
                    .count();
                if let Some(vp) = out.viewport_output.get(&egui::ViewportId::ROOT) {
                    dungeon_repaint_ms = vp.repaint_delay.as_secs_f64() * 1000.0;
                }
            }
        }
        show_times.sort_by(|a, b| a.total_cmp(b));
        println!(
            "[BENCH 3a] LiveFeed (81 entries, running dungeon) x200: median={:.3} ms, p95={:.3} ms, shapes={}, draw_calls={}, repaint_delay={:.1} ms",
            percentile(&show_times, 50),
            percentile(&show_times, 95),
            last_shapes,
            last_draw_calls,
            dungeon_repaint_ms
        );

        // AreaUnlock-only repaint delay (no timers running).
        let mut feed_unlock = LiveFeedPanel::new();
        feed_unlock.push_entry(FeedEntry::AreaUnlock(AreaUnlockEntry::new(
            "Oryx's Sanctuary".to_string(),
            AreaUnlockKind::Runes,
            vec![(1, "Alice".to_string())],
            vec![("Sword".to_string(), "Alice".to_string())],
        )));
        let ctx2 = egui::Context::default();
        let mut unlock_repaint = Duration::MAX;
        for _ in 0..3 {
            let out = ctx2.run(make_raw_input(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut image_clip = crate::image_clip::ImageClipController::default();
                    let mut pctx = PanelContext {
                        sprite_renderer: &mut sprites,
                        access_token: &None,
                        token_captured_at: None,
                        labels: &labels,
                        loot_database: None,
                        combat_database: None,
                        account_data: &account_data,
                        account_epoch: 1,
                        data_revs: crate::panels::DataRevisions { combat: 1, loot: 1 },
                        shadcn: &shadcn,
                        client_launch_unix: 0,
                        account_verified: true,
                        mission_view: &mission_view,
                        live_char_id: Some(1),
                        api_refresh_allowed: false,
                        image_clip: &mut image_clip,
                        clip: None,
                    };
                    let _ = feed_unlock.show(ui, &mut pctx);
                });
            });
            if let Some(vp) = out.viewport_output.get(&egui::ViewportId::ROOT) {
                unlock_repaint = vp.repaint_delay;
            }
        }
        println!(
            "[BENCH 3b] LiveFeed (AreaUnlock only, idle): repaint_delay={:?}",
            unlock_repaint
        );
    }

    // ------------------------------------------------------------------
    // 4. LiveCombatOverlay (60 participants) + LiveLootOverlay (100 drops)
    // ------------------------------------------------------------------
    {
        let fight = synthetic_live_fight(60);
        let drops: Vec<ProcessedLootDrop> = (0..100).map(synthetic_loot_drop).collect();
        let (combat_med, combat_p95, combat_draws, loot_med, loot_p95, loot_draws) =
            crate::overlay::bench_overlays_headless(&[fight], &drops);
        println!(
            "[BENCH 4a] LiveCombatOverlay (60 players) x200: median={:.3} ms, p95={:.3} ms, draw_calls={}",
            combat_med, combat_p95, combat_draws
        );
        println!(
            "[BENCH 4b] LiveLootOverlay (100 drops) x200: median={:.3} ms, p95={:.3} ms, draw_calls={}",
            loot_med, loot_p95, loot_draws
        );
    }

    // ------------------------------------------------------------------
    // 5. Lossless LiveLootSnapshot (1,000 drops > 500 LiveEventWindow cap)
    // ------------------------------------------------------------------
    {
        let mut snap = crate::processing::contract::LiveLootSnapshot::default();
        let t0 = Instant::now();
        for i in 0..1_000 {
            snap.push(synthetic_loot_drop(i));
        }
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let total_counted: u32 = snap.counts.values().sum();
        assert_eq!(total_counted, 1_000);
        assert_eq!(snap.recent.len(), 100);
        println!(
            "[BENCH 5] LiveLootSnapshot x1000 drops (lossless tally={}, recent={}): {:.3} ms",
            total_counted,
            snap.recent.len(),
            elapsed_ms
        );
    }
}

#[test]
#[ignore]
fn perf_144_benchmark() {
    use realmhound_core::combat::CombatManager;
    use realmhound_core::loot::{LootDatabase, LootDetector, NewLootDrop, NewLootItem};
    use realmhound_core::protocol::data::{ObjectStatusData, StatData, StatType, WorldPosData};

    // ------------------------------------------------------------------
    // 1. Batched SQLite loot insert + CombatManager idle on_tick (WAL)
    // ------------------------------------------------------------------
    {
        let temp = tempfile::tempdir().unwrap();
        let loot_path = temp.path().join("loot.db");
        let combat_path = temp.path().join("combat.db");
        let mut loot_db = LootDatabase::open_writer(&loot_path, None).unwrap();
        let mut combat_mgr = CombatManager::new();
        combat_mgr
            .open_database_strict(&combat_path, Some(&loot_path))
            .unwrap();

        let batch: Vec<NewLootDrop> = (0..10)
            .map(|i| {
                let d = synthetic_loot_drop(i);
                NewLootDrop {
                    timestamp: d.timestamp,
                    player: d.player,
                    bag_type: d.bag_type,
                    mob_type: d.mob_type,
                    mob_name: d.mob_name,
                    items: d
                        .items
                        .into_iter()
                        .map(|it| NewLootItem {
                            slot: it.slot,
                            item_id: it.item_id,
                            item_name: it.item_name,
                            enchant_ids: it.enchant_ids,
                        })
                        .collect(),
                }
            })
            .collect();

        let t0 = Instant::now();
        for _ in 0..20 {
            let ids = loot_db.insert_loot_drops(&batch).unwrap();
            assert_eq!(ids.len(), 10);
        }
        let batch_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let t1 = Instant::now();
        for tick in 0..500i64 {
            combat_mgr.on_tick(1_700_000_000_000 + tick * 200);
        }
        let tick_ms = t1.elapsed().as_secs_f64() * 1000.0;
        println!(
            "[BENCH 144-1a] LootDatabase::insert_loot_drops (10 bags/tx x20 = 200 bags): {:.3} ms ({:.3} ms/tx)",
            batch_ms,
            batch_ms / 20.0
        );
        println!(
            "[BENCH 144-1b] CombatManager::on_tick idle x500: {:.3} ms ({:.3} µs/tick)",
            tick_ms,
            tick_ms * 1000.0 / 500.0
        );
    }

    // ------------------------------------------------------------------
    // 2. 60-player Update + NewTick (5 Hz x 5s) + 1,000 DamagePackets
    // ------------------------------------------------------------------
    {
        let mut combat = realmhound_core::combat::CombatTracker::new();
        let mut detector = LootDetector::new();
        let now = 1_700_000_000_000i64;
        combat.on_map_change("Oryx's Sanctuary", 42, now, &[]);
        combat.on_player_loaded(1, 1);

        let stat = |st: StatType, v: i32| StatData {
            stat_type_id: st as u8,
            stat_type: st,
            stat_value: v,
            stat_value_two: 0,
            string_stat_value: None,
        };
        let str_stat = |st: StatType, s: &str| StatData {
            stat_type_id: st as u8,
            stat_type: st,
            stat_value: 0,
            stat_value_two: 0,
            string_stat_value: Some(s.to_string()),
        };

        let t_spawn = Instant::now();
        // Boss (high HP)
        let boss_status = ObjectStatusData {
            object_id: 9000,
            pos: WorldPosData { x: 50.0, y: 50.0 },
            stats: vec![
                stat(StatType::MaxHP, 1_000_000),
                stat(StatType::HP, 1_000_000),
            ],
        };
        combat.on_object_spawn(9000, 45363, &boss_status, now);
        detector.on_object_spawn(9000, 45363, &boss_status, now as u64);

        // 60 players + 60 pets + 150 mobs
        for i in 1..=60 {
            let p_status = ObjectStatusData {
                object_id: i,
                pos: WorldPosData {
                    x: 45.0 + (i % 10) as f32,
                    y: 45.0 + (i / 10) as f32,
                },
                stats: vec![
                    str_stat(StatType::Name, &format!("Player{i}")),
                    stat(StatType::Inventory0, 2594),
                    stat(StatType::Inventory1, 2600),
                    stat(StatType::Inventory2, 2601),
                    stat(StatType::Inventory3, 2602),
                ],
            };
            combat.on_object_spawn(i, 798, &p_status, now);
            detector.on_object_spawn(i, 798, &p_status, now as u64);

            let pet_id = 1000 + i;
            let pet_status = ObjectStatusData {
                object_id: pet_id,
                pos: WorldPosData {
                    x: 45.5 + (i % 10) as f32,
                    y: 45.5 + (i / 10) as f32,
                },
                stats: vec![
                    stat(StatType::PetType, 32645),
                    stat(StatType::PetFirstAbilityType, 407),
                ],
            };
            combat.on_object_spawn(pet_id, 32645, &pet_status, now);
            detector.on_object_spawn(pet_id, 32645, &pet_status, now as u64);
        }
        for i in 1..=150 {
            let mob_id = 2000 + i;
            let m_status = ObjectStatusData {
                object_id: mob_id,
                pos: WorldPosData { x: 60.0, y: 60.0 },
                stats: vec![stat(StatType::MaxHP, 5000), stat(StatType::HP, 5000)],
            };
            combat.on_object_spawn(mob_id, 0x0917, &m_status, now);
            detector.on_object_spawn(mob_id, 0x0917, &m_status, now as u64);
        }
        let spawn_ms = t_spawn.elapsed().as_secs_f64() * 1000.0;

        // 25 NewTicks (5 s at 5 Hz) of pet + player status updates
        let pet_update = ObjectStatusData {
            object_id: 1001,
            pos: WorldPosData { x: 46.0, y: 46.0 },
            stats: vec![],
        };
        let t_ticks = Instant::now();
        for tick in 0..25 {
            let ts = now + (tick + 1) * 200;
            for i in 1..=60 {
                combat.on_object_status(1000 + i, &pet_update, ts);
                detector.on_object_update(1000 + i, &pet_update, ts as u64);
            }
        }
        let ticks_ms = t_ticks.elapsed().as_secs_f64() * 1000.0;

        // 1,000 remote DamagePackets
        let t_dmg = Instant::now();
        for i in 0..1_000 {
            let attacker = 2 + (i % 59);
            combat.on_damage(9000, attacker, 350, now + 500 + i as i64);
        }
        let dmg_ms = t_dmg.elapsed().as_secs_f64() * 1000.0;
        println!(
            "[BENCH 144-2] 60p spawn={:.3} ms, 25x NewTick (60 pets)={:.3} ms, 1000x Damage={:.3} ms ({:.3} µs/pkt)",
            spawn_ms,
            ticks_ms,
            dmg_ms,
            dmg_ms * 1000.0 / 1000.0
        );
    }

    // ------------------------------------------------------------------
    // 3. AccountData::clone() on large account (CoW Arc sub-domains)
    // ------------------------------------------------------------------
    {
        let mut data = synthetic_account_data(40, 2_000);
        let t0 = Instant::now();
        let mut last = Arc::new(data.clone());
        for i in 0..1_000u64 {
            // Simulate dust / account-stats ticks (no vault or character mutation)
            data.bump_generation();
            let cloned = Arc::new(data.clone());
            assert!(Arc::ptr_eq(&cloned.regular_vault, &last.regular_vault));
            assert!(Arc::ptr_eq(&cloned.characters, &last.characters));
            if i == 999 {
                last = cloned;
            }
        }
        let clone_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(last.generation(), 1_000);
        println!(
            "[BENCH 144-3] AccountData::clone() x1000 (40 chars, 2000+2000 vault items): {:.3} ms ({:.3} µs/clone)",
            clone_ms,
            clone_ms * 1000.0 / 1000.0
        );
    }
}

/// Headless `--release` benchmark for issue #145 panels & SQLite queries.
///
/// Run with:
/// ```text
/// cargo test -p RealmHound --release issue_145_benchmark -- --ignored --nocapture
/// ```
#[test]
#[ignore]
fn issue_145_benchmark() {
    use crate::panels::chat::ChatPanel;
    use crate::panels::loot::LootPanel;
    use crate::panels::missions::MissionsPanel;
    use crate::panels::quest::QuestPanel;
    use crate::panels::trophy_hall::TrophyHallPanel;
    use crate::panels::vault::VaultPanel;
    use crate::processing::{MissionCategory, MissionEntryView, ObjectiveKind, ObjectiveView};
    use realmhound_core::api::MissionState;
    use realmhound_core::combat::CombatDatabase;
    use realmhound_core::loot::{LootDatabase, NewLootDrop, NewLootItem};
    use realmhound_core::settings::{ChatSettings, LootSettings};
    use realmhound_core::vault::LiveVaultData;
    use std::path::PathBuf;

    let account_data = synthetic_account_data(60, 2_000);
    let labels: HashMap<i32, String> = HashMap::new();
    let shadcn = Shadcn::default();

    // ------------------------------------------------------------------
    // 1. VaultPanel (2,000 live vault items)
    // ------------------------------------------------------------------
    {
        let live_vault = LiveVaultData {
            regular: Arc::clone(&account_data.regular_vault),
            seasonal: Arc::clone(&account_data.seasonal_vault),
        };
        let mut panel = VaultPanel::with_live_vault_data(live_vault, PathBuf::new());
        let ctx = egui::Context::default();
        let mut sprites = SpriteRenderer::new();
        let mission_view = MissionView::default();
        let mut times = Vec::with_capacity(60);
        let mut last_shapes = 0usize;
        let mut last_draw_calls = 0usize;
        let bench_token = Some("bench-token".to_string());

        for frame in 0..65 {
            let mut show_ms = 0.0;
            let out = ctx.run(make_raw_input(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut image_clip = crate::image_clip::ImageClipController::default();
                    let mut pctx = PanelContext {
                        sprite_renderer: &mut sprites,
                        access_token: &bench_token,
                        token_captured_at: None,
                        labels: &labels,
                        loot_database: None,
                        combat_database: None,
                        account_data: &account_data,
                        account_epoch: 1,
                        data_revs: crate::panels::DataRevisions { combat: 1, loot: 1 },
                        shadcn: &shadcn,
                        client_launch_unix: 0,
                        account_verified: true,
                        mission_view: &mission_view,
                        live_char_id: Some(1),
                        api_refresh_allowed: false,
                        image_clip: &mut image_clip,
                        clip: None,
                    };
                    let t0 = Instant::now();
                    let _ = panel.show(ui, &mut pctx);
                    show_ms = t0.elapsed().as_secs_f64() * 1000.0;
                });
            });
            if frame >= 5 {
                times.push(show_ms);
                last_shapes = out.shapes.len();
                last_draw_calls = ctx.tessellate(out.shapes, out.pixels_per_point).len();
            }
        }
        times.sort_by(|a, b| a.total_cmp(b));
        println!(
            "[BENCH 145-1] VaultPanel (2,000 items): med={:.3} ms, p95={:.3} ms, shapes={}, draw_calls={}",
            percentile(&times, 50),
            percentile(&times, 95),
            last_shapes,
            last_draw_calls
        );
    }

    // ------------------------------------------------------------------
    // 2. CharactersPanel (60 characters, 20 items each)
    // ------------------------------------------------------------------
    {
        let mut panel = CharactersPanel::with_account_data(Arc::new(account_data.clone()));
        let ctx = egui::Context::default();
        let mut sprites = SpriteRenderer::new();
        let mission_view = MissionView::default();
        let mut times = Vec::with_capacity(60);
        let mut last_shapes = 0usize;
        let mut last_draw_calls = 0usize;
        let bench_token = Some("bench-token".to_string());

        for frame in 0..65 {
            let mut show_ms = 0.0;
            let out = ctx.run(make_raw_input(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut image_clip = crate::image_clip::ImageClipController::default();
                    let mut pctx = PanelContext {
                        sprite_renderer: &mut sprites,
                        access_token: &bench_token,
                        token_captured_at: None,
                        labels: &labels,
                        loot_database: None,
                        combat_database: None,
                        account_data: &account_data,
                        account_epoch: 1,
                        data_revs: crate::panels::DataRevisions { combat: 1, loot: 1 },
                        shadcn: &shadcn,
                        client_launch_unix: 0,
                        account_verified: true,
                        mission_view: &mission_view,
                        live_char_id: Some(1),
                        api_refresh_allowed: false,
                        image_clip: &mut image_clip,
                        clip: None,
                    };
                    let t0 = Instant::now();
                    let _ = panel.show(ui, &mut pctx);
                    show_ms = t0.elapsed().as_secs_f64() * 1000.0;
                });
            });
            if frame >= 5 {
                times.push(show_ms);
                last_shapes = out.shapes.len();
                last_draw_calls = ctx.tessellate(out.shapes, out.pixels_per_point).len();
            }
        }
        times.sort_by(|a, b| a.total_cmp(b));
        println!(
            "[BENCH 145-2] CharactersPanel (60 chars): med={:.3} ms, p95={:.3} ms, shapes={}, draw_calls={}",
            percentile(&times, 50),
            percentile(&times, 95),
            last_shapes,
            last_draw_calls
        );
    }

    // ------------------------------------------------------------------
    // 3. ChatPanel (100,000 history entries + active search "oryx")
    // ------------------------------------------------------------------
    {
        let mut panel = ChatPanel::new_with_settings(&ChatSettings::default(), PathBuf::new());
        panel.bench_seed_history(100_000, "oryx");
        let ctx = egui::Context::default();
        let mut sprites = SpriteRenderer::new();
        let mission_view = MissionView::default();
        let mut times = Vec::with_capacity(20);

        for frame in 0..23 {
            let mut show_ms = 0.0;
            let _ = ctx.run(make_raw_input(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut image_clip = crate::image_clip::ImageClipController::default();
                    let mut pctx = PanelContext {
                        sprite_renderer: &mut sprites,
                        access_token: &None,
                        token_captured_at: None,
                        labels: &labels,
                        loot_database: None,
                        combat_database: None,
                        account_data: &account_data,
                        account_epoch: 1,
                        data_revs: crate::panels::DataRevisions { combat: 1, loot: 1 },
                        shadcn: &shadcn,
                        client_launch_unix: 0,
                        account_verified: true,
                        mission_view: &mission_view,
                        live_char_id: Some(1),
                        api_refresh_allowed: false,
                        image_clip: &mut image_clip,
                        clip: None,
                    };
                    let t0 = Instant::now();
                    let _ = panel.show(ui, &mut pctx);
                    show_ms = t0.elapsed().as_secs_f64() * 1000.0;
                });
            });
            if frame >= 3 {
                times.push(show_ms);
            }
        }
        times.sort_by(|a, b| a.total_cmp(b));
        println!(
            "[BENCH 145-3] ChatPanel (100k history, search=\"oryx\"): med={:.3} ms, p95={:.3} ms",
            percentile(&times, 50),
            percentile(&times, 95),
        );
    }

    // ------------------------------------------------------------------
    // 4. TrophyHallPanel (List View with in-memory SQLite DBs)
    // ------------------------------------------------------------------
    {
        let loot_db = LootDatabase::open_in_memory().expect("loot db");
        let combat_db = CombatDatabase::open_in_memory().expect("combat db");
        let mut panel = TrophyHallPanel::new();
        let ctx = egui::Context::default();
        let mut sprites = SpriteRenderer::new();
        let mission_view = MissionView::default();
        let mut times = Vec::with_capacity(60);
        let mut last_shapes = 0usize;

        for frame in 0..65 {
            let mut show_ms = 0.0;
            let out = ctx.run(make_raw_input(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut image_clip = crate::image_clip::ImageClipController::default();
                    let mut pctx = PanelContext {
                        sprite_renderer: &mut sprites,
                        access_token: &None,
                        token_captured_at: None,
                        labels: &labels,
                        loot_database: Some(&loot_db),
                        combat_database: Some(&combat_db),
                        account_data: &account_data,
                        account_epoch: 1,
                        data_revs: crate::panels::DataRevisions { combat: 1, loot: 1 },
                        shadcn: &shadcn,
                        client_launch_unix: 0,
                        account_verified: true,
                        mission_view: &mission_view,
                        live_char_id: Some(1),
                        api_refresh_allowed: false,
                        image_clip: &mut image_clip,
                        clip: None,
                    };
                    let t0 = Instant::now();
                    let _ = panel.show(ui, &mut pctx);
                    show_ms = t0.elapsed().as_secs_f64() * 1000.0;
                });
            });
            if frame >= 5 {
                times.push(show_ms);
                last_shapes = out.shapes.len();
            }
        }
        times.sort_by(|a, b| a.total_cmp(b));
        println!(
            "[BENCH 145-4] TrophyHallPanel (List View): med={:.3} ms, p95={:.3} ms, shapes={}",
            percentile(&times, 50),
            percentile(&times, 95),
            last_shapes
        );
    }

    // ------------------------------------------------------------------
    // 5. MissionsPanel (120 missions)
    // ------------------------------------------------------------------
    {
        let mut mission_view = MissionView {
            season_id: Some(52),
            season_name: "Bench Season".to_string(),
            defs_loaded: true,
            entries: Vec::with_capacity(120),
        };
        for i in 0..120 {
            mission_view.entries.push(MissionEntryView {
                tree_id: 52,
                tree_name: "Bench Season".to_string(),
                mission_id: i + 1,
                name: format!("Mission #{i}: Defeat Oryx and Clear Dungeons"),
                desc: "Complete multiple challenging endgame dungeons across the Realm to earn seasonal rewards and exaltation progress.".to_string(),
                objectives: vec![ObjectiveView {
                    kind: ObjectiveKind::Dungeon,
                    label: "Oryx's Sanctuary".to_string(),
                    have: i % 5,
                    need: 5,
                    dungeon_name: Some("Oryx's Sanctuary".to_string()),
                    boss_id: None,
                    target: String::new(),
                }],
                rewards: vec!["1,000,000 BXP".to_string()],
                rewards_detail: Vec::new(),
                reward_groups: Vec::new(),
                category: MissionCategory::Seasonal,
                participants: 2,
                worn_restriction: Vec::new(),
                repeatable: i % 5 == 0,
                icon_object_id: Some(2600),
                icon_ref: None,
                state: MissionState::InProgress,
                complete: false,
                reset_at: None,
                one_of: false,
                defs_loaded: true,
            });
        }
        let mut panel = MissionsPanel::new();
        let ctx = egui::Context::default();
        let mut sprites = SpriteRenderer::new();
        let mut times = Vec::with_capacity(60);
        let mut last_shapes = 0usize;

        for frame in 0..65 {
            let mut show_ms = 0.0;
            let out = ctx.run(make_raw_input(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut image_clip = crate::image_clip::ImageClipController::default();
                    let mut pctx = PanelContext {
                        sprite_renderer: &mut sprites,
                        access_token: &None,
                        token_captured_at: None,
                        labels: &labels,
                        loot_database: None,
                        combat_database: None,
                        account_data: &account_data,
                        account_epoch: 1,
                        data_revs: crate::panels::DataRevisions { combat: 1, loot: 1 },
                        shadcn: &shadcn,
                        client_launch_unix: 0,
                        account_verified: true,
                        mission_view: &mission_view,
                        live_char_id: Some(1),
                        api_refresh_allowed: false,
                        image_clip: &mut image_clip,
                        clip: None,
                    };
                    let t0 = Instant::now();
                    let _ = panel.show(ui, &mut pctx);
                    show_ms = t0.elapsed().as_secs_f64() * 1000.0;
                });
            });
            if frame >= 5 {
                times.push(show_ms);
                last_shapes = out.shapes.len();
            }
        }
        times.sort_by(|a, b| a.total_cmp(b));
        println!(
            "[BENCH 145-5] MissionsPanel (120 missions): med={:.3} ms, p95={:.3} ms, shapes={}",
            percentile(&times, 50),
            percentile(&times, 95),
            last_shapes
        );
    }

    // ------------------------------------------------------------------
    // 6. Combat History loot-link SQLite lookup (200 fights, 2,000 drops)
    // ------------------------------------------------------------------
    {
        let mut loot_db = LootDatabase::open_in_memory().expect("loot db");
        let base_ts = 1_700_000_000_000i64;
        let mut drops = Vec::with_capacity(2_000);
        for i in 0..2_000 {
            let mut d = synthetic_loot_drop(i);
            d.player.map_seed = 10_000 + (i as i32 % 400);
            d.timestamp = base_ts + (i as i64) * 5_000;
            d.mob_type = 9000 + (i as i32 % 3);
            drops.push(NewLootDrop {
                timestamp: d.timestamp,
                player: d.player,
                bag_type: d.bag_type,
                mob_type: d.mob_type,
                mob_name: "Boss".to_string(),
                items: vec![
                    NewLootItem {
                        slot: 0,
                        item_id: 2600,
                        item_name: "Item A".to_string(),
                        enchant_ids: vec![1, 2],
                    },
                    NewLootItem {
                        slot: 1,
                        item_id: 2601,
                        item_name: "Item B".to_string(),
                        enchant_ids: vec![],
                    },
                ],
            });
        }
        loot_db.insert_loot_drops(&drops).expect("insert drops");

        let boss_types = vec![9000i32, 9001, 9002];
        let queries: Vec<(i32, Vec<i32>, i64, i64)> = (0..200)
            .map(|fight_idx| {
                let seed = 10_000 + (fight_idx as i32);
                let ts = base_ts + (fight_idx as i64) * 5_000;
                (seed, boss_types.clone(), ts - 15_000, ts + 60_000)
            })
            .collect();
        let t0 = Instant::now();
        let per_fight = loot_db.find_drops_for_runs(&queries).unwrap_or_default();
        let total_matched: usize = per_fight.iter().map(|v| v.len()).sum();
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        println!(
            "[BENCH 145-6] CombatHistory loot-link SQLite (200 fights / 2k drops, batched): {:.3} ms (matched={})",
            elapsed_ms, total_matched
        );
    }

    // ------------------------------------------------------------------
    // 7. QuestPanel (expired timer) & LootPanel idle repaint delay
    // ------------------------------------------------------------------
    {
        let mut quest_panel = QuestPanel::new(PathBuf::new());
        quest_panel.bench_seed_expired_quest();
        let ctx = egui::Context::default();
        let mut sprites = SpriteRenderer::new();
        let mission_view = MissionView::default();
        let mut quest_repaint = Duration::MAX;
        for _ in 0..5 {
            let out = ctx.run(make_raw_input(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut image_clip = crate::image_clip::ImageClipController::default();
                    let mut pctx = PanelContext {
                        sprite_renderer: &mut sprites,
                        access_token: &None,
                        token_captured_at: None,
                        labels: &labels,
                        loot_database: None,
                        combat_database: None,
                        account_data: &account_data,
                        account_epoch: 1,
                        data_revs: crate::panels::DataRevisions { combat: 1, loot: 1 },
                        shadcn: &shadcn,
                        client_launch_unix: 0,
                        account_verified: true,
                        mission_view: &mission_view,
                        live_char_id: Some(1),
                        api_refresh_allowed: false,
                        image_clip: &mut image_clip,
                        clip: None,
                    };
                    let _ = quest_panel.show(ui, &mut pctx);
                });
            });
            quest_repaint = out
                .viewport_output
                .values()
                .map(|v| v.repaint_delay)
                .min()
                .unwrap_or(Duration::MAX);
        }

        let loot_db = LootDatabase::open_in_memory().expect("loot db");
        let combat_db = CombatDatabase::open_in_memory().expect("combat db");
        let mut loot_panel = LootPanel::new_with_settings(&LootSettings::default());
        let ctx2 = egui::Context::default();
        let mut loot_repaint = Duration::MAX;
        for _ in 0..5 {
            let out = ctx2.run(make_raw_input(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut image_clip = crate::image_clip::ImageClipController::default();
                    let mut pctx = PanelContext {
                        sprite_renderer: &mut sprites,
                        access_token: &None,
                        token_captured_at: None,
                        labels: &labels,
                        loot_database: Some(&loot_db),
                        combat_database: Some(&combat_db),
                        account_data: &account_data,
                        account_epoch: 1,
                        data_revs: crate::panels::DataRevisions { combat: 1, loot: 1 },
                        shadcn: &shadcn,
                        client_launch_unix: 0,
                        account_verified: true,
                        mission_view: &mission_view,
                        live_char_id: Some(1),
                        api_refresh_allowed: false,
                        image_clip: &mut image_clip,
                        clip: None,
                    };
                    let _ = loot_panel.show(ui, &mut pctx);
                });
            });
            loot_repaint = out
                .viewport_output
                .values()
                .map(|v| v.repaint_delay)
                .min()
                .unwrap_or(Duration::MAX);
        }
        println!(
            "[BENCH 145-7] Idle repaint delays: QuestPanel(expired)={:?}, LootPanel(idle)={:?}",
            quest_repaint, loot_repaint
        );
    }
}
