//! Adapter for the Anthropic Messages API (`POST /v1/messages`).

use async_trait::async_trait;
use serde_json::{Map, Value, json};

use crate::backend::{LlmBackend, join_url, post_json};
use crate::config::ModelProfile;
use crate::error::LlmError;
use crate::types::{CompletionRequest, CompletionResponse, ContentBlock, Role, StopReason, Usage};

pub const PROVIDER: &str = "anthropic";
pub const API_VERSION: &str = "2026-10-21";
const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";

pub struct AnthropicBackend {
    name: String,
    base_url: String,
    api_key: String,
    http: reqwest::Client,
}

impl AnthropicBackend {
    pub fn new(
        name: impl Into<String>,
        base_url: impl Into<String>,
        api_key: String,
        http: reqwest::Client,
    ) -> Self {
        Self {
            name: name.into(),
            base_url: base_url.into(),
            api_key,
            http,
        }
    }
}

fn cache_control() -> Value {
    json!({"type": "ephemeral"})
}

fn block_to_wire(b: &ContentBlock) -> Option<Value> {
    Some(match b {
        ContentBlock::Text { text } => json!({"type": "text", "text": text}),
        ContentBlock::ToolUse { id, name, input } => {
            json!({"type": "tool_use", "id": id, "name": name, "input": input})
        }
        ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
        } => {
            let mut v =
                json!({"type": "tool_result", "tool_use_id": tool_use_id, "content": content});
            if *is_error {
                v["is_error"] = json!(true);
            }
            v
        }
        // Thinking blocks and similar must go back unchanged; other providers' are dropped.
        ContentBlock::Opaque { provider, value } if provider == PROVIDER => value.clone(),
        ContentBlock::Opaque { .. } => return None,
    })
}

/// Build the request body. Public so tests and the call log can inspect it.
pub fn request_body(profile: &ModelProfile, req: &CompletionRequest, max_tokens: u32) -> Value {
    let mut body = Map::new();
    body.insert("model".into(), json!(profile.model));
    body.insert("max_tokens".into(), json!(max_tokens));

    if !req.system.is_empty() {
        let system: Vec<Value> = req
            .system
            .iter()
            .map(|s| {
                let mut v = json!({"type": "text", "text": s.text});
                if s.cache {
                    v["cache_control"] = cache_control();
                }
                v
            })
            .collect();
        body.insert("system".into(), Value::Array(system));
    }

    let messages: Vec<Value> = req
        .messages
        .iter()
        .map(|m| {
            let mut content: Vec<Value> = m.content.iter().filter_map(block_to_wire).collect();
            if m.cache
                && let Some(last) = content.last_mut()
            {
                last["cache_control"] = cache_control();
            }
            json!({
                "role": match m.role { Role::User => "user", Role::Assistant => "assistant" },
                "content": content,
            })
        })
        .collect();
    body.insert("messages".into(), Value::Array(messages));

    if !req.tools.is_empty() {
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| json!({"name": t.name, "description": t.description, "input_schema": t.input_schema}))
            .collect();
        body.insert("tools".into(), Value::Array(tools));
    }
    if let Some(effort) = &profile.effort {
        body.insert("output_config".into(), json!({"effort": effort}));
    }
    if let Some(fallbacks) = &profile.fallbacks {
        body.insert("fallbacks".into(), json!(fallbacks));
    }
    Value::Object(body)
}

/// Parse a Messages API response body.
pub fn parse_response(backend: &str, v: &Value) -> Result<CompletionResponse, LlmError> {
    let decode = |m: &str| LlmError::Decode {
        backend: backend.to_owned(),
        message: m.to_owned(),
    };
    let blocks = v
        .get("content")
        .and_then(Value::as_array)
        .ok_or_else(|| decode("missing content"))?;
    let mut content = Vec::with_capacity(blocks.len());
    for b in blocks {
        let ty = b.get("type").and_then(Value::as_str).unwrap_or("");
        content.push(match ty {
            "text" => ContentBlock::Text {
                text: b["text"].as_str().unwrap_or_default().to_owned(),
            },
            "tool_use" => ContentBlock::ToolUse {
                id: b["id"]
                    .as_str()
                    .ok_or_else(|| decode("tool_use without id"))?
                    .to_owned(),
                name: b["name"]
                    .as_str()
                    .ok_or_else(|| decode("tool_use without name"))?
                    .to_owned(),
                input: b.get("input").cloned().unwrap_or(json!({})),
            },
            _ => ContentBlock::Opaque {
                provider: PROVIDER.to_owned(),
                value: b.clone(),
            },
        });
    }
    let stop_reason = match v.get("stop_reason").and_then(Value::as_str) {
        Some("end_turn") | Some("stop_sequence") => StopReason::EndTurn,
        Some("tool_use") => StopReason::ToolUse,
        Some("max_tokens") => StopReason::MaxTokens,
        Some("refusal") => StopReason::Refusal,
        Some(other) => StopReason::Other(other.to_owned()),
        None => StopReason::Other("none".into()),
    };
    let u = &v["usage"];
    let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
    Ok(CompletionResponse {
        content,
        stop_reason,
        usage: Usage {
            input_tokens: n("input_tokens"),
            output_tokens: n("output_tokens"),
            cache_read_tokens: n("cache_read_input_tokens"),
            cache_write_tokens: n("cache_creation_input_tokens"),
        },
        model: v
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
    })
}

#[async_trait]
impl LlmBackend for AnthropicBackend {
    fn name(&self) -> &str {
        &self.name
    }

    fn wire_request(
        &self,
        profile: &ModelProfile,
        req: &CompletionRequest,
        max_tokens: u32,
    ) -> Value {
        request_body(profile, req, max_tokens)
    }

    async fn complete(
        &self,
        profile: &ModelProfile,
        req: &CompletionRequest,
        max_tokens: u32,
    ) -> Result<CompletionResponse, LlmError> {
        let body = request_body(profile, req, max_tokens);
        let mut http = self
            .http
            .post(join_url(&self.base_url, "v1/messages"))
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", API_VERSION);
        if profile.fallbacks.is_some() {
            http = http.header("anthropic-beta", FALLBACK_BETA);
        }
        if let Some(t) = profile.timeout() {
            http = http.timeout(t);
        }
        let v = post_json(&self.name, http, &body).await?;
        parse_response(&self.name, &v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Price;
    use crate::types::{Message, ToolDef};

    fn profile() -> ModelProfile {
        ModelProfile {
            backend: "a".into(),
            model: "claude-opus-5-5".into(),
            price: Price::default(),
            max_output_tokens: 1000,
            effort: Some("medium".into()),
            fallbacks: None,
            timeout_secs: None,
        }
    }

    #[test]
    fn builds_body_with_cache_tools_and_opaque_passthrough() {
        let thinking = json!({"type": "thinking", "thinking": "", "signature": "sig"});
        let req = CompletionRequest::new()
            .system_cached("You are Mara.")
            .user("hello")
            .tool(ToolDef {
                name: "say".into(),
                description: "Speak".into(),
                input_schema: json!({"type": "object"}),
            });
        let mut req = req;
        req.messages.push(Message::assistant(vec![
            ContentBlock::Opaque {
                provider: PROVIDER.into(),
                value: thinking.clone(),
            },
            ContentBlock::Opaque {
                provider: "openai".into(),
                value: json!({"x": 1}),
            },
            ContentBlock::ToolUse {
                id: "t1".into(),
                name: "say".into(),
                input: json!({"text": "hi"}),
            },
        ]));
        req.messages
            .push(Message::tool_results(vec![ContentBlock::tool_result(
                "t1", "ok",
            )]));
        let body = request_body(&profile(), &req, 500);
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(body["max_tokens"], 500);
        assert_eq!(body["output_config"]["effort"], "medium");
        let assistant = body["messages"][1]["content"].as_array().unwrap();
        assert_eq!(assistant.len(), 2, "foreign opaque block dropped");
        assert_eq!(assistant[0], thinking);
        assert_eq!(body["messages"][2]["content"][0]["type"], "tool_result");
        assert!(body.get("temperature").is_none());
    }

    #[test]
    fn parses_response() {
        let v = json!({
            "model": "claude-opus-5-5",
            "content": [
                {"type": "thinking", "thinking": "", "signature": "s"},
                {"type": "text", "text": "I'll speak."},
                {"type": "tool_use", "id": "toolu_1", "name": "say", "input": {"text": "Hello"}}
            ],
            "stop_reason": "tool_use",
            "usage": {"input_tokens": 10, "output_tokens": 5, "cache_read_input_tokens": 100, "cache_creation_input_tokens": 0}
        });
        let r = parse_response("a", &v).unwrap();
        assert_eq!(r.stop_reason, StopReason::ToolUse);
        assert_eq!(r.usage.cache_read_tokens, 100);
        assert!(matches!(r.content[0], ContentBlock::Opaque { .. }));
        assert_eq!(r.text(), "I'll speak.");
        assert_eq!(r.tool_uses().next().unwrap().1, "say");
    }
}
