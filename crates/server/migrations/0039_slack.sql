-- Only accepted requests wait here, sealed until the change to their run
-- commits. A retry then finds just the receipt, even after a server restart.
CREATE TABLE slack_inbox (
    id BIGSERIAL PRIMARY KEY,
    team TEXT NOT NULL,
    bot TEXT NOT NULL,
    owner TEXT NOT NULL,
    delivery TEXT NOT NULL,
    lane TEXT NOT NULL,
    sealed BYTEA,
    proposal BIGINT,
    retry_at BIGINT NOT NULL DEFAULT 0,
    received BIGINT NOT NULL DEFAULT now_ms(),
    UNIQUE (team, bot, owner, delivery)
);
CREATE INDEX slack_waiting ON slack_inbox (id) WHERE sealed IS NOT NULL;

-- A teammate's text is not the owner's instruction until explicitly accepted.
CREATE TABLE slack_proposals (
    id BIGSERIAL PRIMARY KEY,
    team TEXT NOT NULL,
    bot TEXT NOT NULL,
    owner TEXT NOT NULL,
    channel TEXT NOT NULL,
    thread TEXT NOT NULL,
    ts TEXT NOT NULL,
    requester TEXT NOT NULL,
    run_id UUID,
    repo TEXT NOT NULL,
    branch TEXT NOT NULL,
    fresh BOOLEAN NOT NULL,
    sealed BYTEA,
    created BIGINT NOT NULL DEFAULT now_ms(),
    card_ts TEXT,
    UNIQUE(team,bot,owner,channel,ts)
);

-- A new run can take over a thread. Old runs are still in Home; resuming
-- one of those gives it a new, private thread instead of taking this back.
CREATE TABLE slack_runs (
    run_id UUID PRIMARY KEY REFERENCES runs (id) ON DELETE CASCADE,
    team TEXT NOT NULL,
    bot TEXT NOT NULL,
    owner TEXT NOT NULL,
    requester TEXT NOT NULL,
    channel TEXT NOT NULL,
    thread TEXT NOT NULL, -- empty only for Slack Code
    current_run BOOLEAN NOT NULL DEFAULT TRUE,
    last_message TEXT,
    seen BIGINT NOT NULL DEFAULT 0,
    shown TEXT NOT NULL DEFAULT '',
    answer_seq BIGINT NOT NULL DEFAULT 0,
    progress_ts TEXT,
    refreshed BIGINT NOT NULL DEFAULT 0,
    retry_at BIGINT NOT NULL DEFAULT 0
);
CREATE UNIQUE INDEX slack_thread ON slack_runs (team, bot, owner, channel, thread) WHERE current_run;

-- A retry may still need to close a stream or post the rest of a long reply.
CREATE TABLE slack_delivery (
    run_id UUID PRIMARY KEY REFERENCES slack_runs (run_id) ON DELETE CASCADE,
    seq BIGINT NOT NULL,
    part INTEGER NOT NULL,
    stream_ts TEXT
);

-- The draft itself is the immutable assistant event, not a second copy.
CREATE TABLE slack_drafts (
    id BIGSERIAL PRIMARY KEY,
    run_id UUID NOT NULL REFERENCES slack_runs (run_id) ON DELETE CASCADE,
    seq BIGINT NOT NULL,
    channel TEXT NOT NULL,
    thread TEXT NOT NULL,
    card_ts TEXT,
    resolved TEXT,
    UNIQUE (run_id, seq)
);

CREATE TABLE slack_feedback (
    run_id UUID NOT NULL REFERENCES slack_runs (run_id) ON DELETE CASCADE,
    seq BIGINT NOT NULL,
    helpful BOOLEAN NOT NULL,
    PRIMARY KEY (run_id, seq)
);
