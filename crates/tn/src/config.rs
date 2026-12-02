//! `torment.toml`: the database path plus the LLM config tables.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;
use tn_llm::LlmConfig;

pub const EXAMPLE: &str = include_str!("../../../torment.example.toml");

#[derive(Debug, Deserialize)]
pub struct TormentConfig {
    #[serde(default = "default_db")]
    pub database: PathBuf,
    #[serde(flatten)]
    pub llm: LlmConfig,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_config_is_valid() {
        let cfg = TormentConfig::parse(EXAMPLE).unwrap();
        assert_eq!(cfg.llm.budget.daily_usd, 10.0);
        assert_eq!(cfg.llm.budget.monthly_usd, 300.0);
        assert_eq!(cfg.llm.roles["ask"], "fast");
        assert_eq!(cfg.database, PathBuf::from("torment.db"));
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
