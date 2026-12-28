-- A copy is independent of the original. Reopening it must not overwrite
-- follow-up messages, and deleting the run lets the user import it again.
ALTER TABLE runs ADD COLUMN claude_session TEXT;
CREATE UNIQUE INDEX runs_by_claude_session ON runs (claude_session);
