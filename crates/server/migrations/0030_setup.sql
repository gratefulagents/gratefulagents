-- The user's own setup, as the app gives it: their standing instructions,
-- skills and MCP servers, as JSON. The values its servers' ${NAME}s stand for
-- are sealed with the key in GRATEFUL_TOKEN_KEY.
CREATE TABLE setup (
    only_one BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (only_one),
    body TEXT NOT NULL,
    sealed_values BYTEA NOT NULL
);

-- Changes runs in the cloud made to it, until the app has made them too.
CREATE TABLE setup_changes (
    id BIGSERIAL PRIMARY KEY,
    body TEXT NOT NULL
);

-- The run and call of each change made, so that none is made twice.
CREATE TABLE setup_calls (
    run_id UUID NOT NULL REFERENCES runs (id) ON DELETE CASCADE,
    call_id TEXT NOT NULL,
    PRIMARY KEY (run_id, call_id)
);

-- The cloud's own sign-ins to the user's web servers, by address, sealed.
CREATE TABLE sign_ins (
    url TEXT PRIMARY KEY,
    sealed BYTEA NOT NULL
);
