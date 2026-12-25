//! Headless performance & memory benchmark harness for the Treasury tab.
//!
//! Run in release mode to measure baseline and post-optimization numbers:
//! ```text
//! cargo test -p RealmHound --release treasury_perf_benchmark -- --ignored --nocapture
//! ```

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;
use realmhound_core::assets::get_asset_manager;
use realmhound_core::vault::{
    AccountData, CachedCharacter, CachedPet, CachedPetItem, CharacterCache, CharacterItem,
    LiveVaultData, LiveVaultItem, LiveVaultStorage,
};

use crate::panels::treasury::{TreasuryPanel, TreasurySortMode};
use crate::panels::{Panel, PanelContext};
use crate::processing::MissionView;
use crate::rendering::SpriteRenderer;
use crate::shadcn_ui::Shadcn;

/// Read current process Resident Set Size (RSS) in MiB on Linux.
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

fn percentile(sorted: &[f64], pct: usize) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = (sorted.len() * pct / 100).min(sorted.len() - 1);
    sorted[idx]
}

struct FrameMetrics {
    show_ms: f64,
    tessellate_ms: f64,
    total_ms: f64,
    shapes: usize,
    draw_calls: usize,
    vertices: usize,
    triangles: usize,
    new_textures: usize,
    new_texture_bytes: usize,
}

fn run_frame(
    ctx: &egui::Context,
    panel: &mut TreasuryPanel,
    sprite_renderer: &mut SpriteRenderer,
    account_data: &AccountData,
    labels: &HashMap<i32, String>,
    mission_view: &MissionView,
    shadcn: &Shadcn,
    raw_input: egui::RawInput,
    seen_textures: &mut HashSet<egui::TextureId>,
) -> FrameMetrics {
    let t0 = Instant::now();
    let mut show_ms = 0.0;

    let full_output = ctx.run(raw_input, |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            let mut image_clip = crate::image_clip::ImageClipController::default();
            let mut panel_ctx = PanelContext {
                sprite_renderer,
                access_token: &None,
                token_captured_at: None,
                labels,
                loot_database: None,
                combat_database: None,
                account_data,
                account_epoch: 1,
                data_revs: crate::panels::DataRevisions { combat: 1, loot: 1 },
                shadcn,
                client_launch_unix: 0,
                account_verified: true,
                mission_view,
                live_char_id: None,
                api_refresh_allowed: false,
                image_clip: &mut image_clip,
                clip: None,
            };
            let s0 = Instant::now();
            let _ = panel.show(ui, &mut panel_ctx);
            show_ms = s0.elapsed().as_secs_f64() * 1000.0;
        });
    });

    let shapes = full_output.shapes.len();
    let mut new_textures = 0usize;
    let mut new_texture_bytes = 0usize;
    for (tex_id, delta) in &full_output.textures_delta.set {
        if seen_textures.insert(*tex_id) {
            new_textures += 1;
        }
        let [w, h] = delta.image.size();
        new_texture_bytes += w * h * 4;
    }

    let t_tess = Instant::now();
    let clipped = ctx.tessellate(full_output.shapes, full_output.pixels_per_point);
    let tessellate_ms = t_tess.elapsed().as_secs_f64() * 1000.0;
    let total_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let mut draw_calls = 0usize;
    let mut vertices = 0usize;
    let mut triangles = 0usize;
    for prim in &clipped {
        if let egui::epaint::Primitive::Mesh(mesh) = &prim.primitive {
            draw_calls += 1;
            vertices += mesh.vertices.len();
            triangles += mesh.indices.len() / 3;
        }
    }

    FrameMetrics {
        show_ms,
        tessellate_ms,
        total_ms,
        shapes,
        draw_calls,
        vertices,
        triangles,
        new_textures,
        new_texture_bytes,
    }
}

fn base_input(time: f64) -> egui::RawInput {
    egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1280.0, 800.0),
        )),
        time: Some(time),
        ..Default::default()
    }
}

/// Deterministic LCG for reproducible synthetic veteran account data.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 16
    }
    fn index(&mut self, len: usize) -> usize {
        (self.next() as usize) % len
    }
}

fn make_vault_item(rng: &mut Rng, pool: &[i32], enchant_pct: usize) -> LiveVaultItem {
    let item_id = pool[rng.index(pool.len())];
    if rng.index(100) < enchant_pct {
        let count = 1 + rng.index(4);
        let enchants: Vec<u16> = (0..count).map(|i| 100 + i as u16).collect();
        LiveVaultItem::with_enchants(item_id, enchants)
    } else {
        LiveVaultItem::new(item_id)
    }
}

fn make_char_item(rng: &mut Rng, pool: &[i32], enchant_pct: usize) -> CharacterItem {
    let item_id = pool[rng.index(pool.len())];
    if rng.index(100) < enchant_pct {
        let count = 1 + rng.index(4);
        let enchants: Vec<u16> = (0..count).map(|i| 100 + i as u16).collect();
        CharacterItem::with_enchants(item_id, enchants)
    } else {
        CharacterItem::new(item_id)
    }
}

fn collect_real_item_pool(target: usize) -> Vec<i32> {
    let am = get_asset_manager();
    let categorizer = am.build_categorizer();
    let mut ids: Vec<i32> = Vec::with_capacity(target);
    if let Some(cz) = categorizer {
        for id in 0x0001..0xA000 {
            let (cat, _) = cz.get(id);
            if cat != realmhound_core::assets::ItemCategory::Other
                && am.get_object_sprite(id).is_some()
            {
                ids.push(id);
                if ids.len() >= target {
                    break;
                }
            }
        }
    }
    if ids.is_empty() {
        ids = (0x0A00..0x0A00 + target as i32).collect();
    }
    ids
}

fn build_synthetic_veteran_account(pool: &[i32]) -> (AccountData, LiveVaultData, CharacterCache) {
    let mut rng = Rng(0xDEAD_BEEF_CAFE_BABE);

    let fill_vault =
        |rng: &mut Rng, v: &mut LiveVaultStorage, vault_n, gift_n, mat_n, pot_n, spoils_n| {
            v.vault_items = (0..vault_n)
                .map(|_| make_vault_item(rng, pool, 30))
                .collect();
            v.gift_items = (0..gift_n)
                .map(|_| make_vault_item(rng, pool, 20))
                .collect();
            v.material_items = (0..mat_n).map(|_| make_vault_item(rng, pool, 0)).collect();
            v.potion_items = (0..pot_n).map(|_| make_vault_item(rng, pool, 0)).collect();
            v.spoils_items = (0..spoils_n)
                .map(|_| make_vault_item(rng, pool, 25))
                .collect();
        };

    let mut regular_vault = LiveVaultStorage::new();
    fill_vault(&mut rng, &mut regular_vault, 1600, 2000, 320, 160, 240);

    let mut seasonal_vault = LiveVaultStorage::new();
    fill_vault(&mut rng, &mut seasonal_vault, 400, 500, 160, 80, 0);

    let live_vault = LiveVaultData {
        regular: Arc::new(regular_vault.clone()),
        seasonal: Arc::new(seasonal_vault.clone()),
    };

    let mut characters = CharacterCache::default();
    for idx in 0..40 {
        let seasonal = idx < 10;
        let char_id = 1000 + idx;
        let mut c: CachedCharacter = serde_json::from_str(&format!(
            r#"{{"char_id":{},"class_id":{},"level":20,"fame":{},"skin":0,"seasonal":{},"has_backpack":true,"equipment":[],"inventory":[],"backpack":[],"backpack_ext":[],"belt":[],"stats":{{"max_hp":800,"max_mp":300,"attack":60,"defense":40,"speed":60,"dexterity":60,"vitality":50,"wisdom":50}},"maxed_count":8}}"#,
            char_id,
            782 + (idx % 18),
            5000 + idx * 100,
            seasonal
        ))
        .expect("synthetic CachedCharacter");
        c.has_extender = true;
        c.equipment = (0..4).map(|_| make_char_item(&mut rng, pool, 40)).collect();
        c.inventory = (0..8).map(|_| make_char_item(&mut rng, pool, 25)).collect();
        c.backpack = (0..8).map(|_| make_char_item(&mut rng, pool, 20)).collect();
        c.backpack_ext = (0..8).map(|_| make_char_item(&mut rng, pool, 15)).collect();
        c.belt = (0..3).map(|_| make_char_item(&mut rng, pool, 0)).collect();
        characters.characters.push(c);
    }

    for idx in 0..15 {
        let pet = CachedPet {
            name: format!("BenchPet{}", idx),
            skin: 0,
            pet_type: 0,
            instance_id: 5000 + idx,
            max_ability_power: 100,
            rarity: 4,
            inventory_slots: 4,
            inventory: (0..4)
                .map(|_| {
                    let it = make_char_item(&mut rng, pool, 20);
                    CachedPetItem {
                        item_id: it.item_id,
                        unique_id: None,
                        stack_count: 1,
                    }
                })
                .collect(),
            abilities: Vec::new(),
            identity_from_api: true,
        };
        if idx < 5 {
            characters.seasonal_pets.insert(pet.instance_id, pet);
        } else {
            characters.regular_pets.insert(pet.instance_id, pet);
        }
    }

    let mut account_data = AccountData::default();
    account_data.regular_vault = Arc::new(regular_vault);
    account_data.seasonal_vault = Arc::new(seasonal_vault);
    account_data.characters = Arc::new(characters.clone());

    (account_data, live_vault, characters)
}

#[test]
#[ignore]
fn treasury_perf_benchmark() {
    let _guard = crate::test_support::asset_manager_guard();
    let rss_start = rss_mib();

    // Load local extracted RotMG assets if available.
    let assets_dir = dirs::data_local_dir()
        .map(|d| d.join("RealmHound").join("assets"))
        .filter(|p| p.join("ObjectID.list").exists());

    let am = get_asset_manager();
    if let Some(ref dir) = assets_dir {
        am.set_assets_dir(dir);
        let loaded = am.try_load();
        println!("[BENCH] Real assets loaded={loaded} from {}", dir.display());
    } else {
        println!("[BENCH] No local assets found; running with synthetic item IDs");
    }

    let ctx = egui::Context::default();
    let mut sprite_renderer = SpriteRenderer::new();
    let mut seen_textures: HashSet<egui::TextureId> = HashSet::new();

    // Load sprite atlases synchronously for the benchmark.
    let t_atlas = Instant::now();
    sprite_renderer.start_atlas_loading();
    let deadline = Instant::now() + Duration::from_secs(15);
    while !sprite_renderer.poll_atlas_loading(&ctx) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let atlas_ms = t_atlas.elapsed().as_secs_f64() * 1000.0;
    let rss_after_atlas = rss_mib();

    // Capture atlas texture uploads by running one empty frame.
    let init_out = ctx.run(base_input(0.0), |_| {});
    let mut atlas_tex_count = 0usize;
    let mut atlas_tex_bytes = 0usize;
    for (tex_id, delta) in &init_out.textures_delta.set {
        seen_textures.insert(*tex_id);
        let [w, h] = delta.image.size();
        if w >= 256 && h >= 256 {
            atlas_tex_count += 1;
            atlas_tex_bytes += w * h * 4;
        }
    }

    let pool = collect_real_item_pool(1200);
    let (account_data, live_vault, characters) = build_synthetic_veteran_account(&pool);
    let account_arc = Arc::new(account_data);

    let mut panel = TreasuryPanel::new();
    panel.set_account_data(Arc::clone(&account_arc));

    let labels: HashMap<i32, String> = HashMap::new();
    let mission_view = MissionView::default();
    let shadcn = Shadcn::default();

    let mut time = 0.1;

    // 1. Cold first frame
    let cold = run_frame(
        &ctx,
        &mut panel,
        &mut sprite_renderer,
        &account_arc,
        &labels,
        &mission_view,
        &shadcn,
        base_input(time),
        &mut seen_textures,
    );
    time += 0.016;

    // 2. Steady-state (30 frames at top of Treasury)
    let mut show_samples = Vec::with_capacity(30);
    let mut tess_samples = Vec::with_capacity(30);
    let mut total_samples = Vec::with_capacity(30);
    let mut steady_dc = 0usize;
    let mut steady_shapes = 0usize;
    let mut steady_verts = 0usize;
    let mut steady_tris = 0usize;
    for _ in 0..30 {
        let m = run_frame(
            &ctx,
            &mut panel,
            &mut sprite_renderer,
            &account_arc,
            &labels,
            &mission_view,
            &shadcn,
            base_input(time),
            &mut seen_textures,
        );
        time += 0.016;
        show_samples.push(m.show_ms);
        tess_samples.push(m.tessellate_ms);
        total_samples.push(m.total_ms);
        steady_dc = m.draw_calls;
        steady_shapes = m.shapes;
        steady_verts = m.vertices;
        steady_tris = m.triangles;
    }
    show_samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    tess_samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    total_samples.sort_by(|a, b| a.partial_cmp(b).unwrap());

    // 3. Scroll sweep through body (15 mouse-wheel steps at x=640, y=500)
    let mut sweep_total_ms = 0.0;
    let mut sweep_max_ms = 0.0_f64;
    let mut sweep_peak_dc = 0usize;
    let mut sweep_new_tex = cold.new_textures;
    let mut sweep_new_tex_bytes = cold.new_texture_bytes;
    for _ in 0..15 {
        let mut input = base_input(time);
        input
            .events
            .push(egui::Event::PointerMoved(egui::pos2(640.0, 500.0)));
        input.events.push(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -450.0),
            modifiers: egui::Modifiers::NONE,
        });
        let m = run_frame(
            &ctx,
            &mut panel,
            &mut sprite_renderer,
            &account_arc,
            &labels,
            &mission_view,
            &shadcn,
            input,
            &mut seen_textures,
        );
        time += 0.016;
        sweep_total_ms += m.total_ms;
        sweep_max_ms = sweep_max_ms.max(m.total_ms);
        sweep_peak_dc = sweep_peak_dc.max(m.draw_calls);
        sweep_new_tex += m.new_textures;
        sweep_new_tex_bytes += m.new_texture_bytes;
    }

    // 4. Keystroke / filter & sort rebuild latency (20 cycles)
    let mut rebuild_samples = Vec::with_capacity(20);
    let queries = [
        "sword", "ring", "potion", "staff", "armor", "bow", "orb", "seal", "helm", "",
    ];
    for i in 0..20 {
        let q = queries[i % queries.len()];
        let t_reb = Instant::now();
        panel.bench_apply_filter_and_rebuild(
            if q.is_empty() {
                None
            } else {
                Some(q.to_string())
            },
            if i % 2 == 0 {
                TreasurySortMode::Default
            } else {
                TreasurySortMode::ByCount
            },
        );
        rebuild_samples.push(t_reb.elapsed().as_secs_f64() * 1000.0);
    }
    rebuild_samples.sort_by(|a, b| a.partial_cmp(b).unwrap());

    // 5. Snapshot sync cost via shared Arc<AccountData> (20 iters)
    let _ = (live_vault, characters);
    let t_clone = Instant::now();
    for _ in 0..20 {
        let a = std::hint::black_box(Arc::clone(&account_arc));
        panel.set_account_data(a);
    }
    let clone_mean_ms = t_clone.elapsed().as_secs_f64() * 1000.0 / 20.0;

    let rss_end = rss_mib();
    let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len().max(1) as f64;

    println!("================ TREASURY PERF BENCHMARK ================");
    println!(
        "Pool items: {} | Atlas load: {:.1} ms | Atlas GPU textures: {} ({:.1} MiB)",
        pool.len(),
        atlas_ms,
        atlas_tex_count,
        atlas_tex_bytes as f64 / (1024.0 * 1024.0)
    );
    println!("Cold frame:       total={:.2} ms (show={:.2} ms, tess={:.2} ms) | draw_calls={} | shapes={} | new_tex={}",
        cold.total_ms, cold.show_ms, cold.tessellate_ms, cold.draw_calls, cold.shapes, cold.new_textures);
    println!(
        "Steady (30f):     total mean={:.2} ms p50={:.2} ms p95={:.2} ms",
        mean(&total_samples),
        percentile(&total_samples, 50),
        percentile(&total_samples, 95)
    );
    println!(
        "  show():         mean={:.2} ms p50={:.2} ms p95={:.2} ms",
        mean(&show_samples),
        percentile(&show_samples, 50),
        percentile(&show_samples, 95)
    );
    println!(
        "  tessellate():   mean={:.2} ms p50={:.2} ms p95={:.2} ms",
        mean(&tess_samples),
        percentile(&tess_samples, 50),
        percentile(&tess_samples, 95)
    );
    println!(
        "  geometry:       draw_calls={} | shapes={} | verts={} | tris={}",
        steady_dc, steady_shapes, steady_verts, steady_tris
    );
    println!(
        "Scroll sweep(15): total={:.2} ms | max_frame={:.2} ms | peak_draw_calls={}",
        sweep_total_ms, sweep_max_ms, sweep_peak_dc
    );
    println!(
        "  textures baked: count={} | pixel_bytes={:.2} MiB",
        sweep_new_tex,
        sweep_new_tex_bytes as f64 / (1024.0 * 1024.0)
    );
    println!(
        "Filter rebuild:   mean={:.2} ms | p95={:.2} ms | max={:.2} ms",
        mean(&rebuild_samples),
        percentile(&rebuild_samples, 95),
        *rebuild_samples.last().unwrap_or(&0.0)
    );
    println!("Clone cost(A+V+C): mean={:.3} ms", clone_mean_ms);
    println!(
        "RSS (MiB):        start={:.1} | after_atlas={:.1} | end={:.1}",
        rss_start, rss_after_atlas, rss_end
    );
    println!("=========================================================");
}
