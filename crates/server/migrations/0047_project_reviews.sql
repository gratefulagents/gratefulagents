-- Spend a request before asking the reviewer. Timeouts, crashes and requests
-- that need the user spend it too. Only a completed review can be replayed,
-- from the immutable proposal and the two events following it.
CREATE TABLE project_reviews (
    run_id UUID NOT NULL REFERENCES runs (id) ON DELETE CASCADE,
    user_seq BIGINT NOT NULL,
    call_id TEXT NOT NULL,
    attempt BIGINT NOT NULL,
    after_seq BIGINT NOT NULL,
    answered BOOLEAN NOT NULL DEFAULT FALSE,
    PRIMARY KEY (run_id, user_seq),
    UNIQUE (run_id, call_id)
);
