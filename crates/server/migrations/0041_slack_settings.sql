-- Keep the revision even when disconnected. A stale editor must not be able
-- to bring back an old workspace. The payload includes the allowlists too.
CREATE TABLE slack_settings (
    only_one BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (only_one),
    revision BIGINT NOT NULL DEFAULT 0,
    sealed BYTEA,
    -- Only the replica holding the Socket Mode lease reports liveness.
    live_revision BIGINT,
    live_at BIGINT,
    workspace TEXT,
    app_id TEXT,
    bot_id TEXT
);
INSERT INTO slack_settings DEFAULT VALUES;
