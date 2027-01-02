-- A project can have a Slack of its own, beside the one for all other runs,
-- which has no project here.
ALTER TABLE slack_settings RENAME TO slack_connections;
ALTER TABLE slack_connections DROP COLUMN only_one;
ALTER TABLE slack_connections ADD COLUMN project UUID UNIQUE REFERENCES projects (id);

-- For a copy of the server from before this, until it is replaced.
CREATE VIEW slack_settings AS
    SELECT revision, sealed, live_revision, live_at, workspace, app_id, bot_id
    FROM slack_connections WHERE project IS NULL;

-- Whose Slack the thread of a run is in.
ALTER TABLE slack_runs ADD COLUMN project UUID REFERENCES projects (id) ON DELETE SET NULL;

-- The threads in which the owner spoke to the project's conversation. A reply
-- in an earlier one still goes there, and nowhere else once the Slack is used
-- for something else or the project is gone.
CREATE TABLE slack_project_threads (
    team TEXT NOT NULL,
    bot TEXT NOT NULL,
    owner TEXT NOT NULL,
    thread TEXT NOT NULL,
    project UUID NOT NULL,
    PRIMARY KEY (team, bot, owner, thread)
);
