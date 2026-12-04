use super::games::IngestOutcome;
use crate::NatStatClient;
use crate::client::NatStatError;
use crate::notify;
use crate::run_ledger::{
    RunLedger, StepStatus, detect_count_regressions, first_uncovered_ingest_date, heal_window,
};
use crate::team_id_by_code_and_season;
use crate::torvik::TorkvikClient;
use chrono::{Datelike, NaiveDate, Timelike, Utc};
use cstat_core::compute::{ComputeReport, compute_all};
use cstat_core::invariants::{self, Severity};
use sqlx::PgPool;
use tracing::{info, warn};
use uuid::Uuid;

/// True if `date` (a `YYYY-MM-DD` string) falls in the **dense** part of the
/// men's-college-basketball season, when essentially every night has D1 games —
/// used to decide whether a zero-row box-score ingest is an anomaly (in-season)
/// or expected (off-season).
///
/// Conservatively trims the nights that reliably have NO D1 games so a legit
/// gameless night isn't mistaken for a broken feed: the pre-tip ramp (Nov 1–5),
/// the **Dec 24–25 holiday break**, and the post-title tail (after ~Apr 7).
/// Mid-window off-nights still exist and are *not* excluded, so this is a coarse
/// false-positive guard, not a schedule — a schedule-aware check (cross-ref the
/// NatStat schedule for the window) is the real fix, tracked as a follow-up.
/// An unparseable date is treated as *out* of season so a bad date string can't
/// spuriously degrade a run.
fn is_core_season_date(date: &str) -> bool {
    let Ok(d) = NaiveDate::parse_from_str(date, "%Y-%m-%d") else {
        return false;
    };
    match d.month() {
        11 => d.day() >= 6,
        12 => !matches!(d.day(), 24 | 25),
        1..=3 => true,
        4 => d.day() <= 7,
        _ => false,
    }
}

/// What the PBP self-heal should do about the dates currently missing PBP.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PbpHealPlan {
    /// Widen the PBP window back to this date. `None` = leave the window alone,
    /// either because nothing is missing or because everything missing is
    /// already inside it (or out of reach).
    from: Option<chrono::NaiveDate>,
    /// Missing dates this run will **not** fetch. Reported to an operator.
    ///
    /// Computed against the window the run actually ends up covering, not
    /// against the cap floor: when the box-score heal has already widened the
    /// window past the floor, the PBP step rides on it and covers dates the cap
    /// alone would call out of reach. Filtering on the floor instead produced a
    /// DEGRADED summary naming dates the same run had just healed.
    unreachable: Vec<chrono::NaiveDate>,
}

/// Decide the PBP heal from the dates that are *actually* missing play-by-play
/// (`deficient`, ascending), the oldest date the cap allows fetching (`floor`),
/// and the box-score window's start (`box_start`).
///
/// The rule is one line — widen to the earliest missing date we can reach — but
/// it is the piece that broke three times, so it lives here as a pure function
/// with its properties pinned by tests rather than inline in a 600-line
/// orchestrator. The two failures worth remembering:
///
/// - **Reaching back to the cap floor rather than to a missing date** re-fetched
///   a full cap-width window every night. Since the floor advances with the
///   calendar, that window slid forward and never reached an old gap: pure
///   re-work, nightly, converging on nothing.
/// - **Refusing to heal at all when the oldest missing date was out of reach**
///   then abandoned every *newer* missing date too, because the scan reports the
///   oldest first. One unreachable date suppressed recovery of holes that were
///   two days old until they aged out of reach as well.
///
/// So unreachable dates are split off and reported, and the heal starts at the
/// earliest reachable one. Dates at or after `box_start` need no widening — the
/// run already covers them.
fn plan_pbp_heal(
    deficient: &[chrono::NaiveDate],
    floor: chrono::NaiveDate,
    box_start: chrono::NaiveDate,
) -> PbpHealPlan {
    let from = deficient
        .iter()
        .find(|d| **d >= floor && **d < box_start)
        .copied();
    // Where the PBP step will actually start: the healed date if we widened,
    // otherwise the box window's own start (which a box heal may already have
    // pushed back further than the PBP cap would reach on its own).
    let covered_from = from.unwrap_or(box_start);
    PbpHealPlan {
        from,
        unreachable: deficient
            .iter()
            .filter(|d| **d < covered_from)
            .copied()
            .collect(),
    }
}

/// The dates the box-score heal should re-pull: those with a hole that fall
/// before the run's own window. Anything inside the window was fetched minutes
/// ago by the three box steps, so a hole there means the feed still has nothing,
/// and pulling it again would change nothing.
fn plan_box_heal(
    deficient: &[invariants::BoxDeficientDate],
    window_start: NaiveDate,
) -> Vec<NaiveDate> {
    deficient
        .iter()
        .map(|d| d.date)
        .filter(|d| *d < window_start)
        .collect()
}

/// What a box-score heal pass did, for the ledger and the summary.
struct BoxHeal {
    dates: Vec<NaiveDate>,
    rows: u64,
    /// Games on those dates still short after the re-pull.
    still_short: i64,
}

/// Does this database simply not hold play-by-play for `season`, as opposed to
/// holding it with nights missing?
///
/// The unreachable-dates note exists to tell an operator about a hole no nightly
/// action can close, and it ends with a `cstat-ingest playbyplay` backfill
/// command. On a deployment that never ingests a season's PBP at all, that
/// advice is wrong: production fetches only its own nightly window, raw
/// `play_by_play` is in `sync_to_prod.sh`'s EXCLUDED list by design, and the
/// lineup/RAPM products it would feed arrive by sync instead — `player_rapm` is
/// fit by `training/rapm.py`, which production cannot run at all. Prod therefore
/// reports every game date of a completed season as deficient, forever, and the
/// suggested fix would spend ~8,400 NatStat calls re-fetching 3.26M rows into a
/// table nothing there reads.
///
/// Two conditions, and both are load-bearing:
///
/// - **The season holds no PBP at all.** A lost night is partial by nature, so
///   any season we genuinely ingested has rows — one is enough. This is what
///   keeps the real issue-#247 case — we hold the season and dropped some of it
///   — always reported.
/// - **The season is over**, its last game older than the heal cap. This is what
///   keeps the rollover disaster reported: if a new season's opening nights all
///   fail, that season also holds zero PBP, but it is *in progress*, the note is
///   exactly right, and a backfill is exactly what is wanted. `invariants.rs`
///   documents that scenario as the reason a zero-PBP gate was removed from the
///   shared query — so this one lives at the alert, which is where that comment
///   says the fix belongs, and it never touches the scan or the heal.
///
/// Suppressing only the note is deliberate: `pbp_deficient_dates` still reports
/// the dates on the standing warnings line, so nothing is hidden — only the
/// misleading call to action is dropped.
fn season_pbp_not_held_here(
    season_has_pbp: bool,
    season_last_game: Option<chrono::NaiveDate>,
    today: chrono::NaiveDate,
    cap_days: i64,
) -> bool {
    if season_has_pbp {
        return false;
    }
    match season_last_game {
        Some(last) => last < today - chrono::Duration::days(cap_days),
        // No games at all: nothing to be deficient about either way.
        None => false,
    }
}

/// The slice of `[from, to]` a run may claim as ingested coverage, or `None`
/// when nothing in it had finished.
///
/// Clamped to yesterday because the cron fires 09:30 UTC while date D's games
/// don't tip until ~D 23:00 UTC — a run on D ingests none of D's games, so
/// stamping `window_end = D` would claim D covered and no later run would ever
/// re-fetch it. A window with nothing complete in it (an operator's `--from
/// today --to today`) claims nothing rather than an inverted range. An
/// unparseable date claims nothing.
///
/// `today` is passed in rather than read from `crate::today_utc()` so this stays
/// a pure function. That is not just tidiness: the clock lives in a process-wide
/// atomic that other unit tests in this same test binary write, so a version
/// reading it directly could only be tested against whatever clock happened to
/// be installed when the test ran.
fn claimable_window(from: &str, to: &str, today: NaiveDate) -> Option<(NaiveDate, NaiveDate)> {
    match (
        NaiveDate::parse_from_str(from, "%Y-%m-%d"),
        NaiveDate::parse_from_str(to, "%Y-%m-%d"),
    ) {
        (Ok(ws), Ok(we)) => {
            let ce = we.min(today - chrono::Duration::days(1));
            (ws <= ce).then_some((ws, ce))
        }
        _ => None,
    }
}

/// Classify the two `torvik_games` sub-step outcomes into the step's ledger
/// status plus any lines for the degraded run summary. Pure — unit-tested.
///
/// The asymmetry is the point, and it is not an oversight to be tidied away
/// later. `torvik_games` is in `SERVED_CRITICAL` (`routes/health.rs`) because it
/// writes `torvik_player_game_stats`, the `pit_cam_v3` serving input — so a
/// failed **persist** must fail the step, and the 503 that follows on
/// `/api/health/ingest` is correct. The **rebound backfill** is an enrichment
/// layered on top of that same fetch; collapsing both into "any error fails the
/// step" would take the health endpoint red over data that is not what makes the
/// step critical, and a red light nobody can act on is how a real outage gets
/// missed.
///
/// Both previously swallowed their error into a `0` and let the step record
/// `ok`, so a failed write posted a green summary and reset the 36h staleness
/// clock while the pit CamPom source silently aged.
fn classify_torvik_games_outcome(
    persist_err: Option<&str>,
    rebound_err: Option<&str>,
) -> (StepStatus, Vec<String>) {
    let mut lines = Vec::new();
    if let Some(e) = rebound_err {
        lines.push(format!("torvik_games: rebound backfill failed: {e}"));
    }
    let status = match persist_err {
        Some(e) => {
            lines.push(format!("torvik_games: per-game persist failed: {e}"));
            StepStatus::Failed
        }
        None => StepStatus::Ok,
    };
    (status, lines)
}

/// Orchestrates full-season data ingestion.
pub struct SeasonIngester<'a> {
    client: &'a NatStatClient,
    pool: &'a PgPool,
    season: i32,
}

/// Knobs for `bootstrap_season` — by default it runs every step.
#[derive(Debug, Clone, Copy)]
pub struct BootstrapOptions {
    /// When true, fetch Barttorvik player season stats after the NatStat steps.
    pub torvik: bool,
    /// When true, run the cstat-core compute pipeline at the end so derived
    /// stats (four factors, percentiles, archetypes-input columns, …) are
    /// fresh.
    pub compute: bool,
}

impl Default for BootstrapOptions {
    fn default() -> Self {
        Self {
            torvik: true,
            compute: true,
        }
    }
}

/// Record a successful box-score step, carrying its #202 skip breakdown with it.
///
/// The step is `ok` either way — it did everything the feed allowed — but "how
/// many rows did this cost us" has to land somewhere durable, and the two
/// destinations answer different questions:
///
/// - **`ingest_runs.notes`** gets the full breakdown, benign classes included.
///   That is the audit trail: it outlives Railway's log retention, and it is
///   the row `/api/health/ingest` is looking at when it calls the step fresh.
/// - **`skips`** (the run summary's warnings line) gets only the *anomalous*
///   classes. A perf whose game we never stored is a loss; the non-D1 side of a
///   game is Tuesday. Announcing the second one nightly would make the line
///   worthless for the first — which is #232, exactly, one channel over.
async fn record_box_score_step(
    ledger: &RunLedger<'_>,
    step: &str,
    outcome: IngestOutcome,
    started_at: chrono::DateTime<Utc>,
    skips: &mut Vec<String>,
) {
    let note = outcome.skipped.summary();
    ledger
        .record_with_notes(
            step,
            StepStatus::Ok,
            Some(outcome.written as i64),
            started_at,
            None,
            note.as_deref(),
        )
        .await;
    if outcome.skipped.anomalous() > 0 {
        skips.push(format!(
            "{step}: {}",
            note.unwrap_or_else(|| "skipped rows".to_string())
        ));
    }
}

/// Record a failed NatStat box-score step (`games`, `player_perfs`,
/// `team_perfs`) and carry on: the run degrades, and the CBBD block supplies
/// the box scores (see `nightly`).
async fn natstat_box_failure(
    ledger: &RunLedger<'_>,
    step: &'static str,
    e: &NatStatError,
    started_at: chrono::DateTime<Utc>,
    failed: &mut Vec<&'static str>,
    failures: &mut Vec<String>,
    report: &mut Vec<String>,
) {
    let msg = e.to_string();
    warn!(step, error = %msg, "NatStat box-score step failed; continuing on CBBD");
    ledger
        .record(step, StepStatus::Failed, None, started_at, Some(&msg))
        .await;
    failed.push(step);
    failures.push(format!("{step}: {msg}"));
    report.push(format!("{step}: {msg}"));
}

/// Fold every issue line a NatStat account refusal caused into one. The
/// client stops calling NatStat after the first refusal and fails each later
/// request with the same error, so a suspended key otherwise lists every
/// NatStat step of the run as its own issue, all saying the same thing.
/// Lines are matched on the error's own text (`API returned error: CODE`),
/// leaving every other issue as it was.
pub fn collapse_natstat_refusal(failures: Vec<String>, code: &str, message: &str) -> Vec<String> {
    let marker = format!("API returned error: {code}");
    let (hit, mut rest): (Vec<String>, Vec<String>) =
        failures.into_iter().partition(|f| f.contains(&marker));
    if hit.is_empty() {
        return rest;
    }
    let steps: Vec<&str> = hit
        .iter()
        .map(|f| f.split(':').next().unwrap_or(f).trim())
        .collect();
    rest.insert(
        0,
        format!(
            "NatStat refused this account ({code}: {message}); {} NatStat step(s) failed: {}",
            steps.len(),
            steps.join(", ")
        ),
    );
    rest
}

impl<'a> SeasonIngester<'a> {
    pub fn new(client: &'a NatStatClient, pool: &'a PgPool, season: i32) -> Self {
        Self {
            client,
            pool,
            season,
        }
    }

    /// Re-pull the player and team box lines for dates before `window_start`
    /// holding a game whose box never landed. `None` when there are none.
    ///
    /// Only the two perf feeds, one date at a time, rather than widening the
    /// run's window: `lines` and `playbyplay` ride that window, so one game the
    /// feed never publishes would otherwise re-pull a fortnight of play-by-play
    /// every night until it aged out.
    ///
    /// A date still short tomorrow is fetched fresh: the 6-hour response cache
    /// expires well inside the 24 hours between runs.
    async fn heal_box_gaps(
        &self,
        window_start: NaiveDate,
        floor: NaiveDate,
    ) -> Result<Option<BoxHeal>, NatStatError> {
        let deficient = invariants::box_deficient_dates(self.pool, self.season, floor).await?;
        let dates = plan_box_heal(&deficient, window_start);
        if dates.is_empty() {
            return Ok(None);
        }
        let mut rows = 0;
        for date in &dates {
            let day = date.format("%Y-%m-%d").to_string();
            rows += super::games::ingest_player_performances_by_date_range(
                self.client,
                self.pool,
                self.season,
                &day,
                &day,
            )
            .await?
            .written;
            rows += super::games::ingest_team_performances_by_date_range(
                self.client,
                self.pool,
                self.season,
                &day,
                &day,
            )
            .await?
            .written;
        }
        let after = invariants::box_deficient_dates(self.pool, self.season, floor).await?;
        let still_short = after
            .iter()
            .filter(|d| dates.contains(&d.date))
            .map(|d| d.games)
            .sum();
        Ok(Some(BoxHeal {
            dates,
            rows,
            still_short,
        }))
    }

    /// Run the NatStat-only portion of season ingestion in dependency order:
    /// 1. Teams (reference data, needed for foreign keys)
    /// 2. Games (results, needs team IDs)
    /// 3. Player performances (box scores — also auto-creates player records)
    /// 4. Team details (TCR, record, conference)
    /// 5. Team performances (team-level box scores for four factors)
    /// 6. ELO ratings (real ratings from /elo endpoint)
    /// 7. Game forecasts (per-game ELO snapshots, win exp, betting lines from /forecasts)
    pub async fn ingest_full_season(&self) -> Result<IngestReport, NatStatError> {
        let mut report = IngestReport::default();

        info!(season = self.season, "starting full season ingestion");

        info!("step 1/7: ingesting teams");
        report.teams = super::teams::ingest_teams(self.client, self.pool, self.season).await?;

        info!("step 2/7: ingesting games");
        report.games = super::games::ingest_games(self.client, self.pool, self.season)
            .await?
            .written;

        info!("step 3/7: ingesting player performances");
        report.player_performances =
            super::games::ingest_player_performances(self.client, self.pool, self.season)
                .await?
                .written;

        info!("step 4/7: ingesting team details");
        report.team_details =
            super::teams::ingest_team_details(self.client, self.pool, self.season).await?;

        info!("step 5/7: ingesting team performances");
        report.team_performances =
            super::games::ingest_all_team_performances(self.client, self.pool, self.season)
                .await?
                .written;

        info!("step 6/7: ingesting ELO ratings");
        report.elo_ratings =
            super::elo::ingest_elo_ratings(self.client, self.pool, self.season).await?;

        info!("step 7/7: ingesting game forecasts");
        report.game_forecasts =
            super::elo::ingest_game_forecasts(self.client, self.pool, self.season).await?;

        info!(
            season = self.season,
            teams = report.teams,
            games = report.games,
            player_performances = report.player_performances,
            team_details = report.team_details,
            team_performances = report.team_performances,
            elo_ratings = report.elo_ratings,
            game_forecasts = report.game_forecasts,
            "season ingestion complete"
        );

        Ok(report)
    }

    /// Bootstrap a brand-new season end-to-end: NatStat ingest, Barttorvik
    /// ingest, and the compute pipeline. This is the single command for
    /// "add a new season" — its output, plus running the archetype trainer,
    /// is everything needed before the new year shows up in the UI.
    pub async fn bootstrap_season(
        &self,
        opts: BootstrapOptions,
    ) -> Result<BootstrapReport, NatStatError> {
        let ingest = self.ingest_full_season().await?;

        let torvik = if opts.torvik {
            let torvik_client = TorkvikClient::new();
            // Torvik failures shouldn't kill a season bootstrap — NatStat
            // data is the load-bearing part and Torvik can be re-run later
            // with `cstat-ingest torvik --year YYYY`. Log and continue.
            match super::torvik::ingest_torvik_player_stats(&torvik_client, self.pool, self.season)
                .await
            {
                Ok((upserted, matched)) => Some(TorvikReport { upserted, matched }),
                Err(e) => {
                    warn!(season = self.season, error = %e, "Torvik ingest failed; continuing");
                    None
                }
            }
        } else {
            None
        };

        let compute = if opts.compute {
            Some(
                compute_all(
                    self.pool,
                    self.season,
                    crate::should_infer_newcomers(self.season),
                )
                .await
                .map_err(NatStatError::Database)?,
            )
        } else {
            None
        };

        Ok(BootstrapReport {
            ingest,
            torvik,
            compute,
        })
    }

    /// Incremental update: refresh recent games and performances. Optionally
    /// re-runs the compute pipeline so derived stats stay in sync (default
    /// for the CLI; opt-out lets a caller batch several updates first).
    pub async fn ingest_recent(
        &self,
        start_date: &str,
        end_date: &str,
        run_compute: bool,
    ) -> Result<UpdateReport, NatStatError> {
        let mut ingest = IngestReport::default();

        info!(
            season = self.season,
            start_date, end_date, "starting incremental ingestion"
        );

        ingest.games = super::games::ingest_games_by_date_range(
            self.client,
            self.pool,
            self.season,
            start_date,
            end_date,
        )
        .await?
        .written;

        ingest.player_performances = super::games::ingest_player_performances_by_date_range(
            self.client,
            self.pool,
            self.season,
            start_date,
            end_date,
        )
        .await?
        .written;

        // Team-level box scores must be ingested too — `team_game_stats` feeds
        // four-factors / AdjEM / W-L derivation. Omitting this is why games
        // brought in by the incremental path historically carried player box
        // scores but no team box scores (issue #148).
        ingest.team_performances = super::games::ingest_team_performances_by_date_range(
            self.client,
            self.pool,
            self.season,
            start_date,
            end_date,
        )
        .await?
        .written;

        info!(
            season = self.season,
            games = ingest.games,
            player_performances = ingest.player_performances,
            team_performances = ingest.team_performances,
            "incremental ingestion complete"
        );

        let compute = if run_compute {
            Some(
                compute_all(
                    self.pool,
                    self.season,
                    crate::should_infer_newcomers(self.season),
                )
                .await
                .map_err(NatStatError::Database)?,
            )
        } else {
            None
        };

        Ok(UpdateReport { ingest, compute })
    }

    /// Whether this database holds *any* play-by-play for the season, and when
    /// the season's last game was: the two inputs to
    /// [`season_pbp_not_held_here`].
    ///
    /// `EXISTS`, not `COUNT(*)`: the predicate only asks zero-or-not, and on a
    /// developer database `play_by_play` is tens of millions of rows (32.8M
    /// across 12 seasons locally), so counting the season's ~3M would scan them
    /// all to answer a boolean. `EXISTS` stops at the first row.
    ///
    /// Both come from one round trip. Returns `None` on a query error so the
    /// caller can fall back to reporting the note — failing toward the alert is
    /// the safe direction, since a suppressed note is a hole nobody hears about.
    async fn season_pbp_holdings(&self) -> Option<(bool, Option<chrono::NaiveDate>)> {
        sqlx::query_as(
            r#"
            SELECT
                EXISTS (SELECT 1 FROM play_by_play p
                          JOIN games g ON g.id = p.game_id
                         WHERE g.season = $1),
                (SELECT MAX(game_date) FROM games WHERE season = $1)
            "#,
        )
        .bind(self.season)
        .fetch_one(self.pool)
        .await
        .map_err(|e| {
            warn!(season = self.season, error = %e, "could not read season PBP holdings");
            e
        })
        .ok()
    }

    /// In-season **nightly** orchestration — the production "keep the site
    /// current" path. Refreshes the full *served-critical* input set in
    /// dependency order, recomputes derived stats, and records every step to
    /// the `ingest_runs` ledger.
    ///
    /// The load-bearing difference from [`ingest_recent`](Self::ingest_recent):
    /// it refreshes **game forecasts and Torvik (with per-game persistence)
    /// BEFORE `compute_all`**. `compute_campom` rebuilds `cam_gbpm_v3` from
    /// `torvik_player_stats`, and the served point-in-time model reads
    /// `torvik_player_game_stats`; without the Torvik refresh a nightly
    /// recompute would rebuild CamPom from stale Torvik and the in-season
    /// predictions would silently rot even though NatStat games ingest fine.
    ///
    /// Step isolation: only compute is load-bearing — a failure there aborts
    /// the run (returns `Err`). The NatStat box-score steps used to be too;
    /// since the CollegeBasketballData cutover (docs/natstat_migration_plan.md
    /// §4.5 step 5) a failure there is a failed ledger row and a DEGRADED line,
    /// and the CBBD block before compute supplies the night's box scores. The
    /// served-critical `box_scores` row records which source did, or that
    /// neither did, which pings the dead-man's switch `/fail` as the abort
    /// used to. Forecasts, ELO ratings, and Torvik are best-effort — a failure
    /// is logged, recorded as `failed` in the ledger, and the run continues
    /// (yesterday's value beats none).
    ///
    /// Steps: games → player perfs → team perfs → forecasts → ELO ratings →
    /// Torvik (season + per-game) → compute. Two `ingest_full_season` steps are
    /// deliberately **omitted** because nothing they uniquely feed changes
    /// mid-season: `teams` (the reference team list — new teams only appear at a
    /// season bootstrap) and `team_details` (TCR is unserved, W-L is overwritten
    /// by `compute_derived_game_fields`, and conference is static in-season).
    pub async fn nightly(
        &self,
        start_date: &str,
        end_date: &str,
        run_compute: bool,
        self_heal: bool,
    ) -> Result<NightlyReport, NatStatError> {
        // Cap on how far back the self-heal will widen a defaulted window, so a
        // long off-season silence can't trigger a months-wide NatStat pull. A
        // genuine multi-night in-season outage is comfortably inside this.
        const MAX_HEAL_DAYS: i64 = 14;
        // How far back the gap scan looks. Deliberately wider than
        // MAX_HEAL_DAYS: the band between the two is what lets a run *report* a
        // gap it cannot itself recover (see `HealPlan::unrecovered_days`) — if
        // the scan stopped at the cap, an over-cap outage would silently look
        // fully healed. Past this, an un-backfilled hole ages out instead of
        // degrading every run forever.
        const HEAL_LOOKBACK_DAYS: i64 = 30;
        // The relation between the two is load-bearing, not incidental: at
        // lookback <= cap the scan could never surface a gap the cap can't
        // reach, `unrecovered_days` would always be 0, and the PARTIAL alert
        // would quietly stop existing — a gate that reports green over a real
        // hole, which is the exact failure this milestone is built to prevent.
        // Fail the build rather than let a future tweak inverting them ship.
        const _: () = assert!(HEAL_LOOKBACK_DAYS > MAX_HEAL_DAYS);
        // The PBP heal's own cap, deliberately tighter than MAX_HEAL_DAYS: a
        // re-pull of play-by-play is roughly two orders of magnitude more rows
        // (~530/game) than the box-score steps for the same dates, so a wide
        // window is a real draw on the hourly rate budget. A week covers the
        // realistic case — one or a few `playbyplay` nights lost while the
        // served-critical chain kept succeeding — and anything longer is a
        // deliberate operator backfill, not something to do automatically at
        // 09:30 with no one watching. Whatever the cap leaves behind keeps
        // showing up in `pbp_date_coverage_gap` until someone backfills it.
        const MAX_PBP_HEAL_DAYS: i64 = 7;

        // Wall-clock start, for the run duration in the summary. A nightly that
        // suddenly takes 3× as long is the shape of the prod-DB latency / N+1
        // regressions this pipeline has already hit twice, and it is invisible
        // in a summary that only reports counts.
        //
        // Taken FIRST, before the two self-heal coverage scans below. Those are
        // the newest and most query-heavy things in the run — the PBP scan
        // probes per game across a 30M-row table — so a timer started after them
        // would be blind to exactly the regression it exists to surface.
        let run_started = Utc::now();

        let mut ledger = RunLedger::start(self.pool, self.season);

        // --- backfill-gap self-heal (M5b) ---
        // If the cron missed one or more nights, a plain yesterday..today window
        // would leave those game dates permanently un-ingested. When enabled
        // (the CLI passes this only for a DEFAULT window, never an operator's
        // explicit --from), widen the start back to the earliest date we have
        // not fully ingested so the gap heals on the next run with no manual
        // intervention. The re-covered dates are a harmless idempotent overlap.
        // Off for `simulate` (it drives its own clock) and for an explicit
        // operator window. A parse failure or an absent/covered scan no-ops.
        let mut heal_note: Option<String> = None;
        // Set when the MAX_HEAL_DAYS cap left game dates un-ingested — pushed to
        // `failures` (declared below) so a partial heal degrades the run.
        let mut heal_shortfall: Option<String> = None;
        // Set when the run fired before games settle — likewise pushed to
        // `failures` below (see the settle-hour check after the heal block).
        let mut early_run_note: Option<String> = None;
        let (start_date, end_date): (String, String) = {
            let widened = if self_heal {
                match (
                    NaiveDate::parse_from_str(start_date, "%Y-%m-%d"),
                    NaiveDate::parse_from_str(end_date, "%Y-%m-%d"),
                ) {
                    (Ok(df), Ok(dt)) => {
                        let gap = first_uncovered_ingest_date(
                            self.pool,
                            ledger.run_id(),
                            df,
                            dt,
                            HEAL_LOOKBACK_DAYS,
                        )
                        .await;
                        heal_window(df, dt, gap, MAX_HEAL_DAYS).map(|h| (h, gap))
                    }
                    _ => None,
                }
            } else {
                None
            };
            match widened {
                Some((plan, gap)) => {
                    let healed_str = plan.from.format("%Y-%m-%d").to_string();
                    // `gap` is the first date we have NOT fully ingested — not
                    // the date a run last executed. Say so: an operator reading
                    // this while debugging must not confuse the two.
                    let gap_str = gap
                        .map(|d| d.to_string())
                        .unwrap_or_else(|| "?".to_string());
                    warn!(
                        season = self.season,
                        original_from = start_date,
                        healed_from = %healed_str,
                        gap_start = %gap_str,
                        unrecovered_days = plan.unrecovered_days,
                        "self-heal: widening nightly window to recover skipped night(s)"
                    );
                    heal_note = Some(format!(
                        "self-heal widened window start {start_date} → {healed_str} \
                         (first un-ingested date {gap_str})"
                    ));
                    // The cap bit: dates between the gap start and the healed
                    // start are NOT re-ingested by this run, and once they fall
                    // outside HEAL_LOOKBACK_DAYS nothing will pick them up. A
                    // silently-permanent hole in the served box scores is worse
                    // than a noisy alert — degrade the run and hand the operator
                    // the exact backfill command.
                    if plan.unrecovered_days > 0 {
                        warn!(
                            season = self.season,
                            unrecovered_days = plan.unrecovered_days,
                            "self-heal capped — earlier skipped dates need a manual backfill"
                        );
                        heal_shortfall = Some(format!(
                            "self-heal only PARTIAL: capped at {MAX_HEAL_DAYS}d, so \
                             {days} day(s) before {healed_str} were not re-ingested \
                             (gap opens {gap_str}) — backfill manually with \
                             `cstat-ingest nightly --year {season} --from {gap_str} --to {healed_str}`",
                            days = plan.unrecovered_days,
                            season = self.season,
                        ));
                    }
                    (healed_str, end_date.to_string())
                }
                None => (start_date.to_string(), end_date.to_string()),
            }
        };

        // --- play-by-play gap self-heal (issue #247) ---
        // A night where the box-score steps succeeded and `playbyplay` failed
        // leaves the date fully covered as far as `BOX_SCORE_STEPS` is
        // concerned, so the box-score heal above never revisits it — and because
        // `compute_pbp_lineups` is a season-scoped DELETE-then-rebuild, every
        // later run rebuilds the whole season's `lineup_aggregates` /
        // `player_on_off` / `lineup_stints` around that hole. Nothing was
        // self-correcting and nothing alerted.
        //
        // **This scans the DATA, not the ledger**, and that is the whole design.
        // The first three attempts derived PBP coverage from `ingest_runs`
        // window claims, and every one of them shipped a variant of the same
        // bug, because a window claim cannot express "some dates in this range
        // have PBP and others don't": a heal that fetched a range containing any
        // rows certified every date inside it, including the empty ones, forever.
        // Patching that produced further holes — a zero-row success still
        // claiming coverage, an over-cap gap blocking recovery of newer dates
        // that were trivially reachable, an operator backfill that silenced the
        // alert without filling anything. `pbp_deficient_dates` asks the
        // question directly against `games` and `play_by_play`, which is what
        // the alert has always done, so the two are now incapable of
        // disagreeing and a hole is self-clearing: fill the rows by any means
        // and both go quiet, with no bookkeeping to get right.
        //
        // Convergence, which the ledger version never had: the heal starts at
        // the earliest deficient date that is REACHABLE (inside the cap), so it
        // re-pulls only from a date that is actually missing rather than from a
        // sliding cap-width floor. Once those dates are filled they leave the
        // scan and the window narrows back on its own. Deficient dates older
        // than the cap don't block the reachable ones — they are recovered
        // anyway and the unreachable tail is reported separately, which is the
        // opposite of the previous behaviour, where one old gap suppressed the
        // heal entirely until every newer hole had also aged out.
        let mut pbp_heal_note: Option<String> = None;
        // Set when the per-game box heal re-pulled a date (step 3b).
        let mut box_heal_note: Option<String> = None;
        let mut pbp_heal_shortfall: Option<String> = None;
        // Whether the `playbyplay` step actually succeeded. `report.pbp_rows`
        // alone cannot answer that — it stays at its `0` default when the step
        // errors, so the in-season empty-PBP check below would read a plain
        // fetch failure as "the feed is silently empty" and post a second,
        // contradictory issue line next to the recorded error.
        let mut pbp_step_ok = false;
        let pbp_start_date: String = match (
            self_heal,
            NaiveDate::parse_from_str(&start_date, "%Y-%m-%d"),
            NaiveDate::parse_from_str(&end_date, "%Y-%m-%d"),
        ) {
            (true, Ok(df), Ok(dt)) => {
                let floor = dt - chrono::Duration::days(MAX_PBP_HEAL_DAYS);
                match cstat_core::invariants::pbp_deficient_dates(self.pool, self.season, None)
                    .await
                {
                    Ok(deficient) => {
                        // Deliberately the SAME list the alert reports — whole,
                        // with no slate floor over it and no lookback under it.
                        // Two earlier bounds lived here and both were wrong:
                        //
                        // - A `games >= PBP_DATE_MIN_GAMES` filter, meant to stop
                        //   the heal re-chasing a date the source will never
                        //   publish. It could not: the *share* arm of
                        //   `pbp_deficient_dates` already requires a real slate,
                        //   so an unfillable partial date (3 games, 1 published)
                        //   sailed straight past it and got re-chased anyway.
                        //   What it did do was abandon the exact case the alert's
                        //   zero-coverage arm carries no slate floor in order to
                        //   catch — a `playbyplay` night lost on a light slate. A
                        //   whole-night failure is slate-size-independent, and the
                        //   lightest slates of the year are the Final Four and the
                        //   title game. Filtered out of `dates`, such a date could
                        //   not even reach `plan.unreachable`, so it got neither a
                        //   heal nor a backfill command — detected forever, fixed
                        //   never.
                        //
                        // - A `HEAL_LOOKBACK_DAYS` horizon on the scan. The alert
                        //   scans the whole season, so a date past the horizon
                        //   kept appearing in the warnings line every night while
                        //   the one message that prints a backfill command had
                        //   quietly stopped mentioning it.
                        //
                        // What actually bounds the chase is MAX_PBP_HEAL_DAYS: an
                        // unfillable date is re-fetched at most that many nights,
                        // then drops below `floor` and is reported as unreachable
                        // instead. Same terminal state for every date the source
                        // won't fill, whatever its slate size.
                        let dates: Vec<NaiveDate> = deficient.iter().map(|d| d.date).collect();
                        let plan = plan_pbp_heal(&dates, floor, df);
                        // Does this database hold this season's PBP at all? A
                        // deployment that never ingests it (production — see
                        // `season_pbp_not_held_here`) reports every game date of
                        // a finished season as deficient forever, and the note's
                        // backfill command is the wrong advice there. Queried
                        // once, only when there is a note to gate.
                        let not_held_here = if plan.unreachable.is_empty() {
                            false
                        } else {
                            // `None` (query failed) falls through to `false`, i.e.
                            // report the note — see `season_pbp_holdings`.
                            self.season_pbp_holdings()
                                .await
                                .is_some_and(|(has_pbp, last_game)| {
                                    season_pbp_not_held_here(
                                        has_pbp,
                                        last_game,
                                        crate::today_utc(),
                                        MAX_PBP_HEAL_DAYS,
                                    )
                                })
                        };
                        if not_held_here {
                            info!(
                                season = self.season,
                                count = plan.unreachable.len(),
                                "this database holds no play-by-play for the season and the \
                                 season is over — suppressing the backfill note; the derived \
                                 lineup/RAPM products are expected to arrive by sync"
                            );
                        }
                        if !plan.unreachable.is_empty() && !not_held_here {
                            warn!(
                                season = self.season,
                                count = plan.unreachable.len(),
                                oldest = %plan.unreachable[0],
                                "play-by-play dates older than the heal cap — needs a manual \
                                 backfill; the nightly cannot reach them"
                            );
                            // A NOTE, not a `failures` entry — deliberately, and
                            // not a repeat of the round-one mistake that
                            // suppressed this alert on the reasoning that the
                            // invariant already named the dates. That reasoning
                            // was wrong then for two specific reasons, both of
                            // which have since been fixed: the warnings line
                            // carried no samples, and the heal was silently
                            // re-pulling a window nightly. Now the standing
                            // `pbp_date_coverage_gap` warning does name these
                            // dates on every summary, and the heal no longer
                            // touches them.
                            //
                            // What remains is a hole no nightly action can
                            // close — the source may simply never publish it.
                            // Degrading the run turns that into a DEGRADED post
                            // every night for the ~23 nights it takes to age out
                            // of the lookback, on the channel that also carries
                            // real feed outages. Visible on every summary,
                            // colour reserved for what a run can act on.
                            //
                            // The backfill range spans all of them, not just the
                            // oldest: one command, not one per date.
                            pbp_heal_shortfall = Some(format!(
                                "{n} game date(s) older than the {MAX_PBP_HEAL_DAYS}d heal cap \
                                 still have no play-by-play ({sample}) — the nightly cannot \
                                 reach these. Backfill with `cstat-ingest playbyplay \
                                 --year {season} --from {oldest} --to {newest}`; any run that \
                                 lands the rows clears it, since the check reads the rows",
                                n = plan.unreachable.len(),
                                sample = plan
                                    .unreachable
                                    .iter()
                                    .take(3)
                                    .map(|d| d.to_string())
                                    .collect::<Vec<_>>()
                                    .join(", "),
                                oldest = plan.unreachable[0],
                                newest = plan.unreachable[plan.unreachable.len() - 1],
                                season = self.season,
                            ));
                        }
                        match plan.from {
                            Some(target) => {
                                let healed_str = target.format("%Y-%m-%d").to_string();
                                warn!(
                                    season = self.season,
                                    box_from = %start_date,
                                    pbp_from = %healed_str,
                                    deficient_dates = dates.len(),
                                    "self-heal: widening play-by-play window to the earliest \
                                     reachable date missing PBP"
                                );
                                pbp_heal_note = Some(format!(
                                    "play-by-play self-heal widened its window start \
                                     {start_date} → {healed_str} ({n} game date(s) missing PBP)",
                                    n = dates.len(),
                                ));
                                healed_str
                            }
                            None => start_date.clone(),
                        }
                    }
                    Err(e) => {
                        // A scan that can't run must not take the run with it —
                        // PBP is best-effort. Fall back to the plain window.
                        warn!(season = self.season, error = %e, "play-by-play coverage scan failed; skipping the PBP self-heal this run");
                        start_date.clone()
                    }
                }
            }
            _ => start_date.clone(),
        };

        // Stamp the settled window (post-heal) onto every step row this run
        // writes — this is what lets the next run's `first_uncovered_ingest_date`
        // scan real coverage instead of guessing from wall-clock finish times.
        // Must happen before the first `ledger.record` below. Recording it for
        // operator windows too is the point: a manual backfill contributes the
        // dates it actually covered, so a range that misses the gap no longer
        // hides it.
        //
        // Claim only dates whose games had actually FINISHED when we fetched
        // them. The default window runs yesterday..today, but the cron fires
        // 09:30 UTC and date D's games don't tip until ~D 23:00 UTC — so a run
        // on D ingests exactly none of D's games. Stamping `window_end = D`
        // would claim D covered, and the next scan would skip it forever: every
        // outage would silently drop exactly one date (the last good run's own
        // day), with no alert, while the pre-tip `games` rows sat there scoreless
        // and statline-less. Clamping to yesterday costs nothing on the happy
        // path — the run on D+1 claims D, which is precisely when D's games were
        // ingested.
        //
        // A window with nothing complete in it (e.g. an operator's `--from today
        // --to today`) claims no coverage at all rather than an inverted range.
        let stamped = claimable_window(&start_date, &end_date, crate::today_utc());
        if let Some((ws, ce)) = stamped {
            ledger.set_window(ws, ce);
        }

        // The PBP step deliberately stamps NO window of its own. It used to, so
        // a coverage scan could read it back — but that scan now reads the
        // `play_by_play` rows directly (see the heal block above), and a second,
        // per-step notion of coverage would only be another thing to keep
        // consistent with the data. Its ledger row still records status, rows
        // and timing like every other step.

        // The clamp above is only sound because the cron fires *after* last
        // night's games finish (09:30 UTC vs a ~08:00 settle). Nothing in the
        // code enforces that — the schedule lives in the cron service's Railway settings, one
        // character away from `"0 2 * * *"`. At 02:00 UTC the run would fetch
        // last night's games mid-flight, record partial box scores, and still
        // claim their date covered, so no later run would ever re-fetch them:
        // the exact silent loss the clamp exists to prevent, reintroduced by a
        // config edit. Deriving the clamp from the instant instead does NOT
        // rescue this — an early run then claims nothing at all, leaving the
        // scan with no complete runs and killing the self-heal just as quietly.
        // An early cron is a broken pipeline either way, so say so out loud.
        //
        // Gate on what we actually CLAIMED, not on the requested range. Only the
        // newest claimable date — yesterday — is ever contentious; everything
        // older settled long ago. Keying off the requested `end_date` instead
        // would miss `--from X --to yesterday` (the shape the runbook's own
        // backfill instructions hand you) run before 08:00, which claims
        // yesterday while its games are still in flight — the very hole this
        // guard exists to close. It would also false-fire on `--from today --to
        // today`, which claims nothing at all. Skipped under a simulated clock,
        // which injects a date but no time-of-day for this to read.
        if crate::simulated_today().is_none()
            && let Some((_, ce)) = stamped
        {
            let now = Utc::now();
            if ce == now.date_naive() - chrono::Duration::days(1)
                && now.hour() < crate::GAMES_SETTLE_HOUR_UTC
            {
                warn!(
                    hour_utc = now.hour(),
                    settle_hour_utc = crate::GAMES_SETTLE_HOUR_UTC,
                    "nightly fired before games settle — box scores may be mid-flight"
                );
                // Deliberately doesn't assume the cron ran this: the same check
                // fires for a hand-run live window at 03:00, where "fix the cron
                // schedule" would be nonsense advice. Name both remedies and let
                // the reader pick.
                early_run_note = Some(format!(
                    "ran at {hour:02}:xx UTC, before the ~{settle:02}:00 UTC settle time — \
                     last night's games may still have been in progress, so this run's box \
                     scores can be partial and its coverage claim too optimistic. If this \
                     was the cron, move its schedule later (the cron service's Railway settings; production \
                     is 09:30 UTC); if it was manual, re-run it after {settle:02}:00 UTC.",
                    hour = now.hour(),
                    settle = crate::GAMES_SETTLE_HOUR_UTC,
                ));
            }
        }

        let mut report = NightlyReport {
            ingest: IngestReport::default(),
            torvik: None,
            torvik_games_persisted: 0,
            pbp_rows: 0,
            lineups_fetched: 0,
            torvik_rebounds_updated: 0,
            compute: None,
            projections_years: Vec::new(),
            game_projections: None,
            game_projection_fetch_failures: 0,
            upcoming_projections: None,
            natstat_box_failures: Vec::new(),
            box_verdict: None,
            run_id: ledger.run_id(),
        };

        // Best-effort step failures accumulate here; a non-empty list at the end
        // of the run fires a single summary Slack alert. Hard-fail steps alert
        // immediately (with this context) before aborting.
        let mut failures: Vec<String> = Vec::new();

        // Conditions worth SAYING every night but not worth alarming about,
        // because nobody can act on them and they resolve on their own (#248).
        // They ride the same `warnings:` line as the Warning-severity invariants
        // — visible on the OK summary as well as the DEGRADED one — instead of
        // `failures`.
        //
        // The distinction is not cosmetic. `failures` is what turns the nightly
        // Slack post red, and a post that is red every night for a fortnight
        // over a condition with no action attached is how the *next* red post
        // gets skimmed. That is the failure mode #248 was filed about, one
        // channel over from the 503 it names.
        let mut source_warnings: Vec<String> = Vec::new();

        // Rows the three box-score steps could not write (#202). Same channel as
        // `source_warnings` and for a related reason, but the opposite kind of
        // fact: a source warning says the upstream has nothing, this says the
        // upstream had something and it did not reach the database. Only the
        // anomalous classes land here — a perf whose game we never stored, a
        // payload with no usable id, a game with no date. The routine non-D1
        // skips stay in `ingest_runs.notes` where they can be audited without
        // being announced.
        let mut box_score_skips: Vec<String> = Vec::new();

        // Did barttorvik tell us, this run, that it has not published our season
        // yet? The per-game path cannot say so itself — a not-yet-published
        // season is a bare 404 there, indistinguishable from a file that moved —
        // so it corroborates against what the player path concluded rather than
        // guessing from the calendar.
        let mut torvik_season_unpublished = false;

        // A self-heal that hit the MAX_HEAL_DAYS cap recovered only part of the
        // gap — surface it as a degraded run (see the heal block above).
        if let Some(shortfall) = heal_shortfall {
            failures.push(shortfall);
        }

        // The run fired before last night's games had settled (see above).
        if let Some(note) = early_run_note {
            failures.push(note);
        }

        // A leftover CSTAT_SIMULATED_DATE pins the default window to one past
        // date forever while every monitor stays green (fresh ledger rows,
        // green heartbeat, happy /api/health/ingest) — the site would go
        // silently stale. Mark the run degraded so the Slack summary surfaces
        // it. `env_simulated_date` applies the same parse as `today_utc`, so
        // this only fires when the clock is actually pinned — an empty or
        // unparsable value (which the clock ignores) can't false-alarm every
        // night. The simulate harness advances the clock programmatically
        // (`set_simulated_today`), not via env, so replay windows stay clean.
        if let Some(sim_date) = crate::env_simulated_date() {
            warn!(
                %sim_date,
                "nightly running with CSTAT_SIMULATED_DATE set — window defaults are simulated"
            );
            failures.push(format!(
                "clock override active: CSTAT_SIMULATED_DATE={sim_date} — the nightly window \
                 is pinned to a simulated date; unset this on the cron service"
            ));
        }

        // Rate-budget headroom (2.5): snapshot tokens before the run so we can
        // log consumption and warn if a busy night eats most of the budget.
        let budget = crate::rate_budget_from_env();
        let tokens_before = self.client.rate_limit_remaining().await;

        info!(
            season = self.season,
            start_date = start_date.as_str(),
            end_date = end_date.as_str(),
            run_id = %ledger.run_id(),
            rate_budget = budget,
            rate_tokens_available = tokens_before,
            "starting nightly ingestion"
        );

        // Detect the public egress IP (fail-soft) so a barttorvik 403 can be tied
        // to the exact outbound IP Railway used this run. Carried into the
        // preflight ledger row and the degraded Slack alert below, because having
        // it only in the Railway logs is what made this a log-dig twice — see
        // `preflight::detect_egress_ip` and `docs/torvik_egress_block.md`.
        let egress_ip = crate::preflight::detect_egress_ip().await;

        // --- 0. preflight connectivity check (M3 1.2) ---
        // Probe the serving-critical feeds up front so a dead dependency is
        // diagnosed here rather than surfacing as an opaque mid-run failure. 247
        // is skipped (`include_tfs = false`) even though steps 7d/7e now do call
        // it: those are best-effort by construction and already fail soft, so a
        // probe would add a request per night and change nothing about the
        // outcome. Preflight is for feeds whose absence should stop the run.
        // (The original reason — "247 is offseason-only and its token is
        // expired anyway" — no longer holds on either half.) Does NOT gate
        // control flow
        // — the per-step isolation below already fail-softs best-effort feeds and
        // hard-fails the serving-critical chain — but a down serving-critical feed
        // is recorded as a failed ledger step and added to the degraded summary.
        let t0 = Utc::now();
        let preflight = crate::preflight::run(self.client, self.pool, self.season, false).await;
        preflight.log();
        if preflight.critical_down() {
            let down = preflight.down_feeds().join(", ");
            // Stamp the egress IP onto the ledger row: for Torvik the refusal is
            // IP-scoped, so "which IP was this run" is the first question asked
            // of a failure, and `ingest_runs` is what survives log retention.
            let detail = match &egress_ip {
                Some(ip) => format!("serving-critical feed(s) down: {down} (egress IP {ip})"),
                None => format!("serving-critical feed(s) down: {down}"),
            };
            ledger
                .record("preflight", StepStatus::Failed, None, t0, Some(&detail))
                .await;
            failures.push(format!("preflight: serving-critical feed(s) down: {down}"));
        } else {
            ledger
                .record("preflight", StepStatus::Ok, None, t0, None)
                .await;
        }

        // --- 1–3. NatStat box scores: games, player perfs, team perfs ---
        // No longer load-bearing on their own (docs/natstat_migration_plan.md
        // §4.5 step 5). A failure here, a NatStat account suspension above all,
        // used to abort the run before compute, so one NatStat outage froze the
        // whole site. Now each failure is a failed ledger row and a DEGRADED
        // line, the run goes on, and the CBBD block before compute supplies the
        // box scores (`cbbd_box_block` → `gap_fill`, which also creates the
        // games and players NatStat never listed). Whether the night had a box
        // source at all is the served-critical `box_scores` row recorded after
        // that block; a night with neither source still pages.
        let mut natstat_box_failed: Vec<&'static str> = Vec::new();
        let t0 = Utc::now();
        match super::games::ingest_games_by_date_range(
            self.client,
            self.pool,
            self.season,
            &start_date,
            &end_date,
        )
        .await
        {
            Ok(outcome) => {
                report.ingest.games = outcome.written;
                record_box_score_step(&ledger, "games", outcome, t0, &mut box_score_skips).await;
            }
            Err(e) => {
                natstat_box_failure(
                    &ledger,
                    "games",
                    &e,
                    t0,
                    &mut natstat_box_failed,
                    &mut failures,
                    &mut report.natstat_box_failures,
                )
                .await;
            }
        }

        // --- 2. player performances ---
        let t0 = Utc::now();
        match super::games::ingest_player_performances_by_date_range(
            self.client,
            self.pool,
            self.season,
            &start_date,
            &end_date,
        )
        .await
        {
            Ok(outcome) => {
                report.ingest.player_performances = outcome.written;
                record_box_score_step(&ledger, "player_perfs", outcome, t0, &mut box_score_skips)
                    .await;
            }
            Err(e) => {
                natstat_box_failure(
                    &ledger,
                    "player_perfs",
                    &e,
                    t0,
                    &mut natstat_box_failed,
                    &mut failures,
                    &mut report.natstat_box_failures,
                )
                .await;
            }
        }

        // --- 3. team performances (feeds four factors / AdjEM / W-L) ---
        let t0 = Utc::now();
        match super::games::ingest_team_performances_by_date_range(
            self.client,
            self.pool,
            self.season,
            &start_date,
            &end_date,
        )
        .await
        {
            Ok(outcome) => {
                report.ingest.team_performances = outcome.written;
                record_box_score_step(&ledger, "team_perfs", outcome, t0, &mut box_score_skips)
                    .await;
            }
            Err(e) => {
                natstat_box_failure(
                    &ledger,
                    "team_perfs",
                    &e,
                    t0,
                    &mut natstat_box_failed,
                    &mut failures,
                    &mut report.natstat_box_failures,
                )
                .await;
            }
        }

        // --- 3b. per-game box-score heal (best-effort) ---
        // The heal at the top of the run works in whole dates: a date whose
        // three box steps succeeded counts as covered even when one game's box
        // was not published yet, and no later window reaches it. This reads the
        // rows instead, like the PBP heal, so filling a hole by any means clears
        // it. Its rows stay out of `report.ingest`: the empty-box alarm reads
        // those counts for last night's slate, and a re-pulled old date would
        // mask a night that came back empty. A failure degrades the run rather
        // than aborting it, since tonight's box scores are already in and the
        // next run tries again. Off for an operator window and for `simulate`,
        // as with the other heals.
        if self_heal && let Ok(window_start) = NaiveDate::parse_from_str(&start_date, "%Y-%m-%d") {
            let t0 = Utc::now();
            let floor = crate::today_utc() - chrono::Duration::days(MAX_HEAL_DAYS);
            match self.heal_box_gaps(window_start, floor).await {
                Ok(None) => {}
                Ok(Some(heal)) => {
                    let days = heal
                        .dates
                        .iter()
                        .map(|d| d.to_string())
                        .collect::<Vec<_>>()
                        .join(", ");
                    let note = format!(
                        "box heal re-pulled {days}: {} row(s), {} game(s) still short",
                        heal.rows, heal.still_short
                    );
                    info!(season = self.season, "{note}");
                    ledger
                        .record_with_notes(
                            "box_heal",
                            StepStatus::Ok,
                            Some(heal.rows as i64),
                            t0,
                            None,
                            Some(&note),
                        )
                        .await;
                    if heal.still_short > 0 {
                        source_warnings.push(format!(
                            "{} completed game(s) on {days} still have no full box score \
                             after a re-pull",
                            heal.still_short
                        ));
                    }
                    box_heal_note = Some(note);
                }
                Err(e) => {
                    let msg = e.to_string();
                    warn!(season = self.season, error = %msg, "box-score heal failed; continuing");
                    ledger
                        .record("box_heal", StepStatus::Failed, None, t0, Some(&msg))
                        .await;
                    failures.push(format!("box_heal: {msg}"));
                }
            }
        }

        // --- 4. game forecasts (best-effort — refreshes `game_forecasts`:
        // per-game pre/post ELO, win expectancy; lines come from step 4b
        // since NatStat dropped them from this feed). May be empty
        // off-season / before NatStat's nightly run, so it must not fail the run. ---
        let t0 = Utc::now();
        match super::elo::ingest_game_forecasts(self.client, self.pool, self.season).await {
            Ok(n) => {
                report.ingest.game_forecasts = n;
                ledger
                    .record("forecasts", StepStatus::Ok, Some(n as i64), t0, None)
                    .await;
            }
            Err(e) => {
                let msg = e.to_string();
                warn!(season = self.season, error = %msg, "forecasts refresh failed; continuing");
                ledger
                    .record("forecasts", StepStatus::Failed, None, t0, Some(&msg))
                    .await;
                failures.push(format!("forecasts: {msg}"));
            }
        }

        // --- 4b. betting lines (best-effort — `game_lines`, read only by the
        // Schedule tab's prediction record; no model reads a line). From the
        // window's start, so a healed gap picks up its closing lines too, to a
        // week ahead, where quotes appear as games approach. A short cache TTL
        // because quotes move through the day and a same-day re-run should see
        // the move. ---
        let t0 = Utc::now();
        let lines_window = NaiveDate::parse_from_str(&start_date, "%Y-%m-%d")
            .map(|from| (from, crate::today_utc() + chrono::Duration::days(7)));
        match lines_window {
            Ok((from, to)) => {
                match super::lines::ingest_lines(
                    self.client,
                    self.pool,
                    self.season,
                    from,
                    to,
                    Some(30 * 60),
                )
                .await
                {
                    Ok(r) => {
                        ledger
                            .record("lines", StepStatus::Ok, Some(r.games as i64), t0, None)
                            .await;
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        warn!(season = self.season, error = %msg, "lines refresh failed; continuing");
                        ledger
                            .record("lines", StepStatus::Failed, None, t0, Some(&msg))
                            .await;
                        failures.push(format!("lines: {msg}"));
                    }
                }
            }
            Err(e) => {
                let msg = format!("unparseable window start {start_date}: {e}");
                ledger
                    .record("lines", StepStatus::Failed, None, t0, Some(&msg))
                    .await;
                failures.push(format!("lines: {msg}"));
            }
        }

        // --- 5. NatStat's Elo log (archive only). The served Elo is the
        // in-house rating `compute_all` writes (`cstat_core::team_elo`: the
        // pit features, `team_season_stats.elo_rating`, the game models), so
        // this writes `team_elo_games` and nothing served. A failure is a
        // warning, not a degraded run, and `elo` is not served-critical
        // (NatStat migration plan §4.5 step 6). ---
        let t0 = Utc::now();
        match super::elo::ingest_elo_ratings(self.client, self.pool, self.season).await {
            Ok(n) => {
                report.ingest.elo_ratings = n;
                ledger
                    .record("elo", StepStatus::Ok, Some(n as i64), t0, None)
                    .await;
            }
            Err(e) => {
                let msg = e.to_string();
                warn!(season = self.season, error = %msg, "NatStat Elo archive failed; nothing served reads it");
                ledger
                    .record("elo", StepStatus::Failed, None, t0, Some(&msg))
                    .await;
                // An account refusal already has its own issue line.
                if self.client.account_refusal().is_none() {
                    source_warnings.push(format!(
                        "elo: NatStat's Elo log was not archived ({msg}); the served Elo is in-house"
                    ));
                }
            }
        }

        // --- 6. Torvik player season stats (best-effort — feeds cam_gbpm_v3) ---
        let torvik_client = TorkvikClient::new();
        let t0 = Utc::now();
        match super::torvik::ingest_torvik_player_stats(&torvik_client, self.pool, self.season)
            .await
        {
            Ok((upserted, matched)) => {
                report.torvik = Some(TorvikReport { upserted, matched });
                ledger
                    .record("torvik", StepStatus::Ok, Some(upserted as i64), t0, None)
                    .await;
            }
            Err(e) if crate::torvik::is_season_not_published(&e) => {
                // The November flip, before barttorvik publishes the new season.
                // The rows were correctly refused (they were last season's), and
                // there is nothing to retry or fix — so this is recorded as the
                // source being behind, not as a served-critical failure. It does
                // NOT reset the freshness clock: `/api/health/ingest` keys
                // staleness off the last success, and this is not one.
                let msg = e.to_string();
                torvik_season_unpublished = true;
                warn!(season = self.season, error = %msg, "Torvik has not published this season yet; CamPom holds last season's fit");
                ledger
                    .record(
                        "torvik",
                        StepStatus::SourceNotPublished,
                        None,
                        t0,
                        Some(&msg),
                    )
                    .await;
                source_warnings.push(format!(
                    "torvik: barttorvik has not published season {} yet",
                    self.season
                ));
            }
            Err(e) => {
                let msg = e.to_string();
                warn!(season = self.season, error = %msg, "Torvik season-stats refresh failed; served CamPom may be stale");
                ledger
                    .record("torvik", StepStatus::Failed, None, t0, Some(&msg))
                    .await;
                failures.push(format!("torvik: {msg}"));
            }
        }

        // --- 7. Torvik per-game persistence + rebound backfill (best-effort) ---
        // One gzip fetch (`{year}_all_advgames.json.gz`) feeds both. This keeps
        // `torvik_player_game_stats` — the pit_cam_v3 serving input — fresh.
        let t0 = Utc::now();
        match torvik_client.fetch_game_stats(self.season).await {
            Ok(games) => {
                // Both sub-steps used to swallow their error into a `0` and let
                // the step record `ok`. That made a served-critical step report
                // green over a failed write: the gzip fetch succeeded, so
                // `torvik_games` logged `ok`, the SUCCESS summary posted, and
                // `/api/health/ingest` had its 36h staleness clock reset — while
                // `torvik_player_game_stats`, the `pit_cam_v3` serving input,
                // was never written. The only trace was a `warn!` in the Railway
                // logs. Outcomes are now split by what each actually costs.
                let persisted =
                    super::torvik::apply_persist_torvik_game_stats(self.pool, &games, self.season)
                        .await;
                let rebounds =
                    super::torvik::apply_rebound_backfill(self.pool, &games, self.season).await;

                if let Ok(n) = &rebounds {
                    report.torvik_rebounds_updated = *n;
                }
                if let Ok(n) = &persisted {
                    report.torvik_games_persisted = *n;
                }
                let persist_err = persisted.as_ref().err().map(|e| e.to_string());
                let rebound_err = rebounds.as_ref().err().map(|e| e.to_string());
                if let Some(e) = &rebound_err {
                    warn!(season = self.season, error = %e, "Torvik rebound backfill failed");
                }
                if let Some(e) = &persist_err {
                    warn!(season = self.season, error = %e, "Torvik per-game persist failed; pit CamPom source not refreshed");
                }

                let (status, lines) =
                    classify_torvik_games_outcome(persist_err.as_deref(), rebound_err.as_deref());
                // Every failure this step saw goes in the ledger row, not just
                // the one that decided the status. `None` on a clean run.
                //
                // Caveat worth knowing before relying on it: when only the
                // rebound backfill failed the status stays `ok`, and both
                // operator surfaces that read this table filter on status —
                // `--prod-status` lists recent *failures*, `/api/health/ingest`
                // reports per-step freshness — so the text is reachable only by
                // querying `ingest_runs` directly. The degraded Slack line below
                // is the surface that actually carries it to a human; this is
                // the durable copy for someone digging later.
                let detail = (!lines.is_empty()).then(|| lines.join("; "));
                ledger
                    .record(
                        "torvik_games",
                        status,
                        (status == StepStatus::Ok).then_some(report.torvik_games_persisted as i64),
                        t0,
                        detail.as_deref(),
                    )
                    .await;
                failures.extend(lines);
            }
            // A 404 here means `{season}_all_advgames.json.gz` does not exist.
            // That is what a not-yet-published season looks like on this path —
            // but it is also what a file that MOVED looks like, and those want
            // opposite alarms. Corroborate rather than guess: only the run where
            // the player feed independently reported the season unpublished gets
            // to read this 404 as the same condition. A 404 on a season Bart is
            // publishing stays a served-critical failure, which is what a
            // renamed file should be.
            Err(e) if torvik_season_unpublished && crate::torvik::is_not_found(&e) => {
                let msg = e.to_string();
                warn!(season = self.season, error = %msg, "Torvik per-game file absent for an unpublished season; pit CamPom source holds last season's rows");
                ledger
                    .record(
                        "torvik_games",
                        StepStatus::SourceNotPublished,
                        None,
                        t0,
                        Some(&msg),
                    )
                    .await;
                source_warnings.push(format!(
                    "torvik_games: no per-game file for season {} yet",
                    self.season
                ));
            }
            Err(e) => {
                let msg = e.to_string();
                warn!(season = self.season, error = %msg, "Torvik game-stats fetch failed; pit CamPom source not refreshed");
                ledger
                    .record("torvik_games", StepStatus::Failed, None, t0, Some(&msg))
                    .await;
                failures.push(format!("torvik_games: {msg}"));
            }
        }

        // --- 7b. play-by-play (best-effort — feeds `compute_pbp_lineups`) ---
        // Date-scoped to the ingest window, so off-season (or any night with no
        // games in range) it short-circuits to a no-op with ZERO API calls
        // (`ingest_pbp_scoped` returns early on an empty game scope). Must run
        // BEFORE `compute_all`: its step-10 `compute_pbp_lineups` reads
        // `play_by_play` for the season and early-returns when prod holds none —
        // this is the step that makes prod produce `lineup_aggregates` /
        // `player_on_off` / `lineup_stints` itself instead of importing them from
        // a laptop. Best-effort: PBP feeds only display surfaces (duos/trios,
        // on-off, RAPM) and 3-of-60 trajectory features (which degrade to a
        // sentinel), so a fetch failure degrades the run rather than aborting the
        // served-critical chain. Uses the date-range path, never `gamecode`:
        // NatStat only honours the `range` filter on page 1, so a paginated
        // gamecode query silently runs away into the global season stream.
        //
        // Runs over `pbp_start_date`, not `start_date` — its own self-healed
        // window (issue #247). Equal to `start_date` on every healthy night;
        // wider only when a past `playbyplay` step failed on a night whose box
        // scores succeeded, which the box-score coverage scan cannot see.
        let t0 = Utc::now();
        match super::playbyplay::ingest_play_by_play_by_date_range(
            self.client,
            self.pool,
            self.season,
            &pbp_start_date,
            &end_date,
        )
        .await
        {
            Ok(pbp) => {
                report.pbp_rows = pbp.rows;
                pbp_step_ok = true;
                ledger
                    .record(
                        "playbyplay",
                        StepStatus::Ok,
                        Some(pbp.rows as i64),
                        t0,
                        None,
                    )
                    .await;
            }
            Err(e) => {
                let msg = e.to_string();
                warn!(season = self.season, error = %msg, "play-by-play refresh failed; PBP-derived surfaces (lineups/on-off/RAPM) may be stale");
                ledger
                    .record("playbyplay", StepStatus::Failed, None, t0, Some(&msg))
                    .await;
                failures.push(format!("playbyplay: {msg}"));
            }
        }

        // --- 7c. captured NatStat lineups object (best-effort) ---
        // Supplies EXACT 5-man membership where available; `compute_pbp_lineups`
        // prefers it over the weaker PBP-reconstructed stints, so a prod without
        // it would compute different, worse `lineup_aggregates`. Window-scoped
        // (same reason as PBP: keeps the sweep bounded to the night's games — a
        // full-season sweep would fire on the first prod run, whose
        // `natstat_lineup_games` ledger is empty). Fetch-limited as a runaway
        // backstop even within the window (e.g. a wide self-heal window).
        // Best-effort like PBP.
        //
        // Deliberately scoped to `start_date`, NOT the PBP heal's window.
        //
        // Riding the healed window looks right — the two feeds fail together,
        // and `compute_pbp_lineups` prefers this exact 5-man membership over the
        // PBP-reconstructed stints, so a healed date whose lineups were left
        // behind keeps the weaker source. That is a real gap. But this sweep is
        // oldest-first and truncates at the fetch limit below, so over a
        // week-wide window (300–600 uncaptured peak-season games) the cap is
        // spent on the oldest dates and never reaches the current night's — and
        // *those* games are unrecoverable, because tomorrow's window no longer
        // contains them and the PBP heal will not widen back to a date whose PBP
        // has since landed. Trading a degraded source on old dates for a missing
        // one on last night's games is the wrong trade, and the right fix needs
        // the sweep's ordering and cap reworked together.
        //
        // So the lineups hole stays open and stays known, as it was before this
        // issue. Tracked as the `lineups` follow-up to #247.
        const NIGHTLY_LINEUPS_FETCH_LIMIT: u64 = 500;
        let t0 = Utc::now();
        match super::lineups::ingest_lineups_for_season(
            self.client,
            self.pool,
            self.season,
            Some((&start_date, &end_date)),
            Some(NIGHTLY_LINEUPS_FETCH_LIMIT),
            false,
        )
        .await
        {
            Ok(l) => {
                report.lineups_fetched = l.games_fetched;
                ledger
                    .record(
                        "lineups",
                        StepStatus::Ok,
                        Some(l.games_fetched as i64),
                        t0,
                        None,
                    )
                    .await;
            }
            Err(e) => {
                let msg = e.to_string();
                warn!(season = self.season, error = %msg, "lineups capture failed; exact 5-man membership may be stale");
                ledger
                    .record("lineups", StepStatus::Failed, None, t0, Some(&msg))
                    .await;
                failures.push(format!("lineups: {msg}"));
            }
        }

        // --- 7d. 247 transfer portal (best-effort) ---
        // New in the 5-in-5 era. ROADMAP S5/P3 explicitly declined to schedule
        // this, on two premises that were true when written and are not now:
        //
        //   1. "Zero in-season churn — the portal is a ~30-day spring window."
        //      The NCAA's age-based eligibility rule (issue #220) opened a
        //      second window: 51 players entered the 2026 portal between
        //      2026-08-01 and 2026-08-19, 53 of the 56 that resolve to a cstat
        //      player being `Sr`-labelled. There is no reason to assume it
        //      closes at tipoff.
        //   2. "Can't be autonomous — TFS_247_JWT expires and needs manual
        //      recapture." `TfsClient::from_env_or_guest` mints a guest token
        //      off the public portal page per run. No credential, no expiry.
        //      (Since 2026-11-06 247's bot challenge stops that mint, so this
        //      refresh only runs with a `TFS_247_JWT` set: docs/247_api.md.)
        //
        // Best-effort on purpose: a 247 outage, or a page redesign that breaks
        // the guest-token regex, must not degrade a game-night box-score
        // refresh. It is also placed AFTER everything served-critical for the
        // same reason.
        //
        // Two class years, not one. The portal class feeding season S is S-1,
        // so in-season `self.season - 1` is the live one — but the November
        // season flip and the March opening of the next class both straddle
        // that boundary, and a single-year guess is wrong on one side of each.
        // This is the same boundary that turns into served-critical failures in
        // issue #248. Incremental mode short-circuits as soon as a page
        // predates our cursor, so a quiet night is a couple of requests per
        // year rather than the ~117 pages of a full sweep.
        for portal_year in [self.season - 1, self.season] {
            let t0 = Utc::now();
            let step = format!("transfers_{portal_year}");
            match crate::tfs::TfsClient::from_env_or_guest(portal_year).await {
                Ok(client) => {
                    match super::transfers::ingest_live(&client, self.pool, portal_year, true).await
                    {
                        Ok(rep) => {
                            ledger
                                .record(&step, StepStatus::Ok, Some(rep.upserts as i64), t0, None)
                                .await;
                        }
                        Err(e) => {
                            let msg = e.to_string();
                            warn!(season = self.season, portal_year, error = %msg,
                                  "247 transfers refresh failed; portal may be stale");
                            ledger
                                .record(&step, StepStatus::Failed, None, t0, Some(&msg))
                                .await;
                            failures.push(format!("{step}: {msg}"));
                        }
                    }
                }
                Err(e) => {
                    let msg = e.to_string();
                    warn!(season = self.season, portal_year, error = %msg,
                          "could not obtain a 247 token; skipping portal refresh");
                    ledger
                        .record(&step, StepStatus::Failed, None, t0, Some(&msg))
                        .await;
                    route_247_mint_failure(
                        &step,
                        &msg,
                        e.is_bot_challenge(),
                        &mut failures,
                        &mut source_warnings,
                    );
                }
            }
        }

        // Portal row → `players.id`; see `transfer_resolve_step`.
        transfer_resolve_step(self.pool, self.season, &ledger, &mut failures).await;

        // --- 7e. 247 recruit rankings + commits (best-effort) ---
        // Joins the nightly for the same reason 7d did: the feeds stopped
        // needing a hand-captured credential. `Recruit247Client::guest` mints a
        // guest token off a public page per run, so the composite rankings —
        // which used to require a subscriber cookie recaptured by hand from
        // DevTools every ~6 hours — are now schedulable.
        //
        // Unlike the portal there is no incremental mode: 247 re-ranks a class
        // continuously and publishes no per-row cursor, so each pass is a full
        // sweep of both feeds (~15 requests per class year at pageSize=100).
        // That is the cost of keeping `composite_rank` / `composite_rating`
        // current, and it is why this sits last, after everything served-
        // critical, and never fails the run.
        //
        // Two class years, like the portal, but shifted forward — see
        // `recruits::nightly_ingest_class_years` for why, and
        // `nightly_resolve_class_years` for why the resolution window below is
        // one year wider on the near side.
        //
        // The token is minted once and reused: it is not year-scoped, and the
        // page it comes from is the portal page for a class that reliably
        // exists — a far-future class year has no such page to mint from.
        let t_mint = Utc::now();
        let recruit_client = match crate::tfs_recruits::Recruit247Client::guest(self.season).await {
            Ok(c) => Some(c),
            Err(e) => {
                let msg = e.to_string();
                warn!(season = self.season, error = %msg,
                      "could not obtain a 247 token; skipping recruit refresh");
                let t0 = t_mint;
                ledger
                    .record("recruits", StepStatus::Failed, None, t0, Some(&msg))
                    .await;
                route_247_mint_failure(
                    "recruits",
                    &msg,
                    e.is_bot_challenge(),
                    &mut failures,
                    &mut source_warnings,
                );
                None
            }
        };

        if let Some(client) = recruit_client {
            for class_year in super::recruits::nightly_ingest_class_years(self.season) {
                // Composite rankings — the ranked universe, committed or not.
                let t0 = Utc::now();
                let step = format!("recruits_{class_year}");
                match super::recruits::ingest_live(
                    &client,
                    self.pool,
                    class_year,
                    &[crate::tfs_recruits::InstitutionGroup::HighSchool],
                    None,
                )
                .await
                {
                    Ok(rep) => {
                        ledger
                            .record(&step, StepStatus::Ok, Some(rep.upserts as i64), t0, None)
                            .await;
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        warn!(season = self.season, class_year, error = %msg,
                              "247 recruit rankings refresh failed; rankings may be stale");
                        ledger
                            .record(&step, StepStatus::Failed, None, t0, Some(&msg))
                            .await;
                        failures.push(format!("{step}: {msg}"));
                    }
                }

                // Commits feed — the unranked/international/JUCO commits the
                // rankings feed carries without ratings, and the only source of
                // height/weight/high_school on the JSON transport.
                let t0 = Utc::now();
                let step = format!("recruit_commits_{class_year}");
                match super::recruits::ingest_commits(&client, self.pool, class_year).await {
                    Ok(rep) => {
                        ledger
                            .record(&step, StepStatus::Ok, Some(rep.upserts as i64), t0, None)
                            .await;
                    }
                    // A class nobody has committed to yet is the expected state
                    // for `self.season + 1` early in its cycle, not a fault. The
                    // guard exists to catch a structural break on a class that
                    // *should* have commits, so record it and move on rather
                    // than warning every night for months.
                    Err(super::recruits::RecruitIngestError::EmptyCommitsFeed { .. }) => {
                        info!(
                            season = self.season,
                            class_year, "no commits yet for this class — skipping"
                        );
                        ledger
                            .record(
                                &step,
                                StepStatus::Skipped,
                                Some(0),
                                t0,
                                Some("no commits published for this class yet"),
                            )
                            .await;
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        warn!(season = self.season, class_year, error = %msg,
                              "247 commits refresh failed; commits may be stale");
                        ledger
                            .record(&step, StepStatus::Failed, None, t0, Some(&msg))
                            .await;
                        failures.push(format!("{step}: {msg}"));
                    }
                }
            }
        }

        // Resolution passes: `committed_school` text → `teams.id`, and recruit →
        // `players.id`. Pure DB work on rows already written — no 247 call — so
        // they run even when the token mint above failed.
        //
        // One year wider than the ingest window on the near side, and that year
        // is the point — see `recruits::nightly_resolve_class_years`.
        //
        // Recorded to the ledger like every other step, and a failure degrades
        // the run. `resolve_team_joins` is the ONLY writer of
        // `recruits.committed_team_id`, and the roster projection selects
        // `WHERE r.committed_team_id IS NOT NULL` — so a pass that fails takes
        // every recruit it would have resolved out of its team's projected
        // roster. A warn-only failure would report a clean night while doing
        // exactly the silent deletion the rest of this work exists to stop. The
        // next night re-runs the same class years, so a transient error
        // self-heals; the point of the ledger row is that a persistent one
        // cannot hide.
        //
        // One row for the whole loop rather than six: `rows` is the total
        // resolved across both passes and all three class years, which is the
        // number worth watching over time — a healthy window trends toward 0 as
        // the backlog drains, so a sudden 0 on a night that ingested rows is
        // the signal, not the count itself.
        let t0 = Utc::now();
        let mut resolved_total: i64 = 0;
        let mut resolve_err: Option<String> = None;
        for class_year in super::recruits::nightly_resolve_class_years(self.season) {
            match super::recruits::resolve_team_joins(self.pool, class_year).await {
                Ok(n) => resolved_total += n as i64,
                Err(e) => {
                    warn!(class_year, error = %e, "recruit team-join resolution failed");
                    resolve_err.get_or_insert_with(|| format!("team joins ({class_year}): {e}"));
                }
            }
            match super::recruits::resolve_player_joins(self.pool, class_year).await {
                Ok(n) => resolved_total += n as i64,
                Err(e) => {
                    warn!(class_year, error = %e, "recruit player-join resolution failed");
                    resolve_err.get_or_insert_with(|| format!("player joins ({class_year}): {e}"));
                }
            }
        }
        match &resolve_err {
            None => {
                ledger
                    .record(
                        "recruit_resolve",
                        StepStatus::Ok,
                        Some(resolved_total),
                        t0,
                        None,
                    )
                    .await;
            }
            Some(msg) => {
                ledger
                    .record(
                        "recruit_resolve",
                        StepStatus::Failed,
                        Some(resolved_total),
                        t0,
                        Some(msg),
                    )
                    .await;
                failures.push(format!("recruit_resolve: {msg}"));
            }
        }

        // Full-season schedule; see `schedule_refresh_step`. Before compute,
        // which rebuilds `schedules` from the games it adds.
        schedule_refresh_step(self.client, self.pool, self.season, &ledger, &mut failures).await;

        // TV networks and the missing tip times (#430); see `broadcasts_step`.
        // After the schedule refresh so tonight's newly listed games match.
        broadcasts_step(self.pool, &ledger).await;

        // The record panel's primary lines (#448); after the step that
        // matches games to their events.
        espn_lines_step(self.pool, &ledger).await;

        // CollegeBasketballData box scores, ESPN ids, play-by-play, and the
        // gap-fill of the box scores NatStat is missing
        // (docs/natstat_migration_plan.md §4.5 steps 3 and 4). Before compute,
        // which aggregates what the gap-fill writes and builds lineups from
        // the plays, and after `broadcasts_step`, which matches the games to the ESPN
        // events the ids map through. Bounded by a hard deadline and
        // best-effort throughout: a slow or down CBBD costs a ledger row,
        // never compute.
        let cbbd = cbbd_box_block(self.pool, &ledger).await;

        // --- served-critical: did the night have a box-score source? ---
        // The one row `/api/health/ingest` holds to the 36h rule for box scores
        // (#5 of the migration plan). NatStat's own rows above stay in the
        // ledger, and a failed one still makes this run DEGRADED; this row
        // says whether the site is nonetheless fresh.
        let t0 = Utc::now();
        let verdict = box_verdict(&natstat_box_failed, &cbbd);
        report.box_verdict = Some(verdict);
        let cbbd_note = cbbd.fill.as_ref().map(|f| {
            format!(
                "CBBD filled {} games ({} created, {} new players)",
                f.games_filled, f.games_created, f.players_created
            )
        });
        match verdict {
            BoxVerdict::NatStat => {
                ledger
                    .record_with_notes(
                        "box_scores",
                        StepStatus::Ok,
                        None,
                        t0,
                        None,
                        Some(&format!(
                            "NatStat{}",
                            cbbd_note.map(|n| format!("; {n}")).unwrap_or_default()
                        )),
                    )
                    .await;
            }
            BoxVerdict::Cbbd => {
                // How much of the night CBBD left without a box, so a green
                // `box_scores` cannot hide a fill that covered little (a
                // half-boxed NatStat night, ids not mapped in time).
                let unboxed = match cbbd.unboxed {
                    Some(n) => format!("; {n} CBBD-final games of the last two days still unboxed"),
                    None => String::new(),
                };
                let note = format!(
                    "from CBBD: NatStat {} failed; {}{unboxed}",
                    natstat_box_failed.join(", "),
                    cbbd_note.unwrap_or_default()
                );
                warn!(season = self.season, "{note}");
                ledger
                    .record_with_notes("box_scores", StepStatus::Ok, None, t0, None, Some(&note))
                    .await;
                source_warnings.push(format!("box scores {note}"));
            }
            BoxVerdict::NoSource => {
                let msg = format!(
                    "NO box-score source this run: NatStat {} failed, and CBBD did not supply \
                     the night ({})",
                    natstat_box_failed.join(", "),
                    cbbd.shadow_err
                        .as_deref()
                        .unwrap_or("the gap-fill did not run to the end")
                );
                warn!(season = self.season, "{msg}");
                ledger
                    .record("box_scores", StepStatus::Failed, None, t0, Some(&msg))
                    .await;
                failures.push(msg);
            }
        }

        // NatStat-vs-CBBD parity over the last few days, stored for the
        // migration's acceptance window (docs/natstat_migration_plan.md §5).
        // After the gap-fill, whose rows it leaves out of the comparison.
        // Local tables only, bounded, and never degrades the run.
        let parity_line = crate::source_parity::nightly_step(self.pool, &ledger).await;

        // --- 8. compute (load-bearing — recomputes every derived metric) ---
        if run_compute {
            let t0 = Utc::now();
            match compute_all(
                self.pool,
                self.season,
                crate::should_infer_newcomers(self.season),
            )
            .await
            {
                Ok(c) => {
                    ledger
                        .record("compute", StepStatus::Ok, None, t0, None)
                        .await;
                    report.compute = Some(c);
                }
                Err(e) => {
                    let msg = e.to_string();
                    ledger
                        .record("compute", StepStatus::Failed, None, t0, Some(&msg))
                        .await;
                    notify::post_slack(notify::SlackChannel::Cron, &format!(
                        ":rotating_light: cstat nightly ABORTED (season {}, run {}) — step `compute` failed: {msg}",
                        self.season,
                        ledger.run_id()
                    ))
                    .await;
                    notify::ping_heartbeat(false).await;
                    return Err(NatStatError::Database(e));
                }
            }
        }

        // --- 8b. forecast-season projections (best-effort) ---
        // Materializes `player_season_projection` + `team_preseason_projection`
        // for the upcoming season. Added because the three surfaces that show
        // next season's roster disagreed whenever the portal moved: the transfer
        // board reads `transfers` directly and the Future team page runs
        // `roster_projection` live at request time, so both saw a commit the
        // moment the nightly refreshed 247 — while `/players?season=N+1` is a
        // thin read over a table only `compute-projections` writes, a command
        // that ran on a laptop and reached prod by sync. Jaxon Kohler committed
        // to BYU, appeared on two of the three pages, and was absent from the
        // third: at the last materialization he was `Entered` with no
        // destination, and `roster_projection` only adds a transfer to a team's
        // arrivals once a destination resolves, so no row existed for him at
        // all. Every portal commit re-opened that gap until someone
        // re-materialized by hand.
        //
        // Runs AFTER `compute_all` (it reads the derived stats that step
        // rewrites) and after the 247 refreshes (transfers and recruits are its
        // arrival inputs), and before the invariant/row-count gates so they see
        // the fresh rows.
        //
        // Normally only the forecast season, `self.season + 1`. `run` is
        // delete-then-insert per season, so passing a wider range would rewrite
        // settled seasons nightly for no gain — and the current season's
        // preseason projection is a preseason artifact that should stop moving
        // once games are played (it is what the predict blend decays away
        // from).
        //
        // **Plus the current season when it has no anchor at all** (#382).
        // That reasoning above is right once the row exists; it does not cover
        // the row never having been written. `current_natstat_season()` rolls
        // over on Nov 1, so from that night this step targets `self.season + 1`
        // and never writes `self.season` again. If NatStat's own rollover
        // lands after Nov 1 — the gap #245 says "could be short", and the date
        // is theirs — then the season about to be played never got an anchor
        // while it was the forecast season, and nothing automated ever writes
        // one. The only repair was a hand-run `compute-projections` during the
        // busiest week of the year.
        //
        // That anchor is not a nicety: `/api/predict`'s preseason-only regime
        // (#387) 404s every matchup without it, and since #394 the site's
        // LANDING PAGE is the projected board it feeds.
        //
        // Fill-if-missing rather than always-write is the whole design. It is
        // a no-op on every ordinary night, it preserves the "stops moving once
        // games are played" property the paragraph above protects, and it
        // makes the gap self-heal on the next nightly instead of depending on
        // someone remembering a runbook.
        //
        // Best-effort, like every other non-served-critical step: this is the
        // first thing in the nightly that needs the ONNX models, so an
        // unreadable model directory must degrade the run rather than abort a
        // game-night box-score refresh. `MODEL_DIR` still does not need setting
        // on the cron service — the Dockerfile copies the artifacts to
        // `/app/training/models` and the image's WORKDIR is `/app`, so the
        // repo-relative default resolves. What changed is that the nightly now
        // loads models at all, which the deploy doc's env table used to deny.
        if run_compute {
            let t0 = Utc::now();
            let step = "projections";
            let forecast_year = self.season + 1;
            let mut years = vec![forecast_year];
            if !crate::compute_projections::has_projection(self.pool, self.season).await {
                // Oldest first, so a log or ledger note reads chronologically.
                years.insert(0, self.season);
                warn!(
                    season = self.season,
                    "current season has no preseason projection; backfilling it alongside \
                     the forecast season"
                );
            }
            let model_dir = crate::model_dir_from_env();
            let model_path = std::path::Path::new(&model_dir);
            match cstat_core::inference::Predictor::load(model_path) {
                Ok(predictor) => {
                    match crate::compute_projections::run(self.pool, &predictor, model_path, &years)
                        .await
                    {
                        Ok(()) => {
                            let covered = years
                                .iter()
                                .map(|y| y.to_string())
                                .collect::<Vec<_>>()
                                .join(", ");
                            info!(
                                season = self.season,
                                covered = %covered,
                                "materialized projections"
                            );
                            // The seasons go in the ledger's notes, not just
                            // the tracing log: a backfill is the one outcome
                            // of this step that differs from every other
                            // night, Railway rotates the logs, and the ledger
                            // is what survives to answer "when did 2027's
                            // anchor actually get written".
                            ledger
                                .record_with_notes(
                                    step,
                                    StepStatus::Ok,
                                    None,
                                    t0,
                                    None,
                                    Some(&format!("materialized {covered}")),
                                )
                                .await;
                            report.projections_years = years.clone();
                        }
                        Err(e) => {
                            let msg = e.to_string();
                            warn!(season = self.season, ?years, error = %msg,
                                  "projection materialization failed; the projected-players \
                                   page may be stale");
                            ledger
                                .record(step, StepStatus::Failed, None, t0, Some(&msg))
                                .await;
                            failures.push(format!("{step}: {msg}"));
                        }
                    }

                    // --- AdjO / AdjD halves of the current anchor (#451) ---
                    // A no-op except on the first night after migration 065:
                    // the block above leaves an existing current-season anchor
                    // alone, so nothing else would ever fill them. Writes the
                    // two half columns only. Best-effort: without them the
                    // rating prior keeps its even split, which is coarser, not
                    // wrong, and tomorrow's compute reads what lands tonight.
                    if crate::compute_projections::needs_halves(self.pool, self.season).await {
                        let t0 = Utc::now();
                        let step = "projection_halves";
                        match crate::compute_projections::fill_missing_halves(
                            self.pool,
                            &predictor,
                            self.season,
                        )
                        .await
                        {
                            Ok(n) => {
                                info!(season = self.season, rows = n, "filled projection halves");
                                ledger
                                    .record(step, StepStatus::Ok, Some(n as i64), t0, None)
                                    .await;
                            }
                            Err(e) => {
                                let msg = e.to_string();
                                warn!(season = self.season, error = %msg,
                                      "projection halves fill failed; the prior stays evenly split");
                                ledger
                                    .record(step, StepStatus::Failed, None, t0, Some(&msg))
                                    .await;
                            }
                        }
                    }

                    // --- completed-game projections (#266) ---
                    // Re-materializes the CURRENT season's played games, which
                    // `team_detail` reads instead of running the model per game
                    // per page view. Deliberately after `compute_all`: the pit
                    // feature vector's non-CamPom channels come from the
                    // season-aggregate tables compute rewrites, so sweeping
                    // first would persist yesterday's inputs.
                    //
                    // The whole season, not just tonight's games, and that is
                    // not waste: those same season aggregates move every night,
                    // so November's projections drift too. Sweeping by cutoff
                    // date makes the full pass ~150 point-in-time rebuilds
                    // rather than one per game.
                    //
                    // Best-effort. A failure leaves the previous sweep's rows
                    // serving and sends the uncovered games back to the live
                    // projection path — slower, not wrong — so it must not
                    // degrade a game-night box-score refresh.
                    let t0 = Utc::now();
                    let step = "game_projections";
                    // The season being played is not in the game models'
                    // training data, so this is the served models, as before;
                    // the router only matters if a retrain ever covers it (#468).
                    let swept = match cstat_core::heldout::ModelRouter::load(model_path) {
                        Ok(router) => {
                            crate::game_projections::run(
                                self.pool,
                                &predictor,
                                &router,
                                &[self.season],
                            )
                            .await
                        }
                        Err(e) => Err(anyhow::anyhow!(e)),
                    };
                    match swept {
                        Ok(r) => {
                            info!(
                                season = self.season,
                                written = r.written,
                                dates = r.dates,
                                skipped = r.skipped,
                                pruned = r.pruned,
                                "materialized completed-game projections"
                            );
                            ledger
                                .record(step, StepStatus::Ok, Some(r.written as i64), t0, None)
                                .await;
                            report.game_projections = Some(r.written);
                            report.game_projection_fetch_failures = r.fetch_failures;
                        }
                        Err(e) => {
                            let msg = e.to_string();
                            warn!(season = self.season, error = %msg,
                                  "completed-game projection sweep failed; team pages fall back \
                                   to projecting their schedules live");
                            ledger
                                .record(step, StepStatus::Failed, None, t0, Some(&msg))
                                .await;
                            failures.push(format!("{step}: {msg}"));
                        }
                    }

                    // --- upcoming-game projections (#429) ---
                    // The Schedule tab reads one row per upcoming game rather
                    // than running the model for a whole day's slate per page
                    // view. After `compute_all` for the same reason as the
                    // sweep above, and after the sweep so that games it just
                    // covered are pruned from this table. Best-effort on the
                    // same terms: a failure leaves last night's rows serving.
                    let t0 = Utc::now();
                    let step = "upcoming_projections";
                    match crate::game_projections::run_upcoming_season(
                        self.pool,
                        &predictor,
                        self.season,
                        crate::today_utc(),
                    )
                    .await
                    {
                        Ok(r) => {
                            ledger
                                .record(step, StepStatus::Ok, Some(r.written as i64), t0, None)
                                .await;
                            report.upcoming_projections = Some(r.written);
                        }
                        Err(e) => {
                            let msg = e.to_string();
                            warn!(season = self.season, error = %msg,
                                  "upcoming-game projection sweep failed; the schedule serves \
                                   the previous night's rows");
                            ledger
                                .record(step, StepStatus::Failed, None, t0, Some(&msg))
                                .await;
                            failures.push(format!("{step}: {msg}"));
                        }
                    }
                }
                Err(e) => {
                    let msg = format!("failed to load models from {model_dir}: {e}");
                    warn!(season = self.season, error = %msg,
                          "cannot materialize projections without the ONNX models");
                    // Both model-dependent steps share this one load, so both
                    // record a failure. Recording only `projections` would
                    // leave `game_projections` absent from the ledger, which
                    // reads as "not attempted" rather than "could not run" —
                    // and the freshness view would have nothing to show for a
                    // night that silently stopped refreshing the team pages.
                    for step in ["projections", "game_projections", "upcoming_projections"] {
                        ledger
                            .record(step, StepStatus::Failed, None, t0, Some(&msg))
                            .await;
                        failures.push(format!("{step}: {msg}"));
                    }
                }
            }

            // --- frozen pregame record (migration 063) ---
            // Copies every untipped game's projection into
            // `pregame_projections`, the record the Schedule tab's prediction
            // stats grade. After the upcoming sweep so it copies tonight's
            // rows, but outside the model-load branch: if the models failed to
            // load, last night's upcoming rows are still what the page shows
            // before these games tip, so they are still the record. A missed
            // freeze cannot be made up later, which is why it is its own step.
            let t0 = Utc::now();
            let step = "pregame_freeze";
            let now_eastern = match crate::simulated_today() {
                Some(d) => d.and_hms_opt(0, 0, 0).expect("midnight is valid"),
                None => crate::eastern_datetime(Utc::now()),
            };
            match crate::game_projections::freeze_pregame(self.pool, self.season, now_eastern).await
            {
                Ok(r) => {
                    ledger
                        .record(
                            step,
                            StepStatus::Ok,
                            Some((r.model + r.preseason) as i64),
                            t0,
                            None,
                        )
                        .await;
                }
                Err(e) => {
                    let msg = e.to_string();
                    warn!(season = self.season, error = %msg,
                          "pregame freeze failed; games tipping before the next run go \
                           ungraded");
                    ledger
                        .record(step, StepStatus::Failed, None, t0, Some(&msg))
                        .await;
                    failures.push(format!("{step}: {msg}"));
                }
            }

            // --- pooled RAPM (best-effort, display only) ---
            // Refits the season being played into `player_rapm` from the
            // `lineup_stints` `compute_all` just rebuilt, with the two prior
            // seasons from `rapm_stint_history` while prod has no play-by-play
            // for them (`cstat_core::rapm`). Until this step existed the
            // number was a laptop fit pushed by hand and went stale between
            // pushes (docs/tipoff_self_sufficiency_plan.md B6).
            //
            // A warning, not a failure: RAPM feeds no model and no other
            // step, and a failed fit leaves the previous night's rows
            // serving. The one failure with an action attached is a window
            // season missing from the history table, and the message names it.
            let t0 = Utc::now();
            match cstat_core::rapm::refresh_season(self.pool, self.season, false).await {
                Ok(r) => {
                    ledger
                        .record("rapm", StepStatus::Ok, Some(r.rows.len() as i64), t0, None)
                        .await;
                }
                Err(e) => {
                    let msg = e.to_string();
                    warn!(season = self.season, error = %msg,
                          "RAPM refit failed; player pages keep the previous fit");
                    ledger
                        .record("rapm", StepStatus::Failed, None, t0, Some(&msg))
                        .await;
                    source_warnings.push(format!("rapm: {msg}"));
                }
            }
        }

        // --- 9. post-compute invariant gates (M5 quality gates) ---
        // Structural "did compute do its job" checks against the just-written
        // derived tables (`cstat_core::invariants` — the same set the `simulate`
        // harness runs per window). `Error`-severity violations mean the pipeline
        // produced something wrong from the data it had, so they go into
        // `failures` and fire the DEGRADED Slack summary; `Warning`s are source-
        // data holes the pipeline faithfully reflects (see `Severity` docs) and
        // only log. This never hard-aborts: the served-critical chain already
        // completed above, so a gate failure alerts rather than kills the run.
        // Gated on a compute having actually run (the checks assume fresh
        // derived tables).
        // Warning-severity findings, rendered as one compact `check count` line
        // for the run summary. Until this existed they reached only the tracing
        // log, which meant a `Warning` check was invisible to anyone not tailing
        // Railway — and so a new one could not do the job it was added for.
        // Carries the samples, not just the count. A line reading
        // `pbp_date_coverage_gap 1` tells the operator a PBP hole exists but not
        // which date, so the backfill still needs a psql session — and the PBP
        // heal's shortfall message explicitly relies on this line naming the
        // dates. `InvariantViolation` already caps its samples, and they are
        // trimmed again here so a standing multi-violation check (e.g. #232's
        // 22) stays one readable line. Deliberately does NOT degrade the run — a
        // warning is a source-data hole the pipeline faithfully reflects.
        let mut invariant_warnings: Option<String> = None;
        if report.compute.is_some() {
            let t0 = Utc::now();
            match invariants::check_season(self.pool, self.season).await {
                Ok(violations) => {
                    let mut errors = 0i64;
                    let mut warnings: Vec<String> = Vec::new();
                    for v in &violations {
                        match v.severity {
                            Severity::Error => {
                                errors += 1;
                                warn!(season = self.season, "INVARIANT VIOLATED — {v}");
                            }
                            Severity::Warning => {
                                info!(season = self.season, "invariant warning — {v}");
                                // Up to 3 of the (already capped) samples, so
                                // the reader gets the actual dates/ids to act on
                                // without the line running away.
                                const SLACK_SAMPLES: usize = 3;
                                let shown: Vec<&str> = v
                                    .samples
                                    .iter()
                                    .take(SLACK_SAMPLES)
                                    .map(String::as_str)
                                    .collect();
                                let unshown = v.count - shown.len() as i64;
                                warnings.push(if shown.is_empty() {
                                    format!("{} {}", v.check, v.count)
                                } else if unshown > 0 {
                                    format!(
                                        "{} {} ({}, +{unshown})",
                                        v.check,
                                        v.count,
                                        shown.join(", ")
                                    )
                                } else {
                                    format!("{} {} ({})", v.check, v.count, shown.join(", "))
                                });
                            }
                        }
                    }
                    if !warnings.is_empty() {
                        invariant_warnings = Some(warnings.join(" · "));
                    }
                    if errors > 0 {
                        let summary = violations
                            .iter()
                            .filter(|v| v.severity == Severity::Error)
                            .map(|v| v.to_string())
                            .collect::<Vec<_>>()
                            .join("; ");
                        ledger
                            .record(
                                "invariants",
                                StepStatus::Failed,
                                Some(errors),
                                t0,
                                Some(&summary),
                            )
                            .await;
                        failures.push(format!(
                            "invariant gate: {errors} error-severity violation(s) — {summary}"
                        ));
                    } else {
                        ledger
                            .record("invariants", StepStatus::Ok, Some(0), t0, None)
                            .await;
                    }
                }
                Err(e) => {
                    // The gate query itself failed to run — surface it as degraded
                    // (a check that can't execute is worth an alert) without
                    // aborting the otherwise-complete run.
                    let msg = e.to_string();
                    warn!(season = self.season, error = %msg, "invariant gate query failed to run");
                    ledger
                        .record("invariants", StepStatus::Failed, None, t0, Some(&msg))
                        .await;
                    failures.push(format!("invariant gate failed to run: {msg}"));
                }
            }
        }

        // --- 10. row-count sanity vs the prior run (M5a) ---
        // Snapshot the season-scoped row count of every served table, persist it
        // under this run's id, and compare against the most recent prior run's
        // snapshot. In-season these tables only ever grow or hold flat, so a
        // material shrink (see `detect_count_regressions`) means a feed handed us
        // a truncated payload or compute wiped rows it shouldn't have — degraded,
        // not fatal (the served-critical chain already completed). Gated on a
        // compute having run, so the counts reflect freshly-written derived
        // tables. The first-ever snapshotting run has no prior and simply records
        // the baseline.
        if report.compute.is_some() {
            let t0 = Utc::now();
            let current = ledger.snapshot_counts().await;
            let prior = ledger.prior_run_table_counts().await;
            let regressions = detect_count_regressions(&prior, &current);
            if regressions.is_empty() {
                // Clean → these counts become the next run's baseline.
                ledger.persist_counts(&current).await;
                ledger
                    .record(
                        "row_counts",
                        StepStatus::Ok,
                        Some(current.len() as i64),
                        t0,
                        None,
                    )
                    .await;
            } else {
                // Deliberately do NOT persist a regressed snapshot: it would
                // become the baseline, the next run would compare corrupt to
                // corrupt, see no drop, and post the green SUCCESS summary over
                // a still-broken table. Keeping the last-known-good baseline
                // makes the gate re-fire every night until the counts recover.
                let summary = regressions.join("; ");
                warn!(
                    season = self.season,
                    "row-count regression vs prior run — {summary}"
                );
                ledger
                    .record(
                        "row_counts",
                        StepStatus::Failed,
                        Some(regressions.len() as i64),
                        t0,
                        Some(&summary),
                    )
                    .await;
                failures.push(format!("row-count regression vs prior run: {summary}"));
            }
        }

        // --- NatStat v4→v3 fallback visibility (M3 1.4) ---
        // The client silently downgrades to the v3 host on a persistent v4
        // timeout/5xx (it only logs a warning). A downgrade means v4 was failing
        // for this whole run — surface it as a ledger row + degraded line so a
        // prolonged v4 outage is visible instead of masked by the v3 serve.
        if self.client.used_v3_fallback() {
            let t0 = Utc::now();
            warn!(
                season = self.season,
                "NatStat v4 host fell back to v3 during this run — v4 may be down"
            );
            ledger
                .record(
                    "natstat_v4",
                    StepStatus::Failed,
                    None,
                    t0,
                    Some("v4 host persistently failed — fell back to v3 for the remainder of the run"),
                )
                .await;
            failures.push("natstat v4→v3 fallback (v4 host was failing)".to_string());
        }

        // --- Rate-budget headroom (2.5) ---
        // The token bucket refills mid-run (~budget/3600 per sec), so `consumed`
        // (before − after) UNDER-reports actual calls on a long run — refill
        // masks them. The operationally meaningful number is the *remaining*
        // headroom: if the bucket is draining faster than it refills it trends
        // toward 0 and the next calls block on the limiter. So we warn on either
        // signal — a big visible drawdown OR low absolute headroom — and log
        // both, with `remaining` as the one to watch.
        let tokens_after = self.client.rate_limit_remaining().await;
        let consumed = tokens_before.saturating_sub(tokens_after);
        let pct_used = if budget > 0 {
            (consumed as f64 / budget as f64) * 100.0
        } else {
            0.0
        };
        let pct_remaining = if budget > 0 {
            (tokens_after as f64 / budget as f64) * 100.0
        } else {
            100.0
        };
        if pct_used >= 80.0 || pct_remaining <= 20.0 {
            warn!(
                season = self.season,
                consumed,
                remaining = tokens_after,
                budget,
                pct_used = format!("{pct_used:.0}%"),
                pct_remaining = format!("{pct_remaining:.0}%"),
                "nightly rate-budget headroom low"
            );
            failures.push(format!(
                "rate budget low: ~{consumed} consumed, {tokens_after}/{budget} remaining ({pct_remaining:.0}%)"
            ));
        } else {
            info!(
                season = self.season,
                consumed,
                remaining = tokens_after,
                budget,
                pct_used = format!("{pct_used:.0}%"),
                pct_remaining = format!("{pct_remaining:.0}%"),
                "nightly rate-budget headroom"
            );
        }

        // --- In-season empty-ingest sanity check ---
        // A run where the load-bearing `games`/`player_perfs`/`team_perfs` steps
        // all succeeded (no hard-fail abort above) but returned *zero* rows is
        // fine in the off-season — but during the core season it means the box-
        // score feed silently handed us an empty result on a night that had
        // games. That's the "OK run, actually broken" case the per-step failure
        // handling can't catch (an empty success is still a success), so we flag
        // it as degraded. Heuristic: gated to the core-season window on the run's
        // end date (see `is_core_season_date`) to avoid firing on legitimate
        // off-season quiet nights. A schedule-aware version (cross-check against
        // the NatStat schedule for the window) is a possible follow-up.
        // Only when NatStat's steps succeeded: a failed step also leaves its
        // count at zero, and is already its own line.
        let empty_box = natstat_box_failed.is_empty()
            && report.ingest.games == 0
            && report.ingest.player_performances == 0
            && report.ingest.team_performances == 0;
        if empty_box && is_core_season_date(&end_date) {
            warn!(
                season = self.season,
                start_date = start_date.as_str(),
                end_date = end_date.as_str(),
                "in-season nightly ingested zero box scores — feed may be empty/broken"
            );
            failures.push(format!(
                "empty box-score ingest for {start_date}..{end_date} during the season \
                 (0 games / 0 player perfs / 0 team perfs) — feed may be silently empty"
            ));
        }

        // --- In-season empty-PBP check (issue #247) ---
        // The total-loss case, and the one blind spot `pbp_date_coverage_gap`
        // structurally cannot cover: that invariant no-ops when the season holds
        // no PBP *at all* (it has nothing to measure a share against, and firing
        // on every date would drown the replay harnesses). But a season that
        // never receives any PBP is precisely the worst outcome — and it is
        // silent end to end. `ingest_pbp_scoped` returns `Ok` with zero rows
        // when a page yields no in-scope plays, so the step records `ok`, the
        // coverage scan sees the window covered and reports no gap, and
        // `pbp_present_but_lineups_empty` is itself gated on PBP being present.
        // The season would serve empty `lineup_aggregates` / `player_on_off` /
        // `lineup_stints` — blank duos/trios, on-off and RAPM, and the three
        // on/off trajectory features pinned to their sentinel — under a green
        // summary every night.
        //
        // Three gates, each closing a false-fire path:
        //
        // - **`player_performances`, not `games`.** `ingest_games_by_date_range`
        //   upserts *scheduled* rows too, so a games count says only that the
        //   schedule exists, not that anything was played. Keying on it would
        //   guarantee a false alarm on the season's most-watched nights: the
        //   09:30 UTC cron on Final Four Saturday runs Apr 3..Apr 4, where Apr 3
        //   has no games and Apr 4's semifinals are scheduled but untipped —
        //   games > 0, zero plays, and `is_core_season_date` true. Statlines
        //   exist only for games actually played, which is the evidence this
        //   check needs. (The sibling `empty_box` check above keys off perfs for
        //   the same reason.)
        //
        // - **The step must have succeeded.** `report.pbp_rows` stays 0 when
        //   the step errors, so without this the run would post a second issue
        //   line diagnosing a silently-empty feed right beneath the recorded
        //   HTTP error — two issues for one fault, the second contradicting the
        //   first and pointing at the wrong signal.
        //
        // - **Core-season only, and not under a simulated clock.** `simulate`
        //   seeds no PBP fixtures by design and replays in-season windows, so
        //   this would fire on every window of every replay. A *leftover*
        //   `CSTAT_SIMULATED_DATE` on prod would silence this check, but that
        //   condition is separately and loudly degraded by its own guard above,
        //   so it cannot hide quietly.
        //
        // - **The SEASON holds no PBP, not just this run's window.** Keying on
        //   the run's own row count gave the check zero settle slack, which
        //   contradicts the two-day `PBP_SETTLE_DAYS` that exists precisely
        //   because the feed can publish a night behind its box scores: with a
        //   one-night lag the window legitimately yields nothing and the run
        //   would post DEGRADED every night while nothing was wrong. The
        //   condition this alert is actually for is total loss, so ask that.
        //
        // - **The season must have had time to produce PBP.** Asking the season
        //   instead of the window buys settle slack everywhere except the one
        //   place the two are the same thing: opening week, where the season IS
        //   the window. On the run after opening night the season has no PBP
        //   because nothing in it has settled yet, and the check would announce a
        //   total feed loss on the loudest night of the year. So require that the
        //   season holds at least one *settled* game date still missing PBP —
        //   with `season_has_any_pbp` already false, that is exactly "a date old
        //   enough to judge exists", and it is empty until the settle window has
        //   passed. Read through the same shared definition the alert and the
        //   heal use, so it cannot drift from either.
        if report.pbp_rows == 0
            && pbp_step_ok
            && report.ingest.player_performances > 0
            && is_core_season_date(&end_date)
            && crate::simulated_today().is_none()
            && !cstat_core::invariants::season_has_any_pbp(self.pool, self.season)
                .await
                .unwrap_or(true)
            && !cstat_core::invariants::pbp_deficient_dates(self.pool, self.season, None)
                .await
                .unwrap_or_default()
                .is_empty()
        {
            warn!(
                season = self.season,
                start_date = pbp_start_date.as_str(),
                end_date = end_date.as_str(),
                perfs = report.ingest.player_performances,
                "in-season nightly ingested zero play-by-play rows and the season holds none at all"
            );
            failures.push(format!(
                "the {season} season holds NO play-by-play at all, and this in-season run \
                 ({perfs} player statlines, 0 play rows, step reported success) added none — \
                 the PBP feed may be silently empty, which nothing else detects while there is \
                 no PBP to measure against (`pbp_date_coverage_gap` needs some)",
                season = self.season,
                perfs = report.ingest.player_performances,
            ));
        }

        // --- Ledger self-check ---
        // Deliberately the LAST thing before the run summary, so it counts every
        // `ledger.record` call in the run no matter where a future step is added
        // — positioning it next to the final `record` would silently under-count
        // the moment someone appended one below it.
        //
        // Ledger writes are fail-soft so an audit failure can't abort a healthy
        // ingest — but "one write blipped" and "every write has failed for days"
        // are the same silence, and only the second matters. Surfacing the count
        // degrades the Slack summary without touching control flow.
        //
        // Not hypothetical: a rewound `ingest_runs_id_seq` (issue #186, second
        // occurrence) made every INSERT a duplicate-key violation for three
        // nights in July 2026 while each run reported OK. Everything downstream
        // that reads the ledger — the 36h staleness route, the M5b coverage
        // scan, and `sync_to_prod.sh`'s full-sync guard — silently inverted:
        // the guard in particular reads a dark ledger as "prod is idle" and so
        // UNBLOCKS the destructive full sync that causes this in the first place.
        let ledger_write_failures = ledger.write_failures();
        if ledger_write_failures > 0 {
            warn!(
                season = self.season,
                failures = ledger_write_failures,
                "ingest_runs ledger writes FAILED — audit trail incomplete; check \
                 ingest_runs_id_seq vs max(id) (./scripts/sync_to_prod.sh --prod-status)"
            );
            failures.push(format!(
                "ingest_runs ledger: {ledger_write_failures} step write(s) FAILED — \
                 audit trail incomplete (health/self-heal/sync-guard all read it)"
            ));
        }

        // A NatStat account refusal (a suspension, a rejected key) fails every
        // NatStat step the same way after the first, and each would be its own
        // issue line. One line says it, with the steps it cost.
        if let Some((code, message)) = self.client.account_refusal() {
            failures = collapse_natstat_refusal(failures, &code, &message);
        }

        // --- Run-completion notification (2.4) ---
        // Hard-fail steps already alerted-and-aborted above. A run that reaches
        // here either completed clean (success heartbeat) or completed with a
        // best-effort feed down (degraded warning). The success ping doubles as
        // a "the cron fired and finished" heartbeat.
        // A self-heal widened the window this run — surface it in whichever
        // summary posts (a healed run is still a SUCCESS: it recovered the gap).
        let heal_line: String = [
            heal_note.as_deref(),
            box_heal_note.as_deref(),
            pbp_heal_note.as_deref(),
            pbp_heal_shortfall.as_deref(),
        ]
        .into_iter()
        .flatten()
        .map(|n| format!("\n_:arrows_counterclockwise: {n}_"))
        .collect();
        // Warning-severity invariants, on BOTH summaries: a degraded run is
        // exactly when you also want to know which standing holes are open, and
        // a healthy run is where a *new* hole (a lost `playbyplay` night) has to
        // announce itself, since nothing else about that run looks wrong.
        //
        // `source_warnings` (#248) shares the line: both are "true, worth
        // knowing, not actionable tonight". Source warnings lead, because an
        // unpublished feed explains the numbers above it — a reader seeing
        // CamPom flat needs that sentence before the invariant list, not after.
        // `box_score_skips` (#202) shares it too, and belongs at the front:
        // rows the ingest dropped explain a thin night before any downstream
        // check does, and unlike the other two it names a loss that is OURS.
        // It rides the warnings line rather than `failures` for the reason
        // #232 taught — a channel that is red on a routine condition stops
        // being read — but it can only be routine if it is rare, so the
        // *benign* skip class (a non-D1 side we do not carry) is counted into
        // the ledger note and deliberately kept off this line.
        let warn_line = {
            let mut parts = box_score_skips.clone();
            parts.extend(source_warnings.clone());
            parts.extend(invariant_warnings.clone());
            if parts.is_empty() {
                String::new()
            } else {
                format!("\n_:mag: warnings: {}_", parts.join(" · "))
            }
        };
        // Which dates this run actually covered, and how long it took. Both were
        // log-only, and both are the first thing you want when reading a summary
        // cold — "0 games" means something completely different over an
        // off-season night than over a healed 9-day window.
        // On a PBP heal night the PBP step reached further back than the box
        // scores, so a single range would understate what the run covered.
        // Shown only on a heal night — on every ordinary night the two windows
        // are identical and a second copy of the same range is noise.
        let elapsed_secs = (Utc::now() - run_started).num_seconds().max(0);
        let pbp_range = if pbp_start_date == start_date {
            String::new()
        } else {
            format!("   ·   *PBP:*  {pbp_start_date} → {end_date}")
        };
        let window_line = format!(
            "*Window:*  {start_date} → {end_date}{pbp_range}   ·   *Took:*  {mins}m{secs:02}s",
            mins = elapsed_secs / 60,
            secs = elapsed_secs % 60,
        );
        // Repairs are rare and individually notable (a swapped game, a phantom
        // roster, a misidentified same-name player), so they are omitted
        // entirely on the overwhelmingly common night when all four are zero
        // rather than printed as a row of zeroes nobody reads.
        let repair_line = match &report.compute {
            Some(c)
                if c.corrected_swapped_games
                    + c.repaired_phantom_swaps
                    + c.reattached_misidentified
                    + c.deduplicated_players
                    > 0 =>
            {
                format!(
                    "\n*Repairs:*  {} swapped · {} phantom · {} misidentified · {} deduped",
                    c.corrected_swapped_games,
                    c.repaired_phantom_swaps,
                    c.reattached_misidentified,
                    c.deduplicated_players,
                )
            }
            _ => String::new(),
        };
        let torvik_line = match &report.torvik {
            Some(t) => format!(
                "*Torvik:*  {} season · {} per-game",
                t.upserted, report.torvik_games_persisted
            ),
            // "skipped" is what an operator reads as "we chose not to", which is
            // the wrong story for the November flip and sends them looking for a
            // config mistake. Say what actually happened (#248).
            None if torvik_season_unpublished => format!(
                "*Torvik:*  season {} not published upstream yet",
                self.season
            ),
            None => "*Torvik:*  skipped".to_string(),
        };
        // "Compute: ok" told you only that the step returned. These four counts
        // are the load-bearing derived products — player rows, the AdjEM solve,
        // CamPom, archetypes — so a step that silently computed over nothing
        // (the shape of every stale-input bug this pipeline has had) reads as a
        // row of zeroes instead of as "ok".
        let compute_str = match &report.compute {
            Some(c) => format!(
                "{} player-seasons · {} AdjEM · {} CamPom · {} archetypes",
                c.player_season_stats, c.adjusted_efficiency, c.campom, c.archetypes
            ),
            None => "skipped".to_string(),
        };
        // Shared by BOTH summaries. Originally only the SUCCESS post carried it,
        // which meant any single degraded line — including one from a
        // best-effort enrichment like the Torvik rebound backfill — replaced the
        // whole picture with a bare issue list, throwing away exactly the counts
        // that make a silently-empty run visible. A degraded run is when you
        // want the numbers most.
        // CBBD's part of the night, on the box-score line whenever it wrote
        // anything or had to stand in for NatStat.
        let cbbd_line = match &cbbd.fill {
            Some(f) if f.games_filled + f.scores_set > 0 || verdict != BoxVerdict::NatStat => {
                format!(
                    "   ·   *CBBD:*  {} games filled ({} created, {} new players) · {} finals set",
                    f.games_filled, f.games_created, f.players_created, f.scores_set
                )
            }
            None if verdict != BoxVerdict::NatStat => "   ·   *CBBD:*  did not run".to_string(),
            _ => String::new(),
        };
        let stat_block = format!(
            "{window_line}\n\
             *Box scores:*  {games} games · {pp} player perfs · {tp} team perfs{cbbd_line}{parity}\n\
             *Feeds:*  {elo} ELO · {fc} forecasts\n\
             {torvik_line}\n\
             *PBP/lineups:*  {pbp} play rows · {lu} lineup games\n\
             *Compute:*  {compute_str}{repair_line}\n\
             *Projections:*  {projections_line}   ·   *Game projections:*  {game_proj_line}   ·   *Upcoming:*  {upcoming_line}\n\
             *Rate budget:*  {remaining}/{budget}",
            games = report.ingest.games,
            pp = report.ingest.player_performances,
            tp = report.ingest.team_performances,
            elo = report.ingest.elo_ratings,
            fc = report.ingest.game_forecasts,
            pbp = report.pbp_rows,
            lu = report.lineups_fetched,
            parity = parity_line
                .as_deref()
                .map(|l| format!("\n{l}"))
                .unwrap_or_default(),
            // `None` covers both the skipped (`--no-compute`) and failed cases;
            // a failure additionally lands in the issue list, so the summary
            // never reports a stale projection table as if it were fresh.
            projections_line = if report.projections_years.is_empty() {
                "not run".to_string()
            } else {
                format!("{} materialized", join_years(&report.projections_years))
            },
            // A zero here is the interesting case, not a boring one: it means
            // the sweep ran and produced nothing, which on a night with played
            // games is a stale-input bug and sends every team page back to
            // projecting its schedule live.
            game_proj_line = match report.game_projections {
                // The failure count rides along ONLY when non-zero: a sweep
                // that covered less than it should is invisible otherwise —
                // it keeps the previous night's rows, so the row-count gate
                // sees no drop and the team pages keep rendering.
                Some(n) if report.game_projection_fetch_failures > 0 => format!(
                    "{n} games, {} fetches FAILED",
                    report.game_projection_fetch_failures
                ),
                Some(n) => format!("{n} games"),
                None => "not run".to_string(),
            },
            upcoming_line = match report.upcoming_projections {
                Some(n) => format!("{n} games"),
                None => "not run".to_string(),
            },
            remaining = tokens_after,
        );
        if failures.is_empty() {
            notify::post_slack(
                notify::SlackChannel::Cron,
                &format!(
                    ":white_check_mark: *Nightly ingest OK* — season {season}\n\
                     {stat_block}{heal_line}{warn_line}\n\
                     _run {run_id}_",
                    season = self.season,
                    run_id = ledger.run_id(),
                ),
            )
            .await;
        } else {
            let issues = failures
                .iter()
                .map(|f| format!("•  {f}"))
                .collect::<Vec<_>>()
                .join("\n");
            // Egress IP on every degraded alert, not just Torvik ones: it is one
            // short string, and for the whole class of IP-scoped refusals it is
            // the difference between reading the alert and digging through
            // Railway logs. Omitted from the SUCCESS alert, where it is noise.
            let egress_line = match &egress_ip {
                Some(ip) => format!("\n_egress IP {ip}_"),
                None => String::new(),
            };
            notify::post_slack(
                notify::SlackChannel::Cron,
                &format!(
                    ":warning: *Nightly ingest DEGRADED* — season {season}\n\
                     {stat_block}\n\
                     Completed with {n} issue(s):\n\
                     {issues}{heal_line}{warn_line}{egress_line}\n\
                     _run {run_id}_",
                    season = self.season,
                    n = failures.len(),
                    run_id = ledger.run_id(),
                ),
            )
            .await;
        }

        // --- Edge cache coherence (2.7) ---
        // After a successful compute the served tables changed; purge the edge
        // so fresh rankings/predictions land immediately instead of waiting out
        // the 5-min TTL. No-op unless CF_* env is configured. Fail-soft.
        if report.compute.is_some() {
            notify::purge_edge_cache().await;
        }

        // --- Dead-man's-switch heartbeat ---
        // Reaching here means the served-critical chain (games/perfs/compute)
        // completed — the run did its core job — so this is a SUCCESS ping even
        // when `failures` is non-empty (a best-effort feed degraded, or the
        // advisory empty-box heuristic tripped; those are visible in
        // #cron-job-alerts and must not page the dead-man's-switch). The `/fail`
        // ping is reserved for the hard-abort paths above, which page the monitor
        // immediately instead of waiting out its grace period. So the external
        // monitor pages on exactly two things: a run that never pinged (never
        // ran), or a run that pinged `/fail` (aborted). No-op unless HEARTBEAT_URL
        // is set. Fail-soft.
        //
        // The one exception since the NatStat box steps stopped aborting the
        // run: a night with no box-score source at all (NatStat failed and
        // CBBD did not stand in) did not do the run's core job, and pings
        // `/fail` exactly as the abort it replaced did.
        notify::ping_heartbeat(verdict != BoxVerdict::NoSource).await;

        info!(
            season = self.season,
            run_id = %ledger.run_id(),
            degraded = !failures.is_empty(),
            "nightly ingestion complete"
        );

        Ok(report)
    }

    /// Ingest everything needed for a single team: roster (player metadata),
    /// team details (TCR/ELO/W-L), per-player box scores, and per-team box
    /// scores. Lives on `SeasonIngester` (rather than the bin) so the same
    /// orchestration is reachable from tests and from any other caller.
    pub async fn ingest_team(&self, team_code: &str) -> Result<TeamReport, NatStatError> {
        let code = team_code.to_uppercase();
        info!(season = self.season, code = %code, "ingesting full team data");

        let roster =
            super::players::ingest_team_roster(self.client, self.pool, self.season, &code).await?;

        let team_details = match team_id_by_code_and_season(self.pool, Some(&code), self.season)
            .await?
        {
            Some(team_id) => {
                super::teams::ingest_single_team_details(
                    self.client,
                    self.pool,
                    self.season,
                    &team_id,
                    &code,
                )
                .await?
            }
            None => {
                warn!(season = self.season, code = %code, "team not in DB; skipping team details");
                false
            }
        };

        let player_performances = super::games::ingest_player_performances_by_team(
            self.client,
            self.pool,
            self.season,
            &code,
        )
        .await?
        .written;

        let team_performances =
            super::games::ingest_team_performances(self.client, self.pool, self.season, &code)
                .await?
                .written;

        Ok(TeamReport {
            code,
            roster,
            team_details,
            player_performances,
            team_performances,
        })
    }
}

/// Summary of an ingestion run.
#[derive(Debug, Default)]
pub struct IngestReport {
    pub teams: u64,
    pub games: u64,
    pub player_performances: u64,
    pub team_details: u64,
    pub team_performances: u64,
    pub elo_ratings: u64,
    pub game_forecasts: u64,
}

impl std::fmt::Display for IngestReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Ingested: {} teams, {} games, {} player perfs, {} team details, {} team perfs, {} ELO ratings, {} game forecasts",
            self.teams,
            self.games,
            self.player_performances,
            self.team_details,
            self.team_performances,
            self.elo_ratings,
            self.game_forecasts
        )
    }
}

#[derive(Debug, Default)]
pub struct TorvikReport {
    pub upserted: u64,
    pub matched: u64,
}

/// Aggregate report from `bootstrap_season`.
#[derive(Debug)]
pub struct BootstrapReport {
    pub ingest: IngestReport,
    pub torvik: Option<TorvikReport>,
    pub compute: Option<ComputeReport>,
}

impl std::fmt::Display for BootstrapReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "{}", self.ingest)?;
        if let Some(t) = &self.torvik {
            writeln!(
                f,
                "Torvik: {} upserted, {} matched to cstat players",
                t.upserted, t.matched
            )?;
        }
        if let Some(c) = &self.compute {
            writeln!(f, "{c}")?;
        }
        Ok(())
    }
}

/// Aggregate report for the `update` command — incremental ingest plus an
/// optional compute pass.
#[derive(Debug)]
pub struct UpdateReport {
    pub ingest: IngestReport,
    pub compute: Option<ComputeReport>,
}

impl std::fmt::Display for UpdateReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "{}", self.ingest)?;
        if let Some(c) = &self.compute {
            writeln!(f, "{c}")?;
        }
        Ok(())
    }
}

/// Aggregate report for the `nightly` command — the full served-critical
/// refresh (box scores + forecasts + Torvik) plus the compute pass.
/// `[2028] -> "2028"`, `[2027, 2028] -> "2027 and 2028"`. Shared by the Slack
/// line and the Display impl so the two cannot describe the same run
/// differently.
/// The nightly's one line about 247's bot challenge, however many steps it hit.
const BOT_CHALLENGE_WARNING: &str = "247 bot challenge: no guest token, so portal and recruit \
     data is going stale (docs/247_api.md). Needs a working route before the portal opens in spring";

/// File a failed 247 token mint under the right channel.
///
/// A bot challenge goes to the warnings line, once: it fails every run, the
/// next run cannot clear it, and a red post each night is how a real failure
/// gets skimmed. Every other mint failure stays a degraded `failures` entry.
/// Either way the caller has already recorded the step as failed in the ledger.
fn route_247_mint_failure(
    step: &str,
    msg: &str,
    bot_challenge: bool,
    failures: &mut Vec<String>,
    source_warnings: &mut Vec<String>,
) {
    if !bot_challenge {
        failures.push(format!("{step}: {msg}"));
    } else if !source_warnings.iter().any(|w| w == BOT_CHALLENGE_WARNING) {
        source_warnings.push(BOT_CHALLENGE_WARNING.to_string());
    }
}

fn join_years(years: &[i32]) -> String {
    match years {
        [] => String::new(),
        [y] => y.to_string(),
        [rest @ .., last] => format!(
            "{} and {last}",
            rest.iter()
                .map(|y| y.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

#[derive(Debug)]
pub struct NightlyReport {
    pub ingest: IngestReport,
    /// `None` when the Torvik season-stats refresh failed (served CamPom may
    /// be stale until the next successful run).
    pub torvik: Option<TorvikReport>,
    pub torvik_games_persisted: u64,
    pub torvik_rebounds_updated: u64,
    /// Play-by-play rows ingested this run (0 off-season / no games in window).
    pub pbp_rows: u64,
    /// Games whose NatStat lineups object was captured this run.
    pub lineups_fetched: u64,
    pub compute: Option<ComputeReport>,
    /// The forecast season whose projections this run materialized, or `None`
    /// when the step was skipped (`--no-compute`) or failed.
    /// Seasons this run materialized preseason projections for. Normally the
    /// one forecast season; two when the current season's anchor was missing
    /// and got backfilled (#382), which is the case the summary has to make
    /// visible rather than rendering as an ordinary night. Empty when the
    /// step was skipped or failed.
    pub projections_years: Vec<i32>,
    /// Completed-game projection rows written this run, or `None` when the
    /// sweep was skipped (`--no-compute`) or failed.
    pub game_projections: Option<usize>,
    /// Per-team feature fetches the sweep could not complete. Surfaced in the
    /// run summary rather than left to the tracing log: this pipeline has
    /// already lost three nights to a `warn!` nobody was tailing (#186), and
    /// the sweep's own failure mode is quiet by construction — it keeps the
    /// previous rows, so neither the row-count gate nor the page notices.
    pub game_projection_fetch_failures: usize,
    /// Upcoming-game projection rows written this run (#429), or `None` when
    /// the sweep was skipped or failed.
    pub upcoming_projections: Option<usize>,
    /// The NatStat box-score steps that failed this run (`games`,
    /// `player_perfs`, `team_perfs`), with their errors. They no longer abort
    /// the run, so a caller that needs NatStat itself to have worked (the
    /// `simulate` harness, whose fixtures are NatStat's) reads them here.
    pub natstat_box_failures: Vec<String>,
    /// Where the night's box scores came from.
    pub box_verdict: Option<BoxVerdict>,
    /// Grouping id for this run's rows in the `ingest_runs` ledger.
    pub run_id: Uuid,
}

impl std::fmt::Display for NightlyReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "Nightly run {}", self.run_id)?;
        // Only the fields nightly actually refreshes — `teams`/`team_details`
        // are intentionally not part of this path (see `nightly` docs), so
        // listing them as "0" would misleadingly read as a no-op.
        writeln!(
            f,
            "Ingested: {} games, {} player perfs, {} team perfs, {} ELO ratings, {} game forecasts",
            self.ingest.games,
            self.ingest.player_performances,
            self.ingest.team_performances,
            self.ingest.elo_ratings,
            self.ingest.game_forecasts,
        )?;
        match self.box_verdict {
            Some(BoxVerdict::NatStat) | None => {}
            Some(BoxVerdict::Cbbd) => writeln!(
                f,
                "Box scores: from CBBD — NatStat failed ({})",
                self.natstat_box_failures.join("; ")
            )?,
            Some(BoxVerdict::NoSource) => writeln!(
                f,
                "Box scores: NO SOURCE — NatStat failed ({}) and CBBD did not supply the night",
                self.natstat_box_failures.join("; ")
            )?,
        }
        match &self.torvik {
            Some(t) => writeln!(
                f,
                "Torvik: {} upserted, {} matched; {} per-game rows, {} rebound rows",
                t.upserted, t.matched, self.torvik_games_persisted, self.torvik_rebounds_updated
            )?,
            None => writeln!(
                f,
                "Torvik: refresh FAILED — served CamPom may be stale (see ingest_runs)"
            )?,
        }
        writeln!(
            f,
            "PBP/lineups: {} play-by-play rows, {} lineup games captured",
            self.pbp_rows, self.lineups_fetched
        )?;
        if self.projections_years.is_empty() {
            writeln!(f, "Projections: not run")?;
        } else {
            writeln!(
                f,
                "Projections: {} materialized",
                join_years(&self.projections_years)
            )?;
        }
        match self.game_projections {
            Some(n) => {
                write!(f, "Game projections: {n} completed games materialized")?;
                if self.game_projection_fetch_failures > 0 {
                    write!(
                        f,
                        " ({} team feature fetches FAILED)",
                        self.game_projection_fetch_failures
                    )?;
                }
                writeln!(f)?;
            }
            None => writeln!(f, "Game projections: not run")?,
        }
        match self.upcoming_projections {
            Some(n) => writeln!(f, "Upcoming projections: {n} games materialized")?,
            None => writeln!(f, "Upcoming projections: not run")?,
        }
        if let Some(c) = &self.compute {
            writeln!(f, "{c}")?;
        }
        Ok(())
    }
}

/// Per-team report from `ingest_team`.
#[derive(Debug)]
pub struct TeamReport {
    pub code: String,
    pub roster: u64,
    pub team_details: bool,
    pub player_performances: u64,
    pub team_performances: u64,
}

impl std::fmt::Display for TeamReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(
            f,
            "{}: {} roster, team details {}, {} player perfs, {} team perfs",
            self.code,
            self.roster,
            if self.team_details { "OK" } else { "skipped" },
            self.player_performances,
            self.team_performances,
        )
    }
}

/// The nightly's `transfer_resolve` step: link portal rows to `players.id` for
/// both portal years the nightly refreshes, and record one ledger row.
///
/// The `transfers` CLI has always run this after an ingest; the nightly did
/// not, so every move it picked up landed with `cstat_player_id` NULL, and the
/// roster projection skips a transfer it cannot place, falling the player back
/// to his source team (Trey Kaufman-Renn projected at Purdue for a week after
/// committing to Kansas). Same shape as `recruit_resolve` and for the same
/// reason: no 247 call, so it runs even when the refresh failed, and it is the
/// only writer of the column the projection selects on, so a failure degrades
/// the run (a `failures` entry) rather than logging a warning.
///
/// A free function rather than inline in `nightly` so a test can drive the
/// exact code the nightly runs without a NatStat client.
pub async fn transfer_resolve_step(
    pool: &PgPool,
    season: i32,
    ledger: &RunLedger<'_>,
    failures: &mut Vec<String>,
) {
    let t0 = Utc::now();
    let mut resolved_total: i64 = 0;
    let mut resolve_err: Option<String> = None;
    for portal_year in [season - 1, season] {
        match super::transfers::resolve_cstat_joins(pool, portal_year).await {
            Ok(n) => resolved_total += n as i64,
            Err(e) => {
                warn!(portal_year, error = %e, "transfer player-join resolution failed");
                resolve_err.get_or_insert_with(|| format!("player joins ({portal_year}): {e}"));
            }
        }
    }
    let status = if resolve_err.is_some() {
        StepStatus::Failed
    } else {
        StepStatus::Ok
    };
    ledger
        .record(
            "transfer_resolve",
            status,
            Some(resolved_total),
            t0,
            resolve_err.as_deref(),
        )
        .await;
    if let Some(msg) = resolve_err {
        failures.push(format!("transfer_resolve: {msg}"));
    }
}

/// The Schedule tab's second source (#430): outlets for each game, and a time
/// for the games the primary feed lists as TBA, over today..+14 days Eastern.
///
/// Records a ledger row either way, with the unmatched-game count in its notes,
/// but never degrades the run: it feeds two display columns, from a source we
/// do not control, and an outage leaves last night's rows serving.
/// Refresh `espn_game_lines` for last night and today. Best-effort, like
/// `broadcasts`: a failure leaves the record panel on `game_lines`.
pub async fn espn_lines_step(pool: &PgPool, ledger: &RunLedger<'_>) {
    let today = crate::today_eastern();
    let from = today - chrono::Duration::days(1);
    espn_lines_window_step(pool, ledger, "espn_lines", from, today, None).await;
}

/// [`espn_lines_step`] under any step name and window, for the hourly refresh;
/// `untipped_at` is [`crate::espn_lines::run`]'s.
pub async fn espn_lines_window_step(
    pool: &PgPool,
    ledger: &RunLedger<'_>,
    step: &str,
    from: NaiveDate,
    to: NaiveDate,
    untipped_at: Option<chrono::NaiveDateTime>,
) {
    let t0 = Utc::now();
    // Live requests a replay does not serve from fixtures; see `broadcasts_step`.
    if crate::simulated_today().is_some() {
        ledger
            .record(step, StepStatus::Skipped, None, t0, Some("simulated clock"))
            .await;
        return;
    }
    match crate::espn_lines::run(pool, from, to, untipped_at).await {
        // Refused: recorded so the hourly and social jobs back off.
        Ok(r) if r.refused => {
            let msg = format!(
                "{}; stopped after it, {} of {} games written",
                crate::espn::REFUSED,
                r.written,
                r.games
            );
            warn!(step, error = %msg, "lines refresh refused; continuing");
            ledger
                .record(
                    step,
                    StepStatus::Failed,
                    Some(r.written as i64),
                    t0,
                    Some(&msg),
                )
                .await;
        }
        // Every fetch failing is an outage, not a quiet night.
        Ok(r) if r.written == 0 && r.failed > 0 => {
            let msg = format!("all {} fetches failed", r.failed);
            warn!(step, error = %msg, "lines refresh failed; continuing");
            ledger
                .record(step, StepStatus::Failed, Some(0), t0, Some(&msg))
                .await;
        }
        Ok(r) => {
            ledger
                .record(step, StepStatus::Ok, Some(r.written as i64), t0, None)
                .await;
        }
        Err(e) => {
            let msg = e.to_string();
            warn!(step, error = %msg, "lines refresh failed; continuing");
            ledger
                .record(step, StepStatus::Failed, None, t0, Some(&msg))
                .await;
        }
    }
}

/// How many days back the nightly's CBBD shadow window reaches. Two, so a box
/// score CBBD posts a day late still lands, and `source-parity` can tell a late
/// game from a missing one. Re-fetching a day costs no extra calls: the range
/// endpoints take the whole window in one call each.
pub const CBBD_SHADOW_DAYS: i64 = 2;

/// Copy the last [`CBBD_SHADOW_DAYS`] Eastern days' games and box scores from
/// CollegeBasketballData into the `cbbd_*` shadow tables (three calls; the
/// play coverage is [`cbbd_plays_step`]). Best-effort and never
/// served-critical: the site reads them only through what [`gap_fill_step`]
/// writes. Skipped when `CBBD_API_KEY` is unset. Returns why the copy did not
/// land, when it did not.
pub async fn cbbd_shadow_step(pool: &PgPool, ledger: &RunLedger<'_>) -> Result<(), String> {
    let t0 = Utc::now();
    if crate::simulated_today().is_some() {
        ledger
            .record(
                "cbbd_shadow",
                StepStatus::Skipped,
                None,
                t0,
                Some("simulated clock"),
            )
            .await;
        return Err("simulated clock".into());
    }
    let Some(client) = crate::cbbd::CbbdClient::from_env(pool.clone()) else {
        ledger
            .record(
                "cbbd_shadow",
                StepStatus::Skipped,
                None,
                t0,
                Some("CBBD_API_KEY unset"),
            )
            .await;
        return Err("CBBD_API_KEY unset".into());
    };
    let to = crate::today_eastern() - chrono::Duration::days(1);
    let from = to - chrono::Duration::days(CBBD_SHADOW_DAYS - 1);
    // Plays are read by `cbbd_plays_step`, which writes the same coverage
    // rows from the same calls: fetching them here too would double the
    // nightly's largest calls against the monthly quota.
    match crate::cbbd_shadow::run(pool, &client, from, to, false).await {
        Ok(r) => {
            let notes = format!(
                "{} games ({} final), {} team rows, {} player rows, {} calls left this month",
                r.games,
                r.finals,
                r.team_rows,
                r.player_rows,
                r.calls_remaining
                    .map_or_else(|| "unknown".to_string(), |n| n.to_string()),
            );
            ledger
                .record_with_notes(
                    "cbbd_shadow",
                    StepStatus::Ok,
                    Some((r.team_rows + r.player_rows) as i64),
                    t0,
                    None,
                    Some(&notes),
                )
                .await;
            Ok(())
        }
        Err(e) => {
            let msg = e.to_string();
            warn!(error = %msg, "CBBD shadow ingest failed; continuing");
            ledger
                .record("cbbd_shadow", StepStatus::Failed, None, t0, Some(&msg))
                .await;
            Err(msg)
        }
    }
}

/// The whole CBBD block's budget inside the nightly, shared by the shadow box
/// scores, the ESPN ids and the play-by-play. They normally take about a
/// minute together (the plays are ~60 MB a UTC day); each call may wait 180 s
/// on a timeout and retry twice, so without a bound a slow CBBD would hold
/// compute for most of half an hour. Past the deadline the step running is
/// abandoned (a ledger row), the ones after it are skipped, and the gap-fill
/// runs on whatever the shadow tables already hold. A play-by-play cut off
/// here keeps the days it finished: each is its own transaction.
pub const CBBD_FETCH_DEADLINE: std::time::Duration = std::time::Duration::from_secs(360);

/// The gap-fill's own bound. It reads and writes local tables only (a few
/// batched statements), so this is a guard against a stalled database, not a
/// budget it is expected to use.
pub const GAP_FILL_DEADLINE: std::time::Duration = std::time::Duration::from_secs(120);

/// The CBBD schedule refresh's bound: a handful of `/games` calls that
/// normally take seconds, and one transaction of local writes.
pub const CBBD_SCHEDULE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(180);

/// How many days back the nightly's gap-fill reaches: longer than the shadow
/// window, so a game skipped one night (a player not yet mapped) is retried
/// from the shadow rows already stored. It reads local tables only, so the
/// width costs no CBBD call.
pub const GAP_FILL_DAYS: i64 = 7;

/// What the CBBD block supplied, for the nightly's `box_scores` verdict
/// ([`box_verdict`]).
#[derive(Debug, Default)]
pub struct CbbdBlockOutcome {
    /// Why tonight's shadow copy of CBBD's box scores did not land (no key, a
    /// refused key, a CBBD outage, the deadline), when it did not.
    pub shadow_err: Option<String>,
    /// The gap-fill's report, when it ran to the end.
    pub fill: Option<crate::gap_fill::GapFillReport>,
    /// Games of ours in the shadow window that CBBD lists final and that
    /// still have no player box rows after the fill, when counted. On a night
    /// CBBD stands in for NatStat these are the games the night left without
    /// a box: skips the fill reported (a player it would not create), games
    /// with no ESPN id yet, or games NatStat half-boxed (team rows but no
    /// player rows), which the fill leaves alone.
    pub unboxed: Option<i64>,
}

impl CbbdBlockOutcome {
    /// Whether CBBD supplied tonight's box scores: a fresh shadow copy, and a
    /// gap-fill that wrote from it.
    pub fn supplied(&self) -> bool {
        self.shadow_err.is_none() && self.fill.is_some()
    }
}

/// Where a nightly's box scores came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoxVerdict {
    /// NatStat's three box steps all succeeded (CBBD may have filled games
    /// NatStat did not have, as on any night).
    NatStat,
    /// A NatStat box step failed, and CBBD supplied the night instead.
    Cbbd,
    /// A NatStat box step failed and CBBD did not supply the night either: no
    /// box scores are fresh.
    NoSource,
}

/// The served-critical `box_scores` verdict from the NatStat box steps that
/// failed and what the CBBD block did. `box_scores` is what
/// `/api/health/ingest` holds to the 36-hour rule, so a NatStat outage CBBD
/// covers keeps the site healthy (the run still posts DEGRADED for the NatStat
/// steps), and a night with neither source goes stale.
pub fn box_verdict(natstat_failed: &[&str], cbbd: &CbbdBlockOutcome) -> BoxVerdict {
    if natstat_failed.is_empty() {
        BoxVerdict::NatStat
    } else if cbbd.supplied() {
        BoxVerdict::Cbbd
    } else {
        BoxVerdict::NoSource
    }
}

/// The CBBD steps that must land before compute: the shadow box scores, the
/// ESPN ids, the play-by-play (which `compute_pbp_lineups` reads, and which
/// joins through those ids), then the gap-fill (docs/natstat_migration_plan.md
/// §4.5 steps 3 to 5). The three fetching steps share [`CBBD_FETCH_DEADLINE`];
/// the gap-fill always runs after them, under [`GAP_FILL_DEADLINE`], because
/// the shadow rows from earlier nights can still fill a game when tonight's
/// fetch fails.
pub async fn cbbd_box_block(pool: &PgPool, ledger: &RunLedger<'_>) -> CbbdBlockOutcome {
    let mut out = CbbdBlockOutcome::default();
    let deadline = tokio::time::Instant::now() + CBBD_FETCH_DEADLINE;
    let shadow = within_deadline(
        ledger,
        "cbbd_shadow",
        deadline,
        cbbd_shadow_step(pool, ledger),
    )
    .await;
    let shadow_done = shadow.is_some();
    out.shadow_err = match shadow {
        Some(Ok(())) => None,
        Some(Err(why)) => Some(why),
        None => Some(format!(
            "abandoned at the {}s CBBD deadline",
            CBBD_FETCH_DEADLINE.as_secs()
        )),
    };
    let ids_done = shadow_done
        && within_deadline(ledger, "espn_ids", deadline, espn_ids_step(pool, ledger))
            .await
            .is_some();
    if ids_done {
        within_deadline(
            ledger,
            "cbbd_plays",
            deadline,
            cbbd_plays_step(pool, ledger),
        )
        .await;
    } else {
        for step in ["espn_ids", "cbbd_plays"]
            .into_iter()
            .skip(usize::from(shadow_done))
        {
            ledger
                .record(
                    step,
                    StepStatus::Skipped,
                    None,
                    Utc::now(),
                    Some("CBBD deadline spent by an earlier step"),
                )
                .await;
        }
    }
    let t0 = Utc::now();
    match tokio::time::timeout(GAP_FILL_DEADLINE, gap_fill_step(pool, ledger)).await {
        Ok(fill) => out.fill = fill,
        Err(_) => {
            let msg = format!("abandoned after {}s", GAP_FILL_DEADLINE.as_secs());
            warn!("gap_fill {msg}; continuing to compute");
            ledger
                .record("gap_fill", StepStatus::Failed, None, t0, Some(&msg))
                .await;
        }
    }
    // The schedule after the box scores: it is not what compute is waiting
    // for, and it runs under its own bound rather than the fetch deadline, so
    // a slow `/games` costs the schedule a night, never the box scores.
    let t0 = Utc::now();
    if tokio::time::timeout(CBBD_SCHEDULE_DEADLINE, cbbd_schedule_step(pool, ledger))
        .await
        .is_err()
    {
        let msg = format!("abandoned after {}s", CBBD_SCHEDULE_DEADLINE.as_secs());
        warn!("cbbd_schedule {msg}; continuing to compute");
        ledger
            .record("cbbd_schedule", StepStatus::Failed, None, t0, Some(&msg))
            .await;
    }
    if crate::simulated_today().is_none() {
        let to = crate::today_eastern() - chrono::Duration::days(1);
        let from = to - chrono::Duration::days(CBBD_SHADOW_DAYS - 1);
        out.unboxed = sqlx::query_scalar(
            "SELECT count(*) FROM games g \
             JOIN cbbd_games c ON c.espn_event_id = g.espn_id AND c.status = 'final' \
             WHERE g.game_date BETWEEN $1 AND $2 \
               AND NOT EXISTS (SELECT 1 FROM player_game_stats p WHERE p.game_id = g.id)",
        )
        .bind(from)
        .bind(to)
        .fetch_one(pool)
        .await
        .map_err(|e| warn!(error = %e, "could not count unboxed CBBD finals"))
        .ok();
    }
    out
}

/// Run one step of [`cbbd_box_block`] until `deadline`. A step cut off there
/// never wrote its own ledger row, so this writes a failed one. Dropping the
/// step mid-write rolls back its open transaction. Returns the step's result,
/// or `None` when it was cut off.
async fn within_deadline<T>(
    ledger: &RunLedger<'_>,
    step: &str,
    deadline: tokio::time::Instant,
    run: impl std::future::Future<Output = T>,
) -> Option<T> {
    let t0 = Utc::now();
    if let Ok(done) = tokio::time::timeout_at(deadline, run).await {
        return Some(done);
    }
    let msg = format!(
        "abandoned at the {}s CBBD deadline",
        CBBD_FETCH_DEADLINE.as_secs()
    );
    warn!(step, "{msg}; continuing to compute");
    ledger
        .record(step, StepStatus::Failed, None, t0, Some(&msg))
        .await;
    None
}

/// Refresh the season's unplayed games from CBBD (`cstat-ingest
/// cbbd-schedule`, #521): create the games NatStat has not listed, move or
/// prune the ones this created, correct NatStat's wrong dates, report other
/// date disagreements, and remove excluded games, so a NatStat outage does
/// not freeze the schedule.
/// Best-effort and never served-critical: a failure is a ledger row, and the
/// schedule stays as it was. Skipped without `CBBD_API_KEY`.
pub async fn cbbd_schedule_step(pool: &PgPool, ledger: &RunLedger<'_>) {
    let t0 = Utc::now();
    if crate::simulated_today().is_some() {
        ledger
            .record(
                "cbbd_schedule",
                StepStatus::Skipped,
                None,
                t0,
                Some("simulated clock"),
            )
            .await;
        return;
    }
    let Some(client) = crate::cbbd::CbbdClient::from_env(pool.clone()) else {
        ledger
            .record(
                "cbbd_schedule",
                StepStatus::Skipped,
                None,
                t0,
                Some("CBBD_API_KEY unset"),
            )
            .await;
        return;
    };
    let season = crate::current_natstat_season();
    match crate::cbbd_schedule::run(pool, &client, season, crate::today_eastern(), false).await {
        Ok(r) => {
            ledger
                .record_with_notes(
                    "cbbd_schedule",
                    StepStatus::Ok,
                    Some(r.written() as i64),
                    t0,
                    None,
                    Some(&r.notes()),
                )
                .await;
        }
        Err(e) => {
            let msg = format!("{e:#}");
            warn!(error = %msg, "CBBD schedule refresh failed; continuing");
            ledger
                .record("cbbd_schedule", StepStatus::Failed, None, t0, Some(&msg))
                .await;
        }
    }
}

/// Fill the box scores NatStat is missing, and the final scores it left
/// stuck, from the CBBD shadow tables over the last [`GAP_FILL_DAYS`] Eastern
/// days (`cstat-ingest gap-fill`), creating the games and players NatStat
/// never listed. Local tables only. A failure is a ledger row, and the games
/// stay as NatStat left them. Returns the report when the fill ran.
pub async fn gap_fill_step(
    pool: &PgPool,
    ledger: &RunLedger<'_>,
) -> Option<crate::gap_fill::GapFillReport> {
    let t0 = Utc::now();
    if crate::simulated_today().is_some() {
        ledger
            .record(
                "gap_fill",
                StepStatus::Skipped,
                None,
                t0,
                Some("simulated clock"),
            )
            .await;
        return None;
    }
    let to = crate::today_eastern() - chrono::Duration::days(1);
    let from = to - chrono::Duration::days(GAP_FILL_DAYS - 1);
    match crate::gap_fill::run(pool, from, to, false).await {
        Ok(r) => {
            ledger
                .record_with_notes(
                    "gap_fill",
                    StepStatus::Ok,
                    Some(r.written() as i64),
                    t0,
                    None,
                    Some(&r.notes()),
                )
                .await;
            if r.players_created > 0 {
                torvik_relink_step(pool, ledger).await;
            }
            Some(r)
        }
        Err(e) => {
            let msg = format!("{e:#}");
            warn!(error = %msg, "CBBD gap-fill failed; continuing");
            ledger
                .record("gap_fill", StepStatus::Failed, None, t0, Some(&msg))
                .await;
            None
        }
    }
}

/// Link the current season's stored Torvik rows that have no player yet
/// (`cstat-ingest torvik-relink`), after a gap-fill that created players: the
/// night's Torvik step ran before they existed, and a created transfer's
/// Torvik row is what links his earlier seasons (`torvik_pid`). Best-effort,
/// never served-critical; the next night's Torvik step would make the same
/// links.
pub async fn torvik_relink_step(pool: &PgPool, ledger: &RunLedger<'_>) {
    let t0 = Utc::now();
    let season = crate::current_natstat_season();
    match crate::ingest::torvik::relink_stored_rows(pool, season).await {
        Ok(r) => {
            ledger
                .record_with_notes(
                    "torvik_relink",
                    StepStatus::Ok,
                    Some(r.linked as i64),
                    t0,
                    None,
                    Some(&format!(
                        "{} unlinked rows, {} linked, {} matched a player already held",
                        r.unlinked, r.linked, r.held_elsewhere
                    )),
                )
                .await;
        }
        Err(e) => {
            let msg = format!("{e:#}");
            warn!(error = %msg, "Torvik relink failed; continuing");
            ledger
                .record("torvik_relink", StepStatus::Failed, None, t0, Some(&msg))
                .await;
        }
    }
}

/// Write ESPN ids onto `games`, `players` and `teams` for the
/// [`cbbd_shadow_step`] window (`cstat-ingest map-espn-ids`). Best-effort and
/// never served-critical: nothing served reads `espn_id` yet. Runs without
/// `CBBD_API_KEY` too; only the teams need CBBD (one `/teams` call, cached for
/// a month), and they are skipped without it.
pub async fn espn_ids_step(pool: &PgPool, ledger: &RunLedger<'_>) {
    let t0 = Utc::now();
    // The simulate harness has no CBBD shadow rows to map, and must not spend
    // the shared quota on the `/teams` call.
    if crate::simulated_today().is_some() {
        ledger
            .record(
                "espn_ids",
                StepStatus::Skipped,
                None,
                t0,
                Some("simulated clock"),
            )
            .await;
        return;
    }
    let client = crate::cbbd::CbbdClient::from_env(pool.clone());
    let to = crate::today_eastern() - chrono::Duration::days(1);
    let from = to - chrono::Duration::days(CBBD_SHADOW_DAYS - 1);
    match crate::espn_ids::run(pool, client.as_ref(), from, to).await {
        Ok(r) => {
            ledger
                .record_with_notes(
                    "espn_ids",
                    StepStatus::Ok,
                    Some(r.written() as i64),
                    t0,
                    None,
                    Some(&r.notes()),
                )
                .await;
        }
        Err(e) => {
            let msg = format!("{e:#}");
            warn!(error = %msg, "ESPN id mapping failed; continuing");
            ledger
                .record("espn_ids", StepStatus::Failed, None, t0, Some(&msg))
                .await;
        }
    }
}

/// Load CollegeBasketballData play-by-play into `play_by_play` for the
/// [`cbbd_shadow_step`] window (`cstat-ingest cbbd-plays`): it replaces
/// NatStat's plays from 2027 on, and writes the shadow's per-game play
/// coverage from the same calls. Best-effort and never degrades the run: the
/// lineup chain it feeds is display-only, and a failure leaves the night's
/// games on whatever plays they had. Skipped without `CBBD_API_KEY`. Runs
/// inside [`cbbd_box_block`], before compute, under its deadline; each day is
/// written in its own transaction, so a cut-off run keeps the days it
/// finished.
pub async fn cbbd_plays_step(pool: &PgPool, ledger: &RunLedger<'_>) {
    let t0 = Utc::now();
    if crate::simulated_today().is_some() {
        ledger
            .record(
                "cbbd_plays",
                StepStatus::Skipped,
                None,
                t0,
                Some("simulated clock"),
            )
            .await;
        return;
    }
    let Some(client) = crate::cbbd::CbbdClient::from_env(pool.clone()) else {
        ledger
            .record(
                "cbbd_plays",
                StepStatus::Skipped,
                None,
                t0,
                Some("CBBD_API_KEY unset"),
            )
            .await;
        return;
    };
    let to = crate::today_eastern() - chrono::Duration::days(1);
    let from = to - chrono::Duration::days(CBBD_SHADOW_DAYS - 1);
    let opts = crate::cbbd_plays::Options::default();
    match crate::cbbd_plays::run(pool, Some(&client), from, to, &opts).await {
        Ok(r) => {
            let status = if r.days_failed > 0 {
                StepStatus::Failed
            } else {
                StepStatus::Ok
            };
            ledger
                .record_with_notes(
                    "cbbd_plays",
                    status,
                    Some(r.rows_written as i64),
                    t0,
                    (r.days_failed > 0).then_some("plays fetch failed for some days"),
                    Some(&r.notes()),
                )
                .await;
        }
        Err(e) => {
            let msg = format!("{e:#}");
            warn!(error = %msg, "CBBD play-by-play failed; continuing");
            ledger
                .record("cbbd_plays", StepStatus::Failed, None, t0, Some(&msg))
                .await;
        }
    }
}

pub async fn broadcasts_step(pool: &PgPool, ledger: &RunLedger<'_>) {
    // From yesterday: the nightly runs before the 6 AM rollover, while last
    // night is still the slate on screen, and its after-midnight tips are
    // filed under today.
    let from = crate::today_eastern() - chrono::Duration::days(1);
    let to =
        crate::today_eastern() + chrono::Duration::days(crate::broadcasts::NIGHTLY_WINDOW_DAYS);
    broadcasts_window_step(pool, ledger, "broadcasts", from, to).await;
}

/// [`broadcasts_step`] under any step name and window, for the hourly refresh.
///
/// Returns the run's report when it got through, which carries the
/// scoreboard's lines for the hourly refresh.
pub async fn broadcasts_window_step(
    pool: &PgPool,
    ledger: &RunLedger<'_>,
    step: &str,
    from: NaiveDate,
    to: NaiveDate,
) -> Option<crate::broadcasts::BroadcastReport> {
    let t0 = Utc::now();
    // A simulated replay runs the nightly once per simulated day, and this
    // step is not served from fixtures: it would make ~15 live requests per
    // window, ~2,000 for a replayed season, to verify nothing the replay
    // checks.
    if crate::simulated_today().is_some() {
        ledger
            .record(step, StepStatus::Skipped, None, t0, Some("simulated clock"))
            .await;
        return None;
    }
    let result = match crate::broadcasts::BroadcastClient::new() {
        Ok(client) => crate::broadcasts::run(pool, &client, from, to, false).await,
        Err(e) => Err(e),
    };
    match result {
        // Some days landed before ESPN refused one: keep what landed, but
        // record the refusal so the hourly and social jobs back off.
        Ok(r) if r.refused => {
            let msg = format!(
                "{}; stopped after it: {}",
                crate::espn::REFUSED,
                r.summary()
            );
            warn!(step, error = %msg, "broadcast listings refresh refused partway");
            ledger
                .record(
                    step,
                    StepStatus::Failed,
                    Some(r.matched as i64),
                    t0,
                    Some(&msg),
                )
                .await;
            Some(r)
        }
        Ok(r) => {
            let summary = r.summary();
            info!(step, %summary, "broadcast listings refreshed");
            ledger
                .record_with_notes(
                    step,
                    StepStatus::Ok,
                    Some(r.matched as i64),
                    t0,
                    None,
                    Some(&summary),
                )
                .await;
            Some(r)
        }
        Err(e) => {
            let msg = format!("{e:#}");
            warn!(step, error = %msg, "broadcast listings refresh failed; the schedule keeps \
                  last night's networks and times");
            ledger
                .record(step, StepStatus::Failed, None, t0, Some(&msg))
                .await;
            None
        }
    }
}

/// The nightly's `schedule_refresh` step (#406): re-pull the full season's
/// `games` feed so games published after the initial load — later rounds of
/// MTEs and conference tournaments, the NCAA bracket, late additions — reach
/// `games` before they are played rather than on the day. The date-window
/// `games` step still owns games as they are played; this one owns the future.
///
/// Covers the current season, plus the forecast season while its `teams` rows
/// exist (the offseason, before the Nov 1 flip makes it current). `compute_all`
/// rebuilds `schedules` for the current season later in the run; it never
/// touches the forecast season, so that one is rebuilt here.
///
/// Not served-critical — a failure leaves yesterday's schedule, not a wrong
/// one — but it degrades the run, because a refresh that silently stops is
/// exactly how the schedule went three months stale before this existed.
pub async fn schedule_refresh_step(
    client: &crate::NatStatClient,
    pool: &PgPool,
    season: i32,
    ledger: &RunLedger<'_>,
    failures: &mut Vec<String>,
) {
    let t0 = Utc::now();
    let today = crate::today_utc();
    let mut seasons = vec![season];
    let forecast_has_teams: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM teams WHERE season = $1)")
            .bind(season + 1)
            .fetch_one(pool)
            .await
            .unwrap_or(false);
    if forecast_has_teams {
        seasons.push(season + 1);
    }

    let mut written: i64 = 0;
    let mut notes: Vec<String> = Vec::new();
    let mut error: Option<String> = None;
    for s in seasons {
        let result = async {
            let fetch = super::schedule::fetch_season(client, s)
                .await
                .map_err(|e| format!("fetch {s}: {e}"))?;
            let refresh =
                super::schedule::apply_season_schedule(pool, s, &fetch.rows, fetch.complete, today)
                    .await
                    .map_err(|e| format!("write {s}: {e}"))?;
            if s != season {
                cstat_core::compute::compute_schedules(pool, s)
                    .await
                    .map_err(|e| format!("schedules {s}: {e}"))?;
            }
            Ok::<_, String>((fetch.skipped, refresh))
        }
        .await;
        match result {
            Ok((skipped, r)) => {
                written += r.written() as i64;
                let mut note = format!(
                    "{s}: +{} new, {} changed, {} pruned",
                    r.inserted, r.updated, r.pruned
                );
                if let Some(p) = &r.prune_note {
                    note.push_str(&format!("; {p}"));
                }
                if r.excluded > 0 {
                    note.push_str(&format!("; {} excluded games removed", r.excluded));
                }
                if r.excluded_held > 0 {
                    note.push_str(&format!(
                        "; kept {} excluded games with box scores",
                        r.excluded_held
                    ));
                }
                if r.adopted > 0 {
                    note.push_str(&format!("; {} CBBD-created games adopted", r.adopted));
                }
                if r.cbbd_twins > 0 {
                    note.push_str(&format!(
                        "; {} games held back as CBBD-created games under another opponent",
                        r.cbbd_twins
                    ));
                }
                if r.double_booked > 0 {
                    note.push_str(&format!("; {} double-booked team-days", r.double_booked));
                }
                if let Some(sk) = skipped.summary() {
                    note.push_str(&format!("; {sk}"));
                }
                notes.push(note);
            }
            Err(msg) => {
                warn!(season = s, error = %msg, "schedule refresh failed");
                error.get_or_insert(msg);
            }
        }
    }

    let status = if error.is_some() {
        StepStatus::Failed
    } else {
        StepStatus::Ok
    };
    let notes = (!notes.is_empty()).then(|| notes.join(" | "));
    ledger
        .record_with_notes(
            "schedule_refresh",
            status,
            Some(written),
            t0,
            error.as_deref(),
            notes.as_deref(),
        )
        .await;
    if let Some(msg) = error {
        failures.push(format!("schedule_refresh: {msg}"));
    }
}

#[cfg(test)]
mod tests {
    use super::{BOT_CHALLENGE_WARNING, route_247_mint_failure};

    #[tokio::test]
    async fn a_step_past_the_cbbd_deadline_is_abandoned_and_recorded() {
        use crate::run_ledger::RunLedger;
        // A ledger whose database refuses connections: the write fails soft
        // and is counted, which is how this test sees it was attempted.
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_secs(2))
            .connect_lazy("postgres://u:p@127.0.0.1:1/none")
            .unwrap();
        let ledger = RunLedger::start(&pool, 2027);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(50);
        let started = std::time::Instant::now();
        let finished = super::within_deadline(
            &ledger,
            "cbbd_shadow",
            deadline,
            std::future::pending::<()>(),
        )
        .await;
        assert!(
            finished.is_none(),
            "a hung CBBD step must not hold up compute"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        assert_eq!(ledger.write_failures(), 1, "the abandon is recorded");

        let ledger = RunLedger::start(&pool, 2027);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        assert!(
            super::within_deadline(&ledger, "espn_ids", deadline, async {})
                .await
                .is_some()
        );
        assert_eq!(
            ledger.write_failures(),
            0,
            "a finished step writes its own row"
        );
    }

    #[test]
    fn a_natstat_outage_cbbd_covers_is_fresh_and_one_neither_covers_is_not() {
        use super::{BoxVerdict, CbbdBlockOutcome, box_verdict};
        let supplied = CbbdBlockOutcome {
            shadow_err: None,
            fill: Some(crate::gap_fill::GapFillReport::default()),
            unboxed: None,
        };
        let no_key = CbbdBlockOutcome {
            shadow_err: Some("CBBD_API_KEY unset".into()),
            fill: Some(crate::gap_fill::GapFillReport::default()),
            unboxed: None,
        };
        let fill_failed = CbbdBlockOutcome {
            shadow_err: None,
            fill: None,
            unboxed: None,
        };
        // NatStat worked: NatStat's night, whatever CBBD did.
        assert_eq!(box_verdict(&[], &no_key), BoxVerdict::NatStat);
        assert_eq!(box_verdict(&[], &fill_failed), BoxVerdict::NatStat);
        // NatStat failed: CBBD's night only with a fresh copy and a fill.
        assert_eq!(box_verdict(&["games"], &supplied), BoxVerdict::Cbbd);
        // A fill from older shadow rows is not tonight's box scores.
        assert_eq!(box_verdict(&["games"], &no_key), BoxVerdict::NoSource);
        assert_eq!(
            box_verdict(&["player_perfs"], &fill_failed),
            BoxVerdict::NoSource
        );
    }

    #[test]
    fn a_natstat_refusal_is_one_issue_line_not_one_per_step() {
        let err = "API returned error: TOO_MANY_IPBLOCKS — suspended";
        let failures = vec![
            "preflight: serving-critical feed(s) down: natstat".to_string(),
            format!("games: {err}"),
            format!("player_perfs: {err}"),
            "torvik: HTTP 403".to_string(),
            format!("elo: {err}"),
        ];
        let out = super::collapse_natstat_refusal(failures, "TOO_MANY_IPBLOCKS", "suspended");
        assert_eq!(out.len(), 3);
        assert!(out[0].starts_with("NatStat refused this account (TOO_MANY_IPBLOCKS"));
        assert!(out[0].contains("3 NatStat step(s) failed: games, player_perfs, elo"));
        assert!(out.iter().any(|f| f == "torvik: HTTP 403"));
        assert!(out.iter().any(|f| f.starts_with("preflight:")));
        // Nothing to fold: the list is unchanged.
        let clean = vec!["torvik: HTTP 403".to_string()];
        assert_eq!(
            super::collapse_natstat_refusal(clean.clone(), "BLOCKED", "x"),
            clean
        );
    }

    #[test]
    fn bot_challenge_warns_once_and_never_degrades() {
        let (mut failures, mut warnings) = (Vec::new(), Vec::new());
        for step in ["transfers_2026", "transfers_2027", "recruits"] {
            route_247_mint_failure(step, "challenged", true, &mut failures, &mut warnings);
        }
        assert!(failures.is_empty());
        assert_eq!(warnings, [BOT_CHALLENGE_WARNING]);
    }

    #[test]
    fn other_mint_failures_still_degrade_the_run() {
        let (mut failures, mut warnings) = (Vec::new(), Vec::new());
        route_247_mint_failure("recruits", "layout", false, &mut failures, &mut warnings);
        assert_eq!(failures, ["recruits: layout"]);
        assert!(warnings.is_empty());
    }

    use super::{
        NightlyReport, StepStatus, claimable_window, classify_torvik_games_outcome,
        is_core_season_date, join_years, plan_pbp_heal,
    };

    #[test]
    fn the_summary_names_every_season_it_materialized() {
        // A backfill night is the one time this step does something different
        // from every other night (#382), and the summary is where a human
        // sees it. The old `Option<i32>` could only name one season, so a run
        // that repaired the current season's anchor read exactly like an
        // ordinary one.
        assert_eq!(join_years(&[2028]), "2028");
        assert_eq!(join_years(&[2027, 2028]), "2027 and 2028");
        assert_eq!(join_years(&[2026, 2027, 2028]), "2026, 2027 and 2028");
        assert_eq!(join_years(&[]), "");
    }

    #[test]
    fn a_skipped_or_failed_projections_step_still_reports_not_run() {
        // `projections_years` empty must never render as if something was
        // materialized — the summary would otherwise call a stale projection
        // table fresh, which is the failure #246 documents.
        // Built explicitly rather than via a `Default` derive: this struct
        // reports what a run actually did, and a field that could silently
        // default is a field that could silently under-report.
        let mut report = NightlyReport {
            ingest: crate::ingest::IngestReport::default(),
            torvik: None,
            torvik_games_persisted: 0,
            pbp_rows: 0,
            lineups_fetched: 0,
            torvik_rebounds_updated: 0,
            compute: None,
            projections_years: Vec::new(),
            game_projections: None,
            game_projection_fetch_failures: 0,
            upcoming_projections: None,
            natstat_box_failures: Vec::new(),
            box_verdict: None,
            run_id: uuid::Uuid::nil(),
        };
        assert!(report.projections_years.is_empty());
        assert!(report.to_string().contains("Projections: not run"));

        report.projections_years = vec![2027, 2028];
        assert!(
            report
                .to_string()
                .contains("Projections: 2027 and 2028 materialized"),
            "{report}"
        );
    }

    fn nd(s: &str) -> chrono::NaiveDate {
        chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    fn short(date: &str) -> cstat_core::invariants::BoxDeficientDate {
        cstat_core::invariants::BoxDeficientDate {
            date: nd(date),
            games: 1,
        }
    }

    #[test]
    fn box_heal_repulls_only_the_dates_with_a_hole() {
        // 11-04 has no hole, so it is not fetched: a stuck game costs its own
        // date and nothing between it and the window.
        let deficient = [short("2026-11-02"), short("2026-11-03")];
        assert_eq!(
            super::plan_box_heal(&deficient, nd("2026-11-05")),
            vec![nd("2026-11-02"), nd("2026-11-03")]
        );
    }

    #[test]
    fn box_heal_leaves_the_runs_own_window_alone() {
        // The box steps fetched these minutes ago, so a hole here is the feed's.
        let deficient = [short("2026-11-05"), short("2026-11-06")];
        assert!(super::plan_box_heal(&deficient, nd("2026-11-05")).is_empty());
    }

    #[test]
    fn nothing_missing_means_no_widening() {
        let plan = plan_pbp_heal(&[], nd("2026-12-08"), nd("2026-12-14"));
        assert_eq!(plan.from, None);
        assert!(plan.unreachable.is_empty());
    }

    #[test]
    fn heal_starts_at_the_earliest_reachable_missing_date() {
        // Not at the cap floor. Starting at the floor would re-fetch 12-08..12-10,
        // which are not missing — and because the floor advances nightly, that
        // window slides forward instead of converging on anything.
        let plan = plan_pbp_heal(
            &[nd("2026-12-11"), nd("2026-12-12")],
            nd("2026-12-08"),
            nd("2026-12-14"),
        );
        assert_eq!(plan.from, Some(nd("2026-12-11")));
        assert!(plan.unreachable.is_empty());
    }

    #[test]
    fn an_unreachable_date_does_not_block_the_reachable_ones() {
        // The regression that made round two's fix worse than the bug: the scan
        // reports oldest-first, so keying off its first element and bailing when
        // that one was out of reach abandoned every newer hole as well — until
        // those aged out of reach too, one date at a time.
        let plan = plan_pbp_heal(
            &[nd("2026-12-01"), nd("2026-12-11"), nd("2026-12-12")],
            nd("2026-12-08"),
            nd("2026-12-14"),
        );
        assert_eq!(
            plan.from,
            Some(nd("2026-12-11")),
            "12-11 and 12-12 are trivially reachable and must still be healed"
        );
        assert_eq!(plan.unreachable, vec![nd("2026-12-01")]);
    }

    #[test]
    fn unreachable_dates_are_reported_but_never_fetched() {
        let plan = plan_pbp_heal(
            &[nd("2026-12-01"), nd("2026-12-02")],
            nd("2026-12-08"),
            nd("2026-12-14"),
        );
        assert_eq!(plan.from, None, "nothing reachable — do not widen");
        assert_eq!(plan.unreachable, vec![nd("2026-12-01"), nd("2026-12-02")]);
    }

    #[test]
    fn a_wide_box_heal_covers_dates_the_pbp_cap_alone_could_not() {
        // The box-score heal reaches back 14 days to the PBP cap's 7, and the
        // PBP step rides on the box window when it has nothing of its own to
        // widen. So on an outage-recovery night, dates between `box_start` and
        // `floor` ARE fetched — and must not be reported as unrecoverable.
        // Filtering `unreachable` on the floor alone posted a DEGRADED summary
        // naming three dates the same run had just healed.
        let plan = plan_pbp_heal(
            &[nd("2026-12-03"), nd("2026-12-05"), nd("2026-12-06")],
            nd("2026-12-08"), // PBP cap floor
            nd("2026-12-04"), // box heal already widened this far back
        );
        assert_eq!(
            plan.from, None,
            "no date is both >= floor and < box_start, so nothing to widen"
        );
        assert_eq!(
            plan.unreachable,
            vec![nd("2026-12-03")],
            "12-05 and 12-06 are inside the box window this run already fetches"
        );
    }

    #[test]
    fn a_date_already_inside_the_box_window_needs_no_widening() {
        // The box heal (or the plain default window) already covers it, so
        // widening would claim work the run does anyway.
        let plan = plan_pbp_heal(&[nd("2026-12-14")], nd("2026-12-08"), nd("2026-12-14"));
        assert_eq!(plan.from, None);
        assert!(plan.unreachable.is_empty());
    }

    #[test]
    fn the_heal_converges_as_dates_are_filled() {
        // The property the ledger-based version never had. Each night the window
        // starts at the earliest date still missing, so as dates fill in the
        // window narrows and finally stops widening at all — rather than
        // re-pulling a fixed cap-width range forever.
        let floor = nd("2026-12-08");
        let box_start = nd("2026-12-14");
        assert_eq!(
            plan_pbp_heal(&[nd("2026-12-10"), nd("2026-12-12")], floor, box_start).from,
            Some(nd("2026-12-10"))
        );
        // 12-10 landed; only 12-12 is left.
        assert_eq!(
            plan_pbp_heal(&[nd("2026-12-12")], floor, box_start).from,
            Some(nd("2026-12-12"))
        );
        // All filled.
        assert_eq!(plan_pbp_heal(&[], floor, box_start).from, None);
    }

    // `today` is an explicit argument, so these are deterministic regardless of
    // what any other test in this binary has done to the process-global clock.
    const TODAY: &str = "2026-11-10";

    #[test]
    fn a_settled_window_is_claimed_whole() {
        assert_eq!(
            claimable_window("2026-11-05", "2026-11-06", nd(TODAY)),
            Some((nd("2026-11-05"), nd("2026-11-06")))
        );
    }

    #[test]
    fn a_window_running_past_yesterday_is_clamped_to_it() {
        // The load-bearing half: date D's games don't tip until ~D 23:00 UTC, so
        // a run on D may never claim D. Claiming it would put D permanently
        // beyond the coverage scan — every outage silently losing exactly one
        // date, the last good run's own day.
        assert_eq!(
            claimable_window("2026-11-05", TODAY, nd(TODAY)),
            Some((nd("2026-11-05"), nd("2026-11-09")))
        );
    }

    #[test]
    fn a_window_with_nothing_settled_claims_nothing() {
        // An operator's `--from today --to today` must claim nothing rather than
        // stamp an inverted range.
        assert_eq!(claimable_window(TODAY, TODAY, nd(TODAY)), None);
    }

    #[test]
    fn an_unparseable_date_claims_nothing() {
        assert_eq!(
            claimable_window("not-a-date", "2026-11-06", nd(TODAY)),
            None
        );
        assert_eq!(claimable_window("2026-11-05", "", nd(TODAY)), None);
    }

    #[test]
    fn a_clean_torvik_games_step_reports_ok_and_says_nothing() {
        let (status, lines) = classify_torvik_games_outcome(None, None);
        assert_eq!(status, StepStatus::Ok);
        assert!(lines.is_empty(), "{lines:?}");
    }

    #[test]
    fn a_failed_persist_fails_the_step() {
        // The regression this exists for: the write of the `pit_cam_v3` serving
        // input blew up, and the step used to record `ok` anyway — green Slack
        // summary, 36h staleness clock reset on /api/health/ingest, and the only
        // trace a `warn!` in the Railway logs.
        let (status, lines) = classify_torvik_games_outcome(Some("deadlock detected"), None);
        assert_eq!(status, StepStatus::Failed);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("per-game persist failed"), "{lines:?}");
    }

    #[test]
    fn a_failed_rebound_backfill_degrades_but_does_not_fail_the_step() {
        // Deliberately NOT symmetric with the persist case. `torvik_games` is
        // served-critical because of the persist; failing the step here would
        // 503 the health endpoint over an enrichment, and a red light nobody can
        // act on is how a real outage gets missed.
        let (status, lines) = classify_torvik_games_outcome(None, Some("timeout"));
        assert_eq!(
            status,
            StepStatus::Ok,
            "the rebound backfill is not what makes this step served-critical"
        );
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("rebound backfill failed"), "{lines:?}");
    }

    #[test]
    fn both_failing_reports_both() {
        let (status, lines) = classify_torvik_games_outcome(Some("boom"), Some("timeout"));
        assert_eq!(status, StepStatus::Failed);
        assert_eq!(
            lines.len(),
            2,
            "neither failure may be swallowed: {lines:?}"
        );
    }

    #[test]
    fn core_season_window_covers_nov_through_early_april() {
        // Dense nights: essentially every one has D1 games.
        assert!(is_core_season_date("2025-11-10")); // season underway
        assert!(is_core_season_date("2025-12-20"));
        assert!(is_core_season_date("2025-12-26")); // games resume after the break
        assert!(is_core_season_date("2026-01-15"));
        assert!(is_core_season_date("2026-02-28"));
        assert!(is_core_season_date("2026-03-30")); // tournament
        assert!(is_core_season_date("2026-04-06")); // title-game week
    }

    #[test]
    fn predictable_gameless_nights_are_excluded() {
        // The false-positive cases the heuristic must NOT flag as a broken feed:
        assert!(!is_core_season_date("2025-11-02")); // pre-tip ramp
        assert!(!is_core_season_date("2025-12-24")); // holiday break
        assert!(!is_core_season_date("2025-12-25")); // holiday break
        assert!(!is_core_season_date("2026-04-09")); // after the title game
    }

    #[test]
    fn off_season_is_excluded() {
        assert!(!is_core_season_date("2026-04-30"));
        assert!(!is_core_season_date("2026-05-01"));
        assert!(!is_core_season_date("2026-07-12")); // deep off-season
        assert!(!is_core_season_date("2025-10-31")); // before the tip window
    }

    #[test]
    fn unparseable_date_is_treated_as_off_season() {
        // A bad date string must not spuriously degrade a run.
        assert!(!is_core_season_date(""));
        assert!(!is_core_season_date("not-a-date"));
        assert!(!is_core_season_date("2026-13-40"));
    }
}

#[cfg(test)]
mod pbp_note_suppression_tests {
    use super::season_pbp_not_held_here;

    const CAP: i64 = 7;

    fn nd(s: &str) -> chrono::NaiveDate {
        chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    /// Production: holds no play-by-play for a season that ended months ago,
    /// because raw PBP is EXCLUDED from the sync and prod only ever fetches its
    /// own nightly window. Every game date reads as deficient and no backfill is
    /// the right advice, so the note is suppressed.
    #[test]
    fn finished_season_we_never_ingested_is_suppressed() {
        assert!(season_pbp_not_held_here(
            false,
            Some(nd("2026-04-06")),
            nd("2026-08-20"),
            CAP
        ));
    }

    /// The issue-#247 case, and the one that must NEVER be suppressed: we hold
    /// the season and lost some nights. A partial hole always has rows.
    #[test]
    fn a_season_we_hold_is_never_suppressed() {
        assert!(!season_pbp_not_held_here(
            true,
            Some(nd("2026-04-06")),
            nd("2026-08-20"),
            CAP
        ));
        // A single row is enough: this database ingests PBP for the season.
        assert!(!season_pbp_not_held_here(
            true,
            Some(nd("2026-04-06")),
            nd("2026-08-20"),
            CAP
        ));
    }

    /// The rollover disaster `invariants.rs` warns about: a new season whose
    /// opening nights all failed also holds zero PBP — but it is in progress, so
    /// the note and its backfill command are exactly right. This is why the
    /// season-is-over half of the predicate is load-bearing.
    #[test]
    fn in_progress_season_with_zero_pbp_still_alerts() {
        // Season underway, last game two days ago: well inside the cap.
        assert!(!season_pbp_not_held_here(
            false,
            Some(nd("2026-11-10")),
            nd("2026-11-12"),
            CAP
        ));
        // Boundary: a last game exactly at the cap edge is still "in progress".
        assert!(!season_pbp_not_held_here(
            false,
            Some(nd("2026-11-05")),
            nd("2026-11-12"),
            CAP
        ));
        // One day past the cap flips it.
        assert!(season_pbp_not_held_here(
            false,
            Some(nd("2026-11-04")),
            nd("2026-11-12"),
            CAP
        ));
    }

    /// A season with no games cannot have a deficient date, so there is nothing
    /// to suppress and nothing to report.
    #[test]
    fn season_with_no_games_is_not_suppressed() {
        assert!(!season_pbp_not_held_here(
            false,
            None,
            nd("2026-08-20"),
            CAP
        ));
    }
}
