-- What the files of a run's folder were, as Git trees whose objects are in
-- the repository's own history: as its agent set to work, and as the run went
-- idle (`ended`). `seq` is the run's last event then, `n` their order, and
-- `head` the commit checked out then, if there was one.
CREATE TABLE snapshots (
    run_id TEXT NOT NULL REFERENCES runs (id),
    n BIGINT NOT NULL,
    seq BIGINT NOT NULL,
    ended BOOLEAN NOT NULL,
    tree TEXT NOT NULL,
    head TEXT,
    PRIMARY KEY (run_id, n)
);
