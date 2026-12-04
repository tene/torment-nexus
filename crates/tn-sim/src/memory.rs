//! Long-term memory for minds (design §7.3, §9.5).
//!
//! A mind's transcript grows with every perception. Every so often a reflection
//! pass folds older entries into a rolling summary plus a few durable memories,
//! both written as the character's own private events so they branch with
//! everything else. Older entries can then be recalled by semantic search over
//! embeddings, cached by content.

use std::collections::HashMap;

use serde_json::{Value, json};
use tn_core::{EventKind, LlmCallId, MetaEvent};
use tn_llm::{CallContext, CompletionRequest, Gateway, ToolDef};
use tn_store::{Perspective, Store, text_hash};

use crate::SimError;

/// One line of what a character remembers.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub seq: u64,
    pub text: String,
}

/// The character's consolidated memory so far.
#[derive(Clone, Debug, Default)]
pub struct Consolidated {
    pub summary: Option<String>,
    /// Entries up to this seq are covered by the summary.
    pub through_seq: u64,
    pub durable: Vec<Entry>,
}

/// Everything the character perceived and privately recorded, oldest first,
/// plus what has been consolidated.
pub async fn load(p: &Perspective) -> Result<(Vec<Entry>, Consolidated), SimError> {
    let mut entries: Vec<(u64, u8, String)> = Vec::new();
    for x in p.perceptions(0).await? {
        entries.push((x.seq, 1, format!("[{}] {}", x.world_time, x.text)));
    }
    let mut mem = Consolidated::default();
    for e in p.private_events(0).await? {
        let line = match &e.kind {
            EventKind::Thought { text } => format!("(You thought: {text})"),
            EventKind::Note { title, body } if title == crate::relations::REGARD => {
                let v: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
                let score = v["score"].as_i64().unwrap_or(0);
                format!(
                    "(You decided you feel {score:+} {} about {}: {})",
                    crate::relations::word(score),
                    v["who"].as_str().unwrap_or("someone"),
                    v["why"].as_str().unwrap_or("")
                )
            }
            EventKind::Note { title, body } => format!("(You wrote a note, \"{title}\": {body})"),
            EventKind::Meta(MetaEvent::Whisper { text, .. }) => {
                format!("[From outside the story, not your own thought: {text}]")
            }
            EventKind::Memory {
                text,
                through_seq,
                summary: true,
            } => {
                if *through_seq >= mem.through_seq {
                    mem.summary = Some(text.clone());
                    mem.through_seq = *through_seq;
                }
                continue;
            }
            EventKind::Memory {
                text,
                summary: false,
                ..
            } => {
                mem.durable.push(Entry {
                    seq: e.seq,
                    text: format!("(A memory: {text})"),
                });
                continue;
            }
            _ => continue,
        };
        entries.push((e.seq, 0, line));
    }
    entries.sort_by_key(|(seq, order, _)| (*seq, *order));
    Ok((
        entries
            .into_iter()
            .map(|(seq, _, text)| Entry { seq, text })
            .collect(),
        mem,
    ))
}

fn remember_tool() -> ToolDef {
    ToolDef {
        name: "remember".into(),
        description: "Record the consolidated memory.".into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "summary": {"type": "string", "description": "The new rolling summary, in the second person (\"You arrived...\"), covering the old summary and the new entries. At most about 300 words. Keep names, places, promises, open questions and what you were trying to do."},
                "memories": {"type": "array", "items": {"type": "string"}, "description": "0 to 3 specific things worth remembering word for word later (what someone said, where something is). One sentence each."}
            },
            "required": ["summary"]
        }),
    }
}

/// Fold `entries` into a new summary. Returns the summary, durable memories, and
/// the call. Uses the `summarize` role when configured, otherwise the mind's own
/// role and profile (`ctx` and `profile`).
pub async fn reflect(
    gateway: &Gateway,
    ctx: &CallContext,
    profile: Option<&str>,
    who: &str,
    previous: Option<&str>,
    entries: &[Entry],
) -> Result<(String, Vec<String>, LlmCallId), SimError> {
    let lines: Vec<&str> = entries.iter().map(|e| e.text.as_str()).collect();
    let mut req = CompletionRequest::new()
        .system(format!(
            "You keep the memory of {who}, a character in a story. Condense what they have experienced into a \
             summary they will read later instead of the full record. Only include what they actually perceived, \
             did, thought or wrote; never invent. Call remember once."
        ))
        .user(format!(
            "Summary so far:\n{}\n\nNew entries to fold in:\n{}",
            previous.unwrap_or("(none yet)"),
            lines.join("\n")
        ))
        .tool(remember_tool())
        .max_tokens(3000);
    let mut ctx = ctx.clone();
    if gateway.profile_for_role("summarize").is_some() {
        ctx.role = "summarize".into();
    } else if let Some(p) = profile {
        req = req.profile(p.to_owned());
    }
    // Models sometimes stringify arrays, run out of tokens, or answer with neither
    // a usable call nor text; try twice before giving up until the next turn.
    let mut last = String::new();
    for _ in 0..2 {
        let out = gateway.complete(&ctx, &req).await?;
        let call = LlmCallId(out.id);
        if let Some((summary, memories)) = out
            .response
            .tool_uses()
            .find(|(_, n, _)| *n == "remember")
            .and_then(|(_, _, v)| parse_remembered(v))
        {
            return Ok((summary, memories, call));
        }
        // Weak tool use: take the text as the summary.
        let text = out.response.text();
        if !text.trim().is_empty() {
            return Ok((text.trim().to_owned(), Vec::new(), call));
        }
        last = format!("{:?}", out.response.stop_reason);
    }
    Err(SimError::Mind {
        character: who.into(),
        message: format!("reflection produced nothing (stop reason {last})"),
    })
}

/// The summary and memories from a `remember` call, tolerating memories sent as
/// one string or as a JSON array inside a string.
fn parse_remembered(v: &Value) -> Option<(String, Vec<String>)> {
    let summary = v.get("summary")?.as_str()?.trim().to_owned();
    if summary.is_empty() {
        return None;
    }
    let memories = match v.get("memories") {
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        Some(Value::String(s)) => match serde_json::from_str::<Vec<String>>(s.trim()) {
            Ok(list) => list,
            Err(_) => vec![s.clone()],
        },
        _ => Vec::new(),
    };
    Some((
        summary,
        memories
            .into_iter()
            .map(|m| m.trim().to_owned())
            .filter(|m| !m.is_empty())
            .take(3)
            .collect(),
    ))
}

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    let (mut dot, mut na, mut nb) = (0.0f32, 0.0f32, 0.0f32);
    for (x, y) in a.iter().zip(b) {
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    if na == 0.0 || nb == 0.0 {
        0.0
    } else {
        dot / (na.sqrt() * nb.sqrt())
    }
}

/// Where embeddings are cached: the store, or a character's perspective on it.
#[async_trait::async_trait]
pub trait EmbeddingCache: Sync {
    async fn cached(
        &self,
        model: &str,
        hashes: &[String],
    ) -> Result<HashMap<String, Vec<f32>>, SimError>;
    async fn put(&self, model: &str, items: &[(String, Vec<f32>)]) -> Result<(), SimError>;
}

#[async_trait::async_trait]
impl EmbeddingCache for Perspective {
    async fn cached(
        &self,
        model: &str,
        hashes: &[String],
    ) -> Result<HashMap<String, Vec<f32>>, SimError> {
        Ok(self.cached_embeddings(model, hashes).await?)
    }
    async fn put(&self, model: &str, items: &[(String, Vec<f32>)]) -> Result<(), SimError> {
        Ok(self.put_embeddings(model, items).await?)
    }
}

#[async_trait::async_trait]
impl EmbeddingCache for Store {
    async fn cached(
        &self,
        model: &str,
        hashes: &[String],
    ) -> Result<HashMap<String, Vec<f32>>, SimError> {
        Ok(self.cached_embeddings(model, hashes).await?)
    }
    async fn put(&self, model: &str, items: &[(String, Vec<f32>)]) -> Result<(), SimError> {
        Ok(self.put_embeddings(model, items).await?)
    }
}

/// No cache: embeddings are computed each time.
pub struct NoCache;

#[async_trait::async_trait]
impl EmbeddingCache for NoCache {
    async fn cached(
        &self,
        _model: &str,
        _hashes: &[String],
    ) -> Result<HashMap<String, Vec<f32>>, SimError> {
        Ok(HashMap::new())
    }
    async fn put(&self, _model: &str, _items: &[(String, Vec<f32>)]) -> Result<(), SimError> {
        Ok(())
    }
}

/// The `k` candidates most similar to `query`, by embedding when a profile is
/// given, otherwise by shared words. Results keep their original order.
pub async fn recall(
    gateway: &Gateway,
    embed_profile: Option<&str>,
    p: &Perspective,
    query: &str,
    candidates: &[Entry],
    k: usize,
) -> Result<Vec<Entry>, SimError> {
    let texts: Vec<String> = candidates.iter().map(|c| c.text.clone()).collect();
    Ok(rank(gateway, embed_profile, p, query, &texts, k)
        .await?
        .into_iter()
        .map(|i| candidates[i].clone())
        .collect())
}

/// Indexes of the `k` texts most similar to `query`, in their original order:
/// by embedding when a profile is given (cached by content), otherwise by
/// shared words. Texts with nothing in common with the query are left out.
pub async fn rank(
    gateway: &Gateway,
    embed_profile: Option<&str>,
    cache: &dyn EmbeddingCache,
    query: &str,
    candidates: &[String],
    k: usize,
) -> Result<Vec<usize>, SimError> {
    if candidates.is_empty() || k == 0 || query.trim().is_empty() {
        return Ok(Vec::new());
    }
    let scores: Vec<f32> = match embed_profile {
        Some(profile) => {
            let key = gateway
                .embedding_key(profile)
                .unwrap_or_else(|| profile.to_owned());
            let mut texts: Vec<String> = candidates.to_vec();
            texts.push(query.to_owned());
            let hashes: Vec<String> = texts.iter().map(|t| text_hash(t)).collect();
            let mut cached = cache.cached(&key, &hashes).await?;
            let missing: Vec<usize> = (0..texts.len())
                .filter(|i| !cached.contains_key(&hashes[*i]))
                .collect();
            for chunk in missing.chunks(64) {
                let inputs: Vec<String> = chunk.iter().map(|i| texts[*i].clone()).collect();
                let vecs = gateway.embed(profile, &inputs).await?;
                let fresh: Vec<(String, Vec<f32>)> = chunk
                    .iter()
                    .zip(vecs)
                    .map(|(i, v)| (hashes[*i].clone(), v))
                    .collect();
                cache.put(&key, &fresh).await?;
                cached.extend(fresh);
            }
            let q = &cached[hashes.last().expect("query")];
            hashes[..candidates.len()]
                .iter()
                .map(|h| cosine(q, &cached[h]))
                .collect()
        }
        None => {
            let words = |s: &str| -> std::collections::HashSet<String> {
                s.to_lowercase()
                    .split(|c: char| !c.is_alphanumeric())
                    .filter(|w| w.len() > 3)
                    .map(str::to_owned)
                    .collect()
            };
            let q = words(query);
            candidates
                .iter()
                .map(|c| words(c).intersection(&q).count() as f32)
                .collect()
        }
    };
    let mut idx: Vec<usize> = (0..candidates.len()).filter(|i| scores[*i] > 0.0).collect();
    idx.sort_by(|a, b| scores[*b].total_cmp(&scores[*a]));
    idx.truncate(k);
    idx.sort_unstable();
    Ok(idx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembered_tolerates_stringified_memories() {
        let v = json!({"summary": " S ", "memories": "[\"a\", \"b\"]"});
        assert_eq!(
            parse_remembered(&v),
            Some(("S".into(), vec!["a".into(), "b".into()]))
        );
        let v = json!({"summary": "S", "memories": "just one"});
        assert_eq!(parse_remembered(&v).unwrap().1, vec!["just one".to_owned()]);
        assert_eq!(parse_remembered(&json!({"summary": ""})), None);
        assert_eq!(parse_remembered(&json!({"memories": []})), None);
    }

    #[test]
    fn cosine_basics() {
        assert!((cosine(&[1.0, 0.0], &[1.0, 0.0]) - 1.0).abs() < 1e-6);
        assert_eq!(cosine(&[1.0, 0.0], &[0.0, 1.0]), 0.0);
        assert_eq!(cosine(&[0.0, 0.0], &[1.0, 0.0]), 0.0);
    }
}
