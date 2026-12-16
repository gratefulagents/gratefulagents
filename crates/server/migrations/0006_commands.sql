-- The commands a run's agent left running, a line for each, as a JSON list.
-- They end with the runner they run beside, so they count only for as long as
-- that one is there: `waits_until` is not 0.

ALTER TABLE runs ADD COLUMN commands TEXT NOT NULL DEFAULT '[]';
