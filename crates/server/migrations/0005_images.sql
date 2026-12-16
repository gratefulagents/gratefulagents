-- The bytes of the images that a run's events and inputs name, by their hash.
CREATE TABLE images (
    run_id UUID NOT NULL REFERENCES runs (id) ON DELETE CASCADE,
    id TEXT NOT NULL,
    bytes BYTEA NOT NULL,
    PRIMARY KEY (run_id, id)
);

-- They are PNGs and JPEGs, which do not get smaller.
ALTER TABLE images ALTER COLUMN bytes SET STORAGE EXTERNAL;
