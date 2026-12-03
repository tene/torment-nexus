-- World files being written in the web UI before import.
CREATE TABLE world_drafts (
    id TEXT PRIMARY KEY,
    description TEXT NOT NULL,
    toml TEXT NOT NULL,
    -- Why the file doesn't load, if it doesn't.
    problem TEXT,
    -- The world it was imported as, once imported.
    world TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
