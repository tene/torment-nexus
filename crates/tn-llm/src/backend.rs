//! The backend trait and shared HTTP helpers.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;

use crate::anthropic::AnthropicBackend;
use crate::config::{BackendConfig, BackendType, ModelProfile};
use crate::error::LlmError;
use crate::openai::OpenAiBackend;
use crate::types::{CompletionRequest, CompletionResponse};

/// One provider API. Adapters translate the neutral request to the provider's wire
/// format and back. Budgets, retries and logging live in the gateway, not here.
#[async_trait]
pub trait LlmBackend: Send + Sync {
    /// The configured backend name, for errors and logs.
    fn name(&self) -> &str;

    /// `max_tokens` is already resolved by the gateway.
    async fn complete(
        &self,
        profile: &ModelProfile,
        req: &CompletionRequest,
        max_tokens: u32,
    ) -> Result<CompletionResponse, LlmError>;

    async fn embed(&self, _model: &str, _inputs: &[String]) -> Result<Vec<Vec<f32>>, LlmError> {
        Err(LlmError::Unsupported {
            backend: self.name().to_owned(),
            what: "embeddings".into(),
        })
    }

    /// The exact JSON body the adapter would send, for the call log.
    fn wire_request(
        &self,
        profile: &ModelProfile,
        req: &CompletionRequest,
        max_tokens: u32,
    ) -> Value;
}

/// Build a backend from its config.
pub fn build_backend(name: &str, cfg: &BackendConfig) -> Result<Arc<dyn LlmBackend>, LlmError> {
    let key = cfg.api_key(name)?;
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(cfg.timeout_secs))
        .build()
        .map_err(|e| LlmError::Config(format!("HTTP client for {name}: {e}")))?;
    Ok(match cfg.kind {
        BackendType::Anthropic => {
            let key = key.ok_or_else(|| LlmError::MissingApiKey {
                backend: name.to_owned(),
                looked_in: "api_key_env or api_key_file (none configured)".into(),
            })?;
            let base = cfg
                .base_url
                .clone()
                .unwrap_or_else(|| "https://api.anthropic.com".into());
            Arc::new(AnthropicBackend::new(name, base, key, http))
        }
        BackendType::OpenaiCompatible => {
            let base = cfg
                .base_url
                .clone()
                .ok_or_else(|| LlmError::Config(format!("backend {name} needs base_url")))?;
            Arc::new(OpenAiBackend::new(name, base, key, http))
        }
    })
}

/// The model ids a backend offers, from its models endpoint, sorted.
pub async fn list_models(name: &str, cfg: &BackendConfig) -> Result<Vec<String>, LlmError> {
    let key = cfg.api_key(name)?;
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| LlmError::Config(format!("HTTP client for {name}: {e}")))?;
    let get = |url: String| async {
        let mut req = http.get(url);
        match cfg.kind {
            BackendType::Anthropic => {
                req = req.header("anthropic-version", crate::anthropic::API_VERSION);
                if let Some(k) = &key {
                    req = req.header("x-api-key", k);
                }
            }
            BackendType::OpenaiCompatible => {
                if let Some(k) = &key {
                    req = req.bearer_auth(k);
                }
            }
        }
        let resp = req.send().await.map_err(|e| LlmError::Network {
            backend: name.to_owned(),
            message: e.to_string(),
        })?;
        let status = resp.status();
        let text = resp.text().await.map_err(|e| LlmError::Network {
            backend: name.to_owned(),
            message: e.to_string(),
        })?;
        if !status.is_success() {
            return Err(LlmError::Http {
                backend: name.to_owned(),
                status: status.as_u16(),
                body: truncate(&text, 500),
                retry_after: None,
            });
        }
        serde_json::from_str::<Value>(&text).map_err(|e| LlmError::Decode {
            backend: name.to_owned(),
            message: format!("{e}: {}", truncate(&text, 300)),
        })
    };
    let ids = |v: &Value| -> Vec<String> {
        v.get("data")
            .or_else(|| v.get("models"))
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|m| {
                        m.get("id")
                            .or_else(|| m.get("name"))
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut out = Vec::new();
    match cfg.kind {
        BackendType::Anthropic => {
            let base = cfg
                .base_url
                .clone()
                .unwrap_or_else(|| "https://api.anthropic.com".into());
            let mut after: Option<String> = None;
            // A few pages at most; there are not that many models.
            for _ in 0..10 {
                let url = match &after {
                    Some(a) => join_url(&base, &format!("v1/models?limit=1000&after_id={a}")),
                    None => join_url(&base, "v1/models?limit=1000"),
                };
                let page = get(url).await?;
                out.extend(ids(&page));
                match (
                    page.get("has_more").and_then(Value::as_bool),
                    page.get("last_id").and_then(Value::as_str),
                ) {
                    (Some(true), Some(last)) => after = Some(last.to_owned()),
                    _ => break,
                }
            }
        }
        BackendType::OpenaiCompatible => {
            let base = cfg
                .base_url
                .clone()
                .ok_or_else(|| LlmError::Config(format!("backend {name} needs base_url")))?;
            out = ids(&get(join_url(&base, "models")).await?);
        }
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// Send a JSON POST and return the parsed JSON body, mapping failures to `LlmError`.
pub(crate) async fn post_json(
    backend: &str,
    req: reqwest::RequestBuilder,
    body: &Value,
) -> Result<Value, LlmError> {
    let failed = |e: reqwest::Error| {
        if e.is_timeout() {
            LlmError::Timeout {
                backend: backend.to_owned(),
            }
        } else {
            LlmError::Network {
                backend: backend.to_owned(),
                message: e.to_string(),
            }
        }
    };
    let resp = req.json(body).send().await.map_err(failed)?;
    let status = resp.status();
    let retry_after = resp
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<f64>().ok())
        .map(Duration::from_secs_f64);
    let text = resp.text().await.map_err(failed)?;
    if !status.is_success() {
        return Err(LlmError::Http {
            backend: backend.to_owned(),
            status: status.as_u16(),
            body: truncate(&text, 2000),
            retry_after,
        });
    }
    serde_json::from_str(&text).map_err(|e| LlmError::Decode {
        backend: backend.to_owned(),
        message: format!("{e}: {}", truncate(&text, 500)),
    })
}

pub(crate) fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

pub(crate) fn join_url(base: &str, path: &str) -> String {
    format!(
        "{}/{}",
        base.trim_end_matches('/'),
        path.trim_start_matches('/')
    )
}
