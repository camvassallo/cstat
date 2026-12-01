//! The CBBD schedule refresh (#521): the season's unplayed games from
//! CollegeBasketballData, so a NatStat outage does not freeze the schedule.
//!
//! These drive `cbbd_schedule::apply` (the half of the nightly step that makes
//! no CBBD call) against stored games and pin what it may write:
//!
//! - a scheduled CBBD game on no game of ours is created with the `espn:`
//!   placeholder id and its ESPN event, and a second run writes nothing;
//! - a NatStat game is never moved or deleted, only reported when CBBD lists
//!   it on another date;
//! - a game the refresh created follows CBBD's date, and is pruned when CBBD
//!   postpones it or stops listing it, unless something hangs off it;
//! - a dry run writes nothing.
//!
//! Isolation follows `cbbd_primary.rs`: one pinned connection and TEMP tables
//! shadowing every real table touched, each asserted to resolve into
//! `pg_temp*` before anything runs. Skips when `DATABASE_URL` is unset.

use chrono::{NaiveDate, NaiveTime};
use cstat_ingest::cbbd_schedule::{Confirm, Listing, ScheduleReport, apply};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use uuid::Uuid;

const SEASON: i32 = 2027;

fn ddl() -> Vec<&'static str> {
    vec![
        "CREATE TEMP TABLE games (id uuid PRIMARY KEY, natstat_id text UNIQUE, season int, \
            game_date date, home_team_id uuid, away_team_id uuid, home_score int, away_score int, \
            status text, is_neutral_site bool NOT NULL DEFAULT false, is_conference bool, \
            tip_time time, venue text, espn_id text, date_source text, \
            updated_at timestamp DEFAULT now(), \
            UNIQUE (espn_id, season))",
        "CREATE TEMP TABLE game_broadcasts (game_id uuid PRIMARY KEY, source_event_id text)",
        "CREATE TEMP TABLE schedules (game_id uuid)",
        "CREATE TEMP TABLE game_forecasts (game_id uuid)",
        "CREATE TEMP TABLE lineup_stints (game_id uuid)",
        "CREATE TEMP TABLE natstat_lineup_games (game_id uuid)",
        "CREATE TEMP TABLE natstat_lineups (game_id uuid)",
        "CREATE TEMP TABLE play_by_play (game_id uuid)",
        "CREATE TEMP TABLE player_game_stats (game_id uuid)",
        "CREATE TEMP TABLE team_game_stats (game_id uuid)",
    ]
}

const SHADOWED: [&str; 10] = [
    "games",
    "game_broadcasts",
    "schedules",
    "game_forecasts",
    "lineup_stints",
    "natstat_lineup_games",
    "natstat_lineups",
    "play_by_play",
    "player_game_stats",
    "team_game_stats",
];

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
    for ddl in ddl() {
        sqlx::query(ddl)
            .execute(&pool)
            .await
            .expect("create temp table");
    }
    for table in SHADOWED {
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
    Some(pool)
}

fn day(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

fn today() -> NaiveDate {
    day("2026-12-01")
}

/// Four teams of ours, by fixed id.
fn team(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

fn listing(event: &str, date: &str, home: u128, away: u128) -> Listing {
    Listing {
        event: event.into(),
        date: day(date),
        tip_time: NaiveTime::from_hms_opt(19, 30, 0),
        home: Some(team(home)),
        away: Some(team(away)),
        neutral: false,
        conference: Some(true),
        status: "scheduled".into(),
        venue: Some("Arena".into()),
        label: format!("{date} {away} at {home}"),
    }
}

async fn insert_game(pool: &PgPool, natstat: &str, date: &str, home: u128, away: u128) -> Uuid {
    let id = Uuid::new_v4();
    let espn = natstat.strip_prefix("espn:").map(str::to_string);
    sqlx::query(
        "INSERT INTO games (id, natstat_id, season, game_date, home_team_id, away_team_id, \
             espn_id) VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(id)
    .bind(natstat)
    .bind(SEASON)
    .bind(day(date))
    .bind(team(home))
    .bind(team(away))
    .bind(espn)
    .execute(pool)
    .await
    .unwrap();
    id
}

async fn run(pool: &PgPool, listings: &[Listing], dry_run: bool) -> ScheduleReport {
    let mut r = ScheduleReport {
        complete: true,
        dry_run,
        ..ScheduleReport::default()
    };
    apply(pool, SEASON, listings, today(), &mut r, Confirm::Off)
        .await
        .expect("apply");
    r
}

async fn game_date_of(pool: &PgPool, natstat: &str) -> Option<NaiveDate> {
    sqlx::query_scalar("SELECT game_date FROM games WHERE natstat_id = $1")
        .bind(natstat)
        .fetch_optional(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_game_natstat_never_listed_is_created_once() {
    let Some(pool) = isolated_pool().await else {
        return;
    };
    let listings = [listing("401990001", "2026-12-12", 1, 2)];

    let dry = run(&pool, &listings, true).await;
    assert_eq!(dry.created, 1, "the dry run counts what it would write");
    assert_eq!(game_date_of(&pool, "espn:401990001").await, None);

    let r = run(&pool, &listings, false).await;
    assert_eq!(r.created, 1);
    let (espn, tip, conf): (Option<String>, Option<NaiveTime>, Option<bool>) = sqlx::query_as(
        "SELECT espn_id, tip_time, is_conference FROM games WHERE natstat_id = 'espn:401990001'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(espn.as_deref(), Some("401990001"));
    assert_eq!(tip, NaiveTime::from_hms_opt(19, 30, 0));
    assert_eq!(conf, Some(true));

    let again = run(&pool, &listings, false).await;
    assert_eq!(again.written(), 0, "a second run writes nothing");
    assert_eq!(again.matched, 1);
}

#[tokio::test]
async fn a_natstat_game_gets_cbbds_date_but_is_never_deleted() {
    let Some(pool) = isolated_pool().await else {
        return;
    };
    // NatStat's game, tied to its event by the broadcasts step, which CBBD
    // (ESPN's date) lists a day later: NatStat's wrong date. One more NatStat
    // game CBBD does not list at all, which stays where it is.
    let tied = insert_game(&pool, "1517000", "2026-12-12", 1, 2).await;
    sqlx::query("INSERT INTO game_broadcasts VALUES ($1, '401990002')")
        .bind(tied)
        .execute(&pool)
        .await
        .unwrap();
    insert_game(&pool, "1517001", "2026-12-14", 3, 4).await;
    // And one CBBD lists a week off: not one game's wrong date.
    insert_game(&pool, "1517003", "2026-12-20", 1, 4).await;

    let listings = [
        listing("401990002", "2026-12-13", 1, 2),
        listing("401990008", "2026-12-26", 1, 4),
    ];
    let r = run(&pool, &listings, false).await;
    assert_eq!(r.dates_fixed.len(), 1);
    assert_eq!(
        game_date_of(&pool, "1517000").await,
        Some(day("2026-12-13"))
    );
    let source: Option<String> =
        sqlx::query_scalar("SELECT date_source FROM games WHERE natstat_id = '1517000'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(source.as_deref(), Some("cbbd"));
    assert_eq!(
        game_date_of(&pool, "1517001").await,
        Some(day("2026-12-14"))
    );
    assert_eq!(
        game_date_of(&pool, "1517003").await,
        Some(day("2026-12-20"))
    );
    assert_eq!(r.date_disagreements.len(), 1);
    assert_eq!(r.pruned, 0);

    // The next night the date already agrees: nothing to write.
    let again = run(&pool, &listings, false).await;
    assert_eq!(again.written(), 0);
}

#[tokio::test]
async fn a_created_game_follows_cbbd_and_goes_when_cbbd_drops_it() {
    let Some(pool) = isolated_pool().await else {
        return;
    };
    insert_game(&pool, "espn:401990003", "2026-12-12", 1, 2).await;
    insert_game(&pool, "espn:401990004", "2026-12-15", 3, 4).await;
    let held = insert_game(&pool, "espn:401990005", "2026-12-16", 1, 4).await;
    // Something hangs off this one, so it is kept rather than pruned.
    sqlx::query("INSERT INTO game_forecasts VALUES ($1)")
        .bind(held)
        .execute(&pool)
        .await
        .unwrap();

    // CBBD moves the first game a day and lists neither of the others.
    let r = run(&pool, &[listing("401990003", "2026-12-13", 1, 2)], false).await;
    assert_eq!(r.moved, 1);
    assert_eq!(
        game_date_of(&pool, "espn:401990003").await,
        Some(day("2026-12-13"))
    );
    assert_eq!(r.pruned, 1);
    assert_eq!(r.prune_held, 1);
    assert_eq!(game_date_of(&pool, "espn:401990004").await, None);
    assert!(game_date_of(&pool, "espn:401990005").await.is_some());
}

#[tokio::test]
async fn a_postponed_created_game_is_pruned() {
    let Some(pool) = isolated_pool().await else {
        return;
    };
    insert_game(&pool, "espn:401990006", "2026-12-12", 1, 2).await;
    let mut l = listing("401990006", "2026-12-12", 1, 2);
    l.status = "postponed".into();
    let r = run(&pool, &[l], false).await;
    assert_eq!(r.pruned, 1);
    assert_eq!(game_date_of(&pool, "espn:401990006").await, None);
}

#[tokio::test]
async fn natstats_game_beyond_the_broadcast_window_is_not_duplicated() {
    let Some(pool) = isolated_pool().await else {
        return;
    };
    // NatStat's game has no ESPN event yet (more than two weeks out).
    insert_game(&pool, "1517002", "2027-01-10", 1, 2).await;
    let r = run(&pool, &[listing("401990007", "2027-01-10", 2, 1)], false).await;
    assert_eq!(r.created, 0);
    assert_eq!(r.matched_by_teams, 1);
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM games")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 1);
}
