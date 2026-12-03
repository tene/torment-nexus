-- Pages fetched from reference wikis (design §8.3), keyed by request URL. Holds
-- no event or owner data; safe to clear.
CREATE TABLE wiki_cache (
    url        TEXT PRIMARY KEY,
    body       TEXT NOT NULL,
    fetched_at INTEGER NOT NULL   -- unix seconds
);
