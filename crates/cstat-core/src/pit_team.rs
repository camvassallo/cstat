//! A team's state as of a cutoff date: strength, record and four factors.
//!
//! The point-in-time feature path reads team stats from `team_season_stats`,
//! which hold how the season ended. For a past game that leaks: end-of-season
//! Elo and adjusted efficiency alone took a walk-forward model from about 54%
//! to 57% against the spread (#274).
//!
//! Record and four factors do not leak measurably, but they are a train/serve
//! skew: the model was trained on each team's pre-game values, and feeding it
//! whole-season ones (together with the roster aggregates, see `pit_roster`)
//! cost 0.12 MAE and about 2 ATS points on 2022-2026, 0.19 MAE in
//! November-December (`training/experiments/experiment_pit_remaining_leak.py`).
//! So they come from the box rows through the cutoff too ([`PitBox`]).
//!
//! Tempo is the exception on the totals side. `sum_adj_tempo` is trained on
//! each team's pre-game possessions per game, and November is played faster
//! than March: scoring a past game with the season's final tempo read the two
//! teams about 1.5 possessions slow together and pulled stored projected totals
//! 2.5 points low (2025, walk-forward: -2.5 with the final tempo, +0.3 with
//! this).
//!
//! Mirrors the pre-game values in `training/features.py`: Elo from NatStat's
//! per-game log, adjusted efficiency from a solve over the games played so far,
//! tempo as `cum_tempo` (the team's own possessions per game, floored at 1),
//! and record and four factors as `compute_cumulative_team_stats` builds them.

use chrono::NaiveDate;
use sqlx::PgPool;
use std::collections::HashMap;
use uuid::Uuid;

use crate::compute::{RatingAsOf, adjusted_ratings_as_of};

/// Every team's strength through one cutoff.
#[derive(Debug, Clone, Default)]
pub struct PitTeams {
    pub ratings: HashMap<Uuid, RatingAsOf>,
    pub league_avg: f64,
    pub elo: HashMap<Uuid, f64>,
    /// Possessions per game through the cutoff, from the team's own box rows.
    pub tempo: HashMap<Uuid, f64>,
    /// Record and four factors through the cutoff. A team with no game yet has
    /// no entry.
    pub box_stats: HashMap<Uuid, PitBox>,
}

/// One team's record and four factors through a cutoff, defined exactly as
/// `training/features.py::compute_cumulative_team_stats` defines them: each
/// four factor is the mean of the per-game rates, not the rate of the totals,
/// and a game whose rate is undefined (no FGA, no rebounds, no opponent row)
/// drops out of that one mean, as `expanding().mean()` skips NaN.
#[derive(Debug, Clone, Default, sqlx::FromRow)]
pub struct PitBox {
    pub team_id: Uuid,
    pub wins: i64,
    /// Every game not won, a NULL result included (`win.fillna(False)`).
    pub losses: i64,
    pub effective_fg_pct: Option<f64>,
    pub turnover_pct: Option<f64>,
    pub off_rebound_pct: Option<f64>,
    pub ft_rate: Option<f64>,
    pub opp_effective_fg_pct: Option<f64>,
    pub opp_turnover_pct: Option<f64>,
    /// `1 − opponent's off_rebound_pct`, per game.
    pub def_rebound_pct: Option<f64>,
    pub opp_ft_rate: Option<f64>,
    /// Mean of `points − opponent points`, a missing opponent row counting 0.
    pub point_diff: Option<f64>,
    /// `pf^11.5 / (pf^11.5 + pa^11.5)` on summed points.
    pub pythag_win_pct: Option<f64>,
    /// **The win rate over every game, not road games.** That is what the
    /// model was trained on: `compute_cumulative_team_stats` takes
    /// `~is_home.fillna(True)` on an object column (it holds NULLs), where `~`
    /// is bitwise NOT on Python booleans, `~True` is −2, and every game counts
    /// as a road game. Training's `cum_road_win_pct` equals `cum_win_pct` on
    /// every row of the 2015-2027 frame. Serving the real road rate would be a
    /// train/serve skew; fixing it belongs in `features.py` with a retrain.
    /// `None` before the first game.
    pub road_win_pct: Option<f64>,
}

impl PitTeams {
    /// Each rated team's adjusted efficiency margin at the cutoff, for player
    /// SOS (`pit_roster`). An unrated team is absent and counts 0 there, as an
    /// opponent missing from training's snapshot does.
    pub fn margins(&self) -> HashMap<Uuid, f64> {
        self.ratings
            .iter()
            .map(|(id, r)| (*id, r.adj_offense - r.adj_defense))
            .collect()
    }
}

/// Training's `cum_*` team columns through `as_of`, for every team.
///
/// The box rows are the ones `load_team_game_stats` keeps (points and FGA
/// present); each row is joined to its opponent's row in the same game for the
/// defensive factors.
async fn fetch_box_stats(
    pool: &PgPool,
    season: i32,
    as_of: NaiveDate,
) -> Result<Vec<PitBox>, sqlx::Error> {
    sqlx::query_as(
        "WITH t AS (
             SELECT team_id, game_id, opponent_id, win,
                    points::float8 AS points,
                    (fgm + 0.5 * tpm)::float8 / NULLIF(fga, 0) AS efg,
                    -- GREATEST skips NULLs, where pandas' clip keeps NaN.
                    turnovers::float8 / CASE
                        WHEN fga - off_rebounds + turnovers + 0.44 * fta IS NOT NULL
                        THEN GREATEST(fga - off_rebounds + turnovers + 0.44 * fta, 1)
                    END AS tov,
                    off_rebounds::float8 / NULLIF(total_rebounds, 0) AS orb,
                    fta::float8 / NULLIF(fga, 0) AS ftr
               FROM team_game_stats
              WHERE season = $1 AND game_date <= $2
                AND points IS NOT NULL AND fga IS NOT NULL
         ),
         g AS (
             SELECT t.*, o.efg AS opp_efg, o.tov AS opp_tov, o.ftr AS opp_ftr,
                    1.0 - o.orb AS def_reb, COALESCE(o.points, 0) AS opp_points
               FROM t
               LEFT JOIN t o ON o.team_id = t.opponent_id AND o.game_id = t.game_id
         )
         -- `numeric` means, whose addition is exact, so the result does not
         -- depend on the order Postgres sums the rows in (see `pit_roster`).
         SELECT team_id,
                COUNT(*) FILTER (WHERE win IS TRUE) AS wins,
                COUNT(*) FILTER (WHERE win IS NOT TRUE) AS losses,
                AVG((efg)::numeric)::float8 AS effective_fg_pct,
                AVG((tov)::numeric)::float8 AS turnover_pct,
                AVG((orb)::numeric)::float8 AS off_rebound_pct,
                AVG((ftr)::numeric)::float8 AS ft_rate,
                AVG((opp_efg)::numeric)::float8 AS opp_effective_fg_pct,
                AVG((opp_tov)::numeric)::float8 AS opp_turnover_pct,
                AVG((def_reb)::numeric)::float8 AS def_rebound_pct,
                AVG((opp_ftr)::numeric)::float8 AS opp_ft_rate,
                AVG((points - opp_points)::numeric)::float8 AS point_diff,
                CASE WHEN SUM(points) + SUM(opp_points) > 0 THEN
                    power(SUM(points), 11.5)
                        / (power(SUM(points), 11.5) + power(SUM(opp_points), 11.5))
                END AS pythag_win_pct,
                -- Every game, as training computes it (see the field).
                (COUNT(*) FILTER (WHERE win IS TRUE))::float8 / NULLIF(COUNT(*), 0)
                    AS road_win_pct
           FROM g
          GROUP BY team_id",
    )
    .bind(season)
    .bind(as_of)
    .fetch_all(pool)
    .await
}

/// Build the cutoff's state. Elo is each team's latest rating on or before
/// `as_of`, which carries in from an earlier season before its first game. The
/// season bound matters: the feed has mis-dated rows, and one from a later
/// season must not pass for history.
pub async fn compute_pit_teams(
    pool: &PgPool,
    season: i32,
    as_of: NaiveDate,
) -> Result<PitTeams, sqlx::Error> {
    let (ratings, league_avg) = adjusted_ratings_as_of(pool, season, as_of).await?;
    let elo: Vec<(Uuid, f64)> = sqlx::query_as(
        "SELECT t.id, latest.elo_after
           FROM teams t
           CROSS JOIN LATERAL (
               SELECT e.elo_after
                 FROM team_elo_games e
                WHERE e.team_code = t.natstat_id AND e.season <= $1 AND e.game_date <= $2
                ORDER BY e.game_date DESC, e.season DESC, e.season_games DESC NULLS LAST
                LIMIT 1
           ) latest
          WHERE t.season = $1",
    )
    .bind(season)
    .bind(as_of)
    .fetch_all(pool)
    .await?;
    // Every box row counts, a non-D1 opponent included, exactly as
    // `compute_cumulative_team_stats` averages them. A row missing a column
    // is skipped there (NaN) and here (NULL).
    let tempo: Vec<(Uuid, f64)> = sqlx::query_as(
        "SELECT team_id,
                AVG((GREATEST(fga - off_rebounds + turnovers + 0.44 * fta, 1))::numeric)::float8
           FROM team_game_stats
          WHERE season = $1 AND game_date <= $2
            AND fga IS NOT NULL AND off_rebounds IS NOT NULL
            AND turnovers IS NOT NULL AND fta IS NOT NULL
          GROUP BY team_id",
    )
    .bind(season)
    .bind(as_of)
    .fetch_all(pool)
    .await?;
    let box_stats = fetch_box_stats(pool, season, as_of).await?;
    Ok(PitTeams {
        ratings,
        league_avg,
        elo: elo.into_iter().collect(),
        tempo: tempo.into_iter().collect(),
        box_stats: box_stats.into_iter().map(|b| (b.team_id, b)).collect(),
    })
}
