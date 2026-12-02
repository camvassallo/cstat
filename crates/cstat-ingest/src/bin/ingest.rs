use anyhow::{Context, Result};
use chrono::NaiveDate;
use clap::{Parser, Subcommand};
use cstat_core::Database;
use cstat_ingest::current_natstat_season;
use cstat_ingest::ingest::{BootstrapOptions, SeasonIngester};
use cstat_ingest::{NatStatClient, TorkvikClient};
use tracing::{info, warn};

/// CLI default for `--year`. Resolved at parse time so the binary picks up
/// the current NCAA basketball season automatically as the calendar rolls
/// over (Nov+ → next year).
fn default_season() -> i32 {
    current_natstat_season()
}

/// CLI default for `rosters --year`. The rule and the trap it avoids live in
/// [`cstat_ingest::roster_season_for_date`], beside the other calendar rules —
/// it is deliberately NOT `default_season() + 1`.
fn default_roster_season() -> i32 {
    cstat_ingest::roster_season_for_date(cstat_ingest::today_utc())
}

/// Default `nightly` window: yesterday..today (UTC). Run at ~04:30 ET this
/// covers the prior night's games plus any corrections from NatStat's overnight
/// re-tabulation. Returns `(from, to)` as `YYYY-MM-DD`.
fn default_nightly_window() -> (String, String) {
    let today = cstat_ingest::today_utc();
    let yesterday = today - chrono::Duration::days(1);
    (
        yesterday.format("%Y-%m-%d").to_string(),
        today.format("%Y-%m-%d").to_string(),
    )
}

#[derive(Parser)]
#[command(name = "cstat-ingest", about = "NatStat data ingestion CLI for cstat")]
struct Cli {
    /// Clear all cached API responses before running (forces fresh fetches).
    #[arg(long, global = true)]
    no_cache: bool,

    #[command(subcommand)]
    command: Commands,
}

/// CLI spelling of `torvik::ReconcileLinks`, minus `Off` — absence of the flag
/// is off.
#[derive(Clone, Copy, Debug, clap::ValueEnum)]
enum ReconcileLinksArg {
    Report,
    Apply,
}

#[derive(Subcommand)]
enum Commands {
    /// Bootstrap a season end-to-end: NatStat ingest + Torvik + compute.
    /// One command for "add a new season". Use `--no-torvik` / `--no-compute`
    /// to skip parts (e.g. when you'll batch them yourself).
    Season {
        /// Season year (e.g. 2026 for the 2025-26 season). Defaults to the
        /// current NCAA basketball season.
        #[arg(short, long, default_value_t = default_season())]
        year: i32,

        /// Skip the Barttorvik player-stats step.
        #[arg(long)]
        no_torvik: bool,

        /// Skip the compute pipeline.
        #[arg(long)]
        no_compute: bool,
    },

    /// Ingest only teams for a season.
    Teams {
        #[arg(short, long, default_value_t = default_season())]
        year: i32,
    },

    /// Ingest only players for a season.
    Players {
        #[arg(short, long, default_value_t = default_season())]
        year: i32,
    },

    /// Ingest everything for a single team: roster, details (TCR), and player performances.
    Team {
        /// Team code (e.g. DUKE, UNC, KU)
        code: String,

        #[arg(short, long, default_value_t = default_season())]
        year: i32,

        /// After ingest, run the season-wide compute pipeline so the new
        /// rows get rate stats, percentiles, AdjEM, etc. Compute is
        /// season-scoped, not team-scoped, so this re-derives every team
        /// for `year` — handy after `team` but heavier than the bare ingest.
        #[arg(long)]
        also_compute: bool,
    },

    /// Ingest games (and optionally box scores) for a date range.
    Games {
        #[arg(short, long, default_value_t = default_season())]
        year: i32,

        /// Start date (YYYY-MM-DD). If omitted, fetches full season.
        #[arg(long)]
        from: Option<String>,

        /// End date (YYYY-MM-DD). If omitted, fetches full season.
        #[arg(long)]
        to: Option<String>,
    },

    /// Ingest player performances (box scores) for a date range.
    Perfs {
        #[arg(short, long, default_value_t = default_season())]
        year: i32,

        /// Start date (YYYY-MM-DD). If omitted, fetches full season.
        #[arg(long)]
        from: Option<String>,

        /// End date (YYYY-MM-DD). If omitted, fetches full season.
        #[arg(long)]
        to: Option<String>,
    },

    /// Ingest play-by-play via the live API (intra-season path). Requires a
    /// date, date range, or gamecode — there is intentionally NO full-season
    /// default, since that's ~6,700 calls / ~13 hrs at the 500/hr cap. For
    /// backfill use `bootstrap-csv --with-pbp` (CSV `COPY`, seconds/season).
    /// Raw PBP is stored locally only and never synced to prod.
    PlayByPlay {
        #[arg(short, long, default_value_t = default_season())]
        year: i32,

        /// Single date (YYYY-MM-DD), e.g. yesterday's games for the nightly job.
        #[arg(long)]
        date: Option<String>,

        /// Start date (YYYY-MM-DD), paired with --to for a range.
        #[arg(long)]
        from: Option<String>,

        /// End date (YYYY-MM-DD), paired with --from for a range.
        #[arg(long)]
        to: Option<String>,

        /// Single NatStat gamecode (e.g. 1511104).
        #[arg(long)]
        gamecode: Option<String>,
    },

    /// Capture NatStat's per-game server-computed 5-man lineup units (the
    /// `games;lineups` hydrate) into the durable `natstat_lineups` tables —
    /// the Tier-2 cross-season membership source. ~1 call per Final game (a
    /// season ≈ 11-13 hrs at the 500/hr cap); restart-safe — already-captured
    /// games are skipped via the `natstat_lineup_games` ledger. Local-only,
    /// never synced to prod.
    Lineups {
        #[arg(short, long, default_value_t = default_season())]
        year: i32,

        /// Stop after fetching N games (budget control for partial runs).
        #[arg(long)]
        limit: Option<u64>,

        /// Re-attempt games previously recorded as errors.
        #[arg(long)]
        retry_errors: bool,
    },

    /// Incremental update: fetch recent games and performances, then run
    /// compute so derived stats stay fresh. Use `--no-compute` to skip the
    /// post-step (e.g. when batching several updates).
    Update {
        #[arg(short, long, default_value_t = default_season())]
        year: i32,

        /// Start date (YYYY-MM-DD)
        #[arg(long)]
        from: String,

        /// End date (YYYY-MM-DD)
        #[arg(long)]
        to: String,

        /// Skip the compute pipeline at the end.
        #[arg(long)]
        no_compute: bool,
    },

    /// Nightly in-season refresh: the full served-critical input set (box
    /// scores + game forecasts + Torvik with per-game persistence) followed by
    /// compute, with each step recorded to the `ingest_runs` ledger. Unlike
    /// `update`, this refreshes Torvik BEFORE compute so the served CamPom /
    /// pit_cam_v3 inputs don't go stale. Defaults the window to yesterday..today
    /// (UTC) so late stat corrections are picked up.
    Nightly {
        #[arg(short, long, default_value_t = default_season())]
        year: i32,

        /// Start date (YYYY-MM-DD). Defaults to yesterday (UTC).
        #[arg(long)]
        from: Option<String>,

        /// End date (YYYY-MM-DD). Defaults to today (UTC).
        #[arg(long)]
        to: Option<String>,

        /// Skip the compute pipeline at the end.
        #[arg(long)]
        no_compute: bool,
    },

    /// Offline season-replay harness (M4): replay a historical season's CSVs
    /// through the REAL nightly orchestrator, window by window, against an
    /// isolated sim database — synthesized NatStat fixtures in api_cache, no
    /// live API calls, no rate budget, invariant checks after every window,
    /// and an idempotency re-run at the end. Refuses to run against the main
    /// or prod database. Start the sim DB with:
    /// `docker compose --profile sim up -d postgres-sim`
    Simulate {
        #[arg(short, long, default_value_t = default_season())]
        year: i32,

        /// Replay start date (YYYY-MM-DD), e.g. the season's opening day.
        #[arg(long)]
        from: String,

        /// Replay end date (YYYY-MM-DD).
        #[arg(long)]
        to: String,

        /// Days per simulated nightly window (1 = the production daily
        /// cadence; 7 ≈ a weekly catch-up / self-heal window).
        #[arg(long, default_value_t = 1)]
        step_days: i64,

        /// Drop + recreate the sim DB schema before replaying.
        #[arg(long)]
        reset: bool,

        /// Sim database URL. Defaults to $CSTAT_SIM_DATABASE_URL, then the
        /// docker-compose sim service (postgres://cstat:cstat@localhost:5433/cstat_sim).
        #[arg(long)]
        database_url: Option<String>,

        /// Directory holding the season CSV exports.
        #[arg(long, default_value = "data/natstat_csv")]
        csv_dir: std::path::PathBuf,

        /// Ingest-only replay: skip compute (and the compute-dependent
        /// invariant checks) in each window.
        #[arg(long)]
        no_compute: bool,
    },

    /// Archive NatStat's per-game Elo log (`/elo`) into `team_elo_games`.
    /// Nothing served reads it: the served Elo is the in-house rating
    /// `compute` writes (`cstat_core::team_elo`, #522).
    Elo {
        #[arg(short, long, default_value_t = default_season())]
        year: i32,
    },

    /// Ingest per-game forecasts (ELO snapshots, win exp) from /forecasts.
    /// Betting lines left this feed with the 2026 season; see `lines`.
    Forecasts {
        #[arg(short, long, default_value_t = default_season())]
        year: i32,
    },

    /// Ingest spreads, moneylines and totals into `game_lines` from NatStat's
    /// /pointspread, /moneyline and /overunder endpoints. Defaults to the whole
    /// season (Oct 1 to Apr 30); the nightly runs a narrow window as `lines`.
    Lines {
        #[arg(short, long, default_value_t = default_season())]
        year: i32,
        /// First game date, YYYY-MM-DD.
        #[arg(long)]
        from: Option<String>,
        /// Last game date, YYYY-MM-DD.
        #[arg(long)]
        to: Option<String>,
    },

    /// Run compute pipeline: derive season stats, schedules, percentiles from raw data.
    Compute {
        #[arg(short, long, default_value_t = default_season())]
        year: i32,
    },

    /// Recompute the in-house Elo over every season of `games` into
    /// `team_game_elo`, writing only rows that changed. `compute` runs the same
    /// step; this is it alone, for the first backfill or a check. Reads only
    /// our own tables: no NatStat call.
    TeamElo,

    /// Refit a season's pooled RAPM into `player_rapm` (the nightly's `rapm`
    /// step), the Rust port of `training/rapm.py`'s default mode. The window
    /// is the season and the two before it; seasons this database has no
    /// play-by-play for are read from `rapm_stint_history`, and a window
    /// season in neither fails the fit. No NatStat call.
    ///
    /// `--build-history --years 2025,2026` instead rebuilds
    /// `rapm_stint_history` from this database's `lineup_stints`, for pushing
    /// to prod with `sync_to_prod.sh --tables rapm_stint_history`.
    Rapm {
        #[arg(short, long, default_value_t = default_season())]
        year: i32,

        /// Fit and print without writing `player_rapm`.
        #[arg(long)]
        dry_run: bool,

        /// Write the fitted rows to this CSV (player_id, o, d, net,
        /// possessions, stints), e.g. to compare with `rapm.py`.
        #[arg(long)]
        out: Option<std::path::PathBuf>,

        /// Rebuild `rapm_stint_history` for `--years` instead of fitting.
        #[arg(long)]
        build_history: bool,

        /// Seasons for `--build-history`, comma-separated.
        #[arg(long, value_delimiter = ',')]
        years: Vec<i32>,
    },

    /// Refresh a season's full schedule from NatStat: batched, writes only
    /// changed games, prunes unplayed games the feed dropped. The nightly runs
    /// this as `schedule_refresh`; standalone it does not rebuild `schedules`
    /// (run `compute` after, as with `games`).
    Schedule {
        #[arg(short, long, default_value_t = default_season())]
        year: i32,
    },

    /// Show rate limit status.
    Status,

    /// Preflight connectivity check: ping every feed (DB, NatStat, Torvik, and
    /// 247 if a JWT is set) and report reachable/skipped/down. Exits non-zero if
    /// a serving-critical feed is down (or, with --strict, if any feed is down).
    Preflight {
        #[arg(short, long, default_value_t = default_season())]
        year: i32,

        /// Also fail (non-zero exit) when a non-critical feed (247) is down.
        #[arg(long)]
        strict: bool,
    },

    /// Clean up expired cache entries.
    CleanCache,

    /// Ingest Barttorvik player season stats (advanced metrics, shot zones, bio).
    Torvik {
        #[arg(short, long, default_value_t = default_season())]
        year: i32,

        /// Also backfill missing rebounds from Torvik game-level data.
        #[arg(long)]
        rebounds: bool,

        /// Also persist per-game Torvik rows into `torvik_player_game_stats`.
        /// Prereq for point-in-time CamPom (see ROADMAP §"CamPom overfitting audit").
        #[arg(long)]
        persist_games: bool,

        /// One-time repair (#332), run on top of the normal ingest for the
        /// year: after linking, find rows still holding a `player_id` this run
        /// did not produce — the links the upsert's COALESCE preserves forever
        /// — and `report` them or `apply` the clear. Only rows whose Torvik
        /// team resolved count, and apply refuses when the set is too large a
        /// share of the season to be legacy residue. Not for the nightly.
        #[arg(long, value_enum)]
        reconcile_links: Option<ReconcileLinksArg>,
    },

    /// Ingest head coaches from barttorvik's `coachdict.json` into the
    /// `coaches` / `coach_seasons` tables. One HTTP call covers every season;
    /// we land the seasons we carry teams for, resolving each coachdict team
    /// name to a cstat team and flagging offseason coaching changes (`is_new_hc`).
    /// Foundation for the Coach-Above-Expectation metric — see
    /// `docs/coach_above_expectation_design.md`.
    Coaches {
        /// Restrict ingest to a single season. Defaults to all seasons present
        /// in the `teams` table. (The change-flag still reads the full dict.)
        #[arg(short, long)]
        year: Option<i32>,
    },

    /// End-to-end backtest for the roster-impact projection
    /// pipeline. Composes projected rosters for each target season, scores
    /// them with roster_impact_model.onnx, and compares to actual AdjEM.
    ProjectionsBacktest {
        /// Target seasons to backtest (comma-separated). Defaults to
        /// 2022..2026 — every season the projected roster can be
        /// reconstructed for (transfers solid 2021+, recruits 2014+).
        #[arg(long, value_delimiter = ',', default_values_t = [2022, 2023, 2024, 2025, 2026])]
        years: Vec<i32>,

        /// Optional JSON dump of per-team predictions for downstream
        /// residual analysis. One record per scored team:
        /// `{team_id, team_name, season, roster_proj, boxscore_proj, baseline, actual}`.
        #[arg(long)]
        output: Option<std::path::PathBuf>,

        /// Also write the calibrator's ex-ante training frame — every
        /// composed team-season's 27 roster-impact features plus its actual
        /// AdjEM — which `train_roster_impact_model.py` reads from
        /// `training/frames/roster_impact_ex_ante.json`.
        #[arg(long)]
        frame_out: Option<std::path::PathBuf>,

        /// Compose and write `--frame-out` WITHOUT scoring: needs no LOSO
        /// models, so the frame can be cut before the calibrator that is
        /// trained on it exists (the `frame` stage of retrain_downstream.sh).
        #[arg(long, requires = "frame_out")]
        frame_only: bool,

        /// Compose completed target seasons with the retroactive no-show
        /// exclusion (recruits who never recorded a box score dropped), the
        /// way the displayed historical grade does. The default is the
        /// served, ex-ante composition; this exists for comparisons only and
        /// must not feed a training frame (#362).
        #[arg(long)]
        retro_exclude_no_shows: bool,
    },

    /// Materialize the preseason roster-impact projection per (season, team)
    /// into `team_preseason_projection`. Runs the same season-wide roster-impact
    /// composition `/api/projections` does, once per target year, and writes
    /// each team's projected AdjEM so the predict route can read it cheaply
    /// for the preseason × pit early-season blend (ROADMAP §6).
    ComputeProjections {
        /// Target seasons to compute (comma-separated). Each needs
        /// `transfers(year − 1)` + recruits + a played base season.
        #[arg(long, value_delimiter = ',', default_values_t = [2024, 2025, 2026])]
        years: Vec<i32>,
        /// Only fill the AdjO / AdjD halves of rows that lack them, leaving
        /// every stored net alone. The safe form for a season in progress,
        /// whose anchor a plain run would replace from the current roster.
        #[arg(long)]
        fill_halves: bool,
    },

    /// Materialize the pre-game projection for every completed game into
    /// `game_projections`, so `GET /api/teams/{id}` reads a row per schedule
    /// game instead of running the model per game per page view (#266).
    ///
    /// Also materializes `upcoming_game_projections` (the Schedule tab's
    /// unplayed games, #429) for the same seasons — a no-op for a played one.
    ///
    /// The nightly runs this for the current season; use it directly to
    /// backfill historical seasons, or to re-materialize after a retrain.
    /// Batches by cutoff date — every game on a date shares one point-in-time
    /// cohort — so a full season costs ~150 rebuilds rather than ~5,600.
    GameProjections {
        /// Seasons to sweep (comma-separated). Defaults to the current season.
        #[arg(long, value_delimiter = ',')]
        years: Option<Vec<i32>>,
    },

    /// Retroactive picks for past seasons (#447): grade every played game's
    /// projection against its lines by the live record's rules, print a record
    /// per season, and write one CSV row per game for pick-selection research.
    /// Stored projections are honest only for a season the model that wrote
    /// them never trained on: re-run `game-projections` with the held-out
    /// bundles first (#468), or the record shows the leak.
    BacktestPicks {
        /// Seasons to grade (comma-separated).
        #[arg(long, value_delimiter = ',', required = true)]
        years: Vec<i32>,
        /// Per-game CSV to write. Omit to print the records only.
        #[arg(long)]
        out: Option<std::path::PathBuf>,
    },

    /// Freeze every untipped game's projection into `pregame_projections`, the
    /// record the Schedule tab's prediction stats grade. The nightly runs this
    /// as `pregame_freeze`; run it by hand after `game-projections`, before the
    /// day's first tip, to recover a night whose freeze failed.
    PregameFreeze {
        #[arg(short, long, default_value_t = default_season())]
        year: i32,
    },

    /// Correct played games a team with no projection left short, using nothing
    /// from after each game: debuts get their preseason projection, and frozen
    /// model rows get the blend they skipped. Reports only without `--apply`.
    PregameBackfill {
        #[arg(short, long, default_value_t = default_season())]
        year: i32,
        /// When the fallback anchor deployed (e.g. 2026-11-06T12:00:00Z). Frozen
        /// rows from after it are already blended and must not be touched.
        #[arg(long)]
        captured_before: chrono::DateTime<chrono::Utc>,
        #[arg(long)]
        apply: bool,
    },

    /// Refresh TV networks, and the tip times the schedule feed lists as TBA,
    /// from the second schedule source into `game_broadcasts` (#430).
    ///
    /// The nightly covers today through two weeks out. Use this to backfill a
    /// wider window (times are published months ahead; networks only weeks).
    /// Reports how many of our games went unmatched.
    Broadcasts {
        /// First Eastern day (YYYY-MM-DD). Defaults to today, Eastern.
        #[arg(long)]
        from: Option<chrono::NaiveDate>,
        /// Last Eastern day, inclusive. Defaults to `from` plus two weeks.
        #[arg(long)]
        to: Option<chrono::NaiveDate>,
        /// Match, and work out which games would be taken off an ESPN event
        /// that is not theirs (with the CBBD box rows, plays, scores and ESPN
        /// lines that came through it), then roll it all back and print it.
        #[arg(long)]
        dry_run: bool,
    },

    /// Copy CollegeBasketballData's games, box scores and play coverage for an
    /// Eastern date range into the `cbbd_*` shadow tables, for `source-parity`
    /// (docs/natstat_migration_plan.md). The nightly covers the last two days;
    /// use this to backfill. Needs `CBBD_API_KEY`. Costs three calls per 7 days
    /// plus one per day (and one more) for plays, against a monthly quota.
    CbbdShadow {
        /// First Eastern day (YYYY-MM-DD).
        #[arg(long)]
        from: chrono::NaiveDate,
        /// Last Eastern day, inclusive. Defaults to `from`.
        #[arg(long)]
        to: Option<chrono::NaiveDate>,
        /// Skip `/plays/date` (one call and up to ~60 MB per day).
        #[arg(long)]
        no_plays: bool,
    },

    /// Load CollegeBasketballData play-by-play into `play_by_play` for the
    /// games of an Eastern date range, from season 2027 on: it replaces
    /// NatStat's plays for every game CBBD has (docs/natstat_migration_plan.md
    /// §4.5 step 4). One CBBD call per UTC day; needs the CBBD shadow box
    /// scores and ESPN ids for the window (`cbbd-shadow`, `map-espn-ids`) to
    /// resolve players. Re-running a window is a no-op.
    CbbdPlays {
        /// First Eastern day (YYYY-MM-DD).
        #[arg(long)]
        from: chrono::NaiveDate,
        /// Last Eastern day, inclusive. Defaults to `from`.
        #[arg(long)]
        to: Option<chrono::NaiveDate>,
        /// Report what would be written; write nothing.
        #[arg(long)]
        dry_run: bool,
        /// Keep each day's raw response in this directory and read it back
        /// on a re-run instead of calling CBBD (development; ~60 MB a day).
        #[arg(long)]
        cache_dir: Option<std::path::PathBuf>,
    },

    /// Compare the NatStat-fed tables with the CBBD shadow tables, game by game,
    /// over an Eastern date range. Makes no API call; read-only unless
    /// `--record`. `--summary-days N` prints the stored record the nightly's
    /// `source_parity` step keeps instead (docs/natstat_migration_plan.md §5).
    SourceParity {
        /// First Eastern day (YYYY-MM-DD). Required unless `--summary-days`.
        #[arg(long, required_unless_present = "summary_days")]
        from: Option<chrono::NaiveDate>,
        /// Last Eastern day, inclusive. Defaults to `from`.
        #[arg(long)]
        to: Option<chrono::NaiveDate>,
        /// Also write one CSV row per game to this path.
        #[arg(long)]
        csv: Option<std::path::PathBuf>,
        /// Store the result per day in `source_parity_days` /
        /// `source_parity_games`, as the nightly does (a backfill).
        #[arg(long)]
        record: bool,
        /// Print the stored per-day record over the last N stored days, its
        /// totals and every stored disagreement, and compare nothing.
        #[arg(long, conflicts_with_all = ["from", "to", "csv", "record"])]
        summary_days: Option<i64>,
    },

    /// Write ESPN ids onto `games`, `players` and `teams` for the games of an
    /// Eastern date range (docs/natstat_migration_plan.md §3): games from
    /// `game_broadcasts`, players and teams from the CBBD shadow box scores.
    /// Reads local tables; the teams need one CBBD `/teams` call, cached for a
    /// month, and are skipped without `CBBD_API_KEY`. Never overwrites a stored
    /// id; conflicts are reported, not written. The nightly covers the last
    /// two days; use this to backfill.
    MapEspnIds {
        /// First Eastern day (YYYY-MM-DD).
        #[arg(long)]
        from: chrono::NaiveDate,
        /// Last Eastern day, inclusive. Defaults to `from`.
        #[arg(long)]
        to: Option<chrono::NaiveDate>,
    },

    /// Link the season's stored Torvik rows that have no player yet, with the
    /// Torvik ingest's own linker and no fetch: a player the CBBD gap-fill
    /// created after the night's Torvik step gets his Torvik row, and with it
    /// the `torvik_pid` that links his earlier seasons. Never changes a stored
    /// link. The nightly runs it after the gap-fill when it creates players.
    TorvikRelink {
        /// Season (defaults to the current one).
        #[arg(long)]
        year: Option<i32>,
    },

    /// Refresh the season's unplayed games from CollegeBasketballData (#521):
    /// create a scheduled game on no game of ours when nothing of ours may
    /// already be it, move or prune the games this created when CBBD moves or
    /// drops them, move a NatStat game NatStat put a day or so off ESPN's date
    /// (only its date; never deletes one), report other date disagreements,
    /// and remove excluded games. About one `/games` call per
    /// month of schedule left, cached for six hours. The nightly runs it.
    CbbdSchedule {
        #[arg(short, long)]
        year: Option<i32>,
        /// First Eastern day to read. Defaults to today.
        #[arg(long)]
        from: Option<chrono::NaiveDate>,
        /// Report what would be written, and write nothing.
        #[arg(long)]
        dry_run: bool,
    },

    /// Fill the box scores NatStat is missing from the CBBD shadow tables, and
    /// finish games NatStat left at an in-progress status, over an Eastern
    /// date range (docs/natstat_migration_plan.md §4.5 steps 3 and 5). Reads
    /// local tables only; makes no API call. NatStat stays primary: a game with
    /// any box row is left alone, and a game's box is written only when every
    /// CBBD player line resolves to one of our players or, guarded, to a new
    /// one created with it. A CBBD final on no game of ours, between two teams
    /// of ours, is created with its box when nothing of ours may already be
    /// that game. The nightly covers the last week.
    GapFill {
        /// First Eastern day (YYYY-MM-DD).
        #[arg(long)]
        from: chrono::NaiveDate,
        /// Last Eastern day, inclusive. Defaults to `from`.
        #[arg(long)]
        to: Option<chrono::NaiveDate>,
        /// Report what would be written, and write nothing.
        #[arg(long)]
        dry_run: bool,
    },

    /// Read a date range's lines from the second source into `espn_game_lines`
    /// (#448). The nightly covers last night and today; use this to backfill.
    EspnLines {
        /// First Eastern day (YYYY-MM-DD).
        #[arg(long)]
        from: chrono::NaiveDate,
        /// Last Eastern day, inclusive. Defaults to `from`.
        #[arg(long)]
        to: Option<chrono::NaiveDate>,
    },

    /// Daytime refresh of ESPN betting lines and broadcast listings, on its
    /// own cron between nightly runs. No box scores and no compute.
    Hourly {
        #[arg(short, long, default_value_t = default_season())]
        year: i32,
    },

    /// Draft tweets from the site's data and post them to the
    /// `#social-drafts` Slack channel for a person to proofread
    /// (docs/social_drafts.md). Meant to run hourly: each job checks for
    /// itself whether it is due, and nothing is posted twice.
    Social {
        /// Which jobs to consider (comma-separated). Default: all.
        #[arg(long, value_delimiter = ',', value_enum)]
        jobs: Option<Vec<cstat_ingest::social::Job>>,
        /// Replay a day (YYYY-MM-DD): the slate date for games of the day,
        /// the game date for lines and recaps. Skips the time gates.
        #[arg(long)]
        date: Option<chrono::NaiveDate>,
        /// Print the Slack payloads instead of posting. Writes nothing.
        #[arg(long)]
        dry_run: bool,
        /// Ignore the time gates and what was already sent.
        #[arg(long)]
        force: bool,
        /// Template drafts only, even with ANTHROPIC_API_KEY set.
        #[arg(long)]
        no_llm: bool,
    },

    /// Rescore every past team that had a projected player who never played,
    /// under four ways of pricing his minutes (#420). Report only; writes
    /// nothing.
    AvailabilityExperiment {
        /// Target seasons (comma-separated). Default: 2016-2026.
        #[arg(long, value_delimiter = ',')]
        years: Vec<i32>,
    },

    /// Per-week crossover calibration for the preseason × pit early-season
    /// blend (ROADMAP §6). Replays a played season's games week by week and
    /// reports preseason-only / pit-only / best-blend MAE on the shared subset,
    /// the currently-scheduled blend's MAE, the crossover week, and an HCA
    /// sweep. Needs `compute-projections --years YEAR` to have run first.
    MeasureBlendAccuracy {
        /// Seasons to pool for the calibration (comma-separated, any order).
        /// Each must be a played season with preseason projections
        /// materialized. Default: every such season (2016–2026 today) — the
        /// walk-forward trains on all earlier seasons, so a short list leaves
        /// it with one or two folds.
        #[arg(long, value_delimiter = ',')]
        years: Vec<i32>,

        /// Also write every scored game's two legs and actual margin to this
        /// CSV, for offline analysis without re-running the model.
        #[arg(long)]
        dump: Option<std::path::PathBuf>,

        /// Score each season the game models trained on with the walk-forward
        /// bundle that never saw it (`MODEL_DIR/heldout/`, #468) instead of
        /// the served models. Use it for any fit that will be shipped; the
        /// first trained-on season has no held-out model and is dropped.
        #[arg(long)]
        heldout: bool,
    },

    /// Compare CamPom composites in torvik_player_stats against an external reference CSV.
    /// Pass condition: max abs diff < 0.01 across every CamPom intermediate and final.
    CampomParity {
        #[arg(short, long, default_value_t = default_season())]
        year: i32,

        /// Path to the baseline CSV. Defaults to docs/campom_2026_baseline.csv.
        #[arg(long, default_value = "docs/campom_2026_baseline.csv")]
        baseline: std::path::PathBuf,
    },

    /// Ingest the 247Sports transfer portal for a class year (matches 247's `year=`
    /// query param, i.e. the spring portal-cycle calendar year, NOT cstat-season).
    /// Requires TFS_247_JWT env var (capture from DevTools; ~6 hour expiry).
    Transfers {
        #[arg(short, long, default_value_t = default_season())]
        year: i32,

        /// Skip pages whose lastUpdated predates our DB cursor.
        /// Default is a full refresh (every page touched).
        #[arg(long)]
        incremental: bool,

        /// Load from a local snapshot file instead of hitting the live API.
        /// Useful for the initial seed and for reproducible local dev.
        #[arg(long)]
        bootstrap_from: Option<std::path::PathBuf>,

        /// Skip ingest entirely and only run the cstat_player_id resolution
        /// pass against the rows already in the `transfers` table. Useful for
        /// back-resolving historical years once the destination season's
        /// players are ingested. Mutually exclusive with `--bootstrap-from`
        /// and ignores `--incremental`.
        #[arg(long, conflicts_with = "bootstrap_from")]
        resolve_only: bool,

        /// Skip the cstat_player_id resolution pass after ingest. By default
        /// we resolve `(full_name, source_institution)` → `players.id` joins.
        #[arg(long)]
        no_resolve_players: bool,
    },

    /// Load NBA draft early-entrants into the `draft_entrants` table from the
    /// `data/draft/{year}_early_entrants.json` captures. These are the firm
    /// departures the roster projection removes (a drafted player doesn't
    /// return). Idempotent upsert; run once after capturing a new draft year
    /// (see scripts/build_historical_draft_entrants.py for the historical set).
    Draft {
        /// Directory of `{year}_early_entrants.json` files.
        #[arg(long, default_value = "data/draft")]
        dir: std::path::PathBuf,

        /// Provenance stamp written to each row's `source` column.
        #[arg(long, default_value = "tankathon")]
        source: String,
    },

    /// Load curated non-portal, non-draft program exits into the
    /// `player_departures` table from the `data/departures/{year}_departures.json`
    /// captures — players who signed professionally abroad, retired, were
    /// dismissed, or otherwise left without touching the portal or the draft.
    /// No feed reports these; the rows are hand-entered from news reports.
    /// Idempotent upsert. Run `departures-audit` first to find the candidates.
    Departures {
        /// Directory of `{year}_departures.json` files.
        #[arg(long, default_value = "data/departures")]
        dir: std::path::PathBuf,
    },

    /// Load the hand-curated season-long absences into `player_absences` —
    /// players on a roster for the target season who will not play in it
    /// (issue #217: a torn ACL, a medical redshirt). The projection drops them
    /// from the scored roster and lists them as out for the season.
    Absences {
        /// Directory of `{year}_absences.json` files.
        #[arg(long, default_value = "data/absences")]
        dir: std::path::PathBuf,
    },

    /// Load the hand-curated eligibility returns into `player_returns` —
    /// players whose `class_year` says they graduated but who are coming back
    /// under the NCAA 5-in-5 rule (issue #220). `granted` rows project as
    /// ordinary returners; `contested` rows go to the uncertain (`?`) bucket
    /// and widen the team's floor/ceiling band.
    Returns {
        /// Directory of `{year}_returns.json` files.
        #[arg(long, default_value = "data/returns")]
        dir: std::path::PathBuf,

        /// Apply a court outcome to every curated return carrying this
        /// `reason` (e.g. `injunction`), instead of loading. Eligibility
        /// litigation resolves per COHORT — one Tenth Circuit ruling decides
        /// all 23 class-of-2022 rows at once — and `reason` already tags the
        /// cohort, so no new grouping concept is needed. Requires `--as`.
        #[arg(long, value_name = "REASON")]
        resolve_reason: Option<String>,

        /// Narrow `--resolve-reason` to the rows whose `case` field equals
        /// this (e.g. `"Godfrey v. NCAA"`). The 2026 capture rides on a
        /// federal class action AND a dozen state suits that the NCAA appeals
        /// one court at a time; a state appellate ruling resolves that suit's
        /// plaintiffs and nobody else. Omit it for a ruling on the class.
        #[arg(long, value_name = "CASE", requires = "resolve_reason")]
        case: Option<String>,

        /// What the ruling decided. `granted` flips those rows to granted so
        /// they project as ordinary returners; `departed` deletes them, which
        /// IS the correct encoding — an unlisted senior already defaults to
        /// departing, so a third status would teach the projection a state it
        /// has no use for. Rewrites the JSON and stops WITHOUT loading, so the
        /// change lands as a reviewable diff; run `returns` again to apply it.
        #[arg(long = "as", value_name = "OUTCOME", requires = "resolve_reason")]
        outcome: Option<String>,
    },

    /// Fetch official school-published rosters for a target season into
    /// `team_roster_fetches` / `team_roster_players`. `year` is the SEASON THE
    /// ROSTER IS FOR (2027 = the 2026-27 rosters), not the base season being
    /// projected from — the opposite convention to `departures`/`returns`,
    /// because this describes the upcoming roster itself.
    ///
    /// This is the only forward-looking roster signal cstat has: redshirts
    /// staying put, D2/JuCo up-transfers and direct international signings
    /// appear here and in no feed cstat ingests. It feeds `departures-audit`,
    /// NOT the projection's scored roster — see `docs/official_rosters.md`.
    ///
    /// Absence is only meaningful where the fetch status is `ok`; schools
    /// publish partial ("(Returners)") and stale rosters all summer, and both
    /// are recorded as such rather than trusted.
    Rosters {
        /// Target season the rosters are FOR. Defaults to the season whose
        /// rosters schools are publishing right now.
        #[arg(short, long, default_value_t = default_roster_season())]
        year: i32,

        /// Team -> athletics-site map, keyed by `teams.short_name`.
        #[arg(long, default_value = "data/team_sites.json")]
        sites: std::path::PathBuf,

        /// Restrict to these teams (comma-separated `short_name` values).
        #[arg(long, value_delimiter = ',')]
        teams: Vec<String>,

        /// Hosts fetched concurrently. These are separate servers, so this
        /// bounds our own egress rather than any one site's load.
        #[arg(long, default_value_t = 8)]
        concurrency: usize,

        /// Fetch and report without writing.
        #[arg(long)]
        dry_run: bool,

        /// Print every team's verdict, not just the non-`ok` ones.
        #[arg(long)]
        verbose: bool,
    },

    /// Print the offseason attrition worklist: curated rows that resolve to
    /// nobody (silent no-ops from a typo'd name) in `player_departures` and in
    /// `player_returns`, then the returners the projection currently assumes
    /// are coming back, ranked by CamPom.
    /// Read-only. Run it in July and skim the top of the list against the news.
    DeparturesAudit {
        /// Base season N — the completed season being projected into N+1.
        #[arg(short, long, default_value_t = default_season())]
        year: i32,

        /// Floor on base-season CamPom for the at-risk list.
        #[arg(long, default_value_t = 4.0)]
        min_cam: f64,

        /// Include US players. Off by default — the international cohort is
        /// where the unreported exits concentrate — but domestic dismissals
        /// and medical retirements land in the same blind spot.
        #[arg(long)]
        all_nationalities: bool,

        /// Cap on printed at-risk rows.
        #[arg(long, default_value_t = 60)]
        limit: usize,
    },

    /// Ingest 247Sports composite recruit rankings for a class year. `year` is
    /// the recruiting class year (= spring of HS graduation, = 247's URL
    /// `{year}-basketball` slug). Class-of-2026 recruits first appear in
    /// cstat-season 2027 box scores.
    ///
    /// Reads 247's JSON API by default, on a guest token minted per run — no
    /// credential needed. Pass `--html` for the legacy scrape, which needs a
    /// subscriber `TFS_247_COOKIE` (or `TFS_247_JWT`) for the composite
    /// rankings but is the only source of `previous_rank` /
    /// `committed_school_slug`.
    Recruits {
        #[arg(short, long, default_value_t = default_season())]
        year: i32,

        /// Institution groups to ingest. Comma-separated; values:
        /// `highschool`, `juco`, `prep`. Defaults to `highschool` — the
        /// `compositerecruitrankings` endpoint returns identical content
        /// for all three values (verified empirically against class-of-2026:
        /// first player is "Tyran Stokes" regardless of `InstitutionGroup=`).
        /// JUCO/prep rankings live elsewhere on 247; wire those up here once
        /// we find the right endpoint.
        #[arg(long, value_delimiter = ',', default_value = "highschool")]
        groups: Vec<String>,

        /// Ingest the public national commits feed
        /// (`/season/{year}-basketball/commits/`) instead of the composite
        /// rankings. This is the cookie-free path (no `TFS_247_*` needed) and
        /// captures every commit — unranked / international / prep / G-League —
        /// that the ranked composite omits (issue #175). Rows land tagged
        /// `institution_group='commits'` and never clobber composite-owned
        /// rows, so run it alongside the normal composite ingest (two
        /// invocations) for full coverage. Mutually exclusive with the
        /// composite-only `--bootstrap-from` / `--dump-snapshot`; `--groups`
        /// is ignored in this mode (the feed has no per-cohort split).
        #[arg(long, conflicts_with_all = ["bootstrap_from", "dump_snapshot", "resolve_only"])]
        commits_feed: bool,

        /// Use the legacy HTML scrape instead of 247's JSON API.
        ///
        /// The JSON default needs no hand-captured credential (a guest token is
        /// minted per run) and returns more rows — 712 vs 611 for the 2026 class
        /// on 2026-08-19. The scrape is retained because it is the only source
        /// for `previous_rank` and `committed_school_slug`, and as an escape
        /// hatch if 247 changes the JSON shape. In this mode the composite
        /// rankings need `TFS_247_COOKIE` (or legacy `TFS_247_JWT`); the commits
        /// feed stays cookie-free.
        #[arg(long, conflicts_with = "bootstrap_from")]
        html: bool,

        /// Load from a local snapshot file instead of hitting the live API.
        #[arg(long)]
        bootstrap_from: Option<std::path::PathBuf>,

        /// Save the live fetch to this path before upserting (for snapshot capture).
        #[arg(long)]
        dump_snapshot: Option<std::path::PathBuf>,

        /// Skip ingest entirely and only run the resolution passes against the
        /// rows already in the `recruits` table. Useful for back-resolving
        /// historical class years once the freshman season's players are
        /// ingested. Mutually exclusive with `--bootstrap-from` and
        /// `--dump-snapshot`.
        #[arg(long, conflicts_with_all = ["bootstrap_from", "dump_snapshot"])]
        resolve_only: bool,

        /// Skip the committed_team_id resolution pass after ingest.
        #[arg(long)]
        no_resolve_teams: bool,

        /// Skip the cstat_player_id resolution pass after ingest. Pass 2 is
        /// mostly a no-op until cstat-season `year + 1` box scores are ingested.
        #[arg(long)]
        no_resolve_players: bool,
    },

    /// Bulk-load a season from NatStat dashboard CSV exports — alternative
    /// to the rate-limited `season` API path for backfilling historical
    /// years. Expects `data/natstat_csv/{year}/NatStat-MBB{year}-{Kind}-*.csv`
    /// for kinds Teams, Games, Team_Statlines, Player_Statlines.
    /// Skips Players.csv (different ID space — see module docs). Play-by-Play
    /// is opt-in via `--with-pbp` (full bootstrap) or `--pbp-only` (PBP alone).
    /// Runs in seconds; pair with `compute --year` to derive season stats
    /// afterward, or pass `--also-compute`.
    BootstrapCsv {
        #[arg(short, long, default_value_t = default_season())]
        year: i32,

        /// Directory containing the season's CSV files.
        #[arg(long, default_value = "data/natstat_csv")]
        dir: std::path::PathBuf,

        /// Run `compute_all` after loading. Off by default so multi-season
        /// bulk loads can batch one compute pass at the end.
        #[arg(long)]
        also_compute: bool,

        /// Skip archiving NatStat's `/elo` log into `team_elo_games`. Nothing
        /// served reads that archive since #522: the served Elo is computed
        /// from our own games by `compute` (`--also-compute`, or the next
        /// `compute` run), so skipping it loses no rating.
        #[arg(long)]
        no_elo: bool,

        /// Also load `Play-by-Play.csv` into the local-only `play_by_play`
        /// table. Off by default (~3.35M rows/season); raw PBP never syncs to
        /// prod. Requires the season's games + player rows already loaded
        /// (this same run loads them first).
        #[arg(long)]
        with_pbp: bool,

        /// Load ONLY `Play-by-Play.csv`, against already-loaded games/players —
        /// skips the box-score re-bootstrap entirely. Use this to add PBP to a
        /// season ingested via the live API without reverting box scores to the
        /// CSV snapshot. Ignores --with-pbp / --no-elo / --also-compute.
        #[arg(long, conflicts_with = "with_pbp")]
        pbp_only: bool,
    },

    /// Fetch a raw API endpoint and dump the JSON (for exploration).
    Explore {
        /// Endpoint (e.g., "teams", "players", "playerperfs")
        endpoint: String,

        /// Range params (e.g., "2026,DUKE")
        #[arg(short, long)]
        range: Option<String>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    dotenvy::dotenv().ok();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "cstat_ingest=info".into()),
        )
        .init();

    let cli = Cli::parse();

    // A leftover simulated clock is dangerous on a real service: the nightly
    // window pins to one past date forever while every monitor stays green,
    // and predict blends live forecasts against a stale "today". Every run of
    // this binary announces it loudly; the nightly additionally marks the run
    // degraded so the Slack summary surfaces it in prod. Uses the same parse
    // as `today_utc` so an empty/unparsable value (ignored by the clock)
    // doesn't warn about a pin that isn't happening.
    if let Some(sim_date) = cstat_ingest::env_simulated_date() {
        warn!(
            %sim_date,
            "CSTAT_SIMULATED_DATE is set — all date-sensitive defaults (season, nightly window) \
             use the simulated clock. Unset it on any real service."
        );
    }

    // Simulate dispatches BEFORE the shared main-DB setup below: an isolated,
    // offline sim run must not connect to (or migrate!) the main DATABASE_URL
    // database, must not require NATSTAT_API_KEY, and `--no-cache` must never
    // clear the main DB's api_cache as a side effect.
    if let Commands::Simulate {
        year,
        from,
        to,
        step_days,
        reset,
        database_url,
        csv_dir,
        no_compute,
    } = cli.command
    {
        let sim_url = database_url
            .or_else(|| std::env::var("CSTAT_SIM_DATABASE_URL").ok())
            .filter(|u| !u.trim().is_empty())
            .unwrap_or_else(|| "postgres://cstat:cstat@localhost:5433/cstat_sim".to_string());
        let opts = cstat_ingest::simulate::SimulateOptions {
            season: year,
            from: chrono::NaiveDate::parse_from_str(&from, "%Y-%m-%d")
                .map_err(|e| anyhow::anyhow!("--from {from}: {e}"))?,
            to: chrono::NaiveDate::parse_from_str(&to, "%Y-%m-%d")
                .map_err(|e| anyhow::anyhow!("--to {to}: {e}"))?,
            step_days,
            reset,
            csv_dir,
            database_url: sim_url,
            no_compute,
        };
        return cstat_ingest::simulate::run(opts).await;
    }

    let database_url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    // The social bot never calls NatStat, and runs as its own service without
    // the key: NatStat suspends a key used from too many networks, so only the
    // nightly's egress may hold it. Every other command still requires it
    // before touching the database.
    let is_social = matches!(cli.command, Commands::Social { .. });
    let api_key = if is_social {
        None
    } else {
        Some(std::env::var("NATSTAT_API_KEY").expect("NATSTAT_API_KEY must be set"))
    };

    let db = Database::connect(&database_url).await?;
    db.migrate().await?;
    info!("connected to database");

    if let Commands::Social {
        jobs,
        date,
        dry_run,
        force,
        no_llm,
    } = cli.command
    {
        if cli.no_cache {
            warn!("--no-cache is ignored by social, which reads no cached API responses");
        }
        let opts = cstat_ingest::social::Options {
            jobs: jobs.unwrap_or_else(|| cstat_ingest::social::Job::ALL.to_vec()),
            date,
            dry_run,
            force,
            no_llm,
        };
        return cstat_ingest::social::run(&db.pool, opts).await;
    }

    let client = NatStatClient::new(
        db.pool.clone(),
        api_key.expect("NATSTAT_API_KEY is read for every command but social"),
        cstat_ingest::rate_budget_from_env(),
    );

    if cli.no_cache {
        let cleared = client.clear_all_cache().await?;
        info!(cleared, "cleared API cache");
        println!("Cleared {cleared} cached API responses");
    }

    match cli.command {
        Commands::Season {
            year,
            no_torvik,
            no_compute,
        } => {
            let ingester = SeasonIngester::new(&client, &db.pool, year);
            let report = ingester
                .bootstrap_season(BootstrapOptions {
                    torvik: !no_torvik,
                    compute: !no_compute,
                })
                .await?;
            print!("{report}");
        }

        Commands::Teams { year } => {
            let count = cstat_ingest::ingest::teams::ingest_teams(&client, &db.pool, year).await?;
            println!("Ingested {count} teams for {year}");
        }

        Commands::Players { year } => {
            let count =
                cstat_ingest::ingest::players::ingest_all_rosters(&client, &db.pool, year).await?;
            println!("Ingested {count} players for {year}");
        }

        Commands::Team {
            code,
            year,
            also_compute,
        } => {
            let ingester = SeasonIngester::new(&client, &db.pool, year);
            let report = ingester.ingest_team(&code).await?;
            print!("{report}");
            if also_compute {
                info!(year, "running compute_all after team ingest");
                let report = cstat_core::compute::compute_all(
                    &db.pool,
                    year,
                    cstat_ingest::should_infer_newcomers(year),
                )
                .await?;
                println!("{report}");
            }
        }

        Commands::Games { year, from, to } => {
            let outcome = match (from, to) {
                (Some(f), Some(t)) => {
                    cstat_ingest::ingest::games::ingest_games_by_date_range(
                        &client, &db.pool, year, &f, &t,
                    )
                    .await?
                }
                _ => cstat_ingest::ingest::games::ingest_games(&client, &db.pool, year).await?,
            };
            println!("Ingested {} games for {year}", outcome.written);
            // #202: the count alone reads as success even when the feed handed
            // us rows we threw away, so say what was dropped and why.
            if let Some(s) = outcome.skipped.summary() {
                println!("  {s}");
            }
        }

        Commands::Schedule { year } => {
            let fetch = cstat_ingest::ingest::schedule::fetch_season(&client, year).await?;
            let r = cstat_ingest::ingest::schedule::apply_season_schedule(
                &db.pool,
                year,
                &fetch.rows,
                fetch.complete,
                cstat_ingest::today_utc(),
            )
            .await?;
            println!(
                "Schedule {year}: {} fetched, +{} new, {} changed, {} pruned, {} double-booked team-days",
                fetch.rows.len(),
                r.inserted,
                r.updated,
                r.pruned,
                r.double_booked
            );
            if let Some(n) = r.prune_note {
                println!("  {n}");
            }
            if r.excluded > 0 {
                println!("  {} excluded games removed", r.excluded);
            }
            if r.excluded_held > 0 {
                println!("  kept {} excluded games with box scores", r.excluded_held);
            }
            if let Some(s) = fetch.skipped.summary() {
                println!("  {s}");
            }
        }

        Commands::Perfs { year, from, to } => {
            let outcome = match (from, to) {
                (Some(f), Some(t)) => {
                    cstat_ingest::ingest::games::ingest_player_performances_by_date_range(
                        &client, &db.pool, year, &f, &t,
                    )
                    .await?
                }
                _ => {
                    cstat_ingest::ingest::games::ingest_player_performances(&client, &db.pool, year)
                        .await?
                }
            };
            println!(
                "Ingested {} player performances for {year}",
                outcome.written
            );
            if let Some(s) = outcome.skipped.summary() {
                println!("  {s}");
            }
        }

        Commands::PlayByPlay {
            year,
            date,
            from,
            to,
            gamecode,
        } => {
            use cstat_ingest::ingest::playbyplay;
            let report = match (date, from, to, gamecode) {
                (Some(d), _, _, _) => {
                    playbyplay::ingest_play_by_play_by_date(&client, &db.pool, year, &d).await?
                }
                (_, Some(f), Some(t), _) => {
                    playbyplay::ingest_play_by_play_by_date_range(&client, &db.pool, year, &f, &t)
                        .await?
                }
                (_, _, _, Some(g)) => {
                    playbyplay::ingest_play_by_play_by_gamecode(&client, &db.pool, year, &g).await?
                }
                _ => {
                    anyhow::bail!(
                        "play-by-play needs --date, --from/--to, or --gamecode (no full-season \
                         default — use `bootstrap-csv --with-pbp` for backfill)"
                    );
                }
            };
            println!("{report}");
        }

        Commands::Lineups {
            year,
            limit,
            retry_errors,
        } => {
            let report = cstat_ingest::ingest::lineups::ingest_lineups_for_season(
                &client,
                &db.pool,
                year,
                None, // CLI = full-season backfill sweep (nightly passes its window)
                limit,
                retry_errors,
            )
            .await?;
            println!("{report}");
        }

        Commands::Elo { year } => {
            let count =
                cstat_ingest::ingest::elo::ingest_elo_ratings(&client, &db.pool, year).await?;
            println!("Archived {count} NatStat Elo log rows for {year}");
        }

        Commands::Forecasts { year } => {
            let count =
                cstat_ingest::ingest::elo::ingest_game_forecasts(&client, &db.pool, year).await?;
            println!("Ingested {count} game forecasts for {year}");
        }

        Commands::Lines { year, from, to } => {
            let parse = |s: Option<String>, default: NaiveDate| -> anyhow::Result<NaiveDate> {
                match s {
                    Some(s) => NaiveDate::parse_from_str(&s, "%Y-%m-%d")
                        .with_context(|| format!("bad date {s}, expected YYYY-MM-DD")),
                    None => Ok(default),
                }
            };
            let from = parse(
                from,
                NaiveDate::from_ymd_opt(year - 1, 10, 1).expect("valid"),
            )?;
            let to = parse(to, NaiveDate::from_ymd_opt(year, 4, 30).expect("valid"))?;
            let r =
                cstat_ingest::ingest::lines::ingest_lines(&client, &db.pool, year, from, to, None)
                    .await?;
            println!(
                "Lines for {year} ({from}..{to}): {} games — {} spreads, {} moneylines, {} totals; \
                 {} quotes for games not ingested, {} rejected",
                r.games, r.spreads, r.moneylines, r.totals, r.unmatched, r.rejected
            );
        }

        Commands::Compute { year } => {
            let report = cstat_core::compute::compute_all(
                &db.pool,
                year,
                cstat_ingest::should_infer_newcomers(year),
            )
            .await?;
            println!("{report}");
        }

        Commands::TeamElo => {
            let report = cstat_core::team_elo::refresh_team_elo(&db.pool).await?;
            println!("{report}");
        }

        Commands::Rapm {
            year,
            dry_run,
            out,
            build_history,
            years,
        } => {
            if build_history {
                if years.is_empty() {
                    anyhow::bail!("--build-history needs --years, e.g. --years 2025,2026");
                }
                for (season, rows) in cstat_core::rapm::build_history(&db.pool, &years).await? {
                    println!("rapm_stint_history {season}: {rows} rows");
                }
                return Ok(());
            }
            let report = cstat_core::rapm::refresh_season(&db.pool, year, dry_run).await?;
            println!("{report}");
            if let Some(path) = out {
                let mut csv = String::from(
                    "player_id,o_rapm,d_rapm,net_rapm,paired_possessions,stint_count\n",
                );
                for r in &report.rows {
                    csv.push_str(&format!(
                        "{},{},{},{},{},{}\n",
                        r.player_id,
                        r.o_rapm,
                        r.d_rapm,
                        r.net_rapm,
                        r.paired_possessions,
                        r.stint_count
                    ));
                }
                std::fs::write(&path, csv)?;
                println!("wrote {} rows to {}", report.rows.len(), path.display());
            }
        }

        Commands::BootstrapCsv {
            year,
            dir,
            also_compute,
            no_elo,
            with_pbp,
            pbp_only,
        } => {
            use cstat_ingest::ingest::bootstrap_csv;
            if pbp_only {
                let count = bootstrap_csv::load_pbp_only(&db.pool, year, &dir).await?;
                println!("Loaded {count} play_by_play rows for {year} (PBP-only)");
                return Ok(());
            }
            let report =
                bootstrap_csv::bootstrap_from_csv_dir(&db.pool, year, &dir, with_pbp).await?;
            println!("{report}");
            if !no_elo {
                info!(
                    year,
                    "archiving NatStat's /elo log for CSV-bootstrapped season"
                );
                let elo_count =
                    cstat_ingest::ingest::elo::ingest_elo_ratings(&client, &db.pool, year).await?;
                println!("Archived {elo_count} NatStat Elo log rows for {year}");
            }
            if also_compute {
                info!(year, "running compute_all after CSV bootstrap");
                let compute = cstat_core::compute::compute_all(
                    &db.pool,
                    year,
                    cstat_ingest::should_infer_newcomers(year),
                )
                .await?;
                println!("{compute}");
            }
        }

        Commands::Update {
            year,
            from,
            to,
            no_compute,
        } => {
            let ingester = SeasonIngester::new(&client, &db.pool, year);
            let report = ingester.ingest_recent(&from, &to, !no_compute).await?;
            print!("{report}");
        }

        Commands::Nightly {
            year,
            from,
            to,
            no_compute,
        } => {
            let (default_from, default_to) = default_nightly_window();
            // Self-heal only a DEFAULTED window (the production cron path). An
            // operator who passes an explicit --from wants exactly that range,
            // so a manual backfill is never silently widened.
            let self_heal = from.is_none();
            let from = from.unwrap_or(default_from);
            let to = to.unwrap_or(default_to);
            let ingester = SeasonIngester::new(&client, &db.pool, year);
            let report = ingester.nightly(&from, &to, !no_compute, self_heal).await?;
            print!("{report}");
            // The NatStat box steps no longer abort the run, but a night with
            // no box-score source at all still exits non-zero, as that abort
            // did, so the cron's own status shows it.
            if report.box_verdict == Some(cstat_ingest::ingest::season::BoxVerdict::NoSource) {
                anyhow::bail!(
                    "no box-score source this run: NatStat's box steps failed ({}) and CBBD did \
                     not supply the night",
                    report.natstat_box_failures.join("; ")
                );
            }
        }

        // Simulate is dispatched before the main-DB setup at the top of
        // main() — an isolated sim run never touches DATABASE_URL. This arm
        // is unreachable but keeps the match exhaustive.
        Commands::Simulate { .. } => unreachable!("simulate dispatches before main-DB setup"),

        Commands::Status => {
            let remaining = client.rate_limit_remaining().await;
            let budget = cstat_ingest::rate_budget_from_env();
            println!("Local rate limit tokens: {remaining}/{budget}");
        }

        Commands::Preflight { year, strict } => {
            // Standalone check includes 247 (an operator may run this before a
            // transfers/recruits capture); the nightly deliberately does not.
            let report = cstat_ingest::preflight::run(&client, &db.pool, year, true).await;
            print!("{}", report.render());
            let fail = if strict {
                report.any_down()
            } else {
                report.critical_down()
            };
            if fail {
                let down = report.down_feeds().join(", ");
                anyhow::bail!("preflight failed — feed(s) down: {down}");
            }
        }

        Commands::CleanCache => {
            let removed = client.cleanup_cache().await?;
            println!("Removed {removed} expired cache entries");
        }

        Commands::Torvik {
            year,
            rebounds,
            persist_games,
            reconcile_links,
        } => {
            use cstat_ingest::ingest::torvik::{
                ReconcileLinks, ReconcileOutcome, TorvikIngestOptions,
            };
            let torvik = TorkvikClient::new();
            let opts = TorvikIngestOptions {
                reconcile_links: match reconcile_links {
                    None => ReconcileLinks::Off,
                    Some(ReconcileLinksArg::Report) => ReconcileLinks::Report,
                    Some(ReconcileLinksArg::Apply) => ReconcileLinks::Apply,
                },
            };
            let out = cstat_ingest::ingest::torvik::ingest_torvik_player_stats_with(
                &torvik, &db.pool, year, opts,
            )
            .await?;
            let (upserted, matched) = (out.upserted, out.matched);
            println!(
                "Torvik player stats: {upserted} upserted, {matched} matched to cstat players \
                 ({} unlinked)",
                upserted.saturating_sub(matched)
            );
            if let Some(rec) = out.reconcile {
                let unjudged = rec.unjudged_rows;
                let unresolved = rec.unresolved_teams;
                let list = |stale: &[cstat_ingest::ingest::torvik::StaleLink]| {
                    for s in stale {
                        println!(
                            "  pid {:>7}  {} ({})  ->  held by {} ({})",
                            s.torvik_pid,
                            s.torvik_name,
                            s.torvik_team,
                            s.held_player,
                            s.held_team.as_deref().unwrap_or("no team")
                        );
                    }
                };
                match rec.outcome {
                    ReconcileOutcome::Clean => {
                        println!(
                            "Reconcile: clean — no row the linker could judge in {year} holds a \
                             link it would not make"
                        );
                    }
                    ReconcileOutcome::Reported { stale } => {
                        println!(
                            "Reconcile: {} stale link(s) in {year} the current linker would not \
                             produce (nothing changed; re-run with --reconcile-links apply):",
                            stale.len()
                        );
                        list(&stale);
                    }
                    ReconcileOutcome::Applied { cleared, stale } => {
                        println!("Reconcile: cleared {cleared} stale link(s) in {year}:");
                        list(&stale);
                    }
                    ReconcileOutcome::Refused { stale, linked } => {
                        println!(
                            "Reconcile: REFUSED — {} stale of {linked} linked rows in {year} is too \
                             large a share to be legacy residue; the roster the linker saw is the \
                             likelier thing to be wrong. Nothing changed. The set:",
                            stale.len()
                        );
                        list(&stale);
                    }
                }
                // Whatever the outcome said, it said it only about rows whose
                // team the linker resolved. Name the rest, so "clean" on a
                // season with a respelled school is read as partial.
                if unjudged > 0 {
                    println!(
                        "  {unjudged} row(s) on {} unresolved Torvik team(s) were NOT judged \
                         (an unmatched row there is an abstention, not a verdict): {}",
                        unresolved.len(),
                        unresolved.join(", ")
                    );
                }
            }

            // Both flags consume the same gzip JSON from
            // `barttorvik.com/{year}_all_advgames.json.gz` — fetch once and
            // dispatch so a `--rebounds --persist-games` daily-ingest call
            // doesn't pull ~25 MB twice.
            if rebounds || persist_games {
                let games = torvik.fetch_game_stats(year).await?;
                if rebounds {
                    let updated = cstat_ingest::ingest::torvik::apply_rebound_backfill(
                        &db.pool, &games, year,
                    )
                    .await?;
                    println!("Rebound backfill: {updated} game rows updated");
                }
                if persist_games {
                    let inserted = cstat_ingest::ingest::torvik::apply_persist_torvik_game_stats(
                        &db.pool, &games, year,
                    )
                    .await?;
                    println!("Torvik per-game persistence: {inserted} rows upserted");
                }
            }
        }

        Commands::Coaches { year } => {
            let torvik = TorkvikClient::new();
            let report =
                cstat_ingest::ingest::coaches::ingest_coaches(&torvik, &db.pool, year).await?;
            println!(
                "coachdict: {} coach-seasons across {} season(s) — {} teams matched, {} unmatched, {} distinct coaches, {} new-HC flags",
                report.rows,
                report.seasons,
                report.matched_teams,
                report.unmatched_teams,
                report.distinct_coaches,
                report.new_hc,
            );
        }

        Commands::CampomParity { year, baseline } => {
            let report = cstat_ingest::campom_parity::run(&db.pool, year, &baseline).await?;
            report.print();
            if !report.passed() {
                std::process::exit(1);
            }
        }

        Commands::ProjectionsBacktest {
            years,
            output,
            frame_out,
            frame_only,
            retro_exclude_no_shows,
        } => {
            let model_dir = cstat_ingest::model_dir_from_env();
            let predictor =
                cstat_core::inference::Predictor::load(std::path::Path::new(&model_dir))
                    .map_err(|e| anyhow::anyhow!("failed to load models from {model_dir}: {e}"))?;
            cstat_ingest::projections_backtest::run(
                &db.pool,
                &predictor,
                std::path::Path::new(&model_dir),
                &years,
                &cstat_ingest::projections_backtest::BacktestOptions {
                    output,
                    frame_out,
                    frame_only,
                    retro_exclude_no_shows,
                },
            )
            .await?;
        }

        Commands::ComputeProjections { years, fill_halves } => {
            let model_dir = cstat_ingest::model_dir_from_env();
            let predictor =
                cstat_core::inference::Predictor::load(std::path::Path::new(&model_dir))
                    .map_err(|e| anyhow::anyhow!("failed to load models from {model_dir}: {e}"))?;
            if fill_halves {
                for year in years {
                    let written = cstat_ingest::compute_projections::fill_missing_halves(
                        &db.pool, &predictor, year,
                    )
                    .await?;
                    println!("compute-projections {year}: filled halves on {written} rows");
                }
                return Ok(());
            }
            cstat_ingest::compute_projections::run(
                &db.pool,
                &predictor,
                std::path::Path::new(&model_dir),
                &years,
            )
            .await?;
        }

        Commands::Broadcasts { from, to, dry_run } => {
            let from = from.unwrap_or_else(cstat_ingest::today_eastern);
            let to = to.unwrap_or(
                from + chrono::Duration::days(cstat_ingest::broadcasts::NIGHTLY_WINDOW_DAYS),
            );
            let client = cstat_ingest::broadcasts::BroadcastClient::new()?;
            let report =
                cstat_ingest::broadcasts::run(&db.pool, &client, from, to, dry_run).await?;
            println!("broadcasts {from}..{to}: {}", report.summary());
            println!(
                "  {} rows {}",
                report.written,
                if dry_run {
                    "would be written"
                } else {
                    "written"
                }
            );
            print!("{}", report.details());
        }
        Commands::CbbdShadow { from, to, no_plays } => {
            let to = to.unwrap_or(from);
            let client = cstat_ingest::cbbd::CbbdClient::from_env(db.pool.clone())
                .ok_or_else(|| anyhow::anyhow!("CBBD_API_KEY is not set"))?;
            let r = cstat_ingest::cbbd_shadow::run(&db.pool, &client, from, to, !no_plays).await?;
            println!(
                "cbbd shadow {from}..{to}: {} games ({} final), {} team rows, {} player rows, \
                 {} play summaries from {} plays, {} play days failed",
                r.games,
                r.finals,
                r.team_rows,
                r.player_rows,
                r.play_summaries,
                r.plays,
                r.play_days_failed
            );
            match r.calls_remaining {
                Some(n) => println!("  {n} CBBD calls left this month"),
                None => println!("  no CBBD call made (all cached)"),
            }
        }
        Commands::CbbdPlays {
            from,
            to,
            dry_run,
            cache_dir,
        } => {
            let to = to.unwrap_or(from);
            let client = cstat_ingest::cbbd::CbbdClient::from_env(db.pool.clone());
            let opts = cstat_ingest::cbbd_plays::Options { dry_run, cache_dir };
            let r =
                cstat_ingest::cbbd_plays::run(&db.pool, client.as_ref(), from, to, &opts).await?;
            print!("{}", r.summary());
        }
        Commands::SourceParity {
            from,
            to,
            csv,
            record,
            summary_days,
        } => match (summary_days, from) {
            (Some(days), _) => {
                print!(
                    "{}",
                    cstat_ingest::source_parity::trend(&db.pool, days).await?
                );
            }
            (None, None) => anyhow::bail!("--from is required without --summary-days"),
            (None, Some(from)) => {
                let to = to.unwrap_or(from);
                let report = cstat_ingest::source_parity::run(&db.pool, from, to).await?;
                print!("{}", report.summary());
                if let Some(path) = csv {
                    std::fs::write(&path, report.csv())?;
                    println!("\nwrote {} rows to {}", report.games.len(), path.display());
                }
                if record {
                    let n = cstat_ingest::source_parity::record(&db.pool, &report, None).await?;
                    println!(
                        "\nrecorded {} days and {n} disagreeing games to source_parity_days \
                         and source_parity_games",
                        report.days().len()
                    );
                }
            }
        },
        Commands::MapEspnIds { from, to } => {
            let to = to.unwrap_or(from);
            let client = cstat_ingest::cbbd::CbbdClient::from_env(db.pool.clone());
            let report = cstat_ingest::espn_ids::run(&db.pool, client.as_ref(), from, to).await?;
            print!("{}", report.summary());
        }
        Commands::TorvikRelink { year } => {
            let season = year.unwrap_or_else(cstat_ingest::current_natstat_season);
            let r = cstat_ingest::ingest::torvik::relink_stored_rows(&db.pool, season).await?;
            println!(
                "torvik relink {season}: {} stored rows had no player; {} linked, \
                 {} matched a player another row already holds (left alone)",
                r.unlinked, r.linked, r.held_elsewhere
            );
        }
        Commands::CbbdSchedule {
            year,
            from,
            dry_run,
        } => {
            let season = year.unwrap_or_else(cstat_ingest::current_natstat_season);
            let client = cstat_ingest::cbbd::CbbdClient::from_env(db.pool.clone())
                .ok_or_else(|| anyhow::anyhow!("CBBD_API_KEY is not set"))?;
            let from = from.unwrap_or_else(cstat_ingest::today_eastern);
            let report =
                cstat_ingest::cbbd_schedule::run(&db.pool, &client, season, from, dry_run).await?;
            print!("{}", report.summary());
        }
        Commands::GapFill { from, to, dry_run } => {
            let to = to.unwrap_or(from);
            let report = cstat_ingest::gap_fill::run(&db.pool, from, to, dry_run).await?;
            print!("{}", report.summary());
        }
        Commands::EspnLines { from, to } => {
            let to = to.unwrap_or(from);
            let r = cstat_ingest::espn_lines::run(&db.pool, from, to, None).await?;
            println!(
                "espn lines {from}..{to}: {} games, {} written, {} with no line, {} failed",
                r.games, r.written, r.no_line, r.failed
            );
        }
        Commands::Hourly { year } => {
            let ran = cstat_ingest::hourly::run(&db.pool, year).await?;
            println!(
                "hourly {year}: {}",
                if ran {
                    "refreshed; each step's outcome is in ingest_runs"
                } else {
                    "nothing to refresh"
                }
            );
        }
        // Dispatched before the NatStat client is built.
        Commands::Social { .. } => unreachable!("social returns above"),
        Commands::PregameFreeze { year } => {
            let now_eastern = match cstat_ingest::simulated_today() {
                Some(d) => d.and_hms_opt(0, 0, 0).expect("midnight is valid"),
                None => cstat_ingest::eastern_datetime(chrono::Utc::now()),
            };
            let r =
                cstat_ingest::game_projections::freeze_pregame(&db.pool, year, now_eastern).await?;
            println!(
                "pregame_projections {year}: {} model, {} preseason frozen; {} untipped games \
                 with nothing stored to freeze, {} pruned",
                r.model, r.preseason, r.missing, r.pruned
            );
        }

        Commands::PregameBackfill {
            year,
            captured_before,
            apply,
        } => {
            let r = cstat_ingest::game_projections::backfill_played(
                &db.pool,
                year,
                captured_before,
                apply,
            )
            .await?;
            println!(
                "pregame_projections {year}: {} debuts, {} re-blended, {} with no anchor{}",
                r.debuts,
                r.reblended,
                r.no_anchor,
                if apply {
                    ""
                } else {
                    " (dry run, nothing written)"
                }
            );
        }

        Commands::BacktestPicks { years, out } => {
            let mut all = Vec::new();
            for year in years {
                let rows = cstat_ingest::backtest_picks::load(&db.pool, year).await?;
                println!("{}", cstat_ingest::backtest_picks::summary(year, &rows));
                all.extend(rows);
            }
            if let Some(path) = out {
                let file = std::fs::File::create(&path)
                    .with_context(|| format!("creating {}", path.display()))?;
                cstat_ingest::backtest_picks::write_csv(&all, file)?;
                println!("wrote {} games to {}", all.len(), path.display());
            }
        }

        Commands::GameProjections { years } => {
            let years = years.unwrap_or_else(|| vec![cstat_ingest::current_natstat_season()]);
            let model_dir = cstat_ingest::model_dir_from_env();
            let predictor =
                cstat_core::inference::Predictor::load(std::path::Path::new(&model_dir))
                    .map_err(|e| anyhow::anyhow!("failed to load models from {model_dir}: {e}"))?;
            // Seasons the game models were trained on are scored by walk-forward
            // bundles that never saw them (#468); the router says which.
            let router = cstat_core::heldout::ModelRouter::load(std::path::Path::new(&model_dir))
                .map_err(|e| anyhow::anyhow!("failed to read model seasons: {e}"))?;
            let report =
                cstat_ingest::game_projections::run(&db.pool, &predictor, &router, &years).await?;
            // Upcoming games too (#429): the same models, and a played season
            // has none, so a historical backfill pays nothing for it.
            for &year in &years {
                let up = cstat_ingest::game_projections::run_upcoming_season(
                    &db.pool,
                    &predictor,
                    year,
                    cstat_ingest::today_utc(),
                )
                .await?;
                println!(
                    "upcoming_game_projections {year}: {} rows written ({} skipped, {} pruned)",
                    up.written, up.skipped, up.pruned
                );
            }
            println!(
                "game_projections: {} rows written across {} cutoff dates ({} skipped, {} pruned)",
                report.written, report.dates, report.skipped, report.pruned
            );
            // Same reason the nightly surfaces this: a sweep that could not
            // read some teams' features covers less than it looks like it did,
            // and it leaves the previous rows in place rather than a hole, so
            // nothing else here would say so.
            if report.fetch_failures > 0 {
                println!(
                    "  WARNING: {} team feature fetches FAILED — those games kept their \
                     previous rows; re-run once the database is healthy",
                    report.fetch_failures
                );
            }
        }

        Commands::AvailabilityExperiment { years } => {
            let model_dir = cstat_ingest::model_dir_from_env();
            let predictor =
                cstat_core::inference::Predictor::load(std::path::Path::new(&model_dir))
                    .map_err(|e| anyhow::anyhow!("failed to load models from {model_dir}: {e}"))?;
            let years = if years.is_empty() {
                (2016..=2026).collect()
            } else {
                years
            };
            cstat_ingest::availability_experiment::run(
                &db.pool,
                &predictor,
                std::path::Path::new(&model_dir),
                &years,
            )
            .await?;
        }
        Commands::MeasureBlendAccuracy {
            years,
            dump,
            heldout,
        } => {
            let model_dir = cstat_ingest::model_dir_from_env();
            let predictor =
                cstat_core::inference::Predictor::load(std::path::Path::new(&model_dir))
                    .map_err(|e| anyhow::anyhow!("failed to load models from {model_dir}: {e}"))?;
            let router = if heldout {
                Some(
                    cstat_core::heldout::ModelRouter::load(std::path::Path::new(&model_dir))
                        .map_err(|e| anyhow::anyhow!("held-out game models: {e}"))?,
                )
            } else {
                None
            };
            cstat_ingest::measure_blend_accuracy::run(
                &db.pool,
                &predictor,
                router.as_ref(),
                &years,
                dump.as_deref(),
            )
            .await?;
        }

        Commands::Transfers {
            year,
            incremental,
            bootstrap_from,
            resolve_only,
            no_resolve_players,
        } => {
            if resolve_only {
                if no_resolve_players {
                    anyhow::bail!("--resolve-only with --no-resolve-players is a no-op");
                }
                let n =
                    cstat_ingest::ingest::transfers::resolve_cstat_joins(&db.pool, year).await?;
                println!("transfers {year}: cstat_player_id resolved on {n} row(s)");
            } else {
                let report = if let Some(path) = bootstrap_from {
                    info!("bootstrapping transfers from {}", path.display());
                    cstat_ingest::ingest::transfers::bootstrap_from_snapshot(&db.pool, year, &path)
                        .await?
                } else {
                    // Guest-first: mints a token off the public portal page when
                    // `TFS_247_JWT` is unset, so this runs with no credential at
                    // all. A subscriber token still wins when present.
                    let tfs = cstat_ingest::TfsClient::from_env_or_guest(year).await?;
                    match cstat_ingest::ingest::transfers::ingest_live(
                        &tfs,
                        &db.pool,
                        year,
                        incremental,
                    )
                    .await
                    {
                        Ok(r) => r,
                        // JWT expiry (401/403) is the #1 247 connectivity risk
                        // (~6h token, no renewal). Don't hard-fail: fall back to
                        // the last committed snapshot so stale-but-present beats
                        // empty, and point at the re-capture runbook.
                        Err(cstat_ingest::ingest::transfers::TransferIngestError::Tfs(
                            cstat_ingest::TfsError::JwtExpired { status },
                        )) => {
                            let snapshot =
                                std::path::PathBuf::from(format!("data/transfers/{year}_raw.json"));
                            warn!(
                                year,
                                status,
                                snapshot = %snapshot.display(),
                                "247 JWT rejected (expired/revoked) — re-capture it (see docs/247_jwt_recapture.md). Falling back to last snapshot"
                            );
                            if snapshot.exists() {
                                cstat_ingest::ingest::transfers::bootstrap_from_snapshot(
                                    &db.pool, year, &snapshot,
                                )
                                .await?
                            } else {
                                anyhow::bail!(
                                    "247 JWT expired (HTTP {status}) and no fallback snapshot at {}. \
                                     Re-capture the JWT (docs/247_jwt_recapture.md) and re-run.",
                                    snapshot.display()
                                );
                            }
                        }
                        Err(e) => return Err(e.into()),
                    }
                };
                println!(
                    "transfers {}: {} upserted, {} pruned across {} page(s)",
                    report.year, report.upserts, report.pruned, report.total_pages
                );

                if !no_resolve_players {
                    let n = cstat_ingest::ingest::transfers::resolve_cstat_joins(&db.pool, year)
                        .await?;
                    println!("transfers {year}: cstat_player_id resolved on {n} row(s)");
                }
            }
        }

        Commands::Draft { dir, source } => {
            let reports =
                cstat_ingest::ingest::draft::bootstrap_from_dir(&db.pool, &dir, &source).await?;
            let total: usize = reports.iter().map(|r| r.rows).sum();
            for r in &reports {
                println!("draft {}: {} entrants", r.year, r.rows);
            }
            println!(
                "draft: {} entrants across {} year(s) loaded into draft_entrants",
                total,
                reports.len()
            );
        }

        Commands::Absences { dir } => {
            let reports =
                cstat_ingest::ingest::absences::bootstrap_from_dir(&db.pool, &dir).await?;
            let total: usize = reports.iter().map(|r| r.rows).sum();
            for r in &reports {
                println!(
                    "absences {}: {} player(s) out for the season",
                    r.year, r.rows
                );
            }
            println!(
                "absences: {} row(s) across {} year(s) loaded into player_absences. \
                 A row that matches no projected player is warned about by compute-projections.",
                total,
                reports.len()
            );
        }
        Commands::Departures { dir } => {
            let reports =
                cstat_ingest::ingest::departures::bootstrap_from_dir(&db.pool, &dir).await?;
            let total: usize = reports.iter().map(|r| r.rows).sum();
            for r in &reports {
                println!("departures {}: {} exit(s)", r.year, r.rows);
            }
            println!(
                "departures: {} exit(s) across {} year(s) loaded into player_departures. \
                 Run `departures-audit` to confirm they resolved to real roster players.",
                total,
                reports.len()
            );
        }

        Commands::Returns {
            dir,
            resolve_reason,
            case,
            outcome,
        } => {
            if let Some(reason) = resolve_reason {
                use cstat_ingest::ingest::returns::Resolution;
                let outcome = outcome.as_deref().unwrap_or_default();
                let res = match outcome {
                    "granted" => Resolution::Granted,
                    "departed" => Resolution::Departed,
                    other => anyhow::bail!("--as must be `granted` or `departed`, got {other:?}"),
                };
                // Only the granted path stamps a note; building the
                // "succeeded" wording for a `departed` run would be a lie even
                // if nothing read it.
                let suffix = match res {
                    Resolution::Granted => format!(
                        "RESOLVED {}: the {reason} claim{} succeeded and eligibility is settled.",
                        cstat_ingest::today_utc(),
                        case.as_deref()
                            .map(|c| format!(" in {c}"))
                            .unwrap_or_default()
                    ),
                    Resolution::Departed => String::new(),
                };
                let reports = cstat_ingest::ingest::returns::resolve_reason(
                    &dir,
                    &reason,
                    case.as_deref(),
                    res,
                    &suffix,
                )?;
                let total: usize = reports.iter().map(|r| r.matched).sum();
                if total == 0 {
                    println!(
                        "returns: nothing to resolve — no row with reason {reason:?}{} in {} \
                         would change. (Rows already at that outcome are left alone, so \
                         re-running is safe.)",
                        case.as_deref()
                            .map(|c| format!(" and case {c:?}"))
                            .unwrap_or_default(),
                        dir.display()
                    );
                    return Ok(());
                }
                for r in &reports {
                    println!(
                        "returns {}: {} row(s) with reason {reason:?} -> {}",
                        r.year,
                        r.matched,
                        match r.outcome {
                            Resolution::Granted => "granted",
                            Resolution::Departed => "removed",
                        }
                    );
                }
                println!(
                    "{total} row(s) rewritten in place. Review the diff, then run \
                     `cstat-ingest returns` to load it, and `departures-audit --year N` \
                     to confirm every remaining row still places its player."
                );
                return Ok(());
            }
            let reports = cstat_ingest::ingest::returns::bootstrap_from_dir(&db.pool, &dir).await?;
            let total: usize = reports.iter().map(|r| r.rows).sum();
            let contested: usize = reports.iter().map(|r| r.contested).sum();
            for r in &reports {
                println!(
                    "returns {}: {} return(s), {} contested",
                    r.year, r.rows, r.contested
                );
            }
            println!(
                "returns: {} return(s) across {} year(s) loaded into player_returns \
                 ({contested} still contested). A row that matches no roster player is a \
                 silent no-op — run `departures-audit --year N` to confirm each one placed \
                 its player; it exits 2 if any didn't.",
                total,
                reports.len()
            );
        }

        Commands::Rosters {
            year,
            sites,
            teams,
            concurrency,
            dry_run,
            verbose,
        } => {
            let site_map = cstat_ingest::rosters::load_sites(&sites)?;
            // Before the header, so it can't announce a count it is about to reject.
            cstat_ingest::rosters::validate_teams(&site_map, &teams)?;
            let opts = cstat_ingest::rosters::SweepOptions {
                season: year,
                only: teams,
                concurrency,
                dry_run,
            };
            println!(
                "rosters: fetching {} team(s) for the {}-{:02} season{}",
                if opts.only.is_empty() {
                    site_map.len()
                } else {
                    opts.only.len()
                },
                year - 1,
                year % 100,
                if dry_run { " (dry run)" } else { "" }
            );
            let report = cstat_ingest::rosters::sweep(&db.pool, &site_map, &opts).await?;
            println!(
                "  ok {}  partial {}  stale-season {}  unsupported {}  unreachable {}",
                report.ok,
                report.partial,
                report.stale_season,
                report.unsupported,
                report.unreachable,
            );
            println!(
                "  {} player(s), {} with a prior school recorded (where a D2/JuCo/overseas \
                 arrival becomes identifiable; some schools file a high school here too)",
                report.players, report.with_previous_school,
            );
            if !report.problems.is_empty() {
                println!();
                println!(
                    "NOT USABLE FOR ABSENCE ({}) — a player missing from these tells you nothing:",
                    report.problems.len()
                );
                for (team, status, note) in &report.problems {
                    println!("  {:<26} {:<13} {note}", team, status.as_str());
                }
            }
            if verbose {
                println!();
                println!("ALL VERDICTS ({}):", report.verdicts.len());
                for (team, status, n) in &report.verdicts {
                    println!("  {:<26} {:<13} {n:>3} player(s)", team, status.as_str());
                }
            }
            println!();
            println!(
                "Run `cstat-ingest departures-audit --year {}` to see which returners the",
                year - 1
            );
            println!("official rosters no longer list.");
        }

        Commands::DeparturesAudit {
            year,
            min_cam,
            all_nationalities,
            limit,
        } => {
            let model_dir = cstat_ingest::model_dir_from_env();
            let predictor =
                cstat_core::inference::Predictor::load(std::path::Path::new(&model_dir))
                    .map_err(|e| anyhow::anyhow!("failed to load models from {model_dir}: {e}"))?;
            let opts = cstat_ingest::departures_audit::AuditOptions {
                base_season: year,
                min_cam,
                intl_only: !all_nationalities,
                limit,
            };
            let unmatched =
                cstat_ingest::departures_audit::run(&db.pool, &predictor, &opts).await?;
            if unmatched > 0 {
                // Non-zero exit so a scripted run can't quietly ship a capture
                // where a typo'd row is doing nothing.
                std::process::exit(2);
            }
        }

        Commands::Recruits {
            year,
            groups,
            commits_feed,
            html,
            bootstrap_from,
            dump_snapshot,
            resolve_only,
            no_resolve_teams,
            no_resolve_players,
        } => {
            if resolve_only {
                if no_resolve_teams && no_resolve_players {
                    anyhow::bail!(
                        "--resolve-only with both --no-resolve-teams and --no-resolve-players is a no-op"
                    );
                }
                if !no_resolve_teams {
                    let n =
                        cstat_ingest::ingest::recruits::resolve_team_joins(&db.pool, year).await?;
                    println!(
                        "recruits {year}: committed_team_id resolved or cleared on {n} row(s)"
                    );
                }
                if !no_resolve_players {
                    let n = cstat_ingest::ingest::recruits::resolve_player_joins(&db.pool, year)
                        .await?;
                    println!("recruits {year}: cstat_player_id resolved on {n} row(s)");
                }
            } else {
                let report = if commits_feed {
                    let client = if html {
                        info!(
                            year,
                            "ingesting 247 national commits feed (HTML, cookie-free)"
                        );
                        cstat_ingest::Recruit247Client::public()
                    } else {
                        info!(
                            year,
                            "ingesting 247 national commits feed (JSON, guest token)"
                        );
                        cstat_ingest::Recruit247Client::guest(year).await?
                    };
                    cstat_ingest::ingest::recruits::ingest_commits(&client, &db.pool, year).await?
                } else if let Some(path) = bootstrap_from {
                    info!("bootstrapping recruits from {}", path.display());
                    cstat_ingest::ingest::recruits::bootstrap_from_snapshot(&db.pool, year, &path)
                        .await?
                } else {
                    let parsed: Vec<cstat_ingest::InstitutionGroup> = groups
                        .iter()
                        .filter_map(|g| {
                            let parsed = cstat_ingest::InstitutionGroup::parse(g);
                            if parsed.is_none() {
                                tracing::warn!(group = g, "unknown institution_group — skipping");
                            }
                            parsed
                        })
                        .collect();
                    if parsed.is_empty() {
                        anyhow::bail!(
                            "no valid institution_groups parsed from `--groups`; pass any of: highschool, juco, prep"
                        );
                    }
                    let client = if html {
                        info!(
                            year,
                            "ingesting 247 composite rankings (HTML, subscriber cookie)"
                        );
                        cstat_ingest::Recruit247Client::from_env()?
                    } else {
                        info!(year, "ingesting 247 composite rankings (JSON, guest token)");
                        cstat_ingest::Recruit247Client::guest(year).await?
                    };
                    cstat_ingest::ingest::recruits::ingest_live(
                        &client,
                        &db.pool,
                        year,
                        &parsed,
                        dump_snapshot.as_deref(),
                    )
                    .await?
                };
                let by_group: Vec<String> = report
                    .by_group
                    .iter()
                    .map(|(g, n)| format!("{g}={n}"))
                    .collect();
                println!(
                    "recruits {}: {} upserted across {} page(s) ({})",
                    report.year,
                    report.upserts,
                    report.total_pages,
                    by_group.join(", ")
                );

                if !no_resolve_teams {
                    let n =
                        cstat_ingest::ingest::recruits::resolve_team_joins(&db.pool, year).await?;
                    println!(
                        "recruits {year}: committed_team_id resolved or cleared on {n} row(s)"
                    );
                }
                if !no_resolve_players {
                    let n = cstat_ingest::ingest::recruits::resolve_player_joins(&db.pool, year)
                        .await?;
                    println!("recruits {year}: cstat_player_id resolved on {n} row(s)");
                }
            }
        }

        Commands::Explore { endpoint, range } => {
            let response = client.get(&endpoint, range.as_deref(), None, None).await?;
            println!("{}", serde_json::to_string_pretty(&response)?);
        }
    }

    Ok(())
}
