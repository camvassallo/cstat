//! Roster aggregates and rolling form as of a cutoff date, defined as training
//! defines them.
//!
//! The point-in-time path used to read the roster from `player_season_stats`
//! and form from each player's last game of the season. Both are wrong for a
//! past game in two ways (#274):
//!
//!  - **When.** Season tables describe how the season ended: who qualified,
//!    how many minutes they played, what they averaged.
//!  - **What.** `training/features.py::compute_cumulative_roster_stats` builds
//!    each player's numbers as the mean of his per-game values (true shooting,
//!    usage, offensive rating and the rate stats each from its own per-game
//!    formula), where `player_season_stats` holds rates of season totals and
//!    passes Torvik's offensive rating through.
//!
//! Together with record and four factors (`pit_team::PitBox`) they cost a
//! walk-forward margin model 0.12 MAE and about 2 points against the spread on
//! 2022-2026, and 0.19 MAE in November-December
//! (`training/experiments/experiment_pit_remaining_leak.py`). The qualification
//! and weights also feed the CamPom channel, `w_gbpm` above all, the model's
//! largest input by far.
//!
//! The rule mirrored here is `ROSTER_RULE = "season"` (#467): the roster is
//! everyone who has played for the team through the cutoff, each read through
//! his last game for it. A player's means run over all his games through that
//! game; his game count is his games for this team. He qualifies with at least
//! 5 such games and 10 minutes a game, and weighs `minutes × games`.
//!
//! Two deliberate departures from training, both on small inputs:
//!
//!  - **Player SOS** is the minutes-weighted adjusted efficiency margin of the
//!    opponents a player has faced, with each opponent rated as of the cutoff.
//!    Training rates each opponent as of the game's date, which needs one
//!    rating solve per date; `w_player_sos` carries 0.1% of the margin model's
//!    gain. Opponents with no rating count 0, as in training.
//!  - **The CamPom channel** comes from [`compute_pit_campom`], as before; only
//!    who qualifies and how much they weigh changed. A qualified player with no
//!    value now counts 0 at full weight, as training's `fillna(0)` does, where
//!    the old SQL dropped him from the denominator (#317).
//!
//! [`compute_pit_campom`]: crate::pit_campom::compute_pit_campom

use chrono::NaiveDate;
use sqlx::PgPool;
use std::collections::HashMap;
use uuid::Uuid;

use crate::features::{PitByPlayer, RollingForm, RosterAgg};

/// Training's qualification gate (`compute_cumulative_roster_stats`).
const MIN_GAMES: i64 = 5;
const MIN_MINUTES: f64 = 10.0;

/// One player's numbers through his last game for a team, all as training's
/// `post_*` columns hold them at that row.
#[derive(Debug, Clone, sqlx::FromRow)]
struct PlayerThrough {
    team_id: Uuid,
    player_id: Uuid,
    /// Games for this team through the last one (`cum_games`).
    team_games: i64,
    minutes: Option<f64>,
    points: Option<f64>,
    rebounds: Option<f64>,
    assists: Option<f64>,
    steals: Option<f64>,
    blocks: Option<f64>,
    turnovers: Option<f64>,
    ts_pct: Option<f64>,
    efg_pct: Option<f64>,
    game_score: Option<f64>,
    ast_pct: Option<f64>,
    tov_pct: Option<f64>,
    stl_pct: Option<f64>,
    blk_pct: Option<f64>,
    ortg: Option<f64>,
    usage: Option<f64>,
    player_sos: Option<f64>,
    /// The stored rolling values at that last game, not a mean.
    rolling_ppg: Option<f64>,
    rolling_game_score: Option<f64>,
    rolling_ts_pct: Option<f64>,
}

/// Every requested team's roster aggregate and rolling form through `as_of`.
///
/// `opponent_em` is each team's adjusted efficiency margin as of the cutoff
/// (from `pit_team`), for player SOS. A requested team with no player through
/// the cutoff gets an empty roster (`roster_size` 0) and no form, which
/// `assemble_features` reads as it always has.
pub async fn compute_pit_rosters(
    pool: &PgPool,
    season: i32,
    as_of: NaiveDate,
    teams: &[Uuid],
    campom: &PitByPlayer,
    opponent_em: &HashMap<Uuid, f64>,
) -> Result<HashMap<Uuid, (RosterAgg, RollingForm)>, sqlx::Error> {
    // Sorted, and the rows come back in `player_id` order, because the order
    // of the weighted sums is load-bearing. Floating-point addition is not
    // associative, so a different order moves the aggregates' last bits, and a
    // feature on a LightGBM split threshold then takes the other branch: before
    // the old roster query sorted its input, one 2026 matchup returned 16.8 or
    // 17.1 points from the same request (#266). A stable order is also what
    // lets a stored `game_projections` row equal a live recomputation.
    let mut opp: Vec<(Uuid, f64)> = opponent_em.iter().map(|(k, v)| (*k, *v)).collect();
    opp.sort_unstable_by_key(|(k, _)| *k);
    let (opp_ids, opp_em): (Vec<Uuid>, Vec<f64>) = opp.into_iter().unzip();

    let rows: Vec<PlayerThrough> = sqlx::query_as(
        r#"
        WITH opp AS (
            SELECT * FROM UNNEST($4::uuid[], $5::float8[]) AS o(team_id, em)
        ),
        g AS (
            -- `load_player_game_stats`: minutes present and positive, the
            -- team's own row for its FGM and minutes (200 when missing).
            SELECT pgs.player_id, pgs.team_id, pgs.game_id, pgs.game_date,
                   pgs.minutes,
                   pgs.points::float8 AS points,
                   pgs.total_rebounds::float8 AS rebounds,
                   pgs.assists::float8 AS assists,
                   pgs.steals::float8 AS steals,
                   pgs.blocks::float8 AS blocks,
                   pgs.turnovers::float8 AS turnovers,
                   pgs.game_score,
                   pgs.rolling_ppg, pgs.rolling_game_score, pgs.rolling_ts_pct,
                   pgs.points::float8 / NULLIF(2.0 * (pgs.fga + 0.44 * pgs.fta), 0) AS ts_pct,
                   (pgs.fgm + 0.5 * pgs.tpm)::float8 / NULLIF(pgs.fga, 0) AS efg_pct,
                   pgs.assists::float8 / NULLIF(
                       GREATEST(
                           pgs.minutes / (COALESCE(tgs.minutes, 200)::float8 / 5.0) * tgs.fgm - pgs.fgm,
                           0
                       ), 0
                   ) AS ast_pct,
                   pgs.turnovers::float8
                       / NULLIF(pgs.fga + 0.44 * pgs.fta + pgs.turnovers, 0) AS tov_pct,
                   pgs.steals::float8 / (pgs.minutes / 40.0) AS stl_pct,
                   pgs.blocks::float8 / (pgs.minutes / 40.0) AS blk_pct,
                   -- GREATEST skips NULLs, where pandas' clip keeps NaN.
                   pgs.points::float8 / CASE
                       WHEN pgs.fga - pgs.off_rebounds + pgs.turnovers + 0.44 * pgs.fta IS NOT NULL
                       THEN GREATEST(pgs.fga - pgs.off_rebounds + pgs.turnovers + 0.44 * pgs.fta, 0.1)
                   END * 100.0 AS ortg,
                   (pgs.fga + 0.44 * pgs.fta + pgs.turnovers)::float8 * (COALESCE(tgs.minutes, 200)::float8 / 5.0)
                       / (pgs.minutes * NULLIF(pgs.team_fga + 0.44 * pgs.team_fta + pgs.team_turnovers, 0))
                       AS usage,
                   -- Opponent from the team row, as `compute_player_sos` reads it.
                   COALESCE(opp.em, 0) AS opp_em
              FROM player_game_stats pgs
              LEFT JOIN team_game_stats tgs
                     ON tgs.game_id = pgs.game_id AND tgs.team_id = pgs.team_id
              LEFT JOIN opp ON opp.team_id = tgs.opponent_id
             WHERE pgs.season = $1 AND pgs.game_date <= $2
               AND pgs.minutes IS NOT NULL AND pgs.minutes > 0
               -- Only players who have played for a requested team: their
               -- means still run over every game of theirs, any team, but a
               -- two-team request no longer builds the whole season's table.
               AND pgs.player_id IN (
                   SELECT p.player_id FROM player_game_stats p
                    WHERE p.season = $1 AND p.game_date <= $2 AND p.team_id = ANY($3)
               )
        ),
        last AS (
            -- Each player's last game for each requested team through the cutoff.
            SELECT DISTINCT ON (team_id, player_id)
                   team_id, player_id, game_date AS last_date, game_id AS last_game,
                   rolling_ppg, rolling_game_score, rolling_ts_pct
              FROM g
             WHERE team_id = ANY($3)
             ORDER BY team_id, player_id, game_date DESC, game_id DESC
        ),
        counts AS (
            SELECT team_id, player_id, COUNT(*) AS team_games
              FROM g
             WHERE team_id = ANY($3)
             GROUP BY team_id, player_id
        )
        -- His means over every game of his through that one, any team. Every
        -- aggregate runs in `numeric`, whose addition is exact: over a
        -- season-wide scan Postgres may sum float8 in a different order on
        -- each run (parallel workers), and the last bits that moves are enough
        -- to flip a LightGBM split (#266).
        SELECT l.team_id, l.player_id, c.team_games,
               AVG((g.minutes)::numeric)::float8 AS minutes,
               AVG((g.points)::numeric)::float8 AS points,
               AVG((g.rebounds)::numeric)::float8 AS rebounds,
               AVG((g.assists)::numeric)::float8 AS assists,
               AVG((g.steals)::numeric)::float8 AS steals,
               AVG((g.blocks)::numeric)::float8 AS blocks,
               AVG((g.turnovers)::numeric)::float8 AS turnovers,
               AVG((g.ts_pct)::numeric)::float8 AS ts_pct,
               AVG((g.efg_pct)::numeric)::float8 AS efg_pct,
               AVG((g.game_score)::numeric)::float8 AS game_score,
               AVG((g.ast_pct)::numeric)::float8 AS ast_pct,
               AVG((g.tov_pct)::numeric)::float8 AS tov_pct,
               AVG((g.stl_pct)::numeric)::float8 AS stl_pct,
               AVG((g.blk_pct)::numeric)::float8 AS blk_pct,
               AVG((g.ortg)::numeric)::float8 AS ortg,
               AVG((g.usage)::numeric)::float8 AS usage,
               (SUM((g.minutes * g.opp_em)::numeric) / NULLIF(SUM(g.minutes::numeric), 0))::float8
                   AS player_sos,
               l.rolling_ppg, l.rolling_game_score, l.rolling_ts_pct
          FROM last l
          JOIN counts c USING (team_id, player_id)
          JOIN g ON g.player_id = l.player_id
                AND (g.game_date, g.game_id) <= (l.last_date, l.last_game)
         GROUP BY l.team_id, l.player_id, c.team_games,
                  l.rolling_ppg, l.rolling_game_score, l.rolling_ts_pct
         ORDER BY l.team_id, l.player_id
        "#,
    )
    .bind(season)
    .bind(as_of)
    .bind(teams)
    .bind(&opp_ids)
    .bind(&opp_em)
    .fetch_all(pool)
    .await?;

    let mut by_team: HashMap<Uuid, Vec<PlayerThrough>> = HashMap::new();
    for row in rows {
        by_team.entry(row.team_id).or_default().push(row);
    }
    Ok(teams
        .iter()
        .map(|team| {
            let players = by_team.remove(team).unwrap_or_default();
            (*team, aggregate(&players, campom))
        })
        .collect())
}

/// `weighted_agg` in `compute_cumulative_roster_stats`, over one team's
/// players (already in `player_id` order, so the sums are reproducible).
fn aggregate(players: &[PlayerThrough], campom: &PitByPlayer) -> (RosterAgg, RollingForm) {
    let qualified: Vec<(&PlayerThrough, f64)> = players
        .iter()
        .filter_map(|p| {
            let minutes = p.minutes?;
            (p.team_games >= MIN_GAMES && minutes >= MIN_MINUTES)
                .then_some((p, minutes * p.team_games as f64))
        })
        .collect();
    let total_w: f64 = qualified.iter().map(|(_, w)| w).sum();
    if qualified.is_empty() || total_w == 0.0 {
        let empty = RosterAgg {
            roster_size: Some(0),
            ..RosterAgg::default()
        };
        return (empty, RollingForm::empty());
    }

    // `fillna(0)` then weight: a missing value counts as 0 at full weight.
    let w_mean = |f: &dyn Fn(&PlayerThrough) -> Option<f64>| -> Option<f64> {
        Some(
            qualified
                .iter()
                .map(|(p, w)| f(p).unwrap_or(0.0) * w)
                .sum::<f64>()
                / total_w,
        )
    };
    let cam = |p: &PlayerThrough| campom.get(&p.player_id);
    // The rolling columns skip players without one, in numerator and weight.
    let w_valid = |f: &dyn Fn(&PlayerThrough) -> Option<f64>| -> Option<f64> {
        let (num, den) = qualified
            .iter()
            .filter_map(|(p, w)| f(p).map(|v| (v * w, *w)))
            .fold((0.0, 0.0), |(n, d), (vw, w)| (n + vw, d + w));
        (den > 0.0).then(|| num / den)
    };

    // Highest weight; the first on a tie, as `idxmax` takes it.
    let star = qualified
        .iter()
        .fold(None::<(&PlayerThrough, f64)>, |best, &(p, w)| match best {
            Some((_, bw)) if bw >= w => best,
            _ => Some((p, w)),
        })
        .map(|(p, _)| p)
        .expect("non-empty");

    // Sample standard deviation of the qualified players' minutes, as
    // pandas' `std()`; undefined for one player.
    let n = qualified.len() as f64;
    let mean_min = qualified
        .iter()
        .map(|(p, _)| p.minutes.unwrap_or(0.0))
        .sum::<f64>()
        / n;
    let minutes_stddev = (qualified.len() > 1).then(|| {
        (qualified
            .iter()
            .map(|(p, _)| (p.minutes.unwrap_or(0.0) - mean_min).powi(2))
            .sum::<f64>()
            / (n - 1.0))
            .sqrt()
    });

    let roster = RosterAgg {
        roster_size: Some(qualified.len() as i64),
        w_ppg: w_mean(&|p| p.points),
        w_rpg: w_mean(&|p| p.rebounds),
        w_apg: w_mean(&|p| p.assists),
        w_spg: w_mean(&|p| p.steals),
        w_bpg: w_mean(&|p| p.blocks),
        w_topg: w_mean(&|p| p.turnovers),
        w_ts_pct: w_mean(&|p| p.ts_pct),
        w_efg_pct: w_mean(&|p| p.efg_pct),
        w_usage: w_mean(&|p| p.usage),
        w_player_sos: w_mean(&|p| p.player_sos),
        w_ortg: w_mean(&|p| p.ortg),
        w_ast_pct: w_mean(&|p| p.ast_pct),
        w_tov_pct: w_mean(&|p| p.tov_pct),
        w_stl_pct: w_mean(&|p| p.stl_pct),
        w_blk_pct: w_mean(&|p| p.blk_pct),
        w_gbpm: w_mean(&|p| cam(p).map(|c| c.cam_gbpm_v3_no_sos)),
        w_ogbpm: w_mean(&|p| cam(p).map(|c| c.ogbpm)),
        w_dgbpm: w_mean(&|p| cam(p).map(|c| c.dgbpm)),
        star_ppg: star.points,
        star_gbpm: cam(star).map(|c| c.cam_gbpm_v3_no_sos),
        star_ogbpm: cam(star).map(|c| c.ogbpm),
        star_dgbpm: cam(star).map(|c| c.dgbpm),
        star_ortg: star.ortg,
        minutes_stddev,
    };
    let form = RollingForm {
        w_rolling_gs: w_valid(&|p| p.rolling_game_score),
        w_rolling_ts: w_valid(&|p| p.rolling_ts_pct),
        // Rolling minus the player's own mean through the same game.
        w_ppg_trend: w_valid(&|p| Some(p.rolling_ppg? - p.points?)),
        w_gs_trend: w_valid(&|p| Some(p.rolling_game_score? - p.game_score?)),
    };
    (roster, form)
}
