-- The user's GitHub token, if they gave one, for the runs' pods. Sealed with
-- the key in GRATEFUL_TOKEN_KEY.
CREATE TABLE github (
    only_one BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (only_one),
    token BYTEA NOT NULL,
    -- Whose it is: the account's name and number.
    login TEXT NOT NULL,
    account BIGINT NOT NULL,
    -- When it expires, in seconds since 1970, if GitHub says.
    expires_at BIGINT
);
