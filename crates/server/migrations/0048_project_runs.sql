-- A run without a repository can be in a project too, and so can the
-- conversation of a project that has none.
ALTER TABLE runs ADD COLUMN project UUID REFERENCES projects (id);
CREATE INDEX project_runs ON runs (project) WHERE project IS NOT NULL;

-- Whether the last task of a run came from its project's conversation, which
-- then hears how it ended, and whether that is still due.
ALTER TABLE runs ADD COLUMN delegated BOOLEAN NOT NULL DEFAULT FALSE;
ALTER TABLE runs ADD COLUMN report_due BOOLEAN NOT NULL DEFAULT FALSE;
CREATE INDEX reports_due ON runs (updated_at) WHERE report_due;
UPDATE runs SET delegated = TRUE WHERE worker_for IS NOT NULL AND COALESCE(
    (SELECT body LIKE '%,"delegated":true}' FROM inputs
     WHERE run_id = runs.id AND starts_with(body, '{"type":"user",') ORDER BY id DESC LIMIT 1),
    (SELECT body LIKE '%,"delegated":true}' FROM events
     WHERE run_id = runs.id AND starts_with(body, '{"type":"user",') ORDER BY seq DESC LIMIT 1)
);

-- Out of the way in the app, but with all it has.
ALTER TABLE projects ADD COLUMN archived BOOLEAN NOT NULL DEFAULT FALSE;

-- They were all called the same. Without a name of its own, a project goes by
-- that of its first repository.
UPDATE runs SET title = COALESCE(
    (SELECT NULLIF(name, '') FROM projects WHERE id = runs.coordinates),
    (SELECT NULLIF(regexp_replace(regexp_replace(
         rtrim(COALESCE(location, repo), '/'), '^.*/', ''), '(\.git)+$', ''), '')
     FROM project_repositories WHERE project = runs.coordinates ORDER BY position LIMIT 1),
    title
) WHERE coordinates IS NOT NULL AND title = 'Project conversation';

-- One message can ask for several things. Each is still reviewed only once.
ALTER TABLE project_reviews DROP CONSTRAINT project_reviews_pkey;
ALTER TABLE project_reviews DROP CONSTRAINT project_reviews_run_id_call_id_key;
ALTER TABLE project_reviews ADD PRIMARY KEY (run_id, call_id);
