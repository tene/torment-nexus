//! Adapter for OpenAI-compatible chat completions (`POST {base}/chat/completions`)
//! and embeddings (`POST {base}/embeddings`). Works with OpenAI, OpenRouter, vLLM,
//! llama.cpp server, Ollama and similar.

use async_trait::async_trait;
use serde_json::{Map, Value, json};

use crate::backend::{LlmBackend, join_url, post_json};
use crate::config::ModelProfile;
use crate::error::LlmError;
use crate::types::{CompletionRequest, CompletionResponse, ContentBlock, Role, StopReason, Usage};

pub const PROVIDER: &str = "openai";

pub struct OpenAiBackend {
    name: String,
    base_url: String,
    api_key: Option<String>,
    http: reqwest::Client,
}

impl OpenAiBackend {
    pub fn new(
        name: impl Into<String>,
        base_url: impl Into<String>,
        api_key: Option<String>,
        http: reqwest::Client,
    ) -> Self {
        Self {
            name: name.into(),
            base_url: base_url.into(),
            api_key,
            http,
        }
    }

    fn post(&self, path: &str) -> reqwest::RequestBuilder {
        let mut r = self.http.post(join_url(&self.base_url, path));
        if let Some(k) = &self.api_key {
            r = r.bearer_auth(k);
        }
        r
    }
}

pub fn request_body(profile: &ModelProfile, req: &CompletionRequest, max_tokens: u32) -> Value {
    let mut messages = Vec::new();
    if !req.system.is_empty() {
        let text = req
            .system
            .iter()
            .map(|s| s.text.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        messages.push(json!({"role": "system", "content": text}));
    }
    for m in &req.messages {
        match m.role {
            Role::User => {
                // Tool results become separate `tool` messages; text stays in a user message.
                let mut text = Vec::new();
                for b in &m.content {
                    match b {
                        ContentBlock::ToolResult {
                            tool_use_id,
                            content,
                            is_error,
                        } => {
                            let content = if *is_error {
                                format!("ERROR: {content}")
                            } else {
                                content.clone()
                            };
                            messages.push(json!({"role": "tool", "tool_call_id": tool_use_id, "content": content}));
                        }
                        ContentBlock::Text { text: t } => text.push(t.clone()),
                        _ => {}
                    }
                }
                if !text.is_empty() {
                    messages.push(json!({"role": "user", "content": text.join("\n\n")}));
                }
            }
            Role::Assistant => {
                let mut text = Vec::new();
                let mut calls = Vec::new();
                for b in &m.content {
                    match b {
                        ContentBlock::Text { text: t } => text.push(t.clone()),
                        ContentBlock::ToolUse { id, name, input } => calls.push(json!({
                            "id": id,
                            "type": "function",
                            "function": {"name": name, "arguments": input.to_string()},
                        })),
                        _ => {}
                    }
                }
                let mut msg = json!({"role": "assistant"});
                msg["content"] = if text.is_empty() {
                    Value::Null
                } else {
                    json!(text.join("\n\n"))
                };
                if !calls.is_empty() {
                    msg["tool_calls"] = Value::Array(calls);
                }
                messages.push(msg);
            }
        }
    }

    let mut body = Map::new();
    body.insert("model".into(), json!(profile.model));
    body.insert("max_tokens".into(), json!(max_tokens));
    body.insert("messages".into(), Value::Array(messages));
    if !req.tools.is_empty() {
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| json!({"type": "function", "function": {"name": t.name, "description": t.description, "parameters": t.input_schema}}))
            .collect();
        body.insert("tools".into(), Value::Array(tools));
    }
    Value::Object(body)
}

pub fn parse_response(backend: &str, v: &Value) -> Result<CompletionResponse, LlmError> {
    let decode = |m: &str| LlmError::Decode {
        backend: backend.to_owned(),
        message: m.to_owned(),
    };
    let choice = v
        .get("choices")
        .and_then(|c| c.get(0))
        .ok_or_else(|| decode("no choices"))?;
    let msg = choice
        .get("message")
        .ok_or_else(|| decode("choice without message"))?;
    let mut content = Vec::new();

    // Some servers (vLLM, DeepSeek) return reasoning separately. Keep it for the log.
    for key in ["reasoning_content", "reasoning"] {
        if let Some(r) = msg
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            content.push(ContentBlock::Opaque {
                provider: PROVIDER.into(),
                value: json!({key: r}),
            });
        }
    }
    if let Some(t) = msg
        .get("content")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        content.push(ContentBlock::text(t));
    }
    if let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) {
        for c in calls {
            let f = &c["function"];
            let args = f.get("arguments").and_then(Value::as_str).unwrap_or("{}");
            let input = serde_json::from_str(args).unwrap_or_else(|_| json!({"_unparsed": args}));
            content.push(ContentBlock::ToolUse {
                id: c
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                name: f
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| decode("tool call without name"))?
                    .to_owned(),
                input,
            });
        }
    }
    let stop_reason = match choice.get("finish_reason").and_then(Value::as_str) {
        Some("stop") => StopReason::EndTurn,
        Some("tool_calls") | Some("function_call") => StopReason::ToolUse,
        Some("length") => StopReason::MaxTokens,
        Some("content_filter") => StopReason::Refusal,
        Some(other) => StopReason::Other(other.to_owned()),
        None => StopReason::Other("none".into()),
    };
    let u = &v["usage"];
    let prompt = u.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0);
    let cached = u
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(prompt);
    Ok(CompletionResponse {
        content,
        stop_reason,
        usage: Usage {
            input_tokens: prompt - cached,
            output_tokens: u
                .get("completion_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            cache_read_tokens: cached,
            cache_write_tokens: 0,
        },
        model: v
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
    })
}

#[async_trait]
impl LlmBackend for OpenAiBackend {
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
        let mut http = self.post("chat/completions");
        if let Some(t) = profile.timeout() {
            http = http.timeout(t);
        }
        let v = post_json(&self.name, http, &body).await?;
        parse_response(&self.name, &v)
    }

    async fn embed(&self, model: &str, inputs: &[String]) -> Result<Vec<Vec<f32>>, LlmError> {
        let v = post_json(
            &self.name,
            self.post("embeddings"),
            &json!({"model": model, "input": inputs}),
        )
        .await?;
        let data = v
            .get("data")
            .and_then(Value::as_array)
            .ok_or_else(|| LlmError::Decode {
                backend: self.name.clone(),
                message: "embeddings response without data".into(),
            })?;
        let mut out = vec![Vec::new(); inputs.len()];
        for (i, d) in data.iter().enumerate() {
            let idx = d
                .get("index")
                .and_then(Value::as_u64)
                .map(|x| x as usize)
                .unwrap_or(i);
            let emb = d
                .get("embedding")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_f64)
                        .map(|x| x as f32)
                        .collect()
                })
                .unwrap_or_default();
            if idx < out.len() {
                out[idx] = emb;
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Price;
    use crate::types::{Message, ToolDef};

    fn profile() -> ModelProfile {
        ModelProfile {
            backend: "o".into(),
            model: "local-model".into(),
            price: Price::default(),
            max_output_tokens: 1000,
            effort: None,
            fallbacks: None,
            timeout_secs: None,
        }
    }

    #[test]
    fn translates_tool_round_trip() {
        let mut req = CompletionRequest::new()
            .system("a")
            .system("b")
            .user("hi")
            .tool(ToolDef {
                name: "say".into(),
                description: "Speak".into(),
                input_schema: json!({"type": "object"}),
            });
        req.messages.push(Message::assistant(vec![
            ContentBlock::Opaque {
                provider: "anthropic".into(),
                value: json!({}),
            },
            ContentBlock::ToolUse {
                id: "c1".into(),
                name: "say".into(),
                input: json!({"text": "hello"}),
            },
        ]));
        req.messages
            .push(Message::tool_results(vec![ContentBlock::tool_result(
                "c1", "ok",
            )]));
        let b = request_body(&profile(), &req, 300);
        let msgs = b["messages"].as_array().unwrap();
        assert_eq!(msgs[0], json!({"role": "system", "content": "a\n\nb"}));
        assert_eq!(msgs[2]["content"], Value::Null);
        assert_eq!(
            msgs[2]["tool_calls"][0]["function"]["arguments"],
            "{\"text\":\"hello\"}"
        );
        assert_eq!(
            msgs[3],
            json!({"role": "tool", "tool_call_id": "c1", "content": "ok"})
        );
        assert_eq!(b["tools"][0]["function"]["name"], "say");
    }

    #[test]
    fn parses_tool_calls_and_cached_usage() {
        let v = json!({
            "model": "m",
            "choices": [{"finish_reason": "tool_calls", "message": {
                "role": "assistant", "content": null,
                "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "move", "arguments": "{\"exit\":\"north\"}"}}]
            }}],
            "usage": {"prompt_tokens": 100, "completion_tokens": 7, "prompt_tokens_details": {"cached_tokens": 60}}
        });
        let r = parse_response("o", &v).unwrap();
        assert_eq!(r.stop_reason, StopReason::ToolUse);
        assert_eq!(
            r.usage,
            Usage {
                input_tokens: 40,
                output_tokens: 7,
                cache_read_tokens: 60,
                cache_write_tokens: 0
            }
        );
        assert_eq!(r.tool_uses().next().unwrap().2["exit"], "north");
    }
}
