//! LLM access for Torment Nexus (design §14).
//!
//! - [`types`]: the provider-neutral request and response format.
//! - [`anthropic`] and [`openai`]: adapters that translate it to each wire format.
//! - [`gateway::Gateway`]: the one path for every call, with budgets, limits,
//!   retries and the call log.

pub mod anthropic;
pub mod backend;
pub mod budget;
pub mod config;
pub mod error;
pub mod gateway;
pub mod mock;
pub mod openai;
pub mod types;

pub use backend::{LlmBackend, list_models};
pub use budget::{CallContext, SpendRecord};
pub use config::{
    BackendConfig, BackendType, BudgetConfig, Cap, LlmConfig, ModelProfile, Period, Price,
};
pub use error::LlmError;
pub use gateway::{CallOutcome, CallRecord, CallSink, Gateway, MemorySink, RetryPolicy};
pub use types::{
    CompletionRequest, CompletionResponse, ContentBlock, Message, Role, StopReason, SystemBlock,
    ToolDef, Usage,
};
