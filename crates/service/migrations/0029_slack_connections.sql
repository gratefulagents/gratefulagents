-- A project can have a Slack of its own, beside the one for all other runs.
-- The version stays after a disconnect, so a stale editor can't bring one back.
CREATE TABLE slack_connections (
    -- The project's id, or empty for all other runs.
    project TEXT PRIMARY KEY NOT NULL,
    installation TEXT NOT NULL,
    credential TEXT NOT NULL,
    status TEXT NOT NULL
);
INSERT INTO slack_connections SELECT '', installation, credential, status FROM slack_settings;
DROP TABLE slack_settings;
CREATE UNIQUE INDEX slack_installations ON slack_connections (installation)
    WHERE installation <> '';

-- The threads in which the owner spoke to the project's conversation. A reply
-- in an earlier one still goes there, and nowhere else once the Slack is used
-- for something else or the project is gone.
CREATE TABLE slack_project_threads (
    installation TEXT NOT NULL,
    thread TEXT NOT NULL,
    project TEXT NOT NULL,
    PRIMARY KEY (installation, thread)
);
