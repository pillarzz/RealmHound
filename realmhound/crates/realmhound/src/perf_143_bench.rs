//! Headless `--release` benchmark harness for issue #143 (gameplay CPU/FPS overhead).
//!
//! Run in release mode to measure baseline and post-optimization numbers:
//! ```text
//! cargo test -p RealmHound --release perf_143_benchmark -- --ignored --nocapture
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
        data.characters.characters.push(ch);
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
    data.regular_vault = storage.clone();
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
fn perf_143_benchmark() {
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
                    let mut pctx = PanelContext {
                        sprite_renderer: &mut sprites,
                        access_token: &None,
                        token_captured_at: None,
                        labels: &labels,
                        loot_database: None,
                        combat_database: None,
                        account_data: &account_data,
                        account_epoch: 1,
                        shadcn: &shadcn,
                        client_launch_unix: 0,
                        account_verified: true,
                        mission_view: &mission_view,
                        live_char_id: Some(1),
                        api_refresh_allowed: false,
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
                    let mut pctx = PanelContext {
                        sprite_renderer: &mut sprites,
                        access_token: &None,
                        token_captured_at: None,
                        labels: &labels,
                        loot_database: None,
                        combat_database: None,
                        account_data: &account_data,
                        account_epoch: 1,
                        shadcn: &shadcn,
                        client_launch_unix: 0,
                        account_verified: true,
                        mission_view: &mission_view,
                        live_char_id: Some(1),
                        api_refresh_allowed: false,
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
