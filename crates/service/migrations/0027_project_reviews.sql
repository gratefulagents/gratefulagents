-- A failed or interrupted review is not an invitation to ask another model.
-- A human can still answer the question. project_calls guards the effect.
CREATE TABLE project_reviews (
    run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    user_seq INTEGER NOT NULL,
    call_id TEXT NOT NULL,
    PRIMARY KEY (run_id, user_seq),
    UNIQUE (run_id, call_id)
);

-- Removing and reattaching the very same path invalidates a pending review.
ALTER TABLE projects ADD COLUMN membership INTEGER NOT NULL DEFAULT 0;
CREATE TRIGGER project_attached AFTER INSERT ON project_folders BEGIN
    UPDATE projects SET membership = membership + 1 WHERE id = NEW.project;
END;
CREATE TRIGGER project_detached AFTER DELETE ON project_folders BEGIN
    UPDATE projects SET membership = membership + 1 WHERE id = OLD.project;
END;
