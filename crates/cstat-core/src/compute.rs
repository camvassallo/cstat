use crate::realignment;
use sqlx::PgPool;
use sqlx::QueryBuilder;
use sqlx::Row;
use std::collections::{HashMap, HashSet};
use tracing::{info, warn};
use uuid::Uuid;

/// Defensive self-heal: ensure every (team, season) with `team_game_stats`
/// rows also has a `team_season_stats` row. Without this, the compute
/// pipeline silently no-ops on the missing-row teams (four-factors / adj
/// eff / wins-losses are all UPDATEs, and UPDATE-without-row is a no-op),
/// leaving them with blank stats on the team-detail page.
///
/// The gap arises when a `teams` row gets created by the box-score path
/// (auto-create on first perf encounter) rather than the `/teams` API
/// step that normally seeds `team_season_stats`. Empirically this hits
/// D-I-transitioning programs: NatStat's `/teams` endpoint may not
/// return a team in its final D1 season (Hartford 2023, St. Francis NY
/// 2023) or its first D1 season (Le Moyne 2024). Idempotent: no-op when
/// every relevant row already exists.
async fn seed_missing_team_season_stats(pool: &PgPool, season: i32) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        r#"
        INSERT INTO team_season_stats (id, team_id, season)
        SELECT gen_random_uuid(), t.id, t.season
        FROM teams t
        WHERE t.season = $1
          AND EXISTS (
              SELECT 1 FROM team_game_stats tgs
              WHERE tgs.team_id = t.id AND tgs.season = t.season
          )
          AND NOT EXISTS (
              SELECT 1 FROM team_season_stats tss
              WHERE tss.team_id = t.id AND tss.season = t.season
          )
        ON CONFLICT (team_id, season) DO NOTHING
        "#,
    )
    .bind(season)
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

/// Deduplicate player records that share the same (name, team_id, season).
/// NatStat assigns different player codes across seasons, creating duplicate entries.
/// For each pair: keep the primary (most games), delete overlapping game stats,
/// reassign non-overlapping game stats, then remove the duplicate player record.
pub async fn deduplicate_players(pool: &PgPool, season: i32) -> Result<u64, sqlx::Error> {
    // Find duplicate groups: same (name, team_id, season) with >1 player
    let dupes: Vec<(String, Uuid)> = sqlx::query_as(
        "SELECT p.name, p.team_id
         FROM players p
         WHERE p.season = $1 AND p.team_id IS NOT NULL
         GROUP BY p.name, p.team_id
         HAVING COUNT(*) > 1",
    )
    .bind(season)
    .fetch_all(pool)
    .await?;

    if dupes.is_empty() {
        info!(season, "no duplicate players found");
        return Ok(0);
    }

    info!(pairs = dupes.len(), season, "found duplicate player groups");

    let mut merged = 0u64;

    for (name, team_id) in &dupes {
        // Get all player IDs for this (name, team_id, season), ordered by game
        // count desc — but a row NatStat ids before a CBBD-created one
        // (`source_ids`): NatStat's ingest finds its players by `natstat_id`,
        // so keeping the placeholder row would only make the next NatStat run
        // mint the person again.
        let players: Vec<(Uuid, i64)> = sqlx::query_as(
            "SELECT p.id, COUNT(pgs.id) as game_count
             FROM players p
             LEFT JOIN player_game_stats pgs ON pgs.player_id = p.id
             WHERE p.name = $1 AND p.team_id = $2 AND p.season = $3
             GROUP BY p.id
             ORDER BY starts_with(p.natstat_id, $4), game_count DESC, p.id",
        )
        .bind(name)
        .bind(team_id)
        .bind(season)
        .bind(crate::source_ids::CBBD_CREATED_PREFIX)
        .fetch_all(pool)
        .await?;

        if players.len() < 2 {
            continue;
        }

        let primary_id = players[0].0;

        for &(dup_id, _) in &players[1..] {
            // Step 1: Delete duplicate game_stats for overlapping games
            // (both player codes appear in the same game — identical stats)
            let r1 = sqlx::query(
                "DELETE FROM player_game_stats
                 WHERE player_id = $1
                   AND game_id IN (
                       SELECT game_id FROM player_game_stats WHERE player_id = $2
                   )",
            )
            .bind(dup_id)
            .bind(primary_id)
            .execute(pool)
            .await?;

            // Step 2: Reassign non-overlapping game_stats from dup → primary
            let r2 =
                sqlx::query("UPDATE player_game_stats SET player_id = $1 WHERE player_id = $2")
                    .bind(primary_id)
                    .bind(dup_id)
                    .execute(pool)
                    .await?;

            // Step 3: Delete dup's season stats and percentiles
            sqlx::query("DELETE FROM player_season_stats WHERE player_id = $1")
                .bind(dup_id)
                .execute(pool)
                .await?;

            sqlx::query("DELETE FROM player_percentiles WHERE player_id = $1")
                .bind(dup_id)
                .execute(pool)
                .await?;

            // player_on_off has a RESTRICT FK to players(id) AND a UNIQUE
            // (season, player_id) that would collide if we reassigned the dup's
            // rows onto the primary. It's fully deleted + recomputed later in
            // the pipeline (compute_pbp_lineups), so drop the dup's rows here
            // like the season stats / percentiles above rather than reassign.
            sqlx::query("DELETE FROM player_on_off WHERE player_id = $1")
                .bind(dup_id)
                .execute(pool)
                .await?;

            // Step 3.5: Reassign player_id on tables whose FK to players is
            // RESTRICT (no CASCADE) and whose rows are valuable enough to
            // keep through the merge. Torvik has UNIQUE(torvik_pid, season),
            // not on player_id, so two surviving rows for the merged player
            // is allowed; downstream consumers (compute_individual_ratings)
            // are tolerant of the duplication. transfers/recruits use
            // cstat_player_id (nullable) and are typically NULL during this
            // step, but get covered too so re-resolves don't regress later.
            sqlx::query("UPDATE torvik_player_stats SET player_id = $1 WHERE player_id = $2")
                .bind(primary_id)
                .bind(dup_id)
                .execute(pool)
                .await?;
            sqlx::query("UPDATE transfers SET cstat_player_id = $1 WHERE cstat_player_id = $2")
                .bind(primary_id)
                .bind(dup_id)
                .execute(pool)
                .await?;
            sqlx::query("UPDATE recruits SET cstat_player_id = $1 WHERE cstat_player_id = $2")
                .bind(primary_id)
                .bind(dup_id)
                .execute(pool)
                .await?;
            // play_by_play has a RESTRICT FK to players(id); reassign the dup's
            // PBP rows to the primary so the Step 4 delete doesn't violate it.
            // (Local-only table; on prod it's empty, so this is a no-op there.)
            sqlx::query("UPDATE play_by_play SET player_id = $1 WHERE player_id = $2")
                .bind(primary_id)
                .bind(dup_id)
                .execute(pool)
                .await?;

            // Step 4: Delete the duplicate player record, handing its ESPN id
            // to the primary when the primary has none (a CBBD-created
            // duplicate carries one). After the delete, because
            // `(espn_id, season)` is unique.
            let dup_espn: Option<String> =
                sqlx::query_scalar("DELETE FROM players WHERE id = $1 RETURNING espn_id")
                    .bind(dup_id)
                    .fetch_optional(pool)
                    .await?
                    .flatten();
            if let Some(espn) = dup_espn {
                sqlx::query(
                    "UPDATE players SET espn_id = $2, updated_at = now() \
                     WHERE id = $1 AND espn_id IS NULL",
                )
                .bind(primary_id)
                .bind(espn)
                .execute(pool)
                .await?;
            }

            info!(
                primary = %primary_id,
                duplicate = %dup_id,
                name = %name,
                overlapping_deleted = r1.rows_affected(),
                reassigned = r2.rows_affected(),
                "merged duplicate player"
            );
            merged += 1;
        }
    }

    // Delete stale season stats for affected primaries so recompute picks them up fresh
    // (We'll recompute in the next pipeline step anyway)
    sqlx::query(
        "DELETE FROM player_season_stats WHERE player_id IN (
            SELECT p.id FROM players p
            WHERE p.season = $1
        ) AND season = $1",
    )
    .bind(season)
    .execute(pool)
    .await?;

    info!(merged, season, "player deduplication complete");
    Ok(merged)
}

/// Reconcile `players.team_id` to each player's *most-frequent* team across their
/// box-score games. The ingest path (`games.rs`) sets `team_id` first-write-wins
/// (`COALESCE(EXCLUDED.team_id, players.team_id)`), so a single source-swapped
/// game permanently mis-teams every player whose *first* appearance was that
/// game. NatStat occasionally swaps a game's two rosters onto each other's team —
/// notably season openers like the 2018 Champions Classic, where Duke's and
/// Kentucky's players were tagged to the opposite team (issue #119), poisoning the
/// whole season because the opener is the first write. The box-score majority is
/// the authority: Zion Williamson has 32 Duke games vs 1 (swapped) Kentucky game,
/// so the mode is Duke. Idempotent — only rewrites rows that disagree with their
/// own box majority. Mirrors `compute_derived_game_fields`' "compute has the last
/// word" treatment of W-L. This corrects the roster/display `team_id`; the swapped
/// *games* themselves (reversed scores + crossed box rows) are then relabeled by
/// `correct_swapped_games`, which runs as the very next compute step using the
/// real `team_id` this step establishes.
pub async fn reconcile_player_teams(pool: &PgPool, season: i32) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        r#"
        WITH modal AS (
            SELECT player_id, team_id,
                   ROW_NUMBER() OVER (
                       PARTITION BY player_id
                       ORDER BY COUNT(*) DESC, team_id
                   ) AS rn
            FROM player_game_stats
            WHERE season = $1 AND team_id IS NOT NULL
            GROUP BY player_id, team_id
        )
        UPDATE players p
        SET team_id = m.team_id
        FROM modal m
        WHERE m.rn = 1
          AND p.id = m.player_id
          AND p.season = $1
          AND p.team_id IS DISTINCT FROM m.team_id
        "#,
    )
    .bind(season)
    .execute(pool)
    .await?;
    let corrected = result.rows_affected();
    if corrected > 0 {
        info!(
            season,
            corrected, "reconciled player team_id to box-score majority (source roster swaps)"
        );
    }
    Ok(corrected)
}

/// Minimum share of a side's roster that must belong to the OTHER team in the
/// game before we treat it as a fully-swapped game. The clean Duke/Kentucky and
/// Yale/California swaps are 100%; 0.80 tolerates a stray unresolved/over-merged
/// player on one side without admitting a partial mistag.
pub(crate) const SWAPPED_GAME_MIN_CROSS_SHARE: f64 = 0.80;

/// Correct games whose two teams' identities are swapped at the SOURCE (issue
/// #119). NatStat occasionally labels a game's two rosters, scores, and box rows
/// onto each other's team — e.g. the 2018 Champions Classic (game 1083775) is
/// stored as Duke 84 / Kentucky 118 with Kentucky's players under "Duke", when
/// Duke actually won 118-84 with Zion. [[reconcile_player_teams]] already fixes
/// the season-roster `team_id` (so the player shows on the right team), but the
/// GAME itself still has the labels crossed: wrong winner, and each team's box
/// row → four factors → AdjEM / W-L is its opponent's.
///
/// Within a swapped game the two clusters are internally consistent (the 84-point
/// box genuinely goes with Kentucky's roster) — only the team LABEL is crossed —
/// so the fix is a pure relabel: swap `home`/`away` on `games` (scores stay with
/// their physical side), swap the box-stat columns between the two
/// `team_game_stats` rows (keeping `team_id` fixed — an in-place `team_id` swap
/// trips the `(team_id, game_id)` unique index), and point each `player_game_stats`
/// row at the player's reconciled real team. Downstream steps (four factors, W-L,
/// AdjEM) then recompute from the corrected box rows.
///
/// Detection is conservative: only 2-team games where BOTH sides are
/// `SWAPPED_GAME_MIN_CROSS_SHARE`+ the other team's players (by reconciled
/// `players.team_id`). Idempotent — a relabeled game no longer matches. Must run
/// after `reconcile_player_teams` (needs the real team) and before the four
/// factors / W-L / AdjEM steps.
pub async fn correct_swapped_games(pool: &PgPool, season: i32) -> Result<u64, sqlx::Error> {
    let swapped: Vec<Uuid> = sqlx::query_scalar(
        r#"
        WITH gt AS (
            SELECT pgs.game_id, pgs.team_id AS labeled, pl.team_id AS real_team, COUNT(*) AS n
            FROM player_game_stats pgs
            JOIN players pl ON pl.id = pgs.player_id
            WHERE pgs.season = $1
            GROUP BY pgs.game_id, pgs.team_id, pl.team_id
        ),
        two_team AS (
            SELECT game_id FROM team_game_stats
            WHERE season = $1 GROUP BY game_id HAVING COUNT(DISTINCT team_id) = 2
        ),
        sides AS (
            SELECT game_id, labeled,
                   SUM(n) AS tot,
                   SUM(n) FILTER (WHERE real_team IS DISTINCT FROM labeled) AS mis
            FROM gt
            WHERE game_id IN (SELECT game_id FROM two_team)
            GROUP BY game_id, labeled
        )
        SELECT game_id FROM sides
        GROUP BY game_id
        HAVING COUNT(*) = 2
           AND MIN(mis::float8 / NULLIF(tot, 0)) >= $2
        "#,
    )
    .bind(season)
    .bind(SWAPPED_GAME_MIN_CROSS_SHARE)
    .fetch_all(pool)
    .await?;

    if swapped.is_empty() {
        return Ok(0);
    }

    let mut tx = pool.begin().await?;

    // 1. games: swap home <-> away (RHS reads OLD values, so this swaps in one
    //    statement). Scores stay with their physical side, so the result flips.
    sqlx::query(
        "UPDATE games SET home_team_id = away_team_id, away_team_id = home_team_id \
         WHERE id = ANY($1)",
    )
    .bind(&swapped)
    .execute(&mut *tx)
    .await?;

    // 2. team_game_stats: swap the box-stat columns between the two rows (team_id
    //    fixed). The self-join reads the partner row's ORIGINAL values.
    //    `t2.season = t1.season` is load-bearing, not cosmetic: a game_id can
    //    carry team_game_stats rows in more than one season (a NatStat duplicate
    //    with a typo'd date lands the same game in two seasons — see the memo on
    //    `repair_phantom_swapped_games`), and without it the self-join would pair
    //    this season's row with the OTHER season's partner and corrupt its box.
    sqlx::query(
        "UPDATE team_game_stats t1 SET
             minutes = t2.minutes, points = t2.points,
             fgm = t2.fgm, fga = t2.fga, tpm = t2.tpm, tpa = t2.tpa,
             ftm = t2.ftm, fta = t2.fta,
             off_rebounds = t2.off_rebounds, def_rebounds = t2.def_rebounds,
             total_rebounds = t2.total_rebounds,
             assists = t2.assists, steals = t2.steals, blocks = t2.blocks,
             turnovers = t2.turnovers, fouls = t2.fouls
         FROM team_game_stats t2
         WHERE t1.game_id = t2.game_id AND t1.team_id <> t2.team_id
           AND t2.season = t1.season
           AND t1.game_id = ANY($1)",
    )
    .bind(&swapped)
    .execute(&mut *tx)
    .await?;

    // 3. team_game_stats: recompute is_home / win from the corrected games row and
    //    the now-swapped points (compute_derived_game_fields also rederives W-L,
    //    but keep this row self-consistent immediately). Same cross-season guard as
    //    step 2 (`opp.season = tgs.season`), so the winner is decided against this
    //    season's opponent row, never a same-game_id row bled in from another season.
    sqlx::query(
        "UPDATE team_game_stats tgs SET
             is_home = (tgs.team_id = g.home_team_id),
             win = (tgs.points > opp.points)
         FROM games g, team_game_stats opp
         WHERE tgs.game_id = g.id
           AND opp.game_id = tgs.game_id AND opp.team_id <> tgs.team_id
           AND opp.season = tgs.season
           AND tgs.game_id = ANY($1)",
    )
    .bind(&swapped)
    .execute(&mut *tx)
    .await?;

    // 4. player_game_stats: point each row at the player's reconciled real team;
    //    opponent + is_home from the corrected games row. The IN-guard leaves any
    //    over-merged phantom (a player whose real team isn't in this game) alone.
    sqlx::query(
        "UPDATE player_game_stats pgs SET
             team_id = pl.team_id,
             opponent_id = CASE WHEN pl.team_id = g.home_team_id
                                THEN g.away_team_id ELSE g.home_team_id END,
             is_home = (pl.team_id = g.home_team_id)
         FROM players pl, games g
         WHERE pgs.player_id = pl.id AND pgs.game_id = g.id
           AND pgs.game_id = ANY($1)
           AND pl.team_id IN (g.home_team_id, g.away_team_id)",
    )
    .bind(&swapped)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    let n = swapped.len() as u64;
    info!(
        season,
        corrected = n,
        "corrected source-swapped games (team labels)"
    );
    Ok(n)
}

/// Minimum share of EACH side's box rows that must resolve to an opponent player
/// before a game is treated as a phantom-swap. Mirrors `SWAPPED_GAME_MIN_CROSS_SHARE`;
/// 0.80 tolerates a genuine 1-game walk-on or a stray non-phantom row on a side.
pub(crate) const PHANTOM_SWAP_MIN_RESOLVE_SHARE: f64 = 0.80;

/// Repair fully-swapped games that NatStat delivered with brand-new "phantom"
/// player ids (issue #140). A worse variant of [[correct_swapped_games]]: NatStat
/// not only crossed the two rosters/scores onto each other's team, it minted a
/// fresh natstat id for every player that appears in NO other game. Because each
/// phantom's only box row is this one game, `reconcile_player_teams` reconciles it
/// to the (wrong) labeled team, so the cross-tag detector in `correct_swapped_games`
/// sees no displacement and the game slips through — leaving e.g. Virginia's 2025
/// roster full of Villanova players (game 1265803, 2024-11-15, where the box says
/// Villanova won 70-60 but Virginia actually won 70-60).
///
/// Each phantom is a duplicate of a real human on the OPPONENT team. We re-identify
/// them by name against the opponent roster: exact normalized name first, then a
/// unique last-name match (catches nickname / spelling / suffix variants the exact
/// match misses — "DK Thorn"→"Dekedran Thorn", "Tobi Lawal"→"Toibu Lawal", "Ace
/// Baldwin Jr."→"Ace Baldwin"), disambiguating by first name when a surname is
/// shared. A phantom with no opponent counterpart is a GENUINE 1-game player caught
/// in the swap (e.g. a walk-on whose only appearance is this game) — it is re-teamed
/// to the opponent, not merged away.
///
/// Detection is conservative: only 2-team games where BOTH sides have
/// `PHANTOM_SWAP_MIN_RESOLVE_SHARE`+ of their box rows resolving to the opponent
/// roster (and at least 3 such rows a side). For each such game this: reattaches
/// every phantom's `player_game_stats`, `play_by_play`, and `torvik_player_stats`
/// rows to the real counterpart; relabels the game exactly as `correct_swapped_games`
/// does (swap `home`/`away`, swap the `team_game_stats` stat columns, re-derive
/// is_home/win) plus the box-row and play-by-play team side (and PBP running score /
/// onfloor columns); re-teams genuine phantoms; and deletes the now-orphaned phantom
/// players (their `player_archetypes` / `player_rapm` cascade). Idempotent — once
/// merged the phantoms are gone, so a re-run (or a future re-ingest that re-mints
/// them) self-heals. Must run after `reconcile_player_teams` and before
/// `compute_player_season_stats` / four factors / W-L / AdjEM.
pub async fn repair_phantom_swapped_games(pool: &PgPool, season: i32) -> Result<u64, sqlx::Error> {
    let mut tx = pool.begin().await?;

    // Build the phantom -> real mapping for every gated swapped game. `real_id`
    // is NULL for a genuine 1-game player (no opponent counterpart). The name
    // normalization strips punctuation and a trailing Jr./Sr./II–IV suffix; the
    // last-name fallback only fires for a unique surname or a first-name match.
    sqlx::query(
        r#"
        CREATE TEMP TABLE _phantom_swap_map ON COMMIT DROP AS
        WITH np AS (
            SELECT p.id, p.team_id,
                   regexp_replace(lower(p.name),'[^a-z0-9]','','g') AS nn,
                   lower(regexp_replace(split_part(
                       regexp_replace(p.name,'( Jr\.?| Sr\.?| III| II| IV)$','','i'),' ',
                       array_length(string_to_array(
                           regexp_replace(p.name,'( Jr\.?| Sr\.?| III| II| IV)$','','i'),' '),1)),
                       '[^a-z0-9]','','g')) AS ln,
                   lower(split_part(p.name,' ',1)) AS fn,
                   (SELECT count(*) FROM player_game_stats x WHERE x.player_id=p.id) AS gp
            FROM players p WHERE p.season = $1
        ),
        games2 AS (
            SELECT game_id FROM team_game_stats WHERE season = $1
            GROUP BY game_id HAVING count(DISTINCT team_id) = 2
        ),
        ph AS (
            SELECT pgs.id AS pgs_id, pgs.game_id, np.id AS phantom_pid, np.nn, np.ln, np.fn,
                   -- season-scoped: a game_id can carry team_game_stats rows in
                   -- more than one season (a NatStat duplicate with a typo'd date
                   -- lands the same game in two seasons), so without this filter
                   -- the scalar subquery returns >1 opponent row and aborts the
                   -- whole compute. The pairing we want is always this season's.
                   (SELECT tg.team_id FROM team_game_stats tg
                    WHERE tg.game_id = pgs.game_id AND tg.team_id <> pgs.team_id
                      AND tg.season = $1) AS opp_team
            FROM player_game_stats pgs
            JOIN np ON np.id = pgs.player_id
            WHERE pgs.season = $1 AND np.gp = 1 AND pgs.game_id IN (SELECT game_id FROM games2)
        ),
        resolved AS (
            SELECT ph.*, COALESCE(
                (SELECT r.id FROM np r
                  WHERE r.team_id = ph.opp_team AND r.gp > 1 AND r.nn = ph.nn LIMIT 1),
                (SELECT r.id FROM np r
                  WHERE r.team_id = ph.opp_team AND r.gp > 1 AND r.ln = ph.ln
                    AND ((SELECT count(*) FROM np r2
                          WHERE r2.team_id = ph.opp_team AND r2.gp > 1 AND r2.ln = ph.ln) = 1
                         OR r.fn = ph.fn)
                  LIMIT 1)
            ) AS real_id
            FROM ph
        ),
        gate AS (
            SELECT game_id FROM (
                SELECT pgs.game_id, pgs.team_id,
                       count(*) AS box,
                       count(*) FILTER (WHERE r.real_id IS NOT NULL) AS res
                FROM player_game_stats pgs
                LEFT JOIN resolved r ON r.pgs_id = pgs.id
                WHERE pgs.season = $1 AND pgs.game_id IN (SELECT game_id FROM games2)
                GROUP BY pgs.game_id, pgs.team_id
            ) s
            GROUP BY game_id
            HAVING count(*) = 2 AND min(res::float8 / box) >= $2 AND min(res) >= 3
        )
        SELECT game_id, pgs_id, phantom_pid, opp_team, real_id
        FROM resolved WHERE game_id IN (SELECT game_id FROM gate)
        "#,
    )
    .bind(season)
    .bind(PHANTOM_SWAP_MIN_RESOLVE_SHARE)
    .execute(&mut *tx)
    .await?;

    let games: i64 = sqlx::query_scalar("SELECT count(DISTINCT game_id) FROM _phantom_swap_map")
        .fetch_one(&mut *tx)
        .await?;
    if games == 0 {
        tx.commit().await?;
        return Ok(0);
    }

    // 1. Reattach the phantom's box row to the real counterpart. The NOT EXISTS
    //    guard protects the (player_id, game_id) unique index (the real player is
    //    absent from this game, so it never trips — but stay defensive).
    sqlx::query(
        "UPDATE player_game_stats pgs SET player_id = m.real_id
         FROM _phantom_swap_map m
         WHERE pgs.id = m.pgs_id AND m.real_id IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM player_game_stats z
                           WHERE z.player_id = m.real_id AND z.game_id = m.game_id)",
    )
    .execute(&mut *tx)
    .await?;

    // 2. Reattach play-by-play actor rows from the phantom to the real counterpart.
    //    Not game-scoped: the phantom id also leaks into other games' play-by-play
    //    (the human's PBP got split across the real and phantom ids), so consolidate
    //    every phantom play onto the real player — and so the delete below isn't
    //    blocked by a stray reference.
    sqlx::query(
        "UPDATE play_by_play pb SET player_id = m.real_id
         FROM _phantom_swap_map m
         WHERE pb.player_id = m.phantom_pid AND m.real_id IS NOT NULL",
    )
    .execute(&mut *tx)
    .await?;

    // 3. Torvik per-season rows: drop a phantom's row if the real player already
    //    has one this season (avoid a duplicate), otherwise repoint it to the real.
    sqlx::query(
        "DELETE FROM torvik_player_stats t USING _phantom_swap_map m
         WHERE t.player_id = m.phantom_pid AND m.real_id IS NOT NULL
           AND EXISTS (SELECT 1 FROM torvik_player_stats t2
                       WHERE t2.player_id = m.real_id AND t2.season = t.season)",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE torvik_player_stats t SET player_id = m.real_id
         FROM _phantom_swap_map m
         WHERE t.player_id = m.phantom_pid AND m.real_id IS NOT NULL",
    )
    .execute(&mut *tx)
    .await?;

    // 4. Relabel the game: swap home <-> away (scores stay with their physical
    //    side, so the result flips) — identical to correct_swapped_games.
    sqlx::query(
        "UPDATE games SET home_team_id = away_team_id, away_team_id = home_team_id
         WHERE id IN (SELECT DISTINCT game_id FROM _phantom_swap_map)",
    )
    .execute(&mut *tx)
    .await?;

    // 5. team_game_stats: swap the box-stat columns between the two rows (team_id
    //    fixed), then re-derive is_home / win from the corrected games row.
    sqlx::query(
        "UPDATE team_game_stats t1 SET
             minutes = t2.minutes, points = t2.points,
             fgm = t2.fgm, fga = t2.fga, tpm = t2.tpm, tpa = t2.tpa,
             ftm = t2.ftm, fta = t2.fta,
             off_rebounds = t2.off_rebounds, def_rebounds = t2.def_rebounds,
             total_rebounds = t2.total_rebounds,
             assists = t2.assists, steals = t2.steals, blocks = t2.blocks,
             turnovers = t2.turnovers, fouls = t2.fouls
         FROM team_game_stats t2
         WHERE t1.game_id = t2.game_id AND t1.team_id <> t2.team_id
           AND t2.season = t1.season
           AND t1.game_id IN (SELECT DISTINCT game_id FROM _phantom_swap_map)",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE team_game_stats tgs SET
             is_home = (tgs.team_id = g.home_team_id),
             win = (tgs.points > opp.points)
         FROM games g, team_game_stats opp
         WHERE tgs.game_id = g.id
           AND opp.game_id = tgs.game_id AND opp.team_id <> tgs.team_id
           AND opp.season = tgs.season
           AND tgs.game_id IN (SELECT DISTINCT game_id FROM _phantom_swap_map)",
    )
    .execute(&mut *tx)
    .await?;

    // 6. Re-team EVERY box row in the swapped games to the game's other team — a
    //    full swap crosses all rows, including merged phantoms (now the real
    //    player), genuine phantoms, AND the occasional non-phantom real player who
    //    happened to play that game (gp>1, so not in the map — e.g. a walk-on whose
    //    box line would otherwise strand on the wrong team and split his season
    //    stats into a spurious second per-team row). Flip via the games row: its
    //    two teams are fixed (only the home/away role swapped in step 4), so a box
    //    labeled A becomes B and vice versa, and opponent_id becomes the old label.
    //    A stray play tagged to neither team is left alone by the IN-guard.
    sqlx::query(
        "UPDATE player_game_stats pgs SET
             team_id = CASE WHEN pgs.team_id = g.home_team_id
                            THEN g.away_team_id ELSE g.home_team_id END,
             opponent_id = pgs.team_id,
             is_home = (pgs.team_id = g.away_team_id)
         FROM games g
         WHERE g.id = pgs.game_id
           AND pgs.team_id IN (g.home_team_id, g.away_team_id)
           AND pgs.game_id IN (SELECT DISTINCT game_id FROM _phantom_swap_map)",
    )
    .execute(&mut *tx)
    .await?;

    // 7. Play-by-play team side: flip each tagged play between the game's two
    //    teams (via the games row, so it's deterministic even when a stray play is
    //    tagged to neither team — left untouched), and swap the home/visitor
    //    running-score and onfloor columns to match the relabeled sides.
    sqlx::query(
        "UPDATE play_by_play pb SET
             team_id = CASE WHEN pb.team_id = g.home_team_id THEN g.away_team_id
                            WHEN pb.team_id = g.away_team_id THEN g.home_team_id
                            ELSE pb.team_id END,
             score_home = pb.score_vis, score_vis = pb.score_home,
             score_diff = -pb.score_diff,
             onfloor_home = pb.onfloor_vis, onfloor_vis = pb.onfloor_home
         FROM games g
         WHERE g.id = pb.game_id
           AND pb.game_id IN (SELECT DISTINCT game_id FROM _phantom_swap_map)",
    )
    .execute(&mut *tx)
    .await?;

    // 8. Re-team genuine phantoms (no counterpart) onto the opponent so their
    //    roster row is correct; merged phantoms are deleted below instead.
    sqlx::query(
        "UPDATE players p SET team_id = m.opp_team
         FROM _phantom_swap_map m
         WHERE p.id = m.phantom_pid AND m.real_id IS NULL",
    )
    .execute(&mut *tx)
    .await?;

    // 9. Delete the now-orphaned phantom duplicates (box / PBP / torvik rows have
    //    been reattached). Their player_archetypes / player_rapm cascade; clear the
    //    stale per-team season line first (RESTRICT). Guard against any phantom
    //    that still owns a box row (a tripped unique-index guard in step 1).
    sqlx::query(
        "DELETE FROM player_season_stats WHERE player_id IN
            (SELECT phantom_pid FROM _phantom_swap_map WHERE real_id IS NOT NULL)",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "DELETE FROM player_percentiles WHERE player_id IN
            (SELECT phantom_pid FROM _phantom_swap_map WHERE real_id IS NOT NULL)",
    )
    .execute(&mut *tx)
    .await?;
    let deleted = sqlx::query(
        "DELETE FROM players WHERE id IN
            (SELECT phantom_pid FROM _phantom_swap_map WHERE real_id IS NOT NULL)
         AND NOT EXISTS (SELECT 1 FROM player_game_stats z WHERE z.player_id = players.id)
         AND NOT EXISTS (SELECT 1 FROM play_by_play z WHERE z.player_id = players.id)",
    )
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    let n = games as u64;
    info!(
        season,
        games = n,
        merged_phantoms = deleted.rows_affected(),
        "repaired phantom-swapped games (issue #140)"
    );
    Ok(n)
}

/// Reattach box-score rows that NatStat stamped with the WRONG same-name player's
/// id. Common-name collisions occasionally arrive with a box line carrying the
/// *other* same-name player's natstat id — e.g. two "Jake Davis" in 2026, one at
/// Illinois (natstat 87832802) and one at Cal Poly (87913427), where two of Cal
/// Poly Davis's early box lines came in stamped 87832802. `games.rs` resolves a
/// player purely by natstat_id, so it files those rows under the wrong human; the
/// result is a spurious second per-team `player_season_stats` row (issue #138 —
/// Jake Davis showing 2 GP on his progression page) and 2 missing games on the
/// real Cal Poly Davis.
///
/// The fingerprint is precise: a `player_game_stats` row sits on a team that is
/// NOT its owner's reconciled majority team, while a DISTINCT player with the SAME
/// name genuinely rosters to that team in that season. Those rows belong to the
/// sibling — reattach them. Genuine mid-season transfers are untouched: a
/// transferring human keeps one natstat_id, so their foreign-team rows have no
/// same-name sibling rostered to that team and never match (DB-wide this fires on
/// 54 rows / 25 player-seasons; the other ~950 foreign-team rows are real
/// transfers, all correctly left alone).
///
/// Conservative on every axis — only fires when exactly one such sibling exists
/// and the sibling has no row for that game (so the reattach can't trip the
/// `(player_id, game_id)` unique index). Idempotent: once reattached the row's
/// team equals its new owner's team, so it no longer looks foreign. Must run AFTER
/// `reconcile_player_teams` (needs the majority `team_id` that defines "foreign")
/// and BEFORE `compute_player_season_stats`.
pub async fn reattach_misidentified_players(
    pool: &PgPool,
    season: i32,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        r#"
        WITH sibling AS (
            SELECT pgs.id AS pgs_id,
                   pgs.game_id,
                   (array_agg(b.id))[1] AS correct_player_id
            FROM player_game_stats pgs
            JOIN players a ON a.id = pgs.player_id
            JOIN players b ON b.name = a.name
                          AND b.season = pgs.season
                          AND b.id <> a.id
                          AND b.team_id = pgs.team_id
            WHERE pgs.season = $1
              AND a.team_id IS NOT NULL
              AND pgs.team_id IS DISTINCT FROM a.team_id
            GROUP BY pgs.id, pgs.game_id
            -- only when the real owner is unambiguous (one same-name sibling on T)
            HAVING COUNT(DISTINCT b.id) = 1
        )
        UPDATE player_game_stats p
        SET player_id = s.correct_player_id
        FROM sibling s
        WHERE p.id = s.pgs_id
          -- guard the (player_id, game_id) unique index
          AND NOT EXISTS (
                SELECT 1 FROM player_game_stats x
                WHERE x.player_id = s.correct_player_id
                  AND x.game_id = s.game_id
          )
        "#,
    )
    .bind(season)
    .execute(pool)
    .await?;
    let reattached = result.rows_affected();
    if reattached > 0 {
        info!(
            season,
            reattached, "reattached box rows stamped with a wrong same-name player's natstat id"
        );
    }
    Ok(reattached)
}

/// Backfill derived columns on player_game_stats that can be computed from existing data.
pub async fn backfill_game_stats(pool: &PgPool) -> Result<u64, sqlx::Error> {
    // Scrub fake rebound zeros. NatStat omits rebound data for ~68% of games
    // by returning `reb=0` for every player record. The ingest layer nulls
    // `total_rebounds` when `reb=0` AND `oreb>0` (impossible), but leaves
    // `total_rebounds=0` for players with `oreb=0` in the same game.
    //
    // Only null out rows with `total_rebounds=0` in games that have the
    // impossible pattern — don't touch rows where Torvik backfill has
    // already provided real rebound data (total_rebounds > 0).
    let r0 = sqlx::query(
        "UPDATE player_game_stats pgs
         SET total_rebounds = NULL,
             def_rebounds = NULL
         WHERE pgs.game_id IN (
             SELECT DISTINCT game_id
             FROM player_game_stats
             WHERE total_rebounds IS NULL AND off_rebounds > 0
         )
         AND pgs.total_rebounds = 0",
    )
    .execute(pool)
    .await?;

    // def_rebounds = total_rebounds - off_rebounds (NatStat "reb" = total rebounds;
    // ingestion now maps reb → total_rebounds and derives def_rebounds = total - oreb.
    // This backfill catches any rows where def_rebounds is NULL but can be derived.)
    let r1 = sqlx::query(
        "UPDATE player_game_stats
         SET def_rebounds = total_rebounds - off_rebounds
         WHERE total_rebounds IS NOT NULL
           AND off_rebounds IS NOT NULL
           AND total_rebounds >= off_rebounds
           AND def_rebounds IS NULL",
    )
    .execute(pool)
    .await?;

    // ast_to_ratio = assists / turnovers (guard against div by zero)
    let r2 = sqlx::query(
        "UPDATE player_game_stats
         SET ast_to_ratio = CASE
             WHEN turnovers > 0 THEN assists::float / turnovers
             WHEN assists > 0 THEN assists::float
             ELSE 0.0
         END
         WHERE assists IS NOT NULL
           AND turnovers IS NOT NULL
           AND ast_to_ratio IS NULL",
    )
    .execute(pool)
    .await?;

    // game_score (John Hollinger formula):
    // GmSc = PTS + 0.4*FGM - 0.7*FGA - 0.4*(FTA-FTM) + 0.7*OREB + 0.3*DREB
    //        + STL + 0.7*AST + 0.7*BLK - 0.4*PF - TOV
    let r3 = sqlx::query(
        "UPDATE player_game_stats
         SET game_score = ROUND((
             COALESCE(points, 0)
             + 0.4 * COALESCE(fgm, 0)
             - 0.7 * COALESCE(fga, 0)
             - 0.4 * (COALESCE(fta, 0) - COALESCE(ftm, 0))
             + 0.7 * COALESCE(off_rebounds, 0)
             + 0.3 * COALESCE(def_rebounds, total_rebounds::int - COALESCE(off_rebounds, 0), 0)
             + COALESCE(steals, 0)
             + 0.7 * COALESCE(assists, 0)
             + 0.7 * COALESCE(blocks, 0)
             - 0.4 * COALESCE(fouls, 0)
             - COALESCE(turnovers, 0)
         )::numeric, 1)::float
         WHERE points IS NOT NULL
           AND game_score IS NULL",
    )
    .execute(pool)
    .await?;

    let total = r0.rows_affected() + r1.rows_affected() + r2.rows_affected() + r3.rows_affected();
    info!(
        scrubbed_fake_reb_zeros = r0.rows_affected(),
        def_rebounds = r1.rows_affected(),
        ast_to_ratio = r2.rows_affected(),
        game_score = r3.rows_affected(),
        "backfilled derived game stats"
    );
    Ok(total)
}

/// Estimate missing team_game_stats.def_rebounds from the box score.
///
/// When NatStat's `reb` field is missing (NULL after ingestion guard), we can estimate
/// defensive rebounds using: DREB ≈ opponent_missed_FGA - opponent_OREB.
///
/// Validated against 3,178 games with real data: correlation=0.840, MAE=2.38, bias=-0.86.
/// This fills ~69% of team games that would otherwise have NULL DREB, giving the four
/// factors (ORB%/DRB%) calculation full coverage instead of a sparse ~31% sample.
pub async fn estimate_missing_team_rebounds(
    pool: &PgPool,
    season: i32,
) -> Result<u64, sqlx::Error> {
    // Estimate def_rebounds from opponent's missed field goals minus opponent's offensive rebounds.
    // Also backfill total_rebounds = off_rebounds + estimated def_rebounds.
    let result = sqlx::query(
        "UPDATE team_game_stats tgs SET
            def_rebounds = GREATEST((opp.fga - opp.fgm) - opp.off_rebounds, 0),
            total_rebounds = tgs.off_rebounds + GREATEST((opp.fga - opp.fgm) - opp.off_rebounds, 0)
        FROM team_game_stats opp
        WHERE opp.game_id = tgs.game_id
          AND opp.team_id = tgs.opponent_id
          AND tgs.season = $1
          AND tgs.def_rebounds IS NULL
          AND tgs.off_rebounds IS NOT NULL
          AND opp.fga IS NOT NULL
          AND opp.fgm IS NOT NULL
          AND opp.off_rebounds IS NOT NULL",
    )
    .bind(season)
    .execute(pool)
    .await?;

    info!(
        count = result.rows_affected(),
        season, "estimated missing team defensive rebounds from box score"
    );
    Ok(result.rows_affected())
}

/// Compute player_season_stats by aggregating player_game_stats.
///
/// **Unit conventions** (carry through to API consumers and ML features):
/// - Shooting splits (`fg_pct`, `tp_pct`, `ft_pct`, `effective_fg_pct`,
///   `true_shooting_pct`) are stored as **fractions** (0.0–1.0).
/// - Rate stats (`usage_rate`, `ast_pct`, `tov_pct`, `ft_rate`) are also
///   stored as **fractions**, despite their `_pct` names — multiply by 100
///   to compare against Torvik or other percent-scaled sources.
/// - Possession-based percentages (`orb_pct`, `drb_pct`, `stl_pct`, `blk_pct`)
///   are stored as **percent** (0–100), matching Basketball Reference convention.
pub async fn compute_player_season_stats(pool: &PgPool, season: i32) -> Result<u64, sqlx::Error> {
    // Clear existing for this season so we recompute cleanly
    sqlx::query("DELETE FROM player_season_stats WHERE season = $1")
        .bind(season)
        .execute(pool)
        .await?;

    let result = sqlx::query(
        "INSERT INTO player_season_stats (
            id, player_id, team_id, season,
            games_played, games_started, minutes_per_game,
            ppg, rpg, apg, spg, bpg, topg, fpg,
            fg_pct, tp_pct, ft_pct, effective_fg_pct, true_shooting_pct,
            usage_rate, ast_pct, tov_pct, orb_pct, drb_pct, stl_pct, blk_pct,
            ft_rate
        )
        SELECT
            gen_random_uuid(),
            pgs.player_id,
            pgs.team_id,
            pgs.season,
            -- Games
            COUNT(*),
            COUNT(*) FILTER (WHERE pgs.starter = true),
            ROUND(AVG(pgs.minutes)::numeric, 1),
            -- Per-game averages
            ROUND(AVG(pgs.points)::numeric, 1),
            ROUND(AVG(pgs.total_rebounds)::numeric, 1),
            ROUND(AVG(pgs.assists)::numeric, 1),
            ROUND(AVG(pgs.steals)::numeric, 1),
            ROUND(AVG(pgs.blocks)::numeric, 1),
            ROUND(AVG(pgs.turnovers)::numeric, 1),
            ROUND(AVG(pgs.fouls)::numeric, 1),
            -- Shooting percentages (season totals, not avg of per-game pcts)
            CASE WHEN SUM(pgs.fga) > 0
                THEN ROUND((SUM(pgs.fgm)::float / SUM(pgs.fga))::numeric, 3)
                ELSE NULL END,
            CASE WHEN SUM(pgs.tpa) > 0
                THEN ROUND((SUM(pgs.tpm)::float / SUM(pgs.tpa))::numeric, 3)
                ELSE NULL END,
            CASE WHEN SUM(pgs.fta) > 0
                THEN ROUND((SUM(pgs.ftm)::float / SUM(pgs.fta))::numeric, 3)
                ELSE NULL END,
            -- eFG% = (FGM + 0.5 * 3PM) / FGA
            CASE WHEN SUM(pgs.fga) > 0
                THEN ROUND(((SUM(pgs.fgm) + 0.5 * SUM(COALESCE(pgs.tpm, 0)))::float / SUM(pgs.fga))::numeric, 3)
                ELSE NULL END,
            -- TS% = PTS / (2 * (FGA + 0.44 * FTA))
            CASE WHEN (SUM(pgs.fga) + 0.44 * SUM(COALESCE(pgs.fta, 0))) > 0
                THEN ROUND((SUM(pgs.points)::float / (2.0 * (SUM(pgs.fga) + 0.44 * SUM(COALESCE(pgs.fta, 0)))))::numeric, 3)
                ELSE NULL END,
            -- USG% (Basketball Reference): 100 × ((Plays × Tm_MP/5) / (MP × Tm_Plays))
            -- where Plays = FGA + 0.44×FTA + TOV. Stored as a fraction (multiply by 100 for percent).
            -- Reads team totals from team_game_stats (populated for every ingested season)
            -- instead of pgs.team_fga / team_fta / team_turnovers (denormalized columns the
            -- bootstrap-csv path doesn't populate for pre-2021 seasons).
            CASE WHEN SUM(pgs.minutes) > 0
                  AND SUM(COALESCE(tgs.fga, 0) + 0.44 * COALESCE(tgs.fta, 0)
                          + COALESCE(tgs.turnovers, 0)) > 0
                THEN ROUND((
                    (SUM(pgs.fga + 0.44 * COALESCE(pgs.fta, 0) + COALESCE(pgs.turnovers, 0))::float
                        * (SUM(COALESCE(tgs.minutes, 200))::float / 5.0))
                    / (SUM(pgs.minutes)::float
                        * SUM(COALESCE(tgs.fga, 0) + 0.44 * COALESCE(tgs.fta, 0)
                              + COALESCE(tgs.turnovers, 0))::float)
                )::numeric, 3)
                ELSE NULL END,
            -- AST% (Basketball Reference): AST / ((MP / (Team_MP / 5)) × Team_FGM − Player_FGM)
            -- Stored as a fraction (multiply by 100 for percent).
            -- Reads team FGM from team_game_stats (authoritative, populated for every
            -- ingested season) instead of pgs.team_fgm (NatStat playerperfs passthrough,
            -- which 2024 and earlier seasons may be missing).
            CASE WHEN (5.0 * SUM(pgs.minutes)::float * SUM(COALESCE(tgs.fgm, 0))::float
                       / NULLIF(SUM(COALESCE(tgs.minutes, 200))::float, 0)
                       - SUM(pgs.fgm)::float) > 0
                THEN ROUND((SUM(pgs.assists)::float / (
                    5.0 * SUM(pgs.minutes)::float * SUM(COALESCE(tgs.fgm, 0))::float
                        / NULLIF(SUM(COALESCE(tgs.minutes, 200))::float, 0)
                    - SUM(pgs.fgm)::float
                ))::numeric, 3)
                ELSE NULL END,
            -- TOV% = TOV / (FGA + 0.44 * FTA + TOV)
            CASE WHEN (SUM(pgs.fga) + 0.44 * SUM(COALESCE(pgs.fta, 0)) + SUM(COALESCE(pgs.turnovers, 0))) > 0
                THEN ROUND((SUM(COALESCE(pgs.turnovers, 0))::float /
                    (SUM(pgs.fga) + 0.44 * SUM(COALESCE(pgs.fta, 0)) + SUM(COALESCE(pgs.turnovers, 0))))::numeric, 3)
                ELSE NULL END,
            -- ORB% = 100 * (ORB * (Tm MP / 5)) / (MP * (Tm ORB + Opp DRB))
            CASE WHEN SUM(pgs.minutes) > 0
                      AND SUM(COALESCE(tgs.off_rebounds, 0) + COALESCE(opp.def_rebounds, 0)) > 0
                THEN ROUND((100.0 * SUM(COALESCE(pgs.off_rebounds, 0))::float
                    * (SUM(COALESCE(tgs.minutes, 200))::float / 5.0)
                    / (SUM(pgs.minutes)::float
                    * SUM(COALESCE(tgs.off_rebounds, 0) + COALESCE(opp.def_rebounds, 0))::float))::numeric, 1)
                ELSE NULL END,
            -- DRB% = 100 * (DRB * (Tm MP / 5)) / (MP * (Tm DRB + Opp ORB))
            CASE WHEN SUM(pgs.minutes) > 0
                      AND SUM(COALESCE(tgs.def_rebounds, 0) + COALESCE(opp.off_rebounds, 0)) > 0
                THEN ROUND((100.0 * SUM(COALESCE(pgs.def_rebounds, 0))::float
                    * (SUM(COALESCE(tgs.minutes, 200))::float / 5.0)
                    / (SUM(pgs.minutes)::float
                    * SUM(COALESCE(tgs.def_rebounds, 0) + COALESCE(opp.off_rebounds, 0))::float))::numeric, 1)
                ELSE NULL END,
            -- STL% = 100 * (STL * (Tm MP / 5)) / (MP * Opp Poss)
            -- Opp Poss ≈ Opp FGA - Opp ORB + Opp TOV + 0.44 * Opp FTA
            CASE WHEN SUM(pgs.minutes) > 0
                      AND SUM(COALESCE(opp.fga, 0) - COALESCE(opp.off_rebounds, 0)
                            + COALESCE(opp.turnovers, 0) + 0.44 * COALESCE(opp.fta, 0)) > 0
                THEN ROUND((100.0 * SUM(COALESCE(pgs.steals, 0))::float
                    * (SUM(COALESCE(tgs.minutes, 200))::float / 5.0)
                    / (SUM(pgs.minutes)::float
                    * SUM(COALESCE(opp.fga, 0)::float - COALESCE(opp.off_rebounds, 0)::float
                        + COALESCE(opp.turnovers, 0)::float + 0.44 * COALESCE(opp.fta, 0)::float)))::numeric, 1)
                ELSE NULL END,
            -- BLK% = 100 * (BLK * (Tm MP / 5)) / (MP * (Opp FGA - Opp 3PA))
            CASE WHEN SUM(pgs.minutes) > 0
                      AND SUM(COALESCE(opp.fga, 0) - COALESCE(opp.tpa, 0)) > 0
                THEN ROUND((100.0 * SUM(COALESCE(pgs.blocks, 0))::float
                    * (SUM(COALESCE(tgs.minutes, 200))::float / 5.0)
                    / (SUM(pgs.minutes)::float
                    * SUM(COALESCE(opp.fga, 0) - COALESCE(opp.tpa, 0))::float))::numeric, 1)
                ELSE NULL END,
            -- FT Rate = FTA / FGA
            CASE WHEN SUM(pgs.fga) > 0
                THEN ROUND((SUM(COALESCE(pgs.fta, 0))::float / SUM(pgs.fga)::float)::numeric, 3)
                ELSE NULL END
        FROM player_game_stats pgs
        LEFT JOIN team_game_stats tgs
            ON tgs.game_id = pgs.game_id AND tgs.team_id = pgs.team_id
        LEFT JOIN team_game_stats opp
            ON opp.game_id = pgs.game_id AND opp.team_id = pgs.opponent_id
        WHERE pgs.season = $1
          AND pgs.minutes IS NOT NULL
          AND pgs.minutes > 0
        GROUP BY pgs.player_id, pgs.team_id, pgs.season",
    )
    .bind(season)
    .execute(pool)
    .await?;

    info!(
        count = result.rows_affected(),
        season, "computed player season stats"
    );
    Ok(result.rows_affected())
}

/// Populate schedules table from games.
pub async fn compute_schedules(pool: &PgPool, season: i32) -> Result<u64, sqlx::Error> {
    // Clear existing for this season
    sqlx::query("DELETE FROM schedules WHERE season = $1")
        .bind(season)
        .execute(pool)
        .await?;

    // Insert home team perspective
    let r1 = sqlx::query(
        "INSERT INTO schedules (id, game_id, team_id, season, game_date, opponent_id,
         is_home, is_neutral, team_score, opponent_score)
        SELECT gen_random_uuid(), g.id, g.home_team_id, g.season, g.game_date,
               g.away_team_id, NOT g.is_neutral_site, g.is_neutral_site,
               g.home_score, g.away_score
        FROM games g
        WHERE g.season = $1
          AND g.home_team_id IS NOT NULL
        ON CONFLICT (game_id, team_id) DO NOTHING",
    )
    .bind(season)
    .execute(pool)
    .await?;

    // Insert away team perspective
    let r2 = sqlx::query(
        "INSERT INTO schedules (id, game_id, team_id, season, game_date, opponent_id,
         is_home, is_neutral, team_score, opponent_score)
        SELECT gen_random_uuid(), g.id, g.away_team_id, g.season, g.game_date,
               g.home_team_id, false, g.is_neutral_site,
               g.away_score, g.home_score
        FROM games g
        WHERE g.season = $1
          AND g.away_team_id IS NOT NULL
        ON CONFLICT (game_id, team_id) DO NOTHING",
    )
    .bind(season)
    .execute(pool)
    .await?;

    let total = r1.rows_affected() + r2.rows_affected();
    info!(total, season, "computed schedules");
    Ok(total)
}

/// Compute player percentile rankings across all players in a season.
/// Requires player_season_stats to be populated first.
pub async fn compute_player_percentiles(pool: &PgPool, season: i32) -> Result<u64, sqlx::Error> {
    // Clear existing
    sqlx::query("DELETE FROM player_percentiles WHERE season = $1")
        .bind(season)
        .execute(pool)
        .await?;

    // Rank players with meaningful minutes, on the season so far: the games
    // floor rises with the season (`queries::percentile_min_games`).
    let min_games = crate::queries::percentile_min_games(pool, season).await?;
    let result = sqlx::query(
        "INSERT INTO player_percentiles (
            id, player_id, season,
            ppg_pct, rpg_pct, apg_pct, spg_pct, bpg_pct,
            fg_pct_pct, tp_pct_pct, ft_pct_pct, effective_fg_pct_pct, true_shooting_pct_pct,
            usage_rate_pct, offensive_rating_pct, defensive_rating_pct,
            player_sos_pct,
            ast_pct_pct, tov_pct_pct, mpg_pct, topg_pct,
            orb_pct_pct, drb_pct_pct, stl_pct_pct, blk_pct_pct, ft_rate_pct,
            paint_rate_pct, paint_fg_pct_pct, perimeter_fg_pct_pct,
            transition_pts_per40_pct, second_chance_pts_per40_pct,
            points_off_turnovers_per40_pct, fouls_drawn_per40_pct
        )
        WITH best AS (
            SELECT DISTINCT ON (player_id)
                player_id, season, ppg, rpg, apg, spg, bpg,
                fg_pct, tp_pct, ft_pct, effective_fg_pct, true_shooting_pct,
                usage_rate, offensive_rating, defensive_rating,
                player_sos, ast_pct, tov_pct, minutes_per_game, topg,
                orb_pct, drb_pct, stl_pct, blk_pct, ft_rate,
                paint_rate, paint_fg_pct, perimeter_fg_pct,
                transition_pts_per40, second_chance_pts_per40,
                points_off_turnovers_per40, fouls_drawn_per40
            FROM player_season_stats
            WHERE season = $1
              AND games_played >= $2
              AND minutes_per_game >= 10
            -- `team_id` is a deterministic tiebreak so a transfer with two
            -- team-rows tied on games_played always resolves to the same row
            -- (and matches the `rates` CTE in queries::get_player_pbp_profile,
            -- which orders identically — so a displayed rate and its percentile
            -- come from the same team-row).
            ORDER BY player_id, games_played DESC, team_id
        )
        SELECT
            gen_random_uuid(),
            b.player_id,
            b.season,
            PERCENT_RANK() OVER (ORDER BY b.ppg),
            PERCENT_RANK() OVER (ORDER BY b.rpg),
            PERCENT_RANK() OVER (ORDER BY b.apg),
            PERCENT_RANK() OVER (ORDER BY b.spg),
            PERCENT_RANK() OVER (ORDER BY b.bpg),
            PERCENT_RANK() OVER (ORDER BY b.fg_pct),
            PERCENT_RANK() OVER (ORDER BY b.tp_pct),
            PERCENT_RANK() OVER (ORDER BY b.ft_pct),
            PERCENT_RANK() OVER (ORDER BY b.effective_fg_pct),
            PERCENT_RANK() OVER (ORDER BY b.true_shooting_pct),
            PERCENT_RANK() OVER (ORDER BY b.usage_rate),
            PERCENT_RANK() OVER (ORDER BY b.offensive_rating),
            PERCENT_RANK() OVER (ORDER BY b.defensive_rating DESC),
            PERCENT_RANK() OVER (ORDER BY b.player_sos),
            PERCENT_RANK() OVER (ORDER BY b.ast_pct),
            PERCENT_RANK() OVER (ORDER BY b.tov_pct DESC),
            PERCENT_RANK() OVER (ORDER BY b.minutes_per_game),
            PERCENT_RANK() OVER (ORDER BY b.topg DESC),
            PERCENT_RANK() OVER (ORDER BY b.orb_pct),
            PERCENT_RANK() OVER (ORDER BY b.drb_pct),
            PERCENT_RANK() OVER (ORDER BY b.stl_pct),
            PERCENT_RANK() OVER (ORDER BY b.blk_pct),
            PERCENT_RANK() OVER (ORDER BY b.ft_rate),
            -- Tier-1 PBP rate percentiles, ranked over NON-NULL values only.
            -- A plain PERCENT_RANK would count no-PBP players (NULL, sorted last)
            -- in its denominator, compressing every real percentile. That's ~1%
            -- with a full season loaded but balloons in-season (early-season the
            -- partition is mostly sparse/NULL PBP), so we rank explicitly:
            --   (rank among non-NULL − 1) / (count of non-NULL − 1)
            -- which is PERCENT_RANK restricted to players who have the stat.
            -- count(x) OVER () counts non-NULLs; rank() puts NULLs last so they
            -- never shift a real row's rank; the CASE keeps no-data rows badge-less.
            CASE WHEN b.paint_rate IS NULL THEN NULL ELSE (rank() OVER (ORDER BY b.paint_rate) - 1.0) / nullif(count(b.paint_rate) OVER () - 1, 0) END,
            CASE WHEN b.paint_fg_pct IS NULL THEN NULL ELSE (rank() OVER (ORDER BY b.paint_fg_pct) - 1.0) / nullif(count(b.paint_fg_pct) OVER () - 1, 0) END,
            CASE WHEN b.perimeter_fg_pct IS NULL THEN NULL ELSE (rank() OVER (ORDER BY b.perimeter_fg_pct) - 1.0) / nullif(count(b.perimeter_fg_pct) OVER () - 1, 0) END,
            CASE WHEN b.transition_pts_per40 IS NULL THEN NULL ELSE (rank() OVER (ORDER BY b.transition_pts_per40) - 1.0) / nullif(count(b.transition_pts_per40) OVER () - 1, 0) END,
            CASE WHEN b.second_chance_pts_per40 IS NULL THEN NULL ELSE (rank() OVER (ORDER BY b.second_chance_pts_per40) - 1.0) / nullif(count(b.second_chance_pts_per40) OVER () - 1, 0) END,
            CASE WHEN b.points_off_turnovers_per40 IS NULL THEN NULL ELSE (rank() OVER (ORDER BY b.points_off_turnovers_per40) - 1.0) / nullif(count(b.points_off_turnovers_per40) OVER () - 1, 0) END,
            CASE WHEN b.fouls_drawn_per40 IS NULL THEN NULL ELSE (rank() OVER (ORDER BY b.fouls_drawn_per40) - 1.0) / nullif(count(b.fouls_drawn_per40) OVER () - 1, 0) END
        FROM best b
        ON CONFLICT (player_id, season) DO UPDATE
        SET ppg_pct = EXCLUDED.ppg_pct,
            rpg_pct = EXCLUDED.rpg_pct,
            apg_pct = EXCLUDED.apg_pct,
            spg_pct = EXCLUDED.spg_pct,
            bpg_pct = EXCLUDED.bpg_pct,
            fg_pct_pct = EXCLUDED.fg_pct_pct,
            tp_pct_pct = EXCLUDED.tp_pct_pct,
            ft_pct_pct = EXCLUDED.ft_pct_pct,
            effective_fg_pct_pct = EXCLUDED.effective_fg_pct_pct,
            true_shooting_pct_pct = EXCLUDED.true_shooting_pct_pct,
            usage_rate_pct = EXCLUDED.usage_rate_pct,
            offensive_rating_pct = EXCLUDED.offensive_rating_pct,
            defensive_rating_pct = EXCLUDED.defensive_rating_pct,
            player_sos_pct = EXCLUDED.player_sos_pct,
            ast_pct_pct = EXCLUDED.ast_pct_pct,
            tov_pct_pct = EXCLUDED.tov_pct_pct,
            mpg_pct = EXCLUDED.mpg_pct,
            topg_pct = EXCLUDED.topg_pct,
            orb_pct_pct = EXCLUDED.orb_pct_pct,
            drb_pct_pct = EXCLUDED.drb_pct_pct,
            stl_pct_pct = EXCLUDED.stl_pct_pct,
            blk_pct_pct = EXCLUDED.blk_pct_pct,
            ft_rate_pct = EXCLUDED.ft_rate_pct,
            paint_rate_pct = EXCLUDED.paint_rate_pct,
            paint_fg_pct_pct = EXCLUDED.paint_fg_pct_pct,
            perimeter_fg_pct_pct = EXCLUDED.perimeter_fg_pct_pct,
            transition_pts_per40_pct = EXCLUDED.transition_pts_per40_pct,
            second_chance_pts_per40_pct = EXCLUDED.second_chance_pts_per40_pct,
            points_off_turnovers_per40_pct = EXCLUDED.points_off_turnovers_per40_pct,
            fouls_drawn_per40_pct = EXCLUDED.fouls_drawn_per40_pct",
    )
    .bind(season)
    .bind(min_games)
    .execute(pool)
    .await?;

    info!(
        count = result.rows_affected(),
        season, "computed player percentiles"
    );
    Ok(result.rows_affected())
}

/// Compute team four factors and efficiency from team_game_stats.
/// Updates existing team_season_stats rows with derived offensive/defensive metrics.
pub async fn compute_team_four_factors(pool: &PgPool, season: i32) -> Result<u64, sqlx::Error> {
    // Offensive four factors from team's own game stats
    // Possessions ≈ FGA - OREB + TOV + 0.44 * FTA
    // Offensive efficiency = Points / Possessions * 100
    // eFG% = (FGM + 0.5 * 3PM) / FGA
    // TOV% = TOV / Possessions
    // ORB% = OREB / (OREB + Opp DREB) — computed via reb_agg self-join below
    // FT Rate = FTA / FGA
    let result = sqlx::query(
        "WITH team_agg AS (
            SELECT
                tgs.team_id,
                -- Offensive stats
                SUM(tgs.fga) as fga,
                SUM(tgs.fgm) as fgm,
                SUM(tgs.tpa) as tpa,
                SUM(tgs.tpm) as tpm,
                SUM(tgs.fta) as fta,
                SUM(tgs.ftm) as ftm,
                SUM(tgs.off_rebounds) as oreb,
                SUM(tgs.def_rebounds) as dreb,
                SUM(tgs.turnovers) as tov,
                SUM(tgs.points) as pts,
                COUNT(*) as games,
                -- Possessions estimate
                SUM(tgs.fga) - SUM(tgs.off_rebounds) + SUM(tgs.turnovers) + 0.44 * SUM(tgs.fta) as poss
            FROM team_game_stats tgs
            WHERE tgs.season = $1
            GROUP BY tgs.team_id
        ),
        opp_agg AS (
            -- Opponent (defensive) stats: what opponents did against this team
            SELECT
                tgs.opponent_id as team_id,
                SUM(tgs.fga) as opp_fga,
                SUM(tgs.fgm) as opp_fgm,
                SUM(tgs.tpm) as opp_tpm,
                SUM(tgs.fta) as opp_fta,
                SUM(tgs.ftm) as opp_ftm,
                SUM(tgs.off_rebounds) as opp_oreb,
                SUM(tgs.def_rebounds) as opp_dreb,
                SUM(tgs.turnovers) as opp_tov,
                SUM(tgs.points) as opp_pts,
                SUM(tgs.fga) - SUM(tgs.off_rebounds) + SUM(tgs.turnovers) + 0.44 * SUM(tgs.fta) as opp_poss
            FROM team_game_stats tgs
            WHERE tgs.season = $1
              AND tgs.opponent_id IS NOT NULL
            GROUP BY tgs.opponent_id
        ),
        reb_agg AS (
            -- Rebound rates via game-level self-join on team_game_stats.
            -- ORB% = team_OREB / (team_OREB + opp_DREB)
            -- DRB% = team_DREB / (team_DREB + opp_OREB)
            SELECT
                tgs.team_id,
                ROUND((SUM(tgs.off_rebounds)::float /
                    NULLIF(SUM(tgs.off_rebounds) + SUM(opp.def_rebounds), 0))::numeric, 3) as off_rebound_pct,
                ROUND((SUM(tgs.def_rebounds)::float /
                    NULLIF(SUM(tgs.def_rebounds) + SUM(opp.off_rebounds), 0))::numeric, 3) as def_rebound_pct
            FROM team_game_stats tgs
            JOIN team_game_stats opp ON opp.game_id = tgs.game_id AND opp.team_id = tgs.opponent_id
            WHERE tgs.season = $1
              AND tgs.off_rebounds IS NOT NULL AND tgs.def_rebounds IS NOT NULL AND tgs.def_rebounds > 0
              AND opp.off_rebounds IS NOT NULL AND opp.def_rebounds IS NOT NULL AND opp.def_rebounds > 0
            GROUP BY tgs.team_id
        ),
        tempo AS (
            -- Possessions per game, averaged over the team's games. Each game is
            -- the mean of the two sides' estimates, or the team's own when the
            -- opponent has no box row (a non-D1 opponent: about one game a
            -- season from 2019 on, and a large share of opening week).
            --
            -- This used to be `(SUM(own) + SUM(opp)) / (2 * games)`, with the
            -- opponent sum taken over fewer games than the divisor counts. Every
            -- team with a non-D1 game read about 1.5 possessions slow, and the
            -- totals model sees `sum_adj_tempo` against a training feature
            -- (`features.py` `cum_tempo`) built from the team's own possessions
            -- in every game: on its own this put 2025's walk-forward projected
            -- totals 4 points low, and far more in opening week, when a non-D1
            -- game is a large share of a team's schedule.
            SELECT
                tgs.team_id,
                AVG(
                    (tgs.fga - tgs.off_rebounds + tgs.turnovers + 0.44 * tgs.fta
                     + COALESCE(
                         opp.fga - opp.off_rebounds + opp.turnovers + 0.44 * opp.fta,
                         tgs.fga - tgs.off_rebounds + tgs.turnovers + 0.44 * tgs.fta
                     )) / 2.0
                ) AS tempo
            FROM team_game_stats tgs
            LEFT JOIN team_game_stats opp
                   ON opp.game_id = tgs.game_id AND opp.team_id = tgs.opponent_id
            WHERE tgs.season = $1
            GROUP BY tgs.team_id
        )
        UPDATE team_season_stats tss SET
            -- Offensive efficiency = pts / poss * 100
            adj_offense = ROUND((t.pts / NULLIF(t.poss, 0) * 100)::numeric, 1),
            -- Defensive efficiency = opp_pts / opp_poss * 100
            adj_defense = ROUND((o.opp_pts / NULLIF(o.opp_poss, 0) * 100)::numeric, 1),
            -- Efficiency margin
            adj_efficiency_margin = ROUND(((t.pts / NULLIF(t.poss, 0) - o.opp_pts / NULLIF(o.opp_poss, 0)) * 100)::numeric, 1),
            -- Tempo = possessions per game (avg of own + opponent), see `tempo`
            adj_tempo = ROUND(tp.tempo::numeric, 1),
            -- Offensive four factors
            effective_fg_pct = ROUND(((t.fgm + 0.5 * t.tpm)::float / NULLIF(t.fga, 0))::numeric, 3),
            turnover_pct = ROUND((t.tov::float / NULLIF(t.poss, 0))::numeric, 3),
            off_rebound_pct = r.off_rebound_pct,
            ft_rate = ROUND((t.fta::float / NULLIF(t.fga, 0))::numeric, 3),
            -- Defensive four factors
            opp_effective_fg_pct = ROUND(((o.opp_fgm + 0.5 * o.opp_tpm)::float / NULLIF(o.opp_fga, 0))::numeric, 3),
            opp_turnover_pct = ROUND((o.opp_tov::float / NULLIF(o.opp_poss, 0))::numeric, 3),
            opp_ft_rate = ROUND((o.opp_fta::float / NULLIF(o.opp_fga, 0))::numeric, 3),
            def_rebound_pct = r.def_rebound_pct,
            updated_at = now()
        FROM team_agg t
        LEFT JOIN opp_agg o ON t.team_id = o.team_id
        LEFT JOIN reb_agg r ON t.team_id = r.team_id
        LEFT JOIN tempo tp ON t.team_id = tp.team_id
        WHERE tss.team_id = t.team_id AND tss.season = $1",
    )
    .bind(season)
    .execute(pool)
    .await?;

    info!(
        count = result.rows_affected(),
        season, "computed team four factors"
    );
    Ok(result.rows_affected())
}

/// KenPom-style opponent-adjusted efficiency ratings.
/// Iteratively adjusts each team's offensive and defensive efficiency
/// by the quality of opponents faced until ratings converge.
///
/// Algorithm:
/// 1. Compute raw per-game efficiency for each team (pts / possessions * 100)
/// 2. Initialize each team's adjusted off/def to their raw averages
/// 3. For each iteration:
///    a. For each game, compute expected efficiency = league_avg * (opponent_rating / league_avg)
///    b. Adjusted efficiency = raw_efficiency * (league_avg / opponent_rating)
///    c. Average across all games for each team
/// 4. Repeat until max change between iterations < threshold
type GameRow = (
    Uuid,
    Option<Uuid>,
    Option<i32>,
    Option<i32>,
    Option<i32>,
    Option<i32>,
    Option<i32>,
);

/// Games of evidence the preseason projection is worth in the blended ratings
/// (`team_season_stats.blended_*`), before the taper of
/// [`tapered_prior_weight`]: 0.89 of the rating after a team's first game, 0.60
/// at five, 0.38 at ten, 0.14 at twenty and none by a full season.
///
/// Fitted walk-forward (#361) over 2021-2026 on next-game margin by
/// `training/experiments/experiment_rankings_prior_taper.py`: 12 in five of six
/// folds. An untapered `K / (K + games)` fits K = 6 and is better by 0.006 MAE
/// pooled (9.051 vs 9.057, z 2.1) and by at most 0.02 past twenty games, which
/// buys a final rating that is 16% preseason guess. Against raw the blend is
/// better in every games-played bucket: MAE 13.94 -> 9.77 before a team's second
/// game, 10.99 -> 9.47 at two to four, 8.86 -> 8.69 at twenty to twenty-four.
pub const PRESEASON_PRIOR_GAMES: f64 = 12.0;

/// Where a prior's weight reaches zero: a season's worth of games. Past this a
/// rating and a CAM are what happened. Also the season length whose
/// `GP / (GP + 8)` puts an observed CAM rate on the scale of the tiers.
pub const FULL_SEASON_GAMES: f64 = 32.0;

/// A prior's weight after `games`: `K / (K + games)` rescaled to reach zero at
/// [`FULL_SEASON_GAMES`], so the projection carries the first weeks and a full
/// season is the record of what happened. The team ratings and CAM both use it.
pub fn tapered_prior_weight(k: f64, games: f64) -> f64 {
    let end = k / (k + FULL_SEASON_GAMES);
    ((k / (k + games) - end) / (1.0 - end)).max(0.0)
}

/// Does a season have games left to play? A finished one carries no prior: its
/// ratings and CAM are the record.
pub async fn season_in_progress(pool: &PgPool, season: i32) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM games
              WHERE season = $1 AND status IS DISTINCT FROM 'Final'
         )",
    )
    .bind(season)
    .fetch_one(pool)
    .await
}

/// The prior for a team the preseason projection skips (`compute-projections`
/// drops a roster with fewer than seven projectable players: 14-69 teams a
/// season since 2016, 71 in 2027): this share of its previous season's final
/// raw AdjEM, worth [`FALLBACK_PRIOR_GAMES`] games. A team with no previous
/// season is held at league average on the same weight.
///
/// Without it such a team had no prior at all, so the morning after opening
/// night its blended rating was one game at full weight while every projected
/// team's was 1/7 of one (New Mexico topped the 2027 board that way, #446).
/// Fitted walk-forward over 2021-2026 by
/// `training/experiments/experiment_rankings_fallback_prior.py --taper`, on
/// next-game margin in Division I games with an unprojected side: 0.9 was
/// chosen in 4 of 6 folds and 4 games in 5 of 6, the curve flat from 4 to 8.
/// Against no prior MAE goes 12.42 -> 10.57 before the team's first game,
/// 11.94 -> 10.42 after one, 9.77 -> 9.21 at two to four, 9.34 -> 9.13 at five
/// to nine and ties past ten.
pub const FALLBACK_PRIOR_SHRINK: f64 = 0.9;
/// Games of evidence the fallback prior is worth; see [`FALLBACK_PRIOR_SHRINK`].
pub const FALLBACK_PRIOR_GAMES: f64 = 4.0;

/// One team-game for the opponent adjustment: `team_id`'s offense against
/// `opponent_id`'s defense.
struct AdjGame {
    team_id: Uuid,
    opponent_id: Uuid,
    points: f64,
    possessions: f64,
}

/// The preseason projection as a prior on the adjusted ratings.
struct RatingPrior<'a> {
    /// The prior AdjEM per team: `team_preseason_projection.projected_adj_em`,
    /// or the fallback for a team in `fallback`.
    em: &'a HashMap<Uuid, f64>,
    /// Games played per team in the solve's input.
    games: HashMap<Uuid, f64>,
    k: f64,
    /// Teams whose prior is the [`FALLBACK_PRIOR_SHRINK`] fallback rather than
    /// a projection, weighted by `fallback_k` games instead of `k`.
    fallback: HashSet<Uuid>,
    fallback_k: f64,
    /// How far the team's prior shape sits off an even split, per team: the
    /// mean of its offense's and its defense's deviations from the league
    /// average, which moves both halves the same way and so leaves the prior
    /// margin untouched. Absent means an even split. Used unscaled: walk-forward
    /// on each side's next-game scoring it beats the even split in all 6
    /// held-out seasons and leaves the margin's error unchanged
    /// (`training/experiments/experiment_rankings_prior_split.py`, #451).
    tilt: HashMap<Uuid, f64>,
}

impl RatingPrior<'_> {
    /// The prior's weight for a team, or `None` when it has no prior.
    fn weight(&self, team: &Uuid) -> Option<f64> {
        self.em.get(team)?;
        let g = self.games.get(team).copied().unwrap_or(0.0);
        let k = if self.fallback.contains(team) {
            self.fallback_k
        } else {
            self.k
        };
        Some(tapered_prior_weight(k, g))
    }

    /// Blend an adjusted offense/defense pair toward the prior: the margin
    /// split around the league average by the team's own [`Self::tilt`], so
    /// a team projected to win with offense starts with a good offense
    /// rather than half of its margin on each side.
    fn blend(&self, team: &Uuid, off: f64, def: f64, league_avg: f64) -> (f64, f64) {
        match (self.weight(team), self.em.get(team)) {
            (Some(w), Some(em)) => {
                let tilt = self.tilt.get(team).copied().unwrap_or(0.0);
                (
                    w * (league_avg + em / 2.0 + tilt) + (1.0 - w) * off,
                    w * (league_avg - em / 2.0 + tilt) + (1.0 - w) * def,
                )
            }
            _ => (off, def),
        }
    }
}

/// Per-game possessions for the solve. A row with no opponent or no
/// possessions has nothing to adjust.
fn adj_games(rows: &[GameRow]) -> Vec<AdjGame> {
    let mut game_data = Vec::with_capacity(rows.len());
    for (team_id, opponent_id, points, fga, oreb, tov, fta) in rows {
        let Some(opp_id) = opponent_id else { continue };
        let pts = *points.as_ref().unwrap_or(&0) as f64;
        let fga = *fga.as_ref().unwrap_or(&0) as f64;
        let oreb = *oreb.as_ref().unwrap_or(&0) as f64;
        let tov = *tov.as_ref().unwrap_or(&0) as f64;
        let fta = *fta.as_ref().unwrap_or(&0) as f64;
        let poss = fga - oreb + tov + 0.44 * fta;
        if poss <= 0.0 {
            continue;
        }
        game_data.push(AdjGame {
            team_id: *team_id,
            opponent_id: *opp_id,
            points: pts,
            possessions: poss,
        });
    }
    game_data
}

/// Each team's average opponent adjusted margin.
fn schedule_strength(
    game_data: &[AdjGame],
    adj_off: &HashMap<Uuid, f64>,
    adj_def: &HashMap<Uuid, f64>,
    league_avg: f64,
) -> HashMap<Uuid, f64> {
    let mut opp_counts: HashMap<Uuid, (f64, u32)> = HashMap::new();
    for g in game_data {
        let opp_margin = adj_off.get(&g.opponent_id).copied().unwrap_or(league_avg)
            - adj_def.get(&g.opponent_id).copied().unwrap_or(league_avg);
        let entry = opp_counts.entry(g.team_id).or_insert((0.0, 0));
        entry.0 += opp_margin;
        entry.1 += 1;
    }
    opp_counts
        .into_iter()
        .map(|(team, (total, count))| (team, total / count as f64))
        .collect()
}

/// One team's raw solve from the games played through a cutoff.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RatingAsOf {
    pub adj_offense: f64,
    pub adj_defense: f64,
    pub sos: Option<f64>,
}

/// The raw adjusted-efficiency solve over a season's games through `as_of`,
/// with the league average it was solved against. No preseason prior: this is
/// what `adj_eff_snapshots` builds in `training/features.py`.
pub async fn adjusted_ratings_as_of(
    pool: &PgPool,
    season: i32,
    as_of: chrono::NaiveDate,
) -> Result<(HashMap<Uuid, RatingAsOf>, f64), sqlx::Error> {
    let games: Vec<GameRow> = sqlx::query_as(
        "SELECT team_id, opponent_id, points, fga, off_rebounds, turnovers, fta
           FROM team_game_stats
          WHERE season = $1 AND game_date <= $2
            AND points IS NOT NULL AND fga IS NOT NULL
          ORDER BY game_date, game_id, team_id",
    )
    .bind(season)
    .bind(as_of)
    .fetch_all(pool)
    .await?;

    let game_data = adj_games(&games);
    let AdjustedRatings {
        off,
        def,
        league_avg,
    } = solve_adjusted(&game_data, None);
    let sos = schedule_strength(&game_data, &off, &def, league_avg);

    let ratings = off
        .iter()
        .filter_map(|(team, o)| {
            Some((
                *team,
                RatingAsOf {
                    adj_offense: *o,
                    adj_defense: *def.get(team)?,
                    sos: sos.get(team).copied(),
                },
            ))
        })
        .collect();
    Ok((ratings, league_avg))
}

struct AdjustedRatings {
    off: HashMap<Uuid, f64>,
    def: HashMap<Uuid, f64>,
    league_avg: f64,
}

/// The opponent-adjustment iteration.
///
/// With no prior this is the raw KenPom-style solve, arithmetic unchanged.
/// With one, every opponent adjustment reads the opponent's BLENDED rating
/// instead of its raw one: a team that has played one game against a team
/// that has played one game is otherwise being adjusted against noise, and
/// on the morning after opening night that is every team. The returned
/// ratings are the adjusted ones before the team's own blend; callers blend
/// once at the end with [`RatingPrior::blend`].
fn solve_adjusted(game_data: &[AdjGame], prior: Option<&RatingPrior>) -> AdjustedRatings {
    // Compute raw season averages per team
    struct TeamRaw {
        total_off_pts: f64,
        total_off_poss: f64,
        total_def_pts: f64,
        total_def_poss: f64,
    }

    let mut raw: HashMap<Uuid, TeamRaw> = HashMap::new();
    for g in game_data {
        let entry = raw.entry(g.team_id).or_insert(TeamRaw {
            total_off_pts: 0.0,
            total_off_poss: 0.0,
            total_def_pts: 0.0,
            total_def_poss: 0.0,
        });
        entry.total_off_pts += g.points;
        entry.total_off_poss += g.possessions;
    }
    // Defensive: what opponents scored against this team
    for g in game_data {
        if let Some(entry) = raw.get_mut(&g.opponent_id) {
            entry.total_def_pts += g.points;
            entry.total_def_poss += g.possessions;
        }
    }

    // League average efficiency
    // Summed in game order, not over `raw`: map order changes per instance, and
    // floating-point addition depends on it.
    let total_pts: f64 = game_data.iter().map(|g| g.points).sum();
    let total_poss: f64 = game_data.iter().map(|g| g.possessions).sum();
    let league_avg = if total_poss > 0.0 {
        total_pts / total_poss * 100.0
    } else {
        100.0
    };

    // Initialize adjusted ratings to raw
    let mut adj_off: HashMap<Uuid, f64> = HashMap::new();
    let mut adj_def: HashMap<Uuid, f64> = HashMap::new();
    for (team_id, r) in &raw {
        let off = if r.total_off_poss > 0.0 {
            r.total_off_pts / r.total_off_poss * 100.0
        } else {
            league_avg
        };
        let def = if r.total_def_poss > 0.0 {
            r.total_def_pts / r.total_def_poss * 100.0
        } else {
            league_avg
        };
        adj_off.insert(*team_id, off);
        adj_def.insert(*team_id, def);
    }

    // The rating an opponent adjustment reads: the adjusted one, or with a
    // prior, the blended one.
    let rating = |adj_off: &HashMap<Uuid, f64>, adj_def: &HashMap<Uuid, f64>, team: &Uuid| {
        let off = adj_off.get(team).copied().unwrap_or(league_avg);
        let def = adj_def.get(team).copied().unwrap_or(league_avg);
        match prior {
            Some(p) => p.blend(team, off, def, league_avg),
            None => (off, def),
        }
    };

    // Iterative adjustment
    let max_iterations = 50;
    let convergence_threshold = 0.01;

    for iteration in 0..max_iterations {
        // For each team, compute adjusted efficiency as:
        //   adj_off = raw_off * (league_avg / avg_opponent_adj_def)
        //   adj_def = raw_def * (league_avg / avg_opponent_adj_off)
        // where avg_opponent_adj_* is the possession-weighted average of opponents faced.
        //
        // This is equivalent to: "what would this team's efficiency be if they
        // played an average schedule?"

        // For each team, compute avg opponent adj_def (for offense adjustment)
        // and avg opponent adj_off (for defense adjustment).
        // Both keyed by the team whose rating we're adjusting.
        let mut opp_def_sum: HashMap<Uuid, (f64, f64)> = HashMap::new();
        let mut opp_off_sum: HashMap<Uuid, (f64, f64)> = HashMap::new();

        for g in game_data {
            let (_, opp_def) = rating(&adj_off, &adj_def, &g.opponent_id);

            // team_id's offense faced opponent_id's defense
            let e = opp_def_sum.entry(g.team_id).or_insert((0.0, 0.0));
            e.0 += opp_def * g.possessions;
            e.1 += g.possessions;

            // opponent_id's defense faced team_id's offense
            // So for opponent_id's defensive adjustment, accumulate team_id's adj_off
            let (team_off, _) = rating(&adj_off, &adj_def, &g.team_id);
            let e = opp_off_sum.entry(g.opponent_id).or_insert((0.0, 0.0));
            e.0 += team_off * g.possessions;
            e.1 += g.possessions;
        }

        let mut max_change: f64 = 0.0;

        // Update offensive ratings
        for (team_id, r) in &raw {
            if r.total_off_poss <= 0.0 {
                continue;
            }
            let raw_off = r.total_off_pts / r.total_off_poss * 100.0;
            let avg_opp_def = match opp_def_sum.get(team_id) {
                Some((s, p)) if *p > 0.0 => s / p,
                _ => league_avg,
            };
            // Scale: if opponents' defense is tougher than avg, boost our rating
            let new_val = raw_off * (league_avg / avg_opp_def);
            let old_val = adj_off.get(team_id).copied().unwrap_or(league_avg);
            max_change = max_change.max((new_val - old_val).abs());
            adj_off.insert(*team_id, new_val);
        }

        // Update defensive ratings
        for (team_id, r) in &raw {
            if r.total_def_poss <= 0.0 {
                continue;
            }
            let raw_def = r.total_def_pts / r.total_def_poss * 100.0;
            let avg_opp_off = match opp_off_sum.get(team_id) {
                Some((s, p)) if *p > 0.0 => s / p,
                _ => league_avg,
            };
            // Scale: if opponents' offense is weaker than avg, boost (worsen) our def rating
            let new_val = raw_def * (league_avg / avg_opp_off);
            let old_val = adj_def.get(team_id).copied().unwrap_or(league_avg);
            max_change = max_change.max((new_val - old_val).abs());
            adj_def.insert(*team_id, new_val);
        }

        if max_change < convergence_threshold {
            info!(
                iteration = iteration + 1,
                max_change,
                with_prior = prior.is_some(),
                "adjusted efficiency converged"
            );
            break;
        }
    }

    AdjustedRatings {
        off: adj_off,
        def: adj_def,
        league_avg,
    }
}

pub async fn compute_adjusted_efficiency(pool: &PgPool, season: i32) -> Result<u64, sqlx::Error> {
    // Fetch all team game stats: team_id, opponent_id, points, fga, off_rebounds, turnovers, fta
    let games: Vec<GameRow> = sqlx::query_as(
        "SELECT team_id, opponent_id, points, fga, off_rebounds, turnovers, fta
             FROM team_game_stats
             WHERE season = $1 AND points IS NOT NULL AND fga IS NOT NULL",
    )
    .bind(season)
    .fetch_all(pool)
    .await?;

    if games.is_empty() {
        return Ok(0);
    }

    let game_data = adj_games(&games);

    let AdjustedRatings {
        off: adj_off,
        def: adj_def,
        league_avg,
    } = solve_adjusted(&game_data, None);

    // The blended product: the same solve with the preseason projection as a
    // prior. No projection (a season before 2016, or one never materialized) or
    // no games left to play makes this the raw solve again, with
    // `preseason_weight` NULL throughout.
    let prior_rows: Vec<(Uuid, f32, Option<f32>, Option<f32>)> =
        if season_in_progress(pool, season).await? {
            sqlx::query_as(
                "SELECT team_id, projected_adj_em, projected_adj_o, projected_adj_d
                   FROM team_preseason_projection WHERE season = $1",
            )
            .bind(season)
            .fetch_all(pool)
            .await?
        } else {
            Vec::new()
        };
    // Both priors' halves are on the previous season's scale (the
    // projection's base season, and the fallback's own last season), so each
    // half's deviation is taken from that season's league mean.
    let (prev_mean_o, prev_mean_d): (Option<f64>, Option<f64>) = sqlx::query_as(
        "SELECT avg(adj_offense)::float8, avg(adj_defense)::float8
           FROM team_season_stats
          WHERE season = $1 AND adj_offense IS NOT NULL AND adj_defense IS NOT NULL",
    )
    .bind(season - 1)
    .fetch_one(pool)
    .await?;
    let tilt_of = |o: Option<f64>, d: Option<f64>| -> Option<f64> {
        Some(((o? - prev_mean_o?) + (d? - prev_mean_d?)) / 2.0)
    };
    let mut tilt: HashMap<Uuid, f64> = HashMap::new();
    let mut prior_em: HashMap<Uuid, f64> = HashMap::new();
    for (t, em, o, d) in prior_rows {
        prior_em.insert(t, em as f64);
        if let Some(x) = tilt_of(o.map(f64::from), d.map(f64::from)) {
            tilt.insert(t, x);
        }
    }
    let mut games_played: HashMap<Uuid, f64> = HashMap::new();
    for g in &game_data {
        *games_played.entry(g.team_id).or_insert(0.0) += 1.0;
    }
    // Every Division I team without a projection gets the fallback prior,
    // played or not, so the board rates a whole division. Only when the season
    // has a projection at all: a season before 2016, or one whose projection
    // was never materialized, stays the raw solve (see above).
    let mut fallback: HashSet<Uuid> = HashSet::new();
    if !prior_em.is_empty() {
        // Previous season's final raw ratings, reached through `natstat_id`
        // because team UUIDs are season-scoped.
        // (team, short name, AdjEM, AdjO, AdjD).
        type Previous = (Uuid, Option<String>, Option<f64>, Option<f64>, Option<f64>);
        let teams: Vec<Previous> = sqlx::query_as(
            "SELECT t.id, t.short_name, prev.adj_efficiency_margin::float8,
                    prev.adj_offense::float8, prev.adj_defense::float8
               FROM teams t
               LEFT JOIN teams tp ON tp.natstat_id = t.natstat_id AND tp.season = t.season - 1
               LEFT JOIN team_season_stats prev
                      ON prev.team_id = tp.id AND prev.season = t.season - 1
              WHERE t.season = $1",
        )
        .bind(season)
        .fetch_all(pool)
        .await?;
        // `teams` also holds programs outside the division: one that left
        // keeps a row and a last season, so it is named by the realignment
        // capture. Conference cannot tell them apart, because the feed leaves
        // it blank on real Division I teams until a later source corrects it.
        let left: HashSet<&str> = realignment::for_season(season)
            .map(|r| r.left_division_i.iter().map(|p| p.team.as_str()).collect())
            .unwrap_or_default();
        for (t, name, em, o, d) in teams {
            if prior_em.contains_key(&t) || name.is_some_and(|n| left.contains(n.as_str())) {
                continue;
            }
            // No history and no Division I game says nothing about a team, so
            // it stays off the board until it plays one (a program moving up).
            if em.is_none() && !games_played.contains_key(&t) {
                continue;
            }
            prior_em.insert(t, FALLBACK_PRIOR_SHRINK * em.unwrap_or(0.0));
            // Last season's shape, shrunk with its margin.
            if let Some(x) = tilt_of(o, d) {
                tilt.insert(t, FALLBACK_PRIOR_SHRINK * x);
            }
            fallback.insert(t);
        }
    }
    let prior = RatingPrior {
        em: &prior_em,
        games: games_played,
        k: PRESEASON_PRIOR_GAMES,
        fallback,
        fallback_k: FALLBACK_PRIOR_GAMES,
        tilt,
    };
    let blended = solve_adjusted(&game_data, Some(&prior));

    let sos = schedule_strength(&game_data, &adj_off, &adj_def, league_avg);

    // The same average over opponents' blended ratings, for the blended board.
    let blended_of = |team: &Uuid| {
        prior.blend(
            team,
            blended.off.get(team).copied().unwrap_or(blended.league_avg),
            blended.def.get(team).copied().unwrap_or(blended.league_avg),
            blended.league_avg,
        )
    };
    let mut blended_sos: HashMap<Uuid, f64> = HashMap::new();
    let mut blended_opp: HashMap<Uuid, (f64, u32)> = HashMap::new();
    for g in &game_data {
        let (o, d) = blended_of(&g.opponent_id);
        let entry = blended_opp.entry(g.team_id).or_insert((0.0, 0));
        entry.0 += o - d;
        entry.1 += 1;
    }
    for (team_id, (total, count)) in &blended_opp {
        blended_sos.insert(*team_id, total / *count as f64);
    }

    // Rank SOS
    let rank_desc = |values: &HashMap<Uuid, f64>| -> HashMap<Uuid, i32> {
        let mut sorted: Vec<(Uuid, f64)> = values.iter().map(|(k, v)| (*k, *v)).collect();
        sorted.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        sorted
            .iter()
            .enumerate()
            .map(|(i, (id, _))| (*id, (i + 1) as i32))
            .collect()
    };
    let sos_ranks = rank_desc(&sos);
    let blended_sos_ranks = rank_desc(&blended_sos);

    // Write to DB
    let mut updated = 0u64;
    for (team_id, off) in &adj_off {
        let def = adj_def.get(team_id).copied().unwrap_or(league_avg);
        let margin = off - def;
        let team_sos = sos.get(team_id).copied();
        let team_sos_rank = sos_ranks.get(team_id).copied();
        let (b_off, b_def) = blended_of(team_id);

        let result = sqlx::query(
            "UPDATE team_season_stats SET
                adj_offense = ROUND($1::numeric, 1),
                adj_defense = ROUND($2::numeric, 1),
                adj_efficiency_margin = ROUND($3::numeric, 1),
                sos = ROUND($4::numeric, 1),
                sos_rank = $5,
                blended_adj_offense = ROUND($8::numeric, 1),
                blended_adj_defense = ROUND($9::numeric, 1),
                blended_adj_efficiency_margin = ROUND($10::numeric, 1),
                preseason_weight = ROUND($11::numeric, 3),
                blended_sos = ROUND($12::numeric, 1),
                blended_sos_rank = $13,
                updated_at = now()
             WHERE team_id = $6 AND season = $7",
        )
        .bind(*off)
        .bind(def)
        .bind(margin)
        .bind(team_sos)
        .bind(team_sos_rank)
        .bind(team_id)
        .bind(season)
        .bind(b_off)
        .bind(b_def)
        .bind(b_off - b_def)
        .bind(prior.weight(team_id))
        .bind(blended_sos.get(team_id).copied())
        .bind(blended_sos_ranks.get(team_id).copied())
        .execute(pool)
        .await?;

        updated += result.rows_affected();
    }

    // Teams the solve never saw: unplayed, or with only non-Division I games,
    // which do not count. Each is exactly its prior, on the same scale as the
    // rated teams, so the board needs no second definition of a rating. Only
    // the blended columns are written; the raw ones stay as they are. A new
    // row has no box-score numbers, which `features::get_team_stats` reads as
    // no data, so the model path still answers "no data" for this team.
    for team_id in prior.em.keys().filter(|t| !adj_off.contains_key(*t)) {
        let (b_off, b_def) = blended_of(team_id);
        sqlx::query(
            "INSERT INTO team_season_stats
                 (team_id, season, blended_adj_offense, blended_adj_defense,
                  blended_adj_efficiency_margin, preseason_weight)
             VALUES ($1, $2, ROUND($3::numeric, 1), ROUND($4::numeric, 1),
                     ROUND($5::numeric, 1), ROUND($6::numeric, 3))
             ON CONFLICT (team_id, season) DO UPDATE SET
                 blended_adj_offense = EXCLUDED.blended_adj_offense,
                 blended_adj_defense = EXCLUDED.blended_adj_defense,
                 blended_adj_efficiency_margin = EXCLUDED.blended_adj_efficiency_margin,
                 preseason_weight = EXCLUDED.preseason_weight,
                 updated_at = now()",
        )
        .bind(team_id)
        .bind(season)
        .bind(b_off)
        .bind(b_def)
        .bind(b_off - b_def)
        .bind(prior.weight(team_id))
        .execute(pool)
        .await?;
    }

    info!(
        updated,
        league_avg = format!("{:.1}", league_avg),
        season,
        priors = prior_em.len(),
        "computed adjusted efficiency"
    );
    Ok(updated)
}

/// Compute per-player strength of schedule.
/// Player SOS = average adjusted efficiency margin of opponents the player actually faced,
/// weighted by minutes played in each game.
pub async fn compute_player_sos(pool: &PgPool, season: i32) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        "WITH player_opp_strength AS (
            SELECT
                pgs.player_id,
                pgs.team_id,
                SUM(
                    COALESCE(tss.adj_efficiency_margin, 0) * COALESCE(pgs.minutes, 1)
                ) / NULLIF(SUM(COALESCE(pgs.minutes, 1)), 0) as weighted_opp_em
            FROM player_game_stats pgs
            LEFT JOIN team_season_stats tss ON tss.team_id = pgs.opponent_id AND tss.season = $1
            WHERE pgs.season = $1
              AND pgs.minutes IS NOT NULL
              AND pgs.minutes > 0
            GROUP BY pgs.player_id, pgs.team_id
        )
        UPDATE player_season_stats pss SET
            player_sos = ROUND(pos.weighted_opp_em::numeric, 1),
            updated_at = now()
        FROM player_opp_strength pos
        WHERE pss.player_id = pos.player_id
          AND pss.team_id = pos.team_id
          AND pss.season = $1",
    )
    .bind(season)
    .execute(pool)
    .await?;

    info!(
        count = result.rows_affected(),
        season, "computed player SOS"
    );
    Ok(result.rows_affected())
}

/// Compute rolling averages (last 5 games) for each player game.
/// Uses window functions to look at the previous 5 games by date.
pub async fn compute_rolling_averages(pool: &PgPool, season: i32) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        "WITH rolling AS (
            SELECT
                pgs.id,
                AVG(pgs.points) OVER w as rolling_ppg,
                AVG(pgs.total_rebounds) OVER w as rolling_rpg,
                AVG(pgs.assists) OVER w as rolling_apg,
                CASE WHEN SUM(pgs.fga) OVER w > 0
                    THEN (SUM(pgs.fgm) OVER w)::float / (SUM(pgs.fga) OVER w)
                    ELSE NULL END as rolling_fg_pct,
                CASE WHEN ((SUM(pgs.fga) OVER w) + 0.44 * (SUM(COALESCE(pgs.fta, 0)) OVER w)) > 0
                    THEN (SUM(pgs.points) OVER w)::float /
                        (2.0 * ((SUM(pgs.fga) OVER w) + 0.44 * (SUM(COALESCE(pgs.fta, 0)) OVER w)))
                    ELSE NULL END as rolling_ts_pct,
                AVG(pgs.game_score) OVER w as rolling_game_score
            FROM player_game_stats pgs
            WHERE pgs.season = $1
              AND pgs.minutes IS NOT NULL
              AND pgs.minutes > 0
            WINDOW w AS (
                PARTITION BY pgs.player_id, pgs.team_id
                ORDER BY pgs.game_date
                ROWS BETWEEN 5 PRECEDING AND 1 PRECEDING
            )
        )
        UPDATE player_game_stats pgs SET
            rolling_ppg = ROUND(r.rolling_ppg::numeric, 1),
            rolling_rpg = ROUND(r.rolling_rpg::numeric, 1),
            rolling_apg = ROUND(r.rolling_apg::numeric, 1),
            rolling_fg_pct = ROUND(r.rolling_fg_pct::numeric, 3),
            rolling_ts_pct = ROUND(r.rolling_ts_pct::numeric, 3),
            rolling_game_score = ROUND(r.rolling_game_score::numeric, 1)
        FROM rolling r
        WHERE pgs.id = r.id
          AND r.rolling_ppg IS NOT NULL",
    )
    .bind(season)
    .execute(pool)
    .await?;

    info!(
        count = result.rows_affected(),
        season, "computed rolling averages"
    );
    Ok(result.rows_affected())
}

/// Populate individual ORTG/DRTG/net_rating from Torvik passthrough.
///
/// The prior box-score heuristic produced unusable values — same family of
/// formula bug as cstat's old BPM/OBPM/DBPM (see ROADMAP "Compute Pipeline
/// Audit"). Torvik publishes per-player season ORTG/DRTG (Dean Oliver style)
/// that correlates ~1.0 with their reference implementation; we passthrough.
///
/// **For consumers:** `pss.offensive_rating` / `defensive_rating` / `net_rating`
/// now hold Torvik `o_rtg` / `d_rtg` values (rounded to one decimal). Players
/// without a Torvik match (~1.4%) have NULLs in these columns.
pub async fn compute_individual_ratings(pool: &PgPool, season: i32) -> Result<u64, sqlx::Error> {
    // Clear stale heuristic values so unmatched Torvik players see NULLs
    // instead of garbage from prior pipeline runs.
    sqlx::query(
        "UPDATE player_season_stats
            SET offensive_rating = NULL, defensive_rating = NULL, net_rating = NULL
            WHERE season = $1",
    )
    .bind(season)
    .execute(pool)
    .await?;

    let r1 = sqlx::query(
        "UPDATE player_season_stats pss SET
            offensive_rating = ROUND(t.o_rtg::numeric, 1),
            defensive_rating = ROUND(t.d_rtg::numeric, 1),
            net_rating       = ROUND((t.o_rtg - t.d_rtg)::numeric, 1)
        FROM torvik_player_stats t
        WHERE pss.player_id = t.player_id
          AND pss.season = t.season
          AND pss.season = $1
          AND t.o_rtg IS NOT NULL
          AND t.d_rtg IS NOT NULL",
    )
    .bind(season)
    .execute(pool)
    .await?;

    info!(
        count = r1.rows_affected(),
        season, "populated ORTG/DRTG from Torvik passthrough"
    );
    Ok(r1.rows_affected())
}

// ---------------------------------------------------------------------------
// CamPom — composite player valuation (see docs/campom_methodology.md)
// ---------------------------------------------------------------------------

/// Tunable parameters for the CamPom composite. Each is the input to the
/// hyperparameter grid search planned in ROADMAP §4f, where the predict model
/// is the fitness function. Keep changes to one constant per PR.
pub const CAMPOM_OFFENSE_EXPONENT: f64 = 0.7;
pub const CAMPOM_DEFENSE_DISCOUNT: f64 = 0.1;
pub const CAMPOM_USG_REF: f64 = 17.873_577_08;
pub const CAMPOM_MINUTES_EXPONENT: f64 = 0.5;
/// Floor on availability (games played / team games) when the minutes factor
/// undoes the part of Min%'s penalty that comes from missed games:
/// `mp_factor = (Min% / mean)^0.5 / sqrt(max(avail, floor))`.
///
/// Min% is a share of the team's SEASON minutes, so a player who misses games
/// loses on it for time he was not on the floor, and again on the games-played
/// shrink (#414). Undoing all of it (floor 0, Min% as if he had played every
/// game) or switching to MPG for everyone buys more year-over-year accuracy
/// but loses team attribution; capping the undo at 70% availability keeps it.
/// Measured over 2015-2026 in
/// `training/experiments/experiment_cam_injury_minutes_factor.py` (variant
/// D_0.7): next-season rate wMAE -0.55% (10/10 seasons), prior-roster team
/// R^2 0.7154 vs 0.7155, consensus All-American NDCG@25 0.720 vs 0.713.
/// A player who played every game is unchanged. The point-in-time CamPom the
/// game models read (`pit_campom.rs`) averages minutes over games played, so
/// it never carried the penalty and does not change.
pub const CAMPOM_AVAILABILITY_FLOOR: f64 = 0.7;
pub const CAMPOM_GP_K: f64 = 8.0;
pub const CAMPOM_SOS_TRANSFER_RATE: f64 = 0.5;
/// Transfer rate applied to player-level SOS in the parallel `_psos` tier.
/// Scaled down from the conference-SOS rate because `player_sos` (cstat
/// minutes-weighted opponent adj-efficiency-margin) has ~2.5× the magnitude
/// of `conf_sos` (CamPom GBPM units). 0.15 gives a Big Ten player roughly
/// the same ±2 GBPM adjustment as the conf-SOS path.
pub const CAMPOM_PLAYER_SOS_TRANSFER_RATE: f64 = 0.15;
/// Minimum games-played threshold for a player to count toward conference
/// quality (`conf_sos`). Filters out small-sample noise from the SOS table.
pub const CAMPOM_SOS_MIN_GP: i32 = 20;
/// Games of evidence a player's preseason projection is worth in the CAM shown
/// while a season is played ([`compute_cam_rating`]), before the taper to zero
/// at [`FULL_SEASON_GAMES`]: 94% projection after one game, 72%
/// after five, 52% after ten, 22% after twenty.
///
/// Chosen, not the accuracy optimum. On a wide grid the walk-forward fit
/// (`training/experiments/experiment_cam_preseason_prior.py`, 2021-2026) lands
/// at 100-120, which beats 30 by about 0.01 MAE on remaining games, all of it
/// from the eighth game on. 30 is kept so the number follows what a player is
/// doing rather than what was projected. Freshmen use
/// [`CAM_FRESHMAN_PRIOR_GAMES`] instead. Larger than the team
/// [`PRESEASON_PRIOR_GAMES`] because a player's game says less than a team's.
pub const CAM_PRIOR_GAMES: f64 = 30.0;

/// [`CAM_PRIOR_GAMES`] for a freshman, whose projection comes from his recruit
/// profile rather than a college season: 92% projection after one game, 68%
/// after five, 46% after ten, 19% after twenty.
///
/// Freshmen are the one group whose fitted K differs from everyone else's
/// (`training/experiments/experiment_cam_prior_group_k.py`, 2021-2026 walk-forward
/// on remaining games). Splitting returners by transfer, class, projection tier,
/// minutes or archetype changed nothing. For freshmen 15-30 is a tie (MAE 2.737 /
/// 2.734 / 2.738 at 15 / 20 / 30) and 10 starts to cost (2.757); 20 is the best
/// of them and lets a freshman's number follow his games sooner.
pub const CAM_FRESHMAN_PRIOR_GAMES: f64 = 20.0;

/// Games of evidence the ROLE a projection assumes is worth in
/// [`compute_cam_rating`], on the same taper: 81% after one game, 42% after
/// five, 23% after ten, none by a full season.
///
/// A projection is a full-season CAM, and CAM scales a player's rate by his
/// minutes factor, so a projection of 12 is a projection of a starter. How much
/// a player plays is known within a few games; how well he plays per possession
/// is not. So the prior is rescaled by `role / implied`, where `implied` is the
/// minutes factor the projection assumes ([`cam_implied_role`]) and `role` moves
/// from it to the player's observed MPG factor on this faster curve, while the
/// rescaled prior keeps blending with the stat on [`CAM_PRIOR_GAMES`] /
/// [`CAM_FRESHMAN_PRIOR_GAMES`].
///
/// Fitted walk-forward, 2021-2026, on remaining games with no minutes floor
/// (`training/experiments/experiment_cam_role_aware_prior.py`, variant
/// `served_role_closed`): K = 3-8 in every fold, 5 in the last three for both
/// freshmen and returners. Pooled MAE 2.543 -> 2.536 (z -15.7), better in all
/// six seasons and at every checkpoint, most in the first five games. Freshmen
/// projected 4+ who play well under the implied role: 4.01 -> 3.64.
///
/// MPG rather than Min%, on both sides: Min% falls when a player misses games,
/// which would cut his prior again for time he was not on the floor (#414).
///
/// One known gap between the fit and serving: the replay normalises a player's
/// minutes by the whole season's mean minutes share, while the served
/// `min_factor` divides by the mean MPG of the season so far. The two differ a
/// little in the first weeks, so the implied-role coefficients below are
/// applied on a slightly different scale from the one they were fitted on.
pub const CAM_ROLE_PRIOR_GAMES: f64 = 5.0;

/// The minutes factor a projection implies, `a + b·max(prior, 0) + c·max(−prior, 0)`
/// (+ `d·last season's MPG factor` for a returner). Linear in the prior's two
/// halves because CAM scales with minutes either way: a strongly negative
/// projection is also a regular's. Least squares on every season 2016-2026 of
/// the experiment above (`closed_coef_all_seasons`).
pub const CAM_IMPLIED_ROLE_FRESHMAN: [f64; 3] = [0.9071, 0.0350, 0.0544];
/// Returner half of [`CAM_IMPLIED_ROLE_FRESHMAN`]: `[a, b, c, d]`. A returner with
/// no row last season (the replay had none) gets no role term.
pub const CAM_IMPLIED_ROLE_RETURNER: [f64; 4] = [0.5767, 0.0058, -0.0080, 0.5351];
/// Floor on the implied minutes factor, so the rescale never divides by ~0.
pub const CAM_IMPLIED_ROLE_FLOOR: f64 = 0.3;

/// The same curve as SQL, for [`compute_cam_rating`]: an expression over the
/// columns `prior`, `freshman` and `last_mf`, reading the coefficient arrays
/// from the given placeholders. NULL for a returner with no last-season factor.
/// One source for the query and for the test that pins it to
/// [`cam_implied_role`] (`tests/cam_rating.rs`).
pub fn cam_implied_role_sql(freshman_coef: &str, returner_coef: &str, floor: &str) -> String {
    let (f, r) = (freshman_coef, returner_coef);
    format!(
        "CASE WHEN freshman
              THEN greatest({f}[1] + {f}[2] * greatest(prior, 0.0)
                            + {f}[3] * greatest(-prior, 0.0), {floor})
              WHEN last_mf IS NULL THEN NULL
              ELSE greatest({r}[1] + {r}[2] * greatest(prior, 0.0)
                            + {r}[3] * greatest(-prior, 0.0)
                            + {r}[4] * last_mf, {floor})
         END"
    )
}

/// [`CAM_IMPLIED_ROLE_FRESHMAN`] / [`CAM_IMPLIED_ROLE_RETURNER`] evaluated, or
/// `None` for a returner with no last-season factor. The SQL twin is
/// [`cam_implied_role_sql`]; a DB test checks they agree.
pub fn cam_implied_role(prior: f64, freshman: bool, last_min_factor: Option<f64>) -> Option<f64> {
    let (pos, neg) = (prior.max(0.0), (-prior).max(0.0));
    let raw = if freshman {
        let [a, b, c] = CAM_IMPLIED_ROLE_FRESHMAN;
        a + b * pos + c * neg
    } else {
        let [a, b, c, d] = CAM_IMPLIED_ROLE_RETURNER;
        a + b * pos + c * neg + d * last_min_factor?
    };
    Some(raw.max(CAM_IMPLIED_ROLE_FLOOR))
}

/// The CAM shown while a season is played: the stat blended with the player's
/// preseason projection by games played, as the team ratings blend theirs.
///
/// `GP / (GP + 8)` shrinks toward zero, so the night after opening night every
/// player reads as a replacement and nothing reaches a tier. Replacing that
/// zero with the player's own projection finds 22 of the eventual top 50 after
/// one game where the stat finds 8, and leaves a rating with the spread of a
/// finished season (`experiment_cam_preseason_prior.py`).
///
/// The projection's weight is [`tapered_prior_weight`], the same curve as the
/// team ratings, so the number becomes the stat as the games arrive. A freshman's
/// projection comes from his recruit profile and is worth fewer games
/// ([`CAM_FRESHMAN_PRIOR_GAMES`]) than a returner's ([`CAM_PRIOR_GAMES`]). It is left NULL,
/// and readers fall back to `cam_gbpm_v3_psos`, in three cases: a season with
/// no games left to play, a player with a full season of games, and a player
/// with no projection. That last group (mostly arrivals from outside Division
/// I) keeps the stat because no shrinkage target beat it by more than 0.05 MAE.
///
/// Strength of schedule reads the opponents' blended ratings by the same
/// weight. Their raw AdjEM after one game is mostly that game: a team that lost
/// by 40 rates near -60, which charged the winner's players for their own win.
///
/// The O and D halves split the projection around the player's last-season
/// profile, as the team ratings split theirs (#451), or evenly with no history.
///
/// The projection is first rescaled to the role the player is actually
/// playing ([`CAM_ROLE_PRIOR_GAMES`]): a projected starter who comes off the
/// bench keeps the projection's per-possession value, not its minutes.
async fn compute_cam_rating(pool: &PgPool, season: i32) -> Result<u64, sqlx::Error> {
    if !season_in_progress(pool, season).await? {
        return Ok(0);
    }

    let full_season_weight = FULL_SEASON_GAMES / (FULL_SEASON_GAMES + CAMPOM_GP_K);
    let end_weight = CAM_PRIOR_GAMES / (CAM_PRIOR_GAMES + FULL_SEASON_GAMES);
    let freshman_end_weight =
        CAM_FRESHMAN_PRIOR_GAMES / (CAM_FRESHMAN_PRIOR_GAMES + FULL_SEASON_GAMES);
    let role_end_weight = CAM_ROLE_PRIOR_GAMES / (CAM_ROLE_PRIOR_GAMES + FULL_SEASON_GAMES);

    let sql = "WITH projected AS (
             -- A row with no band is a passthrough, not model output (see
             -- `trajectory::fetch_player_season_projection`), so it is no prior.
             -- A roster row is keyed by the player's base-season id, and a
             -- recruit's by the recruit id. torvik_pid is the stable key across
             -- seasons; natstat_id changes when a player transfers.
             SELECT DISTINCT ON (b.torvik_pid)
                    b.torvik_pid, s.projected_cam_mean::float8 AS prior,
                    s.source = 'freshman' AS freshman
               FROM player_season_projection s
               -- Collapsed by DISTINCT ON torvik_pid, and a human with two
               -- profiles should rate on both.
               JOIN torvik_player_stats b ON b.player_id = s.player_id -- ALLOW_TORVIK_PLAYER_ID_JOIN
              WHERE s.target_season = $1
                AND s.projected_cam_lower IS NOT NULL
              ORDER BY b.torvik_pid, b.season DESC
         ),
         recruited AS (
             SELECT DISTINCT ON (t.torvik_pid)
                    t.torvik_pid, s.projected_cam_mean::float8 AS prior, true AS freshman
               FROM player_season_projection s
               JOIN recruits r ON r.id = s.player_id
               JOIN torvik_player_stats t -- ALLOW_TORVIK_PLAYER_ID_JOIN, as above
                 ON t.player_id = r.cstat_player_id AND t.season = $1
              WHERE s.target_season = $1 AND s.source = 'freshman'
                AND s.projected_cam_lower IS NOT NULL
              ORDER BY t.torvik_pid, s.projected_cam_mean DESC
         ),
         priors AS (
             SELECT * FROM projected
             UNION ALL
             SELECT * FROM recruited r
              WHERE NOT EXISTS (
                  SELECT 1 FROM projected p WHERE p.torvik_pid = r.torvik_pid
              )
         ),
         last_season AS (
             SELECT torvik_pid,
                    cam_o_gbpm_v3_psos AS o, cam_d_gbpm_v3_psos AS d
               FROM torvik_player_stats
              WHERE season = $1 - 1
                AND abs(cam_o_gbpm_v3_psos) <= 30 AND abs(cam_d_gbpm_v3_psos) <= 30
         ),
         last_role AS (
             -- Last season's MPG factor, from the player's main row, for the
             -- role a returner's projection implies.
             SELECT DISTINCT ON (torvik_pid) torvik_pid, min_factor AS last_mf
               FROM torvik_player_stats
              WHERE season = $1 - 1 AND torvik_pid IS NOT NULL AND min_factor IS NOT NULL
              ORDER BY torvik_pid, total_minutes DESC NULLS LAST
         ),
         opponents AS (
             SELECT pgs.player_id,
                    SUM(COALESCE(tss.blended_adj_efficiency_margin,
                                 tss.adj_efficiency_margin, 0) * pgs.minutes)
                        / NULLIF(SUM(pgs.minutes), 0) AS blended_sos,
                    SUM(COALESCE(tss.adj_efficiency_margin, 0) * pgs.minutes)
                        / NULLIF(SUM(pgs.minutes), 0) AS raw_sos
               FROM player_game_stats pgs
               LEFT JOIN team_season_stats tss
                 ON tss.team_id = pgs.opponent_id AND tss.season = $1
              WHERE pgs.season = $1 AND pgs.minutes > 0
              GROUP BY pgs.player_id
         ),
         weighted AS (
             -- tapered_prior_weight, on the freshman curve ($9, $10) for a
             -- projection from a recruit and the returner curve ($4, $5)
             -- otherwise.
             SELECT t.torvik_pid, pr.prior, t.ogbpm, t.dgbpm, t.usage_rate, t.mp_factor,
                    t.adj_gbpm, l.o AS last_o, l.d AS last_d,
                    op.blended_sos, op.raw_sos,
                    CASE WHEN pr.freshman
                         THEN (($9 / ($9 + t.games_played)) - $10) / (1.0 - $10)
                         ELSE (($4 / ($4 + t.games_played)) - $5) / (1.0 - $5)
                    END AS w,
                    pr.freshman, lr.last_mf,
                    t.min_factor AS mf,
                    greatest(0.0, (($13 / ($13 + t.games_played)) - $14) / (1.0 - $14)) AS v
               FROM torvik_player_stats t
               JOIN priors pr ON pr.torvik_pid = t.torvik_pid
               JOIN opponents op ON op.player_id = t.player_id
               LEFT JOIN last_season l ON l.torvik_pid = t.torvik_pid
               LEFT JOIN last_role lr ON lr.torvik_pid = t.torvik_pid
              WHERE t.season = $1 AND t.adj_gbpm IS NOT NULL AND t.mp_factor IS NOT NULL
         ),
         roled AS (
             -- The projection at the role he is playing: its minutes factor
             -- moves from the implied one to his observed MPG factor on the
             -- CAM_ROLE_PRIOR_GAMES taper ($13, $14), its rate stays. No
             -- implied role or no observed factor leaves the prior as it is.
             SELECT *, CASE WHEN implied IS NULL OR mf IS NULL THEN 1.0
                            ELSE (v * implied + (1.0 - v) * mf) / implied
                       END AS role_ratio
               FROM (
                   -- The role the projection implies (cam_implied_role), NULL
                   -- for a returner with no factor last season.
                   SELECT *, __IMPLIED_ROLE__ AS implied FROM weighted
               ) x
         ),
         parts AS (
             -- The last-season O-D gap is scaled with the prior, so a rescaled
             -- bench player's halves keep the shape they had before rescaling.
             SELECT torvik_pid, prior * role_ratio AS prior, w, mp_factor, adj_gbpm,
                    last_o * role_ratio AS last_o, last_d * role_ratio AS last_d,
                    ($2 * (w * blended_sos + (1.0 - w) * raw_sos)) AS sos_adj,
                    ogbpm * power(usage_rate / $6, $7) AS adj_o,
                    dgbpm * (1.0 - $8 * usage_rate / $6) AS adj_d
               FROM roled
              WHERE w > 0
         ),
         shares AS (
             -- Magnitude shares, bounded, for the same reason as the Tier-3 split.
             SELECT *, CASE WHEN abs(adj_o) + abs(adj_d) > 1e-9
                            THEN abs(adj_o) / (abs(adj_o) + abs(adj_d)) ELSE 0.5
                       END AS o_share
               FROM parts
         )
         UPDATE torvik_player_stats t SET
             cam_rating_prior_w = s.w,
             cam_rating   = s.w * s.prior
                          + (1.0 - s.w) * (s.adj_gbpm + s.sos_adj) * s.mp_factor * $3,
             cam_rating_o = s.w * (s.prior + COALESCE(s.last_o - s.last_d, 0.0)) / 2.0
                          + (1.0 - s.w) * (s.adj_o + s.sos_adj * s.o_share) * s.mp_factor * $3,
             cam_rating_d = s.w * (s.prior - COALESCE(s.last_o - s.last_d, 0.0)) / 2.0
                          + (1.0 - s.w) * (s.adj_d + s.sos_adj * (1.0 - s.o_share))
                                        * s.mp_factor * $3
           FROM shares s
          WHERE t.season = $1 AND t.torvik_pid = s.torvik_pid"
        .replace("__IMPLIED_ROLE__", &cam_implied_role_sql("$11", "$12", "$15"));
    let rated = sqlx::query(&sql)
        .bind(season) // $1
        .bind(CAMPOM_PLAYER_SOS_TRANSFER_RATE) // $2
        .bind(full_season_weight) // $3
        .bind(CAM_PRIOR_GAMES) // $4
        .bind(end_weight) // $5
        .bind(CAMPOM_USG_REF) // $6
        .bind(CAMPOM_OFFENSE_EXPONENT) // $7
        .bind(CAMPOM_DEFENSE_DISCOUNT) // $8
        .bind(CAM_FRESHMAN_PRIOR_GAMES) // $9
        .bind(freshman_end_weight) // $10
        .bind(&CAM_IMPLIED_ROLE_FRESHMAN[..]) // $11
        .bind(&CAM_IMPLIED_ROLE_RETURNER[..]) // $12
        .bind(CAM_ROLE_PRIOR_GAMES) // $13
        .bind(role_end_weight) // $14
        .bind(CAM_IMPLIED_ROLE_FLOOR) // $15
        .execute(pool)
        .await?;
    Ok(rated.rows_affected())
}

/// A name as a matching key: lowercase, no punctuation, no generational suffix.
/// An accented spelling simply fails to match, which leaves a blank rather than
/// a wrong player.
fn name_key(column: &str) -> String {
    format!(
        r"regexp_replace(regexp_replace(lower({column}), '[.''-]', '', 'g'), '\s+(jr|sr|ii|iii|iv|v)$', '')"
    )
}

/// CAM for a player who has played but has no Torvik row: his projection, in
/// `player_season_stats.projected_cam`.
///
/// Torvik counts games between Division I teams, so everyone on a team that
/// opens against a non-D1 opponent has no row and no rating, and a whole season
/// has none in the days before Torvik publishes it. With no game Torvik counts,
/// the projection is all that is known about him. The row clears on the night
/// he gets a Torvik row, when [`compute_cam_rating`] takes over.
///
/// He has no `torvik_pid`, and a transfer has a new `natstat_id`, so he is
/// matched by name on his team, or by the recruit link. A match must be one
/// player to one projection, both ways: an ambiguous one is left blank rather
/// than risk showing another player's number. Against 596 such players in 2027 this matched 292 with no
/// ambiguity and no disagreement with the other links; the rest have no
/// projection on that team.
///
/// Runs before `compute_campom` looks at Torvik, which it returns early on
/// when the season has no rows, the case this matters most for.
async fn compute_projected_cam(pool: &PgPool, season: i32) -> Result<u64, sqlx::Error> {
    sqlx::query(
        "UPDATE player_season_stats
            SET projected_cam = NULL, projected_cam_o = NULL, projected_cam_d = NULL
          WHERE season = $1 AND projected_cam IS NOT NULL",
    )
    .bind(season)
    .execute(pool)
    .await?;
    if !season_in_progress(pool, season).await? {
        return Ok(0);
    }

    let query = format!(
        "WITH unrated AS (
             SELECT DISTINCT p.id AS player_id, t.natstat_id AS team_key,
                    {name} AS name, {display} AS display_name
               FROM player_season_stats pss
               JOIN players p ON p.id = pss.player_id AND p.season = pss.season
               JOIN teams t ON t.id = pss.team_id
              WHERE pss.season = $1
                AND NOT EXISTS (
                    SELECT 1 FROM torvik_player_stats x
                     WHERE x.player_id = p.id AND x.season = $1
                )
         ),
         -- A row with no band is a passthrough, not model output.
         projections AS (
             SELECT s.player_id AS source_id, s.projected_cam_mean::float8 AS prior,
                    {projected} AS name, t.natstat_id AS team_key
               FROM player_season_projection s
               JOIN teams t ON t.id = s.team_id
              WHERE s.target_season = $1 AND s.projected_cam_lower IS NOT NULL
         ),
         candidates AS (
             SELECT u.player_id, pr.source_id, pr.prior
               FROM unrated u
               JOIN projections pr
                 ON pr.team_key = u.team_key
                AND pr.name IN (u.name, u.display_name)
             UNION
             SELECT u.player_id, pr.source_id, pr.prior
               FROM unrated u
               JOIN recruits r ON r.cstat_player_id = u.player_id
               JOIN projections pr ON pr.source_id = r.id
         ),
         matched AS (
             SELECT player_id, min(source_id::text)::uuid AS source_id, min(prior) AS prior
               FROM candidates
              GROUP BY player_id
             HAVING count(DISTINCT source_id) = 1
         ),
         -- Each way round: two same-named players on a team cannot both be
         -- the one projection, and neither is known to be.
         claimed AS (
             SELECT *, count(*) OVER (PARTITION BY source_id) AS claimants FROM matched
         ),
         shaped AS (
             -- The halves split around last season's profile, as
             -- `compute_cam_rating` does, or evenly with no history.
             SELECT DISTINCT ON (m.player_id) m.player_id, m.prior,
                    COALESCE(l.cam_o_gbpm_v3_psos - l.cam_d_gbpm_v3_psos, 0.0) AS gap
               FROM claimed m
               LEFT JOIN torvik_player_stats l -- ALLOW_TORVIK_PLAYER_ID_JOIN: DISTINCT ON
                 ON l.player_id = m.source_id AND l.season = $1 - 1
                AND abs(l.cam_o_gbpm_v3_psos) <= 30 AND abs(l.cam_d_gbpm_v3_psos) <= 30
              WHERE m.claimants = 1
              ORDER BY m.player_id, l.torvik_pid
         )
         UPDATE player_season_stats pss SET
             projected_cam   = s.prior,
             projected_cam_o = (s.prior + s.gap) / 2.0,
             projected_cam_d = (s.prior - s.gap) / 2.0
           FROM shaped s
          WHERE pss.player_id = s.player_id AND pss.season = $1",
        name = name_key("p.name"),
        display = name_key("p.display_name"),
        projected = name_key("s.name"),
    );
    let written = sqlx::query(&query).bind(season).execute(pool).await?;
    Ok(written.rows_affected())
}

/// Compute CamPom composite player-valuation metrics.
///
/// Reads inputs from `torvik_player_stats` (`ogbpm`, `dgbpm`, `usage_rate`,
/// `min_per`, `total_minutes`, `games_played`, `conf`) and writes the full
/// chain of intermediates and final composites back to the same row.
///
/// The o-side and d-side components of `adj_gbpm` are tracked separately so
/// each tier (`cam_gbpm`, `cam_gbpm_v2`, `cam_gbpm_v3`) gets first-class
/// offensive / defensive splits in addition to the total.
pub async fn compute_campom(pool: &PgPool, season: i32) -> Result<u64, sqlx::Error> {
    // Wipe any stale composite values first so unmatched / unqualified rows
    // (missing inputs) end up NULL rather than retaining last run's numbers.
    sqlx::query(
        "UPDATE torvik_player_stats SET
             min_factor = NULL, mp_factor = NULL, gp_weight = NULL,
             adj_gbpm = NULL, conf_sos = NULL, sos_adj = NULL, adj_gbpm_sos = NULL,
             cam_gbpm = NULL, cam_o_gbpm = NULL, cam_d_gbpm = NULL, min_adj_gbpm = NULL,
             cam_gbpm_v2 = NULL, cam_o_gbpm_v2 = NULL, cam_d_gbpm_v2 = NULL, min_adj_gbpm_v2 = NULL,
             cam_gbpm_v3 = NULL, cam_o_gbpm_v3 = NULL, cam_d_gbpm_v3 = NULL, min_adj_gbpm_v3 = NULL,
             psos_adj = NULL, adj_gbpm_psos = NULL,
             cam_gbpm_v3_psos = NULL, cam_o_gbpm_v3_psos = NULL,
             cam_d_gbpm_v3_psos = NULL, min_adj_gbpm_v3_psos = NULL,
             cam_gbpm_v3_psos_pct = NULL,
             cam_rating = NULL, cam_rating_o = NULL, cam_rating_d = NULL,
             cam_rating_prior_w = NULL,
             updated_at = now()
         WHERE season = $1",
    )
    .bind(season)
    .execute(pool)
    .await?;

    let projected = compute_projected_cam(pool, season).await?;
    info!(projected, season, "wrote projection-only CAM");

    // Season constants. Computed over the full cohort (no GP filter) per the
    // methodology doc; only the SOS table uses the GP>=20 stable subset.
    //
    // Column-naming gotcha: `torvik_player_stats.total_minutes` actually holds
    // minutes-per-game (Torvik's `mp`), and `minutes_per_game` actually holds
    // Min% (Torvik's `Min_per`, copied to the new `min_per` column in
    // migration 014). The misnomers predate this work; CamPom reads what each
    // column truly contains. A schema rename is a follow-up.
    let row: (Option<f64>, Option<f64>) = sqlx::query_as(
        "SELECT AVG(total_minutes)::float8 AS mean_mp,
                AVG(min_per)::float8 AS mean_min_per
           FROM torvik_player_stats
          WHERE season = $1
            AND ogbpm IS NOT NULL AND dgbpm IS NOT NULL
            AND usage_rate IS NOT NULL AND min_per IS NOT NULL
            AND total_minutes IS NOT NULL AND games_played IS NOT NULL
            AND games_played > 0",
    )
    .bind(season)
    .fetch_one(pool)
    .await?;

    let (mean_mp, mean_min_per) = match (row.0, row.1) {
        (Some(a), Some(b)) if a > 0.0 && b > 0.0 => (a, b),
        _ => {
            info!(season, "compute_campom: no qualified torvik rows; skipping");
            return Ok(0);
        }
    };

    info!(season, mean_mp, mean_min_per, "CamPom season constants");

    // Step 1-3: per-row intermediates and conference-neutral composites.
    // Done in one UPDATE; SOS is layered on after we know per-conference means.
    //
    // adj_gbpm offense component: OGBPM × (USG/USG_REF)^OFFENSE_EXPONENT × ...
    // adj_gbpm defense component: DGBPM × (1 − DEFENSE_DISCOUNT × USG/USG_REF)
    let r1 = sqlx::query(
        "WITH team_games AS (
             -- A team's games, as the most any of its players has played, so
             -- both sides of `avail` count the games Torvik counts.
             SELECT team_name, MAX(games_played)::float8 AS games
               FROM torvik_player_stats
              WHERE season = $1 AND games_played > 0
              GROUP BY team_name
         ),
         factors AS (
             -- mp_factor with the missed-games part of Min%'s penalty undone
             -- down to CAMPOM_AVAILABILITY_FLOOR ($9). A player who played
             -- every game is untouched.
             SELECT t.id,
                    power(t.min_per / $3, $5)
                      / sqrt(greatest(least(t.games_played / tg.games, 1.0), $9)) AS mpf
               FROM torvik_player_stats t
               JOIN team_games tg ON tg.team_name = t.team_name
              WHERE t.season = $1
         )
         UPDATE torvik_player_stats t SET
             min_factor   = power(total_minutes / $2, $5),
             mp_factor    = f.mpf,
             gp_weight    = games_played::float8 / (games_played::float8 + $4),
             adj_gbpm     = ogbpm * power(usage_rate / $6, $7)
                          + dgbpm * (1.0 - $8 * usage_rate / $6),
             cam_o_gbpm   = ogbpm * power(usage_rate / $6, $7) * f.mpf,
             cam_d_gbpm   = dgbpm * (1.0 - $8 * usage_rate / $6) * f.mpf,
             cam_gbpm     = (ogbpm * power(usage_rate / $6, $7)
                           + dgbpm * (1.0 - $8 * usage_rate / $6))
                          * f.mpf,
             min_adj_gbpm = (ogbpm * power(usage_rate / $6, $7)
                           + dgbpm * (1.0 - $8 * usage_rate / $6))
                          * power(total_minutes / $2, $5),
             updated_at   = now()
           FROM factors f
         WHERE f.id = t.id AND t.season = $1
           AND ogbpm IS NOT NULL AND dgbpm IS NOT NULL
           AND usage_rate IS NOT NULL
           AND min_per IS NOT NULL AND min_per > 0
           AND total_minutes IS NOT NULL AND games_played IS NOT NULL
           AND games_played > 0",
    )
    .bind(season) // $1
    .bind(mean_mp) // $2
    .bind(mean_min_per) // $3
    .bind(CAMPOM_GP_K) // $4
    .bind(CAMPOM_MINUTES_EXPONENT) // $5
    .bind(CAMPOM_USG_REF) // $6
    .bind(CAMPOM_OFFENSE_EXPONENT) // $7
    .bind(CAMPOM_DEFENSE_DISCOUNT) // $8
    .bind(CAMPOM_AVAILABILITY_FLOOR) // $9
    .execute(pool)
    .await?;

    // Tier 2: GP-shrunk versions (× gp_weight)
    sqlx::query(
        "UPDATE torvik_player_stats SET
             cam_gbpm_v2     = cam_gbpm     * gp_weight,
             cam_o_gbpm_v2   = cam_o_gbpm   * gp_weight,
             cam_d_gbpm_v2   = cam_d_gbpm   * gp_weight,
             min_adj_gbpm_v2 = min_adj_gbpm * gp_weight
         WHERE season = $1 AND adj_gbpm IS NOT NULL",
    )
    .bind(season)
    .execute(pool)
    .await?;

    // Step 4: conference SOS, restricted to stable estimates (GP >= threshold).
    // conf_sos = avg(adj_gbpm in conference) − overall_mean(adj_gbpm).
    let r4 = sqlx::query(
        "WITH stable AS (
             SELECT conf, adj_gbpm
               FROM torvik_player_stats
              WHERE season = $1
                AND games_played >= $2
                AND adj_gbpm IS NOT NULL
                AND conf IS NOT NULL
         ),
         overall AS (SELECT AVG(adj_gbpm) AS mean FROM stable),
         conf_q  AS (SELECT conf, AVG(adj_gbpm) - (SELECT mean FROM overall) AS sos
                       FROM stable GROUP BY conf)
         UPDATE torvik_player_stats t SET
             conf_sos     = c.sos,
             sos_adj      = c.sos * $3,
             adj_gbpm_sos = t.adj_gbpm + c.sos * $3
           FROM conf_q c
          WHERE t.season = $1
            AND t.conf = c.conf
            AND t.adj_gbpm IS NOT NULL",
    )
    .bind(season) // $1
    .bind(CAMPOM_SOS_MIN_GP) // $2
    .bind(CAMPOM_SOS_TRANSFER_RATE) // $3
    .execute(pool)
    .await?;

    // Tier 3: SOS-then-volume-then-shrinkage. SOS is applied on top of
    // adj_gbpm so it scales with mp_factor (and is subsequently shrunk by GP).
    //
    // Offensive / defensive split of SOS: proportional to each side's
    // MAGNITUDE share, |adj_o| / (|adj_o| + |adj_d|) — bounded [0, 1], so the
    // halves always sum exactly to the net and can never blow up. (The
    // original signed-share allocation, sos_adj * adj_o / adj_gbpm, exploded
    // whenever adj_gbpm ≈ 0 with opposite-signed components: a −2.2-ogbpm
    // guard could read cam_o +23.6 with cam_d −22.2 cancelling it — the
    // "Myles Rice 2026" bug, hundreds of low-|net| players affected, junk up
    // to ±17,558. Magnitude shares agree with signed shares whenever both
    // halves carry the net's sign — i.e. for every player the split was
    // ever sane for.) 50/50 fallback only when both halves are ~0.
    sqlx::query(
        "UPDATE torvik_player_stats SET
             cam_gbpm_v3     = adj_gbpm_sos * mp_factor * gp_weight,
             min_adj_gbpm_v3 = adj_gbpm_sos * min_factor * gp_weight,
             cam_o_gbpm_v3   = (
                 ogbpm * power(usage_rate / $2, $3)
                 + sos_adj * CASE
                     WHEN abs(ogbpm * power(usage_rate / $2, $3))
                          + abs(dgbpm * (1.0 - $4 * usage_rate / $2)) > 1e-9
                       THEN abs(ogbpm * power(usage_rate / $2, $3))
                            / (abs(ogbpm * power(usage_rate / $2, $3))
                               + abs(dgbpm * (1.0 - $4 * usage_rate / $2)))
                     ELSE 0.5
                   END
               ) * mp_factor * gp_weight,
             cam_d_gbpm_v3   = (
                 dgbpm * (1.0 - $4 * usage_rate / $2)
                 + sos_adj * CASE
                     WHEN abs(ogbpm * power(usage_rate / $2, $3))
                          + abs(dgbpm * (1.0 - $4 * usage_rate / $2)) > 1e-9
                       THEN abs(dgbpm * (1.0 - $4 * usage_rate / $2))
                            / (abs(ogbpm * power(usage_rate / $2, $3))
                               + abs(dgbpm * (1.0 - $4 * usage_rate / $2)))
                     ELSE 0.5
                   END
               ) * mp_factor * gp_weight
         WHERE season = $1
           AND adj_gbpm_sos IS NOT NULL",
    )
    .bind(season) // $1
    .bind(CAMPOM_USG_REF) // $2
    .bind(CAMPOM_OFFENSE_EXPONENT) // $3
    .bind(CAMPOM_DEFENSE_DISCOUNT) // $4
    .execute(pool)
    .await?;

    // Parallel Tier-3: same machinery, but with cstat's player-level SOS
    // (`player_season_stats.player_sos`, minutes-weighted opponent
    // adj-efficiency-margin) instead of conference-level. Only populated for
    // players with a `player_sos` row; others stay NULL.
    //
    // `player_sos` is per (player, TEAM), so a player with stints at two teams
    // has two rows, and an `UPDATE … FROM` keyed on (player, season) alone
    // applied whichever one Postgres reached first. The same inputs then gave
    // different CAM in different databases and runs — up to 3.6 points, on the
    // value every projection model trains on (#410). The stints are collapsed
    // to one minutes-weighted SOS first; a single-team player's value is his
    // one row, unchanged.
    let r_psos = sqlx::query(
        "UPDATE torvik_player_stats t SET
             psos_adj      = pss.player_sos * $2,
             adj_gbpm_psos = t.adj_gbpm + pss.player_sos * $2,
             cam_gbpm_v3_psos     = (t.adj_gbpm + pss.player_sos * $2)
                                  * t.mp_factor * t.gp_weight,
             min_adj_gbpm_v3_psos = (t.adj_gbpm + pss.player_sos * $2)
                                  * t.min_factor * t.gp_weight,
             -- Magnitude-share SOS allocation — same rationale as the v3
             -- split above (signed shares exploded for low-|net| players).
             cam_o_gbpm_v3_psos   = (
                 t.ogbpm * power(t.usage_rate / $3, $4)
                 + (pss.player_sos * $2) * CASE
                     WHEN abs(t.ogbpm * power(t.usage_rate / $3, $4))
                          + abs(t.dgbpm * (1.0 - $5 * t.usage_rate / $3)) > 1e-9
                       THEN abs(t.ogbpm * power(t.usage_rate / $3, $4))
                            / (abs(t.ogbpm * power(t.usage_rate / $3, $4))
                               + abs(t.dgbpm * (1.0 - $5 * t.usage_rate / $3)))
                     ELSE 0.5
                   END
               ) * t.mp_factor * t.gp_weight,
             cam_d_gbpm_v3_psos   = (
                 t.dgbpm * (1.0 - $5 * t.usage_rate / $3)
                 + (pss.player_sos * $2) * CASE
                     WHEN abs(t.ogbpm * power(t.usage_rate / $3, $4))
                          + abs(t.dgbpm * (1.0 - $5 * t.usage_rate / $3)) > 1e-9
                       THEN abs(t.dgbpm * (1.0 - $5 * t.usage_rate / $3))
                            / (abs(t.ogbpm * power(t.usage_rate / $3, $4))
                               + abs(t.dgbpm * (1.0 - $5 * t.usage_rate / $3)))
                     ELSE 0.5
                   END
               ) * t.mp_factor * t.gp_weight
           FROM (
               SELECT player_id, season,
                      -- Minutes-weighted across stints; a player whose rows
                      -- carry no minutes falls back to the plain mean.
                      COALESCE(
                          SUM(player_sos * COALESCE(games_played * minutes_per_game, 0))
                              / NULLIF(SUM(COALESCE(games_played * minutes_per_game, 0)), 0),
                          AVG(player_sos)
                      ) AS player_sos
                 FROM player_season_stats
                WHERE season = $1 AND player_sos IS NOT NULL
                GROUP BY player_id, season
           ) pss
          WHERE pss.player_id = t.player_id
            AND pss.season = t.season
            AND t.season = $1
            AND t.adj_gbpm IS NOT NULL",
    )
    .bind(season) // $1
    .bind(CAMPOM_PLAYER_SOS_TRANSFER_RATE) // $2
    .bind(CAMPOM_USG_REF) // $3
    .bind(CAMPOM_OFFENSE_EXPONENT) // $4
    .bind(CAMPOM_DEFENSE_DISCOUNT) // $5
    .execute(pool)
    .await?;

    let rated = compute_cam_rating(pool, season).await?;

    // Percentile companion for the canonical site-wide CamPom score, over the
    // number readers see (the stat itself outside a season in progress).
    // Restricted to qualified players (the season's games floor, see
    // `queries::percentile_min_games`, and >=10 MPG via the misnamed
    // `total_minutes` column which actually holds MP). Unqualified players
    // get NULL — the API/UI defaults filter them out.
    let min_games = crate::queries::percentile_min_games(pool, season).await?;
    let r_pct = sqlx::query(
        "WITH ranked AS (
             SELECT torvik_pid, season,
                    PERCENT_RANK() OVER (
                        ORDER BY COALESCE(cam_rating, cam_gbpm_v3_psos)
                    ) AS pct
               FROM torvik_player_stats
              WHERE season = $1
                AND cam_gbpm_v3_psos IS NOT NULL
                AND games_played >= $2
                AND total_minutes >= 10
         )
         UPDATE torvik_player_stats t
            SET cam_gbpm_v3_psos_pct = r.pct
           FROM ranked r
          WHERE t.torvik_pid = r.torvik_pid
            AND t.season = r.season",
    )
    .bind(season)
    .bind(min_games)
    .execute(pool)
    .await?;

    info!(
        per_player = r1.rows_affected(),
        with_sos = r4.rows_affected(),
        with_psos = r_psos.rows_affected(),
        with_pct = r_pct.rows_affected(),
        rated,
        season,
        "computed CamPom composites"
    );
    Ok(r1.rows_affected())
}

/// Torvik conference codes → cstat's (NatStat-style) conference labels.
///
/// Torvik carries a season-scoped, realignment-accurate conference for every
/// team/season (2015+), which we treat as authoritative over NatStat's field:
/// NatStat mislabels realignment (e.g. Utah as `BIG10` after its 2024-25 move
/// to the Big 12) and leaves historical seasons null (rendered "Independent").
/// We keep the target labels in NatStat's vocabulary so the frontend's P5
/// filter and existing display are unaffected. See issues #171 and #122.
pub const TORVIK_CONF_TO_CSTAT: &[(&str, &str)] = &[
    ("A10", "A-10"),
    ("ACC", "ACC"),
    ("AE", "A-EAST"),
    ("Amer", "AMER"),
    ("ASun", "A-SUN"),
    ("B10", "BIG10"),
    ("B12", "BIG12"),
    ("BE", "BIGEAST"),
    ("BSky", "BIGSKY"),
    ("BSth", "BIGSOUTH"),
    ("BW", "BIGWEST"),
    ("CAA", "CAA"),
    ("CUSA", "C-USA"),
    ("Horz", "HL"),
    ("ind", "IND"),
    ("Ind", "IND"),
    ("Ivy", "IVY"),
    ("MAAC", "MAAC"),
    ("MAC", "MAC"),
    ("MEAC", "MEAC"),
    ("MVC", "MVC"),
    ("MWC", "MWC"),
    ("NEC", "NEC"),
    ("OVC", "OVC"),
    ("P12", "PAC-12"),
    ("Pat", "PL"),
    ("SB", "SUNBELT"),
    ("SC", "SOCON"),
    ("SEC", "SEC"),
    ("Slnd", "SLC"),
    ("Sum", "SUMMIT"),
    ("SWAC", "SWAC"),
    // The WAC rebranded as the United Athletic Conference on 2026-07-01. The
    // old code stays mapped for the 2015-2026 history; the new one is here so
    // the correction keeps working the first time a 2027 Torvik row lands,
    // rather than silently leaving nine teams unlabelled.
    ("UAC", "UAC"),
    ("WAC", "WAC"),
    ("WCC", "WCC"),
];

/// cstat `short_name` → Torvik `team_name`, for the few teams whose names don't
/// match across sources (Torvik renames or truncates). Join-key only — this
/// never changes what's displayed, just which Torvik row supplies the
/// conference. Without these, the affected teams keep a null conference for the
/// historical seasons NatStat also left blank.
const TORVIK_TEAM_NAME_ALIASES: &[(&str, &str)] = &[
    ("Houston Baptist", "Houston Christian"),
    ("Texas A&M Corpus Christi", "Texas A&M Corpus Chris"),
];

/// Derive is_conference flag on games where both teams share a conference.
/// Also backfill point_diff on team_season_stats from team_game_stats.
///
/// Conference correction runs first: Torvik's per-season conf is authoritative
/// (see [`TORVIK_CONF_TO_CSTAT`]) and overwrites both `teams.conference` and
/// `team_season_stats.conference` for every team it matches (joined by
/// short_name). Teams Torvik can't match (a handful of name-spelling gaps per
/// season) fall through to the legacy team_game_stats.league backfill below.
pub async fn compute_derived_game_fields(pool: &PgPool, season: i32) -> Result<u64, sqlx::Error> {
    // Torvik-authoritative conference: overwrite always where Torvik matches.
    // VALUES built from the trusted internal consts (no injection surface).
    // Escape single quotes so an apostrophe in a future entry (e.g. "Saint
    // Mary's") can't break the literal, even though today's constants have none.
    let sql_lit = |s: &str| s.replace('\'', "''");
    let conf_values = TORVIK_CONF_TO_CSTAT
        .iter()
        .map(|(t, c)| format!("('{}','{}')", sql_lit(t), sql_lit(c)))
        .collect::<Vec<_>>()
        .join(",");
    let alias_values = TORVIK_TEAM_NAME_ALIASES
        .iter()
        .map(|(cstat_name, torvik_name)| {
            format!("('{}','{}')", sql_lit(cstat_name), sql_lit(torvik_name))
        })
        .collect::<Vec<_>>()
        .join(",");
    // Effective Torvik name for a team: an alias if one exists, else its own
    // short_name. Applied via a correlated lookup so the alias list stays tiny.
    let effective_name = "lower(COALESCE(\
            (SELECT na.torvik_name FROM name_alias na WHERE na.cstat_name = t.short_name), \
            t.short_name))";
    let r_conf_teams = sqlx::query(&format!(
        "WITH conf_map(torvik, cstat) AS (VALUES {conf_values}),
              name_alias(cstat_name, torvik_name) AS (VALUES {alias_values}),
              tv AS (
                  SELECT DISTINCT season, lower(team_name) AS team_lc, conf
                  FROM torvik_player_stats
                  WHERE conf IS NOT NULL
              )
         UPDATE teams t
            SET conference = m.cstat, updated_at = now()
           FROM tv
           JOIN conf_map m ON m.torvik = tv.conf
          WHERE tv.season = t.season
            AND tv.team_lc = {effective_name}
            AND t.season = $1
            AND t.conference IS DISTINCT FROM m.cstat"
    ))
    .bind(season)
    .execute(pool)
    .await?;
    let r_conf_tss = sqlx::query(&format!(
        "WITH conf_map(torvik, cstat) AS (VALUES {conf_values}),
              name_alias(cstat_name, torvik_name) AS (VALUES {alias_values}),
              tv AS (
                  SELECT DISTINCT season, lower(team_name) AS team_lc, conf
                  FROM torvik_player_stats
                  WHERE conf IS NOT NULL
              )
         UPDATE team_season_stats tss
            SET conference = m.cstat, updated_at = now()
           FROM teams t
           JOIN tv ON tv.season = t.season AND tv.team_lc = {effective_name}
           JOIN conf_map m ON m.torvik = tv.conf
          WHERE tss.team_id = t.id
            AND tss.season = $1
            AND tss.conference IS DISTINCT FROM m.cstat"
    ))
    .bind(season)
    .execute(pool)
    .await?;
    if r_conf_teams.rows_affected() > 0 || r_conf_tss.rows_affected() > 0 {
        info!(
            teams = r_conf_teams.rows_affected(),
            team_season_stats = r_conf_tss.rows_affected(),
            season,
            "corrected team conferences from Torvik"
        );
    }

    // Backfill teams.conference from the most common league in team_game_stats
    // (fallback for teams Torvik couldn't match; NULL-only so it never
    // overrides the Torvik correction above).
    let r0 = sqlx::query(
        "UPDATE teams t SET conference = sub.league, updated_at = now()
        FROM (
            SELECT team_id, league, ROW_NUMBER() OVER (PARTITION BY team_id ORDER BY COUNT(*) DESC) as rn
            FROM team_game_stats
            WHERE season = $1 AND league IS NOT NULL AND league != ''
            GROUP BY team_id, league
        ) sub
        WHERE t.id = sub.team_id AND sub.rn = 1
          AND t.season = $1
          AND t.conference IS NULL",
    )
    .bind(season)
    .execute(pool)
    .await?;
    if r0.rows_affected() > 0 {
        info!(count = r0.rows_affected(), "backfilled team conferences");
    }

    // is_conference: both teams in same conference. Derived unconditionally
    // from the (Torvik-corrected) conference above — NOT null-guarded — so it
    // stays consistent after a realignment or historical-conference fix. A
    // null-only guard would strand games computed before their teams had a
    // correct conference: e.g. every 2015-2020 conference game got flagged
    // non-conference when conference was still null, and NatStat's own flag
    // wrongly marked Utah's post-2025 Big 12 games non-conference (it still
    // has Utah in the Big Ten). Equality matches NatStat's definition where
    // both are correct (0 mismatches in clean seasons), so this loses nothing.
    let r1 = sqlx::query(
        "UPDATE games g
            SET is_conference = (ht.conference = at.conference AND ht.conference IS NOT NULL)
           FROM teams ht, teams at
          WHERE ht.id = g.home_team_id
            AND at.id = g.away_team_id
            AND g.season = $1
            AND g.is_conference IS DISTINCT FROM
                (ht.conference = at.conference AND ht.conference IS NOT NULL)",
    )
    .bind(season)
    .execute(pool)
    .await?;

    // is_neutral_site: promote a game the source calls a home game but that is
    // being played somewhere other than the host's own building (#400).
    //
    // NatStat flags neutral sites accurately for a season it has played, and
    // not at all for one it has only scheduled: `is_neutral_site` is false for
    // every one of the 1,827 ingested 2026-27 games. The games that acquire
    // the flag later are the November multi-team events, so until it does,
    // every marquee early-season game is projected with a home edge nobody
    // has. Duke at Connecticut is at T-Mobile Arena in Las Vegas and projects
    // Duke −0.5 on Connecticut's phantom 3.2 points; neutral, it is Duke +2.7.
    // The favourite flips.
    //
    // A team's real homes are recoverable: EVERY venue at which it hosted a
    // game that was not flagged neutral, in the baseline season below. A set rather than the modal one, because a team can have
    // more than one genuine home — Boise St. and Alabama St. each hosted
    // non-neutral games at two venues in 2025-26, and taking only the modal
    // one would promote the other to neutral.
    //
    // The related case resolves itself: St. John's at Madison Square Garden
    // and Connecticut likewise are the "semi-home" games KenPom models
    // separately, and NatStat already flags every one of them neutral (3 of
    // 3 and 4 of 4 in 2026). They are therefore absent from the baseline by
    // construction, so this promotes a 2027 game there — agreeing with the
    // source's own convention rather than inventing a third category.
    //
    // Baselining on the target season instead would invert the rule: with a
    // third of 2026-27 published, Duke's modal venue is Capital One Arena,
    // which would mark Cameron as the neutral one.
    //
    // **PROMOTE ONLY.** Measured across 2022-2026, games flagged home but
    // played elsewhere number 2-10 a season out of ~6,200 — which is why the
    // historical labelling can be trusted and the game models' venue feature
    // is unaffected. The reverse, flagged neutral while at the nominal host's
    // arena, runs to 188 in a bad season and is mostly CORRECT: a conference
    // tournament or an early-season event hosted on a campus site is
    // designated neutral while being in some participant's building. Demoting
    // those would overwrite ~190 right answers to fix 10 wrong ones.
    //
    // Self-retiring: once NatStat flags the season itself, the rows it flags
    // are already neutral and this promotes nothing.
    // Curated overrides: venues the feed calls neutral that are a team's real
    // home. They cannot come from the baseline, because the baseline is built
    // from games the feed did NOT flag neutral — a venue it is wrong about is
    // absent by construction, which is exactly when this rule would otherwise
    // promote games there with confidence. See `data/home_venues.json`.
    let home_venue_values = crate::home_venues::pairs()
        .iter()
        .map(|(team, code)| format!("('{}','{}')", sql_lit(team), sql_lit(code)))
        .collect::<Vec<_>>()
        .join(",");
    let curated_cte = if home_venue_values.is_empty() {
        // An empty VALUES list is a syntax error; a never-matching row keeps
        // the statement one shape whether or not the capture has entries.
        "SELECT NULL::text AS short_name, NULL::text AS venue_code WHERE false".to_string()
    } else {
        format!("SELECT * FROM (VALUES {home_venue_values}) AS v(short_name, venue_code)")
    };

    let r_neutral = sqlx::query(&format!(
        "WITH curated AS ({curated_cte}),
              baseline AS (
             -- The season whose venues define \"home\": THIS one once at
             -- least half its games are final, otherwise the most recent
             -- season that has been played.
             --
             -- Half, not \"any\": the threshold used to be a single final
             -- score, so the 2026 opener (one game, in Rome) switched the
             -- baseline to a season in which no other team had hosted yet,
             -- and from that night on nothing could be promoted. Half a
             -- season in, every team has hosted repeatedly.
             --
             -- Self-baselining a played season is not a degenerate case, it
             -- is the point. Every venue where a non-neutral home game was
             -- played is then in the set by construction, so the promotion
             -- can match nothing and the statement is a guaranteed no-op —
             -- which is what we want, because for a season that has happened
             -- the source's own flags are authoritative and measurably sound
             -- (2-10 disagreements a season out of ~6,200).
             --
             -- Without it, re-running `compute --year 2019` would compare
             -- 2019 against 2026's venues and promote 373 real home games,
             -- because arenas get renamed, replaced and renumbered across
             -- seven years. That is a documented operation, and it would
             -- have silently corrupted the historical venue labelling the
             -- game models train on.
             SELECT CASE
                        WHEN (SELECT count(*) FILTER (
                                        WHERE home_score IS NOT NULL
                                          AND away_score IS NOT NULL) * 2
                                       >= count(*)
                                FROM games WHERE season = $1)
                        THEN $1
                        ELSE (SELECT max(season) FROM games
                               WHERE season < $1
                                 AND home_score IS NOT NULL AND away_score IS NOT NULL)
                    END AS season
         ),
              homes AS (
             SELECT DISTINCT t.natstat_id, g.venue_code
               FROM games g
               JOIN teams t ON t.id = g.home_team_id
              WHERE g.season = (SELECT season FROM baseline)
                AND NOT g.is_neutral_site
                AND g.venue_code IS NOT NULL
         )
         UPDATE games g
            SET is_neutral_site = true
           FROM teams h
          WHERE h.id = g.home_team_id
            AND g.season = $1
            AND NOT g.is_neutral_site
            AND g.venue_code IS NOT NULL
            -- Only for a host we have a baseline for: a team with no prior
            -- season (a new Division I program) has no known home, and an
            -- unknown home must not be read as \"every venue is neutral\".
            AND EXISTS (SELECT 1 FROM homes hb WHERE hb.natstat_id = h.natstat_id)
            AND NOT EXISTS (
                    SELECT 1 FROM homes hb
                     WHERE hb.natstat_id = h.natstat_id
                       AND hb.venue_code = g.venue_code)
            -- ...and not a curated home. Postseason is excluded so the Big
            -- East tournament at MSG stays neutral for St. John's like it is
            -- for everyone else. `IS NOT TRUE` rather than `= false` because
            -- the column is only partly populated (2025 has none at all), and
            -- an unknown postseason flag should not suppress the override --
            -- the cost of that is one tournament game a season read as home.
            AND NOT EXISTS (
                    SELECT 1 FROM curated c
                     WHERE c.short_name = h.short_name
                       AND c.venue_code = g.venue_code
                       AND g.is_postseason IS NOT TRUE)"
    ))
    .bind(season)
    .execute(pool)
    .await?;
    if r_neutral.rows_affected() > 0 {
        tracing::info!(
            season,
            promoted = r_neutral.rows_affected(),
            "promoted games at a venue that is not the host's own to neutral-site"
        );
    }

    // point_diff: fill from team_game_stats averages
    let r2 = sqlx::query(
        "UPDATE team_season_stats tss SET
            point_diff = sub.avg_diff
        FROM (
            SELECT tgs.team_id,
                ROUND(AVG(tgs.points - opp.points)::numeric, 1) as avg_diff
            FROM team_game_stats tgs
            JOIN team_game_stats opp ON opp.game_id = tgs.game_id AND opp.team_id = tgs.opponent_id
            WHERE tgs.season = $1 AND tgs.points IS NOT NULL AND opp.points IS NOT NULL
            GROUP BY tgs.team_id
        ) sub
        WHERE tss.team_id = sub.team_id
          AND tss.season = $1
          AND tss.point_diff IS NULL",
    )
    .bind(season)
    .execute(pool)
    .await?;

    // wins/losses: derive from team_game_stats.win, which is authoritative for
    // the season (we already trust it for AdjEM, four factors, point_diff).
    // Unconditional overwrite — the team-detail ingest (NatStat /teams) also
    // writes these, but that path lags behind game ingest, so compute should
    // always have the last word. Without this, a season ingested before the
    // /teams call lands shows 0-0 records everywhere.
    let r3 = sqlx::query(
        "UPDATE team_season_stats tss SET
            wins = sub.wins,
            losses = sub.losses,
            updated_at = now()
        FROM (
            SELECT team_id,
                COUNT(*) FILTER (WHERE win IS TRUE)::int AS wins,
                COUNT(*) FILTER (WHERE win IS FALSE)::int AS losses
            FROM team_game_stats
            WHERE season = $1
            GROUP BY team_id
        ) sub
        WHERE tss.team_id = sub.team_id
          AND tss.season = $1",
    )
    .bind(season)
    .execute(pool)
    .await?;

    let total = r1.rows_affected() + r2.rows_affected() + r3.rows_affected();
    info!(
        is_conference = r1.rows_affected(),
        point_diff = r2.rows_affected(),
        wins_losses = r3.rows_affected(),
        season,
        "computed derived game fields"
    );
    Ok(total)
}

/// Run all compute steps in order.
/// P2a: derive per-`(player, game)` play-by-play aggregates onto
/// `player_game_stats` from the local-only `play_by_play` table. Shot-location
/// split from the `paint` tag, context points from `brk` / `2ch` / `offto`, and
/// fouls drawn from `FOULED` (which marks who DREW the foul, not who shot the
/// FTs). These columns ship to prod; raw `play_by_play` does not.
///
/// Source-duplicate plays — NatStat occasionally emits one play twice (distinct
/// ids, identical content; see `docs/pbp_methodology.md`) — are collapsed by
/// `(game_id, sort_order, description, player_id)` before counting, so the
/// counts aren't inflated.
///
/// Idempotent and season-scoped: recomputes/overwrites every player-game that
/// has PBP. A player-game with no `play_by_play` rows keeps NULL columns
/// (NULL = no PBP data; 0 = had PBP but none of this event), so seasons without
/// PBP loaded are simply untouched.
/// Minimum share of box-score field-goal attempts that the PBP tag stream must
/// account for before we trust (and serve) a season's PBP-derived surfaces. A
/// clean season's `FGA`/`3FA`-tagged plays map ~1:1 to box FGA (every observed
/// season 2015-2026 except 2019 is >0.93); a corrupt source falls far below.
/// 2019's NatStat PBP export mis-tags made field goals as free throws, landing
/// at ~0.55 — caught here. See ROADMAP "2019 PBP tag corruption".
const PBP_MIN_FGA_COVERAGE: f64 = 0.80;

/// Fraction of box-score FGA that the season's PBP `FGA`+`3FA` tags account for.
/// `None` when there's no box FGA to compare against (can't evaluate — don't
/// gate). The signal is a cheap, source-agnostic corruption detector: it keys
/// on tag *coverage*, so it fires for a corrupt export, a partial in-season
/// load, or any future feed regression — not a hardcoded season list.
async fn pbp_fga_coverage(pool: &PgPool, season: i32) -> Result<Option<f64>, sqlx::Error> {
    let row: (Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT \
            (SELECT count(*) FROM play_by_play \
             WHERE season = $1 AND ('FGA' = ANY(tags) OR '3FA' = ANY(tags))), \
            (SELECT sum(fga)::bigint FROM team_game_stats WHERE season = $1)",
    )
    .bind(season)
    .fetch_one(pool)
    .await?;
    let pbp_fga = row.0.unwrap_or(0);
    match row.1 {
        Some(box_fga) if box_fga > 0 => Ok(Some(pbp_fga as f64 / box_fga as f64)),
        _ => Ok(None),
    }
}

/// True (with a warning) when the season's PBP tag stream is too sparse to trust
/// — the caller should clear and skip that season's derived surfaces.
async fn pbp_source_is_corrupt(pool: &PgPool, season: i32) -> Result<bool, sqlx::Error> {
    match pbp_fga_coverage(pool, season).await? {
        Some(cov) if cov < PBP_MIN_FGA_COVERAGE => {
            warn!(
                season,
                coverage = format!("{cov:.2}"),
                threshold = PBP_MIN_FGA_COVERAGE,
                "PBP tag stream covers too few box FGA — treating source as corrupt, \
                 clearing and skipping this season's PBP-derived surfaces"
            );
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// Minimum share of FGA-tagged plays that must also carry the `paint` location
/// tag before we trust a season's CONTEXTUAL tags (paint/brk/2ch/offto/FOULED).
/// The 2015-2018 NatStat feeds carry only box-event tags (FGA/FGM/REB/TOV/…) —
/// zero contextual tags — so deriving from them yields misleading zeros
/// (paint_fga=0 on every shot, perimeter_fga=all FGA, 0 transition points, 0
/// fouls drawn). Observed paint share of tagged FGA: 2015-2018 ≈ 0.000, every
/// contextual-era season (2020-2026) ≥ 0.41. The signal is effectively binary;
/// 0.05 separates "vocabulary absent" from "present but season-sparse".
const PBP_MIN_PAINT_TAG_COVERAGE: f64 = 0.05;

/// True (with a warning) when the season's PBP feed predates the contextual tag
/// vocabulary — the caller should clear and skip the tag-derived aggregates
/// (the lineup/possession path is unaffected: it reads box-event tags + SUBs,
/// which every vintage carries).
async fn pbp_lacks_context_tags(pool: &PgPool, season: i32) -> Result<bool, sqlx::Error> {
    // Single pass with FILTER — play_by_play has no season index, so two
    // subselects would each full-scan the (32.8M-row local) table.
    let row: (Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT \
            count(*) FILTER (WHERE 'paint' = ANY(tags)), \
            count(*) FILTER (WHERE 'FGA' = ANY(tags) OR '3FA' = ANY(tags)) \
         FROM play_by_play WHERE season = $1",
    )
    .bind(season)
    .fetch_one(pool)
    .await?;
    let (paint, fga) = (row.0.unwrap_or(0), row.1.unwrap_or(0));
    if fga == 0 {
        // No tagged FGA at all — nothing to derive from; the per-game UPDATE
        // below would match zero rows anyway, so don't gate (and don't clear:
        // a not-yet-loaded season should keep its NULLs untouched).
        return Ok(false);
    }
    let cov = paint as f64 / fga as f64;
    if cov < PBP_MIN_PAINT_TAG_COVERAGE {
        warn!(
            season,
            coverage = format!("{cov:.3}"),
            threshold = PBP_MIN_PAINT_TAG_COVERAGE,
            "PBP feed lacks contextual tags (pre-2020 vocabulary) — clearing and \
             skipping this season's tag-derived aggregates"
        );
        return Ok(true);
    }
    Ok(false)
}

pub async fn compute_pbp_aggregates(pool: &PgPool, season: i32) -> Result<u64, sqlx::Error> {
    // Corruption gate: a season whose PBP tags don't cover the box-score FGA
    // (e.g. 2019's mis-tagged export) yields garbage aggregates, so clear any
    // stale values and skip rather than serve them. The contextual-tag gate
    // catches the orthogonal failure: pre-2020 feeds whose box-event tags are
    // fine (so the corrupt gate passes) but which carry no paint/brk/2ch/offto/
    // FOULED vocabulary at all — deriving from those yields zeros, not data.
    if pbp_source_is_corrupt(pool, season).await? || pbp_lacks_context_tags(pool, season).await? {
        sqlx::query(
            "UPDATE player_game_stats \
             SET paint_fga = NULL, paint_fgm = NULL, perimeter_fga = NULL, \
                 perimeter_fgm = NULL, transition_pts = NULL, second_chance_pts = NULL, \
                 points_off_turnovers = NULL, fouls_drawn = NULL \
             WHERE season = $1",
        )
        .bind(season)
        .execute(pool)
        .await?;
        // Clear the season rate rollup too — its source columns above are now
        // NULL, so a stale rollup would be inconsistent.
        sqlx::query(
            "UPDATE player_season_stats \
             SET paint_rate = NULL, paint_fg_pct = NULL, perimeter_fg_pct = NULL, \
                 transition_pts_per40 = NULL, second_chance_pts_per40 = NULL, \
                 points_off_turnovers_per40 = NULL, fouls_drawn_per40 = NULL \
             WHERE season = $1",
        )
        .bind(season)
        .execute(pool)
        .await?;
        return Ok(0);
    }

    let res = sqlx::query(
        "UPDATE player_game_stats pgs
         SET paint_fga            = d.paint_fga,
             paint_fgm            = d.paint_fgm,
             perimeter_fga        = d.tot_fga - d.paint_fga,
             perimeter_fgm        = d.tot_fgm - d.paint_fgm,
             transition_pts       = d.transition_pts,
             second_chance_pts    = d.second_chance_pts,
             points_off_turnovers = d.points_off_turnovers,
             fouls_drawn          = d.fouls_drawn
         FROM (
             WITH dedup AS (
                 SELECT DISTINCT ON (game_id, sort_order, description, player_id)
                        game_id, player_id, tags, points
                 FROM play_by_play
                 WHERE season = $1 AND player_id IS NOT NULL
                 ORDER BY game_id, sort_order, description, player_id, seq
             )
             SELECT
                 player_id,
                 game_id,
                 count(*) FILTER (WHERE 'paint' = ANY(tags) AND ('FGA' = ANY(tags) OR '3FA' = ANY(tags)))::int AS paint_fga,
                 count(*) FILTER (WHERE 'paint' = ANY(tags) AND ('FGM' = ANY(tags) OR '3FM' = ANY(tags)))::int AS paint_fgm,
                 count(*) FILTER (WHERE 'FGA' = ANY(tags) OR '3FA' = ANY(tags))::int AS tot_fga,
                 count(*) FILTER (WHERE 'FGM' = ANY(tags) OR '3FM' = ANY(tags))::int AS tot_fgm,
                 COALESCE(sum(points) FILTER (WHERE 'brk' = ANY(tags)), 0)::int   AS transition_pts,
                 COALESCE(sum(points) FILTER (WHERE '2ch' = ANY(tags)), 0)::int   AS second_chance_pts,
                 COALESCE(sum(points) FILTER (WHERE 'offto' = ANY(tags)), 0)::int AS points_off_turnovers,
                 count(*) FILTER (WHERE 'FOULED' = ANY(tags))::int AS fouls_drawn
             FROM dedup
             GROUP BY player_id, game_id
         ) d
         WHERE pgs.player_id = d.player_id
           AND pgs.game_id = d.game_id
           AND pgs.season = $1",
    )
    .bind(season)
    .execute(pool)
    .await?;
    let n = res.rows_affected();

    // Clean-recompute the season rates: clear the season first, then repopulate
    // covered players below. Without this, a player who lost ALL PBP coverage
    // since the last run (rare — coverage normally only grows) would keep a stale
    // rate, since the rollup UPDATE only touches (player_id, team_id) pairs still
    // present in PBP-covered games. Symmetric with the corrupt-gate clear above.
    sqlx::query(
        "UPDATE player_season_stats \
         SET paint_rate = NULL, paint_fg_pct = NULL, perimeter_fg_pct = NULL, \
             transition_pts_per40 = NULL, second_chance_pts_per40 = NULL, \
             points_off_turnovers_per40 = NULL, fouls_drawn_per40 = NULL \
         WHERE season = $1",
    )
    .bind(season)
    .execute(pool)
    .await?;

    // Season rate rollup: fold the per-game tag columns just written into the
    // comparable RATE forms on player_season_stats (Tier-1 feature substrate —
    // see migration 036 / docs/pbp_utilization_scope.md). Rates, not counts, so
    // they're robust to NatStat's season-varying tag density; aggregated only
    // over PBP-covered games (`paint_fga IS NOT NULL`) so each rate's numerator
    // and denominator share the same game set. Grouped by (player_id, team_id)
    // to match player_season_stats' grain (a mid-season transfer has one row per
    // team). NULL when a player logged no PBP-covered games.
    sqlx::query(
        "UPDATE player_season_stats pss
         SET paint_rate                 = r.paint_rate,
             paint_fg_pct               = r.paint_fg_pct,
             perimeter_fg_pct           = r.perimeter_fg_pct,
             transition_pts_per40       = r.transition_pts_per40,
             second_chance_pts_per40    = r.second_chance_pts_per40,
             points_off_turnovers_per40 = r.points_off_turnovers_per40,
             fouls_drawn_per40          = r.fouls_drawn_per40
         FROM (
             SELECT
                 player_id, team_id,
                 -- Share of TRACKED shots in the paint. Denominator is the PBP
                 -- total (paint + perimeter), NOT box `fga` — the tag stream and
                 -- the box FGA disagree per game (a low-box-FGA player can carry
                 -- more PBP paint tags than box attempts), and dividing across the
                 -- two sources let paint_rate run past 1. paint_fga is a subset of
                 -- the PBP total by construction, so this is bounded to [0,1].
                 CASE WHEN sum(paint_fga + perimeter_fga) > 0
                      THEN sum(paint_fga)::double precision / sum(paint_fga + perimeter_fga)
                 END AS paint_rate,
                 -- FG% clamped to 1.0: makes/attempts are separate tags, so a rare
                 -- play tags a make without its attempt and fgm can edge past fga.
                 CASE WHEN sum(paint_fga) > 0
                      THEN LEAST(1.0, sum(paint_fgm)::double precision / sum(paint_fga))
                 END AS paint_fg_pct,
                 CASE WHEN sum(perimeter_fga) > 0
                      THEN LEAST(1.0, sum(perimeter_fgm)::double precision / sum(perimeter_fga))
                 END AS perimeter_fg_pct,
                 sum(transition_pts)       * 40.0 / nullif(sum(minutes), 0) AS transition_pts_per40,
                 sum(second_chance_pts)    * 40.0 / nullif(sum(minutes), 0) AS second_chance_pts_per40,
                 sum(points_off_turnovers) * 40.0 / nullif(sum(minutes), 0) AS points_off_turnovers_per40,
                 sum(fouls_drawn)          * 40.0 / nullif(sum(minutes), 0) AS fouls_drawn_per40
             FROM player_game_stats
             WHERE season = $1 AND paint_fga IS NOT NULL
             GROUP BY player_id, team_id
         ) r
         WHERE pss.player_id = r.player_id
           AND pss.team_id = r.team_id
           AND pss.season = $1",
    )
    .bind(season)
    .execute(pool)
    .await?;

    info!(season, updated = n, "computed PBP per-player aggregates");
    Ok(n)
}

/// Coherence gate for adopting a team-game's NatStat `lineups`-object units
/// (the `natstat_lineups` capture) as that side's lineup source. The feed's
/// completeness varies wildly by era (measured 2026-06-10 on the backfill):
/// 2020-era games are near-complete (unit points sum to ~91% of the box score;
/// 78% of sampled team-games pass ±5%), 2015 OVER-counts (~109% — overlapping
/// unit windows), and 2025/2026 are sparse (~38% — NatStat appears to compute
/// modern units from its incomplete onfloor stream). Points are exact on good
/// games, so "unit points sum ≈ box score" is a complete-coverage oracle: a
/// team-game passes only when |Σ unit pts − box score| ≤ TOL × box score.
const NATSTAT_LINEUP_PTS_TOL: f64 = 0.05;

/// Second gate axis: the share of unit player slots resolved to our player
/// UUIDs (two-tier code/name resolution at capture time, see
/// `cstat-ingest::ingest::lineups`). A poorly-resolved team-game (cross-era
/// code mismatch + ambiguous abbreviated names) would emit lineups missing
/// members — SUB-replay covers it better. Measured ≥0.97 on ~98% of captured
/// games, so 0.90 only drops genuine resolution failures.
const NATSTAT_LINEUP_MIN_RESOLVED_SHARE: f64 = 0.90;

/// Team-games whose captured NatStat lineup units pass the coherence gate —
/// these sides source their SERVED stints from `natstat_lineups` (exact
/// membership, server-computed); their replay/onfloor reconstruction still
/// runs but lands under the rollup-excluded `replay_shadow` label (the
/// opponent-paired RAPM corpus, see `compute_pbp_lineups`).
async fn natstat_covered_team_games(
    pool: &PgPool,
    season: i32,
) -> Result<Vec<(Uuid, Uuid)>, sqlx::Error> {
    sqlx::query_as(
        "WITH per AS (
             SELECT nl.game_id, nl.team_id,
                    sum(COALESCE(nl.points, 0))::float8       AS unit_pts,
                    sum(COALESCE(nl.possessions, 0))::float8  AS unit_poss,
                    sum((SELECT count(*) FROM unnest(nl.player_ids) p WHERE p IS NOT NULL))::float8
                      / nullif(sum(COALESCE(array_length(nl.player_ids, 1), 0)), 0)::float8
                                                              AS resolved_share
             FROM natstat_lineups nl
             WHERE nl.season = $1 AND nl.team_id IS NOT NULL
             GROUP BY nl.game_id, nl.team_id
         )
         SELECT per.game_id, per.team_id
         FROM per
         JOIN games g ON g.id = per.game_id
         CROSS JOIN LATERAL (
             SELECT CASE WHEN per.team_id = g.home_team_id THEN g.home_score
                         WHEN per.team_id = g.away_team_id THEN g.away_score END AS box
         ) b
         WHERE per.unit_poss > 0
           AND per.resolved_share >= $3
           AND b.box IS NOT NULL AND b.box > 0
           AND abs(per.unit_pts - b.box) <= $2 * b.box",
    )
    .bind(season)
    .bind(NATSTAT_LINEUP_PTS_TOL)
    .bind(NATSTAT_LINEUP_MIN_RESOLVED_SHARE)
    .fetch_all(pool)
    .await
}

/// Emit the gated team-games' NatStat units as `lineup_stints` rows
/// (`source = 'natstat_lineups'`), inside the caller's atomic-swap transaction.
///
/// Mapping notes (the feed's numbers are not all on our scale):
/// * `points`/`points-d` are exact (they reconcile with the box score on gated
///   games — that's what the gate checks).
/// * NatStat's `possessions` is NOT our possession unit — even on coherent
///   games it sums to only ~55-66% of the box-score estimate
///   (FGA − ORB + TOV + 0.44·FTA), so raw it would inflate every ortg/drtg.
///   We keep each unit's *share* and rescale the team-game total to the box
///   estimate, putting natstat-sourced rates on the same scale as
///   replay/onfloor and team AdjO/AdjD. Defensive possessions are derived per
///   unit as `points-d / dppp` where defined (~60% of units; the rest fall
///   back to the unit's offensive count) and rescaled to the OPPONENT's box
///   estimate.
/// * The object is per-game aggregated — no clock. `seconds` is estimated as
///   the unit's possession share of the team's box minutes (Σ box minutes / 5),
///   so displayed lineup minutes stay meaningful; the box-minute validity
///   clamps don't apply to this source (membership is exact, see the rollup).
/// * Units with zero resolved players are kept with an empty lineup: they
///   carry real team possessions/points that belong in the on/off team totals,
///   while contributing to no player's ON sample and no 5-man aggregate.
async fn insert_natstat_lineup_stints(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    season: i32,
    covered: &[(Uuid, Uuid)],
) -> Result<u64, sqlx::Error> {
    if covered.is_empty() {
        return Ok(0);
    }
    let (cov_games, cov_teams): (Vec<Uuid>, Vec<Uuid>) = covered.iter().copied().unzip();
    let res = sqlx::query(
        "WITH cov AS (
             SELECT g AS game_id, t AS team_id
             FROM unnest($2::uuid[], $3::uuid[]) AS c(g, t)
         ),
         units AS (
             SELECT nl.game_id, nl.team_id, nl.natstat_lineup_id,
                    COALESCE(nl.points, 0)   AS points,
                    COALESCE(nl.points_d, 0) AS points_d,
                    COALESCE(nl.possessions, 0)::float8 AS uposs,
                    CASE WHEN (nl.raw->>'dppp')::float8 > 0 AND nl.points_d > 0
                         THEN nl.points_d::float8 / (nl.raw->>'dppp')::float8
                         ELSE COALESCE(nl.possessions, 0)::float8 END AS udposs,
                    COALESCE((SELECT array_agg(DISTINCT p ORDER BY p)
                              FROM unnest(nl.player_ids) AS p
                              WHERE p IS NOT NULL), '{}'::uuid[]) AS lineup
             FROM natstat_lineups nl
             JOIN cov USING (game_id, team_id)
             WHERE nl.season = $1
         ),
         tg AS (   -- per team-game unit totals (the rescale denominators)
             SELECT game_id, team_id, sum(uposs) AS tposs, sum(udposs) AS tdposs
             FROM units GROUP BY game_id, team_id
         ),
         box AS (   -- box-score possession estimate + team wall-clock seconds
             SELECT pgs.game_id, pgs.team_id,
                    sum(COALESCE(pgs.fga, 0)) - sum(COALESCE(pgs.off_rebounds, 0))
                      + sum(COALESCE(pgs.turnovers, 0))
                      + 0.44 * sum(COALESCE(pgs.fta, 0))     AS est_poss,
                    sum(COALESCE(pgs.minutes, 0)) * 60.0 / 5.0 AS team_secs
             FROM player_game_stats pgs
             WHERE pgs.season = $1
             GROUP BY pgs.game_id, pgs.team_id
         )
         INSERT INTO lineup_stints
             (game_id, season, period, start_seq, end_seq, team_id, lineup,
              opp_lineup, points_for, points_against, source,
              possessions_for, possessions_against, seconds)
         SELECT u.game_id, $1, 0, u.rn, u.rn, u.team_id, u.lineup, '{}'::uuid[],
                u.points, u.points_d, 'natstat_lineups',
                u.uposs  * COALESCE(bf.est_poss / nullif(t.tposs, 0), 1.0),
                -- defensive rescale target is the OPPONENT's box estimate;
                -- if that side has no box rows, the team's own offensive
                -- scale is a far better proxy than the raw feed unit (which
                -- runs ~55-66% of real)
                u.udposs * COALESCE(ba.est_poss / nullif(t.tdposs, 0),
                                    bf.est_poss / nullif(t.tposs, 0), 1.0),
                COALESCE(round(COALESCE(nullif(bf.team_secs, 0.0), 2400.0)
                               * u.uposs / nullif(t.tposs, 0)), 0)::int
         FROM (SELECT units.*,
                      row_number() OVER (PARTITION BY game_id, team_id
                                         ORDER BY natstat_lineup_id)::int AS rn
               FROM units) u
         JOIN tg t USING (game_id, team_id)
         JOIN games g ON g.id = u.game_id
         LEFT JOIN box bf ON bf.game_id = u.game_id AND bf.team_id = u.team_id
         LEFT JOIN box ba ON ba.game_id = u.game_id
              AND ba.team_id = CASE WHEN u.team_id = g.home_team_id
                                    THEN g.away_team_id ELSE g.home_team_id END",
    )
    .bind(season)
    .bind(&cov_games)
    .bind(&cov_teams)
    .execute(&mut **tx)
    .await?;
    Ok(res.rows_affected())
}

/// One per-team stint row staged for bulk insert into `lineup_stints`.
struct StintRow {
    game_id: Uuid,
    period: i32,
    start_seq: i32,
    end_seq: i32,
    team_id: Uuid,
    lineup: Vec<Uuid>,
    opp_lineup: Vec<Uuid>,
    points_for: i32,
    points_against: i32,
    possessions_for: f64,
    possessions_against: f64,
    seconds: i32,
}

/// P2b: derive lineup stints, season lineup aggregates, and per-player PBP
/// plus/minus. Hybrid sourcing per team-game, by descending fidelity:
/// CollegeBasketballData's exact per-play on-floor lists (2027 on, migration
/// 078; `pbp_replay::stints_from_exact_onfloor`), then
/// captured NatStat `lineups`-object units when they pass the coherence gate
/// (`natstat_covered_team_games` — exact membership, points reconcile with the
/// box score), else exact API on-floor lineups when stored, else SUB-replay
/// (~86%) off the CSV (see `pbp_replay` and `docs/pbp_methodology.md`).
///
/// Covered team-games ALSO keep their replay/onfloor rows under the
/// `replay_shadow` source label: excluded from every served rollup here
/// (aggregates, plus/minus, on/off — no double-count), read only by the
/// offline RAPM fit (`training/rapm.py`), which needs the opponent-paired
/// stints the per-game natstat units don't carry.
///
/// `lineup_stints` is local-only (per-stint detail); `lineup_aggregates` and the
/// `plus_minus_pbp` column ship to prod. Season-scoped clean recompute.
///
/// R4 INVARIANT (see `docs/intraseason_data_safety_plan.md` §R4): on prod this
/// function early-returns at the `games.is_empty() && covered_pairs.is_empty()`
/// check below, because `play_by_play` / `natstat_lineups` /
/// `natstat_lineup_games` / `lineup_stints` are EXCLUDED from `sync_to_prod.sh`,
/// so prod holds zero PBP/lineup source rows. That no-op is the ONLY reason the
/// targeted `--tables lineup_aggregates,player_on_off` sync can safely own those
/// two rollups on prod. Ship any of those four source tables to prod and this
/// function would DELETE+rebuild the rollups every nightly run, colliding with
/// the operator's push. Guarded by
/// `tests/sync_prod_r4_invariant.rs` — don't break the coupling silently.
pub async fn compute_pbp_lineups(pool: &PgPool, season: i32) -> Result<u64, sqlx::Error> {
    // Build everything in memory first (read-only), then swap it in atomically
    // at the end — see the transaction below. Lets a mid-run failure leave the
    // prior season intact rather than a half-rebuilt, prod-shipped table.

    // Games in this season that have play-by-play (the replay/onfloor input).
    let games: Vec<(Uuid, Option<Uuid>, Option<Uuid>)> = sqlx::query_as(
        "SELECT g.id, g.home_team_id, g.away_team_id
         FROM games g
         WHERE g.season = $1 AND EXISTS (SELECT 1 FROM play_by_play p WHERE p.game_id = g.id)",
    )
    .bind(season)
    .fetch_all(pool)
    .await?;

    // Team-games sourced from the captured NatStat lineups object. Snapshot the
    // set ONCE, before the replay loop — the lineups backfill may be writing
    // `natstat_lineups` concurrently, and the same set must drive both the
    // replay-side skip and the natstat insert or a game could be double-counted.
    let covered_pairs = natstat_covered_team_games(pool, season).await?;
    let covered: HashSet<(Uuid, Uuid)> = covered_pairs.iter().copied().collect();

    if games.is_empty() && covered_pairs.is_empty() {
        return Ok(0); // no PBP and no captured lineups — nothing to do
    }

    // Corruption gate, made surgical (issue #119 dig, 2026-06-14). 2019's
    // mis-tagged PBP export undercounts tagged FGA to ~56% of the box, so the
    // tag-derived POSSESSIONS — and the per-100 ratings built on them — are wrong.
    // But the three inputs the lineup reconstruction actually needs are immune:
    // MEMBERSHIP (SUB events), MINUTES (the clock), and POINTS/plus-minus (the
    // running `score_home`/`score_vis` field carried by `pbp_replay`, NOT
    // tag-summed). So a corrupt season still replays valid lineups / minutes /
    // plus-minus; the one bad dimension (possessions) is repaired below by
    // rescaling each stint to the clean box-possession total per (game, team).
    // Previously the whole replay was discarded, which — with 2019's replay-only
    // fallback also blocked — collapsed every non-natstat-covered team-game to
    // nothing (Duke 2019's waffle was a single coherent game: 9-min top lineup, no
    // Zion). See ROADMAP "2019 PBP tag corruption".
    let rescale_possessions_to_box = if games.is_empty() {
        false
    } else {
        pbp_source_is_corrupt(pool, season).await?
    };

    // Bulk-load all per-game metadata once, rather than ~4 queries per game. The
    // only per-game query left is the plays themselves (PK-indexed by game_id).
    let starter_rows: Vec<(Uuid, Uuid, Uuid)> = sqlx::query_as(
        "SELECT game_id, team_id, player_id FROM player_game_stats \
         WHERE season = $1 AND starter IS TRUE",
    )
    .bind(season)
    .fetch_all(pool)
    .await?;
    let mut starters: HashMap<Uuid, Vec<(Uuid, Uuid)>> = HashMap::new();
    for (g, t, p) in starter_rows {
        starters.entry(g).or_default().push((t, p));
    }

    // game_id -> ((team_id, lowercased name) -> player_id) for the null-player
    // sub name fallback.
    let roster_rows: Vec<(Uuid, Uuid, String, Uuid)> = sqlx::query_as(
        "SELECT pgs.game_id, pgs.team_id, lower(pl.name), pgs.player_id \
         FROM player_game_stats pgs JOIN players pl ON pl.id = pgs.player_id \
         WHERE pgs.season = $1",
    )
    .bind(season)
    .fetch_all(pool)
    .await?;
    let mut name_maps: HashMap<Uuid, HashMap<(Uuid, String), Uuid>> = HashMap::new();
    for (g, t, n, p) in roster_rows {
        name_maps.entry(g).or_default().entry((t, n)).or_insert(p);
    }

    // natstat player code -> our UUID for the season (on-floor resolution).
    let code_to_uuid: HashMap<String, Uuid> =
        sqlx::query_as("SELECT natstat_id, id FROM players WHERE season = $1")
            .bind(season)
            .fetch_all(pool)
            .await?
            .into_iter()
            .collect();

    let empty_names: HashMap<(Uuid, String), Uuid> = HashMap::new();
    let mut rows: Vec<(StintRow, &'static str)> = Vec::new();
    let mut onfloor_games = 0u64;
    let mut replay_games = 0u64;
    let mut exact_games: HashSet<Uuid> = HashSet::new();

    for (game_id, home_team, away_team) in &games {
        // nil for an unresolved (NULL) team — it never matches a sub's team and
        // emits no stint rows (guarded by the Option below).
        let ht = home_team.unwrap_or_else(Uuid::nil);
        let vt = away_team.unwrap_or_else(Uuid::nil);
        // A side covered by gated NatStat units sources its SERVED stints from
        // those instead — but its replay rows are still emitted under the
        // `replay_shadow` label, which every served rollup below excludes (no
        // double-count). Shadow rows exist for the paired-stint RAPM corpus:
        // the natstat units carry no opponent lineup, so a blanket skip would
        // evaporate the covered era's only opponent-paired stints as the
        // lineups backfill lands (docs/rapm_methodology.md section 3.2).
        let gs = starters.get(game_id);
        let pick = |team: Uuid| -> Vec<Uuid> {
            gs.map(|v| {
                v.iter()
                    .filter(|(t, _)| *t == team)
                    .map(|(_, p)| *p)
                    .collect()
            })
            .unwrap_or_default()
        };
        let home_starters = pick(ht);
        let vis_starters = pick(vt);
        let name_map = name_maps.get(game_id).unwrap_or(&empty_names);

        let raw = load_raw_plays(pool, *game_id).await?;
        let (stints, source) = crate::pbp_replay::game_stints(
            ht,
            vt,
            &home_starters,
            &vis_starters,
            name_map,
            &code_to_uuid,
            &raw,
        );
        match source {
            crate::pbp_replay::StintSource::OnFloor
            | crate::pbp_replay::StintSource::ExactOnFloor => onfloor_games += 1,
            crate::pbp_replay::StintSource::Replay => replay_games += 1,
        }
        // CollegeBasketballData's exact lists beat NatStat's units: the same
        // membership, plus the clock the units lack. Such a game serves its
        // own stints and its units are dropped below.
        let exact = source == crate::pbp_replay::StintSource::ExactOnFloor;
        if exact {
            exact_games.insert(*game_id);
        }
        let home_covered = !exact && covered.contains(&(*game_id, ht));
        let vis_covered = !exact && covered.contains(&(*game_id, vt));
        let src = source.as_str();
        // Possessions (each side) + on-floor seconds per stint, aligned 1:1.
        let metrics = crate::pbp_replay::stint_metrics_for(&raw, &stints, ht, vt, source);
        for (st, m) in stints.into_iter().zip(metrics) {
            // One row per team's perspective (skip a side with no resolved team
            // or an empty lineup — e.g. an unresolved non-D1 opponent).
            if home_team.is_some() && !st.home_lineup.is_empty() {
                rows.push((
                    StintRow {
                        game_id: *game_id,
                        period: st.period,
                        start_seq: st.start_seq,
                        end_seq: st.end_seq,
                        team_id: ht,
                        lineup: st.home_lineup.clone(),
                        opp_lineup: st.vis_lineup.clone(),
                        points_for: st.home_score_delta,
                        points_against: st.vis_score_delta,
                        possessions_for: m.home_possessions,
                        possessions_against: m.vis_possessions,
                        seconds: m.seconds,
                    },
                    if home_covered { "replay_shadow" } else { src },
                ));
            }
            if away_team.is_some() && !st.vis_lineup.is_empty() {
                rows.push((
                    StintRow {
                        game_id: *game_id,
                        period: st.period,
                        start_seq: st.start_seq,
                        end_seq: st.end_seq,
                        team_id: vt,
                        lineup: st.vis_lineup,
                        opp_lineup: st.home_lineup,
                        points_for: st.vis_score_delta,
                        points_against: st.home_score_delta,
                        possessions_for: m.vis_possessions,
                        possessions_against: m.home_possessions,
                        seconds: m.seconds,
                    },
                    if vis_covered { "replay_shadow" } else { src },
                ));
            }
        }
    }

    // Atomic swap: the delete + reinsert + rollup + plus/minus all commit
    // together, so the prod-shipped `lineup_aggregates` / `plus_minus_pbp` never
    // sit empty or half-rebuilt (and a concurrent sync can't catch a partial
    // season) if the run fails midway.
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM lineup_stints WHERE season = $1")
        .bind(season)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM lineup_aggregates WHERE season = $1")
        .bind(season)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE player_game_stats SET plus_minus_pbp = NULL WHERE season = $1")
        .bind(season)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM player_on_off WHERE season = $1")
        .bind(season)
        .execute(&mut *tx)
        .await?;

    insert_lineup_stints(&mut tx, season, &rows).await?;
    let natstat_pairs: Vec<(Uuid, Uuid)> = covered_pairs
        .iter()
        .copied()
        .filter(|(g, _)| !exact_games.contains(g))
        .collect();
    let natstat_rows = insert_natstat_lineup_stints(&mut tx, season, &natstat_pairs).await?;

    // Corrupt-source seasons (2019): the replay produced valid lineup membership,
    // minutes, and plus-minus (from clean subs/clock/score), but its POSSESSIONS
    // are tag-derived and unusable — 2019's mis-tag drops tagged FGA to ~56% of
    // box AND undercounts non-uniformly across stints, so even a per-team rescale
    // leaves a tail of low-possession lineups with inflated per-100 ratings.
    // Instead, REPLACE each served (non-shadow) stint's possessions with a clean,
    // clock-based estimate: its share of the team's on-floor SECONDS times the box
    // possession total per (game, team) — offense to the team's own box poss,
    // defense to the opponent's. Seconds (clock) and the box four-factors (a
    // different NatStat endpoint) are both immune to the PBP mis-tag, so this is a
    // pace-uniform estimate that sums exactly to box and carries no tag noise.
    // Non-corrupt seasons keep their raw possessions (FGA coverage ~0.98). Runs in
    // the same tx as the rollups so the served surfaces never read half-rescaled rows.
    if rescale_possessions_to_box {
        sqlx::query(
            "WITH gt AS (
                 SELECT game_id, team_id, sum(seconds)::float8 AS total_secs
                 FROM lineup_stints
                 WHERE season = $1 AND source <> 'replay_shadow'
                 GROUP BY game_id, team_id
             ),
             poss AS (
                 SELECT gt.game_id, gt.team_id, gt.total_secs,
                        (self.fga - COALESCE(self.off_rebounds, 0)
                         + COALESCE(self.turnovers, 0)
                         + 0.44 * COALESCE(self.fta, 0)) AS box_self,
                        (opp.fga - COALESCE(opp.off_rebounds, 0)
                         + COALESCE(opp.turnovers, 0)
                         + 0.44 * COALESCE(opp.fta, 0)) AS box_opp
                 FROM gt
                 JOIN team_game_stats self
                   ON self.game_id = gt.game_id AND self.team_id = gt.team_id
                 LEFT JOIN team_game_stats opp
                   ON opp.game_id = gt.game_id AND opp.team_id <> gt.team_id
             )
             UPDATE lineup_stints ls
             SET possessions_for = CASE
                     WHEN poss.total_secs > 0
                     THEN (ls.seconds::float8 / poss.total_secs) * poss.box_self
                     ELSE ls.possessions_for END,
                 possessions_against = CASE
                     WHEN poss.total_secs > 0 AND poss.box_opp IS NOT NULL
                     THEN (ls.seconds::float8 / poss.total_secs) * poss.box_opp
                     ELSE ls.possessions_against END
             FROM poss
             WHERE ls.season = $1 AND ls.source <> 'replay_shadow'
               AND poss.game_id = ls.game_id AND poss.team_id = ls.team_id",
        )
        .bind(season)
        .execute(&mut *tx)
        .await?;
    }

    // Per-(game, team, lineup) rollup of 5-man stints with a physical-validity
    // flag, materialized once so both served surfaces below read the same set.
    //
    // **Box-minute clamp**: SUB-replay drift (a missed sub-out stretches a stint)
    // can attribute more on-floor time to a 5-man unit than physically possible.
    // A lineup can't have been on the floor longer than its least-playing member
    // played all game, so any (game, lineup) whose summed minutes exceed
    // `min(box minutes of its five) + 1.0` (a tolerance for box-minute integer
    // rounding) is a replay artifact — flagged invalid and excluded from the
    // served aggregates and plus/minus, so a phantom lineup can't out-rank real
    // ones. The raw rows stay in `lineup_stints` (a serving filter, not a delete).
    // COALESCE to a huge ceiling when box minutes are unknown — keep a row we
    // can't prove impossible. See ROADMAP "SUB-replay lineup drift".
    //
    // **0-minute box rows are treated as UNKNOWN, not as a 0-minute ceiling**
    // (`pgs.minutes > 0`, 2026-06-08). NatStat occasionally records a player with
    // 0 box minutes who nonetheless appears in the on-floor lineup data (~1.1k
    // such player-games in 2026, sometimes even flagged `starter=t`) — a box-side
    // artifact, not a real 0-minute member. Without this guard, one such member
    // collapses `min(box) + 1.0` to 1.0 and nukes an otherwise-valid bench
    // lineup, which on `onfloor` data was the single biggest source of the
    // false-positive invalidations that gutted high-minute starters' OFF samples
    // (~20% of all clamp-killed minutes). Excluding the 0/NULL member from the
    // min still constrains the lineup by its *positive*-minute members, so a
    // genuine over-merge (the union reconstruction's known limit) is unaffected —
    // it over-runs those members too. If EVERY member is 0/unknown, the subquery
    // is empty and COALESCE keeps the row (can't prove it impossible).
    sqlx::query(
        "CREATE TEMPORARY TABLE _game_lineups ON COMMIT DROP AS
         SELECT ls.game_id, ls.team_id, ls.lineup,
                count(*)                       AS stints,
                sum(ls.points_for)             AS pf,
                sum(ls.points_against)         AS pa,
                sum(ls.possessions_for)        AS posf,
                sum(ls.possessions_against)    AS posa,
                sum(ls.seconds)                AS secs,
                bool_or(ls.source = 'onfloor')          AS has_onfloor,
                bool_or(ls.source = 'natstat_lineups')  AS has_natstat,
                -- natstat-sourced game-lineups are exempt from the box-minute
                -- clamp: membership is exact and their seconds are possession-
                -- share ESTIMATES (the object has no clock), so the clamp could
                -- only false-kill real units there.
                (bool_or(ls.source = 'natstat_lineups')
                 OR (sum(ls.seconds) / 60.0) <= COALESCE((
                    SELECT min(pgs.minutes) FROM player_game_stats pgs
                    WHERE pgs.game_id = ls.game_id AND pgs.player_id = ANY(ls.lineup)
                      AND pgs.minutes > 0
                 ), 1e9) + 1.0)                          AS valid
         FROM lineup_stints ls
         -- replay_shadow rows are RAPM-corpus-only (their team-games are
         -- served by natstat units) — including them would double-count.
         WHERE ls.season = $1 AND array_length(ls.lineup, 1) = 5
           AND ls.source <> 'replay_shadow'
         GROUP BY ls.game_id, ls.team_id, ls.lineup",
    )
    .bind(season)
    .execute(&mut *tx)
    .await?;

    // Season rollup — valid 5-man game-lineups only (off-5 drift never enters the
    // temp table; the box-minute clamp drops physically-impossible game-lineups).
    sqlx::query(
        "INSERT INTO lineup_aggregates
             (season, team_id, lineup, stint_count, points_for, points_against, plus_minus, source,
              possessions_for, possessions_against, minutes, ortg, drtg, net_rtg)
         SELECT $1, team_id, lineup, sum(stints),
                sum(pf), sum(pa), sum(pf - pa),
                -- best source seen for this lineup's games (same convention as
                -- the pre-natstat onfloor/replay flag)
                CASE WHEN bool_or(has_natstat) THEN 'natstat_lineups'
                     WHEN bool_or(has_onfloor) THEN 'onfloor'
                     ELSE 'replay' END,
                sum(posf), sum(posa), sum(secs) / 60.0,
                -- ortg/drtg = points per 100 possessions (same scale as team AdjO/AdjD);
                -- NULL rather than divide-by-zero for a lineup with no logged possessions.
                100.0 * sum(pf) / nullif(sum(posf), 0),
                100.0 * sum(pa) / nullif(sum(posa), 0),
                100.0 * sum(pf) / nullif(sum(posf), 0)
                  - 100.0 * sum(pa) / nullif(sum(posa), 0)
         FROM _game_lineups
         WHERE valid
         GROUP BY team_id, lineup",
    )
    .bind(season)
    .execute(&mut *tx)
    .await?;

    // Per-(player, game) plus/minus: sum each player's valid on-floor stint diffs.
    // Same clamp as the aggregates above so the two surfaces reconcile.
    sqlx::query(
        "UPDATE player_game_stats pgs
         SET plus_minus_pbp = d.pm
         FROM (
             SELECT gl.game_id, p AS player_id, sum(gl.pf - gl.pa)::int AS pm
             FROM _game_lineups gl, unnest(gl.lineup) AS p
             WHERE gl.valid
             GROUP BY gl.game_id, p
         ) d
         WHERE pgs.game_id = d.game_id AND pgs.player_id = d.player_id AND pgs.season = $1",
    )
    .bind(season)
    .execute(&mut *tx)
    .await?;

    // Player on/off splits (item "A"). ON = team offense/defense per 100 poss
    // with the player on the floor; OFF = with him on the bench; `net_on_off` is
    // the swing. Restricted to games he appeared in (isolates rotation from
    // availability — a DNP contributes to neither side). Rates are
    // per-100-possession, NULL-guarded against a side with zero possessions.
    //
    // **Unlike the top-lineup aggregates, on/off reads ALL stints (any lineup
    // size), NOT the 5-man-only, box-minute-clamped `_game_lineups` set.**
    // on/off attributes by individual *presence*, so a 3/4-man stint is still
    // valid evidence for a known player's split — we don't need a clean 5-man
    // unit. This matters because ~19% of 2026 onfloor player codes don't resolve
    // to a roster row (deep-bench / walk-on garbage-time players absent from
    // NatStat's DB); when one is the unresolved 5th, the stint stays sub-5-man
    // and the 5-man rollup drops it — which disproportionately erased the bench
    // (OFF) windows of high-minute starters. Reading all stints recovers them.
    //
    // **Per-player box-minute clamp** (replaces the lineup clamp for this
    // surface): the onfloor reconstruction over-credits a high-minute player's
    // ON time, because his brief rests fall in sparse-onfloor windows where it
    // never registers him leaving (an iron-man reads ~94% on-floor vs ~86% by
    // box). We cap each player's per-game ON accumulators at his box minutes
    // (scale DOWN only — `LEAST(1.0, box/on)`), moving the excess to OFF. This
    // recovers an honest off-court sample for exactly the starters raw on/off
    // failed (Acuff 2026: OFF 11 → ~270 poss). We never scale UP: when the
    // reconstruction UNDER-credits, we can't tell which possessions were his, so
    // we leave them (he stays slightly under — the conservative direction). A
    // player with no positive box-minute row that game is left unscaled.
    sqlx::query(
        "INSERT INTO player_on_off
             (season, team_id, player_id, games,
              on_minutes, on_possessions_for, on_possessions_against,
              on_points_for, on_points_against, on_ortg, on_drtg, on_net_rtg,
              off_minutes, off_possessions_for, off_possessions_against,
              off_points_for, off_points_against, off_ortg, off_drtg, off_net_rtg,
              net_on_off, source)
         WITH stints AS (   -- ALL stints (any size), minus the RAPM-only
             -- replay_shadow rows: their team-games are already represented
             -- by the natstat units, so counting both would double the
             -- team totals AND the player ON samples.
             SELECT game_id, team_id, lineup,
                    points_for pf, points_against pa,
                    possessions_for posf, possessions_against posa, seconds secs,
                    (source = 'onfloor') AS has_onfloor,
                    (source = 'natstat_lineups') AS has_natstat
             FROM lineup_stints WHERE season = $1 AND source <> 'replay_shadow'
         ),
         team_game AS (   -- team totals per game over ALL stints
             SELECT game_id, team_id,
                    sum(pf) tpf, sum(pa) tpa, sum(posf) tposf, sum(posa) tposa, sum(secs) tsecs
             FROM stints GROUP BY game_id, team_id
         ),
         player_on AS (   -- a player's raw ON totals per game
             -- DISTINCT inside the lineup: a reconstruction artifact can emit a
             -- lineup array with a duplicated player; each stint contributes to
             -- a player exactly once.
             --
             -- JOIN players … team_id = s.team_id: credit a player ONLY for his
             -- own team's stints. The replay/onfloor resolution occasionally
             -- maps two same-named players on different teams to one UUID, so a
             -- player's UUID can leak into another team's lineup arrays. Keying
             -- on his canonical `players.team_id` (the box-score authority) drops
             -- those cross-team phantoms, so (season, player_id) is unique and a
             -- player's on/off is never a different team's.
             SELECT s.game_id, s.team_id, pl.p AS player_id,
                    sum(s.pf) opf, sum(s.pa) opa, sum(s.posf) oposf,
                    sum(s.posa) oposa, sum(s.secs) osecs, bool_or(s.has_onfloor) hon,
                    bool_or(s.has_natstat) hnat
             FROM stints s
             CROSS JOIN LATERAL (SELECT DISTINCT p FROM unnest(s.lineup) AS p) pl
             JOIN players pp ON pp.id = pl.p AND pp.season = $1 AND pp.team_id = s.team_id
             GROUP BY s.game_id, s.team_id, pl.p
         ),
         scaled AS (   -- cap each (player, game) ON at his box minutes (scale DOWN only)
             -- natstat-sourced games are exempt (sc = 1): membership is exact
             -- and possessions are the real counts, while the stint seconds are
             -- possession-share ESTIMATES — clamping exact possessions by an
             -- estimated-seconds ratio would corrupt the better number.
             SELECT o.game_id, o.team_id, o.player_id, o.hon, o.hnat,
                    o.opf, o.opa, o.oposf, o.oposa, o.osecs,
                    CASE WHEN o.hnat THEN 1.0
                         ELSE LEAST(1.0, COALESCE(b.box_secs, o.osecs) / nullif(o.osecs, 0))
                    END AS sc
             FROM player_on o
             LEFT JOIN (
                 SELECT game_id, player_id, minutes * 60.0 AS box_secs
                 FROM player_game_stats WHERE season = $1 AND minutes > 0
             ) b ON b.game_id = o.game_id AND b.player_id = o.player_id
         ),
         per_game AS (    -- off = team total − scaled on, for games he appeared in
             -- GREATEST(0, …): a per-stint possession estimate can go slightly
             -- negative in a short/garbled stint (e.g. an ORB with no FGA), so a
             -- tiny off slice can edge below 0. Clamp at 0 — a tiny/negative off
             -- sample then yields a NULL rate (the >=10-possession floor in the
             -- final SELECT), the honest no-meaningful-off-court-sample outcome.
             SELECT s.team_id, s.player_id, s.hon, s.hnat,
                    s.sc * s.osecs AS on_secs, s.sc * s.oposf AS on_posf,
                    s.sc * s.oposa AS on_posa, s.sc * s.opf AS on_pf, s.sc * s.opa AS on_pa,
                    GREATEST(0, tg.tsecs - s.sc * s.osecs) AS off_secs,
                    GREATEST(0, tg.tposf - s.sc * s.oposf) AS off_posf,
                    GREATEST(0, tg.tposa - s.sc * s.oposa) AS off_posa,
                    GREATEST(0, tg.tpf   - s.sc * s.opf)   AS off_pf,
                    GREATEST(0, tg.tpa   - s.sc * s.opa)   AS off_pa
             FROM scaled s
             JOIN team_game tg ON tg.game_id = s.game_id AND tg.team_id = s.team_id
         ),
         roll AS (
             SELECT team_id, player_id, count(*) games, bool_or(hon) hon,
                    bool_or(hnat) hnat,
                    sum(on_secs) on_secs, sum(on_posf) on_posf, sum(on_posa) on_posa,
                    sum(on_pf) on_pf, sum(on_pa) on_pa,
                    sum(off_secs) off_secs, sum(off_posf) off_posf, sum(off_posa) off_posa,
                    sum(off_pf) off_pf, sum(off_pa) off_pa
             FROM per_game GROUP BY team_id, player_id
         )
         SELECT $1, team_id, player_id, games,
                on_secs / 60.0, on_posf, on_posa, on_pf::int, on_pa::int,
                100.0 * on_pf / nullif(on_posf, 0),
                100.0 * on_pa / nullif(on_posa, 0),
                100.0 * on_pf / nullif(on_posf, 0) - 100.0 * on_pa / nullif(on_posa, 0),
                off_secs / 60.0, off_posf, off_posa, off_pf::int, off_pa::int,
                -- OFF rates need a real possession floor, not nullif(x, 0):
                -- per-game possession estimates carry ~±1-2 noise, so an
                -- iron-man's OFF possessions can sum to a float residual
                -- (~1e-13) while his integer OFF points stay nonzero — the
                -- division then mints a 1e16 rating. Anything under ~10
                -- possessions is indistinguishable from zero across a season,
                -- so the rate is NULL (the honest no-off-court-sample
                -- outcome; the UI already hides/flags NULL and small samples).
                CASE WHEN off_posf >= 10 THEN 100.0 * off_pf / off_posf END,
                CASE WHEN off_posa >= 10 THEN 100.0 * off_pa / off_posa END,
                CASE WHEN off_posf >= 10 AND off_posa >= 10
                     THEN 100.0 * off_pf / off_posf - 100.0 * off_pa / off_posa END,
                CASE WHEN off_posf >= 10 AND off_posa >= 10
                     THEN (100.0 * on_pf / nullif(on_posf, 0) - 100.0 * on_pa / nullif(on_posa, 0))
                          - (100.0 * off_pf / off_posf - 100.0 * off_pa / off_posa) END,
                CASE WHEN hnat THEN 'natstat_lineups'
                     WHEN hon THEN 'onfloor'
                     ELSE 'replay' END
         FROM roll
         -- Minimum ON sample on BOTH ends (>= 100 possessions). on/off is only
         -- meaningful for a real rotation player: below ~100 on-court possessions
         -- the ON rating is noise (a benchwarmer's handful of garbage-time
         -- possessions can read ±600 per 100), and since reading ALL stints now
         -- gives every player who logged a few minutes a tiny ON slice, the old
         -- `> 0` gate let those through and they topped the swing rankings. 100
         -- matches the panel's existing OFF small-sample threshold; it drops only
         -- sub-~3-min/game players (a 9-min/game role player clears it easily),
         -- and the GREATEST-clamped OFF side stays meaningful via team-total
         -- subtraction. The UI hides the panel/column for a dropped player.
         -- (per-stint counts can go slightly negative, so the >= also guards the
         -- rate denominators against a non-positive cameo sample.)
         WHERE on_posf >= 100 AND on_posa >= 100",
    )
    .bind(season)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    info!(
        season,
        games = games.len(),
        onfloor_games,
        replay_games,
        natstat_team_games = natstat_pairs.len(),
        stint_rows = rows.len(),
        natstat_unit_rows = natstat_rows,
        "computed PBP lineups"
    );
    Ok(rows.len() as u64 + natstat_rows)
}

/// Load one game's raw plays for replay/on-floor stint building.
async fn load_raw_plays(
    pool: &PgPool,
    game_id: Uuid,
) -> Result<Vec<crate::pbp_replay::RawPlay>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT seq, period, team_id, player_id, description, tags, \
         score_home, score_vis, onfloor_home, onfloor_vis, clock \
         FROM play_by_play WHERE game_id = $1 ORDER BY seq",
    )
    .bind(game_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| crate::pbp_replay::RawPlay {
            seq: r.get("seq"),
            period: r.get("period"),
            team_id: r.get("team_id"),
            player_id: r.get("player_id"),
            description: r.get("description"),
            tags: r.get("tags"),
            score_home: r.get("score_home"),
            score_vis: r.get("score_vis"),
            onfloor_home: r.get("onfloor_home"),
            onfloor_vis: r.get("onfloor_vis"),
            clock: r.get("clock"),
        })
        .collect())
}

/// Chunked bulk insert into `lineup_stints` (14 cols × 1000 rows = 14k binds,
/// well under Postgres' 65535 cap). Runs inside the caller's transaction.
async fn insert_lineup_stints(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    season: i32,
    rows: &[(StintRow, &'static str)],
) -> Result<(), sqlx::Error> {
    for chunk in rows.chunks(1000) {
        let mut qb = sqlx::QueryBuilder::new(
            "INSERT INTO lineup_stints (game_id, season, period, start_seq, end_seq, \
             team_id, lineup, opp_lineup, points_for, points_against, source, \
             possessions_for, possessions_against, seconds) ",
        );
        qb.push_values(chunk, |mut b, (r, src)| {
            b.push_bind(r.game_id)
                .push_bind(season)
                .push_bind(r.period)
                .push_bind(r.start_seq)
                .push_bind(r.end_seq)
                .push_bind(r.team_id)
                .push_bind(r.lineup.clone())
                .push_bind(r.opp_lineup.clone())
                .push_bind(r.points_for)
                .push_bind(r.points_against)
                .push_bind(*src)
                .push_bind(r.possessions_for)
                .push_bind(r.possessions_against)
                .push_bind(r.seconds);
        });
        qb.build().execute(&mut **tx).await?;
    }
    Ok(())
}

// ===================== Archetype assignment (Rust assign port) =====================
//
// A deterministic Rust port of the *assign* half of `training/archetypes.py`.
// The *fit* (combined-cohort k-means + Hungarian cluster->class matching, with
// the signature-alignment guardrail) stays offline and annual in Python — it is
// a deliberate, diagnostics-reviewed operation, and refitting in-season would
// churn every season's labels (combined-cohort stability is load-bearing). This
// port only reads the frozen model from `archetype_models` and assigns players:
// standardize -> nearest centroid -> map to class -> softmax affinities. Being
// deterministic given the frozen model, it must reproduce Python's labels
// exactly on the same inputs (guarded by `tests/archetype_assign_parity.rs`).
//
// Running it nightly (in `compute_all`) is the self-sufficiency win: labels
// refresh off `torvik_player_stats` season-to-date as the sample grows, instead
// of freezing at the last manual `python -m archetypes` push, and prod no longer
// needs Python at all for the assign path. See ROADMAP "Prod self-sufficiency"
// (P1 — Archetype assign in Rust).

/// Softmax temperature for affinity scores. MUST match `archetypes.py`
/// (`temperature = 1.5`) or affinity magnitudes drift from the Python writer.
const ARCHETYPE_SOFTMAX_TEMPERATURE: f64 = 1.5;

/// The frozen archetype model for a season, loaded from `archetype_models`.
struct ArchetypeModel {
    /// Feature order the centroids/means/stds are aligned to. Authoritative —
    /// read from the model row, never hardcoded, so a re-fit that changes the
    /// feature set can't silently misalign this port.
    feature_names: Vec<String>,
    /// Per-feature standardization params, aligned to `feature_names`.
    feature_means: Vec<f64>,
    feature_stds: Vec<f64>,
    /// One per cluster, ordered by cluster id 0..K.
    clusters: Vec<ClusterCentroid>,
}

struct ClusterCentroid {
    cluster_id: i32,
    class: String,
    /// Centroid in standardized space, aligned to `ArchetypeModel::feature_names`.
    vector: Vec<f64>,
}

/// One assigned player, mirroring a `player_archetypes` row (pre-write). Covers
/// both a real current-season assignment (`provisional == false`) and a
/// prior-season seed carried over during the cold-start window
/// (`provisional == true`, `source_season` = the season copied from).
pub struct ArchetypeAssignment {
    pub player_id: Uuid,
    pub cluster_id: i32,
    pub primary_class: String,
    pub secondary_class: String,
    pub primary_score: f64,
    pub secondary_score: f64,
    /// class-name -> affinity, sums to ~1 (softmax over -distance).
    pub affinity_scores: serde_json::Value,
    /// Standardized (z-scored) feature vector, aligned to the model's
    /// `feature_names`. Stored as f32 to match Python's `astype(np.float32)`.
    pub feature_vector: Vec<f32>,
    /// TRUE for a prior-season seed, FALSE for a real current-season assignment.
    pub provisional: bool,
    /// `"current"`, `"current_partial"` or `"prior_season"`.
    pub source: &'static str,
    /// For a seed, the season the label was copied from; `None` for a real
    /// current-season assignment.
    pub source_season: Option<i32>,
}

/// Load the frozen model row for `season`. `None` when no fit exists yet (a
/// brand-new season before its annual retrain, or an off-season bootstrap) —
/// falls back to the **most recent available** model, because the shipped fit is
/// combined-cohort: every season's `archetype_models` row shares one identical
/// centroid/scaler set, so the latest is an exact stand-in. This is what lets a
/// brand-new live season (no `archetype_models` row until its ~Nov retrain)
/// assign real + tier-3 labels against last season's frozen centroids; the
/// eventual retrain re-fits and refreshes them. `None` only when the table is
/// completely empty (a fresh DB).
async fn load_archetype_model(
    pool: &PgPool,
    season: i32,
) -> Result<Option<ArchetypeModel>, sqlx::Error> {
    // JSONB read as text + serde_json parse: this crate's sqlx has no `json`
    // feature, so a `::text` cast is the portable way to pull JSONB out.
    // Exact-season row first, else the latest — the `(season = $1) DESC` key
    // floats an exact match to the top; ties fall to the newest season.
    let row = sqlx::query(
        "SELECT feature_names::text  AS feature_names, \
                cluster_to_class::text AS cluster_to_class, \
                centroids::text        AS centroids, \
                feature_means::text    AS feature_means, \
                feature_stds::text     AS feature_stds, \
                season                 AS model_season \
         FROM archetype_models \
         ORDER BY (season = $1) DESC, season DESC \
         LIMIT 1",
    )
    .bind(season)
    .fetch_optional(pool)
    .await?;

    let Some(row) = row else {
        return Ok(None);
    };

    let parse = |col: &str| -> serde_json::Value {
        let s: String = row.get(col);
        serde_json::from_str(&s).unwrap_or(serde_json::Value::Null)
    };

    let feature_names: Vec<String> = parse("feature_names")
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let means_obj = parse("feature_means");
    let stds_obj = parse("feature_stds");
    let feature_means: Vec<f64> = feature_names
        .iter()
        .map(|n| means_obj.get(n).and_then(|v| v.as_f64()).unwrap_or(0.0))
        .collect();
    let feature_stds: Vec<f64> = feature_names
        .iter()
        .map(|n| stds_obj.get(n).and_then(|v| v.as_f64()).unwrap_or(1.0))
        .collect();

    // centroids: { "<cluster_id>": { "class": <name>, "vector": [f64; F] }, ... }
    let centroids_obj = parse("centroids");
    let mut clusters: Vec<ClusterCentroid> = centroids_obj
        .as_object()
        .map(|obj| {
            obj.iter()
                .filter_map(|(cid, entry)| {
                    let cluster_id = cid.parse::<i32>().ok()?;
                    let class = entry.get("class")?.as_str()?.to_string();
                    let vector = entry
                        .get("vector")?
                        .as_array()?
                        .iter()
                        .map(|v| v.as_f64().unwrap_or(0.0))
                        .collect::<Vec<f64>>();
                    Some(ClusterCentroid {
                        cluster_id,
                        class,
                        vector,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    clusters.sort_by_key(|c| c.cluster_id);

    if feature_names.is_empty() || clusters.is_empty() {
        warn!(
            season,
            "archetype_models row for {season} is malformed (empty feature_names or centroids); skipping assign",
        );
        return Ok(None);
    }

    // Observe the combined-cohort fallback: assigning `season` against a
    // different season's frozen centroids (correct, since they're shared, but
    // worth a breadcrumb until `season` gets its own retrain).
    let model_season: i32 = row.get("model_season");
    if model_season != season {
        info!(
            season,
            model_season,
            "no archetype_models row for {season}; assigning against the latest frozen model ({model_season}) — combined-cohort centroids are shared",
        );
    }

    Ok(Some(ArchetypeModel {
        feature_names,
        feature_means,
        feature_stds,
        clusters,
    }))
}

/// Assign a single player from their standardized feature vector `z` (aligned to
/// `model.feature_names`). Pure math — mirrors `write_results` in `archetypes.py`
/// exactly: nearest centroid is the cluster id, affinities are softmax over
/// -distance re-keyed by class, and primary/secondary come from a *stable* sort
/// by affinity descending in cluster order (so ties break identically to
/// Python's insertion-ordered dict).
fn assign_from_standardized(
    model: &ArchetypeModel,
    player_id: Uuid,
    z: &[f64],
) -> ArchetypeAssignment {
    // Euclidean distance to each cluster centroid, in cluster-id order.
    let dists: Vec<f64> = model
        .clusters
        .iter()
        .map(|c| {
            c.vector
                .iter()
                .zip(z)
                .map(|(cj, zj)| (zj - cj) * (zj - cj))
                .sum::<f64>()
                .sqrt()
        })
        .collect();

    // Softmax over -distance / T (max-shifted for stability; result identical
    // to scipy.special.softmax).
    let neg: Vec<f64> = dists
        .iter()
        .map(|d| -d / ARCHETYPE_SOFTMAX_TEMPERATURE)
        .collect();
    let m = neg.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    let exps: Vec<f64> = neg.iter().map(|n| (n - m).exp()).collect();
    let sum: f64 = exps.iter().sum();
    let affs: Vec<f64> = exps.iter().map(|e| e / sum).collect();

    // Re-key affinity by class and stable-sort desc, built in cluster order so
    // ties resolve as Python's `sorted(dict.items(), reverse=True)` does.
    let mut ranked: Vec<(&str, f64, i32)> = model
        .clusters
        .iter()
        .enumerate()
        .map(|(j, c)| (c.class.as_str(), affs[j], c.cluster_id))
        .collect();
    ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

    let (primary_class, primary_score, cluster_id) = ranked[0];
    let (secondary_class, secondary_score, _) = ranked[1];

    let affinity_scores = serde_json::Value::Object(
        model
            .clusters
            .iter()
            .enumerate()
            .map(|(j, c)| {
                (
                    c.class.clone(),
                    serde_json::Number::from_f64(affs[j])
                        .map(serde_json::Value::Number)
                        .unwrap_or(serde_json::Value::Null),
                )
            })
            .collect(),
    );

    ArchetypeAssignment {
        player_id,
        cluster_id,
        primary_class: primary_class.to_string(),
        secondary_class: secondary_class.to_string(),
        primary_score,
        secondary_score,
        affinity_scores,
        feature_vector: z.iter().map(|&v| v as f32).collect(),
        provisional: false,
        source: "current",
        source_season: None,
    }
}

/// Raw (pre-standardization) feature row for one qualified player, mirroring
/// `fetch_player_features` in `archetypes.py`.
struct RawFeatureRow {
    player_id: Uuid,
    rim_attempted: f64,
    mid_attempted: f64,
    tpa: f64,
    ogbpm: f64,
    dgbpm: f64,
    ast_pct: Option<f64>,
    tov_pct: Option<f64>,
    usage_rate: Option<f64>,
    orb_pct: Option<f64>,
    drb_pct: Option<f64>,
    stl_pct: Option<f64>,
    blk_pct: Option<f64>,
    ft_rate: Option<f64>,
    minutes_per_game: f64,
}

/// Build the raw feature map for a player (feature name -> value), or `None` if
/// any feature is missing/NaN — matching Python's `dropna(subset=FEATURE_NAMES)`
/// (usually a shot-zone player with 0 FGA, or a NULL rate stat).
fn raw_feature_map(r: &RawFeatureRow) -> Option<HashMap<&'static str, f64>> {
    let fga = r.rim_attempted + r.mid_attempted + r.tpa;
    if fga == 0.0 {
        return None; // shares would be NaN — Python drops these
    }
    let mut m = HashMap::new();
    m.insert("rim_share", r.rim_attempted / fga);
    m.insert("mid_share", r.mid_attempted / fga);
    m.insert("three_share", r.tpa / fga);
    m.insert("ast_pct", r.ast_pct?);
    m.insert("tov_pct", r.tov_pct?);
    m.insert("usage_rate", r.usage_rate?);
    m.insert("orb_pct", r.orb_pct?);
    m.insert("drb_pct", r.drb_pct?);
    m.insert("stl_pct", r.stl_pct?);
    m.insert("blk_pct", r.blk_pct?);
    m.insert("ft_rate", r.ft_rate?);
    m.insert("ogbpm", r.ogbpm);
    m.insert("dgbpm", r.dgbpm);
    m.insert("min_share", r.minutes_per_game / 40.0);
    Some(m)
}

/// Games-played floor for tier-3 live inference: one game. A one-game label
/// matches the full-season label only ~31% of the time (49% within the top
/// two; `eval_history/archetype_stability_*`), and it was a deliberate product
/// call to show this season's archetypes from opening night anyway, with the
/// labels moving nightly as the sample grows, rather than holding last season's
/// for the first weeks. The 10-MPG floor still applies.
const TIER3_INFER_MIN_GP: i32 = 1;

/// Fetch players clearing `min_gp` games (and the standard >=10 MPG floor) with
/// complete Torvik features, and assign each against `model`. Returns real
/// assignments (`provisional = false`); sub-gate callers (tier 3) re-tag the
/// result. `min_gp = 10` reproduces the qualified cohort exactly.
async fn assign_players_over_gate(
    pool: &PgPool,
    season: i32,
    model: &ArchetypeModel,
    min_gp: i32,
) -> Result<Vec<ArchetypeAssignment>, sqlx::Error> {
    // Same cohort SQL as `fetch_player_features`, gate parametrized: require the
    // Torvik shot-zone + GBPM columns and pick the dominant stint per
    // (player, season) on each side.
    let rows: Vec<RawFeatureRow> = sqlx::query(
        "WITH pss_ranked AS ( \
             SELECT pss.player_id, pss.season, \
                    pss.ast_pct, pss.tov_pct, pss.usage_rate, pss.orb_pct, \
                    pss.drb_pct, pss.stl_pct, pss.blk_pct, pss.ft_rate, \
                    pss.minutes_per_game, \
                    ROW_NUMBER() OVER ( \
                        PARTITION BY pss.player_id, pss.season \
                        ORDER BY (pss.games_played * pss.minutes_per_game) DESC NULLS LAST \
                    ) AS rn \
             FROM player_season_stats pss \
             WHERE pss.season = $1 AND pss.games_played >= $2 AND pss.minutes_per_game >= 10 \
         ), \
         torvik_ranked AS ( \
             SELECT t.player_id, t.season, t.rim_attempted, t.mid_attempted, t.tpa, \
                    t.ogbpm, t.dgbpm, \
                    ROW_NUMBER() OVER ( \
                        PARTITION BY t.player_id, t.season \
                        ORDER BY t.total_minutes DESC NULLS LAST \
                    ) AS rn \
             FROM torvik_player_stats t \
             WHERE t.season = $1 AND t.player_id IS NOT NULL \
               AND t.ogbpm IS NOT NULL AND t.dgbpm IS NOT NULL \
               AND t.rim_attempted IS NOT NULL AND t.mid_attempted IS NOT NULL \
               AND t.tpa IS NOT NULL \
         ) \
         SELECT t.player_id AS player_id, \
                t.rim_attempted::double precision  AS rim_attempted, \
                t.mid_attempted::double precision  AS mid_attempted, \
                t.tpa::double precision            AS tpa, \
                t.ogbpm::double precision          AS ogbpm, \
                t.dgbpm::double precision          AS dgbpm, \
                pss.ast_pct::double precision      AS ast_pct, \
                pss.tov_pct::double precision      AS tov_pct, \
                pss.usage_rate::double precision   AS usage_rate, \
                pss.orb_pct::double precision      AS orb_pct, \
                pss.drb_pct::double precision      AS drb_pct, \
                pss.stl_pct::double precision      AS stl_pct, \
                pss.blk_pct::double precision      AS blk_pct, \
                pss.ft_rate::double precision      AS ft_rate, \
                pss.minutes_per_game::double precision AS minutes_per_game \
         FROM torvik_ranked t \
         JOIN pss_ranked pss ON pss.player_id = t.player_id AND pss.season = t.season AND pss.rn = 1 \
         JOIN players p ON p.id = t.player_id \
         WHERE t.rn = 1",
    )
    .bind(season)
    .bind(min_gp)
    .map(|row: sqlx::postgres::PgRow| RawFeatureRow {
        player_id: row.get("player_id"),
        rim_attempted: row.get("rim_attempted"),
        mid_attempted: row.get("mid_attempted"),
        tpa: row.get("tpa"),
        ogbpm: row.get("ogbpm"),
        dgbpm: row.get("dgbpm"),
        ast_pct: row.get("ast_pct"),
        tov_pct: row.get("tov_pct"),
        usage_rate: row.get("usage_rate"),
        orb_pct: row.get("orb_pct"),
        drb_pct: row.get("drb_pct"),
        stl_pct: row.get("stl_pct"),
        blk_pct: row.get("blk_pct"),
        ft_rate: row.get("ft_rate"),
        minutes_per_game: row.get("minutes_per_game"),
    })
    .fetch_all(pool)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for r in &rows {
        let Some(fmap) = raw_feature_map(r) else {
            continue;
        };
        // Project onto the model's feature order and standardize. Skip if the
        // model expects a feature we couldn't build (guards against a re-fit
        // that adds a feature this port doesn't know how to compute).
        let mut z = Vec::with_capacity(model.feature_names.len());
        let mut complete = true;
        for (i, name) in model.feature_names.iter().enumerate() {
            let Some(&raw) = fmap.get(name.as_str()) else {
                complete = false;
                break;
            };
            let std = model.feature_stds[i];
            let std = if std.abs() < 1e-12 { 1.0 } else { std };
            z.push((raw - model.feature_means[i]) / std);
        }
        if !complete {
            continue;
        }
        out.push(assign_from_standardized(model, r.player_id, &z));
    }

    Ok(out)
}

/// Fetch qualified players (>=10 GP / >=10 MPG) and assign each against the
/// frozen model, WITHOUT writing. Empty when no model exists. Exposed for the
/// parity test, which compares these against the Python-written rows.
pub async fn assign_archetypes(
    pool: &PgPool,
    season: i32,
) -> Result<Vec<ArchetypeAssignment>, sqlx::Error> {
    let Some(model) = load_archetype_model(pool, season).await? else {
        return Ok(Vec::new());
    };
    assign_players_over_gate(pool, season, &model, 10).await
}

/// Tier-3 live inference. Sub-gate players who cleared `TIER3_INFER_MIN_GP`
/// games (and the 10-MPG floor) and have no real assignment (`covered` is the
/// qualified set) get assigned from their partial current-season sample —
/// returners included: in a live season this season's games outrank last
/// season's label, which only fills in for a player with no usable sample.
/// They are marked provisional with `source = "current_partial"` and a NULL
/// `source_season` (there is no prior year; it's this season's own thin data),
/// and the noisy early label firms up to a real one once they reach 10 games.
/// Live-season only: the caller gates on `in_season_now()`, because inferring
/// off a partial sample only makes sense while the season is still accumulating
/// games. See ROADMAP archetype cold-start.
async fn infer_newcomer_archetypes(
    pool: &PgPool,
    season: i32,
    covered: &HashSet<Uuid>,
) -> Result<Vec<ArchetypeAssignment>, sqlx::Error> {
    let Some(model) = load_archetype_model(pool, season).await? else {
        return Ok(Vec::new());
    };
    let mut assigned = assign_players_over_gate(pool, season, &model, TIER3_INFER_MIN_GP).await?;
    // Drop the qualified: they already hold a real label.
    assigned.retain(|a| !covered.contains(&a.player_id));
    for a in &mut assigned {
        a.provisional = true;
        a.source = "current_partial";
        a.source_season = None;
    }
    Ok(assigned)
}

/// A prior-season archetype payload keyed by cross-season identity, used to
/// seed the cold-start window.
#[derive(Clone)]
struct PriorArchetype {
    from_season: i32,
    cluster_id: i32,
    primary_class: String,
    secondary_class: String,
    primary_score: f64,
    secondary_score: f64,
    affinity_scores: serde_json::Value,
    feature_vector: Vec<f32>,
}

/// Cold-start seed: for every current-season player who has played but holds
/// no current-season label (`covered` is the real plus live-inferred set), carry over
/// their most-recent prior-season archetype as a PROVISIONAL label. Returns the
/// seed rows (not written here). Empty when nothing seeds.
///
/// This is what gives day-0 rosters labels: a returner's prior-season archetype
/// is a completed-season fact, held until this season supplies a label of its
/// own (live inference in a running season, the 10-game gate otherwise). Cross-season
/// identity uses `natstat_id` (non-transfers) OR `torvik_pid` (transfers, which
/// get a fresh `natstat_id` per school). True freshmen (no prior D-I season)
/// have no seed and stay unlabelled — the honest gap.
///
/// Independent of the current season's model: it copies prior REAL labels
/// (`provisional = false`), so it works even before a new season's annual
/// retrain exists — exactly the Nov window where no `archetype_models` row does.
async fn seed_prior_season_archetypes(
    pool: &PgPool,
    season: i32,
    covered: &HashSet<Uuid>,
) -> Result<Vec<ArchetypeAssignment>, sqlx::Error> {
    // All REAL prior-season labels with their cross-season identity keys. Only
    // provisional=false rows seed forward, so a seed never chains off a seed.
    let prior_rows = sqlx::query(
        "SELECT pa.season AS from_season, pa.cluster_id, pa.primary_class, \
                pa.secondary_class, pa.primary_score, pa.secondary_score, \
                pa.affinity_scores::text AS affinity, pa.feature_vector, \
                p.natstat_id AS natstat_id, \
                (SELECT t.torvik_pid FROM torvik_player_stats t \
                 WHERE t.player_id = pa.player_id LIMIT 1) AS torvik_pid \
         FROM player_archetypes pa \
         JOIN players p ON p.id = pa.player_id \
         WHERE pa.season < $1 AND pa.provisional = FALSE \
         ORDER BY pa.season ASC",
    )
    .bind(season)
    .fetch_all(pool)
    .await?;

    // Map each identity key to its most-recent prior label. Rows are ordered by
    // season ASC, so a later insert (newer season) wins.
    let mut by_natstat: HashMap<String, PriorArchetype> = HashMap::new();
    let mut by_torvik: HashMap<i32, PriorArchetype> = HashMap::new();
    for row in &prior_rows {
        let secondary_class: Option<String> = row.get("secondary_class");
        let Some(secondary_class) = secondary_class else {
            continue; // secondary is NOT NULL in practice; skip the odd null
        };
        let affinity_str: String = row.get("affinity");
        let prior = PriorArchetype {
            from_season: row.get("from_season"),
            cluster_id: row.get("cluster_id"),
            primary_class: row.get("primary_class"),
            secondary_class,
            primary_score: row.get("primary_score"),
            secondary_score: row.get::<Option<f64>, _>("secondary_score").unwrap_or(0.0),
            affinity_scores: serde_json::from_str(&affinity_str).unwrap_or(serde_json::Value::Null),
            feature_vector: row.get("feature_vector"),
        };
        let natstat_id: String = row.get("natstat_id");
        by_natstat.insert(natstat_id, prior.clone());
        if let Some(tp) = row.get::<Option<i32>, _>("torvik_pid") {
            by_torvik.insert(tp, prior);
        }
    }

    if by_natstat.is_empty() && by_torvik.is_empty() {
        return Ok(Vec::new());
    }

    // Current-season players who have played this season, with their identity
    // keys. Excludes the covered set in Rust below.
    let current_rows = sqlx::query(
        "SELECT DISTINCT pss.player_id AS player_id, p.natstat_id AS natstat_id, \
                (SELECT t.torvik_pid FROM torvik_player_stats t \
                 WHERE t.player_id = pss.player_id LIMIT 1) AS torvik_pid \
         FROM player_season_stats pss \
         JOIN players p ON p.id = pss.player_id \
         WHERE pss.season = $1 AND pss.games_played >= 1",
    )
    .bind(season)
    .fetch_all(pool)
    .await?;

    let mut seeds = Vec::new();
    for row in &current_rows {
        let player_id: Uuid = row.get("player_id");
        if covered.contains(&player_id) {
            continue; // already has a real current-season label
        }
        let natstat_id: String = row.get("natstat_id");
        let torvik_pid: Option<i32> = row.get("torvik_pid");

        // Prefer the most-recent prior label across the two identity paths.
        let nat = by_natstat.get(&natstat_id);
        let tor = torvik_pid.and_then(|tp| by_torvik.get(&tp));
        let prior = match (nat, tor) {
            (Some(n), Some(t)) => {
                if t.from_season >= n.from_season {
                    t
                } else {
                    n
                }
            }
            (Some(n), None) => n,
            (None, Some(t)) => t,
            (None, None) => continue, // true freshman — no seed
        };

        seeds.push(ArchetypeAssignment {
            player_id,
            cluster_id: prior.cluster_id,
            primary_class: prior.primary_class.clone(),
            secondary_class: prior.secondary_class.clone(),
            primary_score: prior.primary_score,
            secondary_score: prior.secondary_score,
            affinity_scores: prior.affinity_scores.clone(),
            feature_vector: prior.feature_vector.clone(),
            provisional: true,
            source: "prior_season",
            source_season: Some(prior.from_season),
        });
    }

    Ok(seeds)
}

/// Assign player archetypes for `season` and replace the season's
/// `player_archetypes` rows from a three-tier priority ladder in one clean
/// recompute. Tier 1 (real) is the qualified 10-GP / 10-MPG current-season
/// assignments. Tier 3 (live inference) assigns every other player with a
/// current-season sample from that partial sample, but only when
/// `infer_newcomers` is set (the season is actively in-progress; see
/// `in_season_now`). Tier 2 (carry-over) gives anyone still unlabelled who has a
/// prior real label their most-recent-known archetype, in every season. The
/// order is real, then live inference, then carry-over, and they never overlap,
/// so no player gets two rows. No-ops (returns 0) only when all three are empty. Mirrors the
/// Python writer's DELETE-then-INSERT, additively.
pub async fn compute_archetypes(
    pool: &PgPool,
    season: i32,
    infer_newcomers: bool,
) -> Result<u64, sqlx::Error> {
    let assignments = assign_archetypes(pool, season).await?;
    let qualified: HashSet<Uuid> = assignments.iter().map(|a| a.player_id).collect();

    // Tier 3 only runs in a live season. It outranks carry-over, so it runs
    // first and the seeds fill in only for players it could not label.
    let inferred = if infer_newcomers {
        infer_newcomer_archetypes(pool, season, &qualified).await?
    } else {
        Vec::new()
    };
    let mut covered = qualified;
    covered.extend(inferred.iter().map(|a| a.player_id));
    let seeds = seed_prior_season_archetypes(pool, season, &covered).await?;

    if assignments.is_empty() && seeds.is_empty() && inferred.is_empty() {
        // No model AND no seedable/inferable players. Leave existing rows
        // untouched so a recompute before the annual fit doesn't wipe the last
        // push's labels.
        info!(
            season,
            "archetype assign: nothing to assign, seed, or infer — leaving player_archetypes unchanged"
        );
        return Ok(0);
    }

    let total = assignments.len() + seeds.len() + inferred.len();
    let all = assignments.into_iter().chain(seeds).chain(inferred);

    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM player_archetypes WHERE season = $1")
        .bind(season)
        .execute(&mut *tx)
        .await?;

    let rows: Vec<ArchetypeAssignment> = all.collect();
    for chunk in rows.chunks(1000) {
        let mut qb = sqlx::QueryBuilder::new(
            "INSERT INTO player_archetypes \
             (player_id, season, cluster_id, primary_class, secondary_class, \
              primary_score, secondary_score, affinity_scores, feature_vector, \
              provisional, source, source_season) ",
        );
        qb.push_values(chunk, |mut b, a| {
            b.push_bind(a.player_id)
                .push_bind(season)
                .push_bind(a.cluster_id)
                .push_bind(&a.primary_class)
                .push_bind(&a.secondary_class)
                .push_bind(a.primary_score)
                .push_bind(a.secondary_score)
                .push_bind(a.affinity_scores.to_string())
                .push_unseparated("::jsonb")
                .push_bind(&a.feature_vector)
                .push_bind(a.provisional)
                .push_bind(a.source)
                .push_bind(a.source_season);
        });
        qb.build().execute(&mut *tx).await?;
    }
    tx.commit().await?;

    Ok(total as u64)
}

/// `infer_newcomers` enables tier-3 live archetype inference in step 20 — pass
/// `true` only for a genuinely in-progress season (the nightly gates on
/// `cstat_ingest::in_season_now()` AND `season == current_natstat_season()`);
/// historical recomputes, bootstraps, the offline replay, and the sim pass
/// `false` so completed seasons stay carry-over-only.
pub async fn compute_all(
    pool: &PgPool,
    season: i32,
    infer_newcomers: bool,
) -> Result<ComputeReport, sqlx::Error> {
    let mut report = ComputeReport::default();

    info!(season, "starting compute pipeline");

    // Step 0 (defensive prerequisite): seed team_season_stats for any team
    // with games but no row. Silent when there's nothing to heal.
    let seeded = seed_missing_team_season_stats(pool, season).await?;
    if seeded > 0 {
        warn!(
            season,
            seeded,
            "seeded {} missing team_season_stats row(s) — D-I transition or upstream gap",
            seeded
        );
    }

    info!("step 1/20: deduplicating players");
    report.deduplicated_players = deduplicate_players(pool, season).await?;

    // Runs right after dedup (so it sees post-merge box rows) and before any
    // step that joins players on team_id. Corrects first-write-wins team_id
    // poisoning from source roster swaps (issue #119).
    info!("step 2/20: reconciling player team_id to box-score majority");
    report.reconciled_player_teams = reconcile_player_teams(pool, season).await?;

    // Uses the reconciled team_id to find fully-swapped games and relabel them
    // (games/team_game_stats/player_game_stats) so the four-factors / W-L / AdjEM
    // steps below recompute from the corrected box rows (issue #119).
    info!("step 3/20: correcting source-swapped games");
    report.corrected_swapped_games = correct_swapped_games(pool, season).await?;

    // Repairs the harder swap variant where NatStat minted fresh per-game phantom
    // ids that defeat the cross-tag detector above: re-identifies each phantom
    // against the opponent roster, relabels the game + play-by-play, and deletes
    // the phantom duplicates (issue #140).
    info!("step 4/20: repairing phantom-swapped games");
    report.repaired_phantom_swaps = repair_phantom_swapped_games(pool, season).await?;

    // Uses the reconciled team_id to move box rows that NatStat stamped with the
    // wrong same-name player's id onto the real human, so season stats don't emit
    // a spurious second per-team row (issue #138).
    info!("step 5/20: reattaching misidentified same-name players");
    report.reattached_misidentified = reattach_misidentified_players(pool, season).await?;

    info!("step 6/20: backfilling derived game stats");
    report.backfilled = backfill_game_stats(pool).await?;

    info!("step 7/20: estimating missing team defensive rebounds");
    report.estimated_rebounds = estimate_missing_team_rebounds(pool, season).await?;

    info!("step 8/20: computing player season stats (with rate stats)");
    report.player_season_stats = compute_player_season_stats(pool, season).await?;

    // PBP steps run after season stats and before team/CamPom steps. Both no-op
    // for seasons with no play_by_play rows loaded (pre-2012 / not ingested).
    info!("step 9/20: computing play-by-play per-player aggregates");
    report.pbp_aggregates = compute_pbp_aggregates(pool, season).await?;

    info!("step 10/20: computing play-by-play lineups & stints");
    report.pbp_lineups = compute_pbp_lineups(pool, season).await?;

    info!("step 11/20: computing team four factors");
    report.team_four_factors = compute_team_four_factors(pool, season).await?;

    info!("step 12/20: computing adjusted efficiency (KenPom-style)");
    report.adjusted_efficiency = compute_adjusted_efficiency(pool, season).await?;

    info!("step 13/20: computing individual ORTG/DRTG (Torvik passthrough)");
    report.individual_ratings = compute_individual_ratings(pool, season).await?;

    info!("step 14/20: computing player SOS");
    report.player_sos = compute_player_sos(pool, season).await?;

    info!("step 15/20: computing CamPom composites");
    report.campom = compute_campom(pool, season).await?;

    info!("step 16/20: computing rolling averages");
    report.rolling_averages = compute_rolling_averages(pool, season).await?;

    info!("step 17/20: computing derived game fields");
    report.derived_fields = compute_derived_game_fields(pool, season).await?;

    info!("step 18/20: computing schedules");
    report.schedules = compute_schedules(pool, season).await?;

    info!("step 19/20: computing player percentiles");
    report.percentiles = compute_player_percentiles(pool, season).await?;

    // Runs last: reads season-to-date player_season_stats (rate stats) +
    // torvik_player_stats (shot zones / GBPM), both fresh by now. Real + carry-over
    // always; tier-3 live inference only when `infer_newcomers` (in-progress season).
    info!("step 20/21: assigning player archetypes (real + carry-over + tier-3 inference)");
    report.archetypes = compute_archetypes(pool, season, infer_newcomers).await?;

    // Reads `players.name` + the linked Torvik name, so it must run after the
    // roster-correcting steps have settled who is who. Pure presentation —
    // nothing downstream reads `display_name`.
    info!("step 21/21: deriving player display names");
    report.display_names = compute_display_names(pool, season).await?;

    // Every season at once, not just `season`: a rating carries across
    // seasons, so a late result anywhere moves every later rating of the
    // teams in it. Writes only the rows that changed. Reads only `games` and
    // `teams`, after the swap repairs above have set each game's sides.
    //
    // Fail-soft until a served model reads `team_game_elo`: an error here
    // would otherwise fail `compute` and abort the nightly before the
    // projection sweeps and the pregame freeze, over a table nothing serves.
    // The table is left as the last good refresh wrote it, and the next run
    // recomputes the whole history anyway. Make it `?` again when the game
    // models switch to this rating (the step-6 second slice).
    info!("step 22/22: in-house Elo");
    report.team_elo = match crate::team_elo::refresh_team_elo(pool).await {
        Ok(r) => r.written as u64,
        Err(e) => {
            warn!(error = %e, "in-house Elo refresh failed; team_game_elo left as it was");
            0
        }
    };

    info!(season, "compute pipeline complete");
    Ok(report)
}

/// Populate `players.display_name` — the name to *show*, when it differs from
/// the legal `name` the joins key on (issue #243 follow-up).
///
/// Two sources, both deliberately narrow; the reasoning for the narrowness,
/// including the 247Sports evidence that Torvik is *not* uniformly the better
/// name, is in [`crate::display_names`]:
///   1. a generational suffix NatStat dropped and Torvik kept, restored only
///      when the two base names already agree;
///   2. a curated override from `data/player_display_names.json`.
///
/// Rewritten from scratch each run — the column is derived state, so a removed
/// override or a corrected `players.name` un-sets it on the next compute
/// rather than leaving a stale value behind. `display_name` is left NULL when
/// it would only repeat `name`, so `COALESCE(display_name, name)` is the whole
/// read contract and "no opinion" stays distinguishable from "same as name".
pub async fn compute_display_names(pool: &PgPool, season: i32) -> Result<u64, sqlx::Error> {
    // The Torvik name for each player this season. A mid-season transfer has
    // one row per team; take the one he played the most games for, so the
    // choice is deterministic rather than dependent on scan order.
    let rows = sqlx::query(
        r#"SELECT DISTINCT ON (t.player_id)
                  t.player_id, t.torvik_pid, t.player_name, p.name
             FROM torvik_player_stats t
             JOIN players p ON p.id = t.player_id
            WHERE t.season = $1 AND t.player_id IS NOT NULL AND t.player_name IS NOT NULL
            ORDER BY t.player_id, t.games_played DESC NULLS LAST, t.torvik_pid"#,
    )
    .bind(season)
    .fetch_all(pool)
    .await?;

    let overrides: HashMap<i32, &str> = crate::display_names::overrides()
        .iter()
        .map(|o| (o.torvik_pid, o.display_name.as_str()))
        .collect();

    let mut updates: Vec<(Uuid, String)> = Vec::new();
    for row in &rows {
        let player_id: Uuid = row.get("player_id");
        let torvik_pid: i32 = row.get("torvik_pid");
        let torvik_name: String = row.get("player_name");
        let cstat_name: String = row.get("name");

        // A curated override outranks the mechanical rule — it exists
        // precisely for the cases the mechanical rule can't reach.
        let chosen = match overrides.get(&torvik_pid) {
            Some(name) => Some((*name).to_string()),
            None => crate::display_names::suffix_restoration(&cstat_name, &torvik_name),
        };
        if let Some(display) = chosen
            && display != cstat_name
        {
            updates.push((player_id, display));
        }
    }

    // Clear first so a display name that no longer qualifies actually goes
    // away. Scoped to the season being computed.
    sqlx::query(
        "UPDATE players SET display_name = NULL WHERE season = $1 AND display_name IS NOT NULL",
    )
    .bind(season)
    .execute(pool)
    .await?;

    let mut written: u64 = 0;
    for chunk in updates.chunks(2000) {
        let mut qb = QueryBuilder::new(
            "UPDATE players AS p SET display_name = v.display_name, updated_at = now() FROM ( ",
        );
        qb.push_values(chunk, |mut b, (id, display)| {
            b.push_bind(*id).push_bind(display);
        });
        qb.push(" ) AS v(id, display_name) WHERE p.id = v.id");
        written += qb.build().execute(pool).await?.rows_affected();
    }

    info!(season, written, "display names derived");
    Ok(written)
}

#[derive(Debug, Default)]
pub struct ComputeReport {
    pub deduplicated_players: u64,
    pub reconciled_player_teams: u64,
    pub corrected_swapped_games: u64,
    pub repaired_phantom_swaps: u64,
    pub reattached_misidentified: u64,
    pub backfilled: u64,
    pub estimated_rebounds: u64,
    pub player_season_stats: u64,
    pub pbp_aggregates: u64,
    pub pbp_lineups: u64,
    pub team_four_factors: u64,
    pub adjusted_efficiency: u64,
    pub individual_ratings: u64,
    pub campom: u64,
    pub player_sos: u64,
    pub rolling_averages: u64,
    pub derived_fields: u64,
    pub schedules: u64,
    pub percentiles: u64,
    pub archetypes: u64,
    pub display_names: u64,
    pub team_elo: u64,
}

impl std::fmt::Display for ComputeReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Computed: {} deduped, {} team reconciled, {} swapped games fixed, {} phantom swaps repaired, {} misid reattached, {} backfilled, {} est rebounds, {} player stats, {} pbp aggregates, {} pbp lineups, {} four factors, {} adj eff, {} ORTG/DRTG, {} CamPom, {} player SOS, {} rolling avgs, {} derived fields, {} schedules, {} percentiles, {} archetypes, {} display names, {} Elo rows",
            self.deduplicated_players,
            self.reconciled_player_teams,
            self.corrected_swapped_games,
            self.repaired_phantom_swaps,
            self.reattached_misidentified,
            self.backfilled,
            self.estimated_rebounds,
            self.player_season_stats,
            self.pbp_aggregates,
            self.pbp_lineups,
            self.team_four_factors,
            self.adjusted_efficiency,
            self.individual_ratings,
            self.campom,
            self.player_sos,
            self.rolling_averages,
            self.derived_fields,
            self.schedules,
            self.percentiles,
            self.archetypes,
            self.display_names,
            self.team_elo
        )
    }
}

#[cfg(test)]
mod implied_role_tests {
    use super::*;

    #[test]
    fn a_big_projection_of_either_sign_implies_a_regular() {
        let zero = cam_implied_role(0.0, true, None).unwrap();
        assert!(cam_implied_role(12.0, true, None).unwrap() > zero + 0.3);
        assert!(cam_implied_role(-4.0, true, None).unwrap() > zero + 0.1);
    }

    #[test]
    fn a_returner_reads_his_own_minutes_and_needs_them() {
        assert_eq!(cam_implied_role(8.0, false, None), None);
        let bench = cam_implied_role(8.0, false, Some(0.7)).unwrap();
        let starter = cam_implied_role(8.0, false, Some(1.3)).unwrap();
        assert!(starter - bench > 0.3, "{bench} vs {starter}");
    }

    #[test]
    fn the_implied_role_is_floored() {
        assert_eq!(
            cam_implied_role(0.0, false, Some(-5.0)),
            Some(CAM_IMPLIED_ROLE_FLOOR)
        );
    }
}

#[cfg(test)]
mod prior_taper_tests {
    use super::*;

    #[test]
    fn a_prior_is_everything_before_a_game_and_nothing_by_a_full_season() {
        for k in [
            PRESEASON_PRIOR_GAMES,
            FALLBACK_PRIOR_GAMES,
            CAM_PRIOR_GAMES,
            CAM_FRESHMAN_PRIOR_GAMES,
            CAM_ROLE_PRIOR_GAMES,
        ] {
            assert!((tapered_prior_weight(k, 0.0) - 1.0).abs() < 1e-12);
            assert_eq!(tapered_prior_weight(k, FULL_SEASON_GAMES), 0.0);
            assert_eq!(tapered_prior_weight(k, 40.0), 0.0);
            let curve: Vec<f64> = (0..=32)
                .map(|g| tapered_prior_weight(k, g as f64))
                .collect();
            assert!(
                curve.windows(2).all(|w| w[0] > w[1]),
                "not falling for K {k}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `at_cutoff` feeds the solve to the models unrounded, and a last-bit
    /// change can flip a tree split (#266). Every run must land on the same bits.
    #[test]
    fn a_solve_is_bit_identical_across_runs() {
        let teams: Vec<Uuid> = (0..300u128).map(Uuid::from_u128).collect();
        let games: Vec<AdjGame> = (0..6000usize)
            .map(|i| AdjGame {
                team_id: teams[i % 300],
                opponent_id: teams[(i * 7 + 1 + i / 300) % 300],
                points: 60.0 + (i % 41) as f64,
                possessions: 60.0 + 0.44 * (i % 29) as f64 + (i % 13) as f64 * 0.37,
            })
            .filter(|g| g.team_id != g.opponent_id)
            .collect();
        let first = solve_adjusted(&games, None);
        for _ in 0..20 {
            let again = solve_adjusted(&games, None);
            assert_eq!(first.league_avg.to_bits(), again.league_avg.to_bits());
            for (team, off) in &first.off {
                assert_eq!(off.to_bits(), again.off[team].to_bits());
            }
        }
    }

    /// One game between `a` and `b`, both directions, at 70 possessions.
    fn game(a: Uuid, b: Uuid, a_pts: f64, b_pts: f64) -> [AdjGame; 2] {
        [
            AdjGame {
                team_id: a,
                opponent_id: b,
                points: a_pts,
                possessions: 70.0,
            },
            AdjGame {
                team_id: b,
                opponent_id: a,
                points: b_pts,
                possessions: 70.0,
            },
        ]
    }

    #[test]
    fn opening_night_ratings_lean_on_the_prior_not_one_margin() {
        // The morning after opening night: two disconnected pairs. A strong
        // team (prior +25) wins by 10 over a weak one (prior -15); an
        // average team (prior 0) wins by 40 over an equally average one.
        // Raw ratings put the 40-point winner first; that is the table this
        // exists to replace.
        let (strong, weak, avg1, avg2) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        let games: Vec<AdjGame> = [game(strong, weak, 80.0, 73.0), game(avg1, avg2, 98.0, 70.0)]
            .into_iter()
            .flatten()
            .collect();

        let raw = solve_adjusted(&games, None);
        let em = |r: &AdjustedRatings, t: &Uuid| r.off[t] - r.def[t];
        assert!(
            em(&raw, &avg1) > em(&raw, &strong),
            "raw ranks the blowout first"
        );

        let priors: HashMap<Uuid, f64> =
            [(strong, 25.0), (weak, -15.0), (avg1, 0.0), (avg2, 0.0)].into();
        let mut played = HashMap::new();
        for g in &games {
            *played.entry(g.team_id).or_insert(0.0) += 1.0;
        }
        let prior = RatingPrior {
            em: &priors,
            games: played,
            k: PRESEASON_PRIOR_GAMES,
            fallback: HashSet::new(),
            fallback_k: FALLBACK_PRIOR_GAMES,
            tilt: HashMap::new(),
        };
        let blended = solve_adjusted(&games, Some(&prior));
        let final_em = |t: &Uuid| {
            let (o, d) = prior.blend(t, blended.off[t], blended.def[t], blended.league_avg);
            o - d
        };
        assert!(
            (prior.weight(&strong).unwrap() - tapered_prior_weight(PRESEASON_PRIOR_GAMES, 1.0))
                .abs()
                < 1e-12,
            "one game in, the prior carries the tapered weight"
        );
        assert!(
            final_em(&strong) > final_em(&avg1),
            "the blend keeps the strong team ahead of a one-game blowout"
        );
        assert!(
            final_em(&avg1) > final_em(&avg2),
            "but results still move teams: the 40-point winner is above its victim"
        );
    }

    #[test]
    fn a_fallback_prior_is_worth_its_own_games() {
        let (projected, fb) = (Uuid::new_v4(), Uuid::new_v4());
        let priors: HashMap<Uuid, f64> = [(projected, 10.0), (fb, 0.9 * -5.0)].into();
        let prior = RatingPrior {
            em: &priors,
            games: [(projected, 1.0), (fb, 1.0)].into(),
            k: PRESEASON_PRIOR_GAMES,
            fallback: [fb].into(),
            fallback_k: FALLBACK_PRIOR_GAMES,
            tilt: HashMap::new(),
        };
        // One game in, each prior is on its own curve.
        let projected_w = tapered_prior_weight(PRESEASON_PRIOR_GAMES, 1.0);
        let fallback_w = tapered_prior_weight(FALLBACK_PRIOR_GAMES, 1.0);
        assert!((prior.weight(&projected).unwrap() - projected_w).abs() < 1e-12);
        assert!((prior.weight(&fb).unwrap() - fallback_w).abs() < 1e-12);
    }

    #[test]
    fn a_team_the_solve_never_saw_is_exactly_its_prior() {
        let t = Uuid::new_v4();
        let priors: HashMap<Uuid, f64> = [(t, 20.0)].into();
        let prior = RatingPrior {
            em: &priors,
            games: HashMap::new(),
            k: PRESEASON_PRIOR_GAMES,
            fallback: [t].into(),
            fallback_k: FALLBACK_PRIOR_GAMES,
            tilt: [(t, 3.0)].into(),
        };
        // What the write loop passes for a team with no solved rating. The
        // league average is the solve's own, so it shares the rated teams' scale.
        assert_eq!(prior.weight(&t), Some(1.0));
        assert_eq!(prior.blend(&t, 104.0, 104.0, 104.0), (117.0, 97.0));
    }

    #[test]
    fn the_tilt_shapes_the_prior_without_moving_its_margin() {
        let t = Uuid::new_v4();
        let priors: HashMap<Uuid, f64> = [(t, 20.0)].into();
        let even = RatingPrior {
            em: &priors,
            games: HashMap::new(),
            k: PRESEASON_PRIOR_GAMES,
            fallback: HashSet::new(),
            fallback_k: FALLBACK_PRIOR_GAMES,
            tilt: HashMap::new(),
        };
        // An offense-first team: offense +16, defense -4 (allows 4 more than
        // average), so the tilt is (16 + 4) / 2 = 6.
        // No games: the prior is the whole rating.
        assert_eq!(even.blend(&t, 0.0, 0.0, 100.0), (110.0, 90.0));
        let tilted = RatingPrior {
            tilt: [(t, 6.0)].into(),
            ..even
        };
        let (o, d) = tilted.blend(&t, 0.0, 0.0, 100.0);
        assert_eq!((o, d), (116.0, 96.0));
        assert_eq!(o - d, 20.0);
    }

    #[test]
    fn a_team_without_any_prior_is_rated_on_results_alone() {
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let games: Vec<AdjGame> = game(a, b, 75.0, 65.0).into_iter().collect();
        let empty = HashMap::new();
        let prior = RatingPrior {
            em: &empty,
            games: HashMap::new(),
            k: PRESEASON_PRIOR_GAMES,
            fallback: HashSet::new(),
            fallback_k: FALLBACK_PRIOR_GAMES,
            tilt: HashMap::new(),
        };
        let raw = solve_adjusted(&games, None);
        let blended = solve_adjusted(&games, Some(&prior));
        // With nothing to blend toward, the prior solve is the raw solve.
        assert_eq!(raw.off[&a], blended.off[&a]);
        assert_eq!(raw.def[&b], blended.def[&b]);
        assert_eq!(prior.weight(&a), None);
        assert_eq!(prior.blend(&a, 1.0, 2.0, 100.0), (1.0, 2.0));
    }

    #[test]
    fn compute_report_display() {
        let report = ComputeReport::default();
        let s = format!("{report}");
        assert!(s.contains("0 deduped"));
        assert!(s.contains("0 pbp aggregates"));
        assert!(s.contains("0 pbp lineups"));
        assert!(s.contains("0 percentiles"));
        assert!(s.contains("0 archetypes"));
    }

    #[test]
    fn torvik_conf_map_is_well_formed() {
        use std::collections::HashMap;
        // Torvik codes are the join key, so each must be unique.
        let mut by_torvik: HashMap<&str, &str> = HashMap::new();
        for (torvik, cstat) in TORVIK_CONF_TO_CSTAT {
            assert!(
                by_torvik.insert(torvik, cstat).is_none(),
                "duplicate Torvik code {torvik}"
            );
            // Target label must be an uppercase-ish NatStat code, never a raw
            // Torvik code, and never empty.
            assert!(!cstat.is_empty(), "empty target for {torvik}");
        }
        // Realignment spot-checks: the exact cases from issues #171 / #122.
        assert_eq!(by_torvik.get("B12"), Some(&"BIG12")); // Utah 2025+
        assert_eq!(by_torvik.get("P12"), Some(&"PAC-12")); // pre-realignment
        assert_eq!(by_torvik.get("ACC"), Some(&"ACC")); // Duke, historical
        // The frontend's P5 filter keys on these exact labels.
        for p5 in ["ACC", "BIG10", "BIG12", "SEC", "BIGEAST"] {
            assert!(
                by_torvik.values().any(|v| *v == p5),
                "no Torvik code maps to P5 label {p5}"
            );
        }
    }
}
