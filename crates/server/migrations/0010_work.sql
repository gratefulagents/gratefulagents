-- The user's work on a run's files, which waits here for a runner of the run
-- to take it, and what came of it, for as long as the user waits: see
-- api::work. `work` and `worked` are its JSON.
CREATE TABLE work (
    id BIGSERIAL PRIMARY KEY,
    run_id UUID NOT NULL REFERENCES runs (id) ON DELETE CASCADE,
    work TEXT NOT NULL,
    taken BOOLEAN NOT NULL DEFAULT FALSE,
    worked TEXT
);

CREATE INDEX work_by_run ON work (run_id, id);

-- When a runner of the run last asked for work, by now_ms().
ALTER TABLE runs ADD COLUMN work_asked_at BIGINT;
