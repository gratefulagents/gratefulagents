-- The Keychain holds the tokens and inbox key. A fresh installation after
-- disconnect must not inherit the previous owner's threads or buttons.
CREATE TABLE slack_settings (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    installation TEXT NOT NULL,
    credential TEXT NOT NULL,
    status TEXT NOT NULL
);
INSERT INTO slack_settings VALUES (1, '', '', '{}');

CREATE TABLE slack_inbox (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    installation TEXT NOT NULL,
    delivery TEXT NOT NULL,
    lane TEXT NOT NULL,
    body BLOB,
    received INTEGER NOT NULL,
    retry_at INTEGER NOT NULL DEFAULT 0,
    UNIQUE (installation, delivery)
);
CREATE INDEX slack_waiting ON slack_inbox (installation, lane, id) WHERE body IS NOT NULL;

CREATE TABLE slack_runs (
    run_id TEXT PRIMARY KEY REFERENCES runs(id) ON DELETE CASCADE,
    installation TEXT NOT NULL,
    channel TEXT NOT NULL,
    thread TEXT NOT NULL,
    requester TEXT NOT NULL,
    current_run INTEGER NOT NULL DEFAULT 1,
    last_message TEXT,
    seen INTEGER NOT NULL DEFAULT 0,
    answer_seq INTEGER NOT NULL DEFAULT 0,
    shown TEXT NOT NULL DEFAULT '',
    progress_ts TEXT,
    refreshed INTEGER NOT NULL DEFAULT 0
);
CREATE UNIQUE INDEX slack_threads ON slack_runs (installation, channel, thread) WHERE current_run = 1;

CREATE TABLE slack_drafts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id TEXT NOT NULL REFERENCES slack_runs(run_id) ON DELETE CASCADE,
    seq INTEGER NOT NULL,
    channel TEXT NOT NULL,
    thread TEXT NOT NULL,
    card_ts TEXT,
    resolved TEXT,
    UNIQUE (run_id, seq)
);
CREATE TABLE slack_delivery (
    run_id TEXT PRIMARY KEY REFERENCES slack_runs(run_id) ON DELETE CASCADE,
    seq INTEGER NOT NULL,
    part INTEGER NOT NULL,
    stream_ts TEXT
);
CREATE TABLE slack_feedback (
    run_id TEXT NOT NULL REFERENCES slack_runs(run_id) ON DELETE CASCADE,
    seq INTEGER NOT NULL,
    helpful INTEGER NOT NULL,
    PRIMARY KEY (run_id, seq)
);
