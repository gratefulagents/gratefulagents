-- Whether this Mac lets the user's phones in, and which. Of each one's sign-in
-- only a digest is kept, which lets nobody in.
CREATE TABLE phone_settings (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    is_on INTEGER NOT NULL
);
INSERT INTO phone_settings VALUES (1, 0);

-- Ids sort by when each was let in.
CREATE TABLE phones (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    digest TEXT NOT NULL UNIQUE,
    seen_at BIGINT NOT NULL
);
