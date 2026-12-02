//! A scripted backend for tests: no network, no cost unless you give it a price.

use std::collections::VecDeque;
use std::sync::Mutex;

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::backend::LlmBackend;
use crate::config::ModelProfile;
use crate::error::LlmError;
use crate::types::{CompletionRequest, CompletionResponse, ContentBlock, StopReason, Usage};

/// Returns queued responses in order and records every request it receives.
type Handler = dyn Fn(&CompletionRequest) -> Result<CompletionResponse, LlmError> + Send + Sync;

/// Answers from a queue, or from a handler function when the queue is empty.
pub struct MockBackend {
    name: String,
    queue: Mutex<VecDeque<Result<CompletionResponse, LlmError>>>,
    handler: Option<Box<Handler>>,
    pub requests: Mutex<Vec<CompletionRequest>>,
    /// Every text embedded, in order.
    pub embedded: Mutex<Vec<String>>,
}

impl MockBackend {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            queue: Mutex::new(VecDeque::new()),
            handler: None,
            requests: Mutex::new(Vec::new()),
            embedded: Mutex::new(Vec::new()),
        }
    }

    /// A backend that computes each response from the request.
    pub fn with_handler(
        name: impl Into<String>,
        f: impl Fn(&CompletionRequest) -> Result<CompletionResponse, LlmError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            handler: Some(Box::new(f)),
            ..Self::new(name)
        }
    }

    /// A tool-call response, for handlers to build replies with.
    pub fn tool_call(name: &str, input: Value) -> CompletionResponse {
        CompletionResponse {
            content: vec![ContentBlock::ToolUse {
                id: format!("call_{}", ulid::Ulid::new()),
                name: name.into(),
                input,
            }],
            stop_reason: StopReason::ToolUse,
            usage: Usage {
                input_tokens: 10,
                output_tokens: 10,
                ..Usage::default()
            },
            model: "mock".into(),
        }
    }

    pub fn push(&self, r: Result<CompletionResponse, LlmError>) -> &Self {
        self.queue.lock().unwrap().push_back(r);
        self
    }

    /// Queue a plain text reply with the given token usage.
    pub fn push_text(&self, text: &str, input_tokens: u64, output_tokens: u64) -> &Self {
        self.push(Ok(CompletionResponse {
            content: vec![ContentBlock::text(text)],
            stop_reason: StopReason::EndTurn,
            usage: Usage {
                input_tokens,
                output_tokens,
                ..Usage::default()
            },
            model: "mock".into(),
        }))
    }

    /// Queue a single tool call.
    pub fn push_tool_call(&self, name: &str, input: Value) -> &Self {
        self.push(Ok(CompletionResponse {
            content: vec![ContentBlock::ToolUse {
                id: format!("call_{name}"),
                name: name.into(),
                input,
            }],
            stop_reason: StopReason::ToolUse,
            usage: Usage {
                input_tokens: 10,
                output_tokens: 10,
                ..Usage::default()
            },
            model: "mock".into(),
        }))
    }
}

#[async_trait]
impl LlmBackend for MockBackend {
    fn name(&self) -> &str {
        &self.name
    }

    fn wire_request(
        &self,
        profile: &ModelProfile,
        req: &CompletionRequest,
        max_tokens: u32,
    ) -> Value {
        json!({"model": profile.model, "max_tokens": max_tokens, "request": req})
    }

    /// A bag of words hashed into 64 dimensions: texts sharing words are similar.
    async fn embed(&self, _model: &str, inputs: &[String]) -> Result<Vec<Vec<f32>>, LlmError> {
        self.embedded.lock().unwrap().extend(inputs.iter().cloned());
        Ok(inputs
            .iter()
            .map(|t| {
                let mut v = vec![0.0f32; 64];
                for w in t
                    .to_lowercase()
                    .split(|c: char| !c.is_alphanumeric())
                    .filter(|w| w.len() > 3)
                {
                    let h = w.bytes().fold(0xcbf29ce484222325u64, |h, b| {
                        (h ^ b as u64).wrapping_mul(0x100000001b3)
                    });
                    v[(h % 64) as usize] += 1.0;
                }
                v
            })
            .collect())
    }

    async fn complete(
        &self,
        _p: &ModelProfile,
        req: &CompletionRequest,
        _max: u32,
    ) -> Result<CompletionResponse, LlmError> {
        self.requests.lock().unwrap().push(req.clone());
        if let Some(r) = self.queue.lock().unwrap().pop_front() {
            return r;
        }
        match &self.handler {
            Some(f) => f(req),
            None => Err(LlmError::Config(format!(
                "mock backend {} has no queued response",
                self.name
            ))),
        }
    }
}
