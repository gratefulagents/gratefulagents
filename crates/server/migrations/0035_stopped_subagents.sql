-- The subagents of a run that the user stopped alone and did not write to
-- since, by the calls that started them, and how often those changed, by which
-- its runner sees that it has to look again.
ALTER TABLE runs ADD COLUMN stopped_subagents TEXT[] NOT NULL DEFAULT '{}';
ALTER TABLE runs ADD COLUMN stopped_changes BIGINT NOT NULL DEFAULT 0;
-- What the user calls a run's subagents, as JSON, by the calls that started
-- them.
ALTER TABLE runs ADD COLUMN subagent_names TEXT NOT NULL DEFAULT '{}';
