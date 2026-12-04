use axum::{
    Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::Json,
    routing::get,
};
use cstat_core::queries::{self, SortOrder, TeamSortField};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use uuid::Uuid;

use crate::AppState;
use cstat_core::projection::{self, ProjectionSummary, Venue};

use crate::routes::predict::predict_projection;

/// The venue a schedule row represents, **from the requested team's side**.
///
/// Pure and separately tested because the branch order is load-bearing and
/// real data cannot currently exercise it: `compute_schedules` writes
/// `is_home = NOT is_neutral_site` for the host, so a neutral game has
/// `is_home = false` on BOTH rows. Testing `is_home` first would therefore
/// send every neutral game down the Away arm — scoring both teams as the
/// visitor and moving each margin by a full home-court advantage in opposite
/// directions. Neutral has to be asked first.
///
/// That is not hypothetical-but-unlikely: the 2027 feed currently contains
/// **zero** neutral-site games, so nothing on the site would catch it, and the
/// games that acquire the flag are the November multi-team tournaments — the
/// marquee ones.
///
/// The requested team's side matters for the same reason:
/// `preseason_only_margin` adds the home term for `Home` and subtracts it for
/// `Away`, so passing the host's venue for an away game swings the margin by
/// twice the HCA the wrong way.
fn schedule_venue(is_home: Option<bool>, is_neutral: Option<bool>) -> Venue {
    if is_neutral.unwrap_or(false) {
        Venue::Neutral
    } else if is_home.unwrap_or(false) {
        Venue::Home
    } else {
        Venue::Away
    }
}

/// Max LIVE schedule-game projections in flight at once inside `team_detail`.
///
/// Since #266 this bounds only the games `game_projections` doesn't cover —
/// upcoming games, and any completed game the nightly sweep hasn't reached —
/// so on a materialized in-season page it governs a handful of rows rather
/// than the whole schedule. It still matters: each live projection peaks at
/// ~6 connections during its inner `try_join`, so an un-materialized page
/// (a season the sweep has never run for) would otherwise demand ~6× that
/// against a 25-connection pool on its own. sqlx queues any acquire overflow,
/// so this can't deadlock even if every game peaks together.
const SCHEDULE_PROJECTION_CONCURRENCY: usize = 6;

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/teams/rankings", get(rankings))
        .route("/api/teams/{id}", get(team_detail))
        .route("/api/teams/{id}/coach", get(team_coach))
        .route("/api/teams/{id}/lineups", get(team_lineups))
        .route("/api/teams/{id}/shot-zones", get(team_shot_zones))
}

/// `GET /api/teams/{id}/shot-zones` — the team's shots and its opponents' shots
/// against it, by zone, with Division I ranks (`queries::get_team_shot_zones`).
/// Its own route for the same reason as `lineups`: a supplementary panel that
/// must not wait on `team_detail`'s projection work. A side is `null` (200)
/// when the team-season has no Torvik rows, an empty state, not an error.
async fn team_shot_zones(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    Query(params): Query<TeamDetailParams>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let season = params.season.unwrap_or_else(crate::default_season);
    let pool = &state.db.pool;
    let failed = |e: sqlx::Error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("query failed: {e}") })),
        )
    };

    let Some(resolved_id) = queries::resolve_team_id_for_season(pool, id, season)
        .await
        .map_err(failed)?
    else {
        return Ok(Json(
            json!({ "season": season, "offense": null, "defense": null }),
        ));
    };

    let (offense, defense) = queries::get_team_shot_zones(pool, resolved_id, season)
        .await
        .map_err(failed)?;

    Ok(Json(
        json!({ "season": season, "offense": offense, "defense": defense }),
    ))
}

/// `GET /api/teams/{id}/lineups` — the team's top 5-man on-floor lineups
/// (PBP-derived, from `lineup_aggregates`). A dedicated route — like `coach`,
/// it must not wait on `team_detail`'s per-game projection loop, and it's a
/// supplementary panel the frontend fetches in parallel. Returns an empty list
/// (200) for a team-season with no PBP-derived lineups rather than a 404.
async fn team_lineups(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    Query(params): Query<TeamDetailParams>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let season = params.season.unwrap_or_else(crate::default_season);
    let pool = &state.db.pool;

    let resolved_id = match queries::resolve_team_id_for_season(pool, id, season)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("query failed: {e}") })),
            )
        })? {
        Some(rid) => rid,
        None => return Ok(Json(json!({ "season": season, "lineups": [] }))),
    };

    let lineups = queries::get_team_lineups(pool, resolved_id, season, 15)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("query failed: {e}") })),
            )
        })?;

    Ok(Json(json!({ "season": season, "lineups": lineups })))
}

/// `GET /api/teams/{id}/coach` — the coach card for a team-detail page.
///
/// Deliberately a DEDICATED route, NOT folded into `team_detail`: that handler
/// still carries a ~30-game `predict_projection` fan-out (point-in-time CamPom
/// rebuild per completed game) — now bounded-concurrent rather than serial, but
/// still the page's heaviest step. This query is two indexed lookups
/// (`coach_seasons` → `coach_ratings`) and must not wait on that work, so the
/// frontend fetches it in parallel and the card paints immediately. See
/// ROADMAP "API latency — team-detail schedule projections".
///
/// Returns `{ "coach": null }` (200) when coachdict has no entry for the
/// (team, season) — an unmatched team-season is an expected empty state, not an
/// error.
async fn team_coach(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let coach = queries::get_team_coach(&state.db.pool, id)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("query failed: {e}") })),
            )
        })?;

    Ok(Json(json!({ "coach": coach })))
}

/// Whether `date` is `team`'s first game of the season, or earlier. Nothing
/// preceded such a game for the model to project from.
pub(crate) fn is_debut(
    first_played: &HashMap<Uuid, chrono::NaiveDate>,
    team: Uuid,
    date: chrono::NaiveDate,
) -> bool {
    first_played.get(&team).is_none_or(|&d| d >= date)
}

/// Which number a played game shows, shared by the Schedule tab and team pages
/// so the two cannot disagree (#449).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PlayedProjection {
    /// The projection frozen before tipoff. It never moves again.
    Frozen,
    /// A debut with no frozen row: the preseason projection it was shown.
    Preseason,
    /// No frozen row (a game from before the freeze existed, or a historical
    /// season): the nightly's `game_projections` row, or whatever the page
    /// falls back to without one. It is recomputed from season aggregates that
    /// include the game, so a debut, with nothing but this game behind it,
    /// never reads it.
    Recomputed,
}

pub(crate) fn played_projection(has_frozen: bool, debut: bool) -> PlayedProjection {
    match (has_frozen, debut) {
        (true, _) => PlayedProjection::Frozen,
        (false, true) => PlayedProjection::Preseason,
        (false, false) => PlayedProjection::Recomputed,
    }
}

/// Fill a schedule row with the preseason projection, a subtraction on the two
/// teams' anchors. A team with no anchor leaves the row unprojected: with no
/// projection and no history, there is nothing to base a number on.
fn apply_preseason(
    entry: &mut queries::ScheduleEntry,
    team_id: Uuid,
    anchors: &HashMap<Uuid, f32>,
) {
    let Some(opp_id) = entry.opponent_id else {
        return;
    };
    let (Some(&team_em), Some(&opp_em)) = (anchors.get(&team_id), anchors.get(&opp_id)) else {
        return;
    };
    let venue = schedule_venue(entry.is_home, entry.is_neutral);
    let margin = projection::preseason_only_margin(team_em - opp_em, venue);
    entry.projected_margin = Some(((margin as f64) * 10.0).round() / 10.0);
    entry.projected_win_prob =
        Some((projection::preseason_only_win_prob(margin) * 1000.0).round() / 1000.0);
    // Deliberately no projected score: the preseason projection is a strength
    // difference and carries no tempo, so there is no level to put a score
    // pair on. Same call as `/api/predict`, whose `predicted_total` is null in
    // this regime.
    entry.projected_score_team = None;
    entry.projected_score_opp = None;
}

#[derive(Deserialize)]
struct RankingsParams {
    season: Option<i32>,
    sort: Option<TeamSortField>,
    order: Option<SortOrder>,
}

async fn rankings(
    State(state): State<Arc<AppState>>,
    Query(params): Query<RankingsParams>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let season = params.season.unwrap_or_else(crate::default_season);
    let sort = params.sort.unwrap_or_default();

    let mut teams = queries::get_team_rankings(&state.db.pool, season, sort, params.order)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("query failed: {e}") })),
            )
        })?;

    // A team the Torvik correction has not labelled yet (the first weeks of a
    // season, for every team that has not played) carries no conference. Fill
    // it the way the Future page does rather than listing it as independent.
    // Only queried when a row needs it, so a settled season pays nothing.
    if teams.iter().any(|t| t.conference.is_none()) {
        let fallback = super::projections::conferences_for_season(&state.db.pool, season)
            .await
            .map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": format!("conference fallback failed: {e}") })),
                )
            })?;
        for t in teams.iter_mut().filter(|t| t.conference.is_none()) {
            t.conference = fallback.get(&t.team_id).cloned().flatten();
        }
    }

    Ok(Json(json!({
        "season": season,
        "teams": teams,
    })))
}

/// Re-frame a stored `game_projections` row from the home team's perspective
/// into the requested team's.
///
/// The table stores one row per game in the home frame; a schedule renders the
/// same game from whichever side the viewer is looking at. Margin negates, the
/// win probability mirrors around 0.5, and the two scores swap — the same
/// transform the live fan-out applies to a `ProjectionSummary`.
pub(crate) fn stored_in_team_frame(
    p: &queries::StoredGameProjection,
    requested_is_home: bool,
) -> (f64, f64, i32, i32) {
    if requested_is_home {
        (
            p.projected_margin,
            p.home_win_prob,
            p.projected_home_score,
            p.projected_away_score,
        )
    } else {
        (
            -p.projected_margin,
            1.0 - p.home_win_prob,
            p.projected_away_score,
            p.projected_home_score,
        )
    }
}

#[derive(Deserialize)]
struct TeamDetailParams {
    season: Option<i32>,
}

async fn team_detail(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    Query(params): Query<TeamDetailParams>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let season = params.season.unwrap_or_else(crate::default_season);
    let pool = &state.db.pool;

    // Team UUIDs are season-scoped, so an `id` from season X plus `?season=Y`
    // initially looks like a 404. Before giving up, resolve the team's
    // `natstat_id` (cross-season identifier) and retry for the requested
    // season. The frontend uses the returned `team.id` to redirect to the
    // canonical URL when this fallback fires.
    let resolved_id = match queries::resolve_team_id_for_season(pool, id, season)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("query failed: {e}") })),
            )
        })? {
        Some(rid) => rid,
        None => {
            return Err((
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "team not found for this season" })),
            ));
        }
    };

    let team = queries::get_team_by_id(pool, resolved_id, season)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("query failed: {e}") })),
            )
        })?
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "team not found" })),
            )
        })?;

    let (mut schedule, roster, archetype_distribution, available_seasons, total_teams) =
        tokio::try_join!(
            queries::get_team_schedule(pool, resolved_id, season),
            queries::get_team_roster(pool, resolved_id, season),
            queries::get_team_archetype_index(pool, resolved_id, season),
            queries::get_team_available_seasons(pool, resolved_id),
            queries::get_season_team_count(pool, season),
        )
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("query failed: {e}") })),
            )
        })?;

    // A season this team has not played a game in cannot be projected by the
    // model at all — no `team_season_stats`, so feature extraction fails and
    // every row below would come back blank (#388). The preseason regime
    // shipped in #387 can answer it: each game is a subtraction on the two
    // teams' projected AdjEM plus a venue term.
    //
    // Done as a BATCH here rather than by calling `preseason_only_regime` per
    // game. That helper resolves one matchup and costs four round-trips — two
    // "has this team played" probes and two anchor lookups — so a 31-game
    // schedule would run 124 queries to compute 31 subtractions. One query for
    // the season's anchors replaces all of it, and the arithmetic is shared
    // rather than reimplemented: `preseason_only_margin` is the same function
    // `/api/predict` serves, so a game on this page and the same game on the
    // Predict page cannot disagree.
    // Keyed on the REQUESTED team alone. The model cannot serve a matchup with
    // an unplayed team, so the choice is a preseason number or nothing, and
    // `/api/predict` answers the same way, on the same anchors.
    let preseason_only = !projection::team_has_played(pool, season, resolved_id).await;
    if preseason_only {
        let anchors = projection::fetch_preseason_adj_em_map(pool, season)
            .await
            .unwrap_or_else(|e| {
                // Non-fatal, like the stored-projection read below: the
                // schedule still renders, just without the projection column.
                tracing::warn!(
                    team_id = %resolved_id, season, error = %e,
                    "preseason anchors unavailable; schedule will render unprojected"
                );
                Default::default()
            });
        // A team missing from `anchors` has no projection and no history; its
        // rows render as unknown.
        for entry in schedule.iter_mut() {
            apply_preseason(entry, resolved_id, &anchors);
            // FALSE, despite this being a projection made before the game:
            // nothing in this branch has been played. The flag marks a
            // COMPLETED game's pre-game number, and everything reading it acts
            // on that: the schedule row greys the cell as settled and links to
            // `/predict` carrying `as_of_date = game_date - 1`. Setting it here
            // gave that link a future date, which `/predict` rejects with a
            // 400, and rendered a live forecast as if it were settled.
            entry.is_pre_game_projection = false;
        }
    }

    // A played game shows the projection frozen before it tipped, so the number
    // never moves once the game is over. `game_projections`, the table the
    // nightly materializes (#266), recomputes from season aggregates that keep
    // moving, so it serves only games with no frozen row. Projecting those live
    // is what made this the slowest route on the site: each one routes through
    // the point-in-time feature path, whose first step is a full-season
    // aggregate over `torvik_player_game_stats`, and neutral-site games run it
    // twice for order-invariance: 846 database round-trips for a 40-game
    // schedule. Two indexed reads replace the bulk of that.
    //
    // A completed game in neither table (played since the last sweep, or
    // skipped because a team had no stats row) falls through to the live path
    // below, so the column never silently empties.
    let mut settled: HashSet<usize> = HashSet::new();
    if !preseason_only {
        // All five reads are non-fatal: a failed one costs latency or a
        // frozen number, and every game falls back to the path behind it.
        let (frozen, stored, upcoming, inputs, anchors) = tokio::join!(
            queries::get_team_frozen_projections(pool, resolved_id, season),
            queries::get_team_game_projections(pool, resolved_id, season),
            queries::get_team_upcoming_projections(pool, resolved_id, season),
            queries::get_team_rating_inputs(pool, season),
            projection::fetch_preseason_adj_em_map(pool, season),
        );
        let upcoming = upcoming.unwrap_or_else(|e| {
            tracing::warn!(
                team_id = %resolved_id, season, error = %e,
                "stored upcoming projections unavailable; projecting unplayed games live"
            );
            Default::default()
        });
        let frozen = frozen.unwrap_or_else(|e| {
            tracing::warn!(
                team_id = %resolved_id, season, error = %e,
                "frozen projections unavailable; using the recomputed ones"
            );
            Default::default()
        });
        let stored = stored.unwrap_or_else(|e| {
            tracing::warn!(
                team_id = %resolved_id, season, error = %e,
                "precomputed game projections unavailable; projecting the schedule live"
            );
            Default::default()
        });
        // Without these no game can be called a debut, which an empty
        // `first_played` alone would call every game.
        let inputs = inputs
            .map_err(|e| {
                tracing::warn!(
                    team_id = %resolved_id, season, error = %e,
                    "team inputs unavailable; debut games keep their recomputed projection"
                );
            })
            .ok();
        let first_played: HashMap<Uuid, chrono::NaiveDate> = inputs
            .iter()
            .flatten()
            .filter_map(|t| t.first_played.map(|d| (t.team_id, d)))
            .collect();
        // Without these a debut stays unprojected.
        let anchors = anchors.unwrap_or_else(|e| {
            tracing::warn!(
                team_id = %resolved_id, season, error = %e,
                "preseason anchors unavailable; debut games will render unprojected"
            );
            Default::default()
        });

        for (idx, entry) in schedule.iter_mut().enumerate() {
            // Re-check the played predicate against THIS response's schedule
            // rows rather than trusting a row's existence. A game can be
            // completed when the sweep runs and be corrected to postponed
            // before the next one, scores nulled, and the stored row survives
            // until that sweep prunes it. Serving it would put a retroactive
            // number, labelled pre-game, on a game that has not been played.
            //
            // An unplayed game takes the nightly's stored upcoming row (#514),
            // the same point-in-time number the Schedule tab shows, and is not
            // labelled pre-game, matching the live path below for such a game.
            if entry.team_score.is_none() || entry.opponent_score.is_none() {
                if let Some(p) = upcoming.get(&entry.game_id) {
                    let (margin_team, p_team, score_team, score_opp) =
                        stored_in_team_frame(p, p.home_team_id == resolved_id);
                    entry.projected_margin = Some((margin_team * 10.0).round() / 10.0);
                    entry.projected_win_prob = Some((p_team * 1000.0).round() / 1000.0);
                    entry.projected_score_team = Some(score_team);
                    entry.projected_score_opp = Some(score_opp);
                    settled.insert(idx);
                }
                continue;
            }
            let debut = inputs.is_some()
                && (is_debut(&first_played, resolved_id, entry.game_date)
                    || entry
                        .opponent_id
                        .is_some_and(|o| is_debut(&first_played, o, entry.game_date)));
            let frozen_row = frozen.get(&entry.game_id);
            match played_projection(frozen_row.is_some(), debut) {
                PlayedProjection::Frozen => {
                    let Some(p) = frozen_row else { continue };
                    let (margin, win, score_team, score_opp) =
                        p.in_frame(p.home_team_id == resolved_id);
                    entry.projected_margin = Some((margin * 10.0).round() / 10.0);
                    entry.projected_win_prob = Some((win * 1000.0).round() / 1000.0);
                    entry.projected_score_team = score_team;
                    entry.projected_score_opp = score_opp;
                    entry.is_pre_game_projection = true;
                    settled.insert(idx);
                }
                PlayedProjection::Preseason => {
                    apply_preseason(entry, resolved_id, &anchors);
                    entry.is_pre_game_projection = entry.projected_margin.is_some();
                    // Settled even with no anchor: the live path would only
                    // rebuild the number from aggregates holding this game.
                    settled.insert(idx);
                }
                PlayedProjection::Recomputed => {
                    let Some(p) = stored.get(&entry.game_id) else {
                        continue;
                    };
                    // Stored rows are in the home team's frame; flip when the
                    // requested team was the visitor. Keyed off the stored
                    // `home_team_id` rather than the schedule row's `is_home`,
                    // so a disagreement between the two can't silently invert
                    // a margin.
                    let (margin_team, p_team, score_team, score_opp) =
                        stored_in_team_frame(p, p.home_team_id == resolved_id);
                    entry.projected_margin = Some((margin_team * 10.0).round() / 10.0);
                    entry.projected_win_prob = Some((p_team * 1000.0).round() / 1000.0);
                    entry.projected_score_team = Some(score_team);
                    entry.projected_score_opp = Some(score_opp);
                    // Every stored row carries a non-null `as_of_date` by
                    // construction, so it is always the pre-game one.
                    entry.is_pre_game_projection = true;
                    settled.insert(idx);
                }
            }
        }
    }

    // Whatever is left — upcoming games the nightly has not stored, plus any
    // completed game the sweep hasn't covered — is projected live. The fan-out is bounded by a
    // semaphore so a single page load can't drain the shared connection pool
    // out from under other endpoints. Results are written back by row index,
    // so schedule order is preserved. Per-game failures are silently dropped
    // — the row still renders, just without a projection.
    //
    // Sign convention: `projected_margin` is from the *requested team's*
    // perspective (positive = requested team favored), regardless of host.
    //
    // Honest projections for completed games: when both teams' scores are
    // populated, we treat the row as historical and pass `as_of_date =
    // game_date - 1 day` to the predictor so it rebuilds CamPom v3 from
    // pre-game state. Upcoming games pass `None`, which the adapter resolves
    // to today while the season is being played ("today" is the only honest
    // cutoff for an unplayed game, #514). This closes the audit's R3 surface: the
    // column is no longer a leaky "we'd predict X today" on rows where we
    // already know the outcome.
    let sem = Arc::new(Semaphore::new(SCHEDULE_PROJECTION_CONCURRENCY));
    let mut tasks: JoinSet<(
        usize,
        bool,
        Option<chrono::NaiveDate>,
        Option<ProjectionSummary>,
    )> = JoinSet::new();
    for (idx, entry) in schedule.iter().enumerate() {
        // Already served above, or from the preseason anchors. In preseason
        // mode a row left unprojected is a team with no anchor, which the
        // model cannot rescue either.
        if preseason_only || settled.contains(&idx) {
            continue;
        }
        let Some(opp_id) = entry.opponent_id else {
            continue;
        };
        let is_neutral = entry.is_neutral.unwrap_or(false);
        let is_conference = entry.is_conference.unwrap_or(false);
        // Sort home/away for the predictor's frame; the sign flip back to the
        // requested team's perspective happens when results land. Neutral
        // games predict symmetric to argument order, so the flip is purely
        // semantic there.
        let requested_is_home = entry.is_home.unwrap_or(false);
        let (host_id, visitor_id) = if requested_is_home {
            (resolved_id, opp_id)
        } else {
            (opp_id, resolved_id)
        };
        let is_played = entry.team_score.is_some() && entry.opponent_score.is_some();
        // A played game in the first season the served models were trained on
        // has no projection from a model that has not seen it, so the sweep
        // stores none (#468). Projecting it live here would show exactly the
        // number that decision removed, through the slow path #266 exists to
        // avoid, on every view of every such team page. It stays unprojected.
        if is_played && state.predictor.lacks_honest_projection(season) {
            continue;
        }
        let as_of_date = if is_played {
            entry.game_date.pred_opt()
        } else {
            None
        };
        let state = Arc::clone(&state);
        let sem = Arc::clone(&sem);
        tasks.spawn(async move {
            // Permit is held for the projection's lifetime and released when
            // the task ends, capping concurrent pit aggregates against the
            // pool. `acquire_owned` only errors if the semaphore is closed,
            // which never happens here.
            let _permit = sem.acquire_owned().await.expect("semaphore open");
            let proj = predict_projection(
                &state,
                host_id,
                visitor_id,
                season,
                is_neutral,
                is_conference,
                as_of_date,
            )
            .await
            .ok();
            (idx, requested_is_home, as_of_date, proj)
        });
    }

    while let Some(joined) = tasks.join_next().await {
        // A task panic (JoinError) drops just that row's projection.
        let Ok((idx, requested_is_home, as_of_date, Some(proj))) = joined else {
            continue;
        };
        let entry = &mut schedule[idx];
        let (margin_team, p_team, score_team, score_opp) = if requested_is_home {
            (
                proj.margin as f64,
                proj.home_win_prob,
                proj.home_score,
                proj.away_score,
            )
        } else {
            (
                -proj.margin as f64,
                1.0 - proj.home_win_prob,
                proj.away_score,
                proj.home_score,
            )
        };
        // Round to 1 decimal / 3 decimals to match the rest of the API.
        entry.projected_margin = Some((margin_team * 10.0).round() / 10.0);
        entry.projected_win_prob = Some((p_team * 1000.0).round() / 1000.0);
        entry.projected_score_team = Some(score_team);
        entry.projected_score_opp = Some(score_opp);
        // Honesty label travels with the projection — set ONLY when the
        // predictor succeeds, so a failed prediction can't leave the row
        // labelled "pre-game projection" with a null margin. A completed
        // game whose date can't be decremented (NaiveDate::MIN sentinel)
        // has as_of_date = None and is correctly NOT labelled pre-game.
        entry.is_pre_game_projection = as_of_date.is_some();
    }

    Ok(Json(json!({
        "team": team,
        "schedule": schedule,
        "roster": roster,
        "archetype_distribution": archetype_distribution,
        "available_seasons": available_seasons,
        "total_teams": total_teams,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_neutral_game_is_neutral_for_both_teams() {
        // `compute_schedules` writes `is_home = NOT is_neutral_site` for the
        // host, so a neutral game carries `is_home = false` on both rows and
        // `is_neutral = true` on both. Asking `is_home` first would drop both
        // teams into the Away arm.
        assert_eq!(schedule_venue(Some(false), Some(true)), Venue::Neutral);
        // And if a writer ever set both — belt and braces, since the two
        // columns are independent in the schema — neutral still wins rather
        // than the row being scored as a home game.
        assert_eq!(schedule_venue(Some(true), Some(true)), Venue::Neutral);
    }

    #[test]
    fn home_and_away_rows_map_to_opposite_venues() {
        assert_eq!(schedule_venue(Some(true), Some(false)), Venue::Home);
        assert_eq!(schedule_venue(Some(false), Some(false)), Venue::Away);
        // The margin consequence, which is what the mapping is for: getting
        // these two the wrong way round is a full two HCAs of error.
        let (h, a) = (
            projection::preseason_only_margin(0.0, schedule_venue(Some(true), Some(false))),
            projection::preseason_only_margin(0.0, schedule_venue(Some(false), Some(false))),
        );
        assert!(h > 0.0 && a < 0.0, "home {h} away {a}");
        assert!((h + a).abs() < 1e-6, "venues must be symmetric: {h} vs {a}");
    }

    #[test]
    fn a_null_venue_column_degrades_to_away_not_home() {
        // Both columns are nullable. An unknown venue must not award a home
        // advantage the row never claimed; away is the conservative read for
        // the requested team.
        assert_eq!(schedule_venue(None, None), Venue::Away);
        assert_eq!(schedule_venue(None, Some(false)), Venue::Away);
    }

    fn row(margin: f64, win: f64, home: i32, away: i32) -> queries::StoredGameProjection {
        queries::StoredGameProjection {
            game_id: Uuid::nil(),
            home_team_id: Uuid::nil(),
            projected_margin: margin,
            home_win_prob: win,
            projected_home_score: home,
            projected_away_score: away,
        }
    }

    #[test]
    fn a_frozen_number_outranks_everything_on_a_played_game() {
        assert_eq!(played_projection(true, false), PlayedProjection::Frozen);
        assert_eq!(played_projection(true, true), PlayedProjection::Frozen);
    }

    /// #449: a debut's recomputed row is built from aggregates holding the
    /// game itself, so with nothing frozen it shows the preseason number.
    #[test]
    fn a_debut_never_reads_a_recomputed_row() {
        assert_eq!(played_projection(false, true), PlayedProjection::Preseason);
        assert_eq!(
            played_projection(false, false),
            PlayedProjection::Recomputed
        );
    }

    #[test]
    fn a_debut_is_a_first_game_or_a_team_with_none() {
        let (team, unplayed) = (Uuid::new_v4(), Uuid::new_v4());
        let opener = chrono::NaiveDate::from_ymd_opt(2026, 11, 3).unwrap();
        let first_played: HashMap<_, _> = [(team, opener)].into();
        assert!(is_debut(&first_played, team, opener));
        assert!(!is_debut(&first_played, team, opener.succ_opt().unwrap()));
        assert!(is_debut(&first_played, unplayed, opener));
    }

    #[test]
    fn stored_frame_is_identity_for_the_host() {
        let p = row(6.5, 0.72, 78, 71);
        assert_eq!(stored_in_team_frame(&p, true), (6.5, 0.72, 78, 71));
    }

    #[test]
    fn stored_frame_inverts_for_the_visitor() {
        let p = row(6.5, 0.72, 78, 71);
        let (m, w, team, opp) = stored_in_team_frame(&p, false);
        assert_eq!(m, -6.5);
        assert!((w - 0.28).abs() < 1e-12);
        // The visitor's own score comes first.
        assert_eq!((team, opp), (71, 78));
    }

    #[test]
    fn stored_frame_round_trips() {
        // Reading the same row from both sides must describe one game: the two
        // margins cancel, the two win probabilities sum to 1, and each side's
        // score pair is the other's reversed. A regression here would show up
        // as a team page claiming both teams were favored.
        let p = row(-3.25, 0.38, 64, 67);
        let (m_home, w_home, s_home, s_away) = stored_in_team_frame(&p, true);
        let (m_away, w_away, a_own, a_opp) = stored_in_team_frame(&p, false);
        assert!((m_home + m_away).abs() < 1e-12);
        assert!((w_home + w_away - 1.0).abs() < 1e-12);
        assert_eq!((s_home, s_away), (a_opp, a_own));
    }
}
