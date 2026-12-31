-- Only edits to notes advance the version. Deleting a conversation leaves
-- the project and its context intact.
CREATE TABLE projects (
    id TEXT PRIMARY KEY NOT NULL,
    version INTEGER NOT NULL CHECK (version >= 0),
    notes TEXT NOT NULL
);

-- The user's folder, never a run's private copy. One per project for now.
CREATE TABLE project_folders (
    folder TEXT PRIMARY KEY NOT NULL,
    project TEXT NOT NULL REFERENCES projects(id)
);
CREATE UNIQUE INDEX project_location ON project_folders (project);

ALTER TABLE runs ADD COLUMN coordinates TEXT REFERENCES projects(id);
CREATE UNIQUE INDEX project_conversation ON runs (coordinates) WHERE coordinates IS NOT NULL;

-- A worker is independent of the conversation that started it.
ALTER TABLE runs ADD COLUMN worker_for TEXT REFERENCES projects(id);
CREATE INDEX project_workers ON runs (worker_for) WHERE worker_for IS NOT NULL;

-- A replay must not repeat an effect, even if the target has been deleted.
CREATE TABLE project_calls (
    run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    call_id TEXT NOT NULL,
    PRIMARY KEY (run_id, call_id)
);
