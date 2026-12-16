-- When each moment of a run's files was kept, in milliseconds since 1970, to
-- tell when two runs in one folder were at work at once. Null for those kept
-- before.
ALTER TABLE snapshots ADD COLUMN taken BIGINT;
