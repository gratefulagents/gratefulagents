-- A project has a name of its own and can have several repositories, each
-- with the branch that its new workers start from.
ALTER TABLE projects ADD COLUMN name TEXT NOT NULL DEFAULT '';

-- As the user wrote it, unlike the normalized `repo`. NULL for a project from
-- before this, or from a copy of the server from before it: its runs tell.
ALTER TABLE project_repositories ADD COLUMN location TEXT;
ALTER TABLE project_repositories ADD COLUMN branch TEXT;
ALTER TABLE project_repositories ADD COLUMN position BIGINT GENERATED ALWAYS AS IDENTITY;
CREATE INDEX project_members ON project_repositories (project);
