-- What the user calls a run's subagents, as JSON, by the calls that started
-- them.
ALTER TABLE runs ADD COLUMN subagent_names TEXT NOT NULL DEFAULT '{}';
