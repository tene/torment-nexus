//! SQLite storage for the akashic record (design §4).
//!
//! - Events are append-only. A branch sees its ancestors' events up to each fork
//!   point, then its own; sequence numbers continue across forks.
//! - `StateChange` events are validated against current state before they are
//!   written, so the stored log always folds cleanly.
//! - [`Perspective`] is the only view character minds get (design §6.3).
//! - The store is also the gateway's [`tn_llm::CallSink`].

mod calls;
mod drafts;
mod embeddings;
mod perspective;
mod renders;

use std::collections::HashMap;
use std::path::Path;
use std::str::FromStr;
use std::sync::{Arc, Mutex};

use serde::Serialize;
use serde::de::DeserializeOwned;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteRow};
use sqlx::{QueryBuilder, Row, Sqlite, SqlitePool};
use thiserror::Error;
use tn_core::{
    Branch, BranchId, EntityId, Event, EventDraft, EventId, EventKind, Fidelity, Perception,
    PerceptionDraft, Sense, StateError, World, WorldId, WorldState, now_ms,
};

pub use drafts::WorldDraft;
pub use embeddings::text_hash;
pub use perspective::Perspective;
pub use renders::{Paragraph, Render};

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("database: {0}")]
    Db(#[from] sqlx::Error),
    #[error("migration: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),
    #[error("serialization: {0}")]
    Json(#[from] serde_json::Error),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("state change {index} rejected: {error}")]
    InvalidState { index: usize, error: StateError },
    #[error("stored state does not fold: event {seq} op {index}: {error}")]
    Corrupt {
        seq: u64,
        index: usize,
        error: StateError,
    },
    #[error("cannot fork {branch} at {fork_seq}: its head is {head}")]
    BadFork {
        branch: BranchId,
        fork_seq: u64,
        head: u64,
    },
    #[error("bad stored value: {0}")]
    Decode(String),
}

pub type Result<T, E = StoreError> = std::result::Result<T, E>;

/// Filters for [`Store::events`]. All bounds are on `seq`.
#[derive(Clone, Debug, Default)]
pub struct EventQuery {
    pub after_seq: Option<u64>,
    pub up_to: Option<u64>,
    pub location: Option<EntityId>,
    pub actor: Option<EntityId>,
    pub kind_tag: Option<String>,
    pub limit: Option<u32>,
}

/// One branch in a lineage, and the highest seq visible from it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Segment {
    pub branch: BranchId,
    pub max_seq: Option<u64>,
}

struct Inner {
    pool: SqlitePool,
    /// Serializes appends so seq allocation and state validation are race-free.
    write: tokio::sync::Mutex<()>,
    /// Cached head state per branch.
    heads: Mutex<HashMap<BranchId, (u64, WorldState)>>,
    snapshot_every: u64,
}

#[derive(Clone)]
pub struct Store {
    inner: Arc<Inner>,
}

pub(crate) fn to_json<T: Serialize>(v: &T) -> Result<String> {
    Ok(serde_json::to_string(v)?)
}

pub(crate) fn from_json<T: DeserializeOwned>(s: &str) -> Result<T> {
    Ok(serde_json::from_str(s)?)
}

pub(crate) fn parse_id<T: FromStr>(s: &str) -> Result<T> {
    s.parse()
        .map_err(|_| StoreError::Decode(format!("bad id {s:?}")))
}

fn enum_str<T: Serialize>(v: &T) -> Result<String> {
    match serde_json::to_value(v)? {
        serde_json::Value::String(s) => Ok(s),
        other => Err(StoreError::Decode(format!(
            "expected string enum, got {other}"
        ))),
    }
}

fn enum_from<T: DeserializeOwned>(s: &str) -> Result<T> {
    Ok(serde_json::from_value(serde_json::Value::String(
        s.to_owned(),
    ))?)
}

pub(crate) fn event_from_row(r: &SqliteRow) -> Result<Event> {
    Ok(Event {
        id: parse_id(r.get::<&str, _>("id"))?,
        branch: parse_id(r.get::<&str, _>("branch"))?,
        seq: r.get::<i64, _>("seq") as u64,
        world_time: tn_core::WorldTime(r.get("world_time")),
        location: r.get::<Option<String>, _>("location").map(EntityId),
        actor: r.get::<Option<String>, _>("actor").map(EntityId),
        kind: from_json(r.get("kind"))?,
        visibility: from_json(r.get("visibility"))?,
        caused_by: r
            .get::<Option<&str>, _>("caused_by")
            .map(parse_id)
            .transpose()?,
        source: from_json(r.get("source"))?,
        created_at_ms: r.get("created_at_ms"),
    })
}

pub(crate) fn perception_from_row(r: &SqliteRow) -> Result<Perception> {
    Ok(Perception {
        event: parse_id(r.get::<&str, _>("event"))?,
        branch: parse_id(r.get::<&str, _>("branch"))?,
        seq: r.get::<i64, _>("seq") as u64,
        observer: EntityId(r.get("observer")),
        world_time: tn_core::WorldTime(r.get("world_time")),
        channel: enum_from::<Sense>(r.get("channel"))?,
        fidelity: enum_from::<Fidelity>(r.get("fidelity"))?,
        text: r.get("text"),
    })
}

fn branch_from_row(r: &SqliteRow) -> Result<Branch> {
    Ok(Branch {
        id: parse_id(r.get::<&str, _>("id"))?,
        world: parse_id(r.get::<&str, _>("world"))?,
        parent: r
            .get::<Option<&str>, _>("parent")
            .map(parse_id)
            .transpose()?,
        fork_seq: r.get::<i64, _>("fork_seq") as u64,
        label: r.get("label"),
        paused: r.get::<i64, _>("paused") != 0,
        created_at_ms: r.get("created_at_ms"),
    })
}

/// Append `(branch = ? AND seq <= ?) OR ...` for a lineage, wrapped in parentheses.
/// `alias` prefixes the column names.
pub(crate) fn push_lineage(qb: &mut QueryBuilder<'_, Sqlite>, segments: &[Segment], alias: &str) {
    qb.push("(");
    for (i, s) in segments.iter().enumerate() {
        if i > 0 {
            qb.push(" OR ");
        }
        qb.push(format!("({alias}branch = "));
        qb.push_bind(s.branch.to_string());
        if let Some(max) = s.max_seq {
            qb.push(format!(" AND {alias}seq <= "));
            qb.push_bind(max as i64);
        }
        qb.push(")");
    }
    qb.push(")");
}

impl Store {
    /// Open (creating if needed) a database file and run migrations.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self> {
        let opts = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(opts)
            .await?;
        Self::from_pool(pool).await
    }

    /// A private in-memory database, for tests.
    pub async fn open_in_memory() -> Result<Self> {
        let opts = SqliteConnectOptions::from_str("sqlite::memory:")?.foreign_keys(true);
        // One connection: each in-memory connection would otherwise be its own database.
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(opts)
            .await?;
        Self::from_pool(pool).await
    }

    async fn from_pool(pool: SqlitePool) -> Result<Self> {
        sqlx::migrate!("./migrations").run(&pool).await?;
        Ok(Self {
            inner: Arc::new(Inner {
                pool,
                write: tokio::sync::Mutex::new(()),
                heads: Mutex::new(HashMap::new()),
                snapshot_every: 500,
            }),
        })
    }

    pub(crate) fn pool(&self) -> &SqlitePool {
        &self.inner.pool
    }

    // ---- worlds and branches ----

    pub async fn create_world(&self, name: &str) -> Result<World> {
        let w = World {
            id: WorldId::new(),
            name: name.to_owned(),
            created_at_ms: now_ms(),
        };
        sqlx::query("INSERT INTO worlds (id, name, created_at_ms) VALUES (?, ?, ?)")
            .bind(w.id.to_string())
            .bind(&w.name)
            .bind(w.created_at_ms)
            .execute(self.pool())
            .await?;
        Ok(w)
    }

    /// Store the definition a world was imported from (opaque JSON to the store).
    pub async fn set_world_definition(&self, world: WorldId, json: &str) -> Result<()> {
        sqlx::query("UPDATE worlds SET definition = ? WHERE id = ?")
            .bind(json)
            .bind(world.to_string())
            .execute(self.pool())
            .await?;
        Ok(())
    }

    pub async fn world_definition(&self, world: WorldId) -> Result<Option<String>> {
        Ok(
            sqlx::query_scalar::<_, Option<String>>("SELECT definition FROM worlds WHERE id = ?")
                .bind(world.to_string())
                .fetch_optional(self.pool())
                .await?
                .flatten(),
        )
    }

    pub async fn worlds(&self) -> Result<Vec<World>> {
        let rows = sqlx::query("SELECT id, name, created_at_ms FROM worlds ORDER BY created_at_ms")
            .fetch_all(self.pool())
            .await?;
        rows.iter()
            .map(|r| {
                Ok(World {
                    id: parse_id(r.get::<&str, _>("id"))?,
                    name: r.get("name"),
                    created_at_ms: r.get("created_at_ms"),
                })
            })
            .collect()
    }

    /// Delete a world with every branch, event, perception, snapshot and
    /// render in it. The record of LLM calls (and so the budget) is kept, and a
    /// draft it was imported from goes back to being a draft.
    pub async fn delete_world(&self, world: WorldId) -> Result<()> {
        let _guard = self.inner.write.lock().await;
        let branches = self.branches(world).await?;
        let mut tx = self.pool().begin().await?;
        for table in [
            "perceptions",
            "event_audience",
            "events",
            "snapshots",
            "renders",
        ] {
            sqlx::query(&format!(
                "DELETE FROM {table} WHERE branch IN (SELECT id FROM branches WHERE world = ?)"
            ))
            .bind(world.to_string())
            .execute(&mut *tx)
            .await?;
        }
        for q in [
            "DELETE FROM branches WHERE world = ?",
            "UPDATE world_drafts SET world = NULL WHERE world = ?",
            "DELETE FROM worlds WHERE id = ?",
        ] {
            sqlx::query(q)
                .bind(world.to_string())
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        let mut heads = self.inner.heads.lock().unwrap();
        for b in branches {
            heads.remove(&b.id);
        }
        Ok(())
    }

    async fn insert_branch(&self, b: &Branch) -> Result<()> {
        sqlx::query(
            "INSERT INTO branches (id, world, parent, fork_seq, label, paused, created_at_ms) VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(b.id.to_string())
        .bind(b.world.to_string())
        .bind(b.parent.map(|p| p.to_string()))
        .bind(b.fork_seq as i64)
        .bind(&b.label)
        .bind(b.paused as i64)
        .bind(b.created_at_ms)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// A new root timeline for a world.
    pub async fn create_branch(&self, world: WorldId, label: &str) -> Result<Branch> {
        let b = Branch {
            id: BranchId::new(),
            world,
            parent: None,
            fork_seq: 0,
            label: label.to_owned(),
            paused: false,
            created_at_ms: now_ms(),
        };
        self.insert_branch(&b).await?;
        Ok(b)
    }

    /// A new branch that inherits `parent`'s events with `seq <= fork_seq`.
    pub async fn fork(&self, parent: BranchId, fork_seq: u64, label: &str) -> Result<Branch> {
        let p = self.branch(parent).await?;
        let head = self.head_seq(parent).await?;
        if fork_seq > head {
            return Err(StoreError::BadFork {
                branch: parent,
                fork_seq,
                head,
            });
        }
        let b = Branch {
            id: BranchId::new(),
            world: p.world,
            parent: Some(parent),
            fork_seq,
            label: label.to_owned(),
            paused: false,
            created_at_ms: now_ms(),
        };
        self.insert_branch(&b).await?;
        Ok(b)
    }

    pub async fn branch(&self, id: BranchId) -> Result<Branch> {
        let row = sqlx::query("SELECT * FROM branches WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(self.pool())
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("branch {id}")))?;
        branch_from_row(&row)
    }

    pub async fn branches(&self, world: WorldId) -> Result<Vec<Branch>> {
        let rows = sqlx::query("SELECT * FROM branches WHERE world = ? ORDER BY created_at_ms")
            .bind(world.to_string())
            .fetch_all(self.pool())
            .await?;
        rows.iter().map(branch_from_row).collect()
    }

    pub async fn set_paused(&self, id: BranchId, paused: bool) -> Result<()> {
        sqlx::query("UPDATE branches SET paused = ? WHERE id = ?")
            .bind(paused as i64)
            .bind(id.to_string())
            .execute(self.pool())
            .await?;
        Ok(())
    }

    pub async fn rename_branch(&self, id: BranchId, label: &str) -> Result<()> {
        sqlx::query("UPDATE branches SET label = ? WHERE id = ?")
            .bind(label)
            .bind(id.to_string())
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// The branch and its ancestors, nearest first, with each one's visible bound.
    pub(crate) async fn lineage(&self, id: BranchId) -> Result<Vec<Segment>> {
        let mut out = vec![Segment {
            branch: id,
            max_seq: None,
        }];
        let mut cur = self.branch(id).await?;
        let mut bound = u64::MAX;
        while let Some(parent) = cur.parent {
            // A fork point inherited from further up can't see past an earlier fork.
            bound = bound.min(cur.fork_seq);
            out.push(Segment {
                branch: parent,
                max_seq: Some(bound),
            });
            cur = self.branch(parent).await?;
        }
        Ok(out)
    }

    /// The highest seq visible in a branch (its fork point if it has no events yet).
    pub async fn head_seq(&self, id: BranchId) -> Result<u64> {
        let b = self.branch(id).await?;
        let own: Option<i64> = sqlx::query_scalar("SELECT MAX(seq) FROM events WHERE branch = ?")
            .bind(id.to_string())
            .fetch_one(self.pool())
            .await?;
        Ok(own.map(|s| s as u64).unwrap_or(b.fork_seq))
    }

    // ---- events ----

    /// Append one event and its perceptions atomically. A `StateChange` event is
    /// rejected if its ops do not apply to the branch's current state.
    pub async fn append(
        &self,
        branch: BranchId,
        draft: EventDraft,
        perceptions: Vec<PerceptionDraft>,
    ) -> Result<Event> {
        let _w = self.inner.write.lock().await;
        let (head, mut state) = self.head_state_locked(branch).await?;
        if let EventKind::StateChange(ops) = &draft.kind {
            state
                .apply_all(ops)
                .map_err(|(index, error)| StoreError::InvalidState { index, error })?;
        }
        let ev = Event {
            id: EventId::new(),
            branch,
            seq: head + 1,
            world_time: draft.world_time,
            location: draft.location,
            actor: draft.actor,
            kind: draft.kind,
            visibility: draft.visibility,
            caused_by: draft.caused_by,
            source: draft.source,
            created_at_ms: now_ms(),
        };

        let mut tx = self.pool().begin().await?;
        sqlx::query(
            "INSERT INTO events (id, branch, seq, world_time, location, actor, kind_tag, kind, vis_tag, visibility, \
             caused_by, source, llm_call, created_at_ms) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(ev.id.to_string())
        .bind(branch.to_string())
        .bind(ev.seq as i64)
        .bind(ev.world_time.0)
        .bind(ev.location.as_ref().map(|e| e.0.clone()))
        .bind(ev.actor.as_ref().map(|e| e.0.clone()))
        .bind(ev.kind.tag())
        .bind(to_json(&ev.kind)?)
        .bind(ev.visibility.tag())
        .bind(to_json(&ev.visibility)?)
        .bind(ev.caused_by.map(|c| c.to_string()))
        .bind(to_json(&ev.source)?)
        .bind(ev.source.call().map(|c| c.to_string()))
        .bind(ev.created_at_ms)
        .execute(&mut *tx)
        .await?;
        for who in ev.visibility.audience() {
            sqlx::query("INSERT OR IGNORE INTO event_audience (event, branch, seq, entity) VALUES (?, ?, ?, ?)")
                .bind(ev.id.to_string())
                .bind(branch.to_string())
                .bind(ev.seq as i64)
                .bind(who.0)
                .execute(&mut *tx)
                .await?;
        }
        for p in perceptions {
            sqlx::query(
                "INSERT INTO perceptions (event, branch, seq, observer, world_time, channel, fidelity, text) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(ev.id.to_string())
            .bind(branch.to_string())
            .bind(ev.seq as i64)
            .bind(p.observer.0)
            .bind(ev.world_time.0)
            .bind(enum_str(&p.channel)?)
            .bind(enum_str(&p.fidelity)?)
            .bind(p.text)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;

        let snapshot_due = ev.seq.is_multiple_of(self.inner.snapshot_every);
        self.inner
            .heads
            .lock()
            .unwrap()
            .insert(branch, (ev.seq, state.clone()));
        if snapshot_due {
            self.write_snapshot(branch, ev.seq, &state).await?;
        }
        Ok(ev)
    }

    /// Events visible in a branch, oldest first.
    pub async fn events(&self, branch: BranchId, q: &EventQuery) -> Result<Vec<Event>> {
        let segments = self.lineage(branch).await?;
        let mut qb = QueryBuilder::<Sqlite>::new("SELECT * FROM events WHERE ");
        push_lineage(&mut qb, &segments, "");
        if let Some(a) = q.after_seq {
            qb.push(" AND seq > ").push_bind(a as i64);
        }
        if let Some(u) = q.up_to {
            qb.push(" AND seq <= ").push_bind(u as i64);
        }
        if let Some(l) = &q.location {
            qb.push(" AND location = ").push_bind(l.0.clone());
        }
        if let Some(a) = &q.actor {
            qb.push(" AND actor = ").push_bind(a.0.clone());
        }
        if let Some(k) = &q.kind_tag {
            qb.push(" AND kind_tag = ").push_bind(k.clone());
        }
        qb.push(" ORDER BY seq");
        if let Some(n) = q.limit {
            qb.push(" LIMIT ").push_bind(n as i64);
        }
        let rows = qb.build().fetch_all(self.pool()).await?;
        rows.iter().map(event_from_row).collect()
    }

    pub async fn event(&self, id: EventId) -> Result<Option<Event>> {
        let row = sqlx::query("SELECT * FROM events WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(self.pool())
            .await?;
        row.as_ref().map(event_from_row).transpose()
    }

    /// Everyone who perceived an event, and what they perceived (for the log browser).
    pub async fn perceptions_of(&self, event: EventId) -> Result<Vec<Perception>> {
        let rows = sqlx::query("SELECT * FROM perceptions WHERE event = ? ORDER BY observer")
            .bind(event.to_string())
            .fetch_all(self.pool())
            .await?;
        rows.iter().map(perception_from_row).collect()
    }

    // ---- state ----

    async fn write_snapshot(&self, branch: BranchId, seq: u64, state: &WorldState) -> Result<()> {
        sqlx::query("INSERT OR REPLACE INTO snapshots (branch, seq, state) VALUES (?, ?, ?)")
            .bind(branch.to_string())
            .bind(seq as i64)
            .bind(to_json(state)?)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// Save the branch's current state as a snapshot.
    pub async fn snapshot(&self, branch: BranchId) -> Result<u64> {
        let _w = self.inner.write.lock().await;
        let (seq, state) = self.head_state_locked(branch).await?;
        self.write_snapshot(branch, seq, &state).await?;
        Ok(seq)
    }

    /// World state as of `seq` in a branch: the nearest snapshot, plus a fold.
    pub async fn state_at(&self, branch: BranchId, seq: u64) -> Result<WorldState> {
        let segments = self.lineage(branch).await?;
        let mut best: Option<(u64, String)> = None;
        for s in &segments {
            let bound = s.max_seq.unwrap_or(u64::MAX).min(seq);
            let row = sqlx::query("SELECT seq, state FROM snapshots WHERE branch = ? AND seq <= ? ORDER BY seq DESC LIMIT 1")
                .bind(s.branch.to_string())
                .bind(bound as i64)
                .fetch_optional(self.pool())
                .await?;
            if let Some(r) = row {
                let snap_seq = r.get::<i64, _>("seq") as u64;
                if best.as_ref().is_none_or(|(b, _)| snap_seq > *b) {
                    best = Some((snap_seq, r.get("state")));
                }
            }
        }
        let (from, mut state) = match best {
            Some((s, json)) => (s, from_json::<WorldState>(&json)?),
            None => (0, WorldState::new()),
        };
        let changes = self
            .events(
                branch,
                &EventQuery {
                    after_seq: Some(from),
                    up_to: Some(seq),
                    kind_tag: Some("state_change".into()),
                    ..Default::default()
                },
            )
            .await?;
        for ev in &changes {
            state
                .apply_event(ev)
                .map_err(|(index, error)| StoreError::Corrupt {
                    seq: ev.seq,
                    index,
                    error,
                })?;
        }
        Ok(state)
    }

    async fn head_state_locked(&self, branch: BranchId) -> Result<(u64, WorldState)> {
        if let Some(cached) = self.inner.heads.lock().unwrap().get(&branch) {
            return Ok(cached.clone());
        }
        let head = self.head_seq(branch).await?;
        let state = self.state_at(branch, head).await?;
        self.inner
            .heads
            .lock()
            .unwrap()
            .insert(branch, (head, state.clone()));
        Ok((head, state))
    }

    /// The branch's current state and head seq.
    pub async fn head_state(&self, branch: BranchId) -> Result<(u64, WorldState)> {
        let _w = self.inner.write.lock().await;
        self.head_state_locked(branch).await
    }

    // ---- perspectives ----

    /// The view a character's mind is allowed to see, as of `up_to` (default: head).
    pub async fn perspective(
        &self,
        branch: BranchId,
        character: EntityId,
        up_to: Option<u64>,
    ) -> Result<Perspective> {
        let up_to = match up_to {
            Some(u) => u,
            None => self.head_seq(branch).await?,
        };
        let segments = self.lineage(branch).await?;
        Ok(Perspective::new(
            self.clone(),
            branch,
            segments,
            character,
            up_to,
        ))
    }
}

#[cfg(test)]
mod tests;
