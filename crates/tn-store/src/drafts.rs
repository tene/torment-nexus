//! World files being written before import (the web UI's world generator).

use serde::Serialize;
use sqlx::Row;
use tn_core::now_ms;

use crate::{Result, Store};

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WorldDraft {
    pub id: String,
    pub description: String,
    pub toml: String,
    pub problem: Option<String>,
    pub world: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

fn from_row(r: &sqlx::sqlite::SqliteRow) -> WorldDraft {
    WorldDraft {
        id: r.get("id"),
        description: r.get("description"),
        toml: r.get("toml"),
        problem: r.get("problem"),
        world: r.get("world"),
        created_at_ms: r.get("created_at_ms"),
        updated_at_ms: r.get("updated_at_ms"),
    }
}

impl Store {
    pub async fn create_draft(&self, description: &str) -> Result<WorldDraft> {
        let now = now_ms();
        let id = ulid::Ulid::new().to_string().to_lowercase();
        sqlx::query(
            "INSERT INTO world_drafts (id, description, toml, created_at_ms, updated_at_ms) VALUES (?, ?, '', ?, ?)",
        )
        .bind(&id)
        .bind(description)
        .bind(now)
        .bind(now)
        .execute(self.pool())
        .await?;
        Ok(self.draft(&id).await?.expect("just inserted"))
    }

    pub async fn draft(&self, id: &str) -> Result<Option<WorldDraft>> {
        let row = sqlx::query("SELECT * FROM world_drafts WHERE id = ?")
            .bind(id)
            .fetch_optional(self.pool())
            .await?;
        Ok(row.as_ref().map(from_row))
    }

    /// Drafts, most recently changed first.
    pub async fn drafts(&self) -> Result<Vec<WorldDraft>> {
        let rows = sqlx::query("SELECT * FROM world_drafts ORDER BY updated_at_ms DESC")
            .fetch_all(self.pool())
            .await?;
        Ok(rows.iter().map(from_row).collect())
    }

    pub async fn update_draft(
        &self,
        id: &str,
        description: &str,
        toml: &str,
        problem: Option<&str>,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE world_drafts SET description = ?, toml = ?, problem = ?, updated_at_ms = ? WHERE id = ?",
        )
        .bind(description)
        .bind(toml)
        .bind(problem)
        .bind(now_ms())
        .bind(id)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    pub async fn mark_draft_imported(&self, id: &str, world: &str) -> Result<()> {
        sqlx::query("UPDATE world_drafts SET world = ?, updated_at_ms = ? WHERE id = ?")
            .bind(world)
            .bind(now_ms())
            .bind(id)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    pub async fn delete_draft(&self, id: &str) -> Result<()> {
        sqlx::query("DELETE FROM world_drafts WHERE id = ?")
            .bind(id)
            .execute(self.pool())
            .await?;
        Ok(())
    }
}
