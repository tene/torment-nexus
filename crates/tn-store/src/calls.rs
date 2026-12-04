//! The LLM call log (design §4.5). The store is the gateway's `CallSink`.

use async_trait::async_trait;
use sqlx::Row;
use sqlx::sqlite::SqliteRow;
use tn_llm::{CallContext, CallRecord, CallSink, SpendRecord, Usage};

use crate::{Result, Store, StoreError, from_json, to_json};

fn call_from_row(r: &SqliteRow) -> Result<CallRecord> {
    Ok(CallRecord {
        id: r
            .get::<&str, _>("id")
            .parse()
            .map_err(|_| StoreError::Decode("bad call id".into()))?,
        started_at_ms: r.get("started_at_ms"),
        finished_at_ms: r.get("finished_at_ms"),
        context: context_from_row(r),
        profile: r.get("profile"),
        backend: r.get("backend"),
        model: r.get("model"),
        request: from_json(r.get("request"))?,
        response: r
            .get::<Option<&str>, _>("response")
            .map(from_json)
            .transpose()?,
        error: r.get("error"),
        usage: Usage {
            input_tokens: r.get::<i64, _>("input_tokens") as u64,
            output_tokens: r.get::<i64, _>("output_tokens") as u64,
            cache_read_tokens: r.get::<i64, _>("cache_read_tokens") as u64,
            cache_write_tokens: r.get::<i64, _>("cache_write_tokens") as u64,
        },
        cost_usd: r.get("cost_usd"),
        attempts: r.get::<i64, _>("attempts") as u32,
    })
}

fn context_from_row(r: &SqliteRow) -> CallContext {
    CallContext {
        role: r.get("role"),
        world: r.get("world"),
        branch: r.get("branch"),
        actor: r.get("actor"),
        run: r.get("run"),
    }
}

impl Store {
    pub async fn insert_call(&self, c: &CallRecord) -> Result<()> {
        sqlx::query(
            "INSERT INTO llm_calls (id, started_at_ms, finished_at_ms, role, world, branch, actor, run, profile, backend, \
             model, request, response, error, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, \
             cost_usd, attempts) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(c.id.to_string())
        .bind(c.started_at_ms)
        .bind(c.finished_at_ms)
        .bind(&c.context.role)
        .bind(&c.context.world)
        .bind(&c.context.branch)
        .bind(&c.context.actor)
        .bind(&c.context.run)
        .bind(&c.profile)
        .bind(&c.backend)
        .bind(&c.model)
        .bind(to_json(&c.request)?)
        .bind(c.response.as_ref().map(to_json).transpose()?)
        .bind(&c.error)
        .bind(c.usage.input_tokens as i64)
        .bind(c.usage.output_tokens as i64)
        .bind(c.usage.cache_read_tokens as i64)
        .bind(c.usage.cache_write_tokens as i64)
        .bind(c.cost_usd)
        .bind(c.attempts as i64)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    pub async fn call(&self, id: ulid::Ulid) -> Result<Option<CallRecord>> {
        let row = sqlx::query("SELECT * FROM llm_calls WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(self.pool())
            .await?;
        row.as_ref().map(call_from_row).transpose()
    }

    /// Calls made for one branch, by role: (role, calls, failed calls, dollars).
    pub async fn spend_by_role(&self, branch: &str) -> Result<Vec<(String, u64, u64, f64)>> {
        let rows = sqlx::query(
            "SELECT role, COUNT(*) AS n, SUM(error IS NOT NULL) AS failed, SUM(cost_usd) AS usd \
             FROM llm_calls WHERE branch = ? GROUP BY role ORDER BY usd DESC, role",
        )
        .bind(branch)
        .fetch_all(self.pool())
        .await?;
        Ok(rows
            .iter()
            .map(|r| {
                (
                    r.get::<String, _>("role"),
                    r.get::<i64, _>("n") as u64,
                    r.get::<i64, _>("failed") as u64,
                    r.get::<f64, _>("usd"),
                )
            })
            .collect())
    }

    /// Most recent calls first.
    pub async fn recent_calls(&self, limit: u32) -> Result<Vec<CallRecord>> {
        let rows =
            sqlx::query("SELECT * FROM llm_calls ORDER BY finished_at_ms DESC, id DESC LIMIT ?")
                .bind(limit as i64)
                .fetch_all(self.pool())
                .await?;
        rows.iter().map(call_from_row).collect()
    }
}

#[async_trait]
impl CallSink for Store {
    async fn record_call(&self, rec: &CallRecord) -> Result<(), String> {
        self.insert_call(rec).await.map_err(|e| e.to_string())
    }

    async fn load_spend(&self) -> Result<Vec<SpendRecord>, String> {
        let rows = sqlx::query("SELECT * FROM llm_calls WHERE cost_usd > 0")
            .fetch_all(self.pool())
            .await
            .map_err(|e| e.to_string())?;
        Ok(rows
            .iter()
            .map(|r| SpendRecord {
                at_ms: r.get("finished_at_ms"),
                cost_usd: r.get("cost_usd"),
                context: context_from_row(r),
            })
            .collect())
    }
}
