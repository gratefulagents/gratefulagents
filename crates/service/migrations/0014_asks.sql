-- The call a run asks the user about, until they answer. Until now one that
-- asked was idle, with the question the last of its events.
ALTER TABLE runs ADD COLUMN asks TEXT;
UPDATE runs SET asks = (
    SELECT json_extract(body, '$.call_id') FROM events
    WHERE run_id = runs.id ORDER BY seq DESC LIMIT 1
) WHERE status = 'asking';
