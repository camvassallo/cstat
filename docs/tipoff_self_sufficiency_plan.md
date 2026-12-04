# Tipoff self-sufficiency plan — what must be true before the first 2026-27 game

*Written 2026-08-06. Every "current state" claim below was verified that day against
the live prod DB (via `scripts/sync_to_prod.sh --prod-status` and the public API) and
the local DB. Supersedes the scattered "remaining operator steps" bullets under ROADMAP
Phase 6 *Prod self-sufficiency* (S1–S6) — that item stays the strategic entry; this is
the dated, ordered execution plan for one deadline: **the 2026-27 season tips ~Nov 3.***

## 0. The test, and what counts as passing

**Unplug the laptop for a month in-season and the site stays correct and current.**

One scope clarification that has been implicit and is worth stating, because half of
what follows depends on it: *a one-time bootstrap executed **on prod** (a Railway
one-off `cstat-ingest …` command) does not violate self-sufficiency.* The constraint is
that **no routine night** may require a machine of ours, and that **no data may
originate on the laptop** and be pushed. A `cstat-ingest teams --year 2027` run on the
Railway service fetches from NatStat, writes to prod, and needs no laptop copy of
anything — it is prod feeding itself on an operator's cue. A `sync_to_prod.sh --tables`
push of laptop-computed rows is the thing that fails the test.

Under that definition the season rollover is the crux: **the nightly is built to keep a
season current, not to start one.**

## 1. What prod already does by itself (verified 2026-08-06)

The cron ran 14h before this was written and recorded **13/13 steps `ok`**, in order:
`preflight → games → player_perfs → team_perfs → forecasts → elo → torvik →
torvik_games → playbyplay → lineups → compute → invariants → row_counts`.

That list settles several ROADMAP checkboxes that still read as pending:

| Thing | State |
|---|---|
| S2 PBP + lineups in the nightly | **Deployed**, not "prod deploy pending" — both steps are in prod's ledger |
| S2 operator step (1), push `player_rapm` | **Done** — prod holds 51,896 rows (local 51,893) |
| Archetype *assign* in Rust (S3) | **Live** — `compute_all` step 20/21, incl. carry-over + tier-3 |
| `players.display_name` | **Merged to prod** — the API returns `Obi Toppin` (2020), `Ja Morant` (2019), `Marvin Bagley III` (2018); local `players.name` still reads `Obadiah Toppin`, and prod's nightly only computes the current season, so those can only come from the `--columns` merge |
| Full-sync guard | **Working** — `--prod-status` reports `WOULD BLOCK` (prod cron-fed 14h ago) |

Prod's `play_by_play` / `lineup_stints` / `natstat_lineups` are all **0 rows**, which is
correct: the steps are date-scoped to the ingest window, and there are no games in
August. Their first real exercise is opening night — nothing before then proves them.

## 2. Blockers, in deadline order

### B1 — Nothing bootstraps season 2027 on prod. This is the hard one.

`current_natstat_season()` flips to **2027 on Nov 1** (`lib.rs:165` — `month >= 11 →
year + 1`), and from that night the cron ingests season 2027. But:

- `SeasonIngester::nightly` **deliberately omits the `teams` step** — its own doc
  comment says so (`ingest/season.rs:272-277`): *"new teams only appear at a season
  bootstrap."*
- `team_id_by_code_and_season` (`lib.rs:228`) is a **pure lookup**, no create-on-miss.
- Prod's `teams` row count (4,268) is **exactly** local's 2015–2026 total, and local has
  **zero** 2027 rows — so prod has none either.
  *Confirm with:* `psql "$PROD_DATABASE_URL" -c "select count(*) from teams where season=2027"`.

So on opening night every game resolves `home_team_id`/`away_team_id` to `NULL`, and the
whole 2027 chain — box scores, four factors, AdjEM, rankings, predictions — has nothing
to hang on. The site would show an empty 2027 with a green Slack heartbeat, because
nothing in the served-critical set is *failing*; there is simply no season.

**Decided 2026-08-06: bootstrap manually this year.** Run `cstat-ingest teams --year 2027`
(and, if we want metadata, `team_details`) **on Railway** once NatStat's own data rolls
over to the new season. One command, no laptop data, and it keeps the first live rollover
off a code path that has never run.

**The open variable is *when*, and it is not ours to pick.** NatStat has to publish 2027
teams before the command can return anything; we have no confirmed date for that, and the
gap between their rollover and opening night could be short. So the bootstrap is not a
calendar task, it is a **watch**:

- From **early October**, re-run `cstat-ingest teams --year 2027` on prod weekly. It is
  cheap (one paginated call), idempotent, and a no-op while NatStat still has nothing —
  it simply succeeds the moment their rollover happens, which is also how we learn the
  date. Record the date when it lands.
- **Nothing downstream can start until it does** — B2 in particular is gated on it, and
  the `season_for_date` flip to 2027 happens on Nov 1 regardless of whether NatStat is
  ready, so a late NatStat rollover means the cron spends its first nights ingesting a
  season with no teams. That is survivable (the 2026 site is untouched) but it must be
  *watched*, not assumed.

**Deferred, not rejected — the auto-bootstrap.** Having the nightly self-bootstrap (if
`teams` for the current season is empty, run the teams ingest before the games step; a
no-op every other night) is still the right answer for future rollovers, when nobody
remembers this runbook. It is out of scope for *this* tipoff by the decision above.

### B2 — The 2027 preseason projection anchor does not exist, and cannot until B1 lands

`/predict` blends a preseason anchor over the first 42 days — the whole point being that
opening-week predictions do not ride on a 1–2 game sample. That anchor is a row lookup:
`SELECT projected_adj_em FROM team_preseason_projection WHERE season=$1 AND team_id=$2`
(`routes/predict.rs:975`), keyed by the **current season's** team UUID. No row → the
blend silently falls back to pit-only. Silently is the operative word: `prediction_basis`
would read `pit`, and nothing alerts.

`team_preseason_projection` holds **3,352 rows on prod and 3,352 locally, max season
2026 in both** — there are no 2027 rows anywhere. And they cannot be written yet:
`resolve_base_to_target` (`compute_projections.rs:59`) is an **INNER JOIN onto
`teams WHERE season = target`**, so with no 2027 teams every row is `skipped_unresolved`.

(The `/projected?season=2027` page people have been looking at is **computed live** from
2026 rosters — `routes/projections.rs` never reads this table. The board being populated
is not evidence the anchor is.)

**Fix:** after B1, run `cstat-ingest compute-projections --years 2027` on prod. Ordering
is mandatory — run it first and it writes zero rows and exits successfully.

### B3 — A missed PBP night is a permanent, silent hole — **FIXED 2026-08-07 (#247)**

The self-heal gap scan counts a date as covered only when **all of
`games`/`player_perfs`/`team_perfs`** succeeded (`run_ledger.rs:53`, `BOX_SCORE_STEPS`).
`playbyplay` and `lineups` are deliberately outside that set, and outside
`SERVED_CRITICAL` (`routes/health.rs:32`) so they cannot false-alarm off-season.

The consequence is asymmetric with the box-score path: if `playbyplay` fails on a night
where the box scores succeeded, **no future run ever goes back for it**. `compute_pbp_lineups`
is a season-scoped `DELETE`-then-rebuild, so from then on it rebuilds the whole season
from PBP with a hole in it — `lineup_aggregates`, `player_on_off` and `lineup_stints`
quietly undercount for the rest of the year.

Nothing detects this. The existing invariant `pbp_present_but_lineups_empty`
(`invariants.rs:327`) is **all-or-nothing** — it fires only when a season has PBP and
*zero* rollups. Partial coverage reads as healthy. `row_counts` compares against the
prior run, which also lacked those rows, so the shortfall never looks like a shrink.

**Shipped — detection.** `invariants::pbp_date_coverage_gap`, `Warning` severity. Measured
per **game date**, not per game: PBP coverage is never complete (94–97% of a recent
season's games), so a per-game check would report 170–380 violations a night and be pure
noise. Per date the signal is clean — across 2021–2026 no game date sits below **66%**
coverage and not one is at zero, while a lost `playbyplay` night lands at 0%. The check
has two arms: a date at **zero** coverage is reported at any slate size (across 2021–2026
there is not one such date, so this needs no floor — and without it a night lost on a
light slate would be invisible and, past the heal cap, permanent), and a date with ≥3
completed games under **50%** coverage catches a partial loss. It skips the two most recent
days (the nightly ingests a date's box scores and its PBP in the same run, so an unclamped
check would fire every night if NatStat ever published PBP behind the box score), and
no-ops entirely on a season with no PBP at all — a PBP-less prod, `simulate`, and the
`ingest_replay` fixtures all seed none.

**Backfill with `cstat-ingest playbyplay --year YYYY --from X --to Y`.** Because the check
reads the `play_by_play` rows rather than a ledger claim, *any* run that lands the rows
clears it — there is no bookkeeping to keep in step.

**The total-loss case lives elsewhere by necessity.** A season that never receives *any*
PBP cannot be caught by a check that measures per-date share — there is nothing to compare
against, and firing on every date would drown the replay harnesses. That case is caught in
the nightly instead (`SeasonIngester::nightly`'s in-season empty-PBP check), which has the
calendar and the simulated-clock discriminator the invariant does not. It matters: with
zero PBP the step still records `ok` (an empty page is a successful fetch), the coverage
scan sees no gap, and `pbp_present_but_lineups_empty` is itself gated on PBP being present
— so the season would serve empty rollups under a green summary every night. It asks the
*season*, not the run's window, so a one-night feed lag does not read as total loss — plus
one more condition for the one place where those two are the same thing. On opening week
the season legitimately holds no PBP because nothing in it has settled yet, so the check
additionally requires a settled game date that is still missing PBP; otherwise it would
announce a total feed loss on the loudest night of the year.

**Shipped — Slack visibility, which the above depended on.** `Warning`-severity violations
previously reached only the tracing log, so a `Warning` check was invisible to anyone not
tailing Railway and could not have done its job. The nightly summary now carries a compact
`warnings: check count (sample, sample, +N) · …` line on both the SUCCESS and DEGRADED
messages — up to three samples per check, so a reported PBP hole names the dates to
backfill instead of only asserting one exists, and it does **not** degrade the run
(the PBP heal's shortfall message relies on this line naming them). Note this also starts
surfacing the standing `completed_game_missing_team_stats` count (#232).

**Shipped — self-heal, reading the data rather than the ledger.** This is the part that
took three attempts, and the first three all inferred PBP coverage from `ingest_runs`
window claims. Every one shipped a variant of the same bug: a window claim cannot express
*"some dates in this range have PBP and others don't"*, so any range fetched with rows in
it certified every date inside it, permanently. Each patch then bred a new hole — a
zero-row success still claiming coverage; an unreachable old gap suppressing recovery of
newer, trivially reachable ones; an operator backfill that cleared the alert without
filling anything.

The shipped design deletes the proxy. `cstat_core::invariants::pbp_deficient_dates` asks
`games` joined to `play_by_play` which settled dates are short, and **both the alert and
the heal call that one function** — so they cannot disagree, and a hole is self-clearing.
No `record_windowed`, no `PBP_STEPS`, no per-step ledger window; the PBP step records
status, rows and timing like every other step and nothing else.

The heal widens the PBP window to the **earliest date that is both missing and reachable**
inside a **7-day** cap (tighter than the box scores' 14 because a PBP re-pull is ~530
rows/game and a real draw on the hourly rate budget). Two properties the ledger version
never had:

- **It converges.** The window starts at a date genuinely missing, not at a sliding
  cap-width floor, so as dates fill in it narrows and eventually stops widening. The
  floor-based version re-fetched a full week every night and, because the floor advances
  with the calendar, never reached an old gap at all.
- **An unreachable date does not block a reachable one.** Dates older than the cap are
  reported and never fetched, but the heal still recovers everything newer. The previous
  behaviour — bail out entirely when the oldest missing date was out of reach — lost every
  newer hole too, one at a time, as each aged past the cap.

The decision itself is the pure, unit-tested `plan_pbp_heal`, because it is the piece that
broke three times.

**The heal reads exactly the list the alert reports** — whole, with no slate floor over it
and no lookback under it. Two bounds lived here briefly and both were wrong. A `>=3
completed games` filter, meant to stop the heal re-chasing a date the source will never
publish, could not do that: the *share* arm already requires a real slate, so an unfillable
partial date (3 games, 1 published) sailed past it and got re-chased anyway. What it did do
was abandon the exact case the zero-coverage arm carries no floor in order to catch — a
`playbyplay` night lost on a light slate. A whole-night failure is slate-size-independent,
and the lightest slates of the year are the Final Four and the title game; filtered out, such
a date could reach neither the heal nor the unreachable-dates backfill message, so it was
detected forever and fixed never. The second bound, a 30-day horizon on the heal's scan,
made the backfill message disagree with the alert: a date past the horizon kept appearing in
the warnings line every night while the one message that prints a backfill command had
quietly stopped mentioning it. What actually bounds the chase is the 7-day cap — an
unfillable date is re-fetched at most that many nights, then drops below the floor and is
reported as unreachable instead.

**Samples name the newest deficient dates, not the oldest.** On a season carrying a standing
backlog (prod's `playbyplay` started part-way in, say), an oldest-first sample is the same
three November dates every night forever, and the night just lost — the only one still
inside the 7-day cap — is the one date the sample can never reach.

The **`lineups` hole stays open**, deliberately. Riding the healed window looks right — the
two feeds fail together, and `compute_pbp_lineups` prefers the exact 5-man membership — but
that sweep is oldest-first and truncates at a 500-game cap, so a week-wide window spends the
cap on the oldest dates and never reaches the current night's, whose games are then
unrecoverable (tomorrow's window no longer contains them, and the PBP heal will not widen
back to a date whose PBP has landed). Trading a degraded source on old dates for a missing
one on last night's games is the wrong trade; the fix needs the sweep's ordering and cap
reworked together, and is the `lineups` follow-up to this issue.

The PBP-less-deployment gate sits on the **alert**, not on the shared query. It was briefly
inside the shared definition, where it also silenced the heal — and the heal matters most
when a season holds no PBP yet. At a rollover that was a permanent hole: if the first
`playbyplay` nights fail the season has zero PBP, the scan returns nothing, no heal is
attempted, and by the time a night succeeds the 7-day cap can no longer reach opening night.
Pinned by a test that builds a PBP-less season in a rolled-back transaction.

**Two limitations, stated rather than papered over.** A `playbyplay` night that failed
*partway through writing* leaves a date at 50–99% coverage, which clears the floor and is
neither reported nor healed; the floor cannot be raised, because the worst honest date sits
at 66%. The failing run does say so at the time (a DEGRADED summary naming the step), so it
is not silent — but no later run goes back for it. And a date the source will simply never
publish PBP for shows up as a standing warning that no nightly action can clear; that is
why the over-cap message is a summary note rather than a run-degrading failure, since a
DEGRADED post every night for three weeks over an unfixable hole is how the colour stops
meaning anything.

`lineups` still has the same shape of hole and was deliberately left out of scope.

### B4 — The R4 premise expires at tipoff; two tables change owner

`crates/cstat-core/tests/sync_prod_r4_invariant.rs` states the invariant that makes
`--tables lineup_aggregates,player_on_off` safe: prod holds no PBP **because we never
push it**, so `compute_pbp_lineups` no-ops there. S2 makes prod ingest its own PBP. From
opening night the premise is false, and the conclusion inverts:

- The **exclusion** stays right — we still never push raw PBP.
- The **ownership** flips. For the current season prod computes those rollups nightly, so
  a laptop `--tables lineup_aggregates` push (which `TRUNCATE`s the whole table and
  restores local rows) replaces prod's fresher current-season rollups with the laptop's
  until the next nightly rebuilds them.

This matters because `CLAUDE.md` currently advertises
`--tables lineup_aggregates,player_rapm` as *"the intended in-season path."* After
tipoff that line is half wrong: `player_rapm` still needs it (B6), `lineup_aggregates`
must not.

**Fix — done (#249), ahead of tipoff rather than at it.** The guidance is split: `CLAUDE.md`
now shows `--tables player_rapm` as the in-season path and states why the two rollups are
absent from it. The R4 test's rationale is rewritten from *"prod has no PBP"* to *"prod
produces these itself; pushing them is the collision"* — its assertions are unchanged, and
what the exclusion protects is restated as scope coherence plus prod's disk budget. The
same stale claim was corrected in the two other places it lived: the `EXCLUDED` comment in
`sync_to_prod.sh` and §R4 of `docs/intraseason_data_safety_plan.md` (date-stamped there
rather than rewritten, since that document is a point-in-time analysis).

Doing it before tipoff rather than on it is deliberate. The window where the docs are wrong
is the window where someone follows them, and the push leaves no trace: prod's rows are
replaced by the laptop's and the next nightly quietly rebuilds them, so the only symptom is
one day of wrong on-off numbers that nobody was watching.

**And the guidance is now enforced, not just corrected.** `--tables` runs a staleness
preflight and refuses (exit 4) when local cannot reproduce a season prod holds, naming the
table, the season and the row count. It is deliberately a precondition on LOCAL rather than
an implementation of the ownership table above: ownership here is seasonal — `lineup_aggregates`
is legitimately laptop-owned right up until prod ingests a season's play-by-play and
legitimately prod-owned from the first game after — so a static owner list would be wrong
for part of every year and would train the operator to reach for the override. Asking the
two databases what they actually hold is right on both sides of the flip with no calendar
rule, and it needs no maintenance when a new table joins the hazard: carrying a season
column is enough. `--force-tables` overrides.

A second preflight (exit 5) covers what season coverage cannot see: rows that cover the
right season but point at entities prod does not have. `teams` / `players` / `games` /
`recruits` UUIDs are minted per database, and the forecast season is ingested on each side
independently, so its two id sets are unrelated. The October 2026 retrain push replaced
prod's 2027 `team_preseason_projection` rows with ones keyed on local team ids and blanked
every 2027 schedule projection while reporting success. The check sends local's distinct ids
for each `*team_id` / `*player_id` / `*game_id` / `*coach_id` column to prod and refuses on
any that are absent, naming the local seasons they belong to. Those rows belong to prod:
produce them there with `compute-projections`.

This also closes the *other* row of §3 that was waiting to bite. Once prod computes 2027
(B2), a `--tables team_preseason_projection` push from the laptop would have deleted prod's
opening-week anchors — the same failure, a different table, and one the retrain script now
prints a push command for (#263). The preflight catches it without either of us having to
remember it.

### B5 — Archetypes: the cold start is handled, the retrain is not

Shipped and prod-native: nightly assign against frozen centroids, prior-season carry-over,
tier-3 newcomer inference, provisional presentation. `load_archetype_model` falls back to
the latest fit, so 2027 assigns against the 12-season centroids from day one with no
refit needed. **Nothing here blocks tipoff.**

What is still open is the retrain footgun (ROADMAP S3-follow-up): `write_results`
(`training/archetypes.py:475`) runs `DELETE FROM player_archetypes WHERE season IN
:seasons` then re-inserts **real-only** rows — so any `python -m archetypes` retrain wipes
carry-over and inference across all 12 seasons, and the nightly restores only the current
one. The interim playbook (`docs/archetypes_methodology.md:56`) works but is a full
20-step `compute --year` per season.

**Fix:** (a) drop the `player_archetypes` INSERT from `write_results` so the Python fit
writes only `archetype_models`; (b) add an archetype-only all-season sweep (a
`cstat-ingest archetypes --all-seasons` looping `compute_archetypes(season, false)`).
**Deadline is "before the next refit", not tipoff** — but note the #244 CamPom recovery
moved the archetype input features, so a refit is plausibly wanted this offseason, which
would pull this forward. Decide that explicitly rather than by accident.

### B6 — RAPM cannot become prod-native without a decision (see §5)

`training/rapm.py` fits a **decayed 3-season pooled window** with career chaining across
seasons (`rapm.py:11`), reading `lineup_stints`. Prod will only ever hold the **current
season's** stints — it ingests current-season PBP, and historical PBP is local-only by
the storage split.

So "port RAPM to Rust and run it nightly" does not produce the metric we ship. It
produces a **single-season fit**, which the doc measures at 30–50% worse split-half
reliability. That is a different, worse number under the same column header. This is a
product decision, not a porting task — options and a recommendation in §5.

**Decided 2026-12-01: option (ii), with a much smaller payload.** The fit does not need
the raw stints, only its own observations, so the two prior seasons travel as
`rapm_stint_history` (migration 082): one row per (team, lineup, opponent lineup, home
offense) per season, 106 MB for 2025 and 2026, against the ~1 GB estimated below. The fit
is ported to Rust (`cstat_core::rapm`, coefficients equal to `rapm.py`'s to 1e-8 on the
same data) and runs as the nightly's best-effort `rapm` step after `compute_all`. A
window season found in neither `lineup_stints` nor the history table fails the step
rather than fitting a shorter window. The rest of this section is the reasoning as it
stood before the decision.

Until it is decided, RAPM is laptop-computed and **frozen at whatever was last pushed**.
Given the 250-paired-possession display floor, a stale RAPM in November mostly means
*absent*, not *wrong* — which is survivable, but should be disclosed rather than implied.

### B7 — Torvik will be behind for the first days of November. Handled. **Done (#248).**

The requested-year guard (`validate_requested_year`) refuses the payload when barttorvik
answers a `year=2027` request with 2026 rows — which is exactly what it does until 2027
data is published. The per-game path (`{year}_all_advgames.json.gz`) 404s instead. Both
`torvik` and `torvik_games` are **served-critical** (`routes/health.rs`), so from Nov 1
until barttorvik publishes, this used to mean a DEGRADED Slack summary every night, a
**503** from `GET /api/health/ingest`, and a 36h staleness alarm carrying no information
during exactly the window when we most want it to.

**Decision: (b), shipped.** Refusing the rows was never in question — ingesting 2026 rows
labelled 2027 is far worse than a red light. What changed is the classification. The
guard now distinguishes an *older-than-requested* payload (barttorvik's documented
not-yet-started fallback) from any other mismatch, the nightly records it as
`source_not_published` rather than `failed`, and `/api/health/ingest` widens that step's
staleness threshold by 14 days while the source is the thing that is behind.

The properties that keep this honest rather than merely quiet:

- `last_ok_at` is untouched — the step is still reported as not-fresh, and the grace
  extends the threshold rather than resetting the clock.
- The excuse is time-boxed. Two weeks past the ordinary threshold and the endpoint goes
  red anyway, because a source that never returns *is* the outage.
- Any other outcome reverts it instantly. One ordinary `failed` mid-gap drops the step
  back to the 36h rule and exposes everything that accumulated, with no fresh success
  needed — so a genuine Torvik outage inside the window is still caught.
- The per-game 404 is classified by **corroboration**, not a calendar rule: only a run
  where the player feed independently reported the season unpublished may read that 404
  the same way. A 404 on a season Bart *is* publishing stays served-critical, which is
  what a renamed file should be.
- In Slack it rides the `warnings:` line on the OK summary. Visible every night, not
  alarming — the same channel the `Warning`-severity invariants use.

Operator note: `sync_to_prod.sh --prod-status` reports these on their own summarised
line ("Upstream has not published this season"), deliberately kept out of the FAILED /
SKIPPED panel — two rows a night would otherwise fill that panel's ten-row limit and hide
a real failure during the very window it is being read most.

### B8 — Prod PBP storage: monitor, don't pre-solve

Prod's volume is 10 GB, currently ~2.5 GB. A lived-through season of PBP is ~1 GB
(2026 measured 978 MB); `lineup_stints` adds to that. One season is comfortable, three
is not, and nothing prunes. **Not a tipoff blocker** — the action is a calendar reminder
to check the volume in January and a decision on retention (prune raw PBP older than N
seasons on prod, since the rollups are what's served) before the 2028 bootstrap.

## 3. Ownership after tipoff

The point of the table is that each row has exactly **one** legitimate writer. Where the
two columns disagree with today's habit, that disagreement is the work.

| Table | Writer after tipoff | How it gets there | If the wrong side writes |
|---|---|---|---|
| `games`, `player_game_stats`, `team_game_stats`, `team_season_stats`, `player_season_stats`, `player_percentiles`, `schedules`, `game_forecasts` | **prod** | nightly ingest + `compute_all` | a full sync rolls the live site back (guard already refuses) |
| `torvik_player_stats`, `torvik_player_game_stats` | **prod** | nightly torvik steps | same |
| `play_by_play`, `lineup_stints`, `natstat_lineups`, `natstat_lineup_games` | **prod** (current season only) | nightly `playbyplay`/`lineups` | stays EXCLUDED from every push — unchanged |
| `lineup_aggregates`, `player_on_off` | **prod** — *changed at tipoff* | `compute_all` step 10 | a laptop `--tables` push clobbers the current season (B4) |
| `player_archetypes` | **prod** for the current season; laptop for historical carry-over after a refit | nightly step 20 / post-retrain sweep | a routine in-season push is overwritten next nightly — which is correct |
| `players.display_name` | **prod** for the current season; laptop `--columns` for historical | `compute_all` step 21 | — |
| `archetype_models` | **laptop**, annual | `--tables` | — |
| `player_rapm` | **prod** for the current season (nightly `rapm` step); laptop for a historical refit | nightly `cstat_core::rapm` / `training/rapm.py` + `--tables` | a laptop `--tables` push is refused (exit 4) once prod's season is ahead of local's, and would otherwise be overwritten by the next nightly |
| `rapm_stint_history` | **laptop**, one-off | `cstat-ingest rapm --build-history --years 2025,2026` + `--tables` | — (frozen; read only for seasons prod has no stints for) |
| `transfers`, `recruits` | **prod** in-season; laptop for a bootstrap or a historical class | nightly `transfers_{year}` / `recruits_{class_year}` / `recruit_commits_{class_year}` steps | a laptop `--tables` push replaces prod's fresher portal/recruit rows with the laptop's. Self-healing — `last_update_cursor` reads the cursor from the table, so a clobber moves it backward and the next incremental sweep re-fetches — but it is a day of stale portal data on the site |
| `coaches`, `draft_entrants` | **laptop**, offseason/on-demand | `--tables` | no in-season churn, so no staleness |
| `team_preseason_projection`, `player_season_projection` | **prod** for 2027 (B2) | `compute-projections` run on prod | **local currently has no 2027 rows — a `--tables` push from the laptop after B2 would delete prod's 2027 anchors.** Do not push this table once prod owns 2027 |
| `ingest_runs`, `ingest_run_table_counts`, `api_cache`, `portle_daily_puzzle` | **prod** | runtime | already EXCLUDED |

That `team_preseason_projection` row is not hypothetical: local and prod are byte-equal at
3,352 rows today, and the moment prod computes 2027 the laptop becomes the stale copy.

## 4. Ordered runbook

**Now → mid-October (code).**
1. ~~B3 PBP coverage invariant (`Warning`) + confirm the backfill path.~~ **Done 2026-08-07
   (#247)** — detection, Slack visibility for `Warning` violations, and the PBP self-heal
   all shipped. Backfill path confirmed, with a correction: it is
   the plain `playbyplay --from/--to` subcommand — the check reads rows, not ledger claims.
2. ~~B7 "source has not published this season" status for the Torvik year guard.~~
   **Done (#248)** — `source_not_published` ledger status, a 14-day health grace window,
   and the Slack line moved from DEGRADED to `warnings:`.
3. B4 ownership split — `CLAUDE.md` line, R4 test rationale, ownership table enforcement.
4. B5 (a)+(b) if a refit is planned this offseason; otherwise schedule before the refit.
5. Keep the weekly `cstat-ingest simulate --reset` habit — it is the only thing exercising
   the nightly end-to-end while there are no games.

**Early October onward (watch, on prod) — start date is NatStat's, not ours.**
6. Weekly `cstat-ingest teams --year 2027` on Railway until it returns rows; that is both
   the bootstrap and the detector for NatStat's rollover (B1). Verify
   `select count(*) from teams where season=2027` ≈ 364, and record the date.
7. **Immediately after 6 succeeds:** `cstat-ingest compute-projections --years 2027` on
   Railway → verify `team_preseason_projection` has 2027 rows (B2 — it silently writes
   nothing if run before 6).
8. Final offseason `--tables` pushes while the laptop is still the owner: `coaches`,
   `draft_entrants`, `archetype_models`, `player_rapm`, `coach_ratings`,
   `coach_season_cae`. **Not `transfers` / `recruits`** — the nightly refreshes those
   on prod year-round, not only in-season (the 2026 class gained 51 players in the
   first 19 days of August 2026), so prod is the fresher copy even now and pushing
   them is a rollback, not a handover.
9. Confirm no `CSTAT_SIMULATED_DATE` on either Railway service.

**Nov 1 (rollover day).** Season flips to 2027. Expect `torvik`/`torvik_games` to record
`source_not_published` until barttorvik publishes (B7) — the nightly should post **OK**
with a `warnings:` line, and `/api/health/ingest` should stay **200** with
`stale: false` and `source_not_published: true` on those two steps. A DEGRADED post or a
503 from them means something other than the publish lag is wrong. Confirm the nightly
still completes and the *2026* site is untouched.

**Opening night + the morning after.** Run the existing checklist in
`docs/deploy_nightly_cron.md` §*First-day-of-season checklist*, plus three additions this
plan adds:
- `prediction_basis` on an opening-night `/api/predict` is `preseason` or `blended` — **if
  it says `pit`, B2 did not land** and the anchor lookup is missing.
- `play_by_play` for season 2027 is non-zero, and `lineup_aggregates` / `player_on_off`
  have 2027 rows produced by prod (this is the S2 acceptance).
- No `--tables lineup_aggregates` push from the laptop, ever again, in-season.

**Two weeks in.** Re-check PBP coverage (games with zero plays), volume growth, and that
archetypes have started appearing as players clear the ≥10 GP gate (with provisional
labels before that).

## 5. Open decisions — these need a call, not more analysis

1. ~~**RAPM.**~~ **DECIDED 2026-12-01 — (ii)**, shipped as `rapm_stint_history` plus
   the nightly `rapm` step (see B6). Three honest options were: **(i)** accept it as an explicitly periodic laptop
   metric and *label the staleness on the page* (ROADMAP's option (b) — the honest
   failure mode for any push-based table); **(ii)** ship the two prior seasons'
   `lineup_stints` to prod (~1 GB) so a Rust port can fit the real 3-season pooled
   window — this deliberately breaks the R4 exclusion list and must come **after** B4's
   ownership work; **(iii)** port with a single-season fit and accept a measurably worse
   number. Recommend **(i) for tipoff, (ii) as the real fix afterward** — (iii) trades a
   quality regression for a self-sufficiency checkbox on a display-only metric.
2. ~~**Season bootstrap:** auto-step or operator command?~~ **DECIDED 2026-08-06 —
   manual this year** (see B1). The auto-bootstrap stays on the list for future
   rollovers. The live variable is NatStat's rollover date, which is unknown and is what
   the weekly watch in §4 exists to catch.
3. **Archetype refit this offseason?** #244 moved the inputs. If yes, B5 (a)+(b) must land
   first, or the refit wipes carry-over across 12 seasons and the site degrades until a
   manual sweep.
4. **PBP retention on prod** — decide before the 2028 bootstrap, not now.
