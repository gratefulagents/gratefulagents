-- Where `changes` was when the user last wanted what they wrote read at once,
-- not after what the agent does now.
ALTER TABLE runs ADD COLUMN read_now BIGINT NOT NULL DEFAULT 0;
