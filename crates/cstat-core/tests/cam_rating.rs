//! The CAM shown while a season is played is display only, and a finished
//! season is exactly the stat. The projection models train on
//! `cam_gbpm_v3_psos`, so a rating that reached a finished season would change
//! what a reader sees without changing what the models learned from.
//!
//! Gated `#[ignore]`: needs a local DB with `compute` run. Run:
//!   DATABASE_URL=... cargo test -p cstat-core --test cam_rating -- --ignored --nocapture

use cstat_core::compute::{CAM_FRESHMAN_PRIOR_GAMES, CAM_PRIOR_GAMES, FULL_SEASON_GAMES};
use cstat_core::queries::{self, OPENING_MEDIAN_GAMES, PlayerSortField};
use sqlx::postgres::PgPoolOptions;

/// The first two weeks of a season used to list nobody: a five-game floor no
/// team could clear yet. Skips quietly when no season is opening.
#[tokio::test]
#[ignore]
async fn an_opening_season_lists_players_on_the_rating() {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    let pool = PgPoolOptions::new().connect(&url).await.unwrap();
    let season: i32 = sqlx::query_scalar("SELECT MAX(season) FROM team_game_stats")
        .fetch_one(&pool)
        .await
        .unwrap();
    let median = queries::median_team_games(&pool, season).await.unwrap();
    if median.is_none_or(|m| m >= OPENING_MEDIAN_GAMES) {
        return;
    }

    let (rows, total) = queries::search_players(
        &pool,
        None,
        None,
        season,
        PlayerSortField::Campom,
        None,
        None,
        false,
        50,
        0,
    )
    .await
    .unwrap();
    assert!(total > 0, "{season}: an opening season listed nobody");
    assert_eq!(rows.len(), 50);

    let cams: Vec<f64> = rows.iter().filter_map(|r| r.campom).collect();
    assert!(
        cams.windows(2).all(|w| w[0] >= w[1]),
        "not sorted on the rating"
    );
    // The stat alone tops out near 5 after a game, so this is the rating.
    assert!(cams[0] > 10.0, "top of the board is {}", cams[0]);
    assert!(rows.iter().any(|r| r.campom_prior_weight.is_some()));

    // A player with no Torvik row shows his projection, and nothing else does.
    let both: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM player_season_stats pss
          WHERE pss.projected_cam IS NOT NULL
            AND EXISTS (
                SELECT 1 FROM torvik_player_stats t
                 WHERE t.player_id = pss.player_id AND t.season = pss.season
            )",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        both, 0,
        "a player with a Torvik row kept a projection-only CAM"
    );
    let halves_off: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM player_season_stats
          WHERE projected_cam IS NOT NULL
            AND abs(projected_cam - projected_cam_o - projected_cam_d) > 1e-6",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(halves_off, 0, "projection-only halves must sum");
    let (projected, _) = queries::search_players(
        &pool,
        None,
        None,
        season,
        PlayerSortField::Campom,
        None,
        None,
        false,
        5000,
        0,
    )
    .await
    .unwrap();
    let projected: Vec<_> = projected
        .iter()
        .filter(|r| r.campom_prior_weight == Some(1.0))
        .collect();
    assert!(
        !projected.is_empty(),
        "nobody on the list is projection-only"
    );
    let shared: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM (
             SELECT pss.team_id, lower(p.name)
               FROM player_season_stats pss
               JOIN players p ON p.id = pss.player_id AND p.season = pss.season
              WHERE pss.projected_cam IS NOT NULL
              GROUP BY 1, 2
             HAVING count(DISTINCT p.id) > 1
         ) x",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(shared, 0, "two same-named players share one projection");

    // The player's own page shows the number the list does.
    let top = &rows[0];
    let detail = queries::get_torvik_stats(&pool, top.player_id, season)
        .await
        .unwrap()
        .expect("a listed player has a page");
    assert_eq!(detail.campom, top.campom);
    assert_eq!(detail.campom_prior_weight, top.campom_prior_weight);
}

#[tokio::test]
#[ignore]
async fn a_finished_season_has_no_rating_and_a_rating_is_well_formed() {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    let pool = PgPoolOptions::new().connect(&url).await.unwrap();

    let finished_with_rating: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM torvik_player_stats t
          WHERE t.cam_rating IS NOT NULL
            AND NOT EXISTS (
                SELECT 1 FROM games g
                 WHERE g.season = t.season AND g.status IS DISTINCT FROM 'Final'
            )",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        finished_with_rating, 0,
        "a finished season carries a rating"
    );

    let full_season_with_rating: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM torvik_player_stats
          WHERE cam_rating IS NOT NULL AND games_played >= $1",
    )
    .bind(FULL_SEASON_GAMES as i32)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        full_season_with_rating, 0,
        "a full season should read the stat"
    );

    // The same rule for teams: a finished season's blend is its raw rating.
    let finished_team_blended: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM team_season_stats t
          WHERE t.blended_adj_efficiency_margin IS NOT NULL
            AND (t.blended_adj_efficiency_margin IS DISTINCT FROM t.adj_efficiency_margin
                 OR t.preseason_weight IS NOT NULL)
            AND NOT EXISTS (
                SELECT 1 FROM games g
                 WHERE g.season = t.season AND g.status IS DISTINCT FROM 'Final'
            )",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        finished_team_blended, 0,
        "a finished season carries a team prior"
    );

    let finished_projected: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM player_season_stats pss
          WHERE pss.projected_cam IS NOT NULL
            AND NOT EXISTS (
                SELECT 1 FROM games g
                 WHERE g.season = pss.season AND g.status IS DISTINCT FROM 'Final'
            )",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        finished_projected, 0,
        "a finished season carries a projection-only CAM"
    );

    let halves_off: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM torvik_player_stats
          WHERE cam_rating IS NOT NULL
            AND abs(cam_rating - cam_rating_o - cam_rating_d) > 1e-6",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(halves_off, 0, "CAMO + CAMD must equal CAM");

    let bad_weight: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM torvik_player_stats
          WHERE cam_rating IS NOT NULL
            AND NOT (cam_rating_prior_w > 0 AND cam_rating_prior_w < 1)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(bad_weight, 0, "the prior weight left (0, 1)");

    // The weight is one of the two documented curves: the freshman one for a
    // projection from a recruit, the returner one otherwise.
    let end = CAM_PRIOR_GAMES / (CAM_PRIOR_GAMES + FULL_SEASON_GAMES);
    let fr_end = CAM_FRESHMAN_PRIOR_GAMES / (CAM_FRESHMAN_PRIOR_GAMES + FULL_SEASON_GAMES);
    let off_curve: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM torvik_player_stats
          WHERE cam_rating IS NOT NULL
            AND abs(cam_rating_prior_w
                    - (($1 / ($1 + games_played)) - $2) / (1.0 - $2)) > 1e-9
            AND abs(cam_rating_prior_w
                    - (($3 / ($3 + games_played)) - $4) / (1.0 - $4)) > 1e-9",
    )
    .bind(CAM_PRIOR_GAMES)
    .bind(end)
    .bind(CAM_FRESHMAN_PRIOR_GAMES)
    .bind(fr_end)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(off_curve, 0, "the prior weight is off its curve");
}

/// The implied role is computed in SQL by the CAM rating and in Rust by
/// `cam_implied_role`, which the unit tests cover. Both come from one set of
/// constants, and this checks the SQL expression returns the same numbers.
#[tokio::test]
#[ignore]
async fn the_implied_role_sql_matches_the_rust_curve() {
    use cstat_core::compute::{
        CAM_IMPLIED_ROLE_FLOOR, CAM_IMPLIED_ROLE_FRESHMAN, CAM_IMPLIED_ROLE_RETURNER,
        cam_implied_role, cam_implied_role_sql,
    };
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    let pool = PgPoolOptions::new().connect(&url).await.unwrap();
    let sql = format!(
        "SELECT ({})::float8 FROM (SELECT $4::float8 AS prior, $5::bool AS freshman,
                                          $6::float8 AS last_mf) x",
        cam_implied_role_sql("$1", "$2", "$3")
    );
    for prior in [-12.0, -3.5, -0.1, 0.0, 0.4, 4.0, 9.5, 16.0] {
        for (freshman, last) in [
            (true, None),
            (false, None),
            (false, Some(0.3)),
            (false, Some(1.4)),
        ] {
            let got: Option<f64> = sqlx::query_scalar(&sql)
                .bind(&CAM_IMPLIED_ROLE_FRESHMAN[..])
                .bind(&CAM_IMPLIED_ROLE_RETURNER[..])
                .bind(CAM_IMPLIED_ROLE_FLOOR)
                .bind(prior)
                .bind(freshman)
                .bind(last)
                .fetch_one(&pool)
                .await
                .unwrap();
            let want = cam_implied_role(prior, freshman, last);
            match (got, want) {
                (None, None) => {}
                (Some(g), Some(w)) => assert!(
                    (g - w).abs() < 1e-12,
                    "prior {prior} freshman {freshman} last {last:?}: SQL {g} vs Rust {w}"
                ),
                _ => panic!("prior {prior} freshman {freshman} last {last:?}: {got:?} vs {want:?}"),
            }
        }
    }
}

/// The minutes factor undoes only the missed-games part of Min%'s penalty
/// (#414): a player who played every one of his team's games keeps the plain
/// `(Min% / mean)^0.5`, and nobody is lifted by more than `1 / sqrt(floor)`.
#[tokio::test]
#[ignore]
async fn the_availability_correction_leaves_full_availability_alone() {
    use cstat_core::compute::{CAMPOM_AVAILABILITY_FLOOR, CAMPOM_MINUTES_EXPONENT};
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    let pool = PgPoolOptions::new().connect(&url).await.unwrap();
    // A finished season, so nothing moves under the test.
    let season: i32 = sqlx::query_scalar(
        "SELECT MAX(season) FROM games g
          WHERE NOT EXISTS (SELECT 1 FROM games x
                             WHERE x.season = g.season AND x.status IS DISTINCT FROM 'Final')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    // The ratio of the stored factor to the plain one, with compute_campom's
    // season mean (same filter as its season constants).
    let (full_off, over_cap, n): (i64, i64, i64) = sqlx::query_as(
        "WITH mean AS (
             SELECT AVG(min_per)::float8 AS m FROM torvik_player_stats
              WHERE season = $1 AND ogbpm IS NOT NULL AND dgbpm IS NOT NULL
                AND usage_rate IS NOT NULL AND min_per IS NOT NULL
                AND total_minutes IS NOT NULL AND games_played IS NOT NULL
                AND games_played > 0
         ),
         team_games AS (
             SELECT team_name, MAX(games_played) AS games FROM torvik_player_stats
              WHERE season = $1 GROUP BY team_name
         ),
         r AS (
             SELECT t.games_played = tg.games AS is_full,
                    t.mp_factor / power(t.min_per / (SELECT m FROM mean), $2) AS ratio
               FROM torvik_player_stats t
               JOIN team_games tg ON tg.team_name = t.team_name
              WHERE t.season = $1 AND t.mp_factor IS NOT NULL AND t.min_per > 0
         )
         SELECT COUNT(*) FILTER (WHERE is_full AND abs(ratio - 1.0) > 1e-9),
                COUNT(*) FILTER (WHERE ratio < 1.0 - 1e-9 OR ratio > 1.0 / sqrt($3) + 1e-9),
                COUNT(*)
           FROM r",
    )
    .bind(season)
    .bind(CAMPOM_MINUTES_EXPONENT)
    .bind(CAMPOM_AVAILABILITY_FLOOR)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(n > 1000, "{season}: only {n} rated players");
    assert_eq!(
        full_off, 0,
        "{season}: a full-availability player's factor was changed"
    );
    assert_eq!(over_cap, 0, "{season}: a factor left [1, 1/sqrt(floor)]");
}
