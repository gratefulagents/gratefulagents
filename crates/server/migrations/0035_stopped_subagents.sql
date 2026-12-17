-- The subagents of a run that the user stopped alone, in that order, by the
-- calls that started them. Its runner hears of each once, so none is removed.
ALTER TABLE runs ADD COLUMN stopped_subagents TEXT[] NOT NULL DEFAULT '{}';
