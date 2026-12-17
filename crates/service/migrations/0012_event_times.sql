-- When each event was saved, in milliseconds since 1970. Null for those saved
-- before this was kept, and for those that came with a run that moved here.
ALTER TABLE events ADD COLUMN saved_at BIGINT;
