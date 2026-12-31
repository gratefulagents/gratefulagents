-- Several folders can share a project, and a project can start with none.
-- One from before has no name of its own.
ALTER TABLE projects ADD COLUMN name TEXT NOT NULL DEFAULT '';

-- A folder is still in one project at most: it is the table's key.
DROP INDEX project_location;
CREATE INDEX project_workspaces ON project_folders (project);
