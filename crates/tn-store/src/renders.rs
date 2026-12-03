//! The render cache (design §10.2).

use serde::{Deserialize, Serialize};
use sqlx::sqlite::SqliteRow;
use sqlx::{QueryBuilder, Row, Sqlite};
use tn_core::{BranchId, EntityId, EventId, now_ms};

use crate::{Result, Store, from_json, parse_id, push_lineage, to_json};

/// One paragraph of prose and the events it was written from.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Paragraph {
    pub text: String,
    pub events: Vec<EventId>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Render {
    /// The branch it was rendered on (possibly an ancestor of the one read).
    pub branch: BranchId,
    pub character: EntityId,
    pub style_key: String,
    pub first_seq: u64,
    pub last_seq: u64,
    pub paragraphs: Vec<Paragraph>,
    pub call: Option<ulid::Ulid>,
    pub created_at_ms: i64,
}

impl Render {
    pub fn new(
        branch: BranchId,
        character: EntityId,
        style_key: &str,
        first_seq: u64,
        last_seq: u64,
    ) -> Self {
        Self {
            branch,
            character,
            style_key: style_key.to_owned(),
            first_seq,
            last_seq,
            paragraphs: Vec::new(),
            call: None,
            created_at_ms: now_ms(),
        }
    }
}

fn render_from_row(r: &SqliteRow) -> Result<Render> {
    Ok(Render {
        branch: parse_id(r.get::<&str, _>("branch"))?,
        character: EntityId(r.get("character")),
        style_key: r.get("style_key"),
        first_seq: r.get::<i64, _>("first_seq") as u64,
        last_seq: r.get::<i64, _>("seq") as u64,
        paragraphs: from_json(r.get("paragraphs"))?,
        call: r
            .get::<Option<&str>, _>("llm_call")
            .and_then(|s| s.parse().ok()),
        created_at_ms: r.get("created_at_ms"),
    })
}

impl Store {
    pub async fn put_render(&self, r: &Render) -> Result<()> {
        sqlx::query(
            "INSERT OR REPLACE INTO renders (branch, character, style_key, first_seq, seq, paragraphs, llm_call, created_at_ms) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(r.branch.to_string())
        .bind(&r.character.0)
        .bind(&r.style_key)
        .bind(r.first_seq as i64)
        .bind(r.last_seq as i64)
        .bind(to_json(&r.paragraphs)?)
        .bind(r.call.map(|c| c.to_string()))
        .bind(r.created_at_ms)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// The render of exactly this scene visible from `branch`: in `style_key`, or
    /// the most recent in any style when `style_key` is `None`.
    pub async fn render(
        &self,
        branch: BranchId,
        character: &EntityId,
        style_key: Option<&str>,
        first_seq: u64,
        last_seq: u64,
    ) -> Result<Option<Render>> {
        let segments = self.lineage(branch).await?;
        let mut qb = QueryBuilder::<Sqlite>::new("SELECT * FROM renders WHERE character = ");
        qb.push_bind(character.0.clone());
        qb.push(" AND first_seq = ").push_bind(first_seq as i64);
        qb.push(" AND seq = ").push_bind(last_seq as i64);
        if let Some(k) = style_key {
            qb.push(" AND style_key = ").push_bind(k.to_owned());
        }
        qb.push(" AND ");
        push_lineage(&mut qb, &segments, "");
        qb.push(" ORDER BY created_at_ms DESC LIMIT 1");
        let row = qb.build().fetch_optional(self.pool()).await?;
        row.as_ref().map(render_from_row).transpose()
    }
}

impl Store {
    /// How many scenes have been rendered for each character on `branch`: a
    /// rough measure of whose stories readers follow (design §15.3).
    pub async fn render_counts(&self, branch: BranchId) -> Result<Vec<(EntityId, u64)>> {
        let rows = sqlx::query(
            "SELECT character, COUNT(*) AS n FROM renders WHERE branch = ? GROUP BY character ORDER BY n DESC",
        )
        .bind(branch.to_string())
        .fetch_all(self.pool())
        .await?;
        Ok(rows
            .iter()
            .map(|r| {
                (
                    EntityId::from(r.get::<String, _>("character").as_str()),
                    r.get::<i64, _>("n") as u64,
                )
            })
            .collect())
    }
}
