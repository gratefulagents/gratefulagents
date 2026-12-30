-- The port phones come in through, once there is one. Each user of a Mac has
-- another, and phones know theirs, so it stays the same.
ALTER TABLE phone_settings ADD COLUMN port INTEGER;
-- It was the same for all before.
UPDATE phone_settings SET port = 47319 WHERE EXISTS (SELECT 1 FROM phones);
