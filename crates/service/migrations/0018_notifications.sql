-- What this Mac signs notifications with, and how to notify each phone that
-- wants it. A browser takes only those signed with the key it was told.
ALTER TABLE phone_settings ADD COLUMN push_key BLOB;
ALTER TABLE phones ADD COLUMN push TEXT;
