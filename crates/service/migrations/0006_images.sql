-- The bytes of the images that a run's events and inputs name, by their hash.
CREATE TABLE images (
    run_id TEXT NOT NULL REFERENCES runs (id),
    id TEXT NOT NULL,
    bytes BLOB NOT NULL,
    PRIMARY KEY (run_id, id)
);
