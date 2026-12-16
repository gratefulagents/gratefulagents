-- A run can be deleted, with all it saved.

ALTER TABLE events
    DROP CONSTRAINT events_run_id_fkey,
    ADD CONSTRAINT events_run_id_fkey
        FOREIGN KEY (run_id) REFERENCES runs (id) ON DELETE CASCADE;

ALTER TABLE inputs
    DROP CONSTRAINT inputs_run_id_fkey,
    ADD CONSTRAINT inputs_run_id_fkey
        FOREIGN KEY (run_id) REFERENCES runs (id) ON DELETE CASCADE;

-- Stopping a deleted run's runner and deleting its disk come after the run.
ALTER TABLE launches DROP CONSTRAINT launches_run_id_fkey;

-- Events are only ever added, each right after the last, and go only with
-- their run.
CREATE OR REPLACE FUNCTION events_only_grow() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' AND NOT EXISTS (SELECT FROM runs WHERE id = OLD.run_id) THEN
        RETURN OLD;
    END IF;
    IF TG_OP <> 'INSERT' THEN
        RAISE EXCEPTION 'events are only ever added';
    END IF;
    IF NEW.seq <> (SELECT COALESCE(MAX(seq), 0) + 1 FROM events WHERE run_id = NEW.run_id) THEN
        RAISE EXCEPTION 'event % of run % does not follow the last', NEW.seq, NEW.run_id;
    END IF;
    RETURN NEW;
END
$$;
