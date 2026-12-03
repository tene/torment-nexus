//! A content-addressed embedding cache (design §9.5).

use std::collections::HashMap;

use sqlx::{QueryBuilder, Row, Sqlite};

use crate::{Result, Store};

/// A stable hash of a text, for the cache key.
pub fn text_hash(text: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in text.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}{:08x}", text.len())
}

fn to_blob(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

fn from_blob(b: &[u8]) -> Vec<f32> {
    (0..b.len() / 4)
        .map(|i| f32::from_le_bytes([b[4 * i], b[4 * i + 1], b[4 * i + 2], b[4 * i + 3]]))
        .collect()
}

impl Store {
    /// Cached vectors for these texts under `model`, keyed by text hash.
    pub async fn cached_embeddings(
        &self,
        model: &str,
        hashes: &[String],
    ) -> Result<HashMap<String, Vec<f32>>> {
        let mut out = HashMap::new();
        for chunk in hashes.chunks(500) {
            let mut qb = QueryBuilder::<Sqlite>::new(
                "SELECT text_hash, vector FROM embeddings WHERE model = ",
            );
            qb.push_bind(model.to_owned());
            qb.push(" AND text_hash IN (");
            let mut sep = qb.separated(", ");
            for h in chunk {
                sep.push_bind(h.clone());
            }
            qb.push(")");
            for row in qb.build().fetch_all(self.pool()).await? {
                out.insert(
                    row.get::<String, _>("text_hash"),
                    from_blob(row.get::<&[u8], _>("vector")),
                );
            }
        }
        Ok(out)
    }

    pub async fn put_embeddings(&self, model: &str, items: &[(String, Vec<f32>)]) -> Result<()> {
        let mut tx = self.pool().begin().await?;
        for (hash, v) in items {
            sqlx::query(
                "INSERT OR REPLACE INTO embeddings (model, text_hash, vector) VALUES (?, ?, ?)",
            )
            .bind(model)
            .bind(hash)
            .bind(to_blob(v))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }
}

impl Store {
    /// A cached wiki response for this request URL.
    pub async fn cached_wiki(&self, url: &str) -> Result<Option<String>> {
        Ok(
            sqlx::query_scalar::<_, String>("SELECT body FROM wiki_cache WHERE url = ?")
                .bind(url)
                .fetch_optional(self.pool())
                .await?,
        )
    }

    pub async fn put_wiki(&self, url: &str, body: &str) -> Result<()> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        sqlx::query(
            "INSERT INTO wiki_cache (url, body, fetched_at) VALUES (?, ?, ?) \
             ON CONFLICT(url) DO UPDATE SET body = excluded.body, fetched_at = excluded.fetched_at",
        )
        .bind(url)
        .bind(body)
        .bind(now)
        .execute(self.pool())
        .await?;
        Ok(())
    }
}
