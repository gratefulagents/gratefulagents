CREATE TABLE runs (
    id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    workspace TEXT NOT NULL,
    model TEXT NOT NULL,
    status TEXT NOT NULL,
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL
);

-- Only ever added to. `body` is a runner_core::event::Event.
CREATE TABLE events (
    run_id TEXT NOT NULL REFERENCES runs (id),
    seq BIGINT NOT NULL,
    body TEXT NOT NULL,
    PRIMARY KEY (run_id, seq)
);

-- Messages the agent has not read yet. Ids sort by time.
CREATE TABLE inputs (
    id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL REFERENCES runs (id),
    text TEXT NOT NULL
);

CREATE INDEX inputs_by_run ON inputs (run_id, id);
