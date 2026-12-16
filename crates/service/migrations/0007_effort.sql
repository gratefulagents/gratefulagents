-- How hard a run's model thinks, as ChatGPT names the level. Null leaves it to
-- the model, as it was for every run before.
ALTER TABLE runs ADD COLUMN effort TEXT;
