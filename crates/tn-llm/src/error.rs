use std::time::Duration;

use thiserror::Error;

#[derive(Debug, Clone, Error)]
pub enum LlmError {
    #[error(
        "budget exceeded: {scope} {period} cap ${limit:.4}, spent ${spent:.4}, this call could cost up to ${requested:.4}"
    )]
    BudgetExceeded {
        scope: String,
        period: String,
        limit: f64,
        spent: f64,
        requested: f64,
    },
    #[error("no model profile configured for role {0}")]
    UnknownRole(String),
    #[error("unknown model profile {0}")]
    UnknownProfile(String),
    #[error("unknown backend {0}")]
    UnknownBackend(String),
    #[error("backend {backend} has no API key (looked in {looked_in})")]
    MissingApiKey { backend: String, looked_in: String },
    #[error("configuration error: {0}")]
    Config(String),
    #[error("HTTP {status} from {backend}: {body}")]
    Http {
        backend: String,
        status: u16,
        body: String,
        retry_after: Option<Duration>,
    },
    #[error("network error talking to {backend}: {message}")]
    Network { backend: String, message: String },
    /// Not retried: a call that ran out of time would likely do so again.
    #[error(
        "{backend} took too long to answer; raise `timeout_secs` on the model profile or the backend in Settings"
    )]
    Timeout { backend: String },
    #[error("could not decode response from {backend}: {message}")]
    Decode { backend: String, message: String },
    #[error("{backend} does not support {what}")]
    Unsupported { backend: String, what: String },
}

impl LlmError {
    /// Rate limits, overload, server errors and network failures are worth retrying.
    pub fn is_retryable(&self) -> bool {
        match self {
            LlmError::Http { status, .. } => matches!(status, 408 | 409 | 429 | 500..=599),
            LlmError::Network { .. } => true,
            _ => false,
        }
    }

    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            LlmError::Http { retry_after, .. } => *retry_after,
            _ => None,
        }
    }
}
