//! Headless performance & memory benchmark for Issue #146:
//! cold-start `AssetManager` load, `AssetManager` single/multi-thread lookup
//! throughput, `SpriteRenderer` overlay load & GL texture count, and sprite
//! atlas decode latency & RSS.
//!
//! Run in release mode:
//! ```text
//! cargo test -p RealmHound --release issue_146_perf_benchmark -- --ignored --nocapture
//! ```

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;
use realmhound_core::assets::{get_asset_manager, AssetManager};

use crate::rendering::{EmbeddedIcon, ModIconBase, ModTierIcon, SpriteRenderer};

fn rss_mib() -> f64 {
    #[cfg(target_os = "linux")]
    {
        if let Ok(statm) = std::fs::read_to_string("/proc/self/statm") {
            if let Some(rss_pages) = statm.split_whitespace().nth(1) {
                if let Ok(pages) = rss_pages.parse::<u64>() {
                    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
                    return (pages * page_size) as f64 / (1024.0 * 1024.0);
                }
            }
        }
    }
    0.0
}

fn find_real_assets_dir() -> Option<std::path::PathBuf> {
    dirs::data_local_dir()
        .map(|d| d.join("RealmHound").join("assets"))
        .filter(|p| p.join("ObjectID.list").exists())
}

fn base_input(time: f64) -> egui::RawInput {
    egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(1400.0, 900.0),
        )),
        time: Some(time),
        ..Default::default()
    }
}

#[test]
#[ignore]
fn issue_146_perf_benchmark() {
    let _guard = crate::test_support::asset_manager_guard();
    let Some(assets_dir) = find_real_assets_dir() else {
        println!("[BENCH-146] No local extracted assets found; skipping.");
        return;
    };

    println!("================================================================");
    println!("  Issue #146 Headless Performance & Memory Benchmark (--release)");
    println!("  Assets: {}", assets_dir.display());
    println!("================================================================");
    println!("RSS start: {:.1} MiB", rss_mib());

    // ------------------------------------------------------------------
    // 1. Cold-start AssetManager::try_load() on a fresh instance (2 runs)
    // ------------------------------------------------------------------
    let am_cold = AssetManager::new();
    am_cold.set_assets_dir(&assets_dir);
    let t0 = Instant::now();
    let ok = am_cold.try_load();
    let load_ms_1 = t0.elapsed().as_secs_f64() * 1000.0;
    assert!(ok, "AssetManager::try_load() failed");

    let am_warm = AssetManager::new();
    am_warm.set_assets_dir(&assets_dir);
    let t1 = Instant::now();
    let ok2 = am_warm.try_load();
    let load_ms_2 = t1.elapsed().as_secs_f64() * 1000.0;
    assert!(ok2);

    println!(
        "[1] AssetManager::try_load()  run1={:.1} ms  run2={:.1} ms  (RSS={:.1} MiB)",
        load_ms_1,
        load_ms_2,
        rss_mib()
    );

    // Seed global AssetManager for SpriteRenderer tests
    let global_am = get_asset_manager();
    global_am.set_assets_dir(&assets_dir);
    assert!(global_am.try_load());

    // Collect real item IDs & character sprite IDs for benchmarks
    let mut item_ids: Vec<i32> = Vec::with_capacity(500);
    let mut dyed_item_ids: Vec<i32> = Vec::with_capacity(64);
    for id in 1..60_000 {
        if let Some(obj) = am_warm.get_object(id) {
            if item_ids.len() < 500 && obj.class == "Equipment" {
                item_ids.push(id);
            }
            if dyed_item_ids.len() < 50 && am_warm.get_item_dye_info(id).is_some() {
                dyed_item_ids.push(id);
            }
            if item_ids.len() >= 500 && dyed_item_ids.len() >= 50 {
                break;
            }
        }
    }
    drop(am_cold);

    // ------------------------------------------------------------------
    // 2. AssetManager lookup throughput (1-thread + 2-thread contention)
    // ------------------------------------------------------------------
    let am_shared = Arc::new(am_warm);
    let iters = 100_000usize;

    // 2a. Single-thread is_shiny / bag_type / get_object
    let t_st = Instant::now();
    let mut sink: i64 = 0;
    for i in 0..iters {
        let id = item_ids[i % item_ids.len()];
        if am_shared.is_shiny(id) {
            sink += 1;
        }
    }
    let st_ns = t_st.elapsed().as_nanos() as f64 / iters as f64;

    // 2b. Single-thread sort-style property lookup (500 items x 200 sorts)
    //     Compare legacy get_object() vs new zero-clone with_object()
    let t_get = Instant::now();
    for _ in 0..200 {
        let mut copy = item_ids.clone();
        copy.sort_by_key(|&id| {
            am_shared
                .get_object(id)
                .map(|o| (o.feed_power, o.fame_bonus, o.is_st()))
                .unwrap_or((0, 0, false))
        });
        sink += copy[0] as i64;
    }
    let sort_get_ms = t_get.elapsed().as_secs_f64() * 1000.0;

    let t_with = Instant::now();
    for _ in 0..200 {
        let mut copy = item_ids.clone();
        copy.sort_by_key(|&id| {
            am_shared
                .with_object(id, |o| (o.feed_power, o.fame_bonus, o.is_st()))
                .unwrap_or((0, 0, false))
        });
        sink += copy[0] as i64;
    }
    let sort_with_ms = t_with.elapsed().as_secs_f64() * 1000.0;

    // 2c. 2-thread concurrent lookup contention (2 x 100,000 lookups)
    let t_mt = Instant::now();
    std::thread::scope(|s| {
        for tid in 0..2 {
            let am_ref = Arc::clone(&am_shared);
            let ids = &item_ids;
            s.spawn(move || {
                let mut local: i64 = 0;
                for i in 0..iters {
                    let id = ids[(i + tid * 17) % ids.len()];
                    if am_ref.is_shiny(id) {
                        local += 1;
                    }
                }
                std::hint::black_box(local);
            });
        }
    });
    let mt_ns = t_mt.elapsed().as_nanos() as f64 / (2 * iters) as f64;
    std::hint::black_box(sink);

    println!(
        "[2] AssetManager lookups: 1T={:.1} ns/op  2T-contended={:.1} ns/op  200x500-sort get_object={:.2} ms / with_object={:.2} ms",
        st_ns, mt_ns, sort_get_ms, sort_with_ms
    );

    // ------------------------------------------------------------------
    // 3. Frame-1 SpriteRenderer::load_overlay_sprites() & GL textures
    // ------------------------------------------------------------------
    let ctx = egui::Context::default();
    let mut renderer = SpriteRenderer::new();
    let mut seen_textures: HashSet<egui::TextureId> = HashSet::new();

    let t_ov = Instant::now();
    let mut overlay_ms = 0.0;
    let out1 = ctx.run(base_input(0.0), |ctx| {
        let s0 = Instant::now();
        renderer.load_overlay_sprites(ctx);
        overlay_ms = s0.elapsed().as_secs_f64() * 1000.0;
    });
    let frame1_ms = t_ov.elapsed().as_secs_f64() * 1000.0;
    let mut frame1_tex = 0usize;
    let mut frame1_tex_bytes = 0usize;
    for (tid, delta) in &out1.textures_delta.set {
        if seen_textures.insert(*tid) {
            frame1_tex += 1;
        }
        let [w, h] = delta.image.size();
        frame1_tex_bytes += w * h * 4;
    }

    println!(
        "[3] Frame-1 load_overlay_sprites(): {:.2} ms (frame={:.2} ms), new GL textures={}, upload={:.1} KiB",
        overlay_ms,
        frame1_ms,
        frame1_tex,
        frame1_tex_bytes as f64 / 1024.0
    );

    // ------------------------------------------------------------------
    // 4. Sprite atlas background decode latency & RSS
    // ------------------------------------------------------------------
    let rss_before_atlas = rss_mib();
    let t_atlas = Instant::now();
    renderer.start_atlas_loading();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !renderer.poll_atlas_loading(&ctx) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    let atlas_ms = t_atlas.elapsed().as_secs_f64() * 1000.0;
    let rss_after_atlas = rss_mib();

    // Draw realistic UI mix: 10 embedded icons, 4 modifier icons, 50 dyed items, 40 dyed players.
    // Because `characters_masks` is lazy-loaded on first dyed-character request,
    // pump `poll_atlas_loading` and re-draw until all 40 dyed characters actually
    // render, then count total unique GL textures.
    let mut time = 0.1;
    let mut session_new_tex = 0usize;
    let mut drawn_items;
    let mut drawn_chars;
    let draw_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        renderer.poll_atlas_loading(&ctx);
        drawn_items = 0;
        drawn_chars = 0;
        let out = ctx.run(base_input(time), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let mut y = 0.0f32;
                for &icon in EmbeddedIcon::ALL.iter().take(10) {
                    let rect =
                        egui::Rect::from_min_size(egui::pos2(0.0, y), egui::vec2(16.0, 16.0));
                    renderer.draw_embedded_icon(ui, icon, rect);
                    y += 18.0;
                }
                for &base in ModIconBase::ALL.iter().take(4) {
                    if let Some(m) = ModTierIcon::new(base, 2) {
                        let rect =
                            egui::Rect::from_min_size(egui::pos2(24.0, y), egui::vec2(20.0, 20.0));
                        renderer.draw_modifier_icon(ui, m, rect);
                        y += 22.0;
                    }
                }
                for (idx, &item_id) in dyed_item_ids.iter().enumerate() {
                    let rect = egui::Rect::from_min_size(
                        egui::pos2(60.0 + (idx % 10) as f32 * 40.0, (idx / 10) as f32 * 40.0),
                        egui::vec2(36.0, 36.0),
                    );
                    if renderer.draw_outlined_sprite_in_rect(ui, item_id, rect) {
                        drawn_items += 1;
                    }
                }
                // Draw 40 distinct dyed players (Wizard class 0x030e = 782)
                for idx in 0..40u32 {
                    let rect = egui::Rect::from_min_size(
                        egui::pos2(500.0 + (idx % 10) as f32 * 36.0, (idx / 10) as f32 * 36.0),
                        egui::vec2(32.0, 32.0),
                    );
                    if renderer.draw_dyed_outlined_character_sprite(
                        ui,
                        782,
                        rect,
                        0,
                        0x0100_0000 | (idx * 0x050307 & 0x00ff_ffff),
                        0,
                    ) {
                        drawn_chars += 1;
                    }
                }
            });
        });
        for (tid, _) in &out.textures_delta.set {
            if seen_textures.insert(*tid) {
                session_new_tex += 1;
            }
        }
        time += 0.016;
        if drawn_chars == 40 || Instant::now() >= draw_deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        drawn_items,
        dyed_item_ids.len(),
        "all dyed items must render"
    );
    assert_eq!(drawn_chars, 40, "all 40 dyed characters must render");

    renderer.evict_all_cpu_atlases_for_bench();
    let rss_after_evict = rss_mib();

    println!(
        "[4] Atlas decode ready: {:.1} ms  RSS before={:.1} MiB -> after={:.1} MiB (+{:.1} MiB) -> idle_evicted={:.1} MiB",
        atlas_ms,
        rss_before_atlas,
        rss_after_atlas,
        rss_after_atlas - rss_before_atlas,
        rss_after_evict
    );
    println!(
        "[5] Active session GL textures: frame1={} + session_draw={} => total={} unique GL textures",
        frame1_tex,
        session_new_tex,
        seen_textures.len()
    );
    println!("================================================================");
}
