-- Embedding cache (design §9.5), content-addressed: the same text under the same
-- model always has the same vector, so this holds no event or owner data.
CREATE TABLE embeddings (
    model     TEXT NOT NULL,
    text_hash TEXT NOT NULL,
    vector    BLOB NOT NULL,   -- little-endian f32
    PRIMARY KEY (model, text_hash)
);
