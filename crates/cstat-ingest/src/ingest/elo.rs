use super::utils::{parse_f64, parse_i32};
use crate::NatStatClient;
use crate::client::NatStatError;
use crate::extract_results;
use chrono::NaiveDate;
use serde_json::Value;
use sqlx::{PgPool, QueryBuilder};
use std::collections::HashMap;
use tracing::info;
use uuid::Uuid;

/// One team's Elo after one game, from the `/elo` season log. This is the
/// point-in-time source for a past game: the rating before it is
/// `elo_after - elo_change`.
#[derive(Debug, Clone, PartialEq)]
pub struct EloGameRow {
    pub team_code: String,
    pub game_code: String,
    pub season: i32,
    pub game_date: NaiveDate,
    pub season_games: Option<i32>,
    pub elo_after: f64,
    pub elo_change: f64,
}

/// Read one `/elo` row for the log, or `None` if it is not tied to a game.
pub fn parse_elo_game(entry: &Value) -> Option<EloGameRow> {
    let text = |key: &str| {
        entry
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    Some(EloGameRow {
        team_code: text("team-abbrev")?.to_string(),
        game_code: text("game-code")?.to_string(),
        season: entry.get("season").and_then(parse_i32)?,
        game_date: NaiveDate::parse_from_str(text("gameday")?, "%Y-%m-%d").ok()?,
        season_games: entry.get("season-games").and_then(parse_i32),
        elo_after: entry.get("elo").and_then(parse_f64)?,
        elo_change: entry.get("elo-change").and_then(parse_f64)?,
    })
}

/// Upsert rows into `team_elo_games`.
pub async fn store_elo_games(pool: &PgPool, rows: &[EloGameRow]) -> Result<(), sqlx::Error> {
    // Pages overlap, and one statement may not touch a key twice.
    let mut unique: HashMap<(&str, &str), &EloGameRow> = HashMap::with_capacity(rows.len());
    for r in rows {
        unique.insert((r.team_code.as_str(), r.game_code.as_str()), r);
    }
    let unique: Vec<&EloGameRow> = unique.into_values().collect();

    for chunk in unique.chunks(1000) {
        let mut qb = QueryBuilder::new(
            "INSERT INTO team_elo_games \
             (team_code, game_code, season, game_date, season_games, elo_after, elo_change) ",
        );
        qb.push_values(chunk, |mut b, r| {
            b.push_bind(&r.team_code)
                .push_bind(&r.game_code)
                .push_bind(r.season)
                .push_bind(r.game_date)
                .push_bind(r.season_games)
                .push_bind(r.elo_after)
                .push_bind(r.elo_change);
        });
        qb.push(
            " ON CONFLICT (team_code, game_code) DO UPDATE SET \
             season = EXCLUDED.season, game_date = EXCLUDED.game_date, \
             season_games = EXCLUDED.season_games, elo_after = EXCLUDED.elo_after, \
             elo_change = EXCLUDED.elo_change, updated_at = now()",
        );
        qb.build().execute(pool).await?;
    }
    Ok(())
}

/// Fail when the feed had rows and none of them reached the log.
///
/// Ratings can still parse while the log does not, and past games would then
/// quietly read a stale rating. Every row of a season log is tied to a game.
fn ensure_log_readable(season: i32, rows: usize, games: usize) -> Result<(), NatStatError> {
    if rows > 0 && games == 0 {
        return Err(NatStatError::ApiError {
            code: "ELO_LOG_UNREADABLE".to_string(),
            message: format!("none of the {rows} /elo rows for {season} parsed as a game"),
        });
    }
    Ok(())
}

/// Archive NatStat's `/elo` season log into `team_elo_games`. Returns the
/// number of team-game rows read.
///
/// **Nothing served reads it any more** (NatStat migration plan §4.5 step 6).
/// The game models, the point-in-time features and `team_season_stats.elo_rating`
/// all read the in-house rating `compute` writes (`cstat_core::team_elo`). This
/// keeps NatStat's log only as a record to compare against while NatStat is
/// still subscribed; it writes no served column, so its failure is a warning.
/// ~4 API calls per season.
pub async fn ingest_elo_ratings(
    client: &NatStatClient,
    pool: &PgPool,
    season: i32,
) -> Result<u64, crate::client::NatStatError> {
    let pages = client
        .get_all_pages("elo", Some(&season.to_string()), None)
        .await?;

    let entries: Vec<&Value> = pages.iter().flat_map(extract_results).collect();
    let games: Vec<EloGameRow> = entries.iter().filter_map(|e| parse_elo_game(e)).collect();
    ensure_log_readable(season, entries.len(), games.len())?;
    store_elo_games(pool, &games).await?;
    info!(
        rows = games.len(),
        season, "archived NatStat's /elo log into team_elo_games"
    );
    Ok(games.len() as u64)
}

/// One forecast staged in memory before the batched upsert.
struct ForecastRow {
    game_id: Uuid,
    game_date: NaiveDate,
    home_team_id: Uuid,
    away_team_id: Uuid,
    home_elo_before: Option<f64>,
    away_elo_before: Option<f64>,
    home_elo_after: Option<f64>,
    away_elo_after: Option<f64>,
    home_win_exp: Option<f64>,
    away_win_exp: Option<f64>,
    elo_k: Option<f64>,
    elo_adjust: Option<f64>,
    elo_points: Option<f64>,
    home_moneyline: Option<i32>,
    away_moneyline: Option<i32>,
    spread: Option<f64>,
    spread_fav_id: Option<Uuid>,
    over_under: Option<f64>,
}

/// Ingest per-game forecasts from the /forecasts endpoint.
/// Stores pre/post-game ELO, win expectancy, and betting lines.
/// ~57 API calls per season (5,695 games / 100 per page).
pub async fn ingest_game_forecasts(
    client: &NatStatClient,
    pool: &PgPool,
    season: i32,
) -> Result<u64, crate::client::NatStatError> {
    let pages = client
        .get_all_pages("forecasts", Some(&season.to_string()), None)
        .await?;

    // Prefetch the season's teams (natstat_id -> id) and games
    // ((date, home, away) -> id) once, so the per-forecast loop is pure HashMap
    // lookups instead of ~5 DB round-trips each. With ~5,700 forecasts that
    // collapses a ~28k-query N+1 — which ran in seconds against a localhost DB
    // but stalled for tens of minutes against the prod DB over a high-latency
    // (cross-region / public-proxy) connection — into a few prefetches plus a
    // batched insert.
    let teams: HashMap<String, Uuid> = sqlx::query_as::<_, (String, Uuid)>(
        "SELECT natstat_id, id FROM teams WHERE season = $1 AND natstat_id IS NOT NULL",
    )
    .bind(season)
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();

    let games: HashMap<(NaiveDate, Uuid, Uuid), Uuid> =
        sqlx::query_as::<_, (Uuid, NaiveDate, Uuid, Uuid)>(
            "SELECT id, game_date, home_team_id, away_team_id FROM games \
             WHERE season = $1 AND game_date IS NOT NULL \
               AND home_team_id IS NOT NULL AND away_team_id IS NOT NULL",
        )
        .bind(season)
        .fetch_all(pool)
        .await?
        .into_iter()
        .map(|(id, date, home, away)| ((date, home, away), id))
        .collect();

    let team_id = |code: Option<&str>| code.and_then(|c| teams.get(c).copied());

    let mut rows: Vec<ForecastRow> = Vec::new();
    for page in &pages {
        for entry in extract_results(page) {
            let Some(game_day) = entry.get("gameday").and_then(|v| v.as_str()) else {
                continue;
            };
            let Ok(game_date) = NaiveDate::parse_from_str(game_day, "%Y-%m-%d") else {
                continue;
            };
            let (Some(home_team_id), Some(away_team_id)) = (
                team_id(entry.get("home-code").and_then(|v| v.as_str())),
                team_id(entry.get("visitor-code").and_then(|v| v.as_str())),
            ) else {
                continue;
            };
            let Some(&game_id) = games.get(&(game_date, home_team_id, away_team_id)) else {
                // Game not in our DB (exhibition, non-D1, etc.)
                continue;
            };

            let forecast = entry.get("forecast");
            let elo = forecast.and_then(|f| f.get("elo"));
            let ml = forecast.and_then(|f| f.get("moneyline"));
            let spread_data = forecast.and_then(|f| f.get("spread"));
            let ou = forecast.and_then(|f| f.get("overunder"));

            rows.push(ForecastRow {
                game_id,
                game_date,
                home_team_id,
                away_team_id,
                home_elo_before: elo.and_then(|e| e.get("helobefore")).and_then(parse_f64),
                away_elo_before: elo.and_then(|e| e.get("velobefore")).and_then(parse_f64),
                home_elo_after: elo.and_then(|e| e.get("heloafter")).and_then(parse_f64),
                away_elo_after: elo.and_then(|e| e.get("veloafter")).and_then(parse_f64),
                home_win_exp: elo.and_then(|e| e.get("helowinexp")).and_then(parse_f64),
                away_win_exp: elo.and_then(|e| e.get("velowinexp")).and_then(parse_f64),
                elo_k: elo.and_then(|e| e.get("elok")).and_then(parse_f64),
                elo_adjust: elo.and_then(|e| e.get("eloadjust")).and_then(parse_f64),
                elo_points: elo.and_then(|e| e.get("elopoints")).and_then(parse_f64),
                home_moneyline: ml.and_then(|m| m.get("homemoneyline")).and_then(parse_i32),
                away_moneyline: ml.and_then(|m| m.get("vismoneyline")).and_then(parse_i32),
                spread: spread_data
                    .and_then(|s| s.get("spread"))
                    .and_then(parse_f64),
                spread_fav_id: team_id(
                    spread_data
                        .and_then(|s| s.get("favourite"))
                        .and_then(|v| v.as_str()),
                ),
                over_under: ou.and_then(|o| o.get("overunder")).and_then(parse_f64),
            });
        }
    }

    // The forecast feed can list the same game more than once, and a batched
    // INSERT ... ON CONFLICT cannot affect the same conflict key twice in one
    // statement. Keep the last occurrence per game_id — matching the original
    // row-by-row upsert, where a later row overwrote an earlier one.
    let rows: Vec<ForecastRow> = {
        let mut by_game: HashMap<Uuid, ForecastRow> = HashMap::with_capacity(rows.len());
        for r in rows {
            by_game.insert(r.game_id, r);
        }
        by_game.into_values().collect()
    };
    let count = rows.len() as u64;

    // Batched upsert. 20 columns/row; chunk so each statement stays well under
    // Postgres' 65535-bind-parameter cap (1000 * 20 = 20000).
    for chunk in rows.chunks(1000) {
        let mut qb = QueryBuilder::new(
            "INSERT INTO game_forecasts (\
             id, game_id, season, game_date, home_team_id, away_team_id, \
             home_elo_before, away_elo_before, home_elo_after, away_elo_after, \
             home_win_exp, away_win_exp, elo_k, elo_adjust, elo_points, \
             home_moneyline, away_moneyline, spread, spread_favorite_team_id, over_under) ",
        );
        qb.push_values(chunk, |mut b, r| {
            b.push_bind(Uuid::new_v4())
                .push_bind(r.game_id)
                .push_bind(season)
                .push_bind(r.game_date)
                .push_bind(r.home_team_id)
                .push_bind(r.away_team_id)
                .push_bind(r.home_elo_before)
                .push_bind(r.away_elo_before)
                .push_bind(r.home_elo_after)
                .push_bind(r.away_elo_after)
                .push_bind(r.home_win_exp)
                .push_bind(r.away_win_exp)
                .push_bind(r.elo_k)
                .push_bind(r.elo_adjust)
                .push_bind(r.elo_points)
                .push_bind(r.home_moneyline)
                .push_bind(r.away_moneyline)
                .push_bind(r.spread)
                .push_bind(r.spread_fav_id)
                .push_bind(r.over_under);
        });
        // The feed dropped these blocks with the 2026 season, so a re-run must
        // not blank what earlier seasons captured.
        qb.push(
            " ON CONFLICT (game_id) DO UPDATE SET \
             home_elo_before = COALESCE(EXCLUDED.home_elo_before, game_forecasts.home_elo_before), \
             away_elo_before = COALESCE(EXCLUDED.away_elo_before, game_forecasts.away_elo_before), \
             home_elo_after = COALESCE(EXCLUDED.home_elo_after, game_forecasts.home_elo_after), \
             away_elo_after = COALESCE(EXCLUDED.away_elo_after, game_forecasts.away_elo_after), \
             home_win_exp = COALESCE(EXCLUDED.home_win_exp, game_forecasts.home_win_exp), \
             away_win_exp = COALESCE(EXCLUDED.away_win_exp, game_forecasts.away_win_exp), \
             elo_k = COALESCE(EXCLUDED.elo_k, game_forecasts.elo_k), \
             elo_adjust = COALESCE(EXCLUDED.elo_adjust, game_forecasts.elo_adjust), \
             elo_points = COALESCE(EXCLUDED.elo_points, game_forecasts.elo_points), \
             home_moneyline = COALESCE(EXCLUDED.home_moneyline, game_forecasts.home_moneyline), \
             away_moneyline = COALESCE(EXCLUDED.away_moneyline, game_forecasts.away_moneyline), \
             spread = COALESCE(EXCLUDED.spread, game_forecasts.spread), \
             spread_favorite_team_id = COALESCE(EXCLUDED.spread_favorite_team_id, game_forecasts.spread_favorite_team_id), \
             over_under = COALESCE(EXCLUDED.over_under, game_forecasts.over_under)",
        );
        qb.build().execute(pool).await?;
    }

    info!(
        count,
        season, "ingested game forecasts from /forecasts endpoint"
    );
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_log_with_rows_and_no_games_is_an_error() {
        assert!(ensure_log_readable(2027, 382, 0).is_err());
        assert!(ensure_log_readable(2027, 382, 382).is_ok());
        assert!(ensure_log_readable(2027, 0, 0).is_ok());
    }

    #[test]
    fn a_feed_row_is_a_game_in_the_log() {
        let row = json!({
            "elo": "1934", "season": "2027", "gameday": "2026-11-02",
            "game-code": "1516249", "team-code": "227", "elo-change": "1",
            "team-abbrev": "MSU", "season-games": "1",
        });
        let game = parse_elo_game(&row).expect("parses");
        assert_eq!(game.team_code, "MSU");
        assert_eq!(game.game_code, "1516249");
        assert_eq!(
            game.game_date,
            NaiveDate::from_ymd_opt(2026, 11, 2).unwrap()
        );
        assert_eq!((game.elo_after, game.elo_change), (1934.0, 1.0));
    }

    #[test]
    fn a_row_with_no_game_stays_out_of_the_log() {
        let row = json!({
            "elo": "1934", "season": "2027", "gameday": "2026-11-02",
            "game-code": "", "elo-change": "1", "team-abbrev": "MSU",
        });
        assert_eq!(parse_elo_game(&row), None);
    }
}
