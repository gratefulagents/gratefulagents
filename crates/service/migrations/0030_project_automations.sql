-- The last message of an automation that writes to a project's conversation
-- rather than start a run.
CREATE TABLE automation_messages (
    automation_id TEXT PRIMARY KEY REFERENCES automations (id) ON DELETE CASCADE,
    run_id TEXT NOT NULL REFERENCES runs (id) ON DELETE CASCADE,
    at BIGINT NOT NULL,
    manual BOOLEAN NOT NULL,
    -- The id the user last asked for one with, so a repeated request sends none.
    asked TEXT
);
CREATE INDEX automation_messages_run ON automation_messages (run_id);
