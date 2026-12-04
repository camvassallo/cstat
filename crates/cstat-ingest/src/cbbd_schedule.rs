//! `cbbd-schedule`: the season's unplayed games from CollegeBasketballData, so
//! a NatStat outage no longer freezes the schedule (#521,
//! docs/natstat_migration_plan.md §4.5 step 5).
//!
//! NatStat's `schedule_refresh` (`ingest::schedule`) is still the first writer
//! of future games. This runs after it, every night, and does what NatStat's
//! refresh cannot do without NatStat:
//!
//! - **Creates** a scheduled game CBBD lists that is on no game of ours, with
//!   the `espn:<ESPN event id>` placeholder `natstat_id` the gap-fill uses
//!   (`cstat_core::source_ids`). NatStat's refresh adopts it if it lists the
//!   game later (`ingest::games::adopt_cbbd_games`), so the season keeps one
//!   row per game whichever source saw it first.
//! - **Moves** a game it created when CBBD moves it (date, tip time, teams), and
//!   **prunes** one CBBD postpones, cancels or stops listing.
//! - **Corrects a NatStat date** NatStat lists a day or so off ESPN's (CBBD's
//!   date is ESPN's), when the match is unambiguous ([`MAX_DATE_FIX_DAYS`]),
//!   marking the game `games.date_source = 'cbbd'` (migration 081) so NatStat's
//!   refresh keeps the date. It never deletes a NatStat game or changes
//!   anything else on one; every other disagreement is reported, as schedule
//!   parity.
//! - **Removes excluded games** (`data/excluded_games.json`, NatStat or ESPN
//!   key), which only NatStat's refresh used to do.
//!
//! **Matching is by ESPN event id**: `games.espn_id`, or the event the
//! broadcasts step matched (`game_broadcasts`, yesterday..+14 days). Past that
//! window NatStat's future games carry no event, so a CBBD game on no game of
//! ours is created only when nothing of ours may already be it, the rules the
//! gap-fill applies to finals (`gap_fill::creation_blocker`): no game between
//! the same two teams within a week, and no game of either team within two
//! days that CBBD does not also list as a separate game. Both teams must be
//! ours by ESPN id; a non-D1 opponent cannot be told from an unmapped D1 team,
//! so neither is created.
//!
//! **Calls.** `/games` over the rest of the season in [`FETCH_CHUNK_DAYS`]
//! windows (a response caps at 3,000 games), about five in December and one
//! by March, each cached for a few hours so a manual re-run is free. CBBD's
//! team list is the monthly cached `/teams` the `espn_ids` step keeps warm.

use crate::cbbd::{CbbdClient, Game, TeamInfo};
use crate::gap_fill::{Neighbor, creation_blocker};
use crate::ingest::schedule::{PRUNE_BLOCKERS, remove_excluded};
use anyhow::{Context, Result};
use chrono::{Duration, NaiveDate, NaiveTime};
use cstat_core::excluded_games::is_excluded_espn;
use cstat_core::source_ids::{CBBD_CREATED_PREFIX, is_cbbd_created};
use sqlx::PgPool;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use tracing::{info, warn};
use uuid::Uuid;

/// Days of schedule per `/games` call: a December month is ~1,500 games, half
/// the response cap.
pub const FETCH_CHUNK_DAYS: i64 = 30;
/// CBBD's `/games` response cap. A window that returns this many may be
/// truncated, which makes the fetch incomplete and stops the prune.
const RESULT_CAP: usize = 3000;
/// Long enough that a manual re-run after the nightly costs nothing, short
/// enough that the next night sees the day's changes.
const CACHE_TTL_SECS: i64 = 6 * 3600;
const TEAMS_CACHE_TTL_SECS: i64 = 30 * 24 * 3600;
/// A prune of more than this share of the games this module created (with a
/// floor) is refused: CBBD dropping a fifth of a schedule overnight is a bad
/// response, not cancellations.
const MAX_PRUNE_SHARE: f64 = 0.20;
const MAX_PRUNE_FLOOR: usize = 10;
/// Only the first few disagreements go into the ledger notes.
const NOTE_SAMPLES: usize = 5;

/// The last date of a season's schedule worth reading: after the national
/// championship, before CBBD lists anything of the next season.
pub fn season_end(season: i32) -> NaiveDate {
    NaiveDate::from_ymd_opt(season, 4, 15).expect("valid date")
}

/// One CBBD game, in our terms.
#[derive(Debug, Clone, PartialEq)]
pub struct Listing {
    pub event: String,
    /// Eastern date and tip time; no time while CBBD has none set.
    pub date: NaiveDate,
    pub tip_time: Option<NaiveTime>,
    /// Our teams, by ESPN id; `None` for a side that is not one of ours.
    pub home: Option<Uuid>,
    pub away: Option<Uuid>,
    pub neutral: bool,
    pub conference: Option<bool>,
    pub status: String,
    pub venue: Option<String>,
    /// "date away at home", for the report.
    pub label: String,
}

impl Listing {
    fn scheduled(&self) -> bool {
        self.status == "scheduled"
    }

    /// CBBD says the game will not be played as listed.
    fn called_off(&self) -> bool {
        matches!(
            self.status.as_str(),
            "postponed" | "canceled" | "cancelled" | "suspended"
        )
    }

    fn teams(&self) -> Option<[Uuid; 2]> {
        let mut t = [self.home?, self.away?];
        t.sort();
        Some(t)
    }
}

/// One stored game of the season, as the plan sees it.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct OurGame {
    pub id: Uuid,
    pub natstat_id: Option<String>,
    pub game_date: NaiveDate,
    pub home_team_id: Option<Uuid>,
    pub away_team_id: Option<Uuid>,
    pub scored: bool,
    pub espn_id: Option<String>,
    /// The event the broadcasts step matched, when it did.
    pub broadcast_event: Option<String>,
    pub tip_time: Option<NaiveTime>,
    pub is_neutral_site: bool,
    pub is_conference: Option<bool>,
    /// `cbbd` when this step moved a NatStat game to CBBD's date (migration
    /// 081); NatStat's schedule refresh then keeps the date.
    pub date_source: Option<String>,
}

impl OurGame {
    /// Created by a CBBD step, so this module may move or prune it.
    fn ours_to_edit(&self) -> bool {
        self.natstat_id.as_deref().is_some_and(is_cbbd_created) && !self.scored
    }

    fn events(&self) -> impl Iterator<Item = &str> {
        let b = self
            .broadcast_event
            .as_deref()
            .filter(|b| Some(*b) != self.espn_id.as_deref());
        self.espn_id.as_deref().into_iter().chain(b)
    }

    fn teams(&self) -> Option<[Uuid; 2]> {
        let mut t = [self.home_team_id?, self.away_team_id?];
        t.sort();
        Some(t)
    }
}

/// A created game CBBD has moved: write these values onto it.
#[derive(Debug, Clone, PartialEq)]
pub struct Move {
    pub id: Uuid,
    pub to: Listing,
}

/// A NatStat game CBBD (ESPN's date) puts on another day: move it there.
#[derive(Debug, Clone, PartialEq)]
pub struct DateFix {
    pub id: Uuid,
    /// The ESPN event CBBD listed it under, for the ESPN check.
    pub event: String,
    pub to: NaiveDate,
    /// `label: from -> to`, for the report.
    pub note: String,
}

/// What to write, and what was found.
#[derive(Debug, Default)]
pub struct Plan {
    pub creates: Vec<Listing>,
    pub moves: Vec<Move>,
    /// NatStat games moved to CBBD's date ([`MAX_DATE_FIX_DAYS`]).
    pub date_fixes: Vec<DateFix>,
    /// Created games to delete, with why.
    pub prunes: Vec<(Uuid, String)>,
    /// Why the vanished-game prune did not run, when it did not.
    pub prune_note: Option<String>,
    pub listed: usize,
    /// Listings on a game of ours by ESPN event.
    pub matched: usize,
    /// Listings on a game of ours by its two teams within a week, the game
    /// not tied to its event yet.
    pub matched_by_teams: usize,
    /// Scheduled CBBD games on no game of ours with a side not mapped to one
    /// of our teams (a non-D1 opponent, or a team with no ESPN id yet).
    pub unmapped: usize,
    pub excluded: usize,
    /// Events two of our games claim.
    pub ambiguous: usize,
    /// CBBD games on no game of ours that may already be one (`label: why`).
    pub held_back: Vec<String>,
    /// NatStat games CBBD lists on another date that were not moved
    /// (`label: ours/cbbd (why)`).
    pub date_disagreements: Vec<String>,
}

/// The furthest a NatStat game is moved to CBBD's date. NatStat's wrong dates
/// seen so far are one day off at the same tip time (Houston at Alabama listed
/// on Dec 7, played Dec 8); a gap of weeks is a different game, or a NatStat
/// duplicate, not a wrong date.
pub const MAX_DATE_FIX_DAYS: i64 = 3;

/// Whether a NatStat game `g` that `l` matched may move to `l`'s date, or why
/// not. `unique` is whether the match is the only candidate (always true by
/// event; for a match by teams, the pair has no other game of ours within a
/// week).
fn date_fix(
    g: &OurGame,
    l: &Listing,
    ours: &[OurGame],
    today: NaiveDate,
    unique: bool,
) -> Option<Result<DateFix, String>> {
    if g.scored
        || g.natstat_id.as_deref().is_some_and(is_cbbd_created)
        || !l.scheduled()
        || l.date == g.game_date
    {
        return None;
    }
    let no = |why: &str| {
        Some(Err(format!(
            "{}: ours {}/cbbd {} ({why})",
            l.label, g.game_date, l.date
        )))
    };
    if l.date < today {
        return no("CBBD's date has passed");
    }
    if (l.date - g.game_date).num_days().abs() > MAX_DATE_FIX_DAYS {
        return no("too far apart to be one game's wrong date");
    }
    if !unique {
        return no("the pair has another game of ours that week");
    }
    let teams = [g.home_team_id, g.away_team_id];
    let booked = ours.iter().any(|o| {
        o.id != g.id
            && o.game_date == l.date
            && [o.home_team_id, o.away_team_id]
                .iter()
                .any(|t| t.is_some() && teams.contains(t))
    });
    if booked {
        return no("a team already has a game of ours that day");
    }
    Some(Ok(DateFix {
        id: g.id,
        event: l.event.clone(),
        to: l.date,
        note: format!("{}: {} -> {}", l.label, g.game_date, l.date),
    }))
}

/// Decide what to write. Pure: everything comes in as arguments.
///
/// `listings` are CBBD's games from `today` on, one per event; `ours` the
/// season's stored games from a week before `today` on; `complete` whether
/// every fetch window came back whole, which alone licenses pruning a created
/// game CBBD no longer lists.
pub fn plan(listings: &[Listing], ours: &[OurGame], today: NaiveDate, complete: bool) -> Plan {
    let mut p = Plan {
        listed: listings.len(),
        ..Plan::default()
    };
    let mut by_event: HashMap<&str, Vec<&OurGame>> = HashMap::new();
    for g in ours {
        for e in g.events() {
            by_event.entry(e).or_default().push(g);
        }
    }

    // Pass 1: every listing on a game of ours.
    let mut matched_ids: HashSet<Uuid> = HashSet::new();
    let mut unmatched: Vec<&Listing> = Vec::new();
    for l in listings {
        if is_excluded_espn(&l.event) {
            p.excluded += 1;
            continue;
        }
        match by_event.get(l.event.as_str()).map(Vec::as_slice) {
            None | Some([]) => unmatched.push(l),
            Some([g]) => {
                p.matched += 1;
                matched_ids.insert(g.id);
                if g.ours_to_edit() {
                    if l.called_off() {
                        p.prunes
                            .push((g.id, format!("{}: CBBD lists it {}", l.label, l.status)));
                    } else if l.scheduled() && l.date >= today && differs(g, l) {
                        p.moves.push(Move {
                            id: g.id,
                            to: l.clone(),
                        });
                    }
                } else {
                    match date_fix(g, l, ours, today, true) {
                        Some(Ok(fix)) => p.date_fixes.push(fix),
                        Some(Err(why)) => p.date_disagreements.push(why),
                        None => {}
                    }
                }
            }
            Some(_) => p.ambiguous += 1,
        }
    }

    // A game of ours is a different game from a new listing when CBBD lists
    // it too: a listing between the same two teams within two days of it.
    let listed_pairs: Vec<([Uuid; 2], NaiveDate)> = listings
        .iter()
        .filter_map(|l| Some((l.teams()?, l.date)))
        .collect();
    let mut neighbors: Vec<Neighbor> = ours
        .iter()
        .map(|g| Neighbor {
            game_date: g.game_date,
            home_team_id: g.home_team_id,
            away_team_id: g.away_team_id,
            proven_distinct: matched_ids.contains(&g.id)
                || g.teams().is_some_and(|t| {
                    listed_pairs
                        .iter()
                        .any(|(lt, d)| *lt == t && (*d - g.game_date).num_days().abs() <= 2)
                }),
        })
        .collect();

    // Pass 2: create what nothing of ours may already be.
    for l in unmatched {
        if !l.scheduled() || l.date < today {
            continue;
        }
        let (Some(home), Some(away)) = (l.home, l.away) else {
            p.unmapped += 1;
            continue;
        };
        // Our game between the same two teams within a week is this game
        // before the broadcasts step has tied it to its event (NatStat's
        // games more than two weeks out), not a reason for doubt. The nearest
        // one: a pair can meet twice in a week (a conference game, then a
        // tournament rematch), and the other meeting is not this one.
        let pair = l.teams();
        let gap = |g: &OurGame| (g.game_date - l.date).num_days().abs();
        let twins: Vec<&OurGame> = ours
            .iter()
            .filter(|g| g.teams() == pair && gap(g) <= crate::gap_fill::CREATE_SAME_PAIR_DAYS)
            .collect();
        if let Some(g) = twins.iter().copied().min_by_key(|g| gap(g)) {
            p.matched_by_teams += 1;
            match date_fix(g, l, ours, today, twins.len() == 1) {
                Some(Ok(fix)) => p.date_fixes.push(fix),
                Some(Err(why)) => p.date_disagreements.push(why),
                None => {}
            }
            continue;
        }
        if let Some(why) = creation_blocker(l.date, home, away, &neighbors) {
            p.held_back.push(format!("{}: {why}", l.label));
            continue;
        }
        neighbors.push(Neighbor {
            game_date: l.date,
            home_team_id: Some(home),
            away_team_id: Some(away),
            proven_distinct: true,
        });
        p.creates.push(l.clone());
    }

    // Created games CBBD no longer lists at all.
    if !complete {
        p.prune_note = Some("prune skipped: a fetch window may be truncated".into());
        return p;
    }
    let created_future: Vec<&OurGame> = ours
        .iter()
        .filter(|g| g.ours_to_edit() && g.game_date >= today)
        .collect();
    let vanished: Vec<&OurGame> = created_future
        .iter()
        .copied()
        .filter(|g| !matched_ids.contains(&g.id))
        .collect();
    let cap = MAX_PRUNE_FLOOR.max((created_future.len() as f64 * MAX_PRUNE_SHARE) as usize);
    if vanished.len() > cap {
        p.prune_note = Some(format!(
            "prune skipped: {} created games vanished, over the cap of {cap}",
            vanished.len()
        ));
    } else {
        for g in vanished {
            p.prunes.push((
                g.id,
                format!("{} created game no longer listed by CBBD", g.game_date),
            ));
        }
    }
    p
}

/// Keep only the changes ESPN agrees with. CBBD's future dates are not always
/// ESPN's: on 2026-12-01 it still listed four CAA games two days off the dates
/// ESPN and NatStat both had (UNC Wilmington at Elon on Jan 9, played Jan 11).
/// So every create, every move of a created game and every NatStat date fix
/// needs ESPN's own date for the event (`espn`, the event's Eastern date, or
/// `None` when ESPN could not be read) to equal the date it writes. A change
/// ESPN does not confirm is dropped and reported; a created game whose move
/// ESPN does not confirm stays where it is.
pub fn confirm_with_espn(p: &mut Plan, espn: &HashMap<String, Option<NaiveDate>>) {
    let verdict = |event: &str, date: NaiveDate| match espn.get(event) {
        Some(Some(d)) if *d == date => Ok(()),
        Some(Some(d)) => Err(format!("ESPN has {d}")),
        _ => Err("ESPN could not confirm it".to_string()),
    };
    let mut held = Vec::new();
    p.creates.retain(|l| match verdict(&l.event, l.date) {
        Ok(()) => true,
        Err(why) => {
            held.push(format!("{}: {why}", l.label));
            false
        }
    });
    p.held_back.extend(held);
    let mut refused = Vec::new();
    p.moves.retain(|m| match verdict(&m.to.event, m.to.date) {
        Ok(()) => true,
        Err(why) => {
            refused.push(format!("{}: created game not moved ({why})", m.to.label));
            false
        }
    });
    p.date_fixes.retain(|f| match verdict(&f.event, f.to) {
        Ok(()) => true,
        Err(why) => {
            refused.push(format!("{} not applied ({why})", f.note));
            false
        }
    });
    p.date_disagreements.extend(refused);
}

/// Every event a change in `p` would write, for [`confirm_with_espn`].
pub fn events_to_confirm(p: &Plan) -> Vec<String> {
    let mut out: Vec<String> = p
        .creates
        .iter()
        .map(|l| l.event.clone())
        .chain(p.moves.iter().map(|m| m.to.event.clone()))
        .chain(p.date_fixes.iter().map(|f| f.event.clone()))
        .collect();
    out.sort();
    out.dedup();
    out
}

const ESPN_SUMMARY_URL: &str =
    "https://site.web.api.espn.com/apis/site/v2/sports/basketball/mens-college-basketball/summary";

#[derive(serde::Deserialize)]
struct EspnSummary {
    header: EspnHeader,
}
#[derive(serde::Deserialize)]
struct EspnHeader {
    competitions: Vec<EspnCompetition>,
}
#[derive(serde::Deserialize)]
struct EspnCompetition {
    date: String,
}

/// ESPN's Eastern date for each event, `None` or absent where the summary
/// could not be read. One call per event, ESPN's free public API, stopping at
/// the first refusal.
async fn espn_dates(events: &[String]) -> Result<HashMap<String, Option<NaiveDate>>> {
    let http = reqwest::Client::builder()
        .user_agent("cstat/0.1")
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .context("building the ESPN HTTP client")?;
    let mut out = HashMap::new();
    for event in events {
        let fetched = async {
            http.get(ESPN_SUMMARY_URL)
                .query(&[("event", event.as_str())])
                .send()
                .await?
                .error_for_status()?
                .json::<EspnSummary>()
                .await
        }
        .await;
        let date = match fetched {
            Ok(s) => s
                .header
                .competitions
                .first()
                .and_then(|c| espn_date(&c.date)),
            Err(e) => {
                warn!(event, error = %e, "cbbd schedule: ESPN summary failed");
                // A refusal answers every event the same way: stop, and let
                // the rest stay unconfirmed, which holds them back
                // ([`confirm_with_espn`], `crate::espn`).
                if crate::espn::is_refused(&e) {
                    warn!(
                        unconfirmed = events.len() - out.len(),
                        "cbbd schedule: ESPN refused; checking no more events"
                    );
                    break;
                }
                None
            }
        };
        out.insert(event.clone(), date);
    }
    Ok(out)
}

/// ESPN's `2027-01-11T00:00Z` (UTC, minutes) as an Eastern date.
fn espn_date(raw: &str) -> Option<NaiveDate> {
    let utc = chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%MZ")
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%SZ"))
        .ok()?
        .and_utc();
    Some(crate::eastern_datetime(utc).date())
}

/// Whether a created game's stored values differ from CBBD's listing of it.
fn differs(g: &OurGame, l: &Listing) -> bool {
    (
        g.game_date,
        g.home_team_id,
        g.away_team_id,
        g.is_neutral_site,
    ) != (l.date, l.home, l.away, l.neutral)
        || (l.tip_time.is_some() && g.tip_time != l.tip_time)
}

/// What one run did.
#[derive(Debug, Default)]
pub struct ScheduleReport {
    pub from: Option<NaiveDate>,
    pub to: Option<NaiveDate>,
    pub dry_run: bool,
    pub windows: usize,
    pub complete: bool,
    pub listed: usize,
    pub matched: usize,
    pub matched_by_teams: usize,
    pub created: usize,
    pub moved: usize,
    pub pruned: usize,
    /// Prunes held because something hangs off the game.
    pub prune_held: usize,
    pub prune_note: Option<String>,
    pub excluded_removed: u64,
    pub excluded_held: u64,
    pub unmapped: usize,
    pub excluded_listings: usize,
    pub ambiguous: usize,
    pub held_back: Vec<String>,
    /// NatStat games moved to CBBD's date (`label: from -> to`).
    pub dates_fixed: Vec<String>,
    /// Games created (`label`).
    pub created_games: Vec<String>,
    /// Events whose ESPN date was read to confirm a change.
    pub espn_checked: usize,
    pub date_disagreements: Vec<String>,
    pub calls_remaining: Option<i64>,
}

impl ScheduleReport {
    pub fn written(&self) -> usize {
        self.created
            + self.moved
            + self.pruned
            + self.dates_fixed.len()
            + self.excluded_removed as usize
    }

    /// The ledger notes: counts, then the first few of each list.
    pub fn notes(&self) -> String {
        let mut s = format!(
            "{} listed, {} on games of ours by event, {} by teams; {} created, {} moved, {} pruned{}; \
             {} held back as possibly ours, {} with a side not ours; \
             {} NatStat dates corrected, {} left as disagreements; {} excluded removed",
            self.listed,
            self.matched,
            self.matched_by_teams,
            self.created,
            self.moved,
            self.pruned,
            if self.prune_held > 0 {
                format!(" ({} kept, rows hang off them)", self.prune_held)
            } else {
                String::new()
            },
            self.held_back.len(),
            self.unmapped,
            self.dates_fixed.len(),
            self.date_disagreements.len(),
            self.excluded_removed,
        );
        if let Some(n) = &self.prune_note {
            let _ = write!(s, "; {n}");
        }
        for (what, list) in [
            ("created", &self.created_games),
            ("corrected", &self.dates_fixed),
            ("date", &self.date_disagreements),
            ("held", &self.held_back),
        ] {
            if !list.is_empty() {
                let shown: Vec<&str> = list.iter().take(NOTE_SAMPLES).map(String::as_str).collect();
                let _ = write!(s, "; {what}: {}", shown.join(" | "));
            }
        }
        if let Some(n) = self.calls_remaining {
            let _ = write!(s, "; {n} CBBD calls left this month");
        }
        s
    }

    pub fn summary(&self) -> String {
        let mut s = format!(
            "cbbd schedule {}..{}{}\n",
            self.from.map(|d| d.to_string()).unwrap_or_default(),
            self.to.map(|d| d.to_string()).unwrap_or_default(),
            if self.dry_run {
                " (dry run, nothing written)"
            } else {
                ""
            }
        );
        let _ = writeln!(
            s,
            "  CBBD: {} games in {} windows{}; on games of ours: {} by ESPN event, {} by teams ({} claimed by two, skipped)",
            self.listed,
            self.windows,
            if self.complete {
                ""
            } else {
                ", a window may be truncated"
            },
            self.matched,
            self.matched_by_teams,
            self.ambiguous
        );
        let _ = writeln!(
            s,
            "  created {}, moved {}, pruned {}{}",
            self.created,
            self.moved,
            self.pruned,
            if self.prune_held > 0 {
                format!(" ({} kept: rows hang off them)", self.prune_held)
            } else {
                String::new()
            }
        );
        if let Some(n) = &self.prune_note {
            let _ = writeln!(s, "  {n}");
        }
        let _ = writeln!(
            s,
            "  not created: {} with a side not ours, {} on the exclusion list, {} that may already be ours",
            self.unmapped,
            self.excluded_listings,
            self.held_back.len()
        );
        let _ = writeln!(
            s,
            "  excluded games removed: {} ({} kept, they have box rows)",
            self.excluded_removed, self.excluded_held
        );
        if self.espn_checked > 0 {
            let _ = writeln!(
                s,
                "  {} changes checked against ESPN's date before writing",
                self.espn_checked
            );
        }
        for (title, list) in [
            ("games created", &self.created_games),
            ("NatStat games moved to CBBD's date", &self.dates_fixed),
            (
                "NatStat games CBBD lists on another date, not moved",
                &self.date_disagreements,
            ),
            ("held back as possibly ours", &self.held_back),
        ] {
            if !list.is_empty() {
                let _ = writeln!(s, "  {title} ({}):", list.len());
                for l in list.iter().take(40) {
                    let _ = writeln!(s, "    {l}");
                }
            }
        }
        match self.calls_remaining {
            Some(n) => {
                let _ = writeln!(s, "  {n} CBBD calls left this month");
            }
            None => s.push_str("  no CBBD call made (all cached)\n"),
        }
        s
    }
}

/// How [`apply`] checks the planned changes against ESPN.
pub enum Confirm {
    /// Read each changed event's date from ESPN (the nightly and the CLI).
    Espn,
    /// Use these ESPN dates (tests).
    Trusted(HashMap<String, Option<NaiveDate>>),
    /// Write the plan unchecked (tests of the writes themselves).
    Off,
}

/// Refresh `season`'s schedule from CBBD, from `today` to the season's end.
pub async fn run(
    pool: &PgPool,
    client: &CbbdClient,
    season: i32,
    today: NaiveDate,
    dry_run: bool,
) -> Result<ScheduleReport> {
    let end = season_end(season);
    let mut report = ScheduleReport {
        from: Some(today),
        to: Some(end),
        dry_run,
        complete: true,
        ..ScheduleReport::default()
    };
    if today > end {
        info!(season, %today, "cbbd schedule: the season's schedule is over");
        return Ok(report);
    }

    let teams: Vec<TeamInfo> = client
        .get("/teams", &[], Some(TEAMS_CACHE_TTL_SECS))
        .await
        .context("CBBD /teams")?;
    let espn_of: HashMap<i32, String> = teams
        .into_iter()
        .filter_map(|t| Some((t.id, t.source_id?)))
        .collect();
    let ours_by_espn: HashMap<String, Uuid> = sqlx::query_as::<_, (Uuid, String)>(
        "SELECT id, espn_id FROM teams WHERE season = $1 AND espn_id IS NOT NULL",
    )
    .bind(season)
    .fetch_all(pool)
    .await
    .context("loading our teams' ESPN ids")?
    .into_iter()
    .map(|(id, e)| (e, id))
    .collect();
    let team = |cbbd: Option<i32>| {
        cbbd.and_then(|c| espn_of.get(&c))
            .and_then(|e| ours_by_espn.get(e))
            .copied()
    };

    // `/games` over the rest of the season, in windows under the response cap.
    let mut listings: Vec<Listing> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut doubled: HashSet<String> = HashSet::new();
    let mut from = today;
    while from <= end {
        let to = (from + Duration::days(FETCH_CHUNK_DAYS - 1)).min(end);
        let query = [
            ("season", season.to_string()),
            ("startDateRange", from.to_string()),
            // `endDateRange` excludes its own date, and a late tip on `to` is
            // already the next UTC day; Eastern dates filter the extra out.
            ("endDateRange", (to + Duration::days(2)).to_string()),
        ];
        let games: Vec<Game> = client
            .get("/games", &query, Some(CACHE_TTL_SECS))
            .await
            .with_context(|| format!("CBBD /games {from}..{to}"))?;
        report.windows += 1;
        if games.len() >= RESULT_CAP {
            warn!(%from, %to, rows = games.len(), "CBBD /games may be truncated");
            report.complete = false;
        }
        for g in games {
            let date = crate::eastern_datetime(g.start_date).date();
            let Some(event) = g.source_id.clone() else {
                continue;
            };
            if !(from..=to).contains(&date) {
                continue;
            }
            if !seen.insert(event.clone()) {
                doubled.insert(event);
                continue;
            }
            listings.push(listing(&g, event, &team));
        }
        from = to + Duration::days(1);
    }
    // An event CBBD lists twice cannot be placed; leave it to a later night.
    listings.retain(|l| !doubled.contains(&l.event));
    report.calls_remaining = client.calls_remaining();

    apply(pool, season, &listings, today, &mut report, Confirm::Espn).await?;
    info!(?report, "cbbd schedule done");
    Ok(report)
}

/// Plan and write `listings` (CBBD's games from `today` on, one per event)
/// against the stored season. `report` carries the fetch's `complete` and
/// `dry_run` in, and the plan's counts out. The half of [`run`] that needs no
/// CBBD call, so tests drive it directly.
pub async fn apply(
    pool: &PgPool,
    season: i32,
    listings: &[Listing],
    today: NaiveDate,
    report: &mut ScheduleReport,
    confirm: Confirm,
) -> Result<()> {
    let ours: Vec<OurGame> = sqlx::query_as(
        "SELECT g.id, g.natstat_id, g.game_date, g.home_team_id, g.away_team_id, \
                (g.home_score IS NOT NULL OR g.away_score IS NOT NULL) AS scored, \
                g.espn_id, b.source_event_id AS broadcast_event, g.tip_time, \
                g.is_neutral_site, g.is_conference, g.date_source \
         FROM games g LEFT JOIN game_broadcasts b ON b.game_id = g.id \
         WHERE g.season = $1 AND g.game_date >= $2",
    )
    .bind(season)
    .bind(today - Duration::days(crate::gap_fill::CREATE_SAME_PAIR_DAYS))
    .fetch_all(pool)
    .await
    .context("loading the season's games")?;

    let mut p = plan(listings, &ours, today, report.complete);
    match confirm {
        Confirm::Espn => {
            let events = events_to_confirm(&p);
            report.espn_checked = events.len();
            let dates = espn_dates(&events).await?;
            confirm_with_espn(&mut p, &dates);
        }
        Confirm::Trusted(dates) => confirm_with_espn(&mut p, &dates),
        Confirm::Off => {}
    }
    report.listed = p.listed;
    report.matched = p.matched;
    report.matched_by_teams = p.matched_by_teams;
    report.unmapped = p.unmapped;
    report.excluded_listings = p.excluded;
    report.ambiguous = p.ambiguous;
    report.prune_note = p.prune_note.clone();
    report.held_back = p.held_back.clone();
    report.date_disagreements = p.date_disagreements.clone();
    report.dates_fixed = p.date_fixes.iter().map(|f| f.note.clone()).collect();
    report.created_games = p.creates.iter().map(|l| l.label.clone()).collect();

    let dry_run = report.dry_run;
    write(pool, season, &p, dry_run, report).await
}

/// A CBBD game as a [`Listing`].
fn listing(g: &Game, event: String, team: &impl Fn(Option<i32>) -> Option<Uuid>) -> Listing {
    let at = crate::eastern_datetime(g.start_date);
    let name = |n: &Option<String>| n.clone().unwrap_or_else(|| "?".into());
    Listing {
        label: format!(
            "{} {} at {}",
            at.date(),
            name(&g.away_team),
            name(&g.home_team)
        ),
        event,
        date: at.date(),
        tip_time: (g.start_time_tbd != Some(true)).then(|| at.time()),
        home: team(g.home_team_id),
        away: team(g.away_team_id),
        neutral: g.neutral_site.unwrap_or(false),
        conference: g.conference_game,
        status: g.status.clone().unwrap_or_default().to_ascii_lowercase(),
        venue: g.venue.clone(),
    }
}

/// Apply `p` in one transaction: excluded games, creates, moves, prunes. A dry
/// run rolls it back, so its counts are what a real run would write.
async fn write(
    pool: &PgPool,
    season: i32,
    p: &Plan,
    dry_run: bool,
    report: &mut ScheduleReport,
) -> Result<()> {
    let mut tx = pool.begin().await?;
    (report.excluded_removed, report.excluded_held) = remove_excluded(&mut tx)
        .await
        .context("removing excluded games")?;

    if !p.creates.is_empty() {
        let c = &p.creates;
        report.created = sqlx::query(
            "INSERT INTO games (id, natstat_id, season, game_date, home_team_id, away_team_id, \
                 is_neutral_site, is_conference, tip_time, venue, espn_id) \
             SELECT gen_random_uuid(), $2 || u.event, $1, u.game_date, u.home, u.away, \
                    u.neutral, u.conf, u.tip, u.venue, u.event \
             FROM UNNEST($3::text[], $4::date[], $5::uuid[], $6::uuid[], $7::bool[], \
                         $8::bool[], $9::time[], $10::text[]) \
                  AS u(event, game_date, home, away, neutral, conf, tip, venue) \
             ON CONFLICT DO NOTHING",
        )
        .bind(season)
        .bind(CBBD_CREATED_PREFIX)
        .bind(c.iter().map(|l| l.event.clone()).collect::<Vec<_>>())
        .bind(c.iter().map(|l| l.date).collect::<Vec<_>>())
        .bind(c.iter().map(|l| l.home).collect::<Vec<_>>())
        .bind(c.iter().map(|l| l.away).collect::<Vec<_>>())
        .bind(c.iter().map(|l| l.neutral).collect::<Vec<_>>())
        .bind(c.iter().map(|l| l.conference).collect::<Vec<_>>())
        .bind(c.iter().map(|l| l.tip_time).collect::<Vec<_>>())
        .bind(c.iter().map(|l| l.venue.clone()).collect::<Vec<_>>())
        .execute(&mut *tx)
        .await
        .context("creating games")?
        .rows_affected() as usize;
    }

    if !p.moves.is_empty() {
        let m = &p.moves;
        report.moved = sqlx::query(
            "UPDATE games g SET game_date = u.game_date, home_team_id = u.home, \
                 away_team_id = u.away, is_neutral_site = u.neutral, \
                 tip_time = COALESCE(u.tip, g.tip_time), updated_at = now() \
             FROM UNNEST($1::uuid[], $2::date[], $3::uuid[], $4::uuid[], $5::bool[], $6::time[]) \
                  AS u(id, game_date, home, away, neutral, tip) \
             WHERE g.id = u.id AND starts_with(g.natstat_id, $7) \
               AND g.home_score IS NULL AND g.away_score IS NULL",
        )
        .bind(m.iter().map(|x| x.id).collect::<Vec<_>>())
        .bind(m.iter().map(|x| x.to.date).collect::<Vec<_>>())
        .bind(m.iter().map(|x| x.to.home).collect::<Vec<_>>())
        .bind(m.iter().map(|x| x.to.away).collect::<Vec<_>>())
        .bind(m.iter().map(|x| x.to.neutral).collect::<Vec<_>>())
        .bind(m.iter().map(|x| x.to.tip_time).collect::<Vec<_>>())
        .bind(CBBD_CREATED_PREFIX)
        .execute(&mut *tx)
        .await
        .context("moving created games")?
        .rows_affected() as usize;
    }

    if !p.date_fixes.is_empty() {
        let f = &p.date_fixes;
        let fixed = sqlx::query(
            "UPDATE games g SET game_date = u.game_date, date_source = 'cbbd', updated_at = now() \
             FROM UNNEST($1::uuid[], $2::date[]) AS u(id, game_date) \
             WHERE g.id = u.id AND NOT starts_with(coalesce(g.natstat_id, ''), $3) \
               AND g.home_score IS NULL AND g.away_score IS NULL",
        )
        .bind(f.iter().map(|x| x.id).collect::<Vec<_>>())
        .bind(f.iter().map(|x| x.to).collect::<Vec<_>>())
        .bind(CBBD_CREATED_PREFIX)
        .execute(&mut *tx)
        .await
        .context("moving NatStat games to CBBD's date")?
        .rows_affected() as usize;
        if fixed != f.len() {
            warn!(
                planned = f.len(),
                fixed, "some NatStat games changed under the date fix and were left alone"
            );
        }
    }

    if !p.prunes.is_empty() {
        let ids: Vec<Uuid> = p.prunes.iter().map(|(id, _)| *id).collect();
        let blocked = PRUNE_BLOCKERS
            .iter()
            .map(|t| format!("EXISTS (SELECT 1 FROM {t} x WHERE x.game_id = g.id)"))
            .collect::<Vec<_>>()
            .join(" OR ");
        report.pruned = sqlx::query_scalar::<_, i64>(&format!(
            "WITH doomed AS ( \
                 SELECT g.id FROM games g \
                 WHERE g.id = ANY($1) AND starts_with(g.natstat_id, $2) \
                   AND g.home_score IS NULL AND g.away_score IS NULL AND NOT ({blocked}) \
             ), \
             s AS (DELETE FROM schedules WHERE game_id IN (SELECT id FROM doomed)), \
             d AS (DELETE FROM games WHERE id IN (SELECT id FROM doomed) RETURNING 1) \
             SELECT count(*) FROM d"
        ))
        .bind(&ids)
        .bind(CBBD_CREATED_PREFIX)
        .fetch_one(&mut *tx)
        .await
        .context("pruning created games")? as usize;
        report.prune_held = ids.len() - report.pruned;
        for (_, why) in &p.prunes {
            info!(why, dry_run, "cbbd schedule: pruning a created game");
        }
    }

    if dry_run {
        tx.rollback().await?;
    } else {
        tx.commit().await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use cstat_core::source_ids::cbbd_created_id as created_id;

    fn d(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }
    fn t(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn listing(event: &str, date: &str, home: u128, away: u128) -> Listing {
        Listing {
            event: event.into(),
            date: d(date),
            tip_time: NaiveTime::from_hms_opt(19, 0, 0),
            home: Some(t(home)),
            away: Some(t(away)),
            neutral: false,
            conference: Some(false),
            status: "scheduled".into(),
            venue: None,
            label: format!("{date} {away} at {home}"),
        }
    }

    fn game(id: u128, natstat: &str, date: &str, home: u128, away: u128) -> OurGame {
        OurGame {
            id: t(id),
            natstat_id: Some(natstat.into()),
            game_date: d(date),
            home_team_id: Some(t(home)),
            away_team_id: Some(t(away)),
            scored: false,
            espn_id: None,
            broadcast_event: None,
            tip_time: None,
            is_neutral_site: false,
            is_conference: Some(false),
            date_source: None,
        }
    }

    const TODAY: &str = "2026-12-01";

    #[test]
    fn a_listing_on_no_game_of_ours_is_created() {
        let p = plan(&[listing("e1", "2026-12-10", 1, 2)], &[], d(TODAY), true);
        assert_eq!(p.creates.len(), 1);
        assert_eq!(p.creates[0].event, "e1");
    }

    #[test]
    fn a_listing_matched_by_event_is_not_created_again() {
        let mut g = game(10, "1517000", "2026-12-10", 1, 2);
        g.broadcast_event = Some("e1".into());
        let p = plan(&[listing("e1", "2026-12-10", 1, 2)], &[g], d(TODAY), true);
        assert!(p.creates.is_empty());
        assert_eq!(p.matched, 1);
    }

    #[test]
    fn natstats_game_beyond_the_broadcast_window_matches_by_teams() {
        // NatStat has the game with no ESPN event yet, a day off CBBD's date:
        // the same game, moved to CBBD's date, never a second copy.
        let ours = [game(10, "1517000", "2026-12-21", 1, 2)];
        let p = plan(&[listing("e1", "2026-12-20", 2, 1)], &ours, d(TODAY), true);
        assert!(p.creates.is_empty());
        assert!(p.held_back.is_empty());
        assert_eq!(p.matched_by_teams, 1);
        assert_eq!(p.date_fixes.len(), 1);
        assert_eq!(p.date_fixes[0].to, d("2026-12-20"));
    }

    #[test]
    fn a_natstat_date_is_left_alone_when_the_fix_is_not_safe() {
        // Too far apart to be one game's wrong date.
        let far = [game(10, "1517000", "2026-12-20", 1, 2)];
        let p = plan(&[listing("e1", "2026-12-15", 1, 2)], &far, d(TODAY), true);
        assert!(p.date_fixes.is_empty());
        assert_eq!(p.date_disagreements.len(), 1);
        // A team already has a game of ours on CBBD's date.
        let booked = [
            game(10, "1517000", "2026-12-20", 1, 2),
            game(11, "1517001", "2026-12-19", 1, 3),
        ];
        let ls = [
            listing("e1", "2026-12-19", 1, 2),
            listing("e2", "2026-12-19", 1, 3),
        ];
        let p = plan(&ls, &booked, d(TODAY), true);
        assert!(p.date_fixes.is_empty());
        assert!(p.date_disagreements[0].contains("already has a game"));
        // The pair has two games of ours that week: which one CBBD means is
        // not certain enough to move either.
        let two = [
            game(10, "1517000", "2026-12-14", 1, 2),
            game(11, "1517001", "2026-12-18", 2, 1),
        ];
        let p = plan(&[listing("e1", "2026-12-15", 1, 2)], &two, d(TODAY), true);
        assert!(p.date_fixes.is_empty());
        assert_eq!(p.date_disagreements.len(), 1);
    }

    #[test]
    fn a_pair_meeting_twice_in_a_week_matches_the_nearer_game() {
        // A conference game on the 5th and a rematch on the 10th: CBBD's
        // listing of the rematch is the 10th's game, not a moved 5th.
        let ours = [
            game(10, "1517000", "2026-12-05", 1, 2),
            game(11, "1517001", "2026-12-10", 2, 1),
        ];
        let p = plan(&[listing("e1", "2026-12-10", 1, 2)], &ours, d(TODAY), true);
        assert_eq!(p.matched_by_teams, 1);
        assert!(
            p.date_disagreements.is_empty(),
            "{:?}",
            p.date_disagreements
        );
    }

    #[test]
    fn a_neighbour_cbbd_also_lists_does_not_hold_back_a_new_game() {
        // Team 1 plays team 3 on the 19th (ours, and CBBD lists it too), and a
        // new game against team 2 on the 20th that only CBBD has.
        let ours = [game(10, "1517000", "2026-12-19", 1, 3)];
        let ls = [
            listing("e0", "2026-12-19", 1, 3),
            listing("e1", "2026-12-20", 1, 2),
        ];
        let p = plan(&ls, &ours, d(TODAY), true);
        assert_eq!(p.creates.len(), 1, "{:?}", p.held_back);
        assert_eq!(p.creates[0].event, "e1");
    }

    #[test]
    fn a_neighbour_cbbd_does_not_list_holds_back_a_new_game() {
        // Our team-1 game on the 19th is not in CBBD: it may be the 20th's
        // game under a wrong opponent, so nothing is created.
        let ours = [game(10, "1517000", "2026-12-19", 1, 3)];
        let p = plan(&[listing("e1", "2026-12-20", 1, 2)], &ours, d(TODAY), true);
        assert!(p.creates.is_empty());
    }

    #[test]
    fn two_listings_of_one_pair_in_a_week_create_one_game() {
        let ls = [
            listing("e1", "2026-12-10", 1, 2),
            listing("e2", "2026-12-12", 2, 1),
        ];
        let p = plan(&ls, &[], d(TODAY), true);
        assert_eq!(p.creates.len(), 1);
    }

    #[test]
    fn past_unscheduled_and_unmapped_listings_are_not_created() {
        let mut off = listing("e2", "2026-12-10", 1, 2);
        off.status = "postponed".into();
        let mut unmapped = listing("e3", "2026-12-11", 3, 4);
        unmapped.away = None;
        let ls = [listing("e1", "2026-11-30", 1, 2), off, unmapped];
        let p = plan(&ls, &[], d(TODAY), true);
        assert!(p.creates.is_empty());
        assert_eq!(p.unmapped, 1);
    }

    #[test]
    fn a_created_game_follows_cbbd_and_a_natstat_game_gets_cbbds_date() {
        let mut created = game(10, &created_id("e1"), "2026-12-10", 1, 2);
        created.espn_id = Some("e1".into());
        let mut natstat = game(11, "1517000", "2026-12-12", 3, 4);
        natstat.broadcast_event = Some("e2".into());
        let ls = [
            listing("e1", "2026-12-11", 1, 2),
            listing("e2", "2026-12-13", 3, 4),
        ];
        let p = plan(&ls, &[created, natstat], d(TODAY), true);
        assert_eq!(p.moves.len(), 1);
        assert_eq!(p.moves[0].id, t(10));
        assert_eq!(p.moves[0].to.date, d("2026-12-11"));
        assert_eq!(p.date_fixes.len(), 1);
        assert_eq!(p.date_fixes[0].id, t(11));
        assert!(p.date_disagreements.is_empty());
        assert!(p.prunes.is_empty());
    }

    #[test]
    fn a_created_game_is_pruned_when_called_off_or_gone_but_never_a_natstat_one() {
        let mut postponed = game(10, &created_id("e1"), "2026-12-10", 1, 2);
        postponed.espn_id = Some("e1".into());
        let mut gone = game(11, &created_id("e9"), "2026-12-11", 3, 4);
        gone.espn_id = Some("e9".into());
        let natstat_gone = game(12, "1517000", "2026-12-11", 5, 6);
        let mut l = listing("e1", "2026-12-10", 1, 2);
        l.status = "postponed".into();
        let p = plan(&[l], &[postponed, gone, natstat_gone], d(TODAY), true);
        let pruned: HashSet<Uuid> = p.prunes.iter().map(|(id, _)| *id).collect();
        assert_eq!(pruned, HashSet::from([t(10), t(11)]));
    }

    #[test]
    fn an_incomplete_fetch_prunes_nothing_vanished() {
        let mut gone = game(11, &created_id("e9"), "2026-12-11", 3, 4);
        gone.espn_id = Some("e9".into());
        let p = plan(&[], &[gone], d(TODAY), false);
        assert!(p.prunes.is_empty());
        assert!(p.prune_note.is_some());
    }

    #[test]
    fn a_mass_disappearance_is_refused_as_a_bad_response() {
        let ours: Vec<OurGame> = (0..30u128)
            .map(|i| {
                let mut g = game(
                    100 + i,
                    &created_id(&format!("e{i}")),
                    "2026-12-15",
                    i,
                    i + 50,
                );
                g.espn_id = Some(format!("e{i}"));
                g
            })
            .collect();
        let p = plan(&[], &ours, d(TODAY), true);
        assert!(p.prunes.is_empty());
        assert!(p.prune_note.unwrap().contains("over the cap"));
    }

    #[test]
    fn only_changes_espn_confirms_are_kept() {
        // A NatStat game one day off, a two-day "fix" ESPN contradicts (the
        // CAA case), and a new game ESPN could not be read for.
        let mut ok = game(10, "1517000", "2026-12-12", 1, 2);
        ok.broadcast_event = Some("e1".into());
        let mut stale = game(11, "1517001", "2026-12-15", 3, 4);
        stale.broadcast_event = Some("e2".into());
        let ls = [
            listing("e1", "2026-12-13", 1, 2),
            listing("e2", "2026-12-13", 3, 4),
            listing("e3", "2026-12-20", 5, 6),
        ];
        let mut p = plan(&ls, &[ok, stale], d(TODAY), true);
        assert_eq!(p.date_fixes.len(), 2);
        assert_eq!(p.creates.len(), 1);
        assert_eq!(events_to_confirm(&p), vec!["e1", "e2", "e3"]);
        let espn = HashMap::from([
            ("e1".to_string(), Some(d("2026-12-13"))),
            ("e2".to_string(), Some(d("2026-12-15"))),
            ("e3".to_string(), None),
        ]);
        confirm_with_espn(&mut p, &espn);
        assert_eq!(p.date_fixes.len(), 1);
        assert_eq!(p.date_fixes[0].id, t(10));
        assert!(p.date_disagreements[0].contains("ESPN has 2026-12-15"));
        assert!(p.creates.is_empty());
        assert!(p.held_back[0].contains("ESPN could not confirm"));
    }

    #[test]
    fn espns_utc_kickoff_reads_as_the_eastern_date() {
        // 7 PM Eastern on Jan 10 is midnight UTC on Jan 11.
        assert_eq!(espn_date("2027-01-11T00:00Z"), Some(d("2027-01-10")));
        assert_eq!(espn_date("2027-01-11T17:00Z"), Some(d("2027-01-11")));
        assert_eq!(espn_date("garbage"), None);
    }

    #[test]
    fn an_event_two_games_claim_is_skipped() {
        let mut a = game(10, "1517000", "2026-12-10", 1, 2);
        a.broadcast_event = Some("e1".into());
        let mut b = game(11, "1517001", "2026-12-10", 1, 2);
        b.espn_id = Some("e1".into());
        let p = plan(
            &[listing("e1", "2026-12-10", 1, 2)],
            &[a, b],
            d(TODAY),
            true,
        );
        assert_eq!(p.ambiguous, 1);
        assert!(p.creates.is_empty());
    }
}
