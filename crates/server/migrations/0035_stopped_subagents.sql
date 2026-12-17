-- The subagents of a run that the user stopped alone and nobody wrote to since,
-- by the calls that started them.
ALTER TABLE runs ADD COLUMN stopped_subagents TEXT[] NOT NULL DEFAULT '{}';
-- How often those changed, or the user wrote, by which the run's runner sees
-- that it has to look.
ALTER TABLE runs ADD COLUMN changes BIGINT NOT NULL DEFAULT 0;
-- What the user calls a run's subagents, as JSON, by the calls that started
-- them.
ALTER TABLE runs ADD COLUMN subagent_names TEXT NOT NULL DEFAULT '{}';
