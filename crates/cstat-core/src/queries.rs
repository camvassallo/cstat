use chrono::{NaiveDate, NaiveTime};
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, PgPool, types::JsonValue};
use std::collections::HashMap;
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Sort enums (prevent SQL injection by mapping to column names)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamSortField {
    #[default]
    AdjEfficiencyMargin,
    AdjOffense,
    AdjDefense,
    AdjTempo,
    Sos,
    Elo,
    Wins,
    PointDiff,
}

impl TeamSortField {
    pub fn column(&self) -> &'static str {
        match self {
            Self::AdjEfficiencyMargin => "tr.adj_efficiency_margin",
            Self::AdjOffense => "tr.adj_offense",
            Self::AdjDefense => "tr.adj_defense",
            Self::AdjTempo => "tss.adj_tempo",
            Self::Sos => "tr.sos",
            Self::Elo => "tss.elo_rating",
            Self::Wins => "tss.wins",
            Self::PointDiff => "tss.point_diff",
        }
    }

    /// Defense is lower-is-better; flip the default sort for it.
    pub fn default_desc(&self) -> bool {
        !matches!(self, Self::AdjDefense)
    }
}

/// A stored team rating as the site shows it, for one of `adj_offense`,
/// `adj_defense` or `adj_efficiency_margin` on the `team_season_stats` row
/// aliased `alias`.
///
/// The blended column, or the raw one for a season computed before the blended
/// columns existed. The raw column counts only for a rated team: one whose
/// games were all against non-Division I opponents never enters the solve, so
/// its `adj_offense` / `adj_defense` are still the unadjusted points per 100
/// `compute_team_season_stats` seeds. A 120-61 opener read as a 155.8 offense
/// beside a projected margin, and 20 such teams outranked the best offenses.
fn stored_rating(alias: &str, col: &str) -> String {
    format!(
        "COALESCE({alias}.blended_{col}, \
         CASE WHEN {alias}.adj_efficiency_margin IS NOT NULL THEN {alias}.{col} END)"
    )
}

/// `team_ratings`, the one rating each team has on the site, as a CTE body for
/// a season given as a SQL expression. Anything that shows a team's rating,
/// rank or schedule strength reads it, so the rankings board, the team page and
/// every other surface cannot disagree.
///
/// This is the opponent-adjusted solve with the preseason projection as a prior
/// worth `compute::PRESEASON_PRIOR_GAMES` games. Results alone rank single-game
/// margins the morning after opening night, and the blend predicts the next
/// game better at every point of the season. The raw columns stay in
/// `team_season_stats` for what was trained on them (the game model, CamPom and
/// SOS inputs) and for grading a projection against what happened. They are not
/// a rating to show anyone.
///
/// Once a season has been computed, `compute_adjusted_efficiency` has written a
/// blended rating for every Division I team, played or not. Before that, a team
/// with a preseason projection is listed at the projection (weight 1.0, the
/// limit of `K / (K + 0)`), so a season about to tip off has a board: a team
/// with no games is exactly its projection under the blend, so listing it there
/// is the blend's own answer, not a placeholder. That margin is split around
/// the league average (`lg.avg_o`) by the team's own profile, as the
/// compute-side prior is (`compute::RatingPrior::tilt`), or evenly while it has
/// no stored halves.
pub fn team_ratings_cte(season: &str) -> String {
    const TILT: &str = "COALESCE(((tpp.projected_adj_o::float8 - lg.prev_o) \
                        + (tpp.projected_adj_d::float8 - lg.prev_d)) / 2.0, 0.0)";
    let rating = |col: &str, prior: String| {
        let stored = stored_rating("tss", col);
        format!("COALESCE({stored}, ROUND(({prior})::numeric, 1)::float8)")
    };
    let off = rating(
        "adj_offense",
        format!("lg.avg_o + tpp.projected_adj_em::float8 / 2.0 + {TILT}"),
    );
    let def = rating(
        "adj_defense",
        format!("lg.avg_o - tpp.projected_adj_em::float8 / 2.0 + {TILT}"),
    );
    let em = rating(
        "adj_efficiency_margin",
        "tpp.projected_adj_em::float8".to_string(),
    );
    // League average adjusted offense for the prior's O/D split: this season's
    // once enough teams are RATED to mean something (an unrated team's
    // `adj_offense` is raw points per 100, on a different scale), last season's
    // before that (the average over the first two rated teams is their own
    // scoring, not the league's), and 100 if neither. `prev_*` are the means
    // the stored halves deviate from.
    //
    // The rank breaks ties on team id so every surface reads the same number.
    format!(
        r#"team_ratings_unranked AS (
            SELECT
                t.id AS team_id,
                {off} AS adj_offense,
                {def} AS adj_defense,
                {em} AS adj_efficiency_margin,
                COALESCE(tss.blended_sos, tss.sos) AS sos,
                COALESCE(tss.blended_sos_rank, tss.sos_rank) AS sos_rank
            FROM teams t
            LEFT JOIN team_season_stats tss ON tss.team_id = t.id AND tss.season = t.season
            LEFT JOIN team_preseason_projection tpp
                   ON tpp.team_id = t.id AND tpp.season = t.season
            CROSS JOIN (
                SELECT COALESCE(
                    (SELECT avg(adj_offense) FROM team_season_stats
                      WHERE season = {season} AND adj_efficiency_margin IS NOT NULL
                     HAVING count(*) >= 100),
                    (SELECT avg(adj_offense) FROM team_season_stats
                      WHERE season = {season} - 1 AND adj_offense IS NOT NULL),
                    100.0
                ) AS avg_o, prev.o AS prev_o, prev.d AS prev_d
                FROM (
                    SELECT avg(adj_offense) AS o, avg(adj_defense) AS d
                      FROM team_season_stats
                     WHERE season = {season} - 1
                       AND adj_offense IS NOT NULL AND adj_defense IS NOT NULL
                ) prev
            ) lg
            WHERE t.season = {season}
        ), team_ratings AS (
            SELECT u.*,
                   CASE WHEN u.adj_efficiency_margin IS NOT NULL THEN
                       ROW_NUMBER() OVER (
                           ORDER BY u.adj_efficiency_margin DESC NULLS LAST, u.team_id
                       )
                   END AS adj_efficiency_margin_rank
            FROM team_ratings_unranked u
        )"#
    )
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlayerSortField {
    #[default]
    Campom,
    Ppg,
    Rpg,
    Apg,
    Spg,
    Bpg,
    Topg,
    OffensiveRating,
    DefensiveRating,
    NetRating,
    MinutesPerGame,
    EffectiveFgPct,
    TrueShootingPct,
    UsageRate,
    GamesPlayed,
    AstPct,
    TovPct,
    OrbPct,
    DrbPct,
    StlPct,
    BlkPct,
    FtRate,
}

impl PlayerSortField {
    pub fn column(&self) -> &'static str {
        match self {
            Self::Campom => "COALESCE(tps.cam_rating, tps.cam_gbpm_v3_psos, pss.projected_cam)",
            Self::Ppg => "pss.ppg",
            Self::Rpg => "pss.rpg",
            Self::Apg => "pss.apg",
            Self::Spg => "pss.spg",
            Self::Bpg => "pss.bpg",
            Self::Topg => "pss.topg",
            Self::OffensiveRating => "pss.offensive_rating",
            Self::DefensiveRating => "pss.defensive_rating",
            Self::NetRating => "pss.net_rating",
            Self::MinutesPerGame => "pss.minutes_per_game",
            Self::EffectiveFgPct => "pss.effective_fg_pct",
            Self::TrueShootingPct => "pss.true_shooting_pct",
            Self::UsageRate => "pss.usage_rate",
            Self::GamesPlayed => "pss.games_played",
            Self::AstPct => "pss.ast_pct",
            Self::TovPct => "pss.tov_pct",
            Self::OrbPct => "pss.orb_pct",
            Self::DrbPct => "pss.drb_pct",
            Self::StlPct => "pss.stl_pct",
            Self::BlkPct => "pss.blk_pct",
            Self::FtRate => "pss.ft_rate",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortOrder {
    Asc,
    #[default]
    Desc,
}

impl SortOrder {
    pub fn sql(&self) -> &'static str {
        match self {
            Self::Asc => "ASC",
            Self::Desc => "DESC",
        }
    }
}

// ---------------------------------------------------------------------------
// Response types
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, FromRow)]
pub struct TeamRanking {
    pub rank: i64,
    pub team_id: Uuid,
    pub name: String,
    pub conference: Option<String>,
    pub wins: i32,
    pub losses: i32,
    pub adj_offense: Option<f64>,
    pub adj_offense_rank: Option<i64>,
    pub adj_defense: Option<f64>,
    pub adj_defense_rank: Option<i64>,
    pub adj_efficiency_margin: Option<f64>,
    pub adj_tempo: Option<f64>,
    pub adj_tempo_rank: Option<i64>,
    pub sos: Option<f64>,
    pub sos_rank: Option<i32>,
    pub elo_rating: Option<f64>,
    pub elo_rank: Option<i32>,
    pub point_diff: Option<f64>,
    pub pythag_win_pct: Option<f64>,
    pub road_win_pct: Option<f64>,
    // Four factors (offense)
    pub effective_fg_pct: Option<f64>,
    pub effective_fg_pct_rank: Option<i64>,
    pub turnover_pct: Option<f64>,
    pub turnover_pct_rank: Option<i64>,
    pub off_rebound_pct: Option<f64>,
    pub off_rebound_pct_rank: Option<i64>,
    pub ft_rate: Option<f64>,
    pub ft_rate_rank: Option<i64>,
    // Four factors (defense)
    pub opp_effective_fg_pct: Option<f64>,
    pub opp_effective_fg_pct_rank: Option<i64>,
    pub opp_turnover_pct: Option<f64>,
    pub opp_turnover_pct_rank: Option<i64>,
    pub def_rebound_pct: Option<f64>,
    pub def_rebound_pct_rank: Option<i64>,
    pub opp_ft_rate: Option<f64>,
    pub opp_ft_rate_rank: Option<i64>,
}

#[derive(Debug, Serialize, FromRow)]
pub struct TeamProfile {
    pub id: Uuid,
    pub name: String,
    pub short_name: Option<String>,
    pub conference: Option<String>,
    pub division: Option<String>,
    pub season: i32,
    // Season stats
    pub wins: Option<i32>,
    pub losses: Option<i32>,
    pub adj_offense: Option<f64>,
    pub adj_offense_rank: Option<i64>,
    pub adj_defense: Option<f64>,
    pub adj_defense_rank: Option<i64>,
    pub adj_efficiency_margin: Option<f64>,
    pub adj_efficiency_margin_rank: Option<i64>,
    pub adj_tempo: Option<f64>,
    pub adj_tempo_rank: Option<i64>,
    pub sos: Option<f64>,
    pub sos_rank: Option<i32>,
    pub elo_rating: Option<f64>,
    pub elo_rank: Option<i32>,
    pub point_diff: Option<f64>,
    pub pythag_win_pct: Option<f64>,
    pub road_win_pct: Option<f64>,
    pub effective_fg_pct: Option<f64>,
    pub effective_fg_pct_rank: Option<i64>,
    pub turnover_pct: Option<f64>,
    pub turnover_pct_rank: Option<i64>,
    pub off_rebound_pct: Option<f64>,
    pub off_rebound_pct_rank: Option<i64>,
    pub ft_rate: Option<f64>,
    pub ft_rate_rank: Option<i64>,
    pub opp_effective_fg_pct: Option<f64>,
    pub opp_effective_fg_pct_rank: Option<i64>,
    pub opp_turnover_pct: Option<f64>,
    pub opp_turnover_pct_rank: Option<i64>,
    pub def_rebound_pct: Option<f64>,
    pub def_rebound_pct_rank: Option<i64>,
    pub opp_ft_rate: Option<f64>,
    pub opp_ft_rate_rank: Option<i64>,
}

#[derive(Debug, Serialize, FromRow)]
pub struct ScheduleEntry {
    pub game_id: Uuid,
    pub game_date: NaiveDate,
    pub opponent_id: Option<Uuid>,
    pub opponent_name: Option<String>,
    pub is_home: Option<bool>,
    pub is_neutral: Option<bool>,
    pub team_score: Option<i32>,
    pub opponent_score: Option<i32>,
    pub is_conference: Option<bool>,
    pub is_postseason: Option<bool>,
    /// Predicted margin **from the requested team's perspective** (positive =
    /// requested team favored). Populated by the API layer for every game on
    /// the schedule. Upcoming games get the current-state pre-game forecast
    /// from the end-of-season model bundle; completed games get the number
    /// frozen before tipoff, or for a game from before the freeze existed a
    /// point-in-time projection from the `pit` bundle with `as_of_date =
    /// game_date − 1`. Read `is_pre_game_projection` below, not your own copy
    /// of the "played" predicate, when deciding how to frame the cell.
    #[sqlx(default)]
    pub projected_margin: Option<f64>,
    /// Probability the requested team wins, derived from `projected_margin`.
    #[sqlx(default)]
    pub projected_win_prob: Option<f64>,
    /// Projected score for the *requested team*. Integer; rounded so
    /// `projected_score_team + projected_score_opp == round(predicted_total)`.
    #[sqlx(default)]
    pub projected_score_team: Option<i32>,
    /// Projected score for the opponent.
    #[sqlx(default)]
    pub projected_score_opp: Option<i32>,
    /// True iff the projection above is a completed game's pre-game number:
    /// frozen before tipoff, the preseason projection of a debut, or a
    /// point-in-time reprojection (`as_of_date = game_date − 1`), which rebuilds
    /// CamPom and team strength from pre-game state and reads the remaining
    /// features as season aggregates (issue #274). Mirrors the server-side rule for
    /// "this game is in the past" so the frontend doesn't have to derive
    /// its own predicate from `team_score` / `opponent_score` and
    /// produce a copy that drifts. Set by the API layer alongside the
    /// projection itself; serialized to JSON so the URL builders and
    /// chip-tinting paths can read it directly.
    #[sqlx(default)]
    pub is_pre_game_projection: bool,
}

#[derive(Debug, Serialize, FromRow)]
pub struct RosterEntry {
    pub player_id: Uuid,
    pub name: String,
    pub position: Option<String>,
    pub class_year: Option<String>,
    pub height_inches: Option<i32>,
    pub jersey_number: Option<String>,
    pub games_played: i32,
    pub minutes_per_game: Option<f64>,
    pub ppg: Option<f64>,
    pub rpg: Option<f64>,
    pub apg: Option<f64>,
    pub spg: Option<f64>,
    pub bpg: Option<f64>,
    pub topg: Option<f64>,
    pub fg_pct: Option<f64>,
    pub tp_pct: Option<f64>,
    pub ft_pct: Option<f64>,
    pub effective_fg_pct: Option<f64>,
    pub true_shooting_pct: Option<f64>,
    pub usage_rate: Option<f64>,
    pub ast_pct: Option<f64>,
    pub tov_pct: Option<f64>,
    pub orb_pct: Option<f64>,
    pub drb_pct: Option<f64>,
    pub stl_pct: Option<f64>,
    pub blk_pct: Option<f64>,
    pub gbpm: Option<f64>,
    pub campom: Option<f64>,
    /// Share of `campom` that is still the preseason projection, 0..1. NULL
    /// when it is all the stat (`compute::compute_cam_rating`).
    pub campom_prior_weight: Option<f64>,
    pub campom_pct: Option<f64>,
    /// O/D decomposition (±30 sanity envelope — see TorkvikStatsRow docs).
    pub campom_o: Option<f64>,
    pub campom_d: Option<f64>,
    pub ppg_pct: Option<f64>,
    pub rpg_pct: Option<f64>,
    pub apg_pct: Option<f64>,
    pub spg_pct: Option<f64>,
    pub bpg_pct: Option<f64>,
    pub topg_pct: Option<f64>,
    pub true_shooting_pct_pct: Option<f64>,
    pub usage_rate_pct: Option<f64>,
    pub ast_pct_pct: Option<f64>,
    pub tov_pct_pct: Option<f64>,
    pub orb_pct_pct: Option<f64>,
    pub drb_pct_pct: Option<f64>,
    pub stl_pct_pct: Option<f64>,
    pub blk_pct_pct: Option<f64>,
    pub primary_class: Option<String>,
    pub secondary_class: Option<String>,
    /// Cold-start: TRUE when the archetype is a prior-season seed (player under
    /// this season's >=10 GP gate); NULL when the player has no archetype row.
    pub provisional: Option<bool>,
    /// The season a provisional label was carried over from; NULL otherwise.
    pub source_season: Option<i32>,
    /// Torvik shot-zone volumes (attempts) — drive the team
    /// aggregate shot diet panel on TeamDetail. `NULL` when the
    /// player has no Torvik row.
    pub rim_attempted: Option<f64>,
    pub mid_attempted: Option<f64>,
    pub tpa: Option<i32>,
    pub fta: Option<i32>,
    pub rim_made: Option<f64>,
    pub mid_made: Option<f64>,
    pub tpm: Option<i32>,
    pub ftm: Option<i32>,
    /// PBP on/off splits (from `player_on_off`): team net rating per 100 poss
    /// with vs without the player, and the on−off swing. NULL for a player with
    /// no PBP-derived on/off row (pre-2012 / not loaded / corrupt-gated season).
    /// `on_off_source` (`onfloor`/`replay`) carries the lineup-accuracy caveat;
    /// `on_off_off_poss` is the off-court possession sample (for a thin-sample
    /// flag on heavy-minute starters).
    pub net_on_off: Option<f64>,
    pub on_net_rtg: Option<f64>,
    pub off_net_rtg: Option<f64>,
    pub on_off_source: Option<String>,
    pub on_off_off_poss: Option<f64>,
    /// RAPM (adjusted on/off) — displayed in the roster's Adv view as
    /// RAPM / RAPM-O / RAPM-D (d = points allowed, lower-better); raw on/off
    /// stays in the row for tooltip context. `rapm_paired_poss` is the fit
    /// sample for the UI's ~250-possession display floor. See
    /// docs/rapm_methodology.md.
    pub rapm_net: Option<f64>,
    pub rapm_o: Option<f64>,
    pub rapm_d: Option<f64>,
    pub rapm_paired_poss: Option<f64>,
}

#[derive(Debug, Serialize, FromRow)]
pub struct PlayerRow {
    pub player_id: Uuid,
    /// Stable per-season NatStat key. Unlike `player_id` (a `gen_random_uuid`
    /// surrogate that is re-minted on any full rebuild and re-COPY'd to prod by
    /// `sync_to_prod.sh`), this comes from NatStat and never regenerates, so
    /// Portle seeds its daily pick on it (issue #181).
    pub natstat_id: String,
    pub name: String,
    pub team_id: Option<Uuid>,
    pub team_name: Option<String>,
    pub conference: Option<String>,
    pub position: Option<String>,
    pub class_year: Option<String>,
    /// Listed height in inches (from `players`). Surfaced for the Mystery
    /// Baller guessing game's Height column; NULL when NatStat has no height.
    pub height_inches: Option<i32>,
    pub season: i32,
    pub games_played: i32,
    pub minutes_per_game: Option<f64>,
    pub ppg: Option<f64>,
    pub rpg: Option<f64>,
    pub apg: Option<f64>,
    pub spg: Option<f64>,
    pub bpg: Option<f64>,
    pub topg: Option<f64>,
    pub fg_pct: Option<f64>,
    pub tp_pct: Option<f64>,
    pub ft_pct: Option<f64>,
    pub effective_fg_pct: Option<f64>,
    pub true_shooting_pct: Option<f64>,
    pub usage_rate: Option<f64>,
    pub offensive_rating: Option<f64>,
    pub defensive_rating: Option<f64>,
    pub net_rating: Option<f64>,
    pub player_sos: Option<f64>,
    pub campom: Option<f64>,
    /// Share of `campom` that is still the preseason projection, 0..1. NULL
    /// when it is all the stat (`compute::compute_cam_rating`).
    pub campom_prior_weight: Option<f64>,
    pub campom_pct: Option<f64>,
    /// O/D decomposition (±30 sanity envelope — see TorkvikStatsRow docs).
    pub campom_o: Option<f64>,
    pub campom_d: Option<f64>,
    // Rate stats — surfaced on the Players tab Rate view.
    pub ast_pct: Option<f64>,
    pub tov_pct: Option<f64>,
    pub orb_pct: Option<f64>,
    pub drb_pct: Option<f64>,
    pub stl_pct: Option<f64>,
    pub blk_pct: Option<f64>,
    pub ft_rate: Option<f64>,
    // Percentiles — drive the red→green gradient on each stat cell.
    pub ppg_pct: Option<f64>,
    pub rpg_pct: Option<f64>,
    pub apg_pct: Option<f64>,
    pub spg_pct: Option<f64>,
    pub bpg_pct: Option<f64>,
    pub topg_pct: Option<f64>,
    pub mpg_pct: Option<f64>,
    pub usage_rate_pct: Option<f64>,
    pub true_shooting_pct_pct: Option<f64>,
    pub ast_pct_pct: Option<f64>,
    pub tov_pct_pct: Option<f64>,
    pub orb_pct_pct: Option<f64>,
    pub drb_pct_pct: Option<f64>,
    pub stl_pct_pct: Option<f64>,
    pub blk_pct_pct: Option<f64>,
    // Archetype — surfaced when the page filters by class.
    pub primary_class: Option<String>,
    pub secondary_class: Option<String>,
    /// Cold-start: TRUE when the archetype is a prior-season seed (player under
    /// this season's >=10 GP gate); NULL when the player has no archetype row.
    pub provisional: Option<bool>,
    /// The season a provisional label was carried over from; NULL otherwise.
    pub source_season: Option<i32>,
    // PBP on/off (from `player_on_off`): team net per 100 poss with vs without
    // the player + the swing. NULL when the player has no PBP-derived row.
    pub net_on_off: Option<f64>,
    pub on_net_rtg: Option<f64>,
    pub off_net_rtg: Option<f64>,
    pub on_off_source: Option<String>,
    pub on_off_off_poss: Option<f64>,
    /// RAPM fields — served but no longer displayed on the Players grid (the
    /// column moved to team-context surfaces: roster Adv view + PlayerDetail
    /// panel); kept in the payload for tooling/future use.
    pub rapm_net: Option<f64>,
    pub rapm_paired_poss: Option<f64>,
}

#[derive(Debug, Serialize, FromRow)]
pub struct PlayerProfile {
    pub id: Uuid,
    pub name: String,
    pub team_id: Option<Uuid>,
    pub team_name: Option<String>,
    pub conference: Option<String>,
    pub position: Option<String>,
    pub class_year: Option<String>,
    pub height_inches: Option<i32>,
    pub weight_lbs: Option<i32>,
    pub jersey_number: Option<String>,
    pub season: i32,
}

#[derive(Debug, Serialize, FromRow)]
pub struct PlayerSeasonStatsRow {
    pub games_played: i32,
    pub games_started: Option<i32>,
    pub minutes_per_game: Option<f64>,
    pub ppg: Option<f64>,
    pub rpg: Option<f64>,
    pub apg: Option<f64>,
    pub spg: Option<f64>,
    pub bpg: Option<f64>,
    pub topg: Option<f64>,
    pub fg_pct: Option<f64>,
    pub tp_pct: Option<f64>,
    pub ft_pct: Option<f64>,
    pub effective_fg_pct: Option<f64>,
    pub true_shooting_pct: Option<f64>,
    pub offensive_rating: Option<f64>,
    pub defensive_rating: Option<f64>,
    pub net_rating: Option<f64>,
    pub usage_rate: Option<f64>,
    pub ast_pct: Option<f64>,
    pub tov_pct: Option<f64>,
    pub orb_pct: Option<f64>,
    pub drb_pct: Option<f64>,
    pub stl_pct: Option<f64>,
    pub blk_pct: Option<f64>,
    pub ft_rate: Option<f64>,
    pub player_sos: Option<f64>,
    /// CAM for a player with no Torvik row yet: his projection, and its halves
    /// (`compute::compute_projected_cam`). NULL once he has one.
    pub projected_cam: Option<f64>,
    pub projected_cam_o: Option<f64>,
    pub projected_cam_d: Option<f64>,
}

#[derive(Debug, Default, Serialize, FromRow)]
pub struct PercentilesRow {
    pub ppg_pct: Option<f64>,
    pub rpg_pct: Option<f64>,
    pub apg_pct: Option<f64>,
    pub spg_pct: Option<f64>,
    pub bpg_pct: Option<f64>,
    pub fg_pct_pct: Option<f64>,
    pub tp_pct_pct: Option<f64>,
    pub ft_pct_pct: Option<f64>,
    pub effective_fg_pct_pct: Option<f64>,
    pub true_shooting_pct_pct: Option<f64>,
    pub usage_rate_pct: Option<f64>,
    pub offensive_rating_pct: Option<f64>,
    pub defensive_rating_pct: Option<f64>,
    pub player_sos_pct: Option<f64>,
    pub ast_pct_pct: Option<f64>,
    pub tov_pct_pct: Option<f64>,
    pub mpg_pct: Option<f64>,
    pub topg_pct: Option<f64>,
    pub orb_pct_pct: Option<f64>,
    pub drb_pct_pct: Option<f64>,
    pub stl_pct_pct: Option<f64>,
    pub blk_pct_pct: Option<f64>,
    pub ft_rate_pct: Option<f64>,
}

#[derive(Debug, Serialize, FromRow)]
pub struct GameLogEntry {
    pub game_id: Uuid,
    pub game_date: NaiveDate,
    pub opponent_id: Option<Uuid>,
    pub opponent_name: Option<String>,
    pub is_home: Option<bool>,
    pub minutes: Option<f64>,
    pub points: Option<i32>,
    pub fgm: Option<i32>,
    pub fga: Option<i32>,
    pub fg_pct: Option<f64>,
    pub tpm: Option<i32>,
    pub tpa: Option<i32>,
    pub tp_pct: Option<f64>,
    pub ftm: Option<i32>,
    pub fta: Option<i32>,
    pub ft_pct: Option<f64>,
    pub total_rebounds: Option<i32>,
    pub assists: Option<i32>,
    pub steals: Option<i32>,
    pub blocks: Option<i32>,
    pub turnovers: Option<i32>,
    pub game_score: Option<f64>,
    pub rolling_ppg: Option<f64>,
    pub rolling_game_score: Option<f64>,
    pub rolling_ts_pct: Option<f64>,
}

#[derive(Debug, Serialize, FromRow)]
pub struct GameResult {
    pub game_id: Uuid,
    pub game_date: NaiveDate,
    pub season: i32,
    pub home_team_id: Option<Uuid>,
    pub home_team_name: Option<String>,
    pub away_team_id: Option<Uuid>,
    pub away_team_name: Option<String>,
    pub home_score: Option<i32>,
    pub away_score: Option<i32>,
    pub is_neutral_site: bool,
    pub is_conference: Option<bool>,
    pub is_postseason: Option<bool>,
}

// ---------------------------------------------------------------------------
// Team queries
// ---------------------------------------------------------------------------

pub async fn get_team_rankings(
    pool: &PgPool,
    season: i32,
    sort: TeamSortField,
    order: Option<SortOrder>,
) -> Result<Vec<TeamRanking>, sqlx::Error> {
    let order = order.unwrap_or_else(|| {
        if sort.default_desc() {
            SortOrder::Desc
        } else {
            SortOrder::Asc
        }
    });

    let ratings = team_ratings_cte("$1");
    let query = format!(
        r#"
        WITH {ratings}
        SELECT
            tr.adj_efficiency_margin_rank AS rank,
            t.id AS team_id,
            COALESCE(t.short_name, t.name) AS name,
            t.conference,
            COALESCE(tss.wins, 0) AS wins,
            COALESCE(tss.losses, 0) AS losses,
            tr.adj_offense,
            RANK() OVER (ORDER BY tr.adj_offense DESC NULLS LAST) AS adj_offense_rank,
            tr.adj_defense,
            RANK() OVER (ORDER BY tr.adj_defense ASC NULLS LAST) AS adj_defense_rank,
            tr.adj_efficiency_margin,
            tss.adj_tempo,
            RANK() OVER (ORDER BY tss.adj_tempo DESC NULLS LAST) AS adj_tempo_rank,
            tr.sos,
            tr.sos_rank,
            tss.elo_rating,
            tss.elo_rank,
            tss.point_diff,
            tss.pythag_win_pct,
            tss.road_win_pct,
            tss.effective_fg_pct,
            RANK() OVER (ORDER BY tss.effective_fg_pct DESC NULLS LAST) AS effective_fg_pct_rank,
            tss.turnover_pct,
            RANK() OVER (ORDER BY tss.turnover_pct ASC NULLS LAST) AS turnover_pct_rank,
            tss.off_rebound_pct,
            RANK() OVER (ORDER BY tss.off_rebound_pct DESC NULLS LAST) AS off_rebound_pct_rank,
            tss.ft_rate,
            RANK() OVER (ORDER BY tss.ft_rate DESC NULLS LAST) AS ft_rate_rank,
            tss.opp_effective_fg_pct,
            RANK() OVER (ORDER BY tss.opp_effective_fg_pct ASC NULLS LAST) AS opp_effective_fg_pct_rank,
            tss.opp_turnover_pct,
            RANK() OVER (ORDER BY tss.opp_turnover_pct DESC NULLS LAST) AS opp_turnover_pct_rank,
            tss.def_rebound_pct,
            RANK() OVER (ORDER BY tss.def_rebound_pct DESC NULLS LAST) AS def_rebound_pct_rank,
            tss.opp_ft_rate,
            RANK() OVER (ORDER BY tss.opp_ft_rate ASC NULLS LAST) AS opp_ft_rate_rank
        FROM teams t
        JOIN team_ratings tr ON tr.team_id = t.id
        LEFT JOIN team_season_stats tss ON tss.team_id = t.id AND tss.season = t.season
        WHERE t.season = $1
          AND tr.adj_efficiency_margin IS NOT NULL
        ORDER BY {sort_col} {dir} NULLS LAST, tr.adj_efficiency_margin_rank
        "#,
        sort_col = sort.column(),
        dir = order.sql(),
    );

    sqlx::query_as::<_, TeamRanking>(&query)
        .bind(season)
        .fetch_all(pool)
        .await
}

/// Map a season-scoped team UUID to the equivalent UUID for `season`, joining
/// on the cross-season `natstat_id`. When `team_id` already belongs to
/// `season` the join finds itself, so this is a safe no-op for the matching
/// case. Returns `None` if `team_id` doesn't exist or no team carries the
/// same `natstat_id` in the requested season.
pub async fn resolve_team_id_for_season(
    pool: &PgPool,
    team_id: Uuid,
    season: i32,
) -> Result<Option<Uuid>, sqlx::Error> {
    let row: Option<(Uuid,)> = sqlx::query_as(
        r#"
        SELECT t2.id
        FROM teams t1
        JOIN teams t2 ON t2.natstat_id = t1.natstat_id AND t2.season = $2
        WHERE t1.id = $1
        "#,
    )
    .bind(team_id)
    .bind(season)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(id,)| id))
}

/// A team's 5-man on-floor lineup with its season totals, from the PBP-derived
/// `lineup_aggregates` rollup. `source` is `'natstat_lineups'` (exact
/// server-computed units off the captured lineups object), `'onfloor'` (exact,
/// from the API on-floor five) or `'replay'` (~86%-accurate SUB-replay off the
/// CSV) — exposed so the UI can flag approximate lineups.
#[derive(Debug, Serialize, FromRow)]
pub struct TeamLineup {
    pub lineup: Vec<Uuid>,
    pub player_names: Vec<String>,
    /// Each player's archetype primary class, aligned by index with `lineup` /
    /// `player_names` (NULL for a player with no computed archetype). Drives the
    /// per-player square colors in the lineup waffle.
    pub player_classes: Vec<Option<String>>,
    pub stint_count: i32,
    pub points_for: i32,
    pub points_against: i32,
    pub plus_minus: i32,
    /// PBP-derived possessions (P3) and the tempo-free rates built off them.
    /// `ortg`/`drtg` are points per 100 possessions, on the same scale as team
    /// AdjO/AdjD; `net_rtg = ortg - drtg`. NULL when the lineup logged no
    /// possessions of a given side (so the UI shows "—", not a fake 0).
    pub possessions_for: f64,
    pub possessions_against: f64,
    pub minutes: f64,
    pub ortg: Option<f64>,
    pub drtg: Option<f64>,
    pub net_rtg: Option<f64>,
    pub source: String,
}

/// Top 5-man lineups for a team-season, most-used (by stint count) first.
///
/// The `lineup`, `player_names`, and `player_classes` arrays are all built from
/// a single ordered unnest so they stay index-aligned, and are sorted **by
/// player height ascending** (shortest first, NULLs last) — so a lineup reads
/// like a position card (point guard → center) and the same grid column means
/// the same size tier across every lineup. Names resolve via LEFT JOIN
/// ("Unknown" for a missing `players` row, since array elements carry no FK).
pub async fn get_team_lineups(
    pool: &PgPool,
    team_id: Uuid,
    season: i32,
    limit: i64,
) -> Result<Vec<TeamLineup>, sqlx::Error> {
    sqlx::query_as::<_, TeamLineup>(
        r#"
        SELECT
            lp.lineup,
            lp.player_names,
            lp.player_classes,
            la.stint_count,
            la.points_for,
            la.points_against,
            la.plus_minus,
            la.possessions_for,
            la.possessions_against,
            la.minutes,
            la.ortg,
            la.drtg,
            la.net_rtg,
            la.source
        FROM lineup_aggregates la
        CROSS JOIN LATERAL (
            SELECT
                array_agg(u.pid ORDER BY p.height_inches ASC NULLS LAST, u.ord)
                    AS lineup,
                array_agg(COALESCE(p.display_name, p.name, 'Unknown') ORDER BY p.height_inches ASC NULLS LAST, u.ord)
                    AS player_names,
                array_agg(pa.primary_class ORDER BY p.height_inches ASC NULLS LAST, u.ord)
                    AS player_classes
            FROM unnest(la.lineup) WITH ORDINALITY AS u(pid, ord)
            LEFT JOIN players p ON p.id = u.pid AND p.season = la.season
            LEFT JOIN player_archetypes pa ON pa.player_id = u.pid AND pa.season = la.season
        ) lp
        WHERE la.team_id = $1 AND la.season = $2
        -- Most-played lineups first. Minutes is the natural "most-used" measure
        -- (a lineup can rack up many short stints or a few long ones); possessions
        -- is a clock-independent tiebreak in case of a clock-parse gap.
        ORDER BY la.minutes DESC, la.possessions_for DESC, la.stint_count DESC
        LIMIT $3
        "#,
    )
    .bind(team_id)
    .bind(season)
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// A team's shots by zone over a season, from one side of the ball: its own
/// shots (`side = "offense"`) or its opponents' shots against it
/// (`side = "defense"`), with each zone ranked across Division I.
///
/// Built from `torvik_player_game_stats`, whose per-game rows carry the
/// shooter's team, the opponent and the rim / mid-range / three split. The
/// offense is the rows naming the team as `team`, the defense the rows naming
/// it as `opponent`; one scan produces both for every team, which the ranks
/// need anyway. Those rows cover D-I vs D-I games only. The team's own Torvik
/// name is its players' most common `torvik_player_stats.team_name`, read
/// through the players' ids rather than by name, so a spelling that differs
/// between sources (see `compute::TORVIK_TEAM_NAME_ALIASES`) cannot break the
/// join.
///
/// Rank 1 is the best on that side: the highest percentage or free-throw rate
/// on offense, the lowest allowed on defense. `ft_rank` ranks free-throw
/// percentage and `ft_rate_rank` free-throw rate (FTA per FGA).
#[derive(Debug, Serialize, FromRow)]
pub struct TeamShotZones {
    pub side: String,
    pub games: i32,
    pub rim_made: i32,
    pub rim_att: i32,
    pub mid_made: i32,
    pub mid_att: i32,
    pub tp_made: i32,
    pub tp_att: i32,
    pub ft_made: i32,
    pub ft_att: i32,
    pub rim_rank: i32,
    pub mid_rank: i32,
    pub tp_rank: i32,
    pub ft_rank: i32,
    pub ft_rate_rank: i32,
    /// How many teams the ranks are out of.
    pub n_teams: i32,
    /// Division I averages, pooled over every attempt in the season.
    pub lg_rim_pct: Option<f64>,
    pub lg_mid_pct: Option<f64>,
    pub lg_tp_pct: Option<f64>,
    pub lg_ft_pct: Option<f64>,
    pub lg_ft_rate: Option<f64>,
    pub lg_rim_share: Option<f64>,
    pub lg_mid_share: Option<f64>,
    pub lg_tp_share: Option<f64>,
}

/// See [`TeamShotZones`]. Returns the offense and defense rows, either of
/// which is `None` when the team has no Torvik rows that season (no D-I game
/// played yet, or a season Torvik has not published).
pub async fn get_team_shot_zones(
    pool: &PgPool,
    team_id: Uuid,
    season: i32,
) -> Result<(Option<TeamShotZones>, Option<TeamShotZones>), sqlx::Error> {
    let rows = sqlx::query_as::<_, TeamShotZones>(
        r#"
        WITH names AS (
            SELECT tps.team_name
            FROM torvik_player_stats tps
            JOIN players p ON p.id = tps.player_id
            WHERE tps.season = $2 AND p.team_id = $1
            GROUP BY tps.team_name
            ORDER BY count(*) DESC, tps.team_name
            LIMIT 1
        ),
        agg AS (
            SELECT v.side, v.team_name,
                   count(DISTINCT g.game_uid)::int AS games,
                   COALESCE(sum(g.rim_made), 0)::int AS rim_made,
                   COALESCE(sum(g.rim_attempted), 0)::int AS rim_att,
                   COALESCE(sum(g.mid_made), 0)::int AS mid_made,
                   COALESCE(sum(g.mid_attempted), 0)::int AS mid_att,
                   COALESCE(sum(g.tpm), 0)::int AS tp_made,
                   COALESCE(sum(g.tpa), 0)::int AS tp_att,
                   COALESCE(sum(g.ftm), 0)::int AS ft_made,
                   COALESCE(sum(g.fta), 0)::int AS ft_att
            FROM torvik_player_game_stats g
            CROSS JOIN LATERAL (VALUES ('offense', g.team), ('defense', g.opponent))
                AS v(side, team_name)
            WHERE g.season = $2 AND v.team_name IS NOT NULL
            GROUP BY v.side, v.team_name
        ),
        ranked AS (
            -- `dir` flips the order so rank 1 is the best on both sides: the
            -- highest number on offense, the lowest allowed on defense.
            SELECT a.*,
                rank() OVER (PARTITION BY side ORDER BY dir * rim_made::float8 / NULLIF(rim_att, 0) ASC NULLS LAST)::int AS rim_rank,
                rank() OVER (PARTITION BY side ORDER BY dir * mid_made::float8 / NULLIF(mid_att, 0) ASC NULLS LAST)::int AS mid_rank,
                rank() OVER (PARTITION BY side ORDER BY dir * tp_made::float8 / NULLIF(tp_att, 0) ASC NULLS LAST)::int AS tp_rank,
                rank() OVER (PARTITION BY side ORDER BY dir * ft_made::float8 / NULLIF(ft_att, 0) ASC NULLS LAST)::int AS ft_rank,
                rank() OVER (PARTITION BY side ORDER BY dir * ft_att::float8 / NULLIF(rim_att + mid_att + tp_att, 0) ASC NULLS LAST)::int AS ft_rate_rank,
                count(*) OVER (PARTITION BY side)::int AS n_teams
            FROM (
                SELECT agg.*, CASE side WHEN 'offense' THEN -1 ELSE 1 END AS dir
                FROM agg
            ) a
        ),
        league AS (
            SELECT side,
                   sum(rim_made)::float8 / NULLIF(sum(rim_att), 0) AS lg_rim_pct,
                   sum(mid_made)::float8 / NULLIF(sum(mid_att), 0) AS lg_mid_pct,
                   sum(tp_made)::float8 / NULLIF(sum(tp_att), 0) AS lg_tp_pct,
                   sum(ft_made)::float8 / NULLIF(sum(ft_att), 0) AS lg_ft_pct,
                   sum(ft_att)::float8 / NULLIF(sum(rim_att + mid_att + tp_att), 0) AS lg_ft_rate,
                   sum(rim_att)::float8 / NULLIF(sum(rim_att + mid_att + tp_att), 0) AS lg_rim_share,
                   sum(mid_att)::float8 / NULLIF(sum(rim_att + mid_att + tp_att), 0) AS lg_mid_share,
                   sum(tp_att)::float8 / NULLIF(sum(rim_att + mid_att + tp_att), 0) AS lg_tp_share
            FROM agg
            GROUP BY side
        )
        SELECT k.side, k.games, k.rim_made, k.rim_att, k.mid_made, k.mid_att,
               k.tp_made, k.tp_att, k.ft_made, k.ft_att,
               k.rim_rank, k.mid_rank, k.tp_rank, k.ft_rank, k.ft_rate_rank, k.n_teams,
               l.lg_rim_pct, l.lg_mid_pct, l.lg_tp_pct, l.lg_ft_pct, l.lg_ft_rate,
               l.lg_rim_share, l.lg_mid_share, l.lg_tp_share
        FROM names n
        JOIN ranked k ON k.team_name = n.team_name
        JOIN league l ON l.side = k.side
        "#,
    )
    .bind(team_id)
    .bind(season)
    .fetch_all(pool)
    .await?;

    let (mut offense, mut defense) = (None, None);
    for row in rows {
        match row.side.as_str() {
            "offense" => offense = Some(row),
            _ => defense = Some(row),
        }
    }
    Ok((offense, defense))
}

/// Season rollup of a player's PBP-derived per-game columns (shot location,
/// scoring context, fouls drawn, on-floor plus/minus). All sums are over the
/// games that have play-by-play; `games` is that count.
#[derive(Debug, Serialize, FromRow)]
pub struct PlayerPbpProfile {
    pub games: i64,
    pub paint_fga: i64,
    pub paint_fgm: i64,
    pub perimeter_fga: i64,
    pub perimeter_fgm: i64,
    pub transition_pts: i64,
    pub second_chance_pts: i64,
    pub points_off_turnovers: i64,
    pub fouls_drawn: i64,
    /// Null when the player never appeared in a tracked 5-man stint (the
    /// `plus_minus_pbp` column is gated to 5-man stints, a stricter condition
    /// than having any PBP play) — so the UI shows "—", not a fabricated 0.
    pub plus_minus_pbp: Option<i64>,

    // Season RATE forms (from player_season_stats, primary-team row) + their
    // within-season percentiles (from player_percentiles, 0..1). These make the
    // raw sums above comparable across players — the Tier-1 "comparability" fix.
    // All Option: NULL for a no-percentile player (below the mpg/games gate) or a
    // corruption-gated season. Rates are share (paint_rate, *_fg_pct) or per-40
    // (the *_per40 context-scoring rates).
    pub paint_rate: Option<f64>,
    pub paint_fg_pct: Option<f64>,
    pub perimeter_fg_pct: Option<f64>,
    pub transition_pts_per40: Option<f64>,
    pub second_chance_pts_per40: Option<f64>,
    pub points_off_turnovers_per40: Option<f64>,
    pub fouls_drawn_per40: Option<f64>,
    pub paint_rate_pct: Option<f64>,
    pub paint_fg_pct_pct: Option<f64>,
    pub perimeter_fg_pct_pct: Option<f64>,
    pub transition_pts_per40_pct: Option<f64>,
    pub second_chance_pts_per40_pct: Option<f64>,
    pub points_off_turnovers_per40_pct: Option<f64>,
    pub fouls_drawn_per40_pct: Option<f64>,
}

/// Aggregate a player's PBP-derived `player_game_stats` columns to a season
/// profile. Returns `None` when the player has no play-by-play for the season
/// (pre-2012 / not loaded), so the UI can hide the panel.
pub async fn get_player_pbp_profile(
    pool: &PgPool,
    player_id: Uuid,
    season: i32,
) -> Result<Option<PlayerPbpProfile>, sqlx::Error> {
    let row: PlayerPbpProfile = sqlx::query_as(
        r#"
        WITH agg AS (
            SELECT
                count(*) FILTER (WHERE paint_fga IS NOT NULL) AS games,
                COALESCE(sum(paint_fga), 0)            AS paint_fga,
                COALESCE(sum(paint_fgm), 0)            AS paint_fgm,
                COALESCE(sum(perimeter_fga), 0)        AS perimeter_fga,
                COALESCE(sum(perimeter_fgm), 0)        AS perimeter_fgm,
                COALESCE(sum(transition_pts), 0)       AS transition_pts,
                COALESCE(sum(second_chance_pts), 0)    AS second_chance_pts,
                COALESCE(sum(points_off_turnovers), 0) AS points_off_turnovers,
                COALESCE(sum(fouls_drawn), 0)          AS fouls_drawn,
                -- NOT coalesced: NULL (no 5-man stint data) must stay NULL so the
                -- UI distinguishes "no on-floor +/- data" from a real even 0.
                sum(plus_minus_pbp)                    AS plus_minus_pbp
            FROM player_game_stats
            WHERE player_id = $1 AND season = $2
        ),
        -- Season rate values from the player's primary-team row (the same
        -- DISTINCT-ON-games_played choice the percentile pass makes), so the rate
        -- and its percentile agree for a mid-season transfer.
        rates AS (
            SELECT paint_rate, paint_fg_pct, perimeter_fg_pct, transition_pts_per40,
                   second_chance_pts_per40, points_off_turnovers_per40, fouls_drawn_per40
            FROM player_season_stats
            WHERE player_id = $1 AND season = $2
            -- Same ordering as the percentile pass (compute_player_percentiles'
            -- DISTINCT ON), incl. the `team_id` tiebreak, so a transfer's
            -- displayed rate and its percentile come from the same team-row.
            ORDER BY games_played DESC NULLS LAST, team_id
            LIMIT 1
        ),
        pct AS (
            SELECT paint_rate_pct, paint_fg_pct_pct, perimeter_fg_pct_pct,
                   transition_pts_per40_pct, second_chance_pts_per40_pct,
                   points_off_turnovers_per40_pct, fouls_drawn_per40_pct
            FROM player_percentiles
            WHERE player_id = $1 AND season = $2
        )
        SELECT agg.*,
               rates.paint_rate, rates.paint_fg_pct, rates.perimeter_fg_pct,
               rates.transition_pts_per40, rates.second_chance_pts_per40,
               rates.points_off_turnovers_per40, rates.fouls_drawn_per40,
               pct.paint_rate_pct, pct.paint_fg_pct_pct, pct.perimeter_fg_pct_pct,
               pct.transition_pts_per40_pct, pct.second_chance_pts_per40_pct,
               pct.points_off_turnovers_per40_pct, pct.fouls_drawn_per40_pct
        FROM agg LEFT JOIN rates ON true LEFT JOIN pct ON true
        "#,
    )
    .bind(player_id)
    .bind(season)
    .fetch_one(pool)
    .await?;
    Ok(if row.games > 0 { Some(row) } else { None })
}

/// A player's season on/off splits from the PBP-derived `player_on_off` rollup:
/// team offense/defense per 100 possessions WITH the player on the floor vs
/// WITHOUT him (same games, bench time only). `net_on_off` is the on−off swing.
/// `source` (`'onfloor'` exact / `'replay'` ~86%) carries the same accuracy
/// caveat as the lineup waffle. Rates are `Option` — a player who never sat has
/// no off-court possessions, so the off rates are NULL (UI shows "—").
///
/// The `rapm_*` fields are the context-adjusted companion ("Adj on/off") from
/// `player_rapm` — a ridge-regressed adjusted +/- holding teammates and
/// opponents constant (docs/rapm_methodology.md). NULL when no fit row exists
/// (e.g. 2019). `rapm_paired_possessions` is the fit sample; the UI applies a
/// ~250-possession display floor on it rather than the table gating rows.
#[derive(Debug, Serialize, FromRow)]
pub struct PlayerOnOff {
    pub games: i32,
    pub on_minutes: f64,
    pub on_possessions_for: f64,
    pub on_possessions_against: f64,
    pub on_points_for: i32,
    pub on_points_against: i32,
    pub on_ortg: Option<f64>,
    pub on_drtg: Option<f64>,
    pub on_net_rtg: Option<f64>,
    pub off_minutes: f64,
    pub off_possessions_for: f64,
    pub off_possessions_against: f64,
    pub off_points_for: i32,
    pub off_points_against: i32,
    pub off_ortg: Option<f64>,
    pub off_drtg: Option<f64>,
    pub off_net_rtg: Option<f64>,
    pub net_on_off: Option<f64>,
    pub source: String,
    pub rapm_o: Option<f64>,
    pub rapm_d: Option<f64>,
    pub rapm_net: Option<f64>,
    pub rapm_paired_possessions: Option<f64>,
    /// Season percentile (0..1) of this player's `net_rapm` among display-qualified
    /// players (paired_possessions >= 250, matching the UI's RAPM display floor).
    /// NULL when the player has no RAPM fit. Powers the "Adj +/-" percentile bar.
    pub rapm_net_pct: Option<f64>,
    /// Same cohort, for the O and D halves. `rapm_d_pct` is **inverted** —
    /// `d_rapm` is points allowed per 100, where negative is good — so on both
    /// bars a high percentile means a good player, as everywhere else on the page.
    pub rapm_o_pct: Option<f64>,
    pub rapm_d_pct: Option<f64>,
}

/// Fetch a player's season on/off split. Returns `None` when the player has no
/// PBP-derived on/off row (pre-2012 / not loaded / corrupt-season-gated), so the
/// UI can hide the panel.
pub async fn get_player_on_off(
    pool: &PgPool,
    player_id: Uuid,
    season: i32,
) -> Result<Option<PlayerOnOff>, sqlx::Error> {
    sqlx::query_as::<_, PlayerOnOff>(
        r#"
        SELECT oo.games,
               oo.on_minutes, oo.on_possessions_for, oo.on_possessions_against,
               oo.on_points_for, oo.on_points_against, oo.on_ortg, oo.on_drtg, oo.on_net_rtg,
               oo.off_minutes, oo.off_possessions_for, oo.off_possessions_against,
               oo.off_points_for, oo.off_points_against, oo.off_ortg, oo.off_drtg, oo.off_net_rtg,
               oo.net_on_off, oo.source,
               pr.o_rapm AS rapm_o, pr.d_rapm AS rapm_d, pr.net_rapm AS rapm_net,
               pr.paired_possessions AS rapm_paired_possessions,
               pct.net_pct AS rapm_net_pct, pct.o_pct AS rapm_o_pct, pct.d_pct AS rapm_d_pct
        FROM player_on_off oo
        LEFT JOIN player_rapm pr ON pr.player_id = oo.player_id AND pr.season = oo.season
        -- Season percentiles among display-qualified players (>= 250 paired
        -- poss, the UI floor), all three from ONE pass over the cohort rather
        -- than three identical correlated subqueries — same rows, same filter,
        -- and the floor lives in exactly one place. Each is NULL when this
        -- player has no fit (the NULL comparison makes avg() NULL).
        -- `d_rapm` is inverted (`>=`): it is points ALLOWED, so the best
        -- defenders are the most negative, and a high percentile must mean good
        -- defense on this bar exactly as it does on the other two.
        LEFT JOIN LATERAL (
            SELECT avg((r2.net_rapm <= pr.net_rapm)::int)::float8 AS net_pct,
                   avg((r2.o_rapm   <= pr.o_rapm)::int)::float8   AS o_pct,
                   avg((r2.d_rapm   >= pr.d_rapm)::int)::float8   AS d_pct
              FROM player_rapm r2
             WHERE r2.season = pr.season AND r2.paired_possessions >= 250
        ) pct ON TRUE
        -- Pin to the player's canonical team. The derivation now credits a player
        -- only to his own team's lineups so (season, player_id) is unique, but
        -- this guard keeps the route correct against any stale pre-fix rows
        -- (e.g. prod before it's recomputed) — never serve a different team's split.
        JOIN players p ON p.id = oo.player_id AND p.season = oo.season AND p.team_id = oo.team_id
        WHERE oo.player_id = $1 AND oo.season = $2
        "#,
    )
    .bind(player_id)
    .bind(season)
    .fetch_optional(pool)
    .await
}

/// One ranked lineup combination (2-, 3-, or 5-man) across the league: the
/// player set with their joint stints / minutes / +/- and per-100 team rates.
/// `lineup`/`player_names`/`player_classes` are aligned by index and height-
/// ordered (shortest→tallest, like the waffle). `source` is the dominant
/// `'onfloor'`/`'replay'` flag.
///
/// `ortg`/`drtg`/`net_rtg` are the RAW on-court rates (what happened on the
/// floor). `adj_ortg`/`adj_drtg`/`adj_net` are those same rates **opponent-
/// adjusted** by the lineup's team schedule (each rate shifted by the team's
/// `adjusted − raw` efficiency on that side), putting them on the KenPom AdjO /
/// AdjD / AdjEM scale used by the team rankings page — `adj_net = adj_ortg −
/// adj_drtg`. The page ranks by `adj_net`; a per-size minutes floor (not
/// shrinkage) keeps thin-sample outliers out. All rates are `Option` (NULL where
/// the combo logged no possessions of a side, or the team has no adjusted-
/// efficiency row) and sort last.
#[derive(Debug, Serialize, FromRow)]
pub struct LineupRanking {
    pub lineup: Vec<Uuid>,
    pub player_names: Vec<String>,
    pub player_classes: Vec<Option<String>>,
    pub team_id: Uuid,
    pub team_name: String,
    pub stints: i64,
    pub minutes: f64,
    pub plus_minus: i64,
    pub possessions_for: f64,
    pub possessions_against: f64,
    pub ortg: Option<f64>,
    pub drtg: Option<f64>,
    pub net_rtg: Option<f64>,
    pub adj_ortg: Option<f64>,
    pub adj_drtg: Option<f64>,
    pub adj_net: Option<f64>,
    pub source: String,
}

/// Games a well-played team has reached in `season`: the 90th percentile, not the
/// median, so a finished season reads as a full one. Its median team stops around
/// 31 games while the 90th percentile clears 32 in every season but 2021.
pub async fn typical_team_games(pool: &PgPool, season: i32) -> Result<f64, sqlx::Error> {
    let games: Option<f64> = sqlx::query_scalar(
        "SELECT percentile_cont(0.9) WITHIN GROUP (ORDER BY wins + losses)
           FROM team_season_stats
          WHERE season = $1 AND wins + losses > 0",
    )
    .bind(season)
    .fetch_one(pool)
    .await?;
    Ok(games.unwrap_or(0.0))
}

/// Rank lineup combinations of `size` (2, 3, or 5) players across all teams for
/// a season, best **opponent-adjusted net** (`adj_net`) first among combos
/// clearing the `min_minutes` floor. The floor (not shrinkage) is what keeps
/// thin-sample outliers out — once the schedule adjustment removes weak-schedule
/// inflation, the high-`adj_net` combos are the genuinely strong units, so a
/// light per-size floor, set by the caller, suffices. Optionally filtered to combos containing `player` and/or belonging
/// to `team`.
///
/// Duos and trios aren't stored — they're exploded at query time from the
/// prod-resident 5-man `lineup_aggregates` (any time N players share the floor
/// they're in *some* 5-man unit, so summing the rows whose `lineup` contains
/// all N is the exact joint on-floor total). `size = 5` reads the rows directly.
/// The combo key is the sorted player-UUID array, so a set counted once per
/// contributing lineup aggregates cleanly across array orderings. Trio explosion
/// is the heaviest (C(5,3)=10× row fan-out, ~1s/season); fine for a per-toggle
/// ranking page, a candidate for materialization if it becomes hot.
// Eight independent query knobs (season + size + floor + limit + two optional
// filters + ordering) — all genuinely orthogonal, so a params struct would only
// add ceremony.
#[allow(clippy::too_many_arguments)]
pub async fn get_lineup_rankings(
    pool: &PgPool,
    season: i32,
    size: i32,
    min_minutes: f64,
    limit: i64,
    player: Option<Uuid>,
    team: Option<Uuid>,
    // When true, order by most-used (minutes) instead of best (`adj_net`). The
    // team-page duo/trio panels use this: a single team's combos vary wildly in
    // absolute minutes (a thin team's top duo may be ~120 min vs a blue-blood's
    // ~600), so a most-used ordering with no floor reliably surfaces each team's
    // real top combos, where an `adj_net` order would need a floor and could
    // leave thin teams empty.
    order_by_minutes: bool,
) -> Result<Vec<LineupRanking>, sqlx::Error> {
    let order_clause = if order_by_minutes {
        "ORDER BY s.minutes DESC, adj_net DESC NULLS LAST"
    } else {
        "ORDER BY adj_net DESC NULLS LAST, s.minutes DESC"
    };
    // The combination CTE differs per size (the number of `unnest` joins can't
    // be parameterized at runtime). `size` is validated to {2,3,5} by the
    // caller, so this match is exhaustive of the served values; any other value
    // falls back to 5-man.
    let combo_cte = match size {
        2 => {
            "SELECT la.team_id, la.season,
                    ARRAY[LEAST(a.pid, b.pid), GREATEST(a.pid, b.pid)] AS combo,
                    la.stint_count, la.minutes, la.plus_minus,
                    la.points_for, la.points_against,
                    la.possessions_for, la.possessions_against, la.source
             FROM lineup_aggregates la,
                  LATERAL unnest(la.lineup) WITH ORDINALITY AS a(pid, i),
                  LATERAL unnest(la.lineup) WITH ORDINALITY AS b(pid, j)
             WHERE la.season = $1 AND a.i < b.j"
        }
        3 => {
            "SELECT la.team_id, la.season,
                    ARRAY(SELECT x FROM unnest(ARRAY[a.pid, b.pid, c.pid]) AS x ORDER BY x) AS combo,
                    la.stint_count, la.minutes, la.plus_minus,
                    la.points_for, la.points_against,
                    la.possessions_for, la.possessions_against, la.source
             FROM lineup_aggregates la,
                  LATERAL unnest(la.lineup) WITH ORDINALITY AS a(pid, i),
                  LATERAL unnest(la.lineup) WITH ORDINALITY AS b(pid, j),
                  LATERAL unnest(la.lineup) WITH ORDINALITY AS c(pid, k)
             WHERE la.season = $1 AND a.i < b.j AND b.j < c.k"
        }
        _ => {
            "SELECT la.team_id, la.season,
                    ARRAY(SELECT x FROM unnest(la.lineup) AS x ORDER BY x) AS combo,
                    la.stint_count, la.minutes, la.plus_minus,
                    la.points_for, la.points_against,
                    la.possessions_for, la.possessions_against, la.source
             FROM lineup_aggregates la
             WHERE la.season = $1"
        }
    };

    let sql = format!(
        r#"
        WITH exploded AS ( {combo_cte} ),
        agg AS (
            SELECT team_id, season, combo,
                   sum(stint_count)::bigint AS stints,
                   sum(minutes) AS minutes,
                   sum(plus_minus)::bigint AS plus_minus,
                   sum(points_for) AS points_for,
                   sum(points_against) AS points_against,
                   sum(possessions_for) AS possessions_for,
                   sum(possessions_against) AS possessions_against,
                   mode() WITHIN GROUP (ORDER BY source) AS source
            FROM exploded
            GROUP BY team_id, season, combo
        ),
        -- Per-team RAW offensive / defensive efficiency (points per 100 poss,
        -- possessions = FGA − OREB + TO + 0.44·FTA) straight from the box. The
        -- gap between each side and the opponent-adjusted AdjO / AdjD is the
        -- team's schedule strength on that side, which we add to each of its
        -- lineups so the per-100 rates land on the KenPom adjusted scale (a
        -- weak-schedule mid-major's inflated raw net gets discounted).
        team_box AS (
            SELECT s.team_id,
                   100.0 * sum(s.points) / NULLIF(sum(
                       s.fga - COALESCE(s.off_rebounds,0) + COALESCE(s.turnovers,0) + 0.44 * COALESCE(s.fta,0)
                   ), 0) AS raw_off,
                   100.0 * sum(o.points) / NULLIF(sum(
                       o.fga - COALESCE(o.off_rebounds,0) + COALESCE(o.turnovers,0) + 0.44 * COALESCE(o.fta,0)
                   ), 0) AS raw_def
            FROM team_game_stats s
            JOIN team_game_stats o ON o.game_id = s.game_id AND o.team_id <> s.team_id
            WHERE s.season = $1
            GROUP BY s.team_id
        ),
        sched AS (
            SELECT tb.team_id,
                   (ts.adj_offense - tb.raw_off) AS o_adj,
                   (ts.adj_defense - tb.raw_def) AS d_adj
            FROM team_box tb
            JOIN team_season_stats ts ON ts.team_id = tb.team_id AND ts.season = $1
            WHERE ts.adj_offense IS NOT NULL AND ts.adj_defense IS NOT NULL
        ),
        scored AS (
            SELECT a.team_id, a.season, a.combo, a.stints, a.minutes, a.plus_minus,
                   a.possessions_for, a.possessions_against, a.source,
                   CASE WHEN a.possessions_for > 0
                        THEN 100.0 * a.points_for / a.possessions_for END AS ortg,
                   CASE WHEN a.possessions_against > 0
                        THEN 100.0 * a.points_against / a.possessions_against END AS drtg,
                   sc.o_adj, sc.d_adj
            FROM agg a
            LEFT JOIN sched sc ON sc.team_id = a.team_id
        )
        SELECT
            lp.lineup,
            lp.player_names,
            lp.player_classes,
            s.team_id,
            COALESCE(t.short_name, t.name) AS team_name,
            s.stints,
            s.minutes,
            s.plus_minus,
            s.possessions_for,
            s.possessions_against,
            s.ortg,
            s.drtg,
            CASE WHEN s.ortg IS NOT NULL AND s.drtg IS NOT NULL
                 THEN s.ortg - s.drtg END AS net_rtg,
            -- Opponent-adjusted rates: raw per-100 shifted by the team's
            -- schedule adjustment on each side (KenPom AdjO / AdjD / AdjEM scale).
            CASE WHEN s.ortg IS NOT NULL AND s.o_adj IS NOT NULL
                 THEN s.ortg + s.o_adj END AS adj_ortg,
            CASE WHEN s.drtg IS NOT NULL AND s.d_adj IS NOT NULL
                 THEN s.drtg + s.d_adj END AS adj_drtg,
            CASE WHEN s.ortg IS NOT NULL AND s.drtg IS NOT NULL
                  AND s.o_adj IS NOT NULL AND s.d_adj IS NOT NULL
                 THEN (s.ortg + s.o_adj) - (s.drtg + s.d_adj) END AS adj_net,
            s.source
        FROM scored s
        JOIN teams t ON t.id = s.team_id
        CROSS JOIN LATERAL (
            SELECT
                array_agg(u.pid ORDER BY p.height_inches ASC NULLS LAST, u.ord) AS lineup,
                array_agg(COALESCE(p.display_name, p.name, 'Unknown') ORDER BY p.height_inches ASC NULLS LAST, u.ord) AS player_names,
                array_agg(pa.primary_class ORDER BY p.height_inches ASC NULLS LAST, u.ord) AS player_classes
            FROM unnest(s.combo) WITH ORDINALITY AS u(pid, ord)
            LEFT JOIN players p ON p.id = u.pid AND p.season = s.season
            LEFT JOIN player_archetypes pa ON pa.player_id = u.pid AND pa.season = s.season
        ) lp
        WHERE s.minutes >= $2
          AND ($4::uuid IS NULL OR $4 = ANY(s.combo))
          AND ($5::uuid IS NULL OR s.team_id = $5)
        {order_clause}
        LIMIT $3
        "#
    );

    sqlx::query_as::<_, LineupRanking>(&sql)
        .bind(season)
        .bind(min_minutes)
        .bind(limit)
        .bind(player)
        .bind(team)
        .fetch_all(pool)
        .await
}

/// Map a season-scoped player UUID to the equivalent UUID for `season`.
/// Tries the cross-season `natstat_id` first (the common case) and falls
/// back to `torvik_pid` to handle transfers — NatStat issues a fresh
/// `natstat_id` per (player, team), so without this fallback a season swap
/// from a transfer's destination back to their prior school 404s.
pub async fn resolve_player_id_for_season(
    pool: &PgPool,
    player_id: Uuid,
    season: i32,
) -> Result<Option<Uuid>, sqlx::Error> {
    // 1. natstat_id match (handles the 90% non-transfer case and is faster).
    let row: Option<(Uuid,)> = sqlx::query_as(
        r#"
        SELECT p2.id
        FROM players p1
        JOIN players p2 ON p2.natstat_id = p1.natstat_id AND p2.season = $2
        WHERE p1.id = $1
        "#,
    )
    .bind(player_id)
    .bind(season)
    .fetch_optional(pool)
    .await?;
    if let Some((id,)) = row {
        return Ok(Some(id));
    }

    // 2. torvik_pid fallback (transfers — same human, different natstat_id).
    let row: Option<(Uuid,)> = sqlx::query_as(
        r#"
        SELECT t2.player_id
        FROM torvik_player_stats t1
        JOIN torvik_player_stats t2
          ON t2.torvik_pid = t1.torvik_pid AND t2.season = $2
        WHERE t1.player_id = $1
          AND t2.player_id IS NOT NULL
        -- `t1.player_id = $1` is not unique: `torvik_player_stats` is UNIQUE
        -- on (torvik_pid, season), not (player_id, season), so a duplicated
        -- pair gives two `t1` rows carrying two different pids and leading to
        -- two different players in the target season. Without an ORDER BY the
        -- one that survives LIMIT 1 is whatever the plan emitted first, and
        -- for the pairs that are two humans sharing a name (#313) that means
        -- a cross-season link that lands on the wrong person, differently on
        -- different runs. Lowest pid, matching every other collapse since
        -- #306, so this resolves to the same profile the pages show.
        ORDER BY t1.torvik_pid
        LIMIT 1
        "#,
    )
    .bind(player_id)
    .bind(season)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(id,)| id))
}

/// Seasons in which this player has any row in `players`, joined across
/// teams. Used by the detail page to constrain the season selector.
///
/// NatStat assigns a fresh `natstat_id` when a player changes teams, so a
/// pure `natstat_id` join breaks for transfers (Lendeborg is `58189293` at
/// UAB and `87905686` at Michigan). Torvik's `torvik_pid` is the stable
/// cross-season+team identifier — same number for the same human regardless
/// of school — so we UNION:
///   1. all (natstat_id) seasons (covers the non-transfer 90%)
///   2. all seasons sharing the player's `torvik_pid` (covers transfers and
///      links the prior-team row to the new-team row)
///
/// 96% of player rows have a torvik link; the 4% without fall back to the
/// natstat_id-only branch, which is the same behaviour as before — no
/// regression for those edge cases.
pub async fn get_player_available_seasons(
    pool: &PgPool,
    player_id: Uuid,
) -> Result<Vec<i32>, sqlx::Error> {
    let rows: Vec<(i32,)> = sqlx::query_as(
        r#"
        WITH this AS (
            SELECT
                p.natstat_id AS nat_id,
                (
                    SELECT t.torvik_pid
                    FROM torvik_player_stats t
                    WHERE t.player_id = p.id
                    -- Same non-uniqueness as `resolve_player_id_for_season`
                    -- above: a duplicated (player, season) pair offers two
                    -- pids here, and an unordered LIMIT 1 takes either. The
                    -- pid chosen drives the whole UNION branch below, so on a
                    -- two-humans pair an arbitrary pick puts the OTHER
                    -- person's seasons in this player's season selector.
                    ORDER BY t.torvik_pid
                    LIMIT 1
                ) AS tor_pid
            FROM players p
            WHERE p.id = $1
        )
        SELECT DISTINCT season FROM (
            SELECT p.season
            FROM players p, this
            WHERE p.natstat_id = this.nat_id
              AND EXISTS (SELECT 1 FROM player_game_stats pgs WHERE pgs.player_id = p.id)
            UNION
            SELECT t.season
            FROM torvik_player_stats t, this
            WHERE this.tor_pid IS NOT NULL
              AND t.torvik_pid = this.tor_pid
        ) x
        ORDER BY season DESC
        "#,
    )
    .bind(player_id)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|(s,)| s).collect())
}

/// The display name on a player row, by UUID alone — no season.
///
/// Every other player lookup is `(id, season)`, which is right when there is a
/// row to render. This one exists for the case where there ISN'T: a compare
/// slot pointed at a season the player has no row in still has to say WHOSE
/// column is empty, and "not in Division I in 2015" over an anonymous box is
/// only half an answer. The requested UUID always exists in `players` (it came
/// from a search or a link), just in some other season, so its own row is the
/// one identity such a slot can still be given.
pub async fn get_player_name(
    pool: &PgPool,
    player_id: Uuid,
) -> Result<Option<String>, sqlx::Error> {
    let row: Option<(Option<String>,)> = sqlx::query_as(
        r#"
        SELECT COALESCE(p.display_name, p.name)
        FROM players p
        WHERE p.id = $1
        "#,
    )
    .bind(player_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.and_then(|(name,)| name))
}

/// Team analogue of `get_player_available_seasons`.
///
/// Gates on `EXISTS (team_game_stats)` so reclassifying programs (D2↔D1 like
/// Le Moyne, D1↔D3 like Hartford) only surface seasons where actual games
/// were played. Ghost `teams` rows created by enrichment paths in non-D1
/// seasons are filtered out — they have zero `team_game_stats` rows.
pub async fn get_team_available_seasons(
    pool: &PgPool,
    team_id: Uuid,
) -> Result<Vec<i32>, sqlx::Error> {
    let rows: Vec<(i32,)> = sqlx::query_as(
        r#"
        SELECT DISTINCT t.season
        FROM teams t
        WHERE t.natstat_id = (SELECT natstat_id FROM teams WHERE id = $1)
          AND EXISTS (SELECT 1 FROM team_game_stats tgs WHERE tgs.team_id = t.id)
        ORDER BY t.season DESC
        "#,
    )
    .bind(team_id)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|(s,)| s).collect())
}

/// Count of teams in `team_season_stats` for the given season. Used as
/// the denominator when converting a per-stat rank into a percentile
/// for the red→green tint on team-detail stat cards. Matches the
/// rankings page's `teams.length` count for that season.
pub async fn get_season_team_count(pool: &PgPool, season: i32) -> Result<i64, sqlx::Error> {
    let row: (i64,) = sqlx::query_as(
        r#"
        SELECT COUNT(*)
        FROM team_season_stats
        WHERE season = $1
        "#,
    )
    .bind(season)
    .fetch_one(pool)
    .await?;
    Ok(row.0)
}

pub async fn get_team_by_id(
    pool: &PgPool,
    team_id: Uuid,
    season: i32,
) -> Result<Option<TeamProfile>, sqlx::Error> {
    let ratings = team_ratings_cte("$2");
    let query = format!(
        r#"
        WITH {ratings}, ranked AS (
            SELECT
                tr.team_id,
                tss.wins, tss.losses,
                tr.adj_offense,
                RANK() OVER (ORDER BY tr.adj_offense DESC NULLS LAST) AS adj_offense_rank,
                tr.adj_defense,
                RANK() OVER (ORDER BY tr.adj_defense ASC NULLS LAST) AS adj_defense_rank,
                tr.adj_efficiency_margin,
                tr.adj_efficiency_margin_rank,
                tss.adj_tempo,
                RANK() OVER (ORDER BY tss.adj_tempo DESC NULLS LAST) AS adj_tempo_rank,
                tr.sos, tr.sos_rank, tss.elo_rating, tss.elo_rank,
                tss.point_diff, tss.pythag_win_pct, tss.road_win_pct,
                tss.effective_fg_pct,
                RANK() OVER (ORDER BY tss.effective_fg_pct DESC NULLS LAST) AS effective_fg_pct_rank,
                tss.turnover_pct,
                RANK() OVER (ORDER BY tss.turnover_pct ASC NULLS LAST) AS turnover_pct_rank,
                tss.off_rebound_pct,
                RANK() OVER (ORDER BY tss.off_rebound_pct DESC NULLS LAST) AS off_rebound_pct_rank,
                tss.ft_rate,
                RANK() OVER (ORDER BY tss.ft_rate DESC NULLS LAST) AS ft_rate_rank,
                tss.opp_effective_fg_pct,
                RANK() OVER (ORDER BY tss.opp_effective_fg_pct ASC NULLS LAST) AS opp_effective_fg_pct_rank,
                tss.opp_turnover_pct,
                RANK() OVER (ORDER BY tss.opp_turnover_pct DESC NULLS LAST) AS opp_turnover_pct_rank,
                tss.def_rebound_pct,
                RANK() OVER (ORDER BY tss.def_rebound_pct DESC NULLS LAST) AS def_rebound_pct_rank,
                tss.opp_ft_rate,
                RANK() OVER (ORDER BY tss.opp_ft_rate ASC NULLS LAST) AS opp_ft_rate_rank
            FROM team_ratings tr
            LEFT JOIN team_season_stats tss ON tss.team_id = tr.team_id AND tss.season = $2
        )
        SELECT
            t.id, COALESCE(t.short_name, t.name) AS name, t.short_name, t.conference, t.division, t.season,
            r.wins, r.losses,
            r.adj_offense, r.adj_offense_rank,
            r.adj_defense, r.adj_defense_rank,
            r.adj_efficiency_margin, r.adj_efficiency_margin_rank,
            r.adj_tempo, r.adj_tempo_rank,
            r.sos, r.sos_rank, r.elo_rating, r.elo_rank,
            r.point_diff, r.pythag_win_pct, r.road_win_pct,
            r.effective_fg_pct, r.effective_fg_pct_rank,
            r.turnover_pct, r.turnover_pct_rank,
            r.off_rebound_pct, r.off_rebound_pct_rank,
            r.ft_rate, r.ft_rate_rank,
            r.opp_effective_fg_pct, r.opp_effective_fg_pct_rank,
            r.opp_turnover_pct, r.opp_turnover_pct_rank,
            r.def_rebound_pct, r.def_rebound_pct_rank,
            r.opp_ft_rate, r.opp_ft_rate_rank
        FROM teams t
        LEFT JOIN ranked r ON r.team_id = t.id
        WHERE t.id = $1 AND t.season = $2
        "#,
    );
    sqlx::query_as::<_, TeamProfile>(&query)
        .bind(team_id)
        .bind(season)
        .fetch_optional(pool)
        .await
}

pub async fn get_team_schedule(
    pool: &PgPool,
    team_id: Uuid,
    season: i32,
) -> Result<Vec<ScheduleEntry>, sqlx::Error> {
    sqlx::query_as::<_, ScheduleEntry>(
        r#"
        SELECT
            s.game_id,
            s.game_date,
            s.opponent_id,
            COALESCE(opp.short_name, opp.name) AS opponent_name,
            s.is_home,
            s.is_neutral,
            s.team_score,
            s.opponent_score,
            g.is_conference,
            g.is_postseason
        FROM schedules s
        LEFT JOIN teams opp ON opp.id = s.opponent_id AND opp.season = s.season
        LEFT JOIN games g ON g.id = s.game_id
        WHERE s.team_id = $1 AND s.season = $2
        ORDER BY s.game_date
        "#,
    )
    .bind(team_id)
    .bind(season)
    .fetch_all(pool)
    .await
}

/// One materialized pre-game projection from `game_projections`, in the
/// **home team's** frame. Callers flip to their own perspective.
#[derive(Debug, Clone, Copy, FromRow)]
pub struct StoredGameProjection {
    pub game_id: Uuid,
    pub home_team_id: Uuid,
    pub projected_margin: f64,
    pub home_win_prob: f64,
    pub projected_home_score: i32,
    pub projected_away_score: i32,
}

/// Every precomputed projection for a team's season, keyed by `game_id`.
///
/// This is the read half of #266: `team_detail` used to run the model once per
/// completed game (846 database round-trips for a full schedule, most of them
/// inside repeated full-season point-in-time rebuilds). The nightly
/// `game_projections` sweep materializes those, so the page costs one indexed
/// scan here plus a live projection for each game that hasn't been played yet.
///
/// A completed game with no row — the sweep skipped it, or hasn't run since it
/// was played — is simply absent, and the caller falls back to projecting it
/// live.
pub async fn get_team_game_projections(
    pool: &PgPool,
    team_id: Uuid,
    season: i32,
) -> Result<HashMap<Uuid, StoredGameProjection>, sqlx::Error> {
    let rows = sqlx::query_as::<_, StoredGameProjection>(
        r#"
        SELECT game_id, home_team_id, projected_margin, home_win_prob,
               projected_home_score, projected_away_score
        FROM game_projections
        WHERE season = $1 AND (home_team_id = $2 OR away_team_id = $2)
        "#,
    )
    .bind(season)
    .bind(team_id)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|r| (r.game_id, r)).collect())
}

pub async fn get_team_roster(
    pool: &PgPool,
    team_id: Uuid,
    season: i32,
) -> Result<Vec<RosterEntry>, sqlx::Error> {
    sqlx::query_as::<_, RosterEntry>(
        r#"
        SELECT
            p.id AS player_id,
            COALESCE(p.display_name, p.name) AS name,
            p.position,
            p.class_year,
            p.height_inches,
            p.jersey_number,
            pss.games_played,
            pss.minutes_per_game,
            pss.ppg, pss.rpg, pss.apg, pss.spg, pss.bpg, pss.topg,
            pss.fg_pct, pss.tp_pct, pss.ft_pct,
            pss.effective_fg_pct, pss.true_shooting_pct,
            pss.usage_rate,
            pss.ast_pct, pss.tov_pct,
            pss.orb_pct, pss.drb_pct, pss.stl_pct, pss.blk_pct,
            tps.gbpm,
            COALESCE(tps.cam_rating, tps.cam_gbpm_v3_psos, pss.projected_cam) AS campom,
            COALESCE(
                tps.cam_rating_prior_w,
                CASE WHEN pss.projected_cam IS NOT NULL THEN 1.0::float8 END
            ) AS campom_prior_weight,
            tps.cam_gbpm_v3_psos_pct AS campom_pct,
            -- O/D split, ±30 sanity envelope (see TorkvikStatsRow docs)
            COALESCE(
                CASE WHEN abs(COALESCE(tps.cam_rating_o, tps.cam_o_gbpm_v3_psos)) <= 30
                      AND abs(COALESCE(tps.cam_rating_d, tps.cam_d_gbpm_v3_psos)) <= 30
                     THEN COALESCE(tps.cam_rating_o, tps.cam_o_gbpm_v3_psos) END,
                pss.projected_cam_o
            ) AS campom_o,
            COALESCE(
                CASE WHEN abs(COALESCE(tps.cam_rating_o, tps.cam_o_gbpm_v3_psos)) <= 30
                      AND abs(COALESCE(tps.cam_rating_d, tps.cam_d_gbpm_v3_psos)) <= 30
                     THEN COALESCE(tps.cam_rating_d, tps.cam_d_gbpm_v3_psos) END,
                pss.projected_cam_d
            ) AS campom_d,
            pp.ppg_pct, pp.rpg_pct, pp.apg_pct, pp.spg_pct, pp.bpg_pct, pp.topg_pct,
            pp.true_shooting_pct_pct,
            pp.usage_rate_pct,
            pp.ast_pct_pct, pp.tov_pct_pct,
            pp.orb_pct_pct, pp.drb_pct_pct, pp.stl_pct_pct, pp.blk_pct_pct,
            pa.primary_class, pa.secondary_class, pa.provisional, pa.source_season,
            tps.rim_attempted, tps.mid_attempted, tps.tpa, tps.fta,
            tps.rim_made, tps.mid_made, tps.tpm, tps.ftm,
            oo.net_on_off, oo.on_net_rtg, oo.off_net_rtg,
            oo.source AS on_off_source,
            (oo.off_possessions_for + oo.off_possessions_against) AS on_off_off_poss,
            pr.net_rapm AS rapm_net,
            pr.o_rapm AS rapm_o,
            pr.d_rapm AS rapm_d,
            pr.paired_possessions AS rapm_paired_poss
        FROM players p
        JOIN player_season_stats pss ON pss.player_id = p.id AND pss.team_id = p.team_id AND pss.season = p.season
        -- One Torvik profile per (player, season), and the collapse is not
        -- optional. `torvik_player_stats` is UNIQUE on (torvik_pid, season),
        -- NOT on (player_id, season): a few hundred (player, season) pairs
        -- carry two or three profiles, so a bare join fans the roster out and
        -- serves that player twice, with different CAM on each copy.
        -- Mercyhurst 2026 returned 15 rows for 14 players. The duplicate also
        -- spends two of the rotation slots the Predict roster panels' top-N
        -- slice takes from this order as-is.
        --
        -- Lowest `torvik_pid` wins: the same deterministic tiebreak #306
        -- chose, so where duplicate profiles co-occur across seasons a human
        -- keeps one identity every year.
        --
        -- The tiebreak is free for the overwhelming majority and arbitrary
        -- for a known minority. 262 of the 287 duplicated pairs locally are
        -- two profiles of ONE human at one school, carrying byte-identical
        -- stat lines (Bernie Blunt 2026: same GP, same minutes, same CAM
        -- under pids 74649 and 127223) -- Torvik minted a second pid, and
        -- which one wins cannot matter. The other ~19 are TWO DIFFERENT
        -- HUMANS sharing a name and wrongly linked to one `player_id` by the
        -- ingest (2017 Jared Harper is Auburn's and Fairfield's at once);
        -- there `min` picks the wrong human about half the time. That is a
        -- linkage defect, not something a query-side tiebreak can fix -- see
        -- #313, which repairs it at the source and makes those pairs cease to
        -- exist. Collapsing is still the right move for them: the pre-fix
        -- behaviour was two indistinguishable rows, one of them equally
        -- wrong.
        --
        -- LATERAL rather than the DISTINCT ON subquery the sibling call sites
        -- use, because this query is single-team -- ~14 probes of
        -- `idx_torvik_player_stats_player` instead of de-duplicating the
        -- whole season (0.6 ms vs 42 ms locally, on a page that runs this
        -- twice).
        LEFT JOIN LATERAL (
            SELECT * FROM torvik_player_stats t
            WHERE t.player_id = p.id AND t.season = p.season
            ORDER BY t.torvik_pid
            LIMIT 1
        ) tps ON TRUE
        LEFT JOIN player_percentiles pp ON pp.player_id = p.id AND pp.season = p.season
        LEFT JOIN player_archetypes pa ON pa.player_id = p.id AND pa.season = p.season
        LEFT JOIN player_on_off oo ON oo.player_id = p.id AND oo.season = p.season AND oo.team_id = p.team_id
        LEFT JOIN player_rapm pr ON pr.player_id = p.id AND pr.season = p.season
        WHERE p.team_id = $1 AND p.season = $2
        -- Minutes-first default: consumers that take the order as-is (the
        -- Predict matchup roster panels' top-N slice) show the actual
        -- rotation; TeamDetail re-sorts client-side (also defaulting to MPG).
        ORDER BY pss.minutes_per_game DESC NULLS LAST,
                 COALESCE(tps.cam_rating, tps.cam_gbpm_v3_psos, pss.projected_cam) DESC NULLS LAST
        "#,
    )
    .bind(team_id)
    .bind(season)
    .fetch_all(pool)
    .await
}

// ---------------------------------------------------------------------------
// Player queries
// ---------------------------------------------------------------------------

/// Median games played, per team that has played, below which the newest
/// season is still `opening`. Five because that is the player list's games
/// floor: below a median of five most players would be absent from it.
pub const OPENING_MEDIAN_GAMES: f64 = 5.0;

/// Median box-score games per team in a season, over teams with at least one.
pub async fn median_team_games(pool: &PgPool, season: i32) -> Result<Option<f64>, sqlx::Error> {
    sqlx::query_scalar::<_, Option<f64>>(
        "SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY n) \
         FROM (SELECT count(*)::float8 AS n FROM team_game_stats \
               WHERE season = $1 GROUP BY team_id) per_team",
    )
    .bind(season)
    .fetch_one(pool)
    .await
}

/// Games a player needs to be ranked once a season is well under way.
const PERCENTILE_FULL_MIN_GAMES: i32 = 10;

/// The games floor of every percentile, given the season's median team games:
/// half of what a typical team has played, rounded up, from one up to
/// [`PERCENTILE_FULL_MIN_GAMES`]. A fixed floor of ten left the whole site
/// without percentiles for the first month of every season. Replaying 2025 and
/// 2026 at early dates, how far a percentile sat from where the player finished
/// depended on the date and hardly at all on the floor, so a floor that hides
/// players buys almost no accuracy. Every finished season reaches the cap, so
/// their percentiles are unchanged.
fn percentile_min_games_at(median_games: Option<f64>) -> i32 {
    let half = (median_games.unwrap_or(0.0) / 2.0).ceil() as i32;
    half.clamp(1, PERCENTILE_FULL_MIN_GAMES)
}

/// The games floor of the percentile cohort for `season`, which every reader
/// and writer of a percentile or a league average shares so they rank the same
/// players. Moves with the season: see [`percentile_min_games_at`].
pub async fn percentile_min_games(pool: &PgPool, season: i32) -> Result<i32, sqlx::Error> {
    Ok(percentile_min_games_at(
        median_team_games(pool, season).await?,
    ))
}

/// Median team games at which the player list's five-game floor returns. Later
/// than [`OPENING_MEDIAN_GAMES`] because a median of five leaves half of all
/// teams under five games (49.7% in 2025 and 2026), which would take their whole
/// rosters off the list overnight. At eight it is 0.0-0.3%.
const PLAYER_LIST_FLOOR_MEDIAN_GAMES: f64 = 8.0;

/// The games floor of the player list: one until teams can clear five, because
/// a floor they cannot clear left the list empty for the first two weeks of
/// every season, and the rating it shows is readable from the first box score
/// (`compute::compute_cam_rating`).
fn player_list_min_games(median_games: Option<f64>) -> i32 {
    match median_games {
        Some(m) if m >= PLAYER_LIST_FLOOR_MEDIAN_GAMES => 5,
        _ => 1,
    }
}

/// The player list's games floor for `season` (see [`player_list_min_games`]),
/// shared by the list and Portle's daily pick so the two are one set.
pub async fn player_list_games_floor(pool: &PgPool, season: i32) -> Result<i32, sqlx::Error> {
    Ok(player_list_min_games(
        median_team_games(pool, season).await?,
    ))
}

#[allow(clippy::too_many_arguments)]
pub async fn search_players(
    pool: &PgPool,
    search: Option<&str>,
    team_id: Option<Uuid>,
    season: i32,
    sort: PlayerSortField,
    order: Option<SortOrder>,
    archetype: Option<&str>,
    include_secondary_archetype: bool,
    limit: i64,
    offset: i64,
) -> Result<(Vec<PlayerRow>, i64), sqlx::Error> {
    let order = order.unwrap_or(SortOrder::Desc);
    let search_pattern = search.map(|s| format!("%{s}%"));

    // Archetype filter: $4 holds the class name (or NULL); $5 toggles whether
    // a player matches via secondary_class as well as primary_class.
    let archetype_param = archetype.map(str::to_string);
    let min_games = player_list_games_floor(pool, season).await?;

    // Count query
    let total: i64 = sqlx::query_scalar(
        r#"
        SELECT COUNT(*)
        FROM player_season_stats pss
        JOIN players p ON p.id = pss.player_id AND p.season = pss.season
        LEFT JOIN player_archetypes pa
            ON pa.player_id = pss.player_id AND pa.season = pss.season
        WHERE pss.season = $1
          AND pss.games_played >= $6
          AND pss.minutes_per_game >= 10
          AND ($2::uuid IS NULL OR pss.team_id = $2)
          AND ($3::text IS NULL OR p.name ILIKE $3 OR p.display_name ILIKE $3)
          AND (
              $4::text IS NULL
              OR pa.primary_class = $4
              OR ($5::bool AND pa.secondary_class = $4)
          )
        "#,
    )
    .bind(season)
    .bind(team_id)
    .bind(&search_pattern)
    .bind(&archetype_param)
    .bind(include_secondary_archetype)
    .bind(min_games)
    .fetch_one(pool)
    .await?;

    let query = format!(
        r#"
        SELECT
            p.id AS player_id,
            p.natstat_id,
            COALESCE(p.display_name, p.name) AS name,
            p.team_id,
            COALESCE(t.short_name, t.name) AS team_name,
            t.conference,
            p.position,
            p.class_year,
            p.height_inches,
            pss.season,
            pss.games_played,
            pss.minutes_per_game,
            pss.ppg, pss.rpg, pss.apg, pss.spg, pss.bpg, pss.topg,
            pss.fg_pct, pss.tp_pct, pss.ft_pct,
            pss.effective_fg_pct, pss.true_shooting_pct,
            pss.usage_rate,
            pss.offensive_rating, pss.defensive_rating, pss.net_rating,
            pss.player_sos,
            COALESCE(tps.cam_rating, tps.cam_gbpm_v3_psos, pss.projected_cam) AS campom,
            COALESCE(
                tps.cam_rating_prior_w,
                CASE WHEN pss.projected_cam IS NOT NULL THEN 1.0::float8 END
            ) AS campom_prior_weight,
            tps.cam_gbpm_v3_psos_pct AS campom_pct,
            -- O/D split, ±30 sanity envelope (see TorkvikStatsRow docs)
            COALESCE(
                CASE WHEN abs(COALESCE(tps.cam_rating_o, tps.cam_o_gbpm_v3_psos)) <= 30
                      AND abs(COALESCE(tps.cam_rating_d, tps.cam_d_gbpm_v3_psos)) <= 30
                     THEN COALESCE(tps.cam_rating_o, tps.cam_o_gbpm_v3_psos) END,
                pss.projected_cam_o
            ) AS campom_o,
            COALESCE(
                CASE WHEN abs(COALESCE(tps.cam_rating_o, tps.cam_o_gbpm_v3_psos)) <= 30
                      AND abs(COALESCE(tps.cam_rating_d, tps.cam_d_gbpm_v3_psos)) <= 30
                     THEN COALESCE(tps.cam_rating_d, tps.cam_d_gbpm_v3_psos) END,
                pss.projected_cam_d
            ) AS campom_d,
            pss.ast_pct, pss.tov_pct, pss.orb_pct, pss.drb_pct,
            pss.stl_pct, pss.blk_pct, pss.ft_rate,
            pp.ppg_pct, pp.rpg_pct, pp.apg_pct, pp.spg_pct, pp.bpg_pct, pp.topg_pct,
            pp.mpg_pct, pp.usage_rate_pct, pp.true_shooting_pct_pct,
            pp.ast_pct_pct, pp.tov_pct_pct, pp.orb_pct_pct, pp.drb_pct_pct,
            pp.stl_pct_pct, pp.blk_pct_pct,
            pa.primary_class, pa.secondary_class, pa.provisional, pa.source_season,
            oo.net_on_off, oo.on_net_rtg, oo.off_net_rtg,
            oo.source AS on_off_source,
            (oo.off_possessions_for + oo.off_possessions_against) AS on_off_off_poss,
            pr.net_rapm AS rapm_net,
            pr.paired_possessions AS rapm_paired_poss
        FROM player_season_stats pss
        JOIN players p ON p.id = pss.player_id AND p.season = pss.season
        LEFT JOIN teams t ON t.id = pss.team_id AND t.season = pss.season
        -- One Torvik profile per (player, season) -- see `get_team_roster`
        -- for why the collapse is mandatory. A bare join duplicates 297
        -- season-stat rows in the results. DISTINCT ON rather than the
        -- LATERAL used there: this query is season-wide, and `pss.season = $1`
        -- propagates into the subquery through the join equivalence, so the
        -- de-duplication is confined to the one season being listed.
        LEFT JOIN (
            SELECT DISTINCT ON (player_id, season) *
            FROM torvik_player_stats
            WHERE player_id IS NOT NULL
            ORDER BY player_id, season, torvik_pid
        ) tps ON tps.player_id = p.id AND tps.season = pss.season
        LEFT JOIN player_percentiles pp ON pp.player_id = pss.player_id AND pp.season = pss.season
        LEFT JOIN player_archetypes pa
            ON pa.player_id = pss.player_id AND pa.season = pss.season
        LEFT JOIN player_on_off oo
            ON oo.player_id = p.id AND oo.season = pss.season AND oo.team_id = p.team_id
        LEFT JOIN player_rapm pr
            ON pr.player_id = p.id AND pr.season = pss.season
        WHERE pss.season = $1
          AND pss.games_played >= $8
          AND pss.minutes_per_game >= 10
          AND ($2::uuid IS NULL OR pss.team_id = $2)
          AND ($3::text IS NULL OR p.name ILIKE $3 OR p.display_name ILIKE $3)
          AND (
              $4::text IS NULL
              OR pa.primary_class = $4
              OR ($5::bool AND pa.secondary_class = $4)
          )
        ORDER BY {} {} NULLS LAST
        LIMIT $6 OFFSET $7
        "#,
        sort.column(),
        order.sql(),
    );

    let rows = sqlx::query_as::<_, PlayerRow>(&query)
        .bind(season)
        .bind(team_id)
        .bind(&search_pattern)
        .bind(&archetype_param)
        .bind(include_secondary_archetype)
        .bind(limit)
        .bind(offset)
        .bind(min_games)
        .fetch_all(pool)
        .await?;

    Ok((rows, total))
}

/// Portle daily-puzzle pool scopes. These mirror `web/src/lib/portle.ts`'s
/// `filterPool` EXACTLY — the pinned answer must belong to the same eligible set
/// the client renders, or the client can't display it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortleMode {
    P5,
    Starters,
    Campom10,
    All,
}

impl PortleMode {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "p5" => Some(Self::P5),
            "starters" => Some(Self::Starters),
            "campom10" => Some(Self::Campom10),
            "all" => Some(Self::All),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::P5 => "p5",
            Self::Starters => "starters",
            Self::Campom10 => "campom10",
            Self::All => "all",
        }
    }

    /// Extra SQL predicate this mode layers on the answerable base. Literal
    /// constants (no user input), safe to interpolate. Kept in lockstep with
    /// `filterPool`: P5 = power-conf set + MPG>=20; Starters = MPG>=24;
    /// CamPom 10+ = CamPom>10; All = none.
    fn sql_predicate(self) -> &'static str {
        match self {
            Self::P5 => {
                "AND t.conference IN ('ACC','BIG10','BIG12','SEC','BIGEAST') \
                 AND pss.minutes_per_game >= 20"
            }
            Self::Starters => "AND pss.minutes_per_game >= 24",
            Self::Campom10 => {
                "AND COALESCE(tps.cam_rating, tps.cam_gbpm_v3_psos, pss.projected_cam) > 10"
            }
            Self::All => "",
        }
    }
}

/// Pick — and permanently pin — Portle's daily answer for (mode, season, date).
///
/// The answer is the eligible player whose `md5(salt:natstat_id)` sorts first
/// (salt = `mode:season:date`), deterministic over the stable `natstat_id`. The
/// first request for a day INSERTs the pin; every later request — and every
/// other client — reads the same frozen row via the PK, so the puzzle is
/// identical for everyone and never moves once set, even if the eligible pool
/// later shifts. Returns the pinned `natstat_id`, or `None` when nobody is
/// eligible for that mode/season (empty pool → no pin, no row written).
///
/// The eligible set mirrors `filterPool` on the same base the `/api/players`
/// list uses (season, the list's games floor, MPG>=10, answerable = has CamPom
/// and an archetype), so the pinned id is always in the pool the client
/// already loaded. The games floor is the list's own (`player_list_min_games`): one
/// game while a season opens, so a new season's puzzles start the first day it
/// has box scores, and five once teams can clear it. Early answers come from
/// thin stat lines, which firm up as the season goes.
pub async fn pick_or_pin_daily_puzzle(
    pool: &PgPool,
    mode: PortleMode,
    season: i32,
    date: NaiveDate,
) -> Result<Option<String>, sqlx::Error> {
    let min_games = player_list_games_floor(pool, season).await?;
    // First request pins; concurrent first-requests collapse via ON CONFLICT.
    let insert_sql = format!(
        r#"
        WITH eligible AS (
            SELECT p.natstat_id AS natstat_id
            FROM player_season_stats pss
            JOIN players p ON p.id = pss.player_id AND p.season = pss.season
            LEFT JOIN teams t ON t.id = pss.team_id AND t.season = pss.season
            -- One Torvik profile per (player, season) -- see `get_team_roster`.
            -- Consistency with the two sibling call sites, not a bug fix: a
            -- bare join put an affected player in the pool two or three
            -- times, but both copies carry the same `natstat_id`, so they
            -- hash to the same `md5(salt:natstat_id)` and the minimum this
            -- picks is unchanged. The fan-out inflated the pool without
            -- skewing the draw, and no pinned puzzle needs repairing. Guarded
            -- both ways in `tests/torvik_duplicate_profiles.rs`, so a future
            -- change to the ordering key can't quietly make it matter.
            LEFT JOIN (
                SELECT DISTINCT ON (player_id, season) *
                FROM torvik_player_stats
                WHERE player_id IS NOT NULL
                ORDER BY player_id, season, torvik_pid
            ) tps ON tps.player_id = p.id AND tps.season = pss.season
            LEFT JOIN player_archetypes pa ON pa.player_id = pss.player_id AND pa.season = pss.season
            WHERE pss.season = $2
              AND pss.games_played >= $4
              AND pss.minutes_per_game >= 10
              AND COALESCE(tps.cam_gbpm_v3_psos, pss.projected_cam) IS NOT NULL
              -- Any non-blank archetype (real, prior-season carry-over, or
              -- partial-sample inference) makes a player eligible — mirrors the
              -- frontend `filterPool` (primary_class present), so a new season's
              -- Portle pool fills as tiers 2/3 populate instead of staying empty
              -- until the >=10 GP gate. See ROADMAP for the tier-3-answer-quality
              -- follow-up.
              AND pa.primary_class IS NOT NULL
              {mode_pred}
        )
        INSERT INTO portle_daily_puzzle (mode, season, puzzle_date, natstat_id)
        SELECT $1, $2, $3, e.natstat_id
        FROM eligible e
        ORDER BY md5($1 || ':' || $2::text || ':' || $3::text || ':' || e.natstat_id), e.natstat_id
        LIMIT 1
        ON CONFLICT (mode, season, puzzle_date) DO NOTHING
        RETURNING natstat_id
        "#,
        mode_pred = mode.sql_predicate(),
    );

    let inserted: Option<(String,)> = sqlx::query_as(&insert_sql)
        .bind(mode.as_str())
        .bind(season)
        .bind(date)
        .bind(min_games)
        .fetch_optional(pool)
        .await?;
    if let Some((natstat_id,)) = inserted {
        return Ok(Some(natstat_id));
    }

    // No RETURNING row → either an existing pin (ON CONFLICT) or an empty pool.
    // Read the frozen row; absent → genuinely no puzzle for this pool.
    let existing: Option<(String,)> = sqlx::query_as(
        "SELECT natstat_id FROM portle_daily_puzzle \
         WHERE mode = $1 AND season = $2 AND puzzle_date = $3",
    )
    .bind(mode.as_str())
    .bind(season)
    .bind(date)
    .fetch_optional(pool)
    .await?;
    Ok(existing.map(|(natstat_id,)| natstat_id))
}

pub async fn get_player_by_id(
    pool: &PgPool,
    player_id: Uuid,
    season: i32,
) -> Result<Option<PlayerProfile>, sqlx::Error> {
    sqlx::query_as::<_, PlayerProfile>(
        r#"
        SELECT
            p.id, COALESCE(p.display_name, p.name) AS name, p.team_id,
            COALESCE(t.short_name, t.name) AS team_name,
            t.conference,
            p.position, p.class_year,
            p.height_inches, p.weight_lbs, p.jersey_number,
            p.season
        FROM players p
        LEFT JOIN teams t ON t.id = p.team_id AND t.season = p.season
        WHERE p.id = $1 AND p.season = $2
        "#,
    )
    .bind(player_id)
    .bind(season)
    .fetch_optional(pool)
    .await
}

pub async fn get_player_season_stats(
    pool: &PgPool,
    player_id: Uuid,
    season: i32,
) -> Result<Option<PlayerSeasonStatsRow>, sqlx::Error> {
    // A genuine mid-season transfer keeps one player row but earns a per-team
    // `player_season_stats` row for each team it played for, so this can match
    // more than one row. Pick deterministically: prefer the line on the player's
    // reconciled display team (so the stat line agrees with the team shown on the
    // page), then the most-games line. Without the ORDER BY this returned an
    // arbitrary row — the surface behind issue #138's 2-GP progression line.
    sqlx::query_as::<_, PlayerSeasonStatsRow>(
        r#"
        SELECT
            pss.games_played, pss.games_started, pss.minutes_per_game,
            pss.ppg, pss.rpg, pss.apg, pss.spg, pss.bpg, pss.topg,
            pss.fg_pct, pss.tp_pct, pss.ft_pct,
            pss.effective_fg_pct, pss.true_shooting_pct,
            pss.offensive_rating, pss.defensive_rating, pss.net_rating,
            pss.usage_rate,
            pss.ast_pct, pss.tov_pct, pss.orb_pct, pss.drb_pct, pss.stl_pct, pss.blk_pct,
            pss.ft_rate, pss.player_sos,
            pss.projected_cam, pss.projected_cam_o, pss.projected_cam_d
        FROM player_season_stats pss
        WHERE pss.player_id = $1 AND pss.season = $2
        ORDER BY
            (pss.team_id IS DISTINCT FROM (SELECT team_id FROM players WHERE id = $1)),
            pss.games_played DESC
        LIMIT 1
        "#,
    )
    .bind(player_id)
    .bind(season)
    .fetch_optional(pool)
    .await
}

pub async fn get_player_percentiles(
    pool: &PgPool,
    player_id: Uuid,
    season: i32,
) -> Result<Option<PercentilesRow>, sqlx::Error> {
    sqlx::query_as::<_, PercentilesRow>(
        r#"
        SELECT
            ppg_pct, rpg_pct, apg_pct, spg_pct, bpg_pct,
            fg_pct_pct, tp_pct_pct, ft_pct_pct,
            effective_fg_pct_pct, true_shooting_pct_pct,
            usage_rate_pct, offensive_rating_pct, defensive_rating_pct,
            player_sos_pct,
            ast_pct_pct, tov_pct_pct, mpg_pct, topg_pct,
            orb_pct_pct, drb_pct_pct, stl_pct_pct, blk_pct_pct, ft_rate_pct
        FROM player_percentiles
        WHERE player_id = $1 AND season = $2
        "#,
    )
    .bind(player_id)
    .bind(season)
    .fetch_optional(pool)
    .await
}

pub async fn get_player_game_log(
    pool: &PgPool,
    player_id: Uuid,
    season: i32,
) -> Result<Vec<GameLogEntry>, sqlx::Error> {
    sqlx::query_as::<_, GameLogEntry>(
        r#"
        SELECT
            pgs.game_id,
            pgs.game_date,
            pgs.opponent_id,
            COALESCE(opp.short_name, opp.name) AS opponent_name,
            pgs.is_home,
            pgs.minutes,
            pgs.points, pgs.fgm, pgs.fga, pgs.fg_pct,
            pgs.tpm, pgs.tpa, pgs.tp_pct,
            pgs.ftm, pgs.fta, pgs.ft_pct,
            pgs.total_rebounds, pgs.assists, pgs.steals, pgs.blocks, pgs.turnovers,
            pgs.game_score,
            pgs.rolling_ppg, pgs.rolling_game_score, pgs.rolling_ts_pct
        FROM player_game_stats pgs
        LEFT JOIN teams opp ON opp.id = pgs.opponent_id AND opp.season = pgs.season
        WHERE pgs.player_id = $1 AND pgs.season = $2
        ORDER BY pgs.game_date
        "#,
    )
    .bind(player_id)
    .bind(season)
    .fetch_all(pool)
    .await
}

// ---------------------------------------------------------------------------
// League averages
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, FromRow)]
pub struct LeagueAverages {
    pub avg_ppg: Option<f64>,
    pub avg_game_score: Option<f64>,
}

pub async fn get_league_averages(
    pool: &PgPool,
    season: i32,
) -> Result<LeagueAverages, sqlx::Error> {
    let min_games = percentile_min_games(pool, season).await?;
    sqlx::query_as::<_, LeagueAverages>(
        r#"
        SELECT
            (SELECT AVG(ppg) FROM player_season_stats
             WHERE season = $1 AND games_played >= $2 AND minutes_per_game >= 10) AS avg_ppg,
            -- EXISTS, not a JOIN: `player_season_stats` is UNIQUE on
            -- (player_id, team_id, season), so joining it on (player_id,
            -- season) alone counted a two-stint player's game rows once per
            -- stint and double-weighted them in the average (#331). The gate
            -- is a membership question, so ask it as one — that also stops
            -- the row count depending on how many teams someone played for.
            (SELECT AVG(pgs.game_score) FROM player_game_stats pgs
             WHERE pgs.season = $1
               AND EXISTS (SELECT 1 FROM player_season_stats pss
                           WHERE pss.player_id = pgs.player_id
                             AND pss.season = pgs.season
                             AND pss.games_played >= $2
                             AND pss.minutes_per_game >= 10)) AS avg_game_score
        "#,
    )
    .bind(season)
    .bind(min_games)
    .fetch_one(pool)
    .await
}

// ---------------------------------------------------------------------------
// Torvik advanced stats
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, FromRow)]
pub struct TorkvikStatsRow {
    // Impact metrics
    pub gbpm: Option<f64>,
    pub ogbpm: Option<f64>,
    pub dgbpm: Option<f64>,
    pub stops: Option<f64>,
    // Efficiency
    pub adj_oe: Option<f64>,
    pub adj_de: Option<f64>,
    // Shot zones
    pub rim_pct: Option<f64>,
    pub rim_made: Option<f64>,
    pub rim_attempted: Option<f64>,
    pub mid_pct: Option<f64>,
    pub mid_made: Option<f64>,
    pub mid_attempted: Option<f64>,
    pub dunk_pct: Option<f64>,
    pub dunks_made: Option<f64>,
    pub dunks_attempted: Option<f64>,
    pub two_p_pct: Option<f64>,
    pub tp_pct: Option<f64>,
    pub tpm: Option<i32>,
    pub tpa: Option<i32>,
    // Rates (possession-based)
    pub orb_pct: Option<f64>,
    pub drb_pct: Option<f64>,
    pub stl_pct: Option<f64>,
    pub blk_pct: Option<f64>,
    pub ft_rate: Option<f64>,
    pub personal_foul_rate: Option<f64>,
    // Shooting volume
    pub ftm: Option<i32>,
    pub fta: Option<i32>,
    pub two_pm: Option<i32>,
    pub two_pa: Option<i32>,
    // Context
    pub recruiting_rank: Option<f64>,
    pub hometown: Option<String>,
    // CamPom (canonical site-wide composite)
    pub campom: Option<f64>,
    /// Share of `campom` that is still the preseason projection, 0..1. NULL
    /// when it is all the stat (`compute::compute_cam_rating`).
    pub campom_prior_weight: Option<f64>,
    pub campom_pct: Option<f64>,
    /// CamPom's offensive/defensive decomposition (cam_o + cam_d = campom;
    /// d positive-good). The compute-side SOS allocation uses bounded
    /// magnitude shares (fixed 2026-06-12 — the original signed-share split
    /// exploded for low-|net| players; see docs/campom_methodology.md "O/D
    /// Decomposition"). NULL outside a ±30 sanity envelope, kept as a
    /// regression guard: best legit split on record is +26.6 (Edey 2024 O),
    /// so the envelope can only ever hide junk.
    pub campom_o: Option<f64>,
    pub campom_d: Option<f64>,
    // Percentiles (computed on-the-fly)
    pub gbpm_pct: Option<f64>,
    pub ogbpm_pct: Option<f64>,
    pub dgbpm_pct: Option<f64>,
    pub adj_oe_pct: Option<f64>,
    pub adj_de_pct: Option<f64>,
    pub orb_pct_pct: Option<f64>,
    pub drb_pct_pct: Option<f64>,
    pub stl_pct_pct: Option<f64>,
    pub blk_pct_pct: Option<f64>,
    pub ft_rate_pct: Option<f64>,
    pub fc_rate_pct: Option<f64>,
    // Shot zone percentiles
    pub rim_pct_pct: Option<f64>,
    pub mid_pct_pct: Option<f64>,
    pub dunk_pct_pct: Option<f64>,
    pub tp_pct_pct: Option<f64>,
}

pub async fn get_torvik_stats(
    pool: &PgPool,
    player_id: Uuid,
    season: i32,
) -> Result<Option<TorkvikStatsRow>, sqlx::Error> {
    let min_games = percentile_min_games(pool, season).await?;
    sqlx::query_as::<_, TorkvikStatsRow>(
        r#"
        WITH ranked AS (
            SELECT torvik_pid,
                PERCENT_RANK() OVER (ORDER BY gbpm)    AS gbpm_pct,
                PERCENT_RANK() OVER (ORDER BY ogbpm)   AS ogbpm_pct,
                PERCENT_RANK() OVER (ORDER BY dgbpm)   AS dgbpm_pct,
                PERCENT_RANK() OVER (ORDER BY adj_oe)  AS adj_oe_pct,
                PERCENT_RANK() OVER (ORDER BY adj_de DESC) AS adj_de_pct,
                PERCENT_RANK() OVER (ORDER BY orb_pct) AS orb_pct_pct,
                PERCENT_RANK() OVER (ORDER BY drb_pct) AS drb_pct_pct,
                PERCENT_RANK() OVER (ORDER BY stl_pct) AS stl_pct_pct,
                PERCENT_RANK() OVER (ORDER BY blk_pct) AS blk_pct_pct,
                PERCENT_RANK() OVER (ORDER BY ft_rate) AS ft_rate_pct,
                PERCENT_RANK() OVER (ORDER BY personal_foul_rate DESC) AS fc_rate_pct,
                CASE WHEN rim_attempted > 0 THEN PERCENT_RANK() OVER (
                    PARTITION BY CASE WHEN rim_attempted > 0 THEN 1 ELSE 0 END ORDER BY rim_pct
                ) END AS rim_pct_pct,
                CASE WHEN mid_attempted > 0 THEN PERCENT_RANK() OVER (
                    PARTITION BY CASE WHEN mid_attempted > 0 THEN 1 ELSE 0 END ORDER BY mid_pct
                ) END AS mid_pct_pct,
                CASE WHEN dunks_attempted > 0 THEN PERCENT_RANK() OVER (
                    PARTITION BY CASE WHEN dunks_attempted > 0 THEN 1 ELSE 0 END ORDER BY dunk_pct
                ) END AS dunk_pct_pct,
                CASE WHEN tpa > 0 THEN PERCENT_RANK() OVER (
                    PARTITION BY CASE WHEN tpa > 0 THEN 1 ELSE 0 END ORDER BY tp_pct
                ) END AS tp_pct_pct
            FROM torvik_player_stats
            WHERE season = $2
              AND games_played >= $3
              AND minutes_per_game >= 10
        )
        SELECT gbpm, ogbpm, dgbpm, stops,
               adj_oe, adj_de,
               rim_pct, rim_made, rim_attempted,
               mid_pct, mid_made, mid_attempted,
               dunk_pct, dunks_made, dunks_attempted,
               two_p_pct, tp_pct, tpm, tpa,
               orb_pct, drb_pct, stl_pct, blk_pct,
               ft_rate, personal_foul_rate,
               ftm, fta, two_pm, two_pa,
               recruiting_rank, player_type AS hometown,
               COALESCE(cam_rating, cam_gbpm_v3_psos) AS campom,
               cam_rating_prior_w AS campom_prior_weight,
               cam_gbpm_v3_psos_pct AS campom_pct,
               -- O/D split inside the ±30 sanity envelope (a regression
               -- guard — the compute-side allocation is bounded since the
               -- 2026-06-12 magnitude-share fix; see struct docs).
               CASE WHEN abs(COALESCE(cam_rating_o, cam_o_gbpm_v3_psos)) <= 30
                     AND abs(COALESCE(cam_rating_d, cam_d_gbpm_v3_psos)) <= 30
                    THEN COALESCE(cam_rating_o, cam_o_gbpm_v3_psos) END AS campom_o,
               CASE WHEN abs(COALESCE(cam_rating_o, cam_o_gbpm_v3_psos)) <= 30
                     AND abs(COALESCE(cam_rating_d, cam_d_gbpm_v3_psos)) <= 30
                    THEN COALESCE(cam_rating_d, cam_d_gbpm_v3_psos) END AS campom_d,
               gbpm_pct, ogbpm_pct, dgbpm_pct,
               adj_oe_pct, adj_de_pct,
               orb_pct_pct, drb_pct_pct, stl_pct_pct, blk_pct_pct,
               ft_rate_pct, fc_rate_pct,
               rim_pct_pct, mid_pct_pct, dunk_pct_pct, tp_pct_pct
        FROM torvik_player_stats t
        LEFT JOIN ranked r USING (torvik_pid)
        WHERE t.player_id = $1 AND t.season = $2
          -- Percentiles rank the qualified cohort, but a season being played
          -- still shows everyone's CAM: a one-game player has one on the list.
          AND (
              r.torvik_pid IS NOT NULL
              OR EXISTS (
                  SELECT 1 FROM games g
                   WHERE g.season = $2 AND g.status IS DISTINCT FROM 'Final'
              )
          )
        "#,
    )
    .bind(player_id)
    .bind(season)
    .bind(min_games)
    .fetch_optional(pool)
    .await
}

// ---------------------------------------------------------------------------
// Game queries
// ---------------------------------------------------------------------------

/// Most-recent completed games for the score ticker. Ordered date DESC.
pub async fn get_recent_games(
    pool: &PgPool,
    season: i32,
    limit: i64,
) -> Result<Vec<GameResult>, sqlx::Error> {
    sqlx::query_as::<_, GameResult>(
        r#"
        SELECT
            g.id AS game_id,
            g.game_date,
            g.season,
            g.home_team_id,
            COALESCE(ht.short_name, ht.name) AS home_team_name,
            g.away_team_id,
            COALESCE(at.short_name, at.name) AS away_team_name,
            g.home_score,
            g.away_score,
            g.is_neutral_site,
            g.is_conference,
            g.is_postseason
        FROM games g
        LEFT JOIN teams ht ON ht.id = g.home_team_id AND ht.season = g.season
        LEFT JOIN teams at ON at.id = g.away_team_id AND at.season = g.season
        WHERE g.season = $1 AND g.home_score IS NOT NULL
        ORDER BY g.game_date DESC, g.id
        LIMIT $2
        "#,
    )
    .bind(season)
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// Soonest upcoming games (scheduled, not yet played) for the score ticker.
/// Returns rows when `games` has unplayed entries dated today or later — in
/// the offseason this is empty until next season's schedule is ingested.
pub async fn get_upcoming_games(
    pool: &PgPool,
    season: i32,
    limit: i64,
) -> Result<Vec<GameResult>, sqlx::Error> {
    sqlx::query_as::<_, GameResult>(
        r#"
        SELECT
            g.id AS game_id,
            g.game_date,
            g.season,
            g.home_team_id,
            COALESCE(ht.short_name, ht.name) AS home_team_name,
            g.away_team_id,
            COALESCE(at.short_name, at.name) AS away_team_name,
            g.home_score,
            g.away_score,
            g.is_neutral_site,
            g.is_conference,
            g.is_postseason
        FROM games g
        LEFT JOIN teams ht ON ht.id = g.home_team_id AND ht.season = g.season
        LEFT JOIN teams at ON at.id = g.away_team_id AND at.season = g.season
        WHERE g.season = $1
          AND g.home_score IS NULL
          AND g.game_date >= CURRENT_DATE
        ORDER BY g.game_date ASC, g.id
        LIMIT $2
        "#,
    )
    .bind(season)
    .bind(limit)
    .fetch_all(pool)
    .await
}

pub async fn get_games(
    pool: &PgPool,
    date: Option<NaiveDate>,
    team_id: Option<Uuid>,
    season: i32,
    limit: i64,
    offset: i64,
) -> Result<Vec<GameResult>, sqlx::Error> {
    sqlx::query_as::<_, GameResult>(
        r#"
        SELECT
            g.id AS game_id,
            g.game_date,
            g.season,
            g.home_team_id,
            COALESCE(ht.short_name, ht.name) AS home_team_name,
            g.away_team_id,
            COALESCE(at.short_name, at.name) AS away_team_name,
            g.home_score,
            g.away_score,
            g.is_neutral_site,
            g.is_conference,
            g.is_postseason
        FROM games g
        LEFT JOIN teams ht ON ht.id = g.home_team_id AND ht.season = g.season
        LEFT JOIN teams at ON at.id = g.away_team_id AND at.season = g.season
        WHERE g.season = $1
          AND g.home_score IS NOT NULL
          AND ($2::date IS NULL OR g.game_date = $2)
          AND ($3::uuid IS NULL OR g.home_team_id = $3 OR g.away_team_id = $3)
        ORDER BY g.game_date DESC, g.id
        LIMIT $4 OFFSET $5
        "#,
    )
    .bind(season)
    .bind(date)
    .bind(team_id)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await
}

// ---------------------------------------------------------------------------
// Schedule tab (#429)
// ---------------------------------------------------------------------------

/// One game on a day's slate, played or not.
#[derive(Debug, Serialize, FromRow)]
pub struct ScheduleGame {
    pub game_id: Uuid,
    pub game_date: NaiveDate,
    /// ET wall-clock tipoff; `None` when neither source has a time yet.
    pub tip_time: Option<NaiveTime>,
    /// Every outlet carrying the game, " / "-joined; `None` when unknown.
    pub network: Option<String>,
    pub season: i32,
    pub home_team_id: Option<Uuid>,
    pub home_team_name: Option<String>,
    pub away_team_id: Option<Uuid>,
    pub away_team_name: Option<String>,
    pub home_score: Option<i32>,
    pub away_score: Option<i32>,
    pub is_neutral_site: bool,
    pub is_conference: Option<bool>,
    pub is_postseason: Option<bool>,
    pub venue: Option<String>,
    pub venue_location: Option<String>,
    pub overtime: Option<String>,
}

/// The instant a game tips, Eastern wall clock, as a SQL expression over a
/// `games` row aliased `g` and its `game_broadcasts` row aliased `b` (LEFT
/// JOINed). NULL when neither source has a time. The listing's confirmed time
/// wins; see [`get_schedule_games`] for why.
pub fn tip_at_sql(g: &str, b: &str) -> String {
    format!(
        "CASE
            WHEN {b}.tip_time IS NOT NULL
                THEN COALESCE({b}.tip_date, {g}.game_date) + {b}.tip_time
            WHEN {g}.tip_time >= TIME '06:00' THEN {g}.game_date + {g}.tip_time
            -- The feed's after-midnight times are mostly its own error, not a
            -- late tip (Le Moyne at Creighton: 1:00 AM in the feed, 8:00 PM in
            -- the listing, same date), so one never moves a game to the night
            -- before. It stays on its date, at the end of the night.
            WHEN {g}.tip_time IS NOT NULL THEN {g}.game_date + 1 + {g}.tip_time
        END"
    )
}

/// The night a game is filed under, as a SQL date expression over the same
/// aliases as [`tip_at_sql`]: the Eastern date of the tip, rolling over at
/// 6 AM, so an after-midnight tip belongs to the night before. A game with no
/// time stays on its `game_date`. The Schedule tab lists a game under this
/// date, and the pick rules read its month (`record::is_early_season`).
pub fn night_sql(g: &str, b: &str) -> String {
    format!(
        "COALESCE(({} - INTERVAL '6 hours')::date, {g}.game_date)",
        tip_at_sql(g, b)
    )
}

/// Every game on the night of `date`, earliest tip first, then unscheduled
/// times.
///
/// A night runs from 6 AM Eastern to 6 AM the next morning, the same rollover
/// as the tab's default day: an after-midnight tip is the end of the night
/// before, not the start of its calendar date, so it is listed there. Both
/// sources date such a game by the calendar (and the listing writes a midnight
/// tip as 11:59 PM the night before), which is why the night is computed from
/// the tip instant rather than read off `game_date`. Only the listing's
/// confirmed time moves a game to the night before; a game timed only by the
/// feed, or not at all, stays on its `game_date`.
///
/// The tip time is the broadcast listing's when it has a confirmed one, else
/// the schedule feed's (#430). The listing wins a disagreement because it
/// carries an unambiguous UTC instant, while the feed's wall clock is meant to
/// be Eastern but is sometimes a school's local time: of the games both list,
/// about one in twenty differ, mostly by exactly an hour, and a few feed times
/// are impossible (a 1am or 4am tip).
pub async fn get_schedule_games(
    pool: &PgPool,
    season: i32,
    date: NaiveDate,
) -> Result<Vec<ScheduleGame>, sqlx::Error> {
    let tip_at = tip_at_sql("g", "b");
    let query = format!(
        r#"
        WITH slate AS (
            SELECT
                g.id AS game_id,
                g.game_date,
                COALESCE(b.tip_time, g.tip_time) AS tip_time,
                {tip_at} AS tip_at,
                b.network,
                g.season,
                g.home_team_id,
                COALESCE(ht.short_name, ht.name) AS home_team_name,
                g.away_team_id,
                COALESCE(at.short_name, at.name) AS away_team_name,
                g.home_score,
                g.away_score,
                g.is_neutral_site,
                g.is_conference,
                g.is_postseason,
                g.venue,
                g.venue_location,
                g.overtime
            FROM games g
            LEFT JOIN teams ht ON ht.id = g.home_team_id AND ht.season = g.season
            LEFT JOIN teams at ON at.id = g.away_team_id AND at.season = g.season
            LEFT JOIN game_broadcasts b ON b.game_id = g.id
            -- A game on this night is dated today or, tipping after
            -- midnight, tomorrow.
            WHERE g.season = $1 AND g.game_date BETWEEN $2 AND $2 + 1
        )
        SELECT game_id, game_date, tip_time, network, season, home_team_id,
               home_team_name, away_team_id, away_team_name, home_score,
               away_score, is_neutral_site, is_conference, is_postseason,
               venue, venue_location, overtime
        FROM slate
        WHERE COALESCE((tip_at - INTERVAL '6 hours')::date, game_date) = $2
        ORDER BY tip_at IS NULL, tip_at, home_team_name, game_id
        "#
    );
    sqlx::query_as::<_, ScheduleGame>(&query)
        .bind(season)
        .bind(date)
        .fetch_all(pool)
        .await
}

/// Where a game's broadcast listing sits, for joining the live scoreboard to
/// a slate already read.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct LiveListingKey {
    pub game_id: Uuid,
    pub source_event_id: String,
    /// The Eastern day the listing is filed under, which is the day to fetch.
    /// Differs from `games.game_date` only for a confirmed tip near midnight.
    pub listing_date: NaiveDate,
    /// `None` on a row the nightly has not rewritten since the column was
    /// added; such a game gets no live score rather than a guessed one.
    pub source_home_is_away: Option<bool>,
}

/// The broadcast listing of each game in `game_ids` that has one.
pub async fn get_live_listing_keys(
    pool: &PgPool,
    game_ids: &[Uuid],
) -> Result<Vec<LiveListingKey>, sqlx::Error> {
    sqlx::query_as::<_, LiveListingKey>(
        r#"
        SELECT b.game_id, b.source_event_id,
               COALESCE(b.tip_date, g.game_date) AS listing_date,
               b.source_home_is_away
        FROM game_broadcasts b
        JOIN games g ON g.id = b.game_id
        WHERE b.game_id = ANY($1)
        "#,
    )
    .bind(game_ids)
    .fetch_all(pool)
    .await
}

/// The nearest dates before and after `date` that have any game, across
/// seasons, so the day picker can skip empty days (and the offseason).
pub async fn get_adjacent_game_dates(
    pool: &PgPool,
    date: NaiveDate,
) -> Result<(Option<NaiveDate>, Option<NaiveDate>), sqlx::Error> {
    sqlx::query_as(
        r#"
        SELECT
            (SELECT max(game_date) FROM games WHERE game_date < $1),
            (SELECT min(game_date) FROM games WHERE game_date > $1)
        "#,
    )
    .bind(date)
    .fetch_one(pool)
    .await
}

/// Materialized pre-game projections for one day's games, keyed by `game_id`.
/// The date-scoped twin of [`get_team_game_projections`].
pub async fn get_date_game_projections(
    pool: &PgPool,
    season: i32,
    date: NaiveDate,
) -> Result<HashMap<Uuid, StoredGameProjection>, sqlx::Error> {
    let rows = sqlx::query_as::<_, StoredGameProjection>(
        r#"
        SELECT game_id, home_team_id, projected_margin, home_win_prob,
               projected_home_score, projected_away_score
        FROM game_projections
        -- Every game the night of $2 can hold (see `get_schedule_games`).
        WHERE season = $1 AND game_date BETWEEN $2 AND $2 + 1
        "#,
    )
    .bind(season)
    .bind(date)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|r| (r.game_id, r)).collect())
}

/// Materialized projections for one day's UPCOMING games (#429), keyed by
/// `game_id`, in the same home-frame shape as [`StoredGameProjection`]. A row
/// can outlive its game's tipoff until the next nightly moves the game into
/// `game_projections`; read in that window it is the pre-game projection.
pub async fn get_date_upcoming_projections(
    pool: &PgPool,
    season: i32,
    date: NaiveDate,
) -> Result<HashMap<Uuid, StoredGameProjection>, sqlx::Error> {
    let rows = sqlx::query_as::<_, StoredGameProjection>(
        r#"
        SELECT game_id, home_team_id, projected_margin, home_win_prob,
               projected_home_score, projected_away_score
        FROM upcoming_game_projections
        -- Every game the night of $2 can hold (see `get_schedule_games`).
        WHERE season = $1 AND game_date BETWEEN $2 AND $2 + 1
        "#,
    )
    .bind(season)
    .bind(date)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|r| (r.game_id, r)).collect())
}

/// Materialized projections for a team's UPCOMING games (#429), keyed by
/// `game_id`, in the home frame like [`StoredGameProjection`].
///
/// The team page's half of the Schedule tab's read: since #514 an upcoming
/// row is the point-in-time projection at the nightly's date, which costs a
/// full point-in-time rebuild to make live, so a team page reads the stored
/// row and projects live only the games the nightly has not covered.
pub async fn get_team_upcoming_projections(
    pool: &PgPool,
    team_id: Uuid,
    season: i32,
) -> Result<HashMap<Uuid, StoredGameProjection>, sqlx::Error> {
    let rows = sqlx::query_as::<_, StoredGameProjection>(
        r#"
        SELECT game_id, home_team_id, projected_margin, home_win_prob,
               projected_home_score, projected_away_score
        FROM upcoming_game_projections
        WHERE season = $1 AND (home_team_id = $2 OR away_team_id = $2)
        "#,
    )
    .bind(season)
    .bind(team_id)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|r| (r.game_id, r)).collect())
}

/// Materialized upcoming projections for an explicit set of games, keyed by
/// `game_id` (#514). The ticker's read: a handful of games across many teams,
/// each of which would otherwise cost a point-in-time rebuild to project live.
pub async fn get_upcoming_projections_for_games(
    pool: &PgPool,
    game_ids: &[Uuid],
) -> Result<HashMap<Uuid, StoredGameProjection>, sqlx::Error> {
    if game_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query_as::<_, StoredGameProjection>(
        r#"
        SELECT game_id, home_team_id, projected_margin, home_win_prob,
               projected_home_score, projected_away_score
        FROM upcoming_game_projections
        WHERE game_id = ANY($1)
        "#,
    )
    .bind(game_ids)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|r| (r.game_id, r)).collect())
}

/// A game's projection as frozen before tipoff (`pregame_projections`), in the
/// frame of the row's own home team. Scores are NULL on a preseason projection,
/// which carries no tempo.
#[derive(Debug, Clone, Copy, FromRow)]
pub struct FrozenProjection {
    pub game_id: Uuid,
    pub home_team_id: Uuid,
    pub projected_margin: f64,
    pub home_win_prob: f64,
    pub projected_home_score: Option<i32>,
    pub projected_away_score: Option<i32>,
    pub is_preseason: bool,
}

impl FrozenProjection {
    /// Margin, win probability and the two scores, seen from the row's home
    /// team when `from_home`, else from its visitor.
    pub fn in_frame(&self, from_home: bool) -> (f64, f64, Option<i32>, Option<i32>) {
        if from_home {
            (
                self.projected_margin,
                self.home_win_prob,
                self.projected_home_score,
                self.projected_away_score,
            )
        } else {
            (
                -self.projected_margin,
                1.0 - self.home_win_prob,
                self.projected_away_score,
                self.projected_home_score,
            )
        }
    }
}

/// The frozen row for every PLAYED game of a season matching `scope`. A row
/// describes a matchup, so it is matched to its game by team, either way
/// round: `correct_swapped_games` can relabel home and away on a played game.
const FROZEN_PROJECTIONS: &str = r#"
    SELECT pp.game_id, pp.home_team_id, pp.projected_margin, pp.home_win_prob,
           pp.projected_home_score, pp.projected_away_score,
           pp.basis = 'preseason' AS is_preseason
    FROM pregame_projections pp
    JOIN games g ON g.id = pp.game_id
    WHERE pp.season = $1
      AND g.home_score IS NOT NULL AND g.away_score IS NOT NULL
      AND ((pp.home_team_id = g.home_team_id AND pp.away_team_id = g.away_team_id)
        OR (pp.home_team_id = g.away_team_id AND pp.away_team_id = g.home_team_id))
"#;

/// Frozen projections for a team's played games, keyed by `game_id`.
pub async fn get_team_frozen_projections(
    pool: &PgPool,
    team_id: Uuid,
    season: i32,
) -> Result<HashMap<Uuid, FrozenProjection>, sqlx::Error> {
    let query = format!("{FROZEN_PROJECTIONS} AND (pp.home_team_id = $2 OR pp.away_team_id = $2)");
    let rows = sqlx::query_as::<_, FrozenProjection>(&query)
        .bind(season)
        .bind(team_id)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(|r| (r.game_id, r)).collect())
}

/// Frozen projections for one night's played games, keyed by `game_id`.
pub async fn get_date_frozen_projections(
    pool: &PgPool,
    season: i32,
    date: NaiveDate,
) -> Result<HashMap<Uuid, FrozenProjection>, sqlx::Error> {
    // Every game the night of $2 can hold (see `get_schedule_games`), by the
    // game's date: the row's is stale if the game moved after its last freeze.
    let query = format!("{FROZEN_PROJECTIONS} AND g.game_date BETWEEN $2 AND $2 + 1");
    let rows = sqlx::query_as::<_, FrozenProjection>(&query)
        .bind(season)
        .bind(date)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(|r| (r.game_id, r)).collect())
}

/// A game's lines from both sources, in the game's own home frame.
#[derive(Debug, Default, Clone, Copy, FromRow)]
pub struct LineSources {
    pub home_spread: Option<f64>,
    pub home_moneyline: Option<i32>,
    pub away_moneyline: Option<i32>,
    pub total_line: Option<f64>,
    /// The primary source (`espn_game_lines`); the fields above are the
    /// fallback (`game_lines`).
    pub espn_spread: Option<f64>,
    pub espn_home_spread_odds: Option<i32>,
    pub espn_away_spread_odds: Option<i32>,
    pub espn_home_moneyline: Option<i32>,
    pub espn_away_moneyline: Option<i32>,
    pub espn_total: Option<f64>,
    pub espn_over_odds: Option<i32>,
    pub espn_under_odds: Option<i32>,
}

impl LineSources {
    /// Each market from the primary source, else the fallback. A price goes
    /// with its line, so a fallback line grades at the standard price.
    pub fn resolved(&self) -> crate::record::Lines {
        let espn_moneyline = self.espn_home_moneyline.zip(self.espn_away_moneyline);
        let (home_moneyline, away_moneyline) = match espn_moneyline {
            Some((h, a)) => (Some(h), Some(a)),
            None => (self.home_moneyline, self.away_moneyline),
        };
        let from_espn = |odds: Option<i32>, line: Option<f64>| odds.filter(|_| line.is_some());
        let spread_odds = |odds| from_espn(odds, self.espn_spread);
        crate::record::Lines {
            home_spread: self.espn_spread.or(self.home_spread),
            home_spread_odds: spread_odds(self.espn_home_spread_odds),
            away_spread_odds: spread_odds(self.espn_away_spread_odds),
            home_moneyline,
            away_moneyline,
            total: self.espn_total.or(self.total_line),
            over_odds: from_espn(self.espn_over_odds, self.espn_total),
            under_odds: from_espn(self.espn_under_odds, self.espn_total),
        }
    }
}

/// `LineSources`' columns over `l` (`game_lines`) and `e` (`espn_game_lines`),
/// with `home` the expression for the game's home team. Each table keeps the
/// side it was stated from, so both flip into the game's frame here.
pub fn line_columns(home: &str) -> String {
    format!(
        "CASE WHEN l.home_team_id = {home} THEN l.home_spread
              ELSE -l.home_spread END AS home_spread,
         CASE WHEN l.home_team_id = {home} THEN l.home_moneyline
              ELSE l.away_moneyline END AS home_moneyline,
         CASE WHEN l.home_team_id = {home} THEN l.away_moneyline
              ELSE l.home_moneyline END AS away_moneyline,
         l.total AS total_line,
         CASE WHEN e.home_team_id = {home} THEN e.home_spread
              ELSE -e.home_spread END AS espn_spread,
         CASE WHEN e.home_team_id = {home} THEN e.home_spread_odds
              ELSE e.away_spread_odds END AS espn_home_spread_odds,
         CASE WHEN e.home_team_id = {home} THEN e.away_spread_odds
              ELSE e.home_spread_odds END AS espn_away_spread_odds,
         CASE WHEN e.home_team_id = {home} THEN e.home_moneyline
              ELSE e.away_moneyline END AS espn_home_moneyline,
         CASE WHEN e.home_team_id = {home} THEN e.away_moneyline
              ELSE e.home_moneyline END AS espn_away_moneyline,
         e.total AS espn_total, e.over_odds AS espn_over_odds,
         e.under_odds AS espn_under_odds"
    )
}

#[derive(FromRow)]
struct GameLinesRow {
    game_id: Uuid,
    #[sqlx(flatten)]
    lines: LineSources,
}

/// One night's lines, resolved, keyed by `game_id`.
pub async fn get_date_lines(
    pool: &PgPool,
    season: i32,
    date: NaiveDate,
) -> Result<HashMap<Uuid, crate::record::Lines>, sqlx::Error> {
    let columns = line_columns("g.home_team_id");
    let query = format!(
        "SELECT g.id AS game_id, {columns}
           FROM games g
           LEFT JOIN game_lines l ON l.game_id = g.id
           LEFT JOIN espn_game_lines e ON e.game_id = g.id
          -- Every game the night of $2 can hold (see `get_schedule_games`).
          WHERE g.season = $1 AND g.game_date BETWEEN $2 AND $2 + 1
            AND (l.game_id IS NOT NULL OR e.game_id IS NOT NULL)"
    );
    let rows = sqlx::query_as::<_, GameLinesRow>(&query)
        .bind(season)
        .bind(date)
        .fetch_all(pool)
        .await?;
    Ok(rows
        .into_iter()
        .map(|r| (r.game_id, r.lines.resolved()))
        .collect())
}

/// One played game's frozen pregame projection, its result and its lines,
/// for grading the Schedule tab's predictions (`crate::record`).
#[derive(Debug, Clone, Copy, FromRow)]
pub struct PregameResultRow {
    pub game_id: Uuid,
    pub game_date: NaiveDate,
    /// The night the game is filed under ([`night_sql`]).
    pub night: NaiveDate,
    pub projected_margin: f64,
    pub home_win_prob: f64,
    pub projected_total: Option<f64>,
    pub is_preseason: bool,
    pub actual_margin: f64,
    pub actual_total: f64,
    #[sqlx(flatten)]
    pub lines: LineSources,
}

impl PregameResultRow {
    pub fn graded(&self) -> crate::record::GradedGame {
        let l = self.lines.resolved();
        crate::record::GradedGame {
            night: self.night,
            projected_margin: self.projected_margin,
            home_win_prob: self.home_win_prob,
            projected_total: self.projected_total,
            is_preseason: self.is_preseason,
            actual_margin: self.actual_margin,
            actual_total: self.actual_total,
            home_spread: l.home_spread,
            home_spread_odds: l.home_spread_odds,
            away_spread_odds: l.away_spread_odds,
            home_moneyline: l.home_moneyline,
            away_moneyline: l.away_moneyline,
            total_line: l.total,
            over_odds: l.over_odds,
            under_odds: l.under_odds,
        }
    }
}

/// Every played game of `season` up to `through` that carries a frozen
/// pregame projection, in the game's own home frame.
///
/// The frozen row keeps the home and away it was projected with, and a line
/// keeps the side the feed listed at home. A played game whose sides
/// `correct_swapped_games` relabelled since is flipped here rather than
/// dropped, matched on the teams, so both are graded against the teams they
/// were made for.
pub async fn get_pregame_results(
    pool: &PgPool,
    season: i32,
    through: NaiveDate,
) -> Result<Vec<PregameResultRow>, sqlx::Error> {
    let columns = line_columns("gr.home_team_id");
    let night = night_sql("g", "b");
    let query = format!(
        r#"
        WITH graded AS (
            SELECT g.id AS game_id, g.game_date, {night} AS night, g.home_team_id,
                   CASE WHEN pp.home_team_id = g.home_team_id THEN 1.0 ELSE -1.0 END AS dir,
                   pp.projected_margin, pp.home_win_prob, pp.basis,
                   (pp.projected_home_score + pp.projected_away_score)::float8 AS projected_total,
                   (g.home_score - g.away_score)::float8 AS actual_margin,
                   (g.home_score + g.away_score)::float8 AS actual_total
            FROM pregame_projections pp
            JOIN games g ON g.id = pp.game_id
            LEFT JOIN game_broadcasts b ON b.game_id = g.id
            WHERE pp.season = $1
              AND g.game_date <= $2
              AND g.home_score IS NOT NULL AND g.away_score IS NOT NULL
              AND ((pp.home_team_id = g.home_team_id AND pp.away_team_id = g.away_team_id)
                OR (pp.home_team_id = g.away_team_id AND pp.away_team_id = g.home_team_id))
        )
        SELECT gr.game_id, gr.game_date, gr.night,
               gr.dir * gr.projected_margin AS projected_margin,
               CASE WHEN gr.dir > 0 THEN gr.home_win_prob ELSE 1 - gr.home_win_prob END
                   AS home_win_prob,
               gr.projected_total,
               gr.basis = 'preseason' AS is_preseason,
               gr.actual_margin, gr.actual_total,
               {columns}
        FROM graded gr
        LEFT JOIN game_lines l ON l.game_id = gr.game_id
        LEFT JOIN espn_game_lines e ON e.game_id = gr.game_id
        ORDER BY gr.game_date, gr.game_id
        "#
    );
    sqlx::query_as::<_, PregameResultRow>(&query)
        .bind(season)
        .bind(through)
        .fetch_all(pool)
        .await
}

/// What the Schedule tab needs about a team, beside its preseason anchor
/// (`projection::fetch_preseason_adj_em_map`): its rating and rank (the board's,
/// from [`team_ratings_cte`]) and whether it has played yet.
#[derive(Debug, Clone, Copy, FromRow)]
pub struct TeamRatingInputs {
    pub team_id: Uuid,
    pub adj_em: Option<f64>,
    pub adj_em_rank: Option<i64>,
    pub has_played: bool,
    /// Date of the team's first completed game, `None` before it has played.
    /// A completed game on or before this date was played with nothing in
    /// the season to project it from but the preseason anchors.
    pub first_played: Option<NaiveDate>,
}

/// [`TeamRatingInputs`] for every team in a season, in one query.
pub async fn get_team_rating_inputs(
    pool: &PgPool,
    season: i32,
) -> Result<Vec<TeamRatingInputs>, sqlx::Error> {
    let ratings = team_ratings_cte("$1");
    let query = format!(
        r#"
        WITH {ratings}, played AS (
            SELECT team_id, min(game_date) AS first_played
            FROM (
                SELECT home_team_id AS team_id, game_date FROM games
                 WHERE season = $1 AND home_score IS NOT NULL AND away_score IS NOT NULL
                UNION ALL
                SELECT away_team_id, game_date FROM games
                 WHERE season = $1 AND home_score IS NOT NULL AND away_score IS NOT NULL
            ) completed
            GROUP BY team_id
        )
        SELECT
            t.id AS team_id,
            tr.adj_efficiency_margin AS adj_em,
            tr.adj_efficiency_margin_rank AS adj_em_rank,
            (p.team_id IS NOT NULL) AS has_played,
            p.first_played
        FROM teams t
        JOIN team_ratings tr ON tr.team_id = t.id
        LEFT JOIN played p ON p.team_id = t.id
        WHERE t.season = $1
        "#,
    );
    sqlx::query_as::<_, TeamRatingInputs>(&query)
        .bind(season)
        .fetch_all(pool)
        .await
}

// ---------------------------------------------------------------------------
// Player archetypes (Phase 5a)
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, FromRow)]
pub struct PlayerArchetypeRow {
    pub primary_class: String,
    pub secondary_class: Option<String>,
    pub primary_score: f64,
    pub secondary_score: Option<f64>,
    pub affinity_scores: JsonValue,
    pub cluster_id: i32,
    /// TRUE when this is a prior-season seed held during the cold-start window
    /// (the player hasn't cleared this season's >=10 GP gate yet), FALSE for a
    /// real current-season assignment. See `compute::compute_archetypes`.
    pub provisional: bool,
    /// For a provisional row, the season the label was carried over from
    /// (e.g. "2025 archetype"); NULL for a real current-season assignment.
    pub source_season: Option<i32>,
}

pub async fn get_player_archetype(
    pool: &PgPool,
    player_id: Uuid,
    season: i32,
) -> Result<Option<PlayerArchetypeRow>, sqlx::Error> {
    sqlx::query_as::<_, PlayerArchetypeRow>(
        r#"
        SELECT primary_class, secondary_class, primary_score, secondary_score,
               affinity_scores, cluster_id, provisional, source_season
        FROM player_archetypes
        WHERE player_id = $1 AND season = $2
        "#,
    )
    .bind(player_id)
    .bind(season)
    .fetch_optional(pool)
    .await
}

#[derive(Debug, Serialize, FromRow)]
pub struct SimilarPlayerRow {
    pub player_id: Uuid,
    /// The season this neighbour's row is drawn from. Equal to the requested
    /// season on the single-season path; on the cross-year path it is the
    /// neighbour's own year, and a cross-era list is unreadable without it.
    pub season: i32,
    pub name: String,
    pub team_id: Option<Uuid>,
    pub team_name: Option<String>,
    pub primary_class: String,
    pub secondary_class: Option<String>,
    /// Cold-start: TRUE when this candidate's label is a prior-season seed.
    pub provisional: bool,
    /// The season a provisional label was carried over from; NULL otherwise.
    pub source_season: Option<i32>,
    /// Euclidean distance in standardized feature space (0 = identical).
    pub distance: f64,
    /// Convenience: 1 / (1 + distance) — 1.0 is identical, decays smoothly.
    pub similarity: f64,
    /// TRUE when this neighbour is the TARGET HUMAN in a different season.
    /// Only reachable on the cross-year path (season-scoped UUIDs mean the
    /// target's other years are different `player_id`s). "Your closest comp is
    /// yourself, a year later" is a real result and is kept, but the caller
    /// has to be able to say so rather than passing it off as someone else.
    pub is_self: bool,
}

/// Nearest neighbours of `(player_id, season)` in the archetype feature space.
///
/// `cross_year = false` (the default) ranks only candidates from the same
/// season, which is the behaviour this endpoint has always had.
///
/// `cross_year = true` drops the season scope on the *candidate* side. That is
/// legitimate rather than an approximation: `archetype_models` holds one
/// distinct `feature_means` / `feature_stds` / `centroids` across all of its
/// season rows — the combined-cohort fit — so every season's `feature_vector`
/// is standardized against the same scaler and cross-era distances are already
/// commensurable. (What did drift is the underlying raw game: a 2026 player's
/// TS% z-score really is higher than a 2015 player's, so cross-era lists lean
/// same-era. That is signal about the sport, not a bug, and is disclosed in the
/// UI rather than neutralized here — era-neutralizing the vector would fork the
/// space the archetype model itself is fitted in.)
///
/// Two policies the cross-year path has to settle, both handled in SQL:
///
///  * **One slot per human.** The same player owns a row per season, and
///    without a dedupe one career can fill the whole top 10. The list answers
///    "who else plays like this", not "which season of him", so each human is
///    collapsed to their single nearest season (`DISTINCT ON`, ties broken
///    toward the later year). Identity is `torvik_pid` when present and
///    `natstat_id` otherwise — NatStat mints a fresh id on a team change, so a
///    natstat-only key would give a transfer one slot per school. (The ~4% of
///    rows with no Torvik link fall back to `natstat_id`, so a human who is
///    linked in one season and not another can still take two slots. That is
///    the same coverage gap `resolve_player_id_for_season` lives with, and it
///    costs a list slot rather than producing a wrong neighbour.)
///  * **The target's own other seasons stay in**, flagged `is_self`. They are
///    often the single best comp; what they must not do is masquerade as
///    somebody else.
///
/// Cost: ~280 ms end-to-end against 40,790 archetype rows locally, versus
/// ~22 ms single-season — a `LATERAL unnest` per row that no index helps, plus
/// the `torvik` collapse below. `k` is not the driver: k=50 costs the same as
/// k=10, because the whole table is scanned either way. Fine for an opt-in
/// toggle, not fine on a default path. If it has to get cheaper, the lever is
/// precomputing the neighbour lists, not tuning this query.
pub async fn get_similar_players(
    pool: &PgPool,
    player_id: Uuid,
    season: i32,
    limit: i64,
    cross_year: bool,
) -> Result<Vec<SimilarPlayerRow>, sqlx::Error> {
    let sql = if cross_year {
        r#"
        WITH torvik AS (
            -- One Torvik pid per (player, season), and the aggregate is not
            -- optional. `torvik_player_stats` is UNIQUE on (torvik_pid,
            -- season), NOT on (player_id, season): a few hundred (player,
            -- season) pairs carry two or three Torvik profiles for one human.
            -- Joining the raw table fans the target CTE out -- every distance
            -- multiplied by sqrt(n) and every output row duplicated n times --
            -- and hands one candidate n identities, which walks straight
            -- through the DISTINCT ON below. `min` because it is deterministic
            -- and, where the duplicate profiles co-occur across seasons, picks
            -- the same one every year. Where they DON'T co-occur -- a pid pair
            -- in one season, one of them alone in the next -- the pick shifts
            -- and that human takes two slots: 16 of the 269 multi-season
            -- duplicated humans locally, versus the ~4% with no Torvik link at
            -- all, so it is the smaller half of an already-accepted gap. Costs
            -- a list slot, never produces a wrong neighbour.
            SELECT player_id, season, min(torvik_pid) AS torvik_pid
            FROM torvik_player_stats
            WHERE player_id IS NOT NULL
            GROUP BY player_id, season
        ),
        target AS (
            SELECT
                pa.feature_vector AS fv,
                COALESCE('t' || tp.torvik_pid::text, 'n' || p.natstat_id) AS ident
            FROM player_archetypes pa
            JOIN players p ON p.id = pa.player_id
            LEFT JOIN torvik tp
                   ON tp.player_id = pa.player_id AND tp.season = pa.season
            WHERE pa.player_id = $1 AND pa.season = $2
        ),
        distances AS (
            SELECT
                pa.player_id,
                pa.season,
                pa.primary_class,
                pa.secondary_class,
                pa.provisional,
                pa.source_season,
                sqrt(SUM(POWER(pa_v::double precision - tg_v::double precision, 2))) AS distance
            FROM player_archetypes pa
            CROSS JOIN target
            CROSS JOIN LATERAL unnest(pa.feature_vector, target.fv) AS u(pa_v, tg_v)
            WHERE pa.player_id <> $1
            GROUP BY pa.player_id, pa.season, pa.primary_class, pa.secondary_class,
                     pa.provisional, pa.source_season
        ),
        identified AS (
            SELECT
                d.player_id,
                d.season,
                d.primary_class,
                d.secondary_class,
                d.provisional,
                d.source_season,
                d.distance,
                COALESCE(p.display_name, p.name) AS name,
                p.team_id,
                COALESCE('t' || tp.torvik_pid::text, 'n' || p.natstat_id) AS ident
            FROM distances d
            JOIN players p ON p.id = d.player_id
            LEFT JOIN torvik tp
                   ON tp.player_id = d.player_id AND tp.season = d.season
        ),
        nearest AS (
            SELECT DISTINCT ON (i.ident) i.*
            FROM identified i
            ORDER BY i.ident, i.distance ASC, i.season DESC
        )
        SELECT
            n.player_id,
            n.season,
            n.name,
            n.team_id,
            COALESCE(t.short_name, t.name) AS team_name,
            n.primary_class,
            n.secondary_class,
            n.provisional,
            n.source_season,
            n.distance,
            (1.0 / (1.0 + n.distance)) AS similarity,
            (n.ident = target.ident) AS is_self
        FROM nearest n
        CROSS JOIN target
        LEFT JOIN teams t ON t.id = n.team_id AND t.season = n.season
        ORDER BY n.distance ASC
        LIMIT $3
        "#
    } else {
        r#"
        WITH target AS (
            SELECT feature_vector AS fv
            FROM player_archetypes
            WHERE player_id = $1 AND season = $2
        ),
        candidates AS (
            SELECT
                pa.player_id,
                pa.primary_class,
                pa.secondary_class,
                pa.provisional,
                pa.source_season,
                sqrt(SUM(POWER(pa_v::double precision - tg_v::double precision, 2))) AS distance
            FROM player_archetypes pa
            CROSS JOIN target
            CROSS JOIN LATERAL unnest(pa.feature_vector, target.fv) AS u(pa_v, tg_v)
            WHERE pa.season = $2 AND pa.player_id <> $1
            GROUP BY pa.player_id, pa.primary_class, pa.secondary_class, pa.provisional, pa.source_season
        )
        SELECT
            c.player_id,
            $2::int AS season,
            COALESCE(p.display_name, p.name) AS name,
            p.team_id,
            COALESCE(t.short_name, t.name) AS team_name,
            c.primary_class,
            c.secondary_class,
            c.provisional,
            c.source_season,
            c.distance,
            (1.0 / (1.0 + c.distance)) AS similarity,
            FALSE AS is_self
        FROM candidates c
        JOIN players p ON p.id = c.player_id
        LEFT JOIN teams t ON t.id = p.team_id AND t.season = $2
        ORDER BY c.distance ASC
        LIMIT $3
        "#
    };

    sqlx::query_as::<_, SimilarPlayerRow>(sql)
        .bind(player_id)
        .bind(season)
        .bind(limit)
        .fetch_all(pool)
        .await
}

#[derive(Debug, Serialize, FromRow)]
pub struct ArchetypeCount {
    pub primary_class: String,
    pub count: i64,
    /// Sum of (minutes_per_game × games_played) across class members, scoped
    /// to the team / season being queried. Used by the team page to weight
    /// the distribution by who actually plays vs. who's on the bench.
    /// May be NULL on queries that don't compute it (e.g. season-wide counts).
    pub total_minutes: Option<f64>,
}

#[derive(Debug, Serialize, FromRow)]
pub struct ArchetypeExemplar {
    pub primary_class: String,
    pub player_id: Uuid,
    pub name: String,
    pub team_id: Option<Uuid>,
    pub team_name: Option<String>,
    pub primary_score: f64,
}

pub async fn get_archetype_exemplars(
    pool: &PgPool,
    season: i32,
    per_class: i64,
) -> Result<Vec<ArchetypeExemplar>, sqlx::Error> {
    // Rank within each class by CamPom — the site-wide canonical player
    // valuation. Surfaces the highest-impact (and most recognizable)
    // representatives, with the cluster `primary_score` as a tiebreaker so
    // ties resolve toward the purest cluster fit. Going by raw fit-purity
    // alone surfaced obscure role players.
    //
    // Torvik can have multiple rows per (player_id, season) for transfer
    // players (different torvik_pid per stint), so we pre-aggregate to one
    // row per player before joining — otherwise ROW_NUMBER counts the
    // duplicates and we end up with the same name twice in a class.
    sqlx::query_as::<_, ArchetypeExemplar>(
        r#"
        WITH torvik_dedup AS (
            SELECT player_id, MAX(COALESCE(cam_rating, cam_gbpm_v3_psos)) AS campom
            FROM torvik_player_stats
            WHERE season = $1 AND player_id IS NOT NULL
            GROUP BY player_id
        ),
        ranked AS (
            SELECT
                pa.primary_class,
                pa.primary_score,
                p.id AS player_id,
                COALESCE(p.display_name, p.name) AS name,
                p.team_id,
                COALESCE(t.short_name, t.name) AS team_name,
                ROW_NUMBER() OVER (
                    PARTITION BY pa.primary_class
                    ORDER BY tps.campom DESC NULLS LAST, pa.primary_score DESC
                ) AS rn
            FROM player_archetypes pa
            JOIN players p ON p.id = pa.player_id
            LEFT JOIN teams t ON t.id = p.team_id AND t.season = pa.season
            LEFT JOIN torvik_dedup tps ON tps.player_id = p.id
            -- Current-season labels only (real or live-inferred): a label
            -- carried over from a prior season must never surface as a class
            -- exemplar.
            WHERE pa.season = $1 AND pa.source <> 'prior_season'
        )
        SELECT primary_class, player_id, name, team_id, team_name, primary_score
        FROM ranked
        WHERE rn <= $2
        ORDER BY primary_class, rn
        "#,
    )
    .bind(season)
    .bind(per_class)
    .fetch_all(pool)
    .await
}

#[derive(Debug, Serialize, FromRow)]
pub struct ArchetypeClassSummary {
    pub primary_class: String,
    pub count: i64,
    /// Members whose label is an early-season read from a partial sample
    /// (`source = 'current_partial'`, under 10 games). Zero outside a live season.
    pub early_count: i64,
    /// Mean CamPom across cluster members. Used for ordering archetypes from
    /// most to least impactful on the glossary page.
    pub mean_campom: Option<f64>,
}

pub async fn get_archetype_class_summary(
    pool: &PgPool,
    season: i32,
) -> Result<Vec<ArchetypeClassSummary>, sqlx::Error> {
    // Pre-dedupe Torvik to one row per player_id — transfer players can have
    // multiple torvik_pid stints for the same season, which would inflate
    // COUNT(*) and skew AVG(campom) when joined directly.
    sqlx::query_as::<_, ArchetypeClassSummary>(
        r#"
        WITH torvik_dedup AS (
            SELECT player_id, AVG(COALESCE(cam_rating, cam_gbpm_v3_psos)) AS campom
            FROM torvik_player_stats
            WHERE season = $1 AND player_id IS NOT NULL
            GROUP BY player_id
        )
        SELECT
            pa.primary_class,
            COUNT(*) AS count,
            COUNT(*) FILTER (WHERE pa.source = 'current_partial') AS early_count,
            AVG(tps.campom) AS mean_campom
        FROM player_archetypes pa
        LEFT JOIN torvik_dedup tps ON tps.player_id = pa.player_id
        -- Current-season labels only (real or live-inferred); prior-season
        -- carry-overs are excluded from the glossary class counts/means.
        WHERE pa.season = $1 AND pa.source <> 'prior_season'
        GROUP BY pa.primary_class
        ORDER BY mean_campom DESC NULLS LAST
        "#,
    )
    .bind(season)
    .fetch_all(pool)
    .await
}

/// Per-class roster breakdown for one team, indexed against the D-I-wide
/// minute-weighted distribution.
///
/// `index = team_share / d1_share`: values above 1 mean the team is loaded
/// with that class relative to the league, values below 1 mean light. All
/// classes present in the season's clustering are returned, including ones
/// the team has zero minutes of (so under-indexed and missing classes are
/// detectable).
#[derive(Debug, Serialize, FromRow)]
pub struct ArchetypeShare {
    pub primary_class: String,
    pub team_count: i64,
    pub team_minutes: f64,
    pub team_share: f64,
    pub d1_share: f64,
    pub index: Option<f64>,
}

pub async fn get_team_archetype_index(
    pool: &PgPool,
    team_id: Uuid,
    season: i32,
) -> Result<Vec<ArchetypeShare>, sqlx::Error> {
    // Each player contributes their minutes to two classes: their primary at
    // 1.0× and their secondary at 0.5×. This captures hybrid players (e.g.
    // a Druid clustered with Sorcerer secondary still pulls some weight to
    // Sorcerer) without going all the way to a full affinity-vector mix.
    // Both team and D-I aggregates use the same weighting so the comparison
    // stays apples-to-apples.
    sqlx::query_as::<_, ArchetypeShare>(
        r#"
        WITH player_min AS (
            SELECT
                pa.player_id,
                pa.primary_class,
                pa.secondary_class,
                p.team_id,
                COALESCE(pss.minutes_per_game * pss.games_played, 0) AS minutes
            FROM player_archetypes pa
            JOIN players p ON p.id = pa.player_id
            LEFT JOIN player_season_stats pss
                ON pss.player_id = p.id
               AND pss.season = pa.season
               AND pss.team_id = p.team_id
            -- Current-season labels only (real or live-inferred): aggregate
            -- distributions exclude prior-season carry-overs.
            WHERE pa.season = $2 AND pa.source <> 'prior_season'
        ),
        weighted AS (
            SELECT player_id, primary_class AS class, team_id,
                   minutes AS weighted_minutes
            FROM player_min
            UNION ALL
            SELECT player_id, secondary_class AS class, team_id,
                   minutes * 0.5 AS weighted_minutes
            FROM player_min
            WHERE secondary_class IS NOT NULL
        ),
        team_min AS (
            SELECT
                class AS primary_class,
                COUNT(DISTINCT player_id) AS team_count,
                SUM(weighted_minutes) AS team_minutes
            FROM weighted
            WHERE team_id = $1
            GROUP BY class
        ),
        d1_min AS (
            SELECT
                class AS primary_class,
                SUM(weighted_minutes) AS d1_minutes
            FROM weighted
            GROUP BY class
        ),
        joined AS (
            SELECT
                d.primary_class,
                COALESCE(t.team_count, 0) AS team_count,
                COALESCE(t.team_minutes, 0.0) AS team_minutes,
                d.d1_minutes
            FROM d1_min d
            LEFT JOIN team_min t ON t.primary_class = d.primary_class
        )
        SELECT
            primary_class,
            team_count,
            team_minutes,
            CASE
                WHEN SUM(team_minutes) OVER () > 0
                    THEN team_minutes / SUM(team_minutes) OVER ()
                ELSE 0.0
            END AS team_share,
            CASE
                WHEN SUM(d1_minutes) OVER () > 0
                    THEN d1_minutes / SUM(d1_minutes) OVER ()
                ELSE 0.0
            END AS d1_share,
            CASE
                WHEN SUM(d1_minutes) OVER () > 0
                     AND SUM(team_minutes) OVER () > 0
                     AND d1_minutes > 0
                    THEN (team_minutes / SUM(team_minutes) OVER ())
                       / (d1_minutes / SUM(d1_minutes) OVER ())
                ELSE NULL
            END AS index
        FROM joined
        ORDER BY team_minutes DESC NULLS LAST
        "#,
    )
    .bind(team_id)
    .bind(season)
    .fetch_all(pool)
    .await
}

/// Bulk variant of `get_team_archetype_index`: returns the same per-class
/// distribution for every team in `team_ids` in a single round-trip.
///
/// **Not consumed by any production scoring surface** — kept for ad-hoc
/// validation work (e.g. `training/validate_archetype_balance.py`
/// regresses team AdjEM against per-team archetype-balance metrics
/// across all D-I) and for the upcoming archetype visualization layer
/// (Phase 5b — Team Compare's side-by-side distribution view). The
/// roster-fit chip that originally drove this query was reverted after
/// the balance-is-good prior failed to validate; see
/// `docs/archetype_balance_finding.md`.
///
/// Weighting matches the single-team query: primary 1.0× + secondary
/// 0.5×, both for team and D-I aggregates. Classes a team has zero
/// minutes in do not appear as rows; callers should treat absence as
/// `index = 0.0`.
pub async fn get_archetype_distributions_for_teams(
    pool: &PgPool,
    team_ids: &[Uuid],
    season: i32,
) -> Result<HashMap<Uuid, Vec<ArchetypeShare>>, sqlx::Error> {
    if team_ids.is_empty() {
        return Ok(HashMap::new());
    }

    #[derive(FromRow)]
    struct Row {
        team_id: Uuid,
        primary_class: String,
        team_count: i64,
        team_minutes: f64,
        team_share: f64,
        d1_share: f64,
        index: Option<f64>,
    }

    let rows: Vec<Row> = sqlx::query_as::<_, Row>(
        r#"
        WITH player_min AS (
            SELECT
                pa.player_id,
                pa.primary_class,
                pa.secondary_class,
                p.team_id,
                COALESCE(pss.minutes_per_game * pss.games_played, 0) AS minutes
            FROM player_archetypes pa
            JOIN players p ON p.id = pa.player_id
            LEFT JOIN player_season_stats pss
                ON pss.player_id = p.id
               AND pss.season = pa.season
               AND pss.team_id = p.team_id
            -- Current-season labels only (real or live-inferred): aggregate
            -- distributions exclude prior-season carry-overs.
            WHERE pa.season = $2 AND pa.source <> 'prior_season'
        ),
        weighted AS (
            SELECT player_id, primary_class AS class, team_id,
                   minutes AS weighted_minutes
            FROM player_min
            UNION ALL
            SELECT player_id, secondary_class AS class, team_id,
                   minutes * 0.5 AS weighted_minutes
            FROM player_min
            WHERE secondary_class IS NOT NULL
        ),
        team_class AS (
            SELECT
                team_id,
                class,
                COUNT(DISTINCT player_id) AS team_count,
                SUM(weighted_minutes) AS team_minutes
            FROM weighted
            WHERE team_id = ANY($1)
            GROUP BY team_id, class
        ),
        team_totals AS (
            SELECT team_id, SUM(team_minutes) AS team_total
            FROM team_class
            GROUP BY team_id
        ),
        d1_class AS (
            SELECT class, SUM(weighted_minutes) AS d1_minutes
            FROM weighted
            GROUP BY class
        ),
        d1_total AS (
            SELECT SUM(weighted_minutes) AS d1_total FROM weighted
        )
        SELECT
            tc.team_id,
            tc.class AS primary_class,
            tc.team_count,
            tc.team_minutes,
            CASE
                WHEN tt.team_total > 0
                    THEN tc.team_minutes / tt.team_total
                ELSE 0.0
            END AS team_share,
            CASE
                WHEN dt.d1_total > 0
                    THEN d1c.d1_minutes / dt.d1_total
                ELSE 0.0
            END AS d1_share,
            CASE
                WHEN tt.team_total > 0 AND dt.d1_total > 0 AND d1c.d1_minutes > 0
                    THEN (tc.team_minutes / tt.team_total)
                       / (d1c.d1_minutes / dt.d1_total)
                ELSE NULL
            END AS index
        FROM team_class tc
        JOIN team_totals tt ON tt.team_id = tc.team_id
        JOIN d1_class d1c ON d1c.class = tc.class
        CROSS JOIN d1_total dt
        ORDER BY tc.team_id, tc.team_minutes DESC
        "#,
    )
    .bind(team_ids)
    .bind(season)
    .fetch_all(pool)
    .await?;

    let mut out: HashMap<Uuid, Vec<ArchetypeShare>> = HashMap::new();
    for row in rows {
        out.entry(row.team_id).or_default().push(ArchetypeShare {
            primary_class: row.primary_class,
            team_count: row.team_count,
            team_minutes: row.team_minutes,
            team_share: row.team_share,
            d1_share: row.d1_share,
            index: row.index,
        });
    }
    Ok(out)
}

/// Per-class D-I-wide share of weighted minutes for the given season.
///
/// Same `weighted` CTE as `get_team_archetype_index` (primary 1.0× +
/// secondary 0.5×), but aggregated over the entire league with no team
/// filter. Returns `primary_class → share` where shares sum to 1.0
/// across the 12 classes (modulo NULL-secondary players who only
/// contribute to their primary).
///
/// **Not consumed by any production scoring surface** — paired with
/// `roster_fit::build_projected_class_minutes` for the projected-roster
/// fit pipeline, which is preserved for the upcoming archetype
/// visualization layer (Phase 5b). See `docs/archetype_balance_finding.md`
/// for why archetype balance was investigated and dropped as a scoring
/// signal on the transfer surface.
pub async fn get_d1_archetype_shares(
    pool: &PgPool,
    season: i32,
) -> Result<HashMap<String, f64>, sqlx::Error> {
    #[derive(FromRow)]
    struct Row {
        primary_class: String,
        share: f64,
    }
    let rows: Vec<Row> = sqlx::query_as::<_, Row>(
        r#"
        WITH player_min AS (
            SELECT
                pa.player_id,
                pa.primary_class,
                pa.secondary_class,
                COALESCE(pss.minutes_per_game * pss.games_played, 0) AS minutes
            FROM player_archetypes pa
            JOIN players p ON p.id = pa.player_id
            LEFT JOIN player_season_stats pss
                ON pss.player_id = p.id
               AND pss.season = pa.season
               AND pss.team_id = p.team_id
            -- Current-season labels only (prior-season carry-overs excluded).
            WHERE pa.season = $1 AND pa.source <> 'prior_season'
        ),
        weighted AS (
            SELECT primary_class AS class, minutes AS weighted_minutes
            FROM player_min
            UNION ALL
            SELECT secondary_class AS class, minutes * 0.5 AS weighted_minutes
            FROM player_min
            WHERE secondary_class IS NOT NULL
        ),
        d1_class AS (
            SELECT class, SUM(weighted_minutes) AS class_min
            FROM weighted
            GROUP BY class
        ),
        d1_total AS (
            SELECT SUM(weighted_minutes) AS total FROM weighted
        )
        SELECT
            d1c.class AS primary_class,
            CASE WHEN dt.total > 0 THEN d1c.class_min / dt.total ELSE 0.0 END AS share
        FROM d1_class d1c
        CROSS JOIN d1_total dt
        "#,
    )
    .bind(season)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| (r.primary_class, r.share))
        .collect())
}

// ---------------------------------------------------------------------------
// Prior meetings between two teams (Phase 4b — Predict page Previous Matchups)
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, FromRow)]
pub struct PriorMeetingHeadline {
    pub game_id: Uuid,
    pub game_date: NaiveDate,
    pub home_team_id: Option<Uuid>,
    pub home_team_name: Option<String>,
    pub away_team_id: Option<Uuid>,
    pub away_team_name: Option<String>,
    pub home_score: Option<i32>,
    pub away_score: Option<i32>,
    pub is_neutral_site: bool,
    pub is_postseason: Option<bool>,
}

#[derive(Debug, Serialize, FromRow)]
pub struct TeamGameBox {
    pub game_id: Uuid,
    pub team_id: Uuid,
    pub points: Option<i32>,
    pub fgm: Option<i32>,
    pub fga: Option<i32>,
    pub tpm: Option<i32>,
    pub tpa: Option<i32>,
    pub ftm: Option<i32>,
    pub fta: Option<i32>,
    pub off_rebounds: Option<i32>,
    pub total_rebounds: Option<i32>,
    pub assists: Option<i32>,
    pub steals: Option<i32>,
    pub blocks: Option<i32>,
    pub turnovers: Option<i32>,
    pub fouls: Option<i32>,
}

#[derive(Debug, Serialize, FromRow)]
pub struct PlayerGameBox {
    pub game_id: Uuid,
    pub player_id: Uuid,
    pub player_name: String,
    pub team_id: Uuid,
    pub starter: Option<bool>,
    pub minutes: Option<f64>,
    pub points: Option<i32>,
    pub fgm: Option<i32>,
    pub fga: Option<i32>,
    pub tpm: Option<i32>,
    pub tpa: Option<i32>,
    pub ftm: Option<i32>,
    pub fta: Option<i32>,
    pub off_rebounds: Option<i32>,
    pub def_rebounds: Option<i32>,
    pub total_rebounds: Option<i32>,
    pub assists: Option<i32>,
    pub steals: Option<i32>,
    pub blocks: Option<i32>,
    pub turnovers: Option<i32>,
    pub fouls: Option<i32>,
    pub game_score: Option<f64>,
}

/// Completed games between `team_a` and `team_b` in the given season,
/// regardless of which side hosted. Newest first. Returns the headline only —
/// box-score details are fetched separately so the caller can skip them when
/// the meeting list is empty.
pub async fn get_prior_meetings(
    pool: &PgPool,
    team_a: Uuid,
    team_b: Uuid,
    season: i32,
) -> Result<Vec<PriorMeetingHeadline>, sqlx::Error> {
    sqlx::query_as::<_, PriorMeetingHeadline>(
        r#"
        SELECT
            g.id AS game_id,
            g.game_date,
            g.home_team_id,
            COALESCE(ht.short_name, ht.name) AS home_team_name,
            g.away_team_id,
            COALESCE(at.short_name, at.name) AS away_team_name,
            g.home_score,
            g.away_score,
            g.is_neutral_site,
            g.is_postseason
        FROM games g
        LEFT JOIN teams ht ON ht.id = g.home_team_id AND ht.season = g.season
        LEFT JOIN teams at ON at.id = g.away_team_id AND at.season = g.season
        WHERE g.season = $3
          AND g.home_score IS NOT NULL
          AND (
              (g.home_team_id = $1 AND g.away_team_id = $2)
              OR (g.home_team_id = $2 AND g.away_team_id = $1)
          )
        ORDER BY g.game_date DESC, g.id
        "#,
    )
    .bind(team_a)
    .bind(team_b)
    .bind(season)
    .fetch_all(pool)
    .await
}

/// Team-level box-score rows for a set of game IDs. Both sides of each game
/// are returned (so the caller groups by `game_id` to assemble per-game
/// pairs). Empty input → empty result, no DB round-trip.
pub async fn get_team_game_boxes(
    pool: &PgPool,
    game_ids: &[Uuid],
) -> Result<Vec<TeamGameBox>, sqlx::Error> {
    if game_ids.is_empty() {
        return Ok(Vec::new());
    }
    sqlx::query_as::<_, TeamGameBox>(
        r#"
        SELECT
            game_id, team_id,
            points, fgm, fga, tpm, tpa, ftm, fta,
            off_rebounds, total_rebounds, assists, steals, blocks, turnovers, fouls
        FROM team_game_stats
        WHERE game_id = ANY($1)
        "#,
    )
    .bind(game_ids)
    .fetch_all(pool)
    .await
}

/// Player-level box-score rows for a set of game IDs. Includes every player
/// who appears in `player_game_stats` for those games (both teams, all
/// minutes). Caller filters by team and minutes as needed.
pub async fn get_player_game_boxes(
    pool: &PgPool,
    game_ids: &[Uuid],
) -> Result<Vec<PlayerGameBox>, sqlx::Error> {
    if game_ids.is_empty() {
        return Ok(Vec::new());
    }
    sqlx::query_as::<_, PlayerGameBox>(
        r#"
        SELECT
            pgs.game_id,
            pgs.player_id,
            COALESCE(p.display_name, p.name) AS player_name,
            pgs.team_id,
            pgs.starter,
            pgs.minutes,
            pgs.points,
            pgs.fgm, pgs.fga,
            pgs.tpm, pgs.tpa,
            pgs.ftm, pgs.fta,
            pgs.off_rebounds, pgs.def_rebounds, pgs.total_rebounds,
            pgs.assists, pgs.steals, pgs.blocks, pgs.turnovers, pgs.fouls,
            pgs.game_score
        FROM player_game_stats pgs
        JOIN players p ON p.id = pgs.player_id
        WHERE pgs.game_id = ANY($1)
        ORDER BY pgs.team_id, pgs.minutes DESC NULLS LAST
        "#,
    )
    .bind(game_ids)
    .fetch_all(pool)
    .await
}

/// One player's line from a single game, with the context a "lines of the
/// night" post needs: the result, the player's season high going in, and
/// their season CAM and archetype.
#[derive(Debug, Clone, Serialize, FromRow)]
pub struct TopPerformance {
    pub game_id: Uuid,
    pub game_date: NaiveDate,
    pub player_id: Uuid,
    pub player_name: String,
    pub class_year: Option<String>,
    pub position: Option<String>,
    pub team_id: Uuid,
    pub team_name: String,
    pub opponent_id: Option<Uuid>,
    pub opponent_name: Option<String>,
    pub team_score: Option<i32>,
    pub opponent_score: Option<i32>,
    pub minutes: Option<f64>,
    pub points: Option<i32>,
    pub total_rebounds: Option<i32>,
    pub assists: Option<i32>,
    pub steals: Option<i32>,
    pub blocks: Option<i32>,
    pub turnovers: Option<i32>,
    pub fgm: Option<i32>,
    pub fga: Option<i32>,
    pub tpm: Option<i32>,
    pub tpa: Option<i32>,
    pub ftm: Option<i32>,
    pub fta: Option<i32>,
    pub game_score: f64,
    /// Most points in any earlier game this season; `None` for a debut.
    pub prior_season_high_points: Option<i32>,
    pub campom: Option<f64>,
    pub archetype: Option<String>,
}

/// The best individual lines from games dated `date`, by game score.
pub async fn get_top_performances(
    pool: &PgPool,
    season: i32,
    date: NaiveDate,
    limit: i64,
) -> Result<Vec<TopPerformance>, sqlx::Error> {
    sqlx::query_as::<_, TopPerformance>(
        r#"
        SELECT
            g.id AS game_id,
            g.game_date,
            pgs.player_id,
            COALESCE(p.display_name, p.name) AS player_name,
            p.class_year,
            p.position,
            pgs.team_id,
            COALESCE(t.short_name, t.name) AS team_name,
            o.id AS opponent_id,
            COALESCE(o.short_name, o.name) AS opponent_name,
            CASE WHEN pgs.team_id = g.home_team_id THEN g.home_score ELSE g.away_score END
                AS team_score,
            CASE WHEN pgs.team_id = g.home_team_id THEN g.away_score ELSE g.home_score END
                AS opponent_score,
            pgs.minutes,
            pgs.points,
            pgs.total_rebounds,
            pgs.assists,
            pgs.steals,
            pgs.blocks,
            pgs.turnovers,
            pgs.fgm, pgs.fga,
            pgs.tpm, pgs.tpa,
            pgs.ftm, pgs.fta,
            pgs.game_score,
            (
                SELECT MAX(prev.points)
                FROM player_game_stats prev
                JOIN games pg ON pg.id = prev.game_id
                WHERE prev.player_id = pgs.player_id
                  AND pg.season = g.season
                  AND pg.game_date < g.game_date
            ) AS prior_season_high_points,
            tps.campom,
            pa.primary_class AS archetype
        FROM player_game_stats pgs
        JOIN games g ON g.id = pgs.game_id
        JOIN players p ON p.id = pgs.player_id
        JOIN teams t ON t.id = pgs.team_id
        LEFT JOIN teams o
               ON o.id = CASE WHEN pgs.team_id = g.home_team_id
                              THEN g.away_team_id ELSE g.home_team_id END
        -- One Torvik profile per player: the table is unique on
        -- (torvik_pid, season), and a few humans carry two.
        LEFT JOIN LATERAL (
            SELECT COALESCE(x.cam_rating, x.cam_gbpm_v3_psos) AS campom
            FROM torvik_player_stats x
            WHERE x.player_id = pgs.player_id AND x.season = g.season
            ORDER BY x.torvik_pid
            LIMIT 1
        ) tps ON TRUE
        LEFT JOIN player_archetypes pa
               ON pa.player_id = pgs.player_id AND pa.season = g.season
        WHERE g.season = $1
          AND g.game_date = $2
          AND g.home_score IS NOT NULL
          AND pgs.game_score IS NOT NULL
        ORDER BY pgs.game_score DESC
        LIMIT $3
        "#,
    )
    .bind(season)
    .bind(date)
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// Everything the matchup social card draws: the two teams, their records,
/// the score once final, and the pregame projection.
///
/// The projection is the one captured before tipoff in `pregame_snapshots`
/// (migration 062), else the nightly's `upcoming_game_projections` row while
/// the game is still ahead. Never `game_projections`: for a finished game that
/// row is rebuilt nightly from aggregates that include the result.
#[derive(Debug, Clone, FromRow)]
pub struct MatchupCard {
    pub game_date: NaiveDate,
    pub season: i32,
    pub home_name: String,
    pub away_name: String,
    pub home_score: Option<i32>,
    pub away_score: Option<i32>,
    pub is_neutral_site: bool,
    pub overtime: Option<String>,
    pub home_wins: Option<i32>,
    pub home_losses: Option<i32>,
    pub away_wins: Option<i32>,
    pub away_losses: Option<i32>,
    /// Our rank before tipoff when the bot captured one, else today's rank
    /// by adjusted efficiency margin, else (before anyone has played) the
    /// preseason projection's.
    pub home_rank: Option<i32>,
    pub away_rank: Option<i32>,
    pub home_win_prob: Option<f64>,
    pub projected_home_score: Option<i32>,
    pub projected_away_score: Option<i32>,
    /// Preseason anchors, for the preseason-only projection when neither
    /// stored projection exists (a team that has not played yet).
    pub home_preseason_adj_em: Option<f32>,
    pub away_preseason_adj_em: Option<f32>,
}

pub async fn get_matchup_card(
    pool: &PgPool,
    game_id: Uuid,
) -> Result<Option<MatchupCard>, sqlx::Error> {
    let ratings = team_ratings_cte("(SELECT season FROM games WHERE id = $1)");
    let query = format!(
        r#"
        WITH {ratings}, rated AS (
            SELECT team_id, adj_efficiency_margin_rank::INT AS r
            FROM team_ratings
            WHERE adj_efficiency_margin IS NOT NULL
        ), pre AS (
            SELECT team_id, RANK() OVER (ORDER BY projected_adj_em DESC)::INT AS r
            FROM team_preseason_projection
            WHERE season = (SELECT season FROM games WHERE id = $1)
        )
        SELECT
            g.game_date,
            g.season,
            COALESCE(ht.short_name, ht.name) AS home_name,
            COALESCE(at.short_name, at.name) AS away_name,
            g.home_score,
            g.away_score,
            g.is_neutral_site,
            g.overtime,
            hs.wins AS home_wins, hs.losses AS home_losses,
            aws.wins AS away_wins, aws.losses AS away_losses,
            COALESCE(ps.home_rank, hr.r, hpr.r) AS home_rank,
            COALESCE(ps.away_rank, ar.r, apr.r) AS away_rank,
            hp.projected_adj_em AS home_preseason_adj_em,
            ap.projected_adj_em AS away_preseason_adj_em,
            COALESCE(
                ps.home_win_prob,
                CASE WHEN g.home_score IS NULL THEN
                    CASE WHEN ug.home_team_id = g.home_team_id
                         THEN ug.home_win_prob ELSE 1 - ug.home_win_prob END
                END
            ) AS home_win_prob,
            COALESCE(
                ps.projected_home_score,
                CASE WHEN g.home_score IS NULL THEN
                    CASE WHEN ug.home_team_id = g.home_team_id
                         THEN ug.projected_home_score ELSE ug.projected_away_score END
                END
            ) AS projected_home_score,
            COALESCE(
                ps.projected_away_score,
                CASE WHEN g.home_score IS NULL THEN
                    CASE WHEN ug.home_team_id = g.home_team_id
                         THEN ug.projected_away_score ELSE ug.projected_home_score END
                END
            ) AS projected_away_score
        FROM games g
        JOIN teams ht ON ht.id = g.home_team_id
        JOIN teams at ON at.id = g.away_team_id
        LEFT JOIN team_season_stats hs ON hs.team_id = g.home_team_id AND hs.season = g.season
        LEFT JOIN team_season_stats aws ON aws.team_id = g.away_team_id AND aws.season = g.season
        LEFT JOIN pregame_snapshots ps ON ps.game_id = g.id
        LEFT JOIN upcoming_game_projections ug ON ug.game_id = g.id
        LEFT JOIN rated hr ON hr.team_id = g.home_team_id
        LEFT JOIN rated ar ON ar.team_id = g.away_team_id
        LEFT JOIN pre hpr ON hpr.team_id = g.home_team_id
        LEFT JOIN pre apr ON apr.team_id = g.away_team_id
        LEFT JOIN team_preseason_projection hp
               ON hp.team_id = g.home_team_id AND hp.season = g.season
        LEFT JOIN team_preseason_projection ap
               ON ap.team_id = g.away_team_id AND ap.season = g.season
        WHERE g.id = $1
        "#,
    );
    sqlx::query_as::<_, MatchupCard>(&query)
        .bind(game_id)
        .fetch_optional(pool)
        .await
}

/// A team's headline numbers for the team social card: rating and rank once
/// the season has games, the preseason projection and its rank either way.
#[derive(Debug, Clone, FromRow)]
pub struct TeamCard {
    pub name: String,
    pub conference: Option<String>,
    pub wins: Option<i32>,
    pub losses: Option<i32>,
    pub adj_em: Option<f64>,
    pub adj_em_rank: Option<i64>,
    pub preseason_adj_em: Option<f32>,
    pub preseason_rank: Option<i64>,
}

pub async fn get_team_card(
    pool: &PgPool,
    team_id: Uuid,
    season: i32,
) -> Result<Option<TeamCard>, sqlx::Error> {
    let ratings = team_ratings_cte("$2");
    let query = format!(
        r#"
        WITH {ratings}, rated AS (
            SELECT team_id, adj_efficiency_margin, adj_efficiency_margin_rank AS r
            FROM team_ratings
            WHERE adj_efficiency_margin IS NOT NULL
        ), pre AS (
            SELECT team_id, projected_adj_em,
                   RANK() OVER (ORDER BY projected_adj_em DESC) AS r
            FROM team_preseason_projection
            WHERE season = $2
        )
        SELECT
            COALESCE(t.short_name, t.name) AS name,
            t.conference,
            tss.wins, tss.losses,
            rated.adj_efficiency_margin AS adj_em,
            rated.r AS adj_em_rank,
            pre.projected_adj_em AS preseason_adj_em,
            pre.r AS preseason_rank
        FROM teams t
        LEFT JOIN team_season_stats tss ON tss.team_id = t.id AND tss.season = t.season
        LEFT JOIN rated ON rated.team_id = t.id
        LEFT JOIN pre ON pre.team_id = t.id
        WHERE t.id = $1 AND t.season = $2
        "#,
    );
    sqlx::query_as::<_, TeamCard>(&query)
        .bind(team_id)
        .bind(season)
        .fetch_optional(pool)
        .await
}

// ---------------------------------------------------------------------------
// Coaches — Coach-Above-Expectation (CAE) leaderboard + detail (PR3 surfacing)
//
// Pure read-path over the precomputed tables from migrations 024/025
// (`coaches`, `coach_seasons`, `coach_ratings`, `coach_season_cae`). No live
// inference: the per-season residuals already store `actual_adjem` and
// `projection`, so even the sparkline runs zero predictions. The HEADLINE
// rating is `cae_shrunk` (raw EB-shrunk), never `cae_raw_mean` — see the
// migration 025 comments and ROADMAP Phase 6 display contract.
// ---------------------------------------------------------------------------

/// One row of the `/coaches` leaderboard: a coach's career-level shrunk CAE
/// plus the most-recent team they coached (for context / a clickable link).
#[derive(Debug, Serialize, FromRow)]
pub struct CoachLeaderboardRow {
    pub coach_id: Uuid,
    pub name: String,
    /// Headline rating — raw EB-shrunk CAE. Default leaderboard sort key.
    pub cae_shrunk: f64,
    /// Unshrunk mean (transparency only; never the headline).
    pub cae_raw_mean: f64,
    /// Prestige-adjusted (projection-quartile-de-biased) shrunk value — a
    /// conservative lower bound, surfaced as a secondary column/toggle.
    pub cae_adj_shrunk: f64,
    /// Season-centered shrunk value — COMPARISON-ONLY (each season's mean
    /// residual removed for era-neutral cross-coach ranking; not an absolute
    /// "how much" measure). Surfaced as a secondary column, never the sort key.
    pub cae_centered_shrunk: f64,
    /// n / (n + k) ∈ [0,1] — the shrinkage weight, shown so thin tenures read
    /// as low-confidence.
    pub reliability: f64,
    pub ci_low: f64,
    pub ci_high: f64,
    pub n_seasons: i32,
    pub first_season: i32,
    pub last_season: i32,
    /// Career mean of the team's actual AdjEM / AdjO / AdjD across the coach's
    /// scored seasons — DISPLAY-ONLY team-strength context ("who delivers strong,
    /// tough-schedule teams"; AdjEM is opponent-adjusted, so SOS is baked in).
    /// NULL when no scored season resolved to a `team_season_stats` row. These
    /// columns must NEVER feed projections: raw AdjEM *is* the projection target,
    /// so round-tripping it is direct leakage (see ROADMAP "Coach rankings").
    pub career_adj_em: Option<f64>,
    pub career_adj_o: Option<f64>,
    pub career_adj_d: Option<f64>,
    /// Evaluative composite `z(cae_shrunk) + z(career_adj_em)` over the qualified
    /// leaderboard population — an alternate "results + overperformance" sort, a
    /// lens not a truth. Computed in Rust post-fetch via [`apply_career_blend`],
    /// so it carries `#[sqlx(default)]` (no backing column) and is `None` until
    /// populated (degenerate populations leave it `None`).
    #[sqlx(default)]
    pub blend: Option<f64>,
    /// The team shown in the leaderboard's "Team" column. When the query is
    /// season-scoped this is the team the coach held *that* season; otherwise
    /// their most recent scored team. NULL if no matched team row.
    pub last_team_id: Option<Uuid>,
    pub last_team_name: Option<String>,
    /// The season of `last_team_*`, so the team link deep-links to the right
    /// season-scoped page. NULL when there's no matched team.
    pub last_team_season: Option<i32>,
    /// Conference of `last_team_*` (the coach's most recent, or season-scoped,
    /// team) — display + search only. NULL when there's no matched team or the
    /// team carries no conference label.
    pub conference: Option<String>,
}

/// Populate the display-only `blend` lens on a set of career leaderboard rows:
/// `z(cae_shrunk) + z(career_adj_em)`, z-scored over the supplied (already
/// qualified) population. This is an *evaluative* composite — "results +
/// overperformance" — NOT a rigorous metric, and it must NEVER reach a
/// projection: it contains raw AdjEM, the forecast's own target.
///
/// INVARIANT: `rows` must be the **complete** qualified board, not a truncated
/// page — the z-scores are only meaningful over the full population. The
/// frontend satisfies this by requesting the full board (limit 1000 vs ~690
/// all-time coaches); the caller must not blend a page cut short by `limit` (see
/// the guard in `coach_leaderboard`).
pub fn apply_career_blend(rows: &mut [CoachLeaderboardRow]) {
    apply_blend(
        rows,
        |r| r.cae_shrunk,
        |r| r.career_adj_em,
        |r, b| {
            r.blend = b;
        },
    );
}

/// The single-season analog of [`apply_career_blend`]: `z(cae_raw) +
/// z(actual_adjem)` over that season's board. Same "results + overperformance"
/// lens, same display-only / never-a-projection-input wall — just unshrunk
/// (single seasons carry no tenure to shrink over).
pub fn apply_season_blend(rows: &mut [CoachSeasonLeaderboardRow]) {
    apply_blend(
        rows,
        |r| r.cae_raw,
        |r| Some(r.actual_adjem),
        |r, b| r.blend = b,
    );
}

/// Z-score the supplied population on two axes — a CAE term and an AdjEM term —
/// and write their sum back via `set_blend`. Generic over the row type so the
/// career and single-season boards share one definition.
///
/// Rows whose AdjEM term is `None` (no matched team row) contribute only the CAE
/// z-term (AdjEM treated as the population average). A degenerate population
/// (n < 2 or zero variance in a term) zeroes that term; if both terms are
/// undefined every `blend` is left untouched at its `None` default.
fn apply_blend<T>(
    rows: &mut [T],
    cae_of: impl Fn(&T) -> f64,
    adjem_of: impl Fn(&T) -> Option<f64>,
    set_blend: impl Fn(&mut T, Option<f64>),
) {
    if rows.len() < 2 {
        return;
    }
    let (mu_cae, sd_cae) = population_mean_std(rows.iter().map(&cae_of));
    let (mu_em, sd_em) = population_mean_std(rows.iter().filter_map(&adjem_of));
    // Nothing to score on — leave every `blend` at its `None` default.
    if sd_cae.is_none() && sd_em.is_none() {
        return;
    }
    for r in rows.iter_mut() {
        let z_cae = sd_cae.map_or(0.0, |sd| (cae_of(r) - mu_cae) / sd);
        let z_em = match (adjem_of(r), sd_em) {
            (Some(em), Some(sd)) => (em - mu_em) / sd,
            _ => 0.0,
        };
        set_blend(r, Some(z_cae + z_em));
    }
}

/// Population mean and population standard deviation of a sample. `sd` is `None`
/// when there are fewer than two values or the variance is 0 — the cases where a
/// z-score is undefined; callers treat a `None` sd as a 0 contribution.
fn population_mean_std(vals: impl Iterator<Item = f64>) -> (f64, Option<f64>) {
    let v: Vec<f64> = vals.collect();
    let n = v.len() as f64;
    if v.is_empty() {
        return (0.0, None);
    }
    let mu = v.iter().sum::<f64>() / n;
    if v.len() < 2 {
        return (mu, None);
    }
    let var = v.iter().map(|x| (x - mu).powi(2)).sum::<f64>() / n;
    let sd = var.sqrt();
    (mu, (sd > 0.0).then_some(sd))
}

/// Career leaderboard ranked by `cae_shrunk` DESC. The CAE rating is always
/// career-aggregated; `season`, when set, scopes the *list* to coaches who
/// actually coached that season (and shows that season's team), so the navbar
/// season picker is meaningful without changing the rating semantics. `None`
/// season = all-time. `min_seasons` defaults to 3 at the API layer (thin
/// tenures shrink toward 0 and would otherwise top the board on noise); `limit`
/// caps the page size.
pub async fn get_coach_leaderboard(
    pool: &PgPool,
    min_seasons: i32,
    limit: i64,
    season: Option<i32>,
) -> Result<Vec<CoachLeaderboardRow>, sqlx::Error> {
    sqlx::query_as::<_, CoachLeaderboardRow>(
        r#"
        SELECT
            c.id            AS coach_id,
            c.canonical_name AS name,
            cr.cae_shrunk,
            cr.cae_raw_mean,
            cr.cae_adj_shrunk,
            cr.cae_centered_shrunk,
            cr.reliability,
            cr.ci_low,
            cr.ci_high,
            cr.n_seasons,
            cr.first_season,
            cr.last_season,
            st.career_adj_em,
            st.career_adj_o,
            st.career_adj_d,
            lt.team_id      AS last_team_id,
            lt.team_name    AS last_team_name,
            lt.team_season  AS last_team_season,
            lt.conference   AS conference
        FROM coach_ratings cr
        JOIN coaches c ON c.id = cr.coach_id
        -- Display-only team-strength means over the coach's scored seasons.
        -- coach_season_cae carries (team_natstat_id, season); resolve each to
        -- the season-scoped team_season_stats via the cross-season natstat key.
        -- AdjEM is opponent-adjusted, so a strength sort inherently rewards hard
        -- schedules — no separate SOS term. NEVER fed back into projections.
        LEFT JOIN LATERAL (
            SELECT
                AVG(tss.adj_efficiency_margin) AS career_adj_em,
                AVG(tss.adj_offense)           AS career_adj_o,
                AVG(tss.adj_defense)           AS career_adj_d
            FROM coach_season_cae csc
            JOIN teams t2 ON t2.natstat_id = csc.team_natstat_id AND t2.season = csc.season
            JOIN team_season_stats tss ON tss.team_id = t2.id AND tss.season = csc.season
            WHERE csc.coach_id = cr.coach_id
        ) st ON TRUE
        LEFT JOIN LATERAL (
            SELECT t.id AS team_id, cs.season AS team_season,
                   COALESCE(t.short_name, t.name) AS team_name,
                   t.conference
            FROM coach_seasons cs
            -- Resolve the team through (team_natstat_id, season), not `cs.team_id`:
            -- the coach ingest writes a season it has no team rows for yet with
            -- `team_id` NULL, and nothing back-fills it until the next run.
            JOIN teams t ON t.natstat_id = cs.team_natstat_id AND t.season = cs.season
            WHERE cs.coach_id = c.id
            -- Prefer the selected season's team when scoped; else most recent.
            ORDER BY (CASE WHEN $3::int IS NOT NULL AND cs.season = $3 THEN 0 ELSE 1 END),
                     cs.season DESC
            LIMIT 1
        ) lt ON TRUE
        WHERE cr.n_seasons >= $1
          AND (
            $3::int IS NULL
            OR EXISTS (
              SELECT 1 FROM coach_seasons cs2
              WHERE cs2.coach_id = c.id AND cs2.season = $3
            )
          )
        -- canonical_name breaks exact-tie CAE so paging/order is stable.
        ORDER BY cr.cae_shrunk DESC, c.canonical_name
        LIMIT $2
        "#,
    )
    .bind(min_seasons)
    .bind(limit)
    .bind(season)
    .fetch_all(pool)
    .await
}

/// One row of the *season* leaderboard (the "This season" toggle): a coach's
/// single-season CAE for the selected year, ranked by `cae_raw` DESC. This view
/// is noisier than the career board on purpose — single-season residuals are
/// mostly noise (which is why the career view shrinks them) — so it reads as a
/// "who overachieved this year" board, not a trustworthy rating.
#[derive(Debug, Serialize, FromRow)]
pub struct CoachSeasonLeaderboardRow {
    pub coach_id: Uuid,
    pub name: String,
    pub season: i32,
    pub team_id: Option<Uuid>,
    pub team_name: Option<String>,
    pub actual_adjem: f64,
    pub projection: f64,
    pub cae_raw: f64,
    pub cae_debiased: f64,
    /// Season-centered residual — comparison-only (this season's mean removed).
    pub cae_centered: f64,
    /// That season's team AdjO / AdjD — DISPLAY-ONLY strength context next to the
    /// stored `actual_adjem` (the season's AdjEM). NULL when the team row didn't
    /// resolve. Same no-leakage wall as the career columns.
    pub adj_offense: Option<f64>,
    pub adj_defense: Option<f64>,
    /// Single-season "results + overperformance" lens — `z(cae_raw) +
    /// z(actual_adjem)` over this season's board. Computed in Rust post-fetch via
    /// [`apply_season_blend`], so it carries `#[sqlx(default)]` (no backing
    /// column) and stays `None` on degenerate boards. Display-only.
    #[sqlx(default)]
    pub blend: Option<f64>,
    pub is_new_hc: Option<bool>,
    /// That season's team conference — display + search only. NULL when the team
    /// row didn't resolve or carries no conference label.
    pub conference: Option<String>,
}

/// Single-season CAE leaderboard for `season`, ranked by raw residual DESC.
pub async fn get_coach_season_leaderboard(
    pool: &PgPool,
    season: i32,
    limit: i64,
) -> Result<Vec<CoachSeasonLeaderboardRow>, sqlx::Error> {
    sqlx::query_as::<_, CoachSeasonLeaderboardRow>(
        r#"
        SELECT
            c.id            AS coach_id,
            c.canonical_name AS name,
            csc.season,
            tm.team_id,
            tm.team_name,
            csc.actual_adjem,
            csc.projection,
            csc.cae_raw,
            csc.cae_debiased,
            csc.cae_centered,
            ts.adj_offense,
            ts.adj_defense,
            tm.is_new_hc,
            tm.conference
        FROM coach_season_cae csc
        JOIN coaches c ON c.id = csc.coach_id
        -- Dedup the coach_seasons join to ONE team row: coachdict carries
        -- redundant name variants for some teams (e.g. "Tennessee Martin" +
        -- "UT Martin", "Saint Joseph's" + "St. Joseph's"), which would otherwise
        -- fan a coach out to two leaderboard rows — one with the matched team,
        -- one with an unmatched (NULL) team. Prefer the matched variant.
        LEFT JOIN LATERAL (
            SELECT t.id AS team_id, cs.is_new_hc,
                   COALESCE(t.short_name, t.name) AS team_name,
                   t.conference
            FROM coach_seasons cs
            -- Resolve the team through (team_natstat_id, season), not `cs.team_id`:
            -- the coach ingest writes a season it has no team rows for yet with
            -- `team_id` NULL, and nothing back-fills it until the next run.
            LEFT JOIN teams t ON t.natstat_id = cs.team_natstat_id AND t.season = cs.season
            WHERE cs.coach_id = csc.coach_id AND cs.season = csc.season
            ORDER BY (t.id IS NOT NULL) DESC, cs.coachdict_team_name
            LIMIT 1
        ) tm ON TRUE
        -- That season's AdjO/AdjD via the cross-season natstat key (display-only
        -- strength context; AdjEM is already stored as actual_adjem).
        LEFT JOIN teams t2 ON t2.natstat_id = csc.team_natstat_id AND t2.season = csc.season
        LEFT JOIN team_season_stats ts ON ts.team_id = t2.id AND ts.season = csc.season
        WHERE csc.season = $1
        ORDER BY csc.cae_raw DESC, c.canonical_name
        LIMIT $2
        "#,
    )
    .bind(season)
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// Seasons that have scored CAE rows — used to constrain the navbar season
/// picker on the /coaches page to the metric's coverage (2016–2026 today),
/// newest first. The leaderboard is bounded by roster-projection coverage, not
/// coachdict coverage.
pub async fn get_coach_cae_seasons(pool: &PgPool) -> Result<Vec<i32>, sqlx::Error> {
    let rows: Vec<(i32,)> = sqlx::query_as(
        r#"
        SELECT DISTINCT season FROM coach_season_cae ORDER BY season DESC
        "#,
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|(s,)| s).collect())
}

/// Career-level rating row for the coach detail page header.
#[derive(Debug, Serialize, FromRow)]
pub struct CoachRating {
    pub coach_id: Uuid,
    pub name: String,
    pub cae_shrunk: f64,
    pub cae_raw_mean: f64,
    pub cae_adj_shrunk: f64,
    pub cae_adj_mean: f64,
    /// Season-centered career value — comparison-only (era-neutral ranking).
    pub cae_centered_shrunk: f64,
    pub cae_centered_mean: f64,
    pub reliability: f64,
    pub ci_low: f64,
    pub ci_high: f64,
    pub n_seasons: i32,
    pub first_season: i32,
    pub last_season: i32,
    /// Career-mean team AdjEM / AdjO / AdjD across scored seasons — DISPLAY-ONLY
    /// team-strength context for the detail header. NULL when no scored season
    /// resolved to a `team_season_stats` row. Same hard wall as the leaderboard
    /// columns: never an input to any projection.
    pub career_adj_em: Option<f64>,
    pub career_adj_o: Option<f64>,
    pub career_adj_d: Option<f64>,
}

/// One scored (coach, team, season) — the detail-page sparkline + season table.
/// `actual_adjem`/`projection`/`cae_raw` are stored columns (no inference).
#[derive(Debug, Serialize, FromRow)]
pub struct CoachSeasonRow {
    pub season: i32,
    pub team_id: Option<Uuid>,
    pub team_name: Option<String>,
    /// That season's actual team AdjEM. `None` only when the team row didn't
    /// resolve to `team_season_stats` (D-I-transition years, ghost rows).
    /// Present even for *ungraded* seasons — the actual is always known; it's
    /// the projection/CAE that's missing.
    pub actual_adjem: Option<f64>,
    /// Roster-only projection. `None` for **ungraded** seasons — teams the
    /// roster projection dropped (too-thin / heavy-portal-rebuild rosters below
    /// `MIN_QUALIFYING_FOR_PROJECTION`), so no CAE could be computed.
    pub projection: Option<f64>,
    /// Raw CAE (actual − projection). `None` ⇔ ungraded season (no projection).
    pub cae_raw: Option<f64>,
    pub cae_debiased: Option<f64>,
    /// Season-centered residual — comparison-only (this season's mean removed).
    pub cae_centered: Option<f64>,
    /// That season's team AdjO / AdjD — DISPLAY-ONLY strength context next to the
    /// stored `actual_adjem` (which is the season's AdjEM). NULL when the team
    /// row didn't resolve. Same no-leakage wall as the career columns.
    pub adj_offense: Option<f64>,
    pub adj_defense: Option<f64>,
    /// Whether this was the coach's first season at the team (PR E flag).
    pub is_new_hc: Option<bool>,
}

/// One coach's canonical display name. `None` when the id isn't in `coaches`.
/// Sourced independently of `coach_ratings` so the detail page can title a coach
/// who has *only* ungraded seasons (no career rating) — those pages became
/// reachable when `get_coach_seasons` started listing ungraded seasons.
pub async fn get_coach_name(pool: &PgPool, coach_id: Uuid) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar::<_, String>("SELECT canonical_name FROM coaches WHERE id = $1")
        .bind(coach_id)
        .fetch_optional(pool)
        .await
}

/// The career rating for one coach. `None` when the coach exists in `coaches`
/// but never landed in the scored backtest (no `coach_ratings` row).
pub async fn get_coach_rating(
    pool: &PgPool,
    coach_id: Uuid,
) -> Result<Option<CoachRating>, sqlx::Error> {
    sqlx::query_as::<_, CoachRating>(
        r#"
        SELECT
            c.id            AS coach_id,
            c.canonical_name AS name,
            cr.cae_shrunk,
            cr.cae_raw_mean,
            cr.cae_adj_shrunk,
            cr.cae_adj_mean,
            cr.cae_centered_shrunk,
            cr.cae_centered_mean,
            cr.reliability,
            cr.ci_low,
            cr.ci_high,
            cr.n_seasons,
            cr.first_season,
            cr.last_season,
            st.career_adj_em,
            st.career_adj_o,
            st.career_adj_d
        FROM coach_ratings cr
        JOIN coaches c ON c.id = cr.coach_id
        -- Display-only team-strength means (see get_coach_leaderboard for the
        -- join rationale and the no-leakage wall).
        LEFT JOIN LATERAL (
            SELECT
                AVG(tss.adj_efficiency_margin) AS career_adj_em,
                AVG(tss.adj_offense)           AS career_adj_o,
                AVG(tss.adj_defense)           AS career_adj_d
            FROM coach_season_cae csc
            JOIN teams t2 ON t2.natstat_id = csc.team_natstat_id AND t2.season = csc.season
            JOIN team_season_stats tss ON tss.team_id = t2.id AND tss.season = csc.season
            WHERE csc.coach_id = cr.coach_id
        ) st ON TRUE
        WHERE cr.coach_id = $1
        "#,
    )
    .bind(coach_id)
    .fetch_optional(pool)
    .await
}

/// Per-season CAE rows for one coach, oldest → newest (the sparkline order).
pub async fn get_coach_seasons(
    pool: &PgPool,
    coach_id: Uuid,
) -> Result<Vec<CoachSeasonRow>, sqlx::Error> {
    let query = format!(
        r#"
        -- Drive off `coach_seasons` (the authoritative roster of every season a
        -- coach worked) rather than `coach_season_cae` (graded seasons only), so
        -- seasons the roster projection couldn't score — heavy-portal rebuilds
        -- below MIN_QUALIFYING_FOR_PROJECTION, e.g. Olen's New Mexico 2026,
        -- McCollum's Drake 2025 — still surface as team entries with the grade
        -- columns left NULL. CAE is descriptive coverage, not a gap in their
        -- career; the detail page renders these rows as "not scored".
        --
        -- DISTINCT ON (season) collapses the coachdict name-variant duplicates
        -- (Shulman, Donahue, Gallagher, …), preferring the row whose team_id
        -- resolved — same dedup the old LATERAL did.
        SELECT DISTINCT ON (cs.season)
            cs.season,
            t.id AS team_id,
            COALESCE(t.short_name, t.name) AS team_name,
            -- A graded row shows the numbers the grade was computed against, so
            -- actual minus projection reads across it. An ungraded season, which
            -- includes the one in progress, shows the team's rating.
            COALESCE(csc.actual_adjem, {em}) AS actual_adjem,
            csc.projection,
            csc.cae_raw,
            csc.cae_debiased,
            csc.cae_centered,
            CASE WHEN csc.actual_adjem IS NOT NULL THEN ts.adj_offense ELSE {off} END
                AS adj_offense,
            CASE WHEN csc.actual_adjem IS NOT NULL THEN ts.adj_defense ELSE {def} END
                AS adj_defense,
            cs.is_new_hc
        FROM coach_seasons cs
        -- The team through (team_natstat_id, season), not `cs.team_id`: the
        -- coach ingest writes a season it has no team rows for yet with
        -- `team_id` NULL, and nothing back-fills it until the next run, so the
        -- season being played showed no team (#530 fixed the team card).
        LEFT JOIN teams t ON t.natstat_id = cs.team_natstat_id AND t.season = cs.season
        -- That season's actual AdjEM / AdjO / AdjD (display-only strength
        -- context).
        LEFT JOIN team_season_stats ts ON ts.team_id = t.id AND ts.season = cs.season
        LEFT JOIN coach_season_cae csc
            ON csc.coach_id = cs.coach_id AND csc.season = cs.season
        WHERE cs.coach_id = $1
          -- Only seasons that have actually been played. The coach ingest also
          -- writes the *upcoming* projection season (max-played + 1, team_id
          -- NULL) so the Future tab can show the incoming HC, but those rows
          -- would render here as a "—" team / "not scored" phantom — exclude
          -- them until the season is played (then its teams exist to join).
          AND cs.season <= (SELECT MAX(season) FROM games WHERE season IS NOT NULL)
        ORDER BY cs.season, (t.id IS NOT NULL) DESC, cs.coachdict_team_name
        "#,
        em = stored_rating("ts", "adj_efficiency_margin"),
        off = stored_rating("ts", "adj_offense"),
        def = stored_rating("ts", "adj_defense"),
    );
    sqlx::query_as::<_, CoachSeasonRow>(&query)
        .bind(coach_id)
        .fetch_all(pool)
        .await
}

/// The coach of a given (season-scoped) team, plus their career rating if one
/// exists. Powers the dedicated `GET /api/teams/{id}/coach` card route — kept
/// OFF the slow `team_detail` projection-loop path on purpose. Rating fields
/// are `Option` because a coach can lack a `coach_ratings` row.
#[derive(Debug, Serialize, FromRow)]
pub struct TeamCoachCard {
    pub coach_id: Uuid,
    pub name: String,
    /// First season at this team (the PR E new-head-coach flag). NULL when the
    /// prior season's coach is unknown.
    pub is_new_hc: Option<bool>,
    pub cae_shrunk: Option<f64>,
    pub reliability: Option<f64>,
    pub ci_low: Option<f64>,
    pub ci_high: Option<f64>,
    pub n_seasons: Option<i32>,
    pub first_season: Option<i32>,
    pub last_season: Option<i32>,
}

/// Look up the coach for one season-scoped team UUID. `None` when coachdict
/// has no entry for that (team, season) — e.g. an unmatched team-season.
pub async fn get_team_coach(
    pool: &PgPool,
    team_id: Uuid,
) -> Result<Option<TeamCoachCard>, sqlx::Error> {
    sqlx::query_as::<_, TeamCoachCard>(
        r#"
        SELECT
            c.id            AS coach_id,
            c.canonical_name AS name,
            cs.is_new_hc,
            cr.cae_shrunk,
            cr.reliability,
            cr.ci_low,
            cr.ci_high,
            cr.n_seasons,
            cr.first_season,
            cr.last_season
        -- Join on the program and season, not `cs.team_id`: the coach ingest
        -- writes a season it has no team rows for yet with `team_id` NULL and
        -- only `team_natstat_id` set, so a `team_id` join hid the card for
        -- every team in the season being played.
        FROM teams t
        JOIN coach_seasons cs
          ON cs.team_natstat_id = t.natstat_id AND cs.season = t.season
        JOIN coaches c ON c.id = cs.coach_id
        LEFT JOIN coach_ratings cr ON cr.coach_id = c.id
        WHERE t.id = $1
        -- A team can have two coach_seasons rows (coachdict name variants) that
        -- resolve to the same coach but may differ on is_new_hc; pick
        -- deterministically, preferring a row with a known flag.
        ORDER BY (cs.is_new_hc IS NOT NULL) DESC, cs.coachdict_team_name
        LIMIT 1
        "#,
    )
    .bind(team_id)
    .fetch_optional(pool)
    .await
}

#[cfg(test)]
mod pregame_result_tests {
    use super::*;

    fn row() -> PregameResultRow {
        PregameResultRow {
            game_id: Uuid::nil(),
            game_date: NaiveDate::from_ymd_opt(2026, 11, 2).unwrap(),
            night: NaiveDate::from_ymd_opt(2026, 11, 2).unwrap(),
            projected_margin: -20.0,
            home_win_prob: 0.05,
            projected_total: Some(150.0),
            is_preseason: false,
            actual_margin: -43.0,
            actual_total: 181.0,
            lines: LineSources {
                home_spread: Some(-27.5),
                home_moneyline: Some(-10000),
                away_moneyline: Some(1650),
                total_line: Some(155.0),
                ..Default::default()
            },
        }
    }

    #[test]
    fn with_no_primary_line_the_fallback_grades_at_the_standard_price() {
        let g = row().graded();
        assert_eq!(g.home_spread, Some(-27.5));
        assert_eq!(g.home_moneyline, Some(-10000));
        assert_eq!(g.total_line, Some(155.0));
        assert_eq!(g.home_spread_odds, None);
    }

    #[test]
    fn the_primary_line_wins_market_by_market() {
        let mut r = row();
        r.lines.espn_spread = Some(-25.5);
        r.lines.espn_home_spread_odds = Some(-108);
        r.lines.espn_away_spread_odds = Some(-112);
        r.lines.espn_home_moneyline = Some(-9000);
        // No away price: the moneyline falls back whole, never half and half.
        let g = r.graded();
        assert_eq!(g.home_spread, Some(-25.5));
        assert_eq!(g.home_spread_odds, Some(-108));
        assert_eq!(g.home_moneyline, Some(-10000));
        assert_eq!(g.away_moneyline, Some(1650));
        assert_eq!(g.total_line, Some(155.0));
    }

    /// Florida A&M listed at home: the feed had them -28.5 and -10000, every
    /// book had Florida St. The primary source is the one graded.
    #[test]
    fn the_primary_source_wins_when_the_two_name_opposite_favourites() {
        let mut r = row();
        r.lines.home_spread = Some(-28.5);
        r.lines.espn_spread = Some(28.5);
        r.lines.espn_home_moneyline = Some(3500);
        r.lines.espn_away_moneyline = Some(-20000);
        let l = r.lines.resolved();
        assert_eq!(l.home_spread, Some(28.5));
        assert_eq!(l.home_moneyline, Some(3500));
    }
}

#[cfg(test)]
mod player_list_floor_tests {
    use super::*;

    #[test]
    fn the_list_floor_drops_only_while_teams_cannot_clear_it() {
        assert_eq!(player_list_min_games(None), 1);
        assert_eq!(player_list_min_games(Some(1.0)), 1);
        assert_eq!(player_list_min_games(Some(OPENING_MEDIAN_GAMES)), 1);
        assert_eq!(player_list_min_games(Some(7.5)), 1);
        assert_eq!(
            player_list_min_games(Some(PLAYER_LIST_FLOOR_MEDIAN_GAMES)),
            5
        );
        assert_eq!(player_list_min_games(Some(31.0)), 5);
    }

    #[test]
    fn percentile_floor_rises_with_the_season_to_its_cap() {
        // Nothing played yet, and the first night of a season.
        assert_eq!(percentile_min_games_at(None), 1);
        assert_eq!(percentile_min_games_at(Some(0.0)), 1);
        assert_eq!(percentile_min_games_at(Some(1.0)), 1);
        // Half of a typical team's games, rounded up.
        assert_eq!(percentile_min_games_at(Some(2.0)), 1);
        assert_eq!(percentile_min_games_at(Some(3.0)), 2);
        assert_eq!(percentile_min_games_at(Some(8.5)), 5);
        // The cap, reached mid-season. 24 is the shortest finished season
        // (2021): this is what keeps past seasons' percentiles unchanged.
        assert_eq!(percentile_min_games_at(Some(19.0)), 10);
        assert_eq!(percentile_min_games_at(Some(24.0)), 10);
        assert_eq!(percentile_min_games_at(Some(33.0)), 10);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(cae_shrunk: f64, career_adj_em: Option<f64>) -> CoachLeaderboardRow {
        CoachLeaderboardRow {
            coach_id: Uuid::nil(),
            name: String::new(),
            cae_shrunk,
            cae_raw_mean: 0.0,
            cae_adj_shrunk: 0.0,
            cae_centered_shrunk: 0.0,
            reliability: 0.0,
            ci_low: 0.0,
            ci_high: 0.0,
            n_seasons: 0,
            first_season: 0,
            last_season: 0,
            career_adj_em,
            career_adj_o: None,
            career_adj_d: None,
            blend: None,
            last_team_id: None,
            last_team_name: None,
            last_team_season: None,
            conference: None,
        }
    }

    #[test]
    fn blend_is_sum_of_two_zscores() {
        // Two coaches, opposite on both axes — the blend is z(CAE)+z(AdjEM).
        // With two symmetric points the population z-scores are ±1 each, so the
        // blend is ±2.
        let mut rows = vec![row(4.0, Some(20.0)), row(-4.0, Some(-20.0))];
        apply_career_blend(&mut rows);
        assert!((rows[0].blend.unwrap() - 2.0).abs() < 1e-9);
        assert!((rows[1].blend.unwrap() + 2.0).abs() < 1e-9);
    }

    #[test]
    fn missing_adjem_contributes_only_cae_term() {
        // The coach with no career AdjEM gets the CAE z-term only (AdjEM term 0).
        let mut rows = vec![row(4.0, None), row(-4.0, Some(-20.0)), row(0.0, Some(20.0))];
        apply_career_blend(&mut rows);
        // CAE population is {4,-4,0}: mean 0, sd = sqrt(32/3). z(4) for row 0.
        let sd_cae = (32.0_f64 / 3.0).sqrt();
        let expected = 4.0 / sd_cae; // AdjEM term is 0 — no career_adj_em.
        assert!((rows[0].blend.unwrap() - expected).abs() < 1e-9);
    }

    fn season_row(cae_raw: f64, actual_adjem: f64) -> CoachSeasonLeaderboardRow {
        CoachSeasonLeaderboardRow {
            coach_id: Uuid::nil(),
            name: String::new(),
            season: 2026,
            team_id: None,
            team_name: None,
            actual_adjem,
            projection: 0.0,
            cae_raw,
            cae_debiased: 0.0,
            cae_centered: 0.0,
            adj_offense: None,
            adj_defense: None,
            blend: None,
            is_new_hc: None,
            conference: None,
        }
    }

    #[test]
    fn season_blend_sums_cae_and_adjem_zscores() {
        // actual_adjem is always present on the season board, so both terms
        // contribute for every row. Two symmetric points → blend ±2.
        let mut rows = vec![season_row(8.0, 30.0), season_row(-8.0, -30.0)];
        apply_season_blend(&mut rows);
        assert!((rows[0].blend.unwrap() - 2.0).abs() < 1e-9);
        assert!((rows[1].blend.unwrap() + 2.0).abs() < 1e-9);
    }

    #[test]
    fn degenerate_population_leaves_blend_none() {
        // A single row can't be z-scored — blend stays None.
        let mut rows = vec![row(3.0, Some(10.0))];
        apply_career_blend(&mut rows);
        assert!(rows[0].blend.is_none());

        // Zero variance in both terms — every term undefined, blend stays None.
        let mut flat = vec![row(2.0, Some(5.0)), row(2.0, Some(5.0))];
        apply_career_blend(&mut flat);
        assert!(flat.iter().all(|r| r.blend.is_none()));
    }
}
