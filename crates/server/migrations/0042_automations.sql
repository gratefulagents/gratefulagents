CREATE TABLE automations (
    id UUID PRIMARY KEY,
    -- Only edits change the version, not starting a run.
    version BIGINT NOT NULL CHECK (version > 0),
    -- api::automation::Spec as JSON, like a run's first input.
    spec TEXT NOT NULL,
    -- Milliseconds since 1970, or NULL while paused.
    next_at BIGINT,
    last_error TEXT
);

CREATE INDEX automations_due ON automations (next_at, id) WHERE next_at IS NOT NULL;

-- Removing a schedule leaves its runs, even one still at work.
ALTER TABLE runs
    ADD COLUMN automation_id UUID REFERENCES automations (id) ON DELETE SET NULL,
    ADD COLUMN automation_manual BOOLEAN NOT NULL DEFAULT FALSE;

CREATE INDEX automation_recent ON runs (automation_id, created_at DESC, id DESC)
    WHERE automation_id IS NOT NULL;

-- An older run can be resumed long after it leaves the recent five.
CREATE INDEX automation_busy ON runs (automation_id)
    WHERE automation_id IS NOT NULL AND (status IN ('running', 'asking')
        OR (waits_until IS DISTINCT FROM 0 AND commands <> '[]'));
