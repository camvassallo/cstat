# Deploying the in-season nightly ingest (Railway cron)

This is the operational runbook for **M2** of `docs/in_season_ingest_plan.md`:
running `cstat-ingest nightly` unattended on Railway, with health + alerting.

The serving-critical refresh runs **directly against prod** on Railway; the
heavy/local-only jobs stay on the laptop and push only their derived tables via
`scripts/sync_to_prod.sh --tables …` (see "Local heavy jobs" below).

## What runs nightly

`cstat-ingest nightly` (`SeasonIngester::nightly`) refreshes the full
served-critical input set in dependency order and records every step to the
`ingest_runs` ledger:

```
preflight   (connectivity probe — records a step, never gates control flow)
games → player_perfs → team_perfs   (NatStat box scores — a failure degrades, CBBD stands in)
forecasts → lines → elo → torvik → torvik_games   (best-effort — logged, run continues)
transfers_{year}                    (247 portal, 2 class years — best-effort)
transfer_resolve                    (portal row → player join, 2 class years)
recruits_{year} → recruit_commits_{year}   (247 recruits, 2 class years — best-effort)
recruit_resolve                     (recruit → team / player joins, 3 class years)
schedule_refresh                    (full-season games feed; + forecast season pre-flip)
broadcasts → espn_lines
cbbd_shadow → espn_ids → cbbd_plays → gap_fill (→ torvik_relink)   (CBBD block — best-effort, deadline-bound)
box_scores    (served-critical verdict: NatStat, CBBD, or no source)
source_parity (NatStat-vs-CBBD comparison of the last 3 days, stored — best-effort, local only)
compute_all   (load-bearing)
projections   (forecast-season roster projections, plus the current season when it has
               no anchor at all — best-effort, needs the ONNX models)
projection_halves   (only when the current season's anchor has no AdjO/AdjD halves: fills those
               two columns and nothing else, so the anchor stays frozen — best-effort, same models)
game_projections   (completed-game projections for the current season — best-effort, same models)
upcoming_projections   (unplayed-game projections for the Schedule tab — best-effort, same models)
pregame_freeze   (freezes each untipped game's projection into pregame_projections — best-effort)
rapm   (pooled RAPM refit of the current season into player_rapm — best-effort, warns, never degrades)
invariants → row_counts   (post-compute quality gates — degrade, never abort)
```

The two 247 groups sit last on purpose: both reach a third party that owes us
nothing, and neither may degrade a game-night box-score refresh. They need no
credential — each mints a **guest** token per run off a public 247 page — and a
failure records a failed ledger step and lands in the degraded summary without
aborting. The exception is 247's bot challenge, which has stopped the guest mint
since 2026-11-06: it records the same failed steps but reports on the `warnings:`
line instead (`docs/247_api.md`). None of their steps is served-critical, so `/api/health/ingest` will
not 503 on a 247 outage. The recruit classes are shifted one year forward from
the portal's, because a recruiting class first plays in the season after it
signs; `recruit_commits_*` records **skipped** rather than failed for a class
nobody has committed to yet, which is the normal state of the far class for
much of its cycle.

`schedule_refresh` (#406) re-pulls the whole season's `games` feed (about 56
NatStat calls) so games published after the initial load reach `games` before
they are played. The `games` step only covers yesterday..today, and bracket
events have no placeholder rows, so without it a conference-tournament semifinal
first appeared on the day it tipped. It covers the current season, plus the
forecast season while that season's `teams` rows exist (the offseason before the
Nov 1 flip), and rebuilds the forecast season's `schedules` itself because
`compute_all` never touches it. Writes are one batched, diff-only statement, so
an unchanged feed writes zero rows. It never updates a game that already has a
result — played games belong to the `games` step and to `compute_all`, whose
swapped-game repairs relabel teams and scores the feed still has backwards —
and never resets the `is_neutral_site` / `is_conference` values `compute_all`
derives. A reschedule of an unplayed game moves its date. It also prunes unplayed future
games the feed no longer lists (cancellations, reschedules under a new id), but
only on a complete fetch, only games with no box score / forecast / play-by-play
/ lineup rows, and never more than 10% of the remaining schedule (floor 25); a
skipped or partial prune is written to the step's `notes`, along with the count
of team-days the feed lists twice. A failure degrades the run without aborting:
the schedule is a day stale, not wrong.

`transfer_resolve` is the portal's version of the same exception (described
next for recruits): it fills `transfers.cstat_player_id`, without which the
projection cannot place a committed transfer and leaves him at his old school.

`recruit_resolve` is the exception to "best-effort" in that group: it makes no
247 call, so it runs even when the token mint failed, and it is the only writer
of `recruits.committed_team_id` — which the roster projection selects on. A pass
that fails takes every recruit it would have resolved out of its team's
projected roster, so it records a ledger row and degrades the run instead of
logging a warning nobody reads. Its `rows` is the total resolved across both
passes and all three class years; it trends toward 0 as the backlog drains, so
a 0 on a night that ingested rows is the signal rather than the count itself.

`game_projections` materializes the pre-game projection for every **completed**
game of the current season into the table of the same name, which
`GET /api/teams/{id}` reads instead of running the model once per schedule row
(#266 — that loop was 846 database round-trips per page view and capped the
endpoint at ~3 requests/second). Best-effort by design: if it fails, the team
page falls back to projecting its schedule live — slower, never wrong — so it
must not degrade a game-night box-score refresh.

It sweeps the whole season every night rather than only the games just played.
That looks wasteful and isn't: only the CamPom channel of the point-in-time
feature vector is genuinely point-in-time, and the rest is read from the
season-aggregate tables `compute_all` has just rewritten, so a November game's
projection really does move in March. The cost is keyed on the **cutoff date**
rather than the game — every game played on a date shares one point-in-time
cohort — so a full season is ~150 rebuilds, not ~5,700. Expect tens of seconds.

Its `rows` is the number of games materialized. A **0 on a night with played
games** is the alarming reading, not a quiet one: it means the sweep completed
over nothing, and the row-count gate tracks `game_projections` for exactly that
shape.

`upcoming_projections` does the same for every **unplayed** game whose two
teams have both played, into `upcoming_game_projections`, which the Schedule
tab (`GET /api/schedule`) reads instead of running the model for a whole day's
slate per view (#429). An upcoming game reads only season-aggregate features,
so the sweep fetches each team's parts once and is seconds, not tens of them.
A row outlives its game's tipoff until the next night's `game_projections`
covers the game — in that window it is the pre-game projection. Games with a
team that has not played are not stored; the API answers them from the
preseason anchors. Best-effort on the same terms: a failure leaves last
night's rows serving, and the route projects at most 24 missing games live.
Its `rows` shrinks across the season by design, so it is not row-count gated.

`lines` writes spreads, moneylines and totals into `game_lines` (migration 063)
from NatStat's dedicated `/pointspread`, `/moneyline` and `/overunder`
endpoints, from the window's start to a week ahead. Not from `/forecasts`: that
payload stopped carrying lines with the 2026 season, and `forecasts` has written
NULL line columns since. Each market keeps its newest quote, so a re-run cannot
roll a line back. No model reads a line; a failure costs the Schedule tab's
against-the-spread record a night of quotes, which the next run's overlapping
window usually recovers. Backfill a past season with
`cstat-ingest lines --year YYYY` (the whole season, ~190 calls).

`pregame_freeze` runs after `upcoming_projections` and copies every game that
has not tipped into `pregame_projections`: its upcoming row, or the preseason
projection when a team has not played. A row is overwritten each night until
its game tips and never after, so it holds the last projection made before the
game — the only honest thing to grade, since `game_projections` is recomputed
from season aggregates that by then include the game. **A missed freeze cannot
be made up**: a game that tips before the next successful run is left with the
previous night's row, or none. Prod-written and excluded from `sync_to_prod.sh`.
Its `rows` is the number of games frozen; `missing` in the log counts untipped
games whose teams have both played but have no upcoming row.

`rapm` refits the season being played into `player_rapm` with `cstat_core::rapm`, the Rust port of `training/rapm.py`'s pooled fit (the season and the two before it, decay 0.7, lambda 2000). It reads the `lineup_stints` that `compute_all` just rebuilt, and the prior seasons from `rapm_stint_history` (migration 082), because prod holds no play-by-play for them. That table is built once on the laptop and pushed: `cstat-ingest rapm --build-history --years 2025,2026`, then `./scripts/sync_to_prod.sh --tables rapm_stint_history`. A window season in neither table fails the step with a message naming it, rather than fitting a one-season window that reads as the same number. It retires itself in 2029, when prod has its own stints for the whole window. Display only, so a failure goes on the `warnings:` line and the previous fit keeps serving; `rows` is the player rows written. It runs in about 15 seconds. Run it by hand with `cstat-ingest rapm --year YYYY [--dry-run] [--out file.csv]`.

`espn_lines` (#448) runs right after `broadcasts`, whose event matches it reuses. For last night and today it reads the spread, moneyline, total and their prices from ESPN's game summary, one call per game, into `espn_game_lines`. The record panel reads these first and falls back to `game_lines` by market, so a line reversed in the feed is replaced rather than graded. Best-effort: a failure leaves the panel on `game_lines`. Backfill with `cstat-ingest espn-lines --from YYYY-MM-DD --to YYYY-MM-DD`.

`cbbd_shadow`, `espn_ids`, `cbbd_plays` and `gap_fill` run as one block just before `compute`, after `espn_lines` (the ids map games through the ESPN events `broadcasts` matched), because `gap_fill` writes box scores that compute has to aggregate and `compute_pbp_lineups` builds lineups from the plays `cbbd_plays` writes. **The block cannot hold compute up**: `cbbd_shadow`, `espn_ids` and `cbbd_plays` share a hard 360 s deadline (`CBBD_FETCH_DEADLINE`; together they normally take about a minute, but each CBBD call may otherwise wait 180 s on a timeout and retry twice), and a step cut off there gets a failed ledger row saying so (the steps after it are recorded skipped). `gap_fill` then runs regardless, under its own 120 s bound, on whatever the shadow tables hold, since earlier nights' rows can still fill a game when tonight's fetch failed. Every failure in the block is a ledger row and never degrades or aborts the run on its own; it only matters on a night NatStat's box steps also failed, when the `box_scores` verdict after the block asks whether CBBD supplied the night (see "What a NatStat outage does" below).

`cbbd_shadow` copies the last two Eastern days' games and team and player box scores from CollegeBasketballData into the `cbbd_*` shadow tables (three calls; the per-game play-coverage rows come from `cbbd_plays`, which reads the same `/plays/date` days, so the nightly does not fetch them twice), for `gap_fill` and for `cstat-ingest source-parity` to compare against the NatStat-fed tables, the gate in `docs/natstat_migration_plan.md`. Six calls a night with `cbbd_plays`; the ledger notes record how many are left this month. Skipped when `CBBD_API_KEY` is unset; a 429 means the month's quota is spent, and the step fails without retrying. Backfill with `cstat-ingest cbbd-shadow --from YYYY-MM-DD --to YYYY-MM-DD`.

`espn_ids` runs right after `cbbd_shadow`, over the same two days, and writes ESPN's ids onto `games`, `players` and `teams` (migration 076, `docs/natstat_migration_plan.md` §3): a game's from `game_broadcasts.source_event_id`, a player's from the CBBD box line his row pairs to (by name within the game side, sides oriented by the score), a team's from the CBBD team on the sides its players paired. Reads local tables only, apart from one CBBD `/teams` call (ESPN's team ids) cached for 30 days; without `CBBD_API_KEY` it still maps games and players and skips teams. It never overwrites a stored id: a split vote, an id two rows would share in a season, or an id that differs from the stored one is listed in the ledger notes as a conflict and not written. Nothing served reads `espn_id` yet, so a failure is a failed ledger row and never degrades the run. Its `rows` is the ids written this run (zero on a re-run). Backfill or inspect conflicts with `cstat-ingest map-espn-ids --from YYYY-MM-DD --to YYYY-MM-DD`; games map for every season `broadcasts` has covered, players and teams only where the `cbbd_*` shadow tables have box scores.

`cbbd_plays` runs right after `espn_ids`, before `gap_fill`, over the same two days, and loads CollegeBasketballData's play-by-play into `play_by_play` (`docs/natstat_migration_plan.md` §4.5 step 4). From season 2027 on it **replaces NatStat's plays for every game CBBD has**, and NatStat's `playbyplay` step and CSV loader skip any game holding CBBD rows (`play_by_play.source`, migration 078), so one game's plays are never both sources. CBBD's plays carry the game clock, ESPN-linked player ids and all ten players on the floor, so `compute_pbp_lineups` builds those games' stints from the lists instead of replaying substitutions. Players resolve by id only (CBBD athlete → `cbbd_player_game_stats` → `players.espn_id`, which is why it runs after `espn_ids`); one that does not resolve keeps a NULL `player_id`, and on the floor is stored as `cbbd:<athlete id>`. A final game of ours whose score CBBD's final matches in neither order is skipped and counted in the ledger notes: its ESPN id names another game's event, and taking the plays would put that game's players in our lineups. One `/plays/date` call per UTC day (three a night, ~60 MB each), and it writes the shadow's per-game play-coverage rows from the same responses. Best-effort: a failure or the block's deadline is a failed ledger row and never degrades the run; each day commits on its own, so a cut-off run keeps the days it finished, and the night's games keep whatever plays they had. Its `rows` is the play rows written; a re-run of a window writes none (games whose plays are unchanged are left alone; a player resolved since rewrites that game). Skipped when `CBBD_API_KEY` is unset. Backfill with `cstat-ingest cbbd-plays --from YYYY-MM-DD --to YYYY-MM-DD [--dry-run]`, after `cbbd-shadow` and `map-espn-ids` for the same window. Seasons before 2027 are never read or written.


`gap_fill` (`docs/natstat_migration_plan.md` §4.5 step 3) runs right after `cbbd_plays` and fills the box scores NatStat is missing from the CBBD shadow tables, over the last seven Eastern days (`GAP_FILL_DAYS`; local tables only, so the width costs no CBBD call and a game skipped one night is retried the next). For each game final in CBBD and joined through `games.espn_id`: a game with **no** `team_game_stats` and no `player_game_stats` row gets CBBD's box, with `source = 'cbbd'` (migration 077), but only when every CBBD player line on each Division I side resolves to one of our players (by `players.espn_id`, else to a player on that team's roster with no ESPN id yet: by name or Torvik's spelling of it, then by a spelling variant, each unique on both sides; `name_match::pair_players`) and the lines add up to the side's score; a partial box is worse than none, so one unresolved player skips the game and the ledger notes count it. Team rows are the player sums, never CBBD's team line (which adds team rebounds, team turnovers and bench technicals). Sides are oriented by our score, or by which of our teams the lines' players belong to, and the two must agree; a line naming a player of a third team means the game carries the wrong ESPN event, and it is skipped. A game NatStat left unplayed or stuck at an in-progress status (`H2 05:11`) gets CBBD's final score and `status = 'Final'`, with `games.score_source = 'cbbd'`; never from a CBBD score with a 0 or NULL side (CBBD lists some games `final` at 0-0), never over a score of ours that disagrees. The NatStat `games` step keeps such a game's Final until NatStat sends a final score of its own, which then replaces CBBD's and clears `score_source`. **NatStat stays primary**: the perf steps delete the `cbbd` rows of every game side they are about to write (`ingest::games::clear_cbbd_rows`), so NatStat's box replaces the fill rather than landing beside it.

`torvik_relink` runs after a `gap_fill` that created players. The Torvik step ran earlier in the night, before they existed, so it links the current season's stored Torvik rows that have no player yet with the Torvik ingest's own linker and no fetch: a created transfer's Torvik row carries the `torvik_pid` that puts his earlier seasons on his page. It never changes a stored link and never gives a player a second Torvik row; it also fills class year and height where the created player has none. Best-effort; the next night's Torvik step would make the same links. By hand: `cstat-ingest torvik-relink [--year YYYY]`.

`cbbd_schedule` (#521) runs right after `gap_fill`, under its own 180 s bound (`CBBD_SCHEDULE_DEADLINE`, outside the box-score fetch deadline, so a slow CBBD costs the schedule a night, never the box scores), and keeps the season's unplayed games current without NatStat. It reads CBBD's `/games` from today to April 15 in 30-day windows (about five calls in December, one by March, each cached six hours, so a manual re-run is free; CBBD's team list comes from the monthly cached `/teams`). A CBBD game is on a game of ours when its ESPN event is that game's `games.espn_id` or the event `broadcasts` matched to it; a NatStat game more than two weeks out has no event yet, so a CBBD game between the same two teams within a week counts as that game (the nearest meeting, since a pair can meet twice in a week). A scheduled CBBD game on no game of ours is **created** (`natstat_id` `espn:<event>`, `espn_id` the event, CBBD's orientation, Eastern date, tip time unless CBBD has none set, venue) when both teams are ours by ESPN id and nothing of ours may already be it: the gap-fill's rules, with a game of ours counted as a different game when CBBD lists it too. It **moves** a game it created when CBBD changes its date, teams or tip time, and **prunes** one CBBD postpones, cancels or stops listing (only from a complete fetch; refused past 20% of the created games, floor 10; never a game with box rows, plays, lines or forecasts on it). It **never deletes a NatStat game, and changes only its date**: NatStat lists some games a day off ESPN's date at the same tip time (Houston at Alabama on Dec 7, played Dec 8), so an unplayed NatStat game CBBD (ESPN's date) puts on another day is moved there and marked `games.date_source = 'cbbd'` (migration 081) when the match is unambiguous: within 3 days (`MAX_DATE_FIX_DAYS`), CBBD's date not passed, the only game of that pair within a week, and neither team already playing on the new date. **Every change is checked against ESPN first**: before writing, the step reads ESPN's own date for each event it would create, move or correct (the public game summary, one call per change) and writes the change only when ESPN's date equals the new one. CBBD's future dates are often stale: of the 45 corrections the first dry run on 2026-12-01 proposed, ESPN agreed with CBBD on 23 and with NatStat on 22 (CAA and Southern games two days off among them), so without this check half the moves would have put a correct game on a wrong day. A change ESPN contradicts or cannot confirm is not written and is listed in the notes. Any other disagreement is reported in the ledger notes, the schedule's parity. NatStat's `schedule_refresh` keeps a date so marked rather than moving the game back each night, leaves created games out of its prune (they were never in its feed), and adopts one when it lists the game. Both refreshes delete games on `data/excluded_games.json`, matched on the NatStat id or the ESPN event, so an exclusion lands on the first nightly after its deploy with NatStat down. Best-effort and never served-critical; skipped without `CBBD_API_KEY` and under the simulate clock. Its `rows` is games created, moved, pruned and excluded games removed (zero on an unchanged night). By hand: `cstat-ingest cbbd-schedule [--year YYYY] [--from YYYY-MM-DD] [--dry-run]`.

Since §4.5 step 5 it also **creates what NatStat never listed**. A line no player of ours matches becomes a new `players` row on that team, with `espn_id` set and `natstat_id` the placeholder `espn:<ESPN id>` (`cstat_core::source_ids`; `players.natstat_id` is `NOT NULL` and decoded as a string everywhere, so not NULL), but only when its ESPN id is held by no player of ours this season, no player on the team's roster might be him under another spelling (squashed names agree, or, for a roster player with no ESPN id yet, any name part of three letters or more is the same, a prefix of the other, or the end of the other: Xabi / Xabier, Perez-Rouzan / Rouzan), and at least three, and at least half, of the side's lines are players we already have (the guard against a game carrying the wrong ESPN event creating the other team's roster on ours). A CBBD final on no game of ours becomes a new `games` row (`natstat_id` `espn:<event>`, `espn_id` the event, `score_source = 'cbbd'`, CBBD's orientation and Eastern date) only together with its box, only when both sides are teams of ours by ESPN id (via CBBD's cached `/teams`, so a non-D1 opponent or an unmapped D1 team is never created), only when no `game_broadcasts` row already names the event, and only when nothing of ours may already be that game: no game between the same two teams within 7 days (NatStat lists some games days off), and no game of either team within 2 days that no ESPN event pins down as a different game (NatStat lists some games against the wrong opponent). **When NatStat later lists the same game or player, it adopts the created row** instead of adding a second one: the `games` step and `schedule_refresh` match a created game on the same two teams within two days and give it NatStat's id and orientation (teams, scores, box `is_home` and play-by-play sides swapped when NatStat lists it the other way round), and the perf and roster ingests give a created player of the same squashed name and team NatStat's id. A NatStat game sharing only one team with a created game, within a day and with the same final, is NatStat's wrong-opponent listing of it and is not written (`cbbd_twin` in the step's skip notes, on the warnings line). `compute`'s duplicate-player merge keeps the NatStat row over a created one and hands it the ESPN id. Its `rows` is the rows, scores, games and players written (zero on a re-run); the notes count the games and players created. Run it by hand, with a report of every skipped game and why, with `cstat-ingest gap-fill --from YYYY-MM-DD --to YYYY-MM-DD [--dry-run]`, then `cstat-ingest compute`.

`source_parity` runs right after the `box_scores` verdict, before compute, and records the NatStat-vs-CBBD comparison (`cstat-ingest source-parity`) for the last three Eastern days (`PARITY_DAYS`), the evidence for the migration's acceptance window (`docs/natstat_migration_plan.md` §5). Local tables only, no API call, bounded at 120 s. It compares NatStat's own rows only: box rows the gap-fill wrote (`source = 'cbbd'`), final scores it set (`games.score_source = 'cbbd'`) and games it created are CBBD compared with itself, so they are counted as filled by CBBD and never as agreement. Each day in the window gets a row in `source_parity_days` (games, matched to CBBD, final in NatStat but missing in CBBD, compared, identical, team-box and player-stat differences, score disagreements, CBBD-only and NatStat-only box scores, filled by CBBD, CBBD games with no game of ours), replacing the previous night's look at it, so a day's row settles on its third night; every game with a value disagreement (score, team box or player points/rebounds) gets a row in `source_parity_games` with both values, for arbitration against ESPN, and one that has since resolved is deleted. Both tables are prod-written and excluded from `sync_to_prod.sh` (migration 079). The ledger notes carry the window's totals and the first ten disagreements, with both values, capped at 2,000 characters; `rows` is the disagreement rows written. The summary carries one line, e.g. `*Parity (11-17 → 11-19):*  152/153 identical · 1 team-box diffs · 0 player diffs · 2/360 score disagreements · 214 CBBD-only · 115 filled by CBBD`. Best-effort: a failure is a failed ledger row and a `not recorded` summary line, never a degraded run. Skipped under the simulate clock. Read the stored trend with `cstat-ingest source-parity --summary-days 21`; backfill or re-record a range with `cstat-ingest source-parity --from YYYY-MM-DD --to YYYY-MM-DD --record`.

**What a NatStat outage does** (`docs/natstat_migration_plan.md` §4.5 step 5). The NatStat box steps `games`, `player_perfs` and `team_perfs` used to be load-bearing: a failure, a NatStat account suspension (`TOO_MANY_IPBLOCKS`) above all, aborted the run before compute and froze the whole site. Now each failure is a failed ledger row and a DEGRADED issue line, and the run goes on through the CBBD block and compute. Right after the block, a served-critical **`box_scores`** row records the verdict: `ok` with notes `NatStat` when NatStat's three steps succeeded; `ok` with notes `from CBBD: NatStat … failed; CBBD filled N games …` when one failed and CBBD supplied the night (a fresh `cbbd_shadow` copy and a `gap_fill` that ran to the end); `failed` when neither did. That last case also pings the heartbeat `/fail` and makes `cstat-ingest nightly` exit non-zero, which is what the abort used to do. The NatStat steps' window is not claimed as covered on such a night, so when NatStat returns, the self-heal re-pulls those dates (up to `MAX_HEAL_DAYS`) and NatStat's box replaces CBBD's, game side by game side, through `clear_cbbd_rows` and the adoption above. The other NatStat steps (`forecasts`, `lines`, `elo`, `playbyplay`, `lineups`, `schedule_refresh`, `box_heal`) fail as they always did, best-effort, and `cbbd_schedule` keeps the unplayed games current in `schedule_refresh`'s place; when the client latched an account refusal, every issue line it caused is folded into one. The fallback needs `CBBD_API_KEY` set on the cron service and CBBD quota left this month; without either, a NatStat outage is a night with no box source.

`broadcasts` (#430) runs right after `schedule_refresh`. It reads ESPN's public
scoreboard JSON (one unauthenticated call per Eastern day, yesterday through
14 days out; yesterday because the nightly runs before the tab's 6 AM rollover) and writes `game_broadcasts`: every outlet for each game, and a
confirmed tip time. The Schedule tab serves that time ahead of NatStat's, whose
wall clock is sometimes a school's local time rather than Eastern; NatStat's
time is the fallback. Since migration 076 the matched ESPN event id is also
what `espn_ids` copies onto `games.espn_id`, which `gap_fill`, `cbbd_plays` and
`espn_lines` join through, so a wrong match puts another game's box score,
plays and betting lines on ours. A listing therefore matches only the one game
of ours that day whose **both** teams it identifies, in either orientation: by
ESPN team id (`teams.espn_id`, or the id the same program carries in another
season), else by a name that keys to exactly one team of ours with no other
ESPN id tied to it, else by what at least two agreeing one-sided listings
taught; a non-D1 opponent (no team on our row) matches only a side CBBD's
cached `/teams` lists with no conference. Two games fitting one listing, or two
listings claiming one game, write nothing; and where both have a final score
the two must agree (either order), unless ESPN ids settle both teams, in which
case the game matches and the disagreement is reported as a score dispute. One
resolved team used to be enough (and taught the other), which is how Towson vs
Morgan State on 2026-11-14 took the event of Loyola Maryland at Morgan State.
Its `rows` is games matched; `notes` carries the full summary, including
**unmatched games**, which normally sit around 2% of the window (games one
source does not list, or NatStat duplicates). A jump there means matching
broke. A stored tie (the `game_broadcasts` row or `games.espn_id`) whose event
now matches another game, whose game matches another event, or whose listed
event names a team positively not in the game (or, with a side unidentified,
a different final score) is **unlinked**: the row, `games.espn_id`, the game's
`espn_game_lines` and the CBBD box rows, plays and score written through the id
are removed in the same transaction, for the later steps to redo from the
right event; a game the gap-fill created from its event is only reported. A
row is otherwise pruned only when its listing has disappeared from a
successfully fetched day; one still listed but unresolved tonight is kept,
since the sliding window changes how much the matcher can resolve. Check a
window without writing with `cstat-ingest broadcasts --from YYYY-MM-DD --to
YYYY-MM-DD --dry-run`, which lists every unlink, refusal and score dispute. Midnight is a boundary: ESPN writes a midnight tip as
11:59 PM the night before while NatStat dates it the next day, so a listing
near midnight with no game on its own day is retried on the neighbouring one,
and its Eastern date is stored with its time (`tip_date`, migration 060). The
tab files every game under the night it tips (6 AM to 6 AM Eastern), so an
after-midnight tip is listed at the end of the night before. The same match is
what the Schedule tab's and the scorebug's **live scores** join through: the
event id, plus `source_home_is_away` (migration 064), which records whether the
listing has the two teams the other way round, so each running score lands on
the right team. A game this step has not matched shows no live score, and a
failed run leaves tonight's games on last night's matches. **Never degrades the run**: a failure is a `failed`
ledger row and last night's networks keep serving. Skipped under a simulated
clock (`simulate`), which would otherwise make live requests every window. Backfill a wider window
with `cstat-ingest broadcasts --from YYYY-MM-DD --to YYYY-MM-DD`; times are
published months ahead, networks only a couple of weeks.

Window defaults to **yesterday..today (UTC)** so NatStat's overnight stat
corrections are picked up. Torvik refreshes **before** `compute_all`, so
`cam_gbpm_v3` / `pit_cam_v3` don't recompute from stale inputs (the M1
correctness fix). The served `diff_elo_rating` feature is computed inside
`compute_all` from the night's games (the in-house Elo), so it needs no feed.

**Post-compute quality gates (M5).** After a successful compute the run adds two
non-fatal gates — the served-critical chain already finished, so a gate failure
routes to the DEGRADED Slack summary rather than aborting:

- **`invariants`** — `cstat_core::invariants::check_season` (the same set the
  offline `simulate` harness runs): teams with games but NULL AdjEM, completed
  games missing a `team_game_stats` side, W-L drift, and both swapped-game
  detectors. `Error`-severity violations degrade the run; `Warning`s (source-data
  holes the pipeline faithfully reflects) only log.
- **`row_counts`** — snapshots the season-scoped row count of each served table
  (`games`, `team_game_stats`, `player_game_stats`, `team_season_stats`,
  `player_season_stats`) and compares against the prior run's snapshot in
  `ingest_run_table_counts`. In-season these only grow, so a material shrink
  (>5% **and** >25 rows) means a truncated feed or a compute that wiped rows —
  degrades the run. A **regressed snapshot is deliberately not persisted**, so
  the baseline stays at the last known-good and the gate re-fires every night
  until the counts recover; only a clean snapshot becomes the new baseline.
  If a *deliberate* shrink (e.g. an off-season rebuild pushed by
  `sync_to_prod.sh`) leaves the gate wedged — off-season counts never grow back,
  so it would degrade every night until November — rebaseline explicitly:
  `DELETE FROM ingest_run_table_counts WHERE season = <season>;` on prod, and the
  next run records a fresh baseline.

**Backfill-gap self-heal (M5).** When the window is the default (no explicit
`--from`), the run scans the ledger for the **earliest game date it has not
fully ingested**, looking back 30 days, and widens the window start to it. Every
run stamps the window it covered onto its step rows, so this is a real coverage
scan rather than a guess — the re-covered dates are a harmless idempotent
overlap. A fully-healed run stays a SUCCESS and notes the widening in its Slack
summary. An operator-supplied `--from` is never auto-widened.

**Per-game box heal.** The scan above works in whole dates, so a date whose three
box steps succeeded counts as covered even when NatStat posted one game's final
score before its box lines. That game would otherwise keep its score with no box
rows, leaving both teams a game short in W-L. After the box steps, a defaulted run
therefore reads the rows (`invariants::box_deficient_dates`: fewer
`team_game_stats` rows than resolved sides, or no `player_game_stats` rows) and
re-pulls `playerperfs` and `teamperfs` for each such date older than its window,
back 14 days. It never touches the run's window, because `lines` and `playbyplay`
ride that. It records a `box_heal` step only when it had something to do; a game
still short afterwards rides the summary's warnings line until it ages out.

A run records only the dates it actually covered — the stamped window end is
clamped to *yesterday*, because the cron fires 09:30 UTC and a given date's games
don't tip until ~23:00 UTC that day. (Without the clamp a run would claim its own
run-day, whose games hadn't been played, and every outage would silently drop
exactly one date.)

A date counts as covered only once **all three** box-score steps
(`games` → `player_perfs` → `team_perfs`) succeeded for some run. `games`
records `ok` before `player_perfs` can fail, so a run whose perfs failed
half-way must not mark its window covered — otherwise its games would sit there
with final scores and no statlines, and no later run would fix them.

Because it scans for gaps rather than tracking a high-water mark, a manual
backfill can't hide an older hole behind it: `--from 11-07 --to 11-08` run on
11-08 still leaves 11-06 visible, and the next nightly heals it. Poking at a
broken cron is safe.

The widening is **capped at 14 days** so a long off-season silence can't trigger
a months-wide NatStat pull. When an outage runs past that cap the heal is only
*partial* — the dates between the gap start and the capped window start are
**not** re-ingested, and once they fall outside the 30-day lookback nothing will
pick them up. That case **degrades the run** with a `self-heal only PARTIAL`
line naming the exact backfill to run, e.g.:

```
cstat-ingest nightly --year 2027 --from 2026-11-11 --to 2026-11-17
```

Run it (an explicit `--from` is never auto-widened, so it does exactly that
range), then confirm the next nightly is green. Until you do, the run will keep
degrading nightly and re-pulling the capped window — that noise is deliberate:
it's a real hole in the served box scores.

## The hourly refresh

`cstat-ingest hourly` keeps the Schedule tab's ESPN betting lines and listings current between nightly runs, on its own cron service. It fires at :45 past the hour from 14:45 to 04:45 UTC (9:45 AM to 11:45 PM Eastern in winter, an hour later under daylight time), which is clear of the 09:30 nightly. Create it as a new service from the same repo with start command `cstat-ingest hourly`, cron schedule `45 14-23,0-4 * * *`, no healthcheck, and `DATABASE_URL` (the private URL) and `NATSTAT_API_KEY`. It needs no `MODEL_DIR`.

```
hourly_broadcasts       today and tomorrow, Eastern; event matches, networks, tip times
hourly_espn_lines       the same days, games that have not tipped
hourly_pregame_freeze   only when the last upcoming sweep went unfrozen
```

**Two ESPN requests a run.** `hourly_espn_lines` makes no request of its own: it reads each untipped game's line from the `odds` block of the scoreboard `hourly_broadcasts` already fetched, one call per day. It used to read the game summary, one call per game every hour, and ESPN refused every Railway service from 2026-12-03 after runs of up to ~450 requests. Every ESPN loop now stops at the first 403 or 429, and after a refusal this job and the social bot's news job skip ESPN for 12 hours, recording the steps `skipped` with when they will try next (`crate::espn`). The nightly is never held back, so its one request a day is what ends the back-off. Do not route around a refusal with static IPs, rotating egress or a proxy: send less instead.

**It writes display data only: no box scores and no `compute_all`.** Compute without a fresh Torvik pull brings back stale CamPom, and a mid-slate compute would move ratings and projections for games still to tip. Finished games keep showing through live scores until the nightly stores them. NatStat's lines are the fallback and stay with the nightly's `lines` step, so this job makes no NatStat calls.

Running it twice, or alongside the nightly, is safe. Every write is an upsert that a re-run leaves unchanged unless the source moved. The two-day window means `broadcasts::run` prunes nothing, so the only deletion left is the freeze catch-up dropping a frozen row whose matchup changed, as the nightly's freeze does. Lines for a game stop updating at tipoff, and the next nightly reads the closing line over them.

`hourly_pregame_freeze` is a catch-up, not a refresh. Upcoming rows change only in the nightly, so re-freezing them would rewrite identical rows and move `captured_at`, which `backfill_played` reads. It runs only when `upcoming_projections` last succeeded after the last successful freeze.

**Step names are deliberately separate, and the ledger window is never stamped.** `/api/health/ingest` and the sync guard read freshness by step name, and the self-heal scan reads stamped windows as dates fully ingested. A shared name would let this job vouch for a dead nightly. Its steps are not served-critical and it sends no Slack alert: a failed step is a `failed` ledger row, shown by `sync_to_prod.sh --prod-status`, and the next run retries. It exits without touching anything when today and tomorrow have no unplayed games, so the cron can stay on all year.

## Railway setup

The API image already ships the `cstat-ingest` binary (see `Dockerfile`), so the
cron service reuses it — no separate build.

> **STOP — do NOT add the cron schedule to the API service.** Railway runs a
> service's *start command* on the schedule, and the API's start command
> (`cstat-api`) is a never-exiting web server — so the cron
> would just relaunch the API and the ingest would never run (`ingest_runs`
> stays empty, you'll see only API request logs). Worse, Railway **strips the
> restart policy and serverless from any service that has a cron schedule** (it
> says so in the service settings), so scheduling the API turns the live site
> into a cron job with no auto-restart — a latent outage. The cron must be its
> own **separate service**. A cron command must *exit*; `cstat-ingest nightly`
> runs ~5 min and exits, `cstat-api` never does.

1. **Create a second service** in the same Railway project as the API, from the
   same repo/image. Railway calls this a *Cron* (scheduled) service. Keep the
   API service schedule-free so it stays always-on with its restart policy.
2. **Configure it in the dashboard** (Service → Settings). Every Railway
   service here is configured in the dashboard, not from a file: Railway's
   config-as-code files are no longer read after 2026-12-01, and while they
   were, a root `railway.json` was picked up by any service whose config path
   was empty — on 2026-11-20 that silently turned this cron into a second copy
   of the web server. Keep the repo free of `railway.json` / `railway.toml` for
   that reason. (The API service's own settings: start command `cstat-api`,
   healthcheck path `/api/health` with a 30s timeout, restart on failure up to
   5 times, no cron schedule.) For this service set:
   - Start command: `cstat-ingest nightly`
   - Cron schedule: `30 9 * * *` (09:30 UTC ≈ **04:30 ET**, after NatStat's
     ~3 AM re-tabulation)
   - Healthcheck path: empty — a cron job serves nothing and must exit
   - Static outbound IPs: on (see below). NatStat suspends a key used from too
     many networks, so every NatStat caller runs from a fixed address.

   > **Do not move the schedule earlier than ~08:00 UTC.** A date's games run
   > until ~07:30 UTC the next morning, so an earlier run fetches them mid-flight
   > — partial box scores, and a coverage claim that stops the self-heal from
   > ever re-fetching them. The run checks this itself (`GAMES_SETTLE_HOUR_UTC`)
   > and **degrades** rather than failing silently, with a Slack line reading
   > `ran at 02:xx UTC, before the ~08:00 UTC settle time — …`. The fix is to
   > schedule it later; later is free, since the 09:30 slot only needs to beat
   > the first visitors of the day.
   >
   > The same check fires for a **manual** run that claims yesterday before
   > 08:00 UTC — including the `--from … --to <yesterday>` backfill shape this
   > runbook hands you below. That's not a false alarm: yesterday's games may
   > still be in flight, so the run's box scores would be partial. Re-run the
   > backfill after 08:00 UTC.
3. **Shared variables** (reference the same Postgres plugin + key as the API):
   - `DATABASE_URL` — **use the PRIVATE Postgres URL** (`${{Postgres.DATABASE_PRIVATE_URL}}`
     / the `…railway.internal` host), **not** the public `…proxy.rlwy.net` one,
     and put the cron service in the **same region as Postgres** (private
     networking is per-region). This is load-bearing, not a nicety: the nightly
     runs several large per-row DB loops (e.g. `torvik_games` upserts ~113k rows
     one statement at a time, forecasts ~5.6k). At sub-millisecond in-region
     latency that's ~2 min; over the public proxy / cross-region (~85 ms/round-trip)
     the same loops take **hours**, and the run never finishes. (Symptom seen in
     practice: games/perfs/team_perfs record in the ledger, then nothing for
     tens of minutes — it's not hung, it's crawling through round-trips.)
   - `NATSTAT_API_KEY`
   - `NATSTAT_MAX_PER_HOUR` — `2500` on the API+ tier (matches the API service)
   - `SLACK_WEBHOOK_CRON` — Slack incoming-webhook URL for `#cron-job-alerts`
     (see Alerting; legacy name `INGEST_ALERT_WEBHOOK` still works)
   - `HEARTBEAT_URL` — optional dead-man's-switch ping (see below).
   - `MODEL_DIR` — still **not required**, but no longer for the reason this
     line used to give ("the nightly job runs no ONNX inference"). Step 8b
     (`projections`) materializes the forecast season's
     `player_season_projection` / `team_preseason_projection`, and that *is*
     ONNX inference. It needs no setting because the Dockerfile copies the
     artifacts to `/app/training/models` and the image's `WORKDIR` is `/app`, so
     the repo-relative default resolves — set it only if you move them. If the
     directory is unreadable the run degrades and records a failed
     `projections` ledger step; it never aborts the box-score chain, so the
     symptom is a stale projected-players page plus a DEGRADED summary rather
     than an outage. Step 8c (`game_projections`) shares the same loaded
     `Predictor`, so an unreadable model directory fails both together.

     Step 8b normally covers **only** `season + 1`, because the current
     season's preseason anchor is a preseason artifact that should stop moving
     once games are played. It additionally covers the **current** season on
     any night that season has no `team_preseason_projection` rows *at all*
     (#382). `current_natstat_season()` rolls over on Nov 1 while NatStat's own
     rollover is theirs to schedule, so a season can reach tip-off having never
     been the forecast season on a night its teams existed — and nothing
     automated would ever write its anchor. That anchor is what
     `/api/predict`'s preseason regime and the site's landing board read, so
     the gap is not cosmetic. Fill-if-missing is a no-op on an ordinary night;
     when it fires, the ledger's `notes` for the step names both seasons and
     the summary reads `Projections: 2027 and 2028 materialized`.
   - `CF_ZONE_ID` + `CF_CACHE_PURGE_TOKEN` — optional, for instant edge purge.
     `CF_ZONE_ID` names ONE zone, and the site answers on two hosts: point it at the
     `camalytics.org` zone, where real traffic lands. The still-open `campom.org` zone
     falls back to the 5-min `Cache-Control` TTL — the right trade for a legacy host,
     rather than a second purge call in the nightly's critical path. See
     `docs/domain_migration.md`.
4. **Enable Static Outbound IPs** — Service → Settings → Networking, on the cron
   service only (the API never calls Torvik). Requires a redeploy to take effect.
   This is **not** optional hardening: barttorvik refuses Google IP space, and
   with no region pinned Railway is free to place the container on GCP, where
   every Torvik fetch 403s for that container's whole lifetime. Static egress sits
   in Railway-owned address space, which removes the provider lottery. Recreating
   this service without re-enabling the setting silently reintroduces
   intermittent, multi-day Torvik outages that look like a barttorvik problem and
   are not. Full diagnosis, the assigned addresses, and how to verify:
   `docs/torvik_egress_block.md`.

The cron service shares the API's database, so migrations (incl. `039`
`ingest_runs`) are applied by the API at boot; the nightly binary just writes to
the table.

**Manual runs / backfill.** Run a one-off catch-up on the cron service itself,
so NatStat sees the static address it already knows: set the start command to
the backfill (e.g. `cstat-ingest nightly --from 2026-11-08 --to 2026-11-10`),
trigger a run, then put `cstat-ingest nightly` back. **Do not run NatStat
commands from a laptop, `railway run` (which runs locally with the service's
env), or another service's shell**: on 2026-11-20 five networks on the key got
the account suspended for 24 hours (`TOO_MANY_IPBLOCKS`). Steps that make no
NatStat calls are safe from anywhere, for example re-reading ESPN lines into
prod:

```bash
DATABASE_URL="$PROD_DATABASE_URL" \
  cargo run --bin cstat-ingest -- espn-lines --from 2026-11-19
```

## Observability — `GET /api/health/ingest`

Reads `ingest_runs` and returns last-successful timestamp + last status per step,
plus an overall verdict:

```jsonc
{
  "status": "ok",            // "stale" if any served-critical step > 36h old
  "healthy": true,
  "stale_after_hours": 36,
  "source_not_published_grace_hours": 336,   // see below
  "last_run_at": "2026-11-09T09:34:12Z",
  "missing_critical_steps": [],
  "steps": [ { "step": "compute", "last_status": "ok",
              "last_ok_at": "…", "hours_since_ok": 6.1, "stale": false,
              "source_not_published": false }, … ]
}
```

The served-critical steps are `box_scores`, `torvik`, `torvik_games` and
`compute` (`SERVED_CRITICAL` in `crates/cstat-api/src/routes/health.rs`).
**`box_scores` replaced NatStat's `games` / `player_perfs` / `team_perfs`**
(`docs/natstat_migration_plan.md` §4.5 step 5): the nightly records it `ok`
when NatStat's three box steps succeeded, or when they failed and
CollegeBasketballData supplied the night (a fresh `cbbd_shadow` copy and a
`gap_fill` that ran), and `failed` when neither did. So a NatStat outage CBBD
covers keeps this endpoint green (the Slack post still says DEGRADED), and a
night with no box source turns it red on the usual 36h clock. NatStat's three
rows are still recorded and still listed here, just not held to the rule. Until
the first nightly writes a `box_scores` row, `games` stands in for it, so a
deploy does not turn the endpoint red for the hours before that run. `elo` left
the list with §4.5 step 6: the served Elo is the in-house rating `compute`
writes (`team_game_elo`, `team_season_stats.elo_rating`), so `compute` answers
for it, and the `elo` step only archives NatStat's log into `team_elo_games`.
Its failure is a `warnings:` line, not a DEGRADED run.

### The one exception to the 36h rule: `source_not_published` (#248)

`last_status` is normally `ok` / `failed` / `skipped`. A fourth value,
`source_not_published`, means the step ran correctly and the **upstream source
has no data for that season yet**. Today it is written only by `torvik` and
`torvik_games`.

It exists for the November season flip. `current_natstat_season()` rolls forward
on Nov 1, but barttorvik publishes the new season days-to-weeks later, and asking
it for an unpublished season gets last season's rows back (the player feed) or a
404 (the per-game file). Refusing those rows is correct — persisting 2026 players
stamped 2027 is far worse than a red light — but recording it as a *failure* of a
served-critical step meant a nightly DEGRADED post and a 503 here, every night,
for a condition with no remediation, during the exact fortnight the tipoff
checklist depends on both signals.

What it does and does not do:

- **Does not reset the freshness clock.** `last_ok_at` still points at the last
  real success, so the step is honestly reported as not-fresh.
- **Widens the staleness threshold** to 36h + `source_not_published_grace_hours`
  (14 days) while the step's *most recent* status is this one. Past that, the
  source being gone is itself the outage and this endpoint goes red.
- **Reverts instantly on any other outcome.** One ordinary `failed` mid-gap drops
  the step back to the 36h rule, exposing all the staleness accumulated in the
  meantime without waiting for a fresh success. So a real Torvik outage during
  the window is still caught.
- **In Slack**, it rides the `warnings:` line on the OK summary rather than
  turning the post DEGRADED — visible every night, not alarming.

If you see it outside early November, or on a step other than the two Torvik
ones, treat it as a real signal: barttorvik has stopped publishing a season it
previously did.

Returns **200** when healthy, **503** when stale — so an external uptime monitor
(UptimeRobot, BetterStack, etc.) flips red on a *missed* night without parsing
the body. Point a monitor at this URL; that monitor is what covers the "last
success > 36h" case, since the nightly process can only self-alert when it
actually runs. The endpoint is un-guarded (never load-shed). Do **not** wire it
as the API service's Railway healthcheck — a stale cron would then mark the API
unhealthy and restart it, coupling the live site's uptime to the ingest cadence.

## Dead-man's-switch heartbeat — `HEARTBEAT_URL`

`/api/health/ingest` catches a *stale* pipeline, but it only helps if something
polls it, and it can't distinguish "cron ran and did nothing" from "cron never
ran." The complementary signal is a **heartbeat**: the nightly pings
`HEARTBEAT_URL` (`notify::ping_heartbeat`) with these semantics —

- **success ping** (base URL) when the run **completes** its served-critical
  chain, *including a degraded run* — best-effort feed failures show up in
  `#cron-job-alerts` and shouldn't page the dead-man's-switch;
- **`…/fail`** (the healthchecks.io convention) only on a **hard abort**
  (`compute` failed) or a night with **no box-score source** (`box_scores`
  failed: NatStat's box steps failed and CollegeBasketballData did not supply
  the night), so the monitor pages immediately instead of waiting out its grace
  period. A NatStat outage CBBD covers is a success ping.

Point it at a dead-man's-switch monitor (healthchecks.io, Cronitor, Better Stack
Heartbeats) set to expect a ping each morning; it pages on exactly two things: a
**missing** ping (the cron never ran — the one failure mode the in-run Slack
alerts structurally can't cover) or a **`/fail`** ping (the run aborted). No-op
when unset; fail-soft.

Pick one or both: `/api/health/ingest` needs an HTTP poller but reports per-step
detail; `HEARTBEAT_URL` needs no poller and directly catches a skipped run.

## Alerting (Slack)

`SLACK_WEBHOOK_CRON` is a Slack incoming-webhook URL for the `#cron-job-alerts`
channel (the legacy `INGEST_ALERT_WEBHOOK` name is still accepted as a fallback).
A Slack webhook is locked to one channel, so other subsystems route to their own
channels via their own `SLACK_WEBHOOK_*` vars — see the channel registry in
`crates/cstat-ingest/src/notify.rs` (`SlackChannel`). The nightly job posts
exactly one message per run:

- **Success** (`:white_check_mark:`) — a clean run. This doubles as a heartbeat:
  seeing it confirms the cron fired and finished. It carries the **covered window
  and run duration** (a run that suddenly takes 3× as long is the shape of the
  prod-DB latency / N+1 regressions this pipeline has hit twice, and "0 games"
  means something completely different over an off-season night than over a
  healed 9-day window), box scores / ELO / forecasts / Torvik / PBP counts, the
  **compute line** (player-seasons · AdjEM · CamPom · archetypes, so a step that
  silently computed over nothing reads as zeroes rather than as "ok"), and the
  remaining rate budget. Two conditional lines: **repairs** (swapped games,
  phantom rosters, misidentified players, dedupes) appear only when non-zero, and
  **warnings** lists any `Warning`-severity invariant as `check count (sample,
  sample, +N)` — up to three samples, so a reported PBP hole names the dates to
  backfill rather than just asserting one exists. The warnings line also carries
  **dropped box-score rows** (see below) and `source_not_published` notes.
- **Degraded** (`:warning:`) — the run completed but a best-effort feed
  (forecasts / ELO / Torvik) failed, or rate-budget headroom got low. Lists each
  issue, with the same window/duration header and warnings line. **A NatStat
  outage is a degraded run, not an abort**: the NatStat box steps (`games` /
  `player_perfs` / `team_perfs`) fail, CollegeBasketballData supplies the night,
  and the box-score line adds `CBBD: N games filled (M created, K new
  players)`, with `box scores from CBBD: …` on the warnings line. When NatStat
  refused the account (a suspension such as `TOO_MANY_IPBLOCKS`, a rejected
  key), the NatStat steps it cost are folded into one issue line instead of one
  each. A night where NatStat failed **and** CBBD did not supply the night lists
  `NO box-score source this run`, pings the heartbeat `/fail`, and exits
  non-zero, as the abort it replaced did.
- **Critical** (`:rotating_light:`) — `compute` failed and the run aborted.

Unset webhook → no posts (the message is still logged). Posts are fail-soft: a
Slack outage never affects the ingest. Create the webhook at
`api.slack.com/apps → Incoming Webhooks`. If the nightly success ping becomes
noise, mute the channel rather than unsetting the var — you still want the
degraded/critical posts.

### Dropped box-score rows (#202)

The three box-score steps can write fewer rows than the feed handed them, and
until #202 that loss reached nothing at all — the upserts returned a bare
`false`, the callers counted only the successes, and the step still recorded
`ok`. Each step now tallies what it declined to write, by reason, and reports it
in two places that answer different questions:

- **`ingest_runs.notes`** carries the full breakdown, e.g.
  `skipped 36 (unknown_game=2, unresolved_team=34)`. Written by the three
  box-score steps only — every other step still records a NULL note, so a NULL
  here means "this step does not report skips", not "this step skipped nothing".
  This is the audit trail: it outlives Railway's log retention, so "what did last
  February cost us" is a SQL query rather than an archaeology project.
- **The Slack `warnings:` line** carries only the reasons that mean *we* lost
  something — `unknown_game`, `missing_identifier`, `missing_date`.

The split is the point. `unresolved_team` is the non-D1 side of a game, which we
do not store; it is non-zero on essentially every run (a normal night skips a few
dozen). Announcing that nightly would make the line worthless for the reasons
that matter, which is the failure #232 documents one channel over. The step stays
`ok` either way — it did everything the feed allowed.

**`unknown_game` is the one to act on.** In a date-range run the `games` step
covers the same window and runs first, so every perf's game should already be
stored. A non-zero count means box scores arrived with nowhere to put them:

```sql
SELECT started_at, step, rows_touched, notes
FROM ingest_runs
WHERE notes LIKE '%unknown_game%'
ORDER BY started_at DESC LIMIT 20;
```

Note what these counters do **not** cover: a row the feed never handed us at all.
Fetch-completeness is a separate gap from upsert-completeness — four games across
2015/2016/2018 were lost that way, present upstream and simply never fetched, and
it was the `completed_game_missing_team_stats` invariant that caught them, not
these counters. Re-running `update --from/--to` over the affected date refills
them.

### Error channels — `#errors-api` and `#errors-web`

Two error buckets are wired and set on the **API service** (not the cron):

- **`SLACK_WEBHOOK_ERRORS_API`** → `#errors-api`. Fires on a cstat-api
  **boot/serve failure** (bad `DATABASE_URL`, migration mismatch, missing
  `NATSTAT_API_KEY`, or an ONNX export whose meta drifted — otherwise a silent
  Railway crash-loop), on any **5xx** response, and on a **panic** in a handler.
  The 5xx tap and panic hook each have an in-process throttle (one alert / 60s)
  so a crash loop can't flood the channel. Load-shed 503s and 408 timeouts are
  deliberate backpressure and are excluded.

  The 5xx tap is also the **only place a 500's cause is recorded** (#338). The
  handlers put the failure text in the JSON body and nowhere else, and the
  service's `RUST_LOG` (`cstat_api=info,cstat_ingest=info`) excludes
  `tower_http`, so `TraceLayer`'s failure line never emits. The tap reads the
  body's `error` field back on the 5xx branch and writes a
  `cstat_api::guards: request failed` line with `method`, `target`, `status`,
  `elapsed_ms` and `cause` — that filter admits it, so no env change is needed
  — and quotes the same cause in the Slack post. When reading these: an
  `elapsed_ms` of ~15000 is the API pool's per-connection `statement_timeout`
  (`Database::connect_api`), and ~10000 is its `acquire_timeout`.
- **`SLACK_WEBHOOK_ERRORS_WEB`** → `#errors-web`. Fires when the SPA's global
  `error` / `unhandledrejection` reporter (`web/src/lib/errorReporter.ts`) posts
  an uncaught browser error to `POST /api/client-error`, which relays it. Both
  the client and the server throttle/cap so a bad deploy hitting every visitor
  can't spam Slack. Untrusted fields are length-capped server-side.

Unset webhook → no posts (message still logged). Both are fail-soft.

**Verifying the pipeline stays healthy** — `GET /api/alert-selftest?channel=api|web`
posts a labelled synthetic message to the chosen error channel on demand, so you
can confirm alerting works without waiting for a real fault (important once known
bugs are fixed). Token-gated by **`ALERT_SELFTEST_TOKEN`** on the API service; the
token goes in the **`X-Selftest-Token` header** (not the URL, so it isn't logged),
compared in constant time. Returns **404** when the token is unset or wrong (so
the endpoint isn't discoverable), and always **200** on an authorized call with a
JSON body — assert on **`posted: true`** (it reflects whether the Slack POST
actually landed, not just that the webhook var is set; `webhook_configured` and
`detail` disambiguate a miss). Example:

```bash
curl -H "X-Selftest-Token: $ALERT_SELFTEST_TOKEN" \
  "https://camalytics.org/api/alert-selftest?channel=api"
# → {"posted":true,"channel":"errors-api","webhook_configured":true,"detail":"sent"}
```

Point a scheduled check at it (e.g. weekly, asserting `posted:true`) for
continuous assurance.

### Adding a further alert channel

Because a webhook is bound to one channel, a new bucket is a new webhook + a new
env var, registered in one place:

1. In Slack, create the channel and add an Incoming Webhook to it; copy the URL.
2. In `crates/cstat-ingest/src/notify.rs`, add a `SlackChannel` variant and map
   it to a `SLACK_WEBHOOK_*` env var in `SlackChannel::env_var` (the file's
   doc-comment spells this out).
3. Set that env var on whichever service produces those messages.
4. Call `notify::post_slack(SlackChannel::TheNewOne, &msg)` from the producer.

No central wiring to touch — the registry is the single source of truth.

## Rate-budget headroom

Each run logs both the net token drawdown and the **remaining** headroom vs
`NATSTAT_MAX_PER_HOUR`, and warns (adding a degraded-alert line) when drawdown is
≥80% *or* remaining is ≤20%. The bucket refills mid-run, so remaining is the
number to watch — it trends toward 0 only if calls are outpacing the refill. A
peak March Saturday is ~40–60% of the 2500/hr ceiling, so this is a safety
tripwire, not an expected condition.

## Local heavy jobs → targeted sync

The serving nightly writes prod directly, so the laptop must **not** run a full
`sync_to_prod.sh` (its `TRUNCATE` would clobber what the cron just wrote). **This
is now enforced, not just advised** (2026-07-17): a full sync aborts with exit 3
when prod looks live — either a served-critical step succeeded within 36h, or the
calendar says in-season. `--force-full` overrides it; `--dry-run` reports the
verdict without blocking; `--tables` is never gated. If a full sync refuses and
you did not expect it, that is the guard doing its job — read the reason it
prints before reaching for the override, because a full replace in-season rolls
the live site back to whatever this laptop last computed.

To inspect prod without writing anything — no transaction, no TRUNCATE, safe at
any time, and it works even with the local DB down:

```bash
./scripts/sync_to_prod.sh --prod-status
```

It prints per-step ledger freshness, recent failed/skipped steps, exact row
counts, and what the full-sync guard would decide. Reach for this first when
answering "is the cron alive?" or "did something clobber prod?".

Push only the derived tables the heavy local jobs produce:

```bash
# after an archetype retrain, or rebuilding the RAPM prior-season history:
./scripts/sync_to_prod.sh --tables rapm_stint_history
./scripts/sync_to_prod.sh --tables player_archetypes,archetype_models
```

`--tables` validates each name against the live non-excluded set and aborts on a
typo before any write. `ingest_runs` (and the other runtime/local-only tables)
can never be selected — they're in the script's `EXCLUDED` list. **Use it only
for leaf/derived tables**: the restore is `TRUNCATE … CASCADE`, so targeting a
*referenced* table (e.g. `teams`) would cascade-wipe its dependents on prod even
though they aren't in your list. The confirmation prompt flags this in targeted
mode.

## Secret & token rotation

Every secret the nightly and API depend on, where it lives, and how to rotate it.
All are set as Railway service variables (cron service unless noted); rotating one
is: update the value → redeploy that service → verify.

| Secret | Service | Rotation cadence | Runbook |
| --- | --- | --- | --- |
| `NATSTAT_API_KEY` | cron + API | On provider reissue only | Paste the new key, redeploy. A bad key hard-aborts the nightly (step `games`) with a Slack alert. |
| `CBBD_API_KEY` | cron | On provider reissue only | CollegeBasketballData key for the `cbbd_shadow` and `cbbd_plays` steps (and the `espn_ids` step's teams). Unset skips both; `espn_ids` still maps games and players, and `gap_fill` still runs on the shadow rows already stored. One key, one monthly quota shared with any laptop use. |
| `TFS_247_JWT` | (transfers job only) | ~6–12h expiry — offseason roster work | **Auto-fetched guest token by default**; only needed for subscriber-only fields. See [`247_jwt_recapture.md`](247_jwt_recapture.md). Fail-soft: an expired token skips 247 and keeps the last snapshot. |
| `SLACK_WEBHOOK_CRON` | cron | On channel/webhook reissue | Recreate the incoming webhook for `#cron-job-alerts`, paste, redeploy. Unset = silent (fail-soft). |
| `SLACK_WEBHOOK_ERRORS_API` / `_WEB` | API | On channel/webhook reissue | Same, for `#errors-api` / `#errors-web`. |
| `ALERT_SELFTEST_TOKEN` | API | On demand | Rotate the value, redeploy, re-verify with `GET /api/alert-selftest`. |
| `HEARTBEAT_URL` | cron | On monitor reissue | Update the dead-man's-switch URL, redeploy. |
| `CF_ZONE_ID` / `CF_CACHE_PURGE_TOKEN` | cron | On Cloudflare token reissue | Update both, redeploy. Unset = the 5-min edge TTL handles freshness. |

**Operator hazard — `CSTAT_SIMULATED_DATE` must be UNSET on the cron and API
services.** A lingering value pins the serving clock: the nightly window freezes
on one past date while every monitor stays green. The nightly marks itself
degraded when it sees the var, but the safe posture is to never set it on a real
service (it's for local `simulate`/testing only).

## First-day-of-season checklist (opening week)

Run through this the morning after the season's first slate of games.

1. **Cron fired and finished.** Railway logs show `nightly ingestion complete`;
   `#cron-job-alerts` has a green `Nightly ingest OK` post (or a DEGRADED post you
   understand — a self-heal note or an empty-off-season feed is benign).
2. **Health route is green.** `curl https://<host>/api/health/ingest` →
   `healthy: true` with fresh (`< 36h`) `last_ok_at` on every served-critical
   step. A `503` means a step is stale — check which and why. In the opening
   weeks, `torvik`/`torvik_games` may legitimately read `last_status:
   "source_not_published"` with a stale-looking `last_ok_at` and `stale: false`
   — barttorvik has not published the season yet (see above). Any *other* step
   in that shape is a real problem.
3. **Fresh data landed.** Spot-check an opening-night box score in the DB/UI and
   confirm `games`/`player_perfs` counts on the run are non-zero for a night that
   had games (the empty-box heuristic would have degraded the run otherwise).
4. **Predict works on live games.** `GET /api/predict?home=…&away=…` on an
   opening-night matchup returns a margin + win prob. Expect the thin-sample
   `preseason`/`blended` regime for the first ~2 weeks before AdjEM converges —
   check `prediction_basis` is one of those, not `leaky`.
5. **Quality gates are clean.** In `ingest_runs`, the run's `invariants` and
   `row_counts` steps are `ok`. A `row_counts` failure on the *first* in-season
   run is expected-absent (no prior snapshot to compare) — it just records the
   baseline; the gate engages from the second run on.
6. **Alerting is live.** Confirm the Slack pipeline end-to-end with
   `GET /api/alert-selftest?channel=api` (`X-Selftest-Token` header) →
   `{"posted":true}`. Optionally force one real failure (temporarily bad
   `NATSTAT_API_KEY` on a throwaway run) to see the abort alert, then restore.
7. **No leftover sim clock.** Grep the cron + API env for `CSTAT_SIMULATED_DATE`
   — it must be unset (see the hazard above).

**Weekly until tipoff:** keep running `cstat-ingest simulate --reset` against the
sim DB (`docs/in_season_ingest_plan.md`) so an ingest/compute regression surfaces
now, not on opening night.
