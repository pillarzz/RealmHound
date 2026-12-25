//! Rebuildable 1-row-per-card projection (`history_cards`), trigram full-text
//! search (`history_cards_fts`), and `known_players` autocomplete lookup.

use super::*;

pub const FLAG_FLAWLESS: i64 = 1 << 0;
pub const FLAG_LONE_FIGHTER: i64 = 1 << 1;
pub const FLAG_LAST_HERO: i64 = 1 << 2;
pub const FLAG_MOST_DAMAGE_TAKEN: i64 = 1 << 3;
pub const FLAG_LEISURELY: i64 = 1 << 4;
pub const FLAG_PETLESS: i64 = 1 << 5;
pub const FLAG_SPECTRAL_HM: i64 = 1 << 6;
pub const FLAG_SHATTERS_HM: i64 = 1 << 7;

/// Keyset cursor for `history_cards` pagination (`ended_at DESC, started_at DESC, card_id DESC`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FightCardCursor {
    pub ended_at: i64,
    pub started_at: i64,
    pub card_id: i64,
}

pub(super) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS history_cards (
        card_id             INTEGER PRIMARY KEY,
        card_key            TEXT NOT NULL UNIQUE,
        is_encounter        INTEGER NOT NULL,
        fight_id            INTEGER,
        run_id              TEXT,
        started_at          INTEGER NOT NULL,
        ended_at            INTEGER NOT NULL,
        dungeon             TEXT NOT NULL,
        encounter_id        TEXT,
        boss_object_type    INTEGER NOT NULL,
        display_object_type INTEGER NOT NULL,
        boss_name           TEXT NOT NULL,
        boss_max_hp         INTEGER NOT NULL,
        boss_start_hp       INTEGER NOT NULL,
        boss_group_mask     INTEGER NOT NULL DEFAULT 0,
        local_char_id       INTEGER NOT NULL,
        local_object_type   INTEGER,
        local_skin_id       INTEGER NOT NULL DEFAULT 0,
        local_tex1          INTEGER NOT NULL DEFAULT 0,
        local_tex2          INTEGER NOT NULL DEFAULT 0,
        local_died          INTEGER NOT NULL DEFAULT 0,
        killed              INTEGER NOT NULL,
        participant_count   INTEGER NOT NULL,
        phase_count         INTEGER NOT NULL,
        local_close_calls   INTEGER NOT NULL DEFAULT 0,
        flags               INTEGER NOT NULL DEFAULT 0,
        map_seed            INTEGER NOT NULL DEFAULT 0,
        killed_bosses       TEXT NOT NULL DEFAULT '[]',
        search_text         TEXT NOT NULL DEFAULT ''
    );
    CREATE INDEX IF NOT EXISTS idx_cards_recent
        ON history_cards(ended_at DESC, started_at DESC, card_id DESC);
    CREATE INDEX IF NOT EXISTS idx_cards_dungeon_recent
        ON history_cards(dungeon, ended_at DESC, started_at DESC, card_id DESC);
    CREATE INDEX IF NOT EXISTS idx_cards_char_recent
        ON history_cards(local_char_id, ended_at DESC, started_at DESC, card_id DESC);
    CREATE INDEX IF NOT EXISTS idx_cards_boss_recent
        ON history_cards(boss_object_type, ended_at DESC, started_at DESC, card_id DESC);
    CREATE INDEX IF NOT EXISTS idx_cards_pcount_recent
        ON history_cards(participant_count, ended_at DESC, started_at DESC, card_id DESC);
    CREATE INDEX IF NOT EXISTS idx_cards_close_calls
        ON history_cards(ended_at DESC, started_at DESC, card_id DESC)
        WHERE local_close_calls > 0;
    CREATE INDEX IF NOT EXISTS idx_cards_awards
        ON history_cards(ended_at DESC, started_at DESC, card_id DESC)
        WHERE (flags & 14) != 0;

    CREATE VIRTUAL TABLE IF NOT EXISTS history_cards_fts USING fts5(
        dungeon,
        boss_name,
        search_text,
        content='history_cards',
        content_rowid='card_id',
        tokenize='trigram'
    );

    CREATE TRIGGER IF NOT EXISTS history_cards_fts_ai AFTER INSERT ON history_cards BEGIN
        INSERT INTO history_cards_fts(rowid, dungeon, boss_name, search_text)
        VALUES (new.card_id, new.dungeon, new.boss_name, new.search_text);
    END;
    CREATE TRIGGER IF NOT EXISTS history_cards_fts_ad AFTER DELETE ON history_cards BEGIN
        INSERT INTO history_cards_fts(history_cards_fts, rowid, dungeon, boss_name, search_text)
        VALUES ('delete', old.card_id, old.dungeon, old.boss_name, old.search_text);
    END;
    CREATE TRIGGER IF NOT EXISTS history_cards_fts_au AFTER UPDATE ON history_cards BEGIN
        INSERT INTO history_cards_fts(history_cards_fts, rowid, dungeon, boss_name, search_text)
        VALUES ('delete', old.card_id, old.dungeon, old.boss_name, old.search_text);
        INSERT INTO history_cards_fts(rowid, dungeon, boss_name, search_text)
        VALUES (new.card_id, new.dungeon, new.boss_name, new.search_text);
    END;

    CREATE TABLE IF NOT EXISTS known_players (
        name          TEXT PRIMARY KEY COLLATE NOCASE,
        sprite_id     INTEGER NOT NULL,
        tex1          INTEGER NOT NULL DEFAULT 0,
        tex2          INTEGER NOT NULL DEFAULT 0,
        last_ended_at INTEGER NOT NULL,
        last_fight_id INTEGER NOT NULL
    ) WITHOUT ROWID;

    CREATE TABLE IF NOT EXISTS pending_history_cards (
        card_key TEXT PRIMARY KEY
    );

    CREATE TRIGGER IF NOT EXISTS queue_history_card_insert AFTER INSERT ON fights BEGIN
        INSERT INTO pending_history_cards(card_key)
        VALUES (CASE WHEN NEW.encounter_run_id IS NULL THEN 'S' || NEW.id
                     ELSE 'E' || NEW.encounter_run_id END)
        ON CONFLICT(card_key) DO NOTHING;
    END;
    CREATE TRIGGER IF NOT EXISTS queue_history_card_update AFTER UPDATE ON fights BEGIN
        INSERT INTO pending_history_cards(card_key)
        VALUES (CASE WHEN OLD.encounter_run_id IS NULL THEN 'S' || OLD.id
                     ELSE 'E' || OLD.encounter_run_id END)
        ON CONFLICT(card_key) DO NOTHING;
        INSERT INTO pending_history_cards(card_key)
        SELECT CASE WHEN NEW.encounter_run_id IS NULL THEN 'S' || NEW.id
                    ELSE 'E' || NEW.encounter_run_id END
        WHERE NEW.encounter_run_id IS NOT OLD.encounter_run_id
        ON CONFLICT(card_key) DO NOTHING;
    END;
    CREATE TRIGGER IF NOT EXISTS queue_history_card_delete AFTER DELETE ON fights BEGIN
        INSERT INTO pending_history_cards(card_key)
        VALUES (CASE WHEN OLD.encounter_run_id IS NULL THEN 'S' || OLD.id
                     ELSE 'E' || OLD.encounter_run_id END)
        ON CONFLICT(card_key) DO NOTHING;
    END;
    CREATE TRIGGER IF NOT EXISTS queue_history_card_participant_update
    AFTER UPDATE ON fight_participants BEGIN
        INSERT INTO pending_history_cards(card_key)
        SELECT CASE WHEN encounter_run_id IS NULL THEN 'S' || id
                    ELSE 'E' || encounter_run_id END
        FROM fights WHERE id = NEW.fight_id
        ON CONFLICT(card_key) DO NOTHING;
    END;
    CREATE TRIGGER IF NOT EXISTS queue_history_card_participant_delete
    AFTER DELETE ON fight_participants BEGIN
        INSERT INTO pending_history_cards(card_key)
        SELECT CASE WHEN encounter_run_id IS NULL THEN 'S' || id
                    ELSE 'E' || encounter_run_id END
        FROM fights WHERE id = OLD.fight_id
        ON CONFLICT(card_key) DO NOTHING;
    END;
    CREATE TRIGGER IF NOT EXISTS queue_history_card_run_update
    AFTER UPDATE ON encounter_runs BEGIN
        INSERT INTO pending_history_cards(card_key)
        VALUES ('E' || NEW.run_id)
        ON CONFLICT(card_key) DO NOTHING;
    END;
    CREATE TRIGGER IF NOT EXISTS queue_history_card_run_delete
    AFTER DELETE ON encounter_runs BEGIN
        INSERT INTO pending_history_cards(card_key)
        VALUES ('E' || OLD.run_id)
        ON CONFLICT(card_key) DO NOTHING;
    END;
";

pub(super) fn fts_trigram_query(raw: &str) -> String {
    let escaped = raw.replace('"', "\"\"");
    format!("\"{escaped}\"")
}

fn summary_flags(s: &FightSummary) -> i64 {
    let mut flags = 0i64;
    if s.flawless {
        flags |= FLAG_FLAWLESS;
    }
    if s.lone_fighter {
        flags |= FLAG_LONE_FIGHTER;
    }
    if s.last_hero_standing {
        flags |= FLAG_LAST_HERO;
    }
    if s.most_damage_taken {
        flags |= FLAG_MOST_DAMAGE_TAKEN;
    }
    if s.leisurely {
        flags |= FLAG_LEISURELY;
    }
    if s.petless {
        flags |= FLAG_PETLESS;
    }
    if s.spectral_hm {
        flags |= FLAG_SPECTRAL_HM;
    }
    if s.shatters_hm {
        flags |= FLAG_SHATTERS_HM;
    }
    flags
}

fn append_unique_token(parts: &mut Vec<String>, text: &str) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    if !parts.iter().any(|p| p.eq_ignore_ascii_case(trimmed)) {
        parts.push(trimmed.to_string());
    }
}

impl CombatDatabase {
    /// Whether the `history_cards` projection has completed its initial backfill.
    pub fn history_cards_ready(&self) -> SqlResult<bool> {
        let has_table: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='history_cards')",
            [],
            |r| r.get(0),
        )?;
        if !has_table {
            return Ok(false);
        }
        let has_repairs: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='historical_repairs')",
            [],
            |r| r.get(0),
        )?;
        if !has_repairs {
            return Ok(false);
        }
        self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM historical_repairs
                 WHERE repair_id = 'history-cards-v1' AND complete = 1)",
            [],
            |r| r.get(0),
        )
    }

    /// Delete one card row (and via trigger, its FTS5 entry) by card key.
    pub(super) fn delete_history_card_by_key(&self, card_key: &str) -> SqlResult<()> {
        self.conn.execute(
            "DELETE FROM history_cards WHERE card_key = ?1",
            params![card_key],
        )?;
        self.conn.execute(
            "DELETE FROM pending_history_cards WHERE card_key = ?1",
            params![card_key],
        )?;
        Ok(())
    }

    /// Recompute and upsert one card in `history_cards` (plus `known_players`).
    /// Deletes the card row if the underlying fight/run no longer exists.
    pub(super) fn rebuild_history_card(&self, card_key: &str) -> SqlResult<bool> {
        let empty_query = FightQuery::default();
        let variants = HashMap::new();
        let (mut summary, group_mask, fight_ids, mut search_parts) = if let Some(id_str) =
            card_key.strip_prefix('S')
        {
            let Ok(fight_id) = id_str.parse::<i64>() else {
                self.delete_history_card_by_key(card_key)?;
                return Ok(false);
            };
            let mut rows =
                self.standalone_summaries(&empty_query, 1, Some(&[fight_id]), &variants)?;
            let Some(summary) = rows.pop() else {
                self.delete_history_card_by_key(card_key)?;
                return Ok(false);
            };
            let group: Option<String> = self
                .conn
                .query_row(
                    "SELECT boss_group FROM fights WHERE id = ?1",
                    params![fight_id],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            let mask = crate::assets::BossGroup::mask_from_keys(group.as_deref()) as i64;
            let mut parts = Vec::new();
            append_unique_token(&mut parts, &summary.dungeon);
            append_unique_token(&mut parts, &summary.boss_name);
            (summary, mask, vec![fight_id], parts)
        } else if let Some(run_id) = card_key.strip_prefix('E') {
            let mut rows =
                self.encounter_summaries(&empty_query, 1, Some(&[run_id.to_string()]), &variants)?;
            let Some(summary) = rows.pop() else {
                self.delete_history_card_by_key(card_key)?;
                return Ok(false);
            };
            let mut stmt = self.conn.prepare(
                "SELECT id, boss_group, boss_name, dungeon, boss_object_type
                     FROM fights WHERE encounter_run_id = ?1",
            )?;
            let phase_rows: Vec<(i64, Option<String>, String, String, i32)> = stmt
                .query_map(params![run_id], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })?
                .collect::<SqlResult<_>>()?;
            if phase_rows.is_empty() {
                self.delete_history_card_by_key(card_key)?;
                return Ok(false);
            }
            let mut mask = 0u32;
            let mut fight_ids = Vec::with_capacity(phase_rows.len());
            let mut parts = Vec::new();
            append_unique_token(&mut parts, &summary.dungeon);
            append_unique_token(&mut parts, &summary.boss_name);
            for (fid, grp, bname, pdungeon, _btype) in &phase_rows {
                fight_ids.push(*fid);
                if let Some(g) = grp.as_deref() {
                    mask |= crate::assets::BossGroup::mask_from_keys([g]);
                }
                append_unique_token(&mut parts, bname);
                append_unique_token(&mut parts, pdungeon);
            }
            (summary, mask as i64, fight_ids, parts)
        } else {
            self.delete_history_card_by_key(card_key)?;
            return Ok(false);
        };

        summary.flawless = self.card_is_flawless(&summary)?;
        let (lone, last, most_dmg) = self.card_secret_stats(&summary)?;
        summary.lone_fighter = lone;
        summary.last_hero_standing = last;
        summary.most_damage_taken = most_dmg;

        for (_, name) in &summary.killed_bosses {
            append_unique_token(&mut search_parts, name);
        }
        let search_text = search_parts.join(" ");
        let killed_bosses_json =
            serde_json::to_string(&summary.killed_bosses).unwrap_or_else(|_| "[]".to_string());
        let is_encounter = summary.encounter_run_id.is_some() as i32;
        let fight_id_col = if summary.encounter_run_id.is_none() {
            Some(summary.id)
        } else {
            None
        };
        let flags = summary_flags(&summary);

        self.conn.execute(
            "INSERT INTO history_cards (
                card_key, is_encounter, fight_id, run_id, started_at, ended_at,
                dungeon, encounter_id, boss_object_type, display_object_type,
                boss_name, boss_max_hp, boss_start_hp, boss_group_mask,
                local_char_id, local_object_type, local_skin_id, local_tex1, local_tex2,
                local_died, killed, participant_count, phase_count,
                local_close_calls, flags, map_seed, killed_bosses, search_text
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6,
                ?7, ?8, ?9, ?10,
                ?11, ?12, ?13, ?14,
                ?15, ?16, ?17, ?18, ?19,
                ?20, ?21, ?22, ?23,
                ?24, ?25, ?26, ?27, ?28
             )
             ON CONFLICT(card_key) DO UPDATE SET
                is_encounter = excluded.is_encounter,
                fight_id = excluded.fight_id,
                run_id = excluded.run_id,
                started_at = excluded.started_at,
                ended_at = excluded.ended_at,
                dungeon = excluded.dungeon,
                encounter_id = excluded.encounter_id,
                boss_object_type = excluded.boss_object_type,
                display_object_type = excluded.display_object_type,
                boss_name = excluded.boss_name,
                boss_max_hp = excluded.boss_max_hp,
                boss_start_hp = excluded.boss_start_hp,
                boss_group_mask = excluded.boss_group_mask,
                local_char_id = excluded.local_char_id,
                local_object_type = excluded.local_object_type,
                local_skin_id = excluded.local_skin_id,
                local_tex1 = excluded.local_tex1,
                local_tex2 = excluded.local_tex2,
                local_died = excluded.local_died,
                killed = excluded.killed,
                participant_count = excluded.participant_count,
                phase_count = excluded.phase_count,
                local_close_calls = excluded.local_close_calls,
                flags = excluded.flags,
                map_seed = excluded.map_seed,
                killed_bosses = excluded.killed_bosses,
                search_text = excluded.search_text",
            params![
                card_key,
                is_encounter,
                fight_id_col,
                summary.encounter_run_id,
                summary.started_at,
                summary.ended_at,
                summary.dungeon,
                summary.encounter_id,
                summary.boss_object_type,
                summary.display_object_type,
                summary.boss_name,
                summary.boss_max_hp,
                summary.boss_start_hp,
                group_mask,
                summary.local_char_id,
                summary.local_object_type,
                summary.local_skin_id,
                summary.local_tex1 as i64,
                summary.local_tex2 as i64,
                summary.local_died as i32,
                summary.killed as i32,
                summary.participant_count,
                summary.phase_count,
                summary.local_close_calls,
                flags,
                summary.map_seed,
                killed_bosses_json,
                search_text,
            ],
        )?;

        self.upsert_known_players_for_fights(&fight_ids)?;
        self.conn.execute(
            "DELETE FROM pending_history_cards WHERE card_key = ?1",
            params![card_key],
        )?;
        Ok(true)
    }

    pub(super) fn upsert_known_players_for_fights(&self, fight_ids: &[i64]) -> SqlResult<()> {
        if fight_ids.is_empty() {
            return Ok(());
        }
        let placeholders = std::iter::repeat_n("?", fight_ids.len())
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "INSERT INTO known_players (name, sprite_id, tex1, tex2, last_ended_at, last_fight_id)
             SELECT p.name, CASE WHEN p.skin_id > 0 THEN p.skin_id ELSE p.object_type END,
                    COALESCE(p.tex1, 0), COALESCE(p.tex2, 0), f.ended_at, p.fight_id
             FROM fight_participants p
             JOIN fights f ON f.id = p.fight_id
             WHERE p.fight_id IN ({placeholders})
               AND p.name IS NOT NULL AND p.name <> ''
               AND p.name NOT IN ('You', 'Unknown')
             ORDER BY f.ended_at ASC, p.fight_id ASC, p.id ASC
             ON CONFLICT(name) DO UPDATE SET
               sprite_id = excluded.sprite_id,
               tex1 = excluded.tex1,
               tex2 = excluded.tex2,
               last_ended_at = excluded.last_ended_at,
               last_fight_id = excluded.last_fight_id
             WHERE (excluded.last_ended_at, excluded.last_fight_id)
                 >= (known_players.last_ended_at, known_players.last_fight_id)"
        );
        let mut binds: Vec<Box<dyn rusqlite::ToSql>> = Vec::with_capacity(fight_ids.len());
        for fid in fight_ids {
            binds.push(Box::new(*fid));
        }
        let params = rusqlite::params_from_iter(binds.iter().map(|b| b.as_ref()));
        self.conn.execute(&sql, params)?;
        Ok(())
    }

    /// Process up to `limit` queued `pending_history_cards` entries.
    pub(super) fn flush_pending_history_cards(&mut self, limit: i64) -> SqlResult<usize> {
        let keys: Vec<String> = {
            let mut stmt = self
                .conn
                .prepare("SELECT card_key FROM pending_history_cards ORDER BY card_key LIMIT ?1")?;
            let rows = stmt.query_map(params![limit], |r| r.get::<_, String>(0))?;
            rows.collect::<SqlResult<Vec<_>>>()?
        };
        let count = keys.len();
        for key in keys {
            self.rebuild_history_card(&key)?;
        }
        Ok(count)
    }

    /// One resumable backfill batch for `history-cards-v1`.
    /// Phase A (`seed <= 0`): standalone fights (`id > cursor`).
    /// Phase B (`seed == 1`): encounter runs (`run_id > text_cursor`).
    pub(super) fn backfill_history_cards_batch(
        &mut self,
        cursor: i64,
        seed: i64,
        text_cursor: &str,
        batch_size: i64,
    ) -> SqlResult<(i64, i64, String, bool)> {
        if seed <= 0 {
            let ids: Vec<i64> = {
                let mut stmt = self.conn.prepare(
                    "SELECT id FROM fights
                     WHERE encounter_run_id IS NULL AND id > ?1
                     ORDER BY id ASC LIMIT ?2",
                )?;
                let rows = stmt.query_map(params![cursor, batch_size], |r| r.get(0))?;
                rows.collect::<SqlResult<Vec<_>>>()?
            };
            if ids.is_empty() {
                return Ok((cursor, 1, String::new(), false));
            }
            let mut next = cursor;
            for id in ids {
                self.rebuild_history_card(&format!("S{id}"))?;
                next = id;
            }
            Ok((next, 0, String::new(), false))
        } else {
            let runs: Vec<String> = {
                let mut stmt = self.conn.prepare(
                    "SELECT run_id FROM encounter_runs
                     WHERE run_id > ?1
                     ORDER BY run_id ASC LIMIT ?2",
                )?;
                let rows = stmt.query_map(params![text_cursor, batch_size], |r| r.get(0))?;
                rows.collect::<SqlResult<Vec<_>>>()?
            };
            if runs.is_empty() {
                let _ = self
                    .conn
                    .execute_batch("PRAGMA analysis_limit = 400; ANALYZE;");
                return Ok((cursor, 1, text_cursor.to_string(), true));
            }
            let mut next_text = text_cursor.to_string();
            for run_id in runs {
                self.rebuild_history_card(&format!("E{run_id}"))?;
                next_text = run_id;
            }
            Ok((cursor, 1, next_text, false))
        }
    }

    fn apply_card_filters(
        query: &FightQuery,
        conds: &mut Vec<String>,
        binds: &mut Vec<Box<dyn rusqlite::ToSql>>,
    ) -> bool {
        if let Some(after) = query.after {
            conds.push("c.started_at >= ?".to_string());
            binds.push(Box::new(after));
        }
        if let Some(before) = query.before {
            conds.push("c.started_at <= ?".to_string());
            binds.push(Box::new(before));
        }
        if let Some(dungeon) = &query.dungeon {
            conds.push("c.dungeon = ?".to_string());
            binds.push(Box::new(dungeon.clone()));
        }
        if let Some(char_id) = query.char_id {
            conds.push("c.local_char_id = ?".to_string());
            binds.push(Box::new(char_id));
        }
        if let Some(count) = query.participant_count {
            conds.push("c.participant_count = ?".to_string());
            binds.push(Box::new(count));
        }
        if let Some(groups) = query.groups.as_ref().filter(|g| !g.is_empty()) {
            let mask =
                crate::assets::BossGroup::mask_from_keys(groups.iter().map(|s| s.as_str())) as i64;
            if mask == 0 {
                // Sentinel such as `__none__` or all unknown keys -> zero matches.
                return false;
            }
            conds.push("(c.boss_group_mask & ?) != 0".to_string());
            binds.push(Box::new(mask));
        }
        if let Some(boss) = query.boss_object_type {
            let variants = crate::assets::encounter_variant_types(boss);
            let placeholders = std::iter::repeat_n("?", variants.len())
                .collect::<Vec<_>>()
                .join(", ");
            conds.push(format!(
                "((c.is_encounter = 0 AND c.boss_object_type IN ({placeholders}))
                  OR (c.is_encounter = 1 AND EXISTS (
                      SELECT 1 FROM fights f
                      WHERE f.encounter_run_id = c.run_id
                        AND f.boss_object_type IN ({placeholders})
                  )))"
            ));
            for v in &variants {
                binds.push(Box::new(*v));
            }
            for v in &variants {
                binds.push(Box::new(*v));
            }
        }
        if let Some(name) = query.player_name.as_ref().filter(|s| !s.is_empty()) {
            conds.push(
                "((c.is_encounter = 0 AND EXISTS (
                    SELECT 1 FROM fight_participants p
                    WHERE p.fight_id = c.fight_id AND p.name = ?
                  ))
                  OR (c.is_encounter = 1 AND EXISTS (
                    SELECT 1 FROM fights f
                    JOIN fight_participants p ON p.fight_id = f.id
                    WHERE f.encounter_run_id = c.run_id AND p.name = ?
                  )))"
                .to_string(),
            );
            binds.push(Box::new(name.clone()));
            binds.push(Box::new(name.clone()));
        }
        let mut stat_or = Vec::new();
        if query.filter_close_calls {
            stat_or.push("c.local_close_calls > 0".to_string());
        }
        let mut flag_mask = 0i64;
        if query.filter_lone_fighter {
            flag_mask |= FLAG_LONE_FIGHTER;
        }
        if query.filter_last_hero {
            flag_mask |= FLAG_LAST_HERO;
        }
        if query.filter_most_damage_taken {
            flag_mask |= FLAG_MOST_DAMAGE_TAKEN;
        }
        if flag_mask != 0 {
            stat_or.push(format!("(c.flags & {flag_mask}) != 0"));
        }
        if !stat_or.is_empty() {
            conds.push(format!("({})", stat_or.join(" OR ")));
        }
        if let Some(text) = query
            .text
            .as_ref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            let mut terms = vec![text.to_string()];
            for alias in crate::assets::encounter_alias_names_matching(text) {
                if !terms.iter().any(|t| t.eq_ignore_ascii_case(&alias)) {
                    terms.push(alias);
                }
            }
            let mut text_or = Vec::new();
            for term in terms {
                if term.chars().count() >= 3 {
                    text_or.push(
                        "c.card_id IN (SELECT rowid FROM history_cards_fts WHERE history_cards_fts MATCH ?)"
                            .to_string(),
                    );
                    binds.push(Box::new(fts_trigram_query(&term)));
                } else {
                    let like = format!("%{term}%");
                    text_or.push(
                        "(c.dungeon LIKE ? OR c.boss_name LIKE ? OR c.search_text LIKE ?)"
                            .to_string(),
                    );
                    binds.push(Box::new(like.clone()));
                    binds.push(Box::new(like.clone()));
                    binds.push(Box::new(like));
                }
            }
            let canonical_ids = crate::assets::encounter_ids_matching_name(text);
            if !canonical_ids.is_empty() {
                let placeholders = std::iter::repeat_n("?", canonical_ids.len())
                    .collect::<Vec<_>>()
                    .join(", ");
                text_or.push(format!("c.encounter_id IN ({placeholders})"));
                for id in canonical_ids {
                    binds.push(Box::new(id.to_string()));
                }
            }
            conds.push(format!("({})", text_or.join(" OR ")));
        }
        true
    }

    /// Cursor-paginated list query backed by `history_cards`.
    pub fn list_fights_cursor(
        &self,
        query: &FightQuery,
        cursor: Option<FightCardCursor>,
        limit: i64,
    ) -> SqlResult<(Vec<FightSummary>, Option<FightCardCursor>, bool)> {
        if limit <= 0 {
            return Ok((Vec::new(), None, false));
        }
        let mut conds = Vec::new();
        let mut binds: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        if !Self::apply_card_filters(query, &mut conds, &mut binds) {
            return Ok((Vec::new(), None, false));
        }
        if let Some(cur) = cursor {
            conds.push("(c.ended_at, c.started_at, c.card_id) < (?, ?, ?)".to_string());
            binds.push(Box::new(cur.ended_at));
            binds.push(Box::new(cur.started_at));
            binds.push(Box::new(cur.card_id));
        }
        let mut sql = String::from(
            "SELECT c.card_id, c.is_encounter, c.fight_id, c.run_id, c.started_at, c.ended_at,
                    c.dungeon, c.encounter_id, c.boss_object_type, c.display_object_type,
                    c.boss_name, c.boss_max_hp, c.boss_start_hp, c.local_char_id,
                    c.local_object_type, c.local_skin_id, c.local_tex1, c.local_tex2,
                    c.local_died, c.killed, c.participant_count, c.phase_count,
                    c.local_close_calls, c.flags, c.map_seed, c.killed_bosses
             FROM history_cards c",
        );
        if !conds.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&conds.join(" AND "));
        }
        sql.push_str(" ORDER BY c.ended_at DESC, c.started_at DESC, c.card_id DESC LIMIT ?");
        let fetch_limit = limit.saturating_add(1);
        binds.push(Box::new(fetch_limit));

        let variants = self.display_variants()?;
        let mut stmt = self.conn.prepare(&sql)?;
        let params = rusqlite::params_from_iter(binds.iter().map(|b| b.as_ref()));
        let mut rows: Vec<(FightCardCursor, FightSummary)> = stmt
            .query_map(params, |row| {
                let card_id: i64 = row.get(0)?;
                let is_encounter = row.get::<_, i32>(1)? != 0;
                let fight_id: Option<i64> = row.get(2)?;
                let run_id: Option<String> = row.get(3)?;
                let started_at: i64 = row.get(4)?;
                let ended_at: i64 = row.get(5)?;
                let dungeon: String = row.get(6)?;
                let boss_object_type: i32 = row.get(8)?;
                let stored_display_type: i32 = row.get(9)?;
                let stored_boss_name: String = row.get(10)?;
                let display_object_type = if variants.is_empty() {
                    stored_display_type
                } else {
                    display_variant_of(&variants, boss_object_type)
                };
                // Only remap standalone cards; multi-phase encounter headlines
                // may intentionally store the dungeon name (e.g. "Oryx's Castle").
                let boss_name = if is_encounter && stored_boss_name == dungeon {
                    stored_boss_name
                } else {
                    display_boss_name(display_object_type, &stored_boss_name)
                };
                let flags: i64 = row.get(23)?;
                let killed_bosses_json: String = row.get(25)?;
                let mut killed_bosses: Vec<(i32, String)> =
                    serde_json::from_str(&killed_bosses_json).unwrap_or_default();
                if !variants.is_empty() {
                    for (otype, name) in &mut killed_bosses {
                        let mapped = display_variant_of(&variants, *otype);
                        if !(is_encounter && *name == dungeon) {
                            *name = display_boss_name(mapped, name);
                        }
                        *otype = mapped;
                    }
                }
                let summary = FightSummary {
                    id: fight_id.unwrap_or(0),
                    started_at,
                    ended_at,
                    dungeon,
                    encounter_id: row.get(7)?,
                    encounter_run_id: if is_encounter { run_id } else { None },
                    boss_object_type,
                    display_object_type,
                    boss_name,
                    boss_max_hp: row.get(11)?,
                    boss_start_hp: row.get(12)?,
                    local_char_id: row.get(13)?,
                    local_object_type: row.get(14)?,
                    local_skin_id: row.get(15)?,
                    local_tex1: row.get::<_, i64>(16)? as u32,
                    local_tex2: row.get::<_, i64>(17)? as u32,
                    local_died: row.get::<_, i32>(18)? != 0,
                    killed: row.get::<_, i32>(19)? != 0,
                    participant_count: row.get(20)?,
                    phase_count: row.get(21)?,
                    local_close_calls: row.get(22)?,
                    flawless: (flags & FLAG_FLAWLESS) != 0,
                    lone_fighter: (flags & FLAG_LONE_FIGHTER) != 0,
                    last_hero_standing: (flags & FLAG_LAST_HERO) != 0,
                    most_damage_taken: (flags & FLAG_MOST_DAMAGE_TAKEN) != 0,
                    leisurely: (flags & FLAG_LEISURELY) != 0,
                    petless: (flags & FLAG_PETLESS) != 0,
                    spectral_hm: (flags & FLAG_SPECTRAL_HM) != 0,
                    shatters_hm: (flags & FLAG_SHATTERS_HM) != 0,
                    map_seed: row.get(24)?,
                    killed_bosses,
                };
                Ok((
                    FightCardCursor {
                        ended_at,
                        started_at,
                        card_id,
                    },
                    summary,
                ))
            })?
            .collect::<SqlResult<_>>()?;

        let has_more = rows.len() as i64 > limit;
        if has_more {
            rows.truncate(limit as usize);
        }
        let next_cursor = rows.last().map(|(c, _)| *c);
        let summaries = rows.into_iter().map(|(_, s)| s).collect();
        Ok((summaries, next_cursor, has_more))
    }

    pub(super) fn selections_matching_cards(
        &self,
        query: &FightQuery,
    ) -> SqlResult<Vec<FightSelection>> {
        let mut conds = Vec::new();
        let mut binds: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        if !Self::apply_card_filters(query, &mut conds, &mut binds) {
            return Ok(Vec::new());
        }
        let mut sql =
            String::from("SELECT c.is_encounter, c.fight_id, c.run_id FROM history_cards c");
        if !conds.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&conds.join(" AND "));
        }
        sql.push_str(" ORDER BY c.ended_at DESC, c.started_at DESC, c.card_id DESC");
        let mut stmt = self.conn.prepare(&sql)?;
        let params = rusqlite::params_from_iter(binds.iter().map(|b| b.as_ref()));
        let rows = stmt.query_map(params, |row| {
            let is_enc = row.get::<_, i32>(0)? != 0;
            if is_enc {
                Ok(FightSelection::Encounter(row.get::<_, String>(2)?))
            } else {
                Ok(FightSelection::Single(row.get::<_, i64>(1)?))
            }
        })?;
        rows.collect()
    }

    pub(super) fn distinct_dungeons_cards(&self) -> SqlResult<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT dungeon FROM history_cards
             WHERE dungeon IS NOT NULL AND dungeon <> '' ORDER BY dungeon",
        )?;
        let rows = stmt.query_map([], |row| row.get(0))?;
        rows.collect()
    }

    pub(super) fn distinct_participant_counts_cards(&self) -> SqlResult<Vec<i64>> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT participant_count FROM history_cards
             WHERE participant_count > 0 ORDER BY participant_count",
        )?;
        let rows = stmt.query_map([], |row| row.get(0))?;
        rows.collect()
    }

    pub(super) fn distinct_players_known(&self) -> SqlResult<Vec<(String, i32, u32, u32)>> {
        let mut stmt = self.conn.prepare(
            "SELECT name, sprite_id, tex1, tex2 FROM known_players ORDER BY name COLLATE NOCASE",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get::<_, i64>(2)? as u32,
                row.get::<_, i64>(3)? as u32,
            ))
        })?;
        rows.collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assets::BossGroup;
    use crate::combat::types::{CompletedFight, FightParticipant};

    fn make_fight(
        dungeon: &str,
        boss_type: i32,
        boss_name: &str,
        started_at: i64,
        ended_at: i64,
        run_id: Option<&str>,
    ) -> CompletedFight {
        CompletedFight {
            started_at,
            ended_at,
            dungeon: dungeon.to_string(),
            map_seed: 42,
            boss_object_type: boss_type,
            boss_name: boss_name.to_string(),
            boss_max_hp: 1000,
            boss_start_hp: 1000,
            local_object_id: 1,
            local_char_id: 7,
            killed: true,
            local_close_calls: 0,
            aux_member_count: None,
            dungeon_entered_at: None,
            spirits: 0,
            encounter_id: run_id.map(|_| "enc".to_string()),
            encounter_run_id: run_id.map(|s| s.to_string()),
            reached_zero: true,
            joined_late: false,
            leisurely: false,
            petless: false,
            spectral_hm: false,
            shatters_hm: false,
            boss_uptime_ms: 1000,
            boosts: Vec::new(),
            abilities: Vec::new(),
            dungeon_modifiers: Vec::new(),
            participants: vec![
                FightParticipant {
                    object_id: 1,
                    object_type: 782,
                    name: "Alice".to_string(),
                    equipment: [-1; 4],
                    equipment_enchants: Default::default(),
                    damage: 500,
                    hits: 5,
                    is_local: true,
                    provenance: DamageProvenance::Observed,
                    skin_id: 0,
                    tex1: 11,
                    tex2: 22,
                    end_status: ParticipantEndStatus::Present,
                    pet: None,
                    damage_taken: Some(0),
                    damage_taken_provenance: DamageTakenProvenance::Observed,
                    damage_taken_hits: Some(0),
                    damage_blocked: Some(0),
                    guarded_damage: None,
                    guarded_hits: None,
                    summon_damage: 0,
                    summon_hits: 0,
                    summons: Vec::new(),
                    weapons: Vec::new(),
                    packet_damage: 500,
                    packet_hits: 5,
                },
                FightParticipant {
                    object_id: 2,
                    object_type: 784,
                    name: "Unknown".to_string(),
                    equipment: [-1; 4],
                    equipment_enchants: Default::default(),
                    damage: 100,
                    hits: 1,
                    is_local: false,
                    provenance: DamageProvenance::Unresolved,
                    skin_id: 0,
                    tex1: 0,
                    tex2: 0,
                    end_status: ParticipantEndStatus::Present,
                    pet: None,
                    damage_taken: None,
                    damage_taken_provenance: DamageTakenProvenance::Observed,
                    damage_taken_hits: None,
                    damage_blocked: None,
                    guarded_damage: None,
                    guarded_hits: None,
                    summon_damage: 0,
                    summon_hits: 0,
                    summons: Vec::new(),
                    weapons: Vec::new(),
                    packet_damage: 100,
                    packet_hits: 1,
                },
            ],
        }
    }

    fn complete_backfill(db: &mut CombatDatabase) {
        let mut cursor = 0;
        let mut seed = 0;
        let mut text = String::new();
        for _ in 0..20 {
            let (nc, ns, nt, done) = db
                .backfill_history_cards_batch(cursor, seed, &text, 2)
                .unwrap();
            cursor = nc;
            seed = ns;
            text = nt;
            if done {
                db.conn
                    .execute(
                        "INSERT INTO historical_repairs(repair_id, cutoff, complete)
                         VALUES ('history-cards-v1', 0, 1)
                         ON CONFLICT(repair_id) DO UPDATE SET complete = 1",
                        [],
                    )
                    .unwrap();
                return;
            }
        }
        panic!("backfill did not complete");
    }

    #[test]
    fn boss_group_bits_are_unique_and_mask_round_trips() {
        let mut seen = 0u32;
        for g in BossGroup::ALL {
            let bit = g.bit();
            assert_eq!(bit.count_ones(), 1);
            assert_eq!(seen & bit, 0);
            seen |= bit;
        }
        assert_eq!(
            BossGroup::mask_from_keys(["exaltation", "__none__", "expert"]),
            BossGroup::Exaltation.bit() | BossGroup::Expert.bit()
        );
        assert_eq!(BossGroup::mask_from_keys(["__none__"]), 0);
    }

    #[test]
    fn backfill_syncs_cards_fts_players_cursor_and_deletes() {
        let mut db = CombatDatabase::open_in_memory().unwrap();
        let f1 = db
            .insert_fight(&make_fight(
                "Oryx's Sanctuary",
                45363,
                "Oryx the Mad God 3",
                1000,
                2000,
                Some("run-1"),
            ))
            .unwrap();
        let f2 = db
            .insert_fight(&make_fight(
                "Pirate Cave",
                100,
                "Dreadstump",
                3000,
                4000,
                None,
            ))
            .unwrap();
        let f3 = db
            .insert_fight(&make_fight(
                "Snake Pit",
                200,
                "Stheno the Snake Queen",
                5000,
                6000,
                None,
            ))
            .unwrap();
        db.conn
            .execute(
                "UPDATE fights SET boss_group = 'exaltation' WHERE id = ?1",
                params![f1],
            )
            .unwrap();

        complete_backfill(&mut db);
        assert!(db.history_cards_ready().unwrap());

        // Cursor pagination returns contiguous non-overlapping pages.
        let (p1, c1, more1) = db
            .list_fights_cursor(&FightQuery::default(), None, 2)
            .unwrap();
        assert_eq!(p1.len(), 2);
        assert!(more1);
        assert_eq!(p1[0].id, f3);
        assert_eq!(p1[1].id, f2);

        let (p2, _, more2) = db
            .list_fights_cursor(&FightQuery::default(), c1, 2)
            .unwrap();
        assert_eq!(p2.len(), 1);
        assert!(!more2);
        assert_eq!(p2[0].encounter_run_id.as_deref(), Some("run-1"));

        // `__none__` sentinel short-circuits to empty.
        let none_q = FightQuery {
            groups: Some(vec!["__none__".to_string()]),
            ..Default::default()
        };
        assert!(db.list_fights(&none_q, 20).unwrap().is_empty());

        // Group bitmask filter works.
        let ex_q = FightQuery {
            groups: Some(vec!["exaltation".to_string()]),
            ..Default::default()
        };
        let ex_rows = db.list_fights(&ex_q, 20).unwrap();
        assert_eq!(ex_rows.len(), 1);
        assert_eq!(ex_rows[0].encounter_run_id.as_deref(), Some("run-1"));

        // FTS5 trigram search works including apostrophes and <3-char fallback.
        let fts_q = FightQuery {
            text: Some("Oryx's".to_string()),
            ..Default::default()
        };
        assert_eq!(db.list_fights(&fts_q, 20).unwrap().len(), 1);

        let short_q = FightQuery {
            text: Some("pi".to_string()),
            ..Default::default()
        };
        assert_eq!(db.list_fights(&short_q, 20).unwrap().len(), 2); // Pirate Cave + Snake Pit

        // known_players excludes 'Unknown'.
        let players = db.distinct_players().unwrap();
        assert_eq!(players.len(), 1);
        assert_eq!(players[0].0, "Alice");

        // Deleting a card removes it from history_cards and FTS.
        db.delete_selection(&FightSelection::Single(f2)).unwrap();
        assert_eq!(db.list_fights(&FightQuery::default(), 20).unwrap().len(), 2);
        assert_eq!(
            db.list_fights(
                &FightQuery {
                    text: Some("Dreadstump".to_string()),
                    ..Default::default()
                },
                20
            )
            .unwrap()
            .len(),
            0
        );

        // clear_all wipes projection tables too.
        db.clear_all().unwrap();
        assert!(db
            .list_fights(&FightQuery::default(), 20)
            .unwrap()
            .is_empty());
        assert!(db.distinct_players().unwrap().is_empty());
    }

    #[test]
    fn partial_indexes_exist_on_fresh_db() {
        let db = CombatDatabase::open_in_memory().unwrap();
        let death_sql: String = db
            .conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='index' AND name='idx_participants_death_repair'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(death_sql.contains("WHERE end_status = 'nexused' AND grave_type = 0"));

        let cc_sql: String = db
            .conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='index' AND name='idx_fight_close_calls_char'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(cc_sql.contains("WHERE total > 0"));
    }
}
