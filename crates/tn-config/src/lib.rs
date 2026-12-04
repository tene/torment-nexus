//! `torment.toml`: the database path plus the LLM config tables, and edits to
//! it that keep the file's comments and layout (for the web UI's settings
//! page).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;
use tn_llm::LlmConfig;

pub const EXAMPLE: &str = include_str!("../../../torment.example.toml");

#[derive(Clone, Debug, Deserialize)]
pub struct TormentConfig {
    #[serde(default = "default_db")]
    pub database: PathBuf,
    #[serde(default)]
    pub story: StoryConfig,
    #[serde(default)]
    pub web: WebConfig,
    #[serde(flatten)]
    pub llm: LlmConfig,
}

/// Narration defaults: the style, plus the reader's content profile.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct StoryConfig {
    #[serde(flatten)]
    pub style: tn_story::Style,
    pub content: String,
}

/// `tn serve` settings.
#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct WebConfig {
    /// Needed to make or change anything from the web UI. `TN_WEB_PASSWORD`
    /// overrides it. Without either, the UI is read-only.
    pub password: Option<String>,
    /// Spending cap for each world generation or revision.
    pub generation_max_usd: f64,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            password: None,
            generation_max_usd: 2.0,
        }
    }
}

fn default_db() -> PathBuf {
    PathBuf::from("torment.db")
}

impl TormentConfig {
    pub fn parse(text: &str) -> Result<Self> {
        let cfg: TormentConfig = toml::from_str(text)?;
        cfg.llm.validate()?;
        Ok(cfg)
    }

    /// Load and validate. A relative database path is resolved against the
    /// config file's directory.
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading {} (run `tn init` to create one)", path.display()))?;
        let mut cfg = Self::parse(&text).with_context(|| format!("in {}", path.display()))?;
        if cfg.database.is_relative()
            && let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty())
        {
            cfg.database = dir.join(&cfg.database);
        }
        Ok(cfg)
    }
}

/// One change to the file.
#[derive(Clone, Debug, PartialEq)]
pub enum Edit {
    /// Point a role at a profile, or unset it.
    Role {
        role: String,
        profile: Option<String>,
    },
    /// Add or change a model profile. Fields left `None` are removed.
    Profile {
        name: String,
        backend: String,
        model: String,
        input: f64,
        output: f64,
        cache_read: Option<f64>,
        max_output_tokens: u32,
        effort: Option<String>,
        /// Overrides the backend's timeout; `None` removes it.
        timeout_secs: Option<u64>,
    },
    RemoveProfile(String),
    /// Add or change a backend. `kind` is `anthropic` or `openai_compatible`.
    Backend {
        name: String,
        kind: String,
        base_url: Option<String>,
        api_key_env: Option<String>,
        max_concurrency: usize,
        /// `None` removes it, for the default.
        timeout_secs: Option<u64>,
    },
    RemoveBackend(String),
    Budget {
        daily_usd: f64,
        monthly_usd: f64,
    },
    GenerationCap(f64),
}

fn valid_name(what: &str, name: &str) -> Result<()> {
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
    {
        anyhow::bail!("{what} names use letters, digits, '-', '_' and '.': {name:?}");
    }
    Ok(())
}

/// The table at `key` in `doc`, made if missing.
fn table<'a>(doc: &'a mut toml_edit::Table, key: &str) -> Result<&'a mut toml_edit::Table> {
    if !doc.contains_key(key) {
        let mut t = toml_edit::Table::new();
        t.set_implicit(true);
        doc.insert(key, toml_edit::Item::Table(t));
    }
    doc[key]
        .as_table_mut()
        .with_context(|| format!("{key} isn't a table"))
}

fn set_opt<V: Into<toml_edit::Value>>(t: &mut toml_edit::Table, key: &str, v: Option<V>) {
    match v {
        Some(v) => {
            t[key] = toml_edit::value(v);
        }
        None => {
            t.remove(key);
        }
    }
}

/// Apply `edits` to the file `text`, keeping its comments and layout, and
/// check the result. Returns the new text and the config it parses to.
pub fn apply(text: &str, edits: &[Edit]) -> Result<(String, TormentConfig)> {
    let mut doc: toml_edit::DocumentMut = text.parse().context("the file isn't valid TOML")?;
    for e in edits {
        let root = doc.as_table_mut();
        match e {
            Edit::Role { role, profile } => {
                valid_name("Role", role)?;
                let roles = table(root, "roles")?;
                match profile {
                    Some(p) => roles[role.as_str()] = toml_edit::value(p.as_str()),
                    None => {
                        roles.remove(role);
                    }
                }
            }
            Edit::Profile {
                name,
                backend,
                model,
                input,
                output,
                cache_read,
                max_output_tokens,
                effort,
                timeout_secs,
            } => {
                valid_name("Profile", name)?;
                let models = table(root, "models")?;
                let t = table(models, name)?;
                t.set_implicit(false);
                t["backend"] = toml_edit::value(backend.as_str());
                t["model"] = toml_edit::value(model.as_str());
                let mut price = toml_edit::InlineTable::new();
                price.insert("input", (*input).into());
                price.insert("output", (*output).into());
                if let Some(c) = cache_read {
                    price.insert("cache_read", (*c).into());
                }
                // Keep a cache_write price someone set by hand.
                if let Some(w) = t
                    .get("price_per_mtok")
                    .and_then(|p| p.as_inline_table())
                    .and_then(|p| p.get("cache_write"))
                    .cloned()
                {
                    price.insert("cache_write", w);
                }
                t["price_per_mtok"] = toml_edit::value(price);
                t["max_output_tokens"] = toml_edit::value(i64::from(*max_output_tokens));
                set_opt(t, "effort", effort.as_deref().filter(|e| !e.is_empty()));
                set_opt(t, "timeout_secs", timeout_secs.map(|s| s as i64));
            }
            Edit::RemoveProfile(name) => {
                table(root, "models")?.remove(name);
            }
            Edit::Backend {
                name,
                kind,
                base_url,
                api_key_env,
                max_concurrency,
                timeout_secs,
            } => {
                valid_name("Backend", name)?;
                if kind != "anthropic" && kind != "openai_compatible" {
                    anyhow::bail!("a backend's type is anthropic or openai_compatible");
                }
                let backends = table(root, "backends")?;
                let t = table(backends, name)?;
                t.set_implicit(false);
                t["type"] = toml_edit::value(kind.as_str());
                set_opt(t, "base_url", base_url.as_deref().filter(|u| !u.is_empty()));
                set_opt(
                    t,
                    "api_key_env",
                    api_key_env.as_deref().filter(|k| !k.is_empty()),
                );
                t["max_concurrency"] = toml_edit::value(*max_concurrency as i64);
                set_opt(t, "timeout_secs", timeout_secs.map(|s| s as i64));
            }
            Edit::RemoveBackend(name) => {
                table(root, "backends")?.remove(name);
            }
            Edit::Budget {
                daily_usd,
                monthly_usd,
            } => {
                let b = table(root, "budget")?;
                b.set_implicit(false);
                b["daily_usd"] = toml_edit::value(*daily_usd);
                b["monthly_usd"] = toml_edit::value(*monthly_usd);
            }
            Edit::GenerationCap(usd) => {
                let w = table(root, "web")?;
                w.set_implicit(false);
                w["generation_max_usd"] = toml_edit::value(*usd);
            }
        }
    }
    let text = doc.to_string();
    let cfg = TormentConfig::parse(&text)?;
    Ok((text, cfg))
}

/// Write `text` to `path` in one step, so a crash never leaves half a file.
pub fn save(path: &Path, text: &str) -> Result<()> {
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_keep_comments_and_validate() {
        let (text, cfg) = apply(
            EXAMPLE,
            &[
                Edit::Backend {
                    name: "openrouter".into(),
                    kind: "openai_compatible".into(),
                    base_url: Some("https://openrouter.ai/api/v1".into()),
                    api_key_env: Some("OPENROUTER_API_KEY".into()),
                    max_concurrency: 2,
                    timeout_secs: None,
                },
                Edit::Profile {
                    name: "qwen".into(),
                    backend: "openrouter".into(),
                    model: "qwen/qwen3-235b".into(),
                    input: 0.2,
                    output: 0.6,
                    cache_read: None,
                    max_output_tokens: 4000,
                    effort: None,
                    timeout_secs: Some(3600),
                },
                Edit::Role {
                    role: "player".into(),
                    profile: Some("qwen".into()),
                },
                Edit::Role {
                    role: "ask".into(),
                    profile: None,
                },
                Edit::Budget {
                    daily_usd: 5.0,
                    monthly_usd: 100.0,
                },
            ],
        )
        .unwrap();
        assert!(
            text.contains("# Torment Nexus configuration."),
            "comments kept"
        );
        assert!(text.contains("[models.qwen]"), "{text}");
        assert_eq!(cfg.llm.roles["player"], "qwen");
        assert!(!cfg.llm.roles.contains_key("ask"));
        assert_eq!(cfg.llm.models["qwen"].price.output, 0.6);
        assert_eq!(cfg.llm.backends["openrouter"].max_concurrency, 2);
        assert_eq!(cfg.llm.backends["openrouter"].timeout_secs, 1800);
        assert_eq!(cfg.llm.models["qwen"].timeout_secs, Some(3600));
        assert_eq!(cfg.llm.budget.daily_usd, 5.0);
        // The rest is untouched.
        assert_eq!(cfg.llm.models["strong"].effort.as_deref(), Some("medium"));

        // A profile a role still uses can't go.
        let err = apply(&text, &[Edit::RemoveProfile("qwen".into())]).unwrap_err();
        assert!(
            format!("{err:#}").contains("unknown model profile qwen"),
            "{err:#}"
        );
    }

    #[test]
    fn example_config_is_valid() {
        let cfg = TormentConfig::parse(EXAMPLE).unwrap();
        assert_eq!(cfg.llm.budget.daily_usd, 10.0);
        assert_eq!(cfg.llm.budget.monthly_usd, 300.0);
        assert_eq!(cfg.llm.roles["ask"], "fast");
        assert_eq!(cfg.database, PathBuf::from("torment.db"));
        assert_eq!(cfg.story.style, tn_story::Style::default());
    }

    #[test]
    fn database_is_relative_to_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("torment.toml");
        std::fs::write(&path, EXAMPLE).unwrap();
        assert_eq!(
            TormentConfig::load(&path).unwrap().database,
            dir.path().join("torment.db")
        );
    }
}
