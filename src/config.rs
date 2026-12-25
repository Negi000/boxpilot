use anyhow::{Context, Result};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct StatePaths {
    pub home: PathBuf,
    pub config: PathBuf,
    pub sock: PathBuf,
    pub daemon_pid: PathBuf,
    pub daemon_log: PathBuf,
    pub logs_dir: PathBuf,
}

impl StatePaths {
    pub fn resolve() -> Self {
        let home = std::env::var_os("BOXPILOT_HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|s| !s.is_empty())
                    .map(|h| PathBuf::from(h).join(".boxpilot"))
            })
            .unwrap_or_else(|| PathBuf::from("/tmp/.boxpilot"));
        Self::from_home(home)
    }

    pub fn from_home(home: PathBuf) -> Self {
        let config = home.join("boxpilot.toml");
        let sock = home.join("boxpilot.sock");
        let daemon_pid = home.join("daemon.pid");
        let daemon_log = home.join("daemon.log");
        let logs_dir = home.join("logs");
        Self {
            home,
            config,
            sock,
            daemon_pid,
            daemon_log,
            logs_dir,
        }
    }

    pub fn ensure_dirs(&self) -> Result<()> {
        fs::create_dir_all(&self.logs_dir)
            .with_context(|| format!("failed to create state dir {}", self.logs_dir.display()))?;
        Ok(())
    }

    pub fn service_log(&self, name: &str) -> PathBuf {
        self.logs_dir.join(format!("{}.log", name))
    }

    pub fn service_log_rotated(&self, name: &str) -> PathBuf {
        self.logs_dir.join(format!("{}.log.1", name))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct Config {
    #[serde(default)]
    pub services: BTreeMap<String, ServiceConfig>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum RestartPolicy {
    #[default]
    Always,
    OnFailure,
    Never,
}

fn default_restart_delay_ms() -> u64 {
    2000
}

fn default_autostart() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServiceConfig {
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub restart: RestartPolicy,
    #[serde(default = "default_restart_delay_ms")]
    pub restart_delay_ms: u64,
    #[serde(default = "default_autostart")]
    pub autostart: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_port: Option<u16>,
}

pub fn load_config(path: &Path) -> Result<Config> {
    if !path.exists() {
        return Ok(Config::default());
    }
    let content =
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
    let cfg: Config =
        toml::from_str(&content).with_context(|| format!("failed to parse {}", path.display()))?;
    Ok(cfg)
}

pub fn save_config(path: &Path, cfg: &Config) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let content = toml::to_string_pretty(cfg).context("failed to serialize config to TOML")?;
    let tmp = path.with_extension("toml.tmp");
    fs::write(&tmp, content).with_context(|| format!("failed to write {}", tmp.display()))?;
    fs::rename(&tmp, path)
        .with_context(|| format!("failed to rename {} to {}", tmp.display(), path.display()))?;
    Ok(())
}

pub fn validate_service_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        anyhow::bail!(
            "invalid service name '{}': use 1..64 ASCII alphanumeric, '-', '_', or '.' chars",
            name
        );
    }
    if name == "." || name == ".." {
        anyhow::bail!("invalid service name '{}'", name);
    }
    Ok(())
}

pub fn normalize_unit_name(unit: &str) -> String {
    unit.strip_suffix(".service").unwrap_or(unit).to_string()
}

pub fn sample_config_toml() -> &'static str {
    r#"# boxpilot configuration
# Add services manually or run:
#   boxpilot run my-app --health-port 3000 -- node server.js

# [services.ai-agent]
# command = "python3 agent.py"
# cwd = "/root/ai-agent"
# restart = "always"
# restart_delay_ms = 2000
# autostart = true

# [services.browser-game]
# command = "node server.js"
# cwd = "/root/game"
# health_port = 3000
# restart = "on-failure"
# autostart = true
# [services.browser-game.env]
# PORT = "3000"
"#
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config_toml_roundtrip() {
        let mut cfg = Config::default();
        let mut env = BTreeMap::new();
        env.insert("PORT".to_string(), "3000".to_string());
        cfg.services.insert(
            "web".to_string(),
            ServiceConfig {
                command: "node server.js".to_string(),
                cwd: Some("/root/web".to_string()),
                env,
                restart: RestartPolicy::OnFailure,
                restart_delay_ms: 1500,
                autostart: true,
                health_port: Some(3000),
            },
        );
        cfg.services.insert(
            "worker".to_string(),
            ServiceConfig {
                command: "sleep 10".to_string(),
                cwd: None,
                env: BTreeMap::new(),
                restart: RestartPolicy::Always,
                restart_delay_ms: 2000,
                autostart: true,
                health_port: None,
            },
        );

        let serialized = toml::to_string_pretty(&cfg).unwrap();
        let parsed: Config = toml::from_str(&serialized).unwrap();
        assert_eq!(cfg, parsed);
    }

    #[test]
    fn test_normalize_unit_name() {
        assert_eq!(normalize_unit_name("worker.service"), "worker");
        assert_eq!(normalize_unit_name("worker"), "worker");
    }

    #[test]
    fn test_validate_service_name() {
        assert!(validate_service_name("test-worker_1.0").is_ok());
        assert!(validate_service_name("").is_err());
        assert!(validate_service_name("../bad").is_err());
        assert!(validate_service_name("bad name").is_err());
    }
}
