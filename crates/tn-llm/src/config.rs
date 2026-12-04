//! Backend, model profile, role and budget configuration (design §14.2, §15.1).
//!
//! Deserialized from the `[backends]`, `[models]`, `[roles]` and `[budget]` tables
//! of `torment.toml`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::error::LlmError;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LlmConfig {
    #[serde(default)]
    pub backends: BTreeMap<String, BackendConfig>,
    #[serde(default)]
    pub models: BTreeMap<String, ModelProfile>,
    /// Role name (player, resolver, narrator, ...) to model profile name.
    #[serde(default)]
    pub roles: BTreeMap<String, String>,
    #[serde(default)]
    pub budget: BudgetConfig,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendType {
    Anthropic,
    OpenaiCompatible,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BackendConfig {
    #[serde(rename = "type")]
    pub kind: BackendType,
    /// Defaults to the provider's public API for `anthropic`; required otherwise.
    pub base_url: Option<String>,
    /// Name of an environment variable holding the API key. Never put keys in the file.
    pub api_key_env: Option<String>,
    /// A file whose contents are the API key.
    pub api_key_file: Option<PathBuf>,
    /// Maximum simultaneous requests to this backend.
    #[serde(default = "default_concurrency")]
    pub max_concurrency: usize,
    /// Maximum requests started per minute. `None` means unlimited.
    pub requests_per_minute: Option<u32>,
    /// Seconds to wait for one call before giving up (30 minutes by default,
    /// for long generations on slow local models). A profile's own
    /// `timeout_secs` overrides it.
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
}

fn default_concurrency() -> usize {
    4
}

fn default_timeout() -> u64 {
    1800
}

impl BackendConfig {
    /// Resolve the API key from the environment or a file. `Ok(None)` when neither
    /// is configured (some local servers need no key).
    pub fn api_key(&self, backend: &str) -> Result<Option<String>, LlmError> {
        if let Some(var) = &self.api_key_env {
            return match std::env::var(var) {
                Ok(v) if !v.trim().is_empty() => Ok(Some(v.trim().to_owned())),
                _ => Err(LlmError::MissingApiKey {
                    backend: backend.to_owned(),
                    looked_in: format!("${var}"),
                }),
            };
        }
        if let Some(path) = &self.api_key_file {
            return std::fs::read_to_string(path)
                .map(|s| Some(s.trim().to_owned()))
                .map_err(|_| LlmError::MissingApiKey {
                    backend: backend.to_owned(),
                    looked_in: path.display().to_string(),
                });
        }
        Ok(None)
    }
}

/// Dollars per million tokens.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Price {
    pub input: f64,
    pub output: f64,
    /// Defaults to 10% of `input`.
    pub cache_read: Option<f64>,
    /// Defaults to 125% of `input`.
    pub cache_write: Option<f64>,
}

impl Price {
    pub fn cost(&self, u: &crate::types::Usage) -> f64 {
        let per = |tokens: u64, price: f64| tokens as f64 * price / 1_000_000.0;
        per(u.input_tokens, self.input)
            + per(u.output_tokens, self.output)
            + per(
                u.cache_read_tokens,
                self.cache_read.unwrap_or(self.input * 0.1),
            )
            + per(
                u.cache_write_tokens,
                self.cache_write.unwrap_or(self.input * 1.25),
            )
    }

    /// Worst case for a request: every input token written to cache, every output
    /// token used.
    pub fn worst_case(&self, input_tokens: u64, max_output: u64) -> f64 {
        let input_rate = self
            .input
            .max(self.cache_write.unwrap_or(self.input * 1.25));
        (input_tokens as f64 * input_rate + max_output as f64 * self.output) / 1_000_000.0
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ModelProfile {
    pub backend: String,
    pub model: String,
    #[serde(default, rename = "price_per_mtok")]
    pub price: Price,
    #[serde(default = "default_max_output")]
    pub max_output_tokens: u32,
    /// Anthropic `output_config.effort`: low, medium, high, xhigh, max.
    pub effort: Option<String>,
    /// Anthropic server-side refusal fallbacks, such as `"default"`.
    pub fallbacks: Option<String>,
    /// Seconds to wait for one call before giving up, overriding the
    /// backend's `timeout_secs`. Long generations on slow models need more.
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

impl ModelProfile {
    /// The per-call timeout this profile sets, if any.
    pub fn timeout(&self) -> Option<std::time::Duration> {
        self.timeout_secs.map(std::time::Duration::from_secs)
    }
}

fn default_max_output() -> u32 {
    8000
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Period {
    /// Resets at 00:00 UTC.
    Daily,
    /// Resets at 00:00 UTC on the first of the month.
    Monthly,
    /// Never resets.
    Total,
}

/// A spending cap. `scope` is `global`, or `role:<name>`, `world:<id>`,
/// `branch:<id>`, `actor:<id>` or `run:<id>`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Cap {
    pub scope: String,
    pub period: Period,
    pub usd: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BudgetConfig {
    #[serde(default = "default_daily")]
    pub daily_usd: f64,
    #[serde(default = "default_monthly")]
    pub monthly_usd: f64,
    #[serde(default)]
    pub caps: Vec<Cap>,
}

fn default_daily() -> f64 {
    10.0
}

fn default_monthly() -> f64 {
    300.0
}

impl Default for BudgetConfig {
    fn default() -> Self {
        Self {
            daily_usd: default_daily(),
            monthly_usd: default_monthly(),
            caps: Vec::new(),
        }
    }
}

impl BudgetConfig {
    /// The global daily and monthly caps plus every configured cap.
    pub fn all_caps(&self) -> Vec<Cap> {
        let mut caps = vec![
            Cap {
                scope: "global".into(),
                period: Period::Daily,
                usd: self.daily_usd,
            },
            Cap {
                scope: "global".into(),
                period: Period::Monthly,
                usd: self.monthly_usd,
            },
        ];
        caps.extend(self.caps.iter().cloned());
        caps
    }
}

impl LlmConfig {
    /// Check that every role names a profile and every profile names a backend.
    pub fn validate(&self) -> Result<(), LlmError> {
        for (role, profile) in &self.roles {
            if !self.models.contains_key(profile) {
                return Err(LlmError::Config(format!(
                    "role {role} uses unknown model profile {profile}"
                )));
            }
        }
        for (name, m) in &self.models {
            if !self.backends.contains_key(&m.backend) {
                return Err(LlmError::Config(format!(
                    "model profile {name} uses unknown backend {}",
                    m.backend
                )));
            }
        }
        for (name, b) in &self.backends {
            if b.kind == BackendType::OpenaiCompatible && b.base_url.is_none() {
                return Err(LlmError::Config(format!("backend {name} needs base_url")));
            }
            if b.max_concurrency == 0 {
                return Err(LlmError::Config(format!(
                    "backend {name} has max_concurrency = 0"
                )));
            }
        }
        for cap in self.budget.all_caps() {
            if cap.usd.is_nan() || cap.usd < 0.0 {
                return Err(LlmError::Config(format!(
                    "cap on {} must be a non-negative number",
                    cap.scope
                )));
            }
            crate::budget::Scope::parse(&cap.scope)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Usage;

    #[test]
    fn price_defaults_for_cache() {
        let p = Price {
            input: 4.0,
            output: 20.0,
            cache_read: None,
            cache_write: None,
        };
        let u = Usage {
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            cache_read_tokens: 1_000_000,
            cache_write_tokens: 1_000_000,
        };
        let c = p.cost(&u);
        assert!((c - (4.0 + 20.0 + 0.4 + 5.0)).abs() < 1e-9, "{c}");
    }

    #[test]
    fn parses_toml() {
        let cfg: LlmConfig = toml::from_str(
            r#"
            [backends.anthropic]
            type = "anthropic"
            api_key_env = "ANTHROPIC_API_KEY"

            [backends.local]
            type = "openai_compatible"
            base_url = "http://localhost:8080/v1"

            [models.strong]
            backend = "anthropic"
            model = "claude-opus-5-5"
            price_per_mtok = { input = 4.0, output = 20.0 }

            [roles]
            player = "strong"

            [budget]
            daily_usd = 10.0
            monthly_usd = 300.0
            [[budget.caps]]
            scope = "role:worldbuild"
            period = "daily"
            usd = 2.5
            "#,
        )
        .unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.budget.all_caps().len(), 3);
        assert_eq!(cfg.backends["anthropic"].max_concurrency, 4);
    }

    #[test]
    fn validate_catches_dangling_names() {
        let mut cfg = LlmConfig::default();
        cfg.roles.insert("player".into(), "nope".into());
        assert!(cfg.validate().is_err());
    }
}
