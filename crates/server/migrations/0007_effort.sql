-- How hard a run's model thinks, as ChatGPT names the level. Null leaves it to
-- the model, as it was for every run before.
ALTER TABLE runs ADD COLUMN effort TEXT;

-- The model's summary of its thinking, which comes before the reply's text.
ALTER TABLE replies ADD COLUMN thinking TEXT NOT NULL DEFAULT '';
