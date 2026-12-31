-- Only edits to the notes advance the version. Deleting the conversation
-- leaves the project and its notes intact.
CREATE TABLE projects (
    id UUID PRIMARY KEY,
    version BIGINT NOT NULL DEFAULT 0 CHECK (version >= 0),
    notes TEXT NOT NULL DEFAULT '{}'
);

-- Claim the normalized repository before making its project. The foreign
-- key is checked at commit so two first edits never leave an orphan.
CREATE TABLE project_repositories (
    repo TEXT PRIMARY KEY,
    project UUID NOT NULL REFERENCES projects (id) DEFERRABLE INITIALLY DEFERRED
);

ALTER TABLE runs ADD COLUMN coordinates UUID REFERENCES projects (id);
CREATE UNIQUE INDEX project_conversation ON runs (coordinates) WHERE coordinates IS NOT NULL;

-- A worker can outlive the conversation that started it.
ALTER TABLE runs ADD COLUMN worker_for UUID REFERENCES projects (id);
CREATE INDEX project_workers ON runs (worker_for) WHERE worker_for IS NOT NULL;

-- Keep the result with the caller, not with the run it acted on.
CREATE TABLE project_calls (
    run_id UUID NOT NULL REFERENCES runs (id) ON DELETE CASCADE,
    call_id TEXT NOT NULL,
    reply TEXT NOT NULL,
    PRIMARY KEY (run_id, call_id)
);

-- The app chooses run ids. Reusing one would give an old pod, identified
-- by run id and attempt, access to a new project or its conversation.
CREATE TABLE retired_runs (id UUID PRIMARY KEY);
