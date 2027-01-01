-- A run without a folder can be in a project too, and so can the conversation
-- of a project that has no folders.
ALTER TABLE runs ADD COLUMN project TEXT REFERENCES projects(id);
CREATE INDEX project_runs ON runs (project) WHERE project IS NOT NULL;

-- Whether the last task of a run came from its project's conversation, which
-- then hears how it ended, and whether that is still due.
ALTER TABLE runs ADD COLUMN delegated BOOLEAN NOT NULL DEFAULT FALSE;
ALTER TABLE runs ADD COLUMN report_due BOOLEAN NOT NULL DEFAULT FALSE;
UPDATE runs SET delegated = TRUE WHERE worker_for IS NOT NULL AND (
    SELECT json_extract(body, '$.delegated') FROM events
    WHERE run_id = runs.id AND json_extract(body, '$.type') = 'user'
    ORDER BY seq DESC LIMIT 1
) IS TRUE;

-- Out of the way in the app, but with all it has.
ALTER TABLE projects ADD COLUMN archived BOOLEAN NOT NULL DEFAULT FALSE;

-- They were all called the same. Without a name of its own, a project goes by
-- that of its first folder.
UPDATE runs SET title = COALESCE(
    (SELECT NULLIF(name, '') FROM projects WHERE id = runs.coordinates),
    (SELECT NULLIF(replace(folder, rtrim(folder, replace(folder, '/', '')), ''), '')
     FROM project_folders WHERE project = runs.coordinates ORDER BY rowid LIMIT 1),
    title
) WHERE coordinates IS NOT NULL AND title = 'Project conversation';

-- One message can ask for several things. Each is still reviewed only once.
CREATE TABLE project_reviewed (
    run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    call_id TEXT NOT NULL,
    user_seq INTEGER NOT NULL,
    PRIMARY KEY (run_id, call_id)
);
INSERT INTO project_reviewed SELECT run_id, call_id, user_seq FROM project_reviews;
DROP TABLE project_reviews;
ALTER TABLE project_reviewed RENAME TO project_reviews;
