-- Paired stints for the seasons prod has no play-by-play for, so the nightly
-- can fit the shipped pooled RAPM (docs/rapm_methodology.md §10.7).
--
-- The pooled fit for season S reads S and the two seasons before it (2019 is
-- skipped). Prod ingests only the season being played, so on its own it can
-- fit a one-season window, which the methodology measured at 30-50% lower
-- split-half reliability under the same column header
-- (docs/tipoff_self_sufficiency_plan.md B6). This table carries the missing
-- seasons, built on the laptop from `lineup_stints` by
-- `cstat-ingest rapm --build-history` and pushed once with
-- `sync_to_prod.sh --tables rapm_stint_history`.
--
-- Rows are the fit's own observations, not raw stints: one per
-- (team, lineup, opponent lineup, home offense) over the season, with points,
-- possessions and stint counts summed. Weighted least squares on
-- y = 100 * points / possessions with weight = possessions gives the same
-- coefficients on grouped rows as on the ungrouped ones, so dropping the game
-- loses nothing and makes the table several times smaller than the stints.
--
-- The fit reads a season from here only when `lineup_stints` has no paired
-- stints for it, so the table retires itself once prod has played through
-- the window (2029, for a history of 2025 and 2026).
CREATE TABLE IF NOT EXISTS rapm_stint_history (
    season          INT              NOT NULL,
    team_id         UUID             NOT NULL REFERENCES teams(id),
    lineup          UUID[]           NOT NULL,  -- sorted, 5 players
    opp_lineup      UUID[]           NOT NULL,  -- sorted, 5 players
    home_offense    BOOLEAN          NOT NULL,
    points_for      DOUBLE PRECISION NOT NULL,
    possessions_for DOUBLE PRECISION NOT NULL,
    stints          INT              NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_rapm_stint_history_season
    ON rapm_stint_history (season);
