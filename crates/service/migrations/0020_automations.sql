CREATE TABLE automations (
    id TEXT PRIMARY KEY,
    version BIGINT NOT NULL CHECK (version > 0),
    -- api::automation::Spec
    spec TEXT NOT NULL,
    -- Milliseconds since 1970, or NULL while paused.
    next_at BIGINT,
    last_error TEXT
);
CREATE INDEX automations_due ON automations (next_at, id) WHERE next_at IS NOT NULL;

-- Deleting the schedule never deletes a run or its files.
ALTER TABLE runs ADD COLUMN automation_id TEXT REFERENCES automations (id) ON DELETE SET NULL;
ALTER TABLE runs ADD COLUMN automation_manual BOOLEAN NOT NULL DEFAULT FALSE;
CREATE INDEX automation_recent ON runs (automation_id, created_at DESC, id DESC)
    WHERE automation_id IS NOT NULL;
CREATE INDEX automation_busy ON runs (automation_id) WHERE status IN ('running', 'asking');
