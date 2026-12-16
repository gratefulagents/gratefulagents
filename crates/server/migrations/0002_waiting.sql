-- Runners that wait between turns for what the user does next, and a disk for
-- each run that outlasts its runners.

ALTER TABLE runs
    -- When the latest runner was asked for, in milliseconds since 1970.
    ADD COLUMN launched_at BIGINT NOT NULL DEFAULT 0,
    -- Until when the latest runner waits. Null until it says it does, and 0
    -- once it may not any more.
    ADD COLUMN waits_until BIGINT,
    -- When the run was set going again with the runner that waited, until that
    -- runner takes the work up.
    ADD COLUMN called_at BIGINT,
    -- Whether the run may have a disk.
    ADD COLUMN disk BOOLEAN NOT NULL DEFAULT FALSE;

CREATE INDEX runs_waiting ON runs (waits_until) WHERE waits_until > 0;

CREATE INDEX runs_called ON runs (called_at) WHERE called_at IS NOT NULL;

CREATE INDEX runs_with_disks ON runs (updated_at) WHERE disk;

ALTER TABLE launches
    -- Since when this start waits for another runner to make room.
    ADD COLUMN no_room_since BIGINT,
    DROP CONSTRAINT launches_action_check,
    -- 'forget' deletes the run's disk.
    ADD CONSTRAINT launches_action_check CHECK (action IN ('start', 'stop', 'forget'));
