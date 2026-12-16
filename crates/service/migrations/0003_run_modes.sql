-- How much the agent may do without the user: 'ask', 'plan' or 'auto'. Runs
-- from before there were modes asked.
ALTER TABLE runs ADD COLUMN mode TEXT NOT NULL DEFAULT 'ask';
