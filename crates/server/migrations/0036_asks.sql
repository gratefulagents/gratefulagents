-- The call a run asks the user about, until they answer. Until now one that
-- asked was idle, with the question the last of its events. Taken from its
-- text, as Postgres cannot read JSON that holds a \u0000.
ALTER TABLE runs ADD COLUMN asks TEXT;
UPDATE runs SET asks = (
    SELECT substring(body FROM '^\{"type":"asked","call_id":"([^"]*)"') FROM events
    WHERE run_id = runs.id ORDER BY seq DESC LIMIT 1
) WHERE status = 'asking';
