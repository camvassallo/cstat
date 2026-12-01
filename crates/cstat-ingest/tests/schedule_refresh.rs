//! The nightly's full-season schedule refresh (#406).
//!
//! `apply_season_schedule` rewrites a whole season every night, so its update
//! rules carry the risk: it must not blank a completed game, undo what
//! `compute_all` derived, or churn rows that did not change — and its prune
//! deletes games, so each guard on it is pinned here.
//!
//! Isolation follows `transfer_resolve_step.rs`: one pinned connection and TEMP
//! tables shadowing every real table the function touches, each asserted to
//! resolve into `pg_temp*` before anything runs. Skips when `DATABASE_URL` is
//! unset. The one exception is `prune_blockers_cover_every_foreign_key`, which
//! reads the catalog of its own throwaway, freshly migrated database.

use chrono::{NaiveDate, NaiveTime};
use cstat_core::Database;
use cstat_ingest::ingest::games::GameRow;
use cstat_ingest::ingest::schedule::{PRUNE_BLOCKERS, ScheduleRefresh, apply_season_schedule};
use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use std::str::FromStr;
use uuid::Uuid;

const SEASON: i32 = 2027;

fn today() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 11, 15).unwrap()
}

fn d(m: u32, day: u32) -> NaiveDate {
    let y = if m >= 7 { 2026 } else { 2027 };
    NaiveDate::from_ymd_opt(y, m, day).unwrap()
}

const GAMES_DDL: &str = "
    CREATE TEMP TABLE games (
        id uuid PRIMARY KEY,
        natstat_id text NOT NULL UNIQUE,
        season integer NOT NULL,
        game_date date NOT NULL,
        home_team_id uuid,
        away_team_id uuid,
        home_score integer,
        away_score integer,
        is_neutral_site boolean NOT NULL DEFAULT false,
        is_conference boolean,
        is_postseason boolean,
        venue text,
        venue_code text,
        overtime text,
        attendance integer,
        status text,
        home_half1 integer,
        home_half2 integer,
        away_half1 integer,
        away_half2 integer,
        venue_location text,
        tip_time time,
        espn_id text,
        date_source text,
        updated_at timestamp NOT NULL DEFAULT now()
    )";

async fn isolated_pool() -> Option<PgPool> {
    let url = std::env::var("DATABASE_URL").ok()?;
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .min_connections(1)
        .idle_timeout(None)
        .max_lifetime(None)
        .connect(&url)
        .await
        .expect("connect");
    let mut ddl = vec![
        GAMES_DDL.to_string(),
        "CREATE TEMP TABLE teams (id uuid, natstat_id text, season integer)".to_string(),
        "CREATE TEMP TABLE schedules (game_id uuid)".to_string(),
    ];
    for t in PRUNE_BLOCKERS {
        ddl.push(format!("CREATE TEMP TABLE {t} (game_id uuid)"));
    }
    for stmt in &ddl {
        sqlx::query(stmt)
            .execute(&pool)
            .await
            .expect("create temp table");
    }
    let shadowed = ["games", "teams", "schedules"]
        .into_iter()
        .chain(PRUNE_BLOCKERS);
    for table in shadowed {
        let schema: String = sqlx::query_scalar(
            "SELECT n.nspname FROM pg_class c \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE c.oid = to_regclass($1)",
        )
        .bind(table)
        .fetch_one(&pool)
        .await
        .expect("resolve table");
        assert!(
            schema.starts_with("pg_temp"),
            "{table} resolved to {schema}, not a temp schema; refusing to run"
        );
    }
    for code in ["DUKE", "UNC"] {
        sqlx::query("INSERT INTO teams VALUES (gen_random_uuid(), $1, $2)")
            .bind(code)
            .bind(SEASON)
            .execute(&pool)
            .await
            .unwrap();
    }
    Some(pool)
}

/// A scheduled game as the feed lists it: no score, no status.
fn scheduled(id: &str, date: NaiveDate) -> GameRow {
    GameRow {
        natstat_id: id.to_string(),
        game_date: date,
        home_code: Some("DUKE".into()),
        away_code: Some("UNC".into()),
        home_score: None,
        away_score: None,
        is_neutral: false,
        is_conference: None,
        is_postseason: None,
        venue: None,
        venue_code: None,
        venue_location: None,
        tip_time: None,
        overtime: None,
        attendance: None,
        status: None,
        home_half1: None,
        home_half2: None,
        away_half1: None,
        away_half2: None,
    }
}

async fn apply(pool: &PgPool, rows: &[GameRow], complete: bool) -> ScheduleRefresh {
    apply_season_schedule(pool, SEASON, rows, complete, today())
        .await
        .expect("apply")
}

async fn insert_game(pool: &PgPool, id: &str, date: NaiveDate, score: Option<(i32, i32)>) -> Uuid {
    let uuid = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO games (id, natstat_id, season, game_date, home_score, away_score)
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(uuid)
    .bind(id)
    .bind(SEASON)
    .bind(date)
    .bind(score.map(|s| s.0))
    .bind(score.map(|s| s.1))
    .execute(pool)
    .await
    .unwrap();
    uuid
}

async fn exists(pool: &PgPool, id: &str) -> bool {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM games WHERE natstat_id = $1)")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn an_unchanged_feed_writes_nothing_on_the_second_run() {
    let Some(pool) = isolated_pool().await else {
        return;
    };
    let feed: Vec<GameRow> = (1..=40)
        .map(|i| scheduled(&format!("g{i}"), d(12, 1)))
        .collect();

    let first = apply(&pool, &feed, true).await;
    assert_eq!((first.inserted, first.updated), (40, 0));
    let second = apply(&pool, &feed, true).await;
    assert_eq!(second.written(), 0, "{second:?}");
}

/// On `data/excluded_games.json`.
const EXCLUDED_ID: &str = "1517094";

#[tokio::test]
async fn an_excluded_game_is_deleted_even_though_it_has_passed() {
    let Some(pool) = isolated_pool().await else {
        return;
    };
    let game = insert_game(&pool, EXCLUDED_ID, d(11, 5), None).await;
    for t in ["schedules", "game_forecasts"] {
        sqlx::query(&format!("INSERT INTO {t} (game_id) VALUES ($1)"))
            .bind(game)
            .execute(&pool)
            .await
            .unwrap();
    }
    // A real non-D1 game has the same shape, and counts toward W-L.
    insert_game(&pool, "non_d1", d(11, 5), Some((90, 60))).await;

    // An incomplete fetch still removes it: the list does not depend on the feed.
    let r = apply(&pool, &[], false).await;
    assert_eq!((r.excluded, r.excluded_held), (1, 0), "{r:?}");
    assert_eq!(r.written(), 1);
    assert!(!exists(&pool, EXCLUDED_ID).await);
    assert!(exists(&pool, "non_d1").await);
    for t in ["schedules", "game_forecasts"] {
        let left: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM {t}"))
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(left, 0, "{t}");
    }

    let again = apply(&pool, &[], false).await;
    assert_eq!(again.written(), 0, "{again:?}");
}

#[tokio::test]
async fn an_excluded_game_with_a_box_score_is_kept_and_reported() {
    let Some(pool) = isolated_pool().await else {
        return;
    };
    let game = insert_game(&pool, EXCLUDED_ID, d(11, 5), Some((80, 70))).await;
    sqlx::query("INSERT INTO team_game_stats (game_id) VALUES ($1)")
        .bind(game)
        .execute(&pool)
        .await
        .unwrap();

    let r = apply(&pool, &[], false).await;
    assert_eq!((r.excluded, r.excluded_held), (0, 1), "{r:?}");
    assert!(exists(&pool, EXCLUDED_ID).await);
}

#[tokio::test]
async fn a_duplicated_feed_row_is_written_once() {
    let Some(pool) = isolated_pool().await else {
        return;
    };
    let feed = vec![scheduled("g1", d(12, 1)), scheduled("g1", d(12, 2))];
    let r = apply(&pool, &feed, true).await;
    assert_eq!(r.inserted, 1);
}

#[tokio::test]
async fn a_completed_game_keeps_its_result_date_and_derived_flags() {
    let Some(pool) = isolated_pool().await else {
        return;
    };
    insert_game(&pool, "g1", d(11, 10), Some((80, 70))).await;
    // What compute_all and the window ingest left on it.
    sqlx::query(
        "UPDATE games SET is_neutral_site = true, is_conference = false, status = 'Final',
                          venue = 'T-Mobile Arena',
                          home_team_id = (SELECT id FROM teams WHERE natstat_id = 'DUKE'),
                          away_team_id = (SELECT id FROM teams WHERE natstat_id = 'UNC')
          WHERE natstat_id = 'g1'",
    )
    .execute(&pool)
    .await
    .unwrap();

    // The feed still carries the game the way NatStat labelled it before
    // `correct_swapped_games` fixed it: teams and scores crossed, plus a
    // different date and none of the derived flags.
    let mut row = scheduled("g1", d(11, 12));
    row.home_code = Some("UNC".into());
    row.away_code = Some("DUKE".into());
    row.home_score = Some(70);
    row.away_score = Some(80);
    row.is_conference = Some(true);
    row.status = Some("Final".into());
    let r = apply(&pool, &[row], true).await;
    assert_eq!(r.written(), 0, "{r:?}");

    let got: (
        NaiveDate,
        Option<i32>,
        bool,
        Option<bool>,
        Option<String>,
        bool,
    ) = sqlx::query_as(
        "SELECT game_date, home_score, is_neutral_site, is_conference, status,
                home_team_id = (SELECT id FROM teams WHERE natstat_id = 'DUKE')
           FROM games WHERE natstat_id = 'g1'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        got,
        (
            d(11, 10),
            Some(80),
            true,
            Some(false),
            Some("Final".into()),
            true
        )
    );
}

#[tokio::test]
async fn a_stored_unplayed_game_takes_its_result_from_the_feed() {
    let Some(pool) = isolated_pool().await else {
        return;
    };
    insert_game(&pool, "g1", d(11, 10), None).await;
    let mut row = scheduled("g1", d(11, 10));
    row.home_score = Some(80);
    row.away_score = Some(70);
    let r = apply(&pool, &[row], true).await;
    assert_eq!(r.updated, 1);
    let score: Option<i32> =
        sqlx::query_scalar("SELECT home_score FROM games WHERE natstat_id = 'g1'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(score, Some(80));
}

#[tokio::test]
async fn an_unplayed_game_follows_a_reschedule_and_fills_new_fields() {
    let Some(pool) = isolated_pool().await else {
        return;
    };
    insert_game(&pool, "g1", d(12, 1), None).await;
    let mut row = scheduled("g1", d(12, 3));
    row.is_neutral = true;
    row.venue = Some("Barclays Center".into());
    let r = apply(&pool, &[row], true).await;
    assert_eq!(r.updated, 1);

    let got: (NaiveDate, bool, Option<String>, Option<Uuid>) = sqlx::query_as(
        "SELECT game_date, is_neutral_site, venue, home_team_id FROM games WHERE natstat_id = 'g1'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (got.0, got.1, got.2.as_deref()),
        (d(12, 3), true, Some("Barclays Center"))
    );
    assert!(
        got.3.is_some(),
        "team code resolved to the season's teams row"
    );
}

/// A tip time fills in and follows a change, but a feed that reverts to "time
/// not set" keeps the last published time rather than going back to TBA.
#[tokio::test]
async fn tip_time_follows_changes_but_a_tba_cannot_blank_it() {
    let Some(pool) = isolated_pool().await else {
        return;
    };
    let tip = |row: &mut GameRow, h: u32| row.tip_time = NaiveTime::from_hms_opt(h, 0, 0);
    let read = |pool: PgPool| async move {
        sqlx::query_as::<_, (Option<NaiveTime>, Option<String>)>(
            "SELECT tip_time, venue_location FROM games WHERE natstat_id = 'g1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
    };

    let mut row = scheduled("g1", d(12, 3));
    tip(&mut row, 19);
    row.venue_location = Some("Ann Arbor, MI".into());
    assert_eq!(apply(&pool, &[row.clone()], true).await.inserted, 1);
    assert_eq!(
        read(pool.clone()).await,
        (
            NaiveTime::from_hms_opt(19, 0, 0),
            Some("Ann Arbor, MI".into())
        )
    );

    tip(&mut row, 21);
    assert_eq!(apply(&pool, &[row.clone()], true).await.updated, 1);
    assert_eq!(
        read(pool.clone()).await.0,
        NaiveTime::from_hms_opt(21, 0, 0)
    );

    row.tip_time = None;
    row.venue_location = None;
    assert_eq!(apply(&pool, &[row], true).await.written(), 0);
    assert_eq!(
        read(pool.clone()).await,
        (
            NaiveTime::from_hms_opt(21, 0, 0),
            Some("Ann Arbor, MI".into())
        )
    );
}

#[tokio::test]
async fn a_game_stored_under_another_season_is_left_alone() {
    let Some(pool) = isolated_pool().await else {
        return;
    };
    sqlx::query(
        "INSERT INTO games (id, natstat_id, season, game_date) VALUES (gen_random_uuid(), 'g1', 2026, '2026-01-05')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let r = apply(&pool, &[scheduled("g1", d(1, 5))], true).await;
    assert_eq!(r.written(), 0);
    let season: i32 = sqlx::query_scalar("SELECT season FROM games WHERE natstat_id = 'g1'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(season, 2026);
}

#[tokio::test]
async fn the_prune_deletes_only_unplayed_future_games_without_dependents() {
    let Some(pool) = isolated_pool().await else {
        return;
    };
    let gone = insert_game(&pool, "gone", d(12, 1), None).await;
    insert_game(&pool, "past_unscored", d(11, 1), None).await;
    insert_game(&pool, "future_scored", d(12, 1), Some((1, 0))).await;
    let forecast = insert_game(&pool, "has_forecast", d(12, 1), None).await;
    sqlx::query("INSERT INTO schedules VALUES ($1)")
        .bind(gone)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO game_forecasts VALUES ($1)")
        .bind(forecast)
        .execute(&pool)
        .await
        .unwrap();

    // The feed still lists a game, so the fetch is non-empty, and none of the above.
    let r = apply(&pool, &[scheduled("listed", d(12, 5))], true).await;

    assert_eq!(r.pruned, 1);
    assert!(!exists(&pool, "gone").await);
    let orphans: i64 = sqlx::query_scalar("SELECT count(*) FROM schedules WHERE game_id = $1")
        .bind(gone)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(orphans, 0, "the vanished game's schedules row goes with it");
    for kept in ["past_unscored", "future_scored", "has_forecast"] {
        assert!(exists(&pool, kept).await, "{kept} must survive the prune");
    }
    assert!(r.prune_note.unwrap().contains("kept 1"));
}

#[tokio::test]
async fn a_date_the_cbbd_refresh_corrected_is_kept() {
    let Some(pool) = isolated_pool().await else {
        return;
    };
    // The CBBD refresh moved this game to ESPN's date (#521); NatStat's feed
    // still lists the old one and must not move it back.
    insert_game(&pool, "fixed", d(12, 8), None).await;
    sqlx::query("UPDATE games SET date_source = 'cbbd' WHERE natstat_id = 'fixed'")
        .execute(&pool)
        .await
        .unwrap();
    insert_game(&pool, "plain", d(12, 8), None).await;
    let r = apply(
        &pool,
        &[scheduled("fixed", d(12, 7)), scheduled("plain", d(12, 9))],
        true,
    )
    .await;
    let date = |id: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, NaiveDate>("SELECT game_date FROM games WHERE natstat_id = $1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(date("fixed").await, d(12, 8));
    assert_eq!(
        date("plain").await,
        d(12, 9),
        "an unmarked game still follows the feed"
    );
    // The corrected game still takes the feed's other fields (its teams here).
    assert_eq!(r.updated, 2);
}

#[tokio::test]
async fn the_prune_leaves_a_game_cbbd_created_to_the_cbbd_refresh() {
    let Some(pool) = isolated_pool().await else {
        return;
    };
    // CBBD created this game (#521); NatStat's feed has never listed it, so
    // its absence there says nothing. NatStat adopts it if it ever lists the
    // game, and the CBBD schedule refresh prunes it if CBBD drops it.
    insert_game(&pool, "espn:401999999", d(12, 1), None).await;
    insert_game(&pool, "gone", d(12, 2), None).await;
    let r = apply(&pool, &[scheduled("listed", d(12, 5))], true).await;
    assert_eq!(r.pruned, 1);
    assert!(exists(&pool, "espn:401999999").await);
    assert!(!exists(&pool, "gone").await);
}

#[tokio::test]
async fn an_incomplete_fetch_never_prunes() {
    let Some(pool) = isolated_pool().await else {
        return;
    };
    insert_game(&pool, "gone", d(12, 1), None).await;
    let r = apply(&pool, &[scheduled("listed", d(12, 5))], false).await;
    assert_eq!(r.pruned, 0);
    assert!(exists(&pool, "gone").await);
    assert!(r.prune_note.unwrap().contains("incomplete"));
}

#[tokio::test]
async fn an_empty_feed_never_prunes() {
    let Some(pool) = isolated_pool().await else {
        return;
    };
    insert_game(&pool, "gone", d(12, 1), None).await;
    let r = apply(&pool, &[], true).await;
    assert_eq!(r.pruned, 0);
    assert!(exists(&pool, "gone").await);
}

#[tokio::test]
async fn a_prune_past_the_cap_is_refused_whole() {
    let Some(pool) = isolated_pool().await else {
        return;
    };
    // 300 unplayed games, 40 of them missing from the feed: past the 10% / 25 cap.
    let mut feed = Vec::new();
    for i in 0..300 {
        let id = format!("g{i}");
        insert_game(&pool, &id, d(12, 1), None).await;
        if i >= 40 {
            feed.push(scheduled(&id, d(12, 1)));
        }
    }
    let r = apply(&pool, &feed, true).await;
    assert_eq!(r.pruned, 0);
    assert!(r.prune_note.unwrap().contains("exceeds the cap"));
    assert!(exists(&pool, "g0").await);
}

#[tokio::test]
async fn double_booked_team_days_are_counted() {
    let Some(pool) = isolated_pool().await else {
        return;
    };
    let r = apply(
        &pool,
        &[scheduled("a", d(12, 1)), scheduled("b", d(12, 1))],
        true,
    )
    .await;
    // DUKE and UNC each play twice that day.
    assert_eq!(r.double_booked, 2);
}

/// `PRUNE_BLOCKERS` plus `schedules` (cleared by the prune) and the cascading
/// `game_projections` must be exactly the tables with a foreign key onto
/// `games`. A new one would otherwise make the prune's DELETE fail every night
/// — or, if it cascaded, silently delete its rows.
///
/// Reads the catalog of a throwaway database migrated from `migrations/`
/// (the `ingest_replay.rs` pattern): CI's database is empty, and a dev
/// database may lag the branch, so neither is the schema this code ships with.
#[tokio::test]
async fn prune_blockers_cover_every_foreign_key() {
    let Ok(url) = std::env::var("DATABASE_URL") else {
        return;
    };
    let base = PgConnectOptions::from_str(&url).expect("valid DATABASE_URL");
    let admin = PgPool::connect_with(base.clone()).await.expect("connect");
    let name = "cstat_test_prune_blockers";
    let _ = sqlx::query(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"))
        .execute(&admin)
        .await;
    sqlx::query(&format!("CREATE DATABASE {name}"))
        .execute(&admin)
        .await
        .expect("create throwaway database");
    let pool = PgPool::connect_with(base.database(name))
        .await
        .expect("connect to throwaway database");
    Database { pool: pool.clone() }
        .migrate()
        .await
        .expect("migrate throwaway database");
    let referencing: Result<Vec<String>, _> = sqlx::query_scalar(
        "SELECT DISTINCT c.conrelid::regclass::text FROM pg_constraint c
          WHERE c.contype = 'f' AND c.confrelid = 'public.games'::regclass",
    )
    .fetch_all(&pool)
    .await;
    // Drop before asserting, so a failure cannot leak the database.
    pool.close().await;
    let _ = sqlx::query(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"))
        .execute(&admin)
        .await;
    let mut referencing = referencing.expect("read catalog");
    referencing.sort();
    let mut expected: Vec<String> = PRUNE_BLOCKERS
        .iter()
        .map(|s| s.to_string())
        .chain([
            "schedules".to_string(),
            "game_projections".to_string(),
            "upcoming_game_projections".to_string(),
            "game_broadcasts".to_string(),
            "pregame_snapshots".to_string(),
            "game_lines".to_string(),
            "espn_game_lines".to_string(),
            "pregame_projections".to_string(),
            "source_parity_games".to_string(),
            // Cascades, and only ever holds finished games, which the prune
            // never deletes.
            "team_game_elo".to_string(),
        ])
        .collect();
    expected.sort();
    assert_eq!(referencing, expected);
}
