//! The single path for every LLM call (design §14.3).
//!
//! Resolves the model profile, reserves worst-case cost against every matching
//! budget cap, enforces per-backend concurrency and rate limits, retries transient
//! failures, records the full call, and settles the actual cost.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Semaphore;
use ulid::Ulid;

use crate::backend::{LlmBackend, build_backend};
use crate::budget::{CallContext, Ledger, Scope, SpendRecord};
use crate::config::{Cap, LlmConfig, ModelProfile, Period};
use crate::error::LlmError;
use crate::types::{CompletionRequest, CompletionResponse, Usage};

/// The full record of one call, written to the call log.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CallRecord {
    pub id: Ulid,
    pub started_at_ms: i64,
    pub finished_at_ms: i64,
    pub context: CallContext,
    pub profile: String,
    pub backend: String,
    /// The model requested. The response records the model that served it.
    pub model: String,
    pub request: Value,
    pub response: Option<CompletionResponse>,
    pub error: Option<String>,
    pub usage: Usage,
    pub cost_usd: f64,
    pub attempts: u32,
}

/// Where call records go. The store implements this; tests use [`MemorySink`].
#[async_trait]
pub trait CallSink: Send + Sync {
    async fn record_call(&self, rec: &CallRecord) -> Result<(), String>;
    /// Every past spend, so caps survive restarts.
    async fn load_spend(&self) -> Result<Vec<SpendRecord>, String>;
}

/// Keeps records in memory.
#[derive(Default)]
pub struct MemorySink {
    pub calls: Mutex<Vec<CallRecord>>,
}

#[async_trait]
impl CallSink for MemorySink {
    async fn record_call(&self, rec: &CallRecord) -> Result<(), String> {
        self.calls.lock().unwrap().push(rec.clone());
        Ok(())
    }

    async fn load_spend(&self) -> Result<Vec<SpendRecord>, String> {
        Ok(self
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.cost_usd > 0.0)
            .map(|c| SpendRecord {
                at_ms: c.finished_at_ms,
                cost_usd: c.cost_usd,
                context: c.context.clone(),
            })
            .collect())
    }
}

#[derive(Clone, Debug)]
pub struct RetryPolicy {
    pub max_retries: u32,
    pub base_delay: Duration,
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 3,
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(30),
        }
    }
}

/// A successful call: its log id (link events to it) and the response.
#[derive(Clone, Debug)]
pub struct CallOutcome {
    pub id: Ulid,
    pub response: CompletionResponse,
    pub cost_usd: f64,
}

struct RateWindow {
    per_minute: usize,
    starts: tokio::sync::Mutex<VecDeque<Instant>>,
}

impl RateWindow {
    async fn acquire(&self) {
        loop {
            let wait = {
                let mut q = self.starts.lock().await;
                let now = Instant::now();
                while q
                    .front()
                    .is_some_and(|t| now.duration_since(*t) >= Duration::from_secs(60))
                {
                    q.pop_front();
                }
                if q.len() < self.per_minute {
                    q.push_back(now);
                    return;
                }
                Duration::from_secs(60) - now.duration_since(*q.front().expect("non-empty"))
            };
            tokio::time::sleep(wait).await;
        }
    }
}

struct Slot {
    backend: Arc<dyn LlmBackend>,
    concurrency: Arc<Semaphore>,
    rate: Option<RateWindow>,
}

pub struct Gateway {
    models: HashMap<String, ModelProfile>,
    roles: HashMap<String, String>,
    /// A backend that failed to build (say, a missing key) only errors when used.
    slots: HashMap<String, Result<Slot, LlmError>>,
    ledger: Mutex<Ledger>,
    sink: Arc<dyn CallSink>,
    retry: RetryPolicy,
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

impl Gateway {
    /// Build every configured backend and load past spend from the sink.
    pub async fn from_config(cfg: &LlmConfig, sink: Arc<dyn CallSink>) -> Result<Self, LlmError> {
        cfg.validate()?;
        let mut built = HashMap::new();
        for (name, b) in &cfg.backends {
            built.insert(name.clone(), build_backend(name, b));
        }
        Self::assemble(cfg, built, sink).await
    }

    /// Use the given backends instead of building them from config (tests, mocks).
    pub async fn with_backends(
        cfg: &LlmConfig,
        backends: HashMap<String, Arc<dyn LlmBackend>>,
        sink: Arc<dyn CallSink>,
    ) -> Result<Self, LlmError> {
        let built = backends.into_iter().map(|(k, v)| (k, Ok(v))).collect();
        Self::assemble(cfg, built, sink).await
    }

    async fn assemble(
        cfg: &LlmConfig,
        built: HashMap<String, Result<Arc<dyn LlmBackend>, LlmError>>,
        sink: Arc<dyn CallSink>,
    ) -> Result<Self, LlmError> {
        let history = sink.load_spend().await.map_err(LlmError::Config)?;
        let ledger = Ledger::new(cfg.budget.all_caps(), history)?;
        let mut slots = HashMap::new();
        for (name, backend) in built {
            let bc = cfg.backends.get(&name);
            let slot = backend.map(|backend| Slot {
                backend,
                concurrency: Arc::new(Semaphore::new(bc.map_or(4, |b| b.max_concurrency))),
                rate: bc
                    .and_then(|b| b.requests_per_minute)
                    .map(|rpm| RateWindow {
                        per_minute: rpm.max(1) as usize,
                        starts: tokio::sync::Mutex::new(VecDeque::new()),
                    }),
            });
            slots.insert(name, slot);
        }
        Ok(Self {
            models: cfg.models.clone().into_iter().collect(),
            roles: cfg.roles.clone().into_iter().collect(),
            slots,
            ledger: Mutex::new(ledger),
            sink,
            retry: RetryPolicy::default(),
        })
    }

    pub fn set_retry_policy(&mut self, retry: RetryPolicy) {
        self.retry = retry;
    }

    /// Add a cap at runtime, such as a per-run cap from the command line.
    pub fn add_cap(&self, cap: Cap) -> Result<(), LlmError> {
        self.ledger.lock().unwrap().add_cap(cap)
    }

    /// Every cap and what has been spent against it in its current period.
    pub fn budget_summary(&self) -> Vec<(Cap, f64)> {
        self.ledger.lock().unwrap().summary(now_ms())
    }

    pub fn spent(&self, scope: &str, period: Period) -> Result<f64, LlmError> {
        Ok(self
            .ledger
            .lock()
            .unwrap()
            .spent(&Scope::parse(scope)?, period, now_ms()))
    }

    /// Every model profile, by name.
    pub fn profiles(&self) -> Vec<(String, ModelProfile)> {
        let mut out: Vec<_> = self
            .models
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// The profile a role maps to, if any.
    pub fn profile_for_role(&self, role: &str) -> Option<&str> {
        self.roles.get(role).map(String::as_str)
    }

    pub fn resolve_profile(
        &self,
        ctx: &CallContext,
        req: &CompletionRequest,
    ) -> Result<(String, &ModelProfile), LlmError> {
        let name = match &req.profile {
            Some(p) => p.clone(),
            None => self
                .roles
                .get(&ctx.role)
                .cloned()
                .ok_or_else(|| LlmError::UnknownRole(ctx.role.clone()))?,
        };
        let profile = self
            .models
            .get(&name)
            .ok_or_else(|| LlmError::UnknownProfile(name.clone()))?;
        Ok((name, profile))
    }

    fn slot(&self, backend: &str) -> Result<&Slot, LlmError> {
        match self.slots.get(backend) {
            Some(Ok(s)) => Ok(s),
            Some(Err(e)) => Err(e.clone()),
            None => Err(LlmError::UnknownBackend(backend.to_owned())),
        }
    }

    /// Make one completion call, subject to budgets, limits, retries and logging.
    pub async fn complete(
        &self,
        ctx: &CallContext,
        req: &CompletionRequest,
    ) -> Result<CallOutcome, LlmError> {
        let (profile_name, profile) = self.resolve_profile(ctx, req)?;
        let slot = self.slot(&profile.backend)?;
        let max_tokens = req.max_tokens.unwrap_or(profile.max_output_tokens);
        let worst = profile
            .price
            .worst_case(req.estimate_input_tokens(), max_tokens as u64);

        let reservation = self.ledger.lock().unwrap().reserve(ctx, worst, now_ms())?;

        let started = now_ms();
        let mut attempts = 0;
        let result = loop {
            attempts += 1;
            let _permit = slot
                .concurrency
                .acquire()
                .await
                .expect("semaphore never closed");
            if let Some(rate) = &slot.rate {
                rate.acquire().await;
            }
            let res = slot.backend.complete(profile, req, max_tokens).await;
            drop(_permit);
            match res {
                Err(e) if e.is_retryable() && attempts <= self.retry.max_retries => {
                    let backoff = self.retry.base_delay * 2u32.pow(attempts - 1);
                    let delay = e.retry_after().unwrap_or(backoff).min(self.retry.max_delay);
                    tracing::warn!(backend = %profile.backend, attempt = attempts, ?delay, error = %e, "retrying LLM call");
                    tokio::time::sleep(delay).await;
                }
                other => break other,
            }
        };

        let usage = result.as_ref().map(|r| r.usage).unwrap_or_default();
        let cost = profile.price.cost(&usage);
        let finished = now_ms();
        self.ledger
            .lock()
            .unwrap()
            .settle(reservation, cost, finished);

        let id = Ulid::new();
        let rec = CallRecord {
            id,
            started_at_ms: started,
            finished_at_ms: finished,
            context: ctx.clone(),
            profile: profile_name,
            backend: profile.backend.clone(),
            model: profile.model.clone(),
            request: slot.backend.wire_request(profile, req, max_tokens),
            response: result.as_ref().ok().cloned(),
            error: result.as_ref().err().map(ToString::to_string),
            usage,
            cost_usd: cost,
            attempts,
        };
        if let Err(e) = self.sink.record_call(&rec).await {
            // The spend is still counted in memory; losing the log entry must not lose the result.
            tracing::error!(call = %id, error = %e, "failed to record LLM call");
        }
        result.map(|response| CallOutcome {
            id,
            response,
            cost_usd: cost,
        })
    }

    /// A stable name for what a profile's embeddings come from (backend and
    /// model), so cached vectors are never mixed across models.
    pub fn embedding_key(&self, profile: &str) -> Option<String> {
        self.models
            .get(profile)
            .map(|p| format!("{}/{}", p.backend, p.model))
    }

    /// Embed texts with the given profile. Not budgeted or logged yet: nothing uses
    /// embeddings until phase 2, and their cost is tiny next to completions.
    pub async fn embed(&self, profile: &str, inputs: &[String]) -> Result<Vec<Vec<f32>>, LlmError> {
        let p = self
            .models
            .get(profile)
            .ok_or_else(|| LlmError::UnknownProfile(profile.to_owned()))?;
        let slot = self.slot(&p.backend)?;
        let _permit = slot
            .concurrency
            .acquire()
            .await
            .expect("semaphore never closed");
        slot.backend.embed(&p.model, inputs).await
    }
}
