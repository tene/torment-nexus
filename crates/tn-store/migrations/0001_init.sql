-- The akashic record and everything stored beside it (design §4.6).

CREATE TABLE worlds (
    id            TEXT PRIMARY KEY,
    name          TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL
);

CREATE TABLE branches (
    id            TEXT PRIMARY KEY,
    world         TEXT NOT NULL REFERENCES worlds(id),
    parent        TEXT REFERENCES branches(id),
    fork_seq      INTEGER NOT NULL,
    label         TEXT NOT NULL,
    paused        INTEGER NOT NULL DEFAULT 0,
    created_at_ms INTEGER NOT NULL
);

-- seq continues across a fork: a child's first event is fork_seq + 1, so
-- (lineage, seq) orders every event a branch can see.
CREATE TABLE events (
    id            TEXT PRIMARY KEY,
    branch        TEXT NOT NULL REFERENCES branches(id),
    seq           INTEGER NOT NULL,
    world_time    INTEGER NOT NULL,
    location      TEXT,
    actor         TEXT,
    kind_tag      TEXT NOT NULL,
    kind          TEXT NOT NULL,   -- JSON EventKind
    vis_tag       TEXT NOT NULL,
    visibility    TEXT NOT NULL,   -- JSON Visibility
    caused_by     TEXT,
    source        TEXT NOT NULL,   -- JSON Source
    llm_call      TEXT,
    created_at_ms INTEGER NOT NULL,
    UNIQUE (branch, seq)
);
CREATE INDEX events_location ON events(branch, location, seq);
CREATE INDEX events_actor ON events(branch, actor, seq);

-- Who receives a Private or Targeted event directly.
CREATE TABLE event_audience (
    event   TEXT NOT NULL REFERENCES events(id),
    branch  TEXT NOT NULL,
    seq     INTEGER NOT NULL,
    entity  TEXT NOT NULL,
    PRIMARY KEY (event, entity)
);
CREATE INDEX audience_entity ON event_audience(entity, branch, seq);

CREATE TABLE perceptions (
    event      TEXT NOT NULL REFERENCES events(id),
    branch     TEXT NOT NULL,
    seq        INTEGER NOT NULL,
    observer   TEXT NOT NULL,
    world_time INTEGER NOT NULL,
    channel    TEXT NOT NULL,
    fidelity   TEXT NOT NULL,
    text       TEXT NOT NULL,
    PRIMARY KEY (event, observer, channel)
);
CREATE INDEX perceptions_observer ON perceptions(observer, branch, seq);

CREATE TABLE snapshots (
    branch TEXT NOT NULL REFERENCES branches(id),
    seq    INTEGER NOT NULL,
    state  TEXT NOT NULL,          -- JSON WorldState
    PRIMARY KEY (branch, seq)
);

CREATE TABLE llm_calls (
    id             TEXT PRIMARY KEY,
    started_at_ms  INTEGER NOT NULL,
    finished_at_ms INTEGER NOT NULL,
    role           TEXT NOT NULL,
    world          TEXT,
    branch         TEXT,
    actor          TEXT,
    run            TEXT,
    profile        TEXT NOT NULL,
    backend        TEXT NOT NULL,
    model          TEXT NOT NULL,
    request        TEXT NOT NULL,  -- JSON wire request
    response       TEXT,           -- JSON CompletionResponse
    error          TEXT,
    input_tokens       INTEGER NOT NULL,
    output_tokens      INTEGER NOT NULL,
    cache_read_tokens  INTEGER NOT NULL,
    cache_write_tokens INTEGER NOT NULL,
    cost_usd       REAL NOT NULL,
    attempts       INTEGER NOT NULL
);
CREATE INDEX llm_calls_finished ON llm_calls(finished_at_ms);
