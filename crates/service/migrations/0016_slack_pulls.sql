-- Pin the GitHub name as well as the number. Changing a checkout's origin
-- must not move an existing watch to another repository.
CREATE TABLE slack_pulls (
    run_id TEXT NOT NULL REFERENCES slack_runs (run_id) ON DELETE CASCADE,
    repo TEXT NOT NULL COLLATE NOCASE,
    number INTEGER NOT NULL CHECK (number > 0 AND number <= 2147483647),
    expires_at BIGINT NOT NULL,
    polled_at BIGINT,
    summary TEXT,
    -- Last successfully delivered state and verdict, not the last attempt.
    sent_state TEXT,
    sent_checks TEXT,
    PRIMARY KEY (run_id, repo, number)
);

CREATE INDEX slack_pulls_due ON slack_pulls (polled_at, expires_at)
    WHERE sent_state IS NOT 'merged';
