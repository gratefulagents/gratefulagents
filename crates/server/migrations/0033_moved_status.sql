-- A run can have moved to the user's Mac, where it goes on.
ALTER TABLE runs DROP CONSTRAINT runs_status_check;
ALTER TABLE runs ADD CONSTRAINT runs_status_check CHECK (
    status IN ('running', 'asking', 'done', 'stopped', 'limit', 'failed', 'interrupted', 'moved')
);
