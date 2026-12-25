-- Whether the user chose no folder for a run: its workspace is then one made
-- for it alone, which goes with it.
ALTER TABLE runs ADD COLUMN plain BOOLEAN NOT NULL DEFAULT FALSE;
