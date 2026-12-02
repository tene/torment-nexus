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
pub struct MockBackend {
    name: String,
    queue: Mutex<VecDeque<Result<CompletionResponse, LlmError>>>,
    pub requests: Mutex<Vec<CompletionRequest>>,
}

impl MockBackend {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            queue: Mutex::new(VecDeque::new()),
            requests: Mutex::new(Vec::new()),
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

    async fn complete(
        &self,
        _p: &ModelProfile,
        req: &CompletionRequest,
        _max: u32,
    ) -> Result<CompletionResponse, LlmError> {
        self.requests.lock().unwrap().push(req.clone());
        self.queue.lock().unwrap().pop_front().unwrap_or_else(|| {
            Err(LlmError::Config(format!(
                "mock backend {} has no queued response",
                self.name
            )))
        })
    }
}
