-- Previous server versions read and delete every row of login. Keep that
-- table as the ChatGPT partition so they can still refresh the original
-- credentials during rollout and cannot read or delete Claude credentials.
ALTER TABLE login ADD COLUMN provider TEXT NOT NULL DEFAULT 'chatgpt';
CREATE TABLE provider_logins (
    LIKE login INCLUDING DEFAULTS,
    UNIQUE (provider)
) PARTITION BY LIST (provider);
ALTER TABLE provider_logins ALTER COLUMN provider DROP DEFAULT;
ALTER TABLE provider_logins ATTACH PARTITION login FOR VALUES IN ('chatgpt');
CREATE TABLE claude_login PARTITION OF provider_logins FOR VALUES IN ('claude');

-- The model a runner loaded for this turn. The user's next choice can
-- change while it is still using its original subscription.
ALTER TABLE runs ADD COLUMN turn_model TEXT, ADD COLUMN turn_effort TEXT;
