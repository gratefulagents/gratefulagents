-- Runs that moved here from the user's Mac: the move that made each, so the
-- same move asked again finds it, and the files it came with.
ALTER TABLE runs ADD COLUMN moved_from TEXT UNIQUE;
CREATE TABLE packs (
    run_id UUID PRIMARY KEY REFERENCES runs (id) ON DELETE CASCADE,
    pack TEXT NOT NULL
);
-- Whether the latest runner was started with no turn, to do the user's work
-- on the files, such as packing them to move to the Mac.
ALTER TABLE runs ADD COLUMN woken BOOLEAN NOT NULL DEFAULT FALSE;
