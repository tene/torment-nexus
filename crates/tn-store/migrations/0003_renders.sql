-- Narrated prose (design §10.2). A render covers one scene of one character's
-- perspective, events first_seq..=seq, in one style. `seq` is the last event
-- covered, so a render made on a parent branch before the fork point is visible
-- from the child through the usual lineage filter.
CREATE TABLE renders (
    branch        TEXT NOT NULL REFERENCES branches(id),
    character     TEXT NOT NULL,
    style_key     TEXT NOT NULL,
    first_seq     INTEGER NOT NULL,
    seq           INTEGER NOT NULL,
    paragraphs    TEXT NOT NULL,   -- JSON [Paragraph]
    llm_call      TEXT,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (branch, character, style_key, first_seq, seq)
);
CREATE INDEX renders_scene ON renders(character, first_seq, seq);
