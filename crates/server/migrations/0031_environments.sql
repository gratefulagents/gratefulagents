-- What the user set for each repository's runs: a setup script, variables
-- and secrets. All of it is sealed with the key in GRATEFUL_TOKEN_KEY, under
-- its repository, so that one cannot stand in for another's.
CREATE TABLE environments (
    repo TEXT PRIMARY KEY,
    sealed BYTEA NOT NULL
);
