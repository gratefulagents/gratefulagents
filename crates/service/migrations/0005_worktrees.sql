-- The separate copy of the user's folder a run works in, as a
-- service::Worktree. Null for a run in the folder itself, as all were before.
ALTER TABLE runs ADD COLUMN worktree TEXT;
