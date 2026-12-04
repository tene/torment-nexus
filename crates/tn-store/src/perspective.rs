//! The only view of the world a character's mind receives (design §6.3).
//!
//! A `Perspective` can return the character's perceptions, its own private and
//! targeted events, and its own entity and inventory. It holds the store privately
//! and exposes no other query, so a mind cannot reach other characters' thoughts,
//! goals or hidden truths without a deliberate change to this type.

use sqlx::{QueryBuilder, Row, Sqlite};
use tn_core::{BranchId, Entity, EntityId, Event, Perception};

use crate::{Result, Segment, Store, event_from_row, perception_from_row, push_lineage};

pub struct Perspective {
    store: Store,
    branch: BranchId,
    segments: Vec<Segment>,
    character: EntityId,
    up_to: u64,
}

impl Perspective {
    pub(crate) fn new(
        store: Store,
        branch: BranchId,
        segments: Vec<Segment>,
        character: EntityId,
        up_to: u64,
    ) -> Self {
        Self {
            store,
            branch,
            segments,
            character,
            up_to,
        }
    }

    pub fn character(&self) -> &EntityId {
        &self.character
    }

    pub fn branch(&self) -> BranchId {
        self.branch
    }

    /// The last seq this perspective can see.
    pub fn up_to(&self) -> u64 {
        self.up_to
    }

    /// What this character perceived after `after_seq`, oldest first.
    pub async fn perceptions(&self, after_seq: u64) -> Result<Vec<Perception>> {
        let mut qb = QueryBuilder::<Sqlite>::new("SELECT * FROM perceptions WHERE observer = ");
        qb.push_bind(self.character.0.clone());
        qb.push(" AND seq > ").push_bind(after_seq as i64);
        qb.push(" AND seq <= ").push_bind(self.up_to as i64);
        qb.push(" AND ");
        push_lineage(&mut qb, &self.segments, "");
        qb.push(" ORDER BY seq, channel");
        let rows = qb.build().fetch_all(self.store.pool()).await?;
        rows.iter().map(perception_from_row).collect()
    }

    /// How many things this character perceived after `after_seq` that someone
    /// or something else did (not the results of their own actions).
    pub async fn others_perceived(&self, after_seq: u64) -> Result<u64> {
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT COUNT(*) FROM perceptions p JOIN events e ON e.id = p.event WHERE p.observer = ",
        );
        qb.push_bind(self.character.0.clone());
        qb.push(" AND (e.actor IS NULL OR e.actor != ")
            .push_bind(self.character.0.clone())
            .push(")");
        qb.push(" AND p.seq > ").push_bind(after_seq as i64);
        qb.push(" AND p.seq <= ").push_bind(self.up_to as i64);
        qb.push(" AND ");
        push_lineage(&mut qb, &self.segments, "p.");
        let n: i64 = qb.build_query_scalar().fetch_one(self.store.pool()).await?;
        Ok(n as u64)
    }

    /// Events addressed to this character directly: its own thoughts, notes and
    /// intents (`Private`), and messages naming it (`Targeted`), oldest first.
    pub async fn private_events(&self, after_seq: u64) -> Result<Vec<Event>> {
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT e.* FROM events e JOIN event_audience a ON a.event = e.id WHERE a.entity = ",
        );
        qb.push_bind(self.character.0.clone());
        qb.push(" AND e.seq > ").push_bind(after_seq as i64);
        qb.push(" AND e.seq <= ").push_bind(self.up_to as i64);
        qb.push(" AND ");
        push_lineage(&mut qb, &self.segments, "e.");
        qb.push(" ORDER BY e.seq");
        let rows = qb.build().fetch_all(self.store.pool()).await?;
        rows.iter().map(event_from_row).collect()
    }

    /// Cached embeddings, keyed by text hash. The cache is content-addressed, so
    /// it only returns vectors for texts the caller already has.
    pub async fn cached_embeddings(
        &self,
        model: &str,
        hashes: &[String],
    ) -> Result<std::collections::HashMap<String, Vec<f32>>> {
        self.store.cached_embeddings(model, hashes).await
    }

    pub async fn put_embeddings(&self, model: &str, items: &[(String, Vec<f32>)]) -> Result<()> {
        self.store.put_embeddings(model, items).await
    }

    /// Places the character has been: everywhere they did anything, oldest
    /// first.
    pub async fn places_been(&self) -> Result<Vec<EntityId>> {
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT location, MIN(seq) AS first FROM events WHERE location IS NOT NULL AND actor = ",
        );
        qb.push_bind(self.character.0.clone());
        qb.push(" AND seq <= ").push_bind(self.up_to as i64);
        qb.push(" AND ");
        push_lineage(&mut qb, &self.segments, "");
        qb.push(" GROUP BY location ORDER BY first");
        let rows = qb.build().fetch_all(self.store.pool()).await?;
        Ok(rows
            .iter()
            .map(|r| EntityId::from(r.get::<String, _>("location")))
            .collect())
    }

    /// The character's own entity: name, sheet, goals, equipment.
    pub async fn own_entity(&self) -> Result<Option<Entity>> {
        let state = self.store.state_at(self.branch, self.up_to).await?;
        Ok(state.get(&self.character).cloned())
    }

    /// In-world channels the character can use: listed members, or carrying an
    /// item tied to the channel (its `channel` prop). Each comes with the name of
    /// that item, if access comes from one.
    pub async fn channels(&self) -> Result<Vec<(Entity, Option<String>)>> {
        let state = self.store.state_at(self.branch, self.up_to).await?;
        let me = &self.character;
        let carried = |item: &Entity| {
            let mut at = item.container.clone();
            for _ in 0..16 {
                match at {
                    Some(c) if &c == me => return true,
                    Some(c) => at = state.get(&c).and_then(|e| e.container.clone()),
                    None => return false,
                }
            }
            false
        };
        Ok(state
            .entities
            .values()
            .filter(|e| e.kind == tn_core::EntityKind::Channel)
            .filter_map(|ch| {
                let member = ch
                    .props
                    .get("members")
                    .and_then(|m| m.as_array())
                    .is_some_and(|m| m.iter().any(|v| v.as_str() == Some(me.as_str())));
                let token = state
                    .entities
                    .values()
                    .find(|i| i.prop_str("channel") == Some(ch.id.as_str()) && carried(i));
                match (member, token) {
                    (true, _) => Some((ch.clone(), None)),
                    (false, Some(t)) => Some((ch.clone(), Some(t.name.clone()))),
                    _ => None,
                }
            })
            .collect())
    }

    /// Items the character is carrying directly.
    pub async fn inventory(&self) -> Result<Vec<Entity>> {
        let state = self.store.state_at(self.branch, self.up_to).await?;
        Ok(state.contents(&self.character).cloned().collect())
    }
}
