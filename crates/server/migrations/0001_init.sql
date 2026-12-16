-- The cloud server's data. As in the desktop's database, every change to a
-- run starts by locking the run's row, so changes to one run happen one at a
-- time, and whether a runner is in charge is checked in the same transaction
-- as what it changes.

-- The ChatGPT sign-in, if there is one. Its tokens are sealed with the key in
-- GRATEFUL_TOKEN_KEY.
CREATE TABLE login (
    only_one BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (only_one),
    access_token BYTEA NOT NULL,
    refresh_token BYTEA NOT NULL,
    -- When the access token expires, in seconds since 1970.
    expires_at BIGINT NOT NULL,
    account_id TEXT
);

CREATE TABLE runs (
    id UUID PRIMARY KEY,
    title TEXT NOT NULL,
    repo TEXT NOT NULL,
    branch TEXT NOT NULL,
    model TEXT NOT NULL,
    mode TEXT NOT NULL CHECK (mode IN ('ask', 'plan', 'auto')),
    status TEXT NOT NULL CHECK (
        status IN ('running', 'asking', 'done', 'stopped', 'limit', 'failed', 'interrupted')
    ),
    -- Why its runner went away, if it is interrupted.
    problem TEXT,
    -- The latest runner's. Only it may change the run, and only while it runs.
    attempt BIGINT NOT NULL,
    -- When the user asked the latest runner to stop, in milliseconds since 1970.
    stop_asked_at BIGINT,
    -- Milliseconds since 1970, by the database's clock.
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL
);

CREATE INDEX runs_by_activity ON runs (updated_at DESC, id DESC);

CREATE INDEX runs_stopping ON runs (stop_asked_at) WHERE status = 'running';

-- Only ever added to, numbered from 1 without gaps. `body` is a
-- runner_core::event::Event as JSON, kept as written.
CREATE TABLE events (
    run_id UUID NOT NULL REFERENCES runs (id),
    seq BIGINT NOT NULL,
    body TEXT NOT NULL,
    PRIMARY KEY (run_id, seq)
);

-- What the user said that the agent has not read yet, as events.
CREATE TABLE inputs (
    id BIGSERIAL PRIMARY KEY,
    run_id UUID NOT NULL REFERENCES runs (id),
    body TEXT NOT NULL
);

CREATE INDEX inputs_by_run ON inputs (run_id, id);

-- Runners to start or stop, in order for each run. Each is saved with the
-- change that needs it and removed once the launcher has done it, so none is
-- lost when the server stops.
CREATE TABLE launches (
    id BIGSERIAL PRIMARY KEY,
    run_id UUID NOT NULL REFERENCES runs (id),
    attempt BIGINT NOT NULL,
    action TEXT NOT NULL CHECK (action IN ('start', 'stop'))
);

CREATE INDEX launches_by_run ON launches (run_id, id);

-- The reply a run's runner is writing, which follows the event numbered
-- `follows`. Postgres empties it if it crashes, which loses only live text.
CREATE UNLOGGED TABLE replies (
    run_id UUID PRIMARY KEY,
    -- The runner that may write it, or 0 when none may.
    attempt BIGINT NOT NULL,
    follows BIGINT NOT NULL,
    -- How many times it was started again, for watchers to tell.
    restarts BIGINT NOT NULL,
    text TEXT NOT NULL
);

CREATE FUNCTION now_ms() RETURNS BIGINT LANGUAGE SQL VOLATILE
    RETURN floor(extract(epoch FROM clock_timestamp()) * 1000)::BIGINT;

-- Events are only ever added, each right after the last.
CREATE FUNCTION events_only_grow() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP <> 'INSERT' THEN
        RAISE EXCEPTION 'events are only ever added';
    END IF;
    IF NEW.seq <> (SELECT COALESCE(MAX(seq), 0) + 1 FROM events WHERE run_id = NEW.run_id) THEN
        RAISE EXCEPTION 'event % of run % does not follow the last', NEW.seq, NEW.run_id;
    END IF;
    RETURN NEW;
END
$$;

CREATE TRIGGER events_only_grow BEFORE INSERT OR UPDATE OR DELETE ON events
    FOR EACH ROW EXECUTE FUNCTION events_only_grow();
