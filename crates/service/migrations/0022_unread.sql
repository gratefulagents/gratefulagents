-- Whether a run ended by itself and the user has not looked at it since.
ALTER TABLE runs ADD COLUMN unread BOOLEAN NOT NULL DEFAULT FALSE;
