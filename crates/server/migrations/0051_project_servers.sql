-- The names of the user's MCP servers that its runs use, as JSON, or NULL for
-- all of them, also those added later.
ALTER TABLE projects ADD COLUMN servers TEXT;
