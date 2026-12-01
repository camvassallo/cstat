-- Who set an unplayed game's date (#521, docs/natstat_migration_plan.md).
--
-- NatStat lists some games a day off: Houston at Alabama on 2026-12-07 when
-- ESPN, and CBBD with it, has it on 2026-12-08 at the same tip time. The
-- nightly's CBBD schedule refresh (`cstat-ingest cbbd-schedule`) moves such a
-- game to CBBD's date when the match is unambiguous and sets this to 'cbbd'.
-- NatStat's full-season schedule refresh rewrites every unplayed game's date
-- each night, so it keeps a date marked here instead of moving the game back.
--
-- NULL: the date is the feed's own. Additive; nothing is backfilled.

ALTER TABLE games ADD COLUMN IF NOT EXISTS date_source TEXT;
