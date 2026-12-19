-- Private to the Slack run. The repository is the run's, never a second
-- address taken from a reply.
CREATE TABLE slack_pulls (
    run_id UUID NOT NULL REFERENCES slack_runs (run_id) ON DELETE CASCADE,
    number INTEGER NOT NULL CHECK (number > 0),
    expires_at TIMESTAMPTZ NOT NULL DEFAULT now() + INTERVAL '14 days',
    polled_at TIMESTAMPTZ,
    summary TEXT,
    -- What reached the owner, independent of the latest observation. A
    -- pending check or a failed request must not erase a delivered verdict.
    sent_state TEXT,
    sent_checks TEXT,
    PRIMARY KEY (run_id, number)
);

CREATE INDEX slack_pulls_due ON slack_pulls (polled_at NULLS FIRST, expires_at)
    WHERE sent_state IS DISTINCT FROM 'merged';
