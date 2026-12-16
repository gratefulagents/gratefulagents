-- What waits for the agent can now be an answer as well as a message, so it is
-- kept as a runner_core::event::Event, like what is already in `events`.
ALTER TABLE inputs RENAME COLUMN text TO body;
UPDATE inputs SET body = json_object('type', 'user', 'text', body);
