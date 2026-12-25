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
    pub bins_dir: PathBuf,
    pub certs_dir: PathBuf,
    pub supabase_dir: PathBuf,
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
        let bins_dir = home.join("bin");
        let certs_dir = home.join("certs");
        let supabase_dir = home.join("supabase");
        Self {
            home,
            config,
            sock,
            daemon_pid,
            daemon_log,
            logs_dir,
            bins_dir,
            certs_dir,
            supabase_dir,
        }
    }

    pub fn ensure_dirs(&self) -> Result<()> {
        {
            use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
            let _ = fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&self.home);
            let _ = fs::set_permissions(&self.home, fs::Permissions::from_mode(0o700));
        }
        fs::create_dir_all(&self.logs_dir)
            .with_context(|| format!("failed to create state dir {}", self.logs_dir.display()))?;
        fs::create_dir_all(&self.bins_dir)
            .with_context(|| format!("failed to create bin dir {}", self.bins_dir.display()))?;
        fs::create_dir_all(&self.certs_dir)
            .with_context(|| format!("failed to create certs dir {}", self.certs_dir.display()))?;
        fs::create_dir_all(&self.supabase_dir).with_context(|| {
            format!(
                "failed to create supabase dir {}",
                self.supabase_dir.display()
            )
        })?;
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
    pub proxy: ProxyConfig,
    #[serde(default)]
    pub services: BTreeMap<String, ServiceConfig>,
}

fn default_proxy_listen() -> String {
    "127.0.0.1:18080".to_string()
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProxyConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_proxy_listen")]
    pub listen: String,
    #[serde(default)]
    pub routes: BTreeMap<String, RouteConfig>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supabase_api_keys: Vec<String>,
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            listen: default_proxy_listen(),
            routes: BTreeMap::new(),
            supabase_api_keys: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RouteConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub static_dir: Option<String>,
    #[serde(default = "default_true")]
    pub strip_prefix: bool,
    #[serde(default)]
    pub cors: bool,
    #[serde(default)]
    pub supabase_apikey_auth: bool,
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

fn default_max_restart_delay_ms() -> u64 {
    30_000
}

fn default_max_restarts() -> u32 {
    10
}

fn default_stable_window_secs() -> u64 {
    60
}

fn default_health_check_interval_secs() -> u64 {
    10
}

fn default_health_check_retries() -> u32 {
    3
}

fn default_health_start_grace_secs() -> u64 {
    30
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
    #[serde(default = "default_max_restart_delay_ms")]
    pub max_restart_delay_ms: u64,
    /// Consecutive failure limit before marking the service `failed` (0 = unlimited).
    #[serde(default = "default_max_restarts")]
    pub max_restarts: u32,
    /// Uptime required before resetting the consecutive failure counter.
    #[serde(default = "default_stable_window_secs")]
    pub stable_window_secs: u64,
    #[serde(default = "default_true")]
    pub autostart: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_port: Option<u16>,
    /// Runtime TCP health-check interval in seconds (0 = disabled).
    #[serde(default = "default_health_check_interval_secs")]
    pub health_check_interval_secs: u64,
    /// Consecutive failed runtime probes before restarting.
    #[serde(default = "default_health_check_retries")]
    pub health_check_retries: u32,
    /// Grace period after spawn before runtime health-check failures count.
    #[serde(default = "default_health_start_grace_secs")]
    pub health_start_grace_secs: u64,
}

impl Default for ServiceConfig {
    fn default() -> Self {
        Self {
            command: String::new(),
            cwd: None,
            env: BTreeMap::new(),
            restart: RestartPolicy::default(),
            restart_delay_ms: default_restart_delay_ms(),
            max_restart_delay_ms: default_max_restart_delay_ms(),
            max_restarts: default_max_restarts(),
            stable_window_secs: default_stable_window_secs(),
            autostart: true,
            health_port: None,
            health_check_interval_secs: default_health_check_interval_secs(),
            health_check_retries: default_health_check_retries(),
            health_start_grace_secs: default_health_start_grace_secs(),
        }
    }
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
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .with_context(|| format!("failed to write {}", tmp.display()))?;
        f.write_all(content.as_bytes())
            .with_context(|| format!("failed to write {}", tmp.display()))?;
    }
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

pub fn normalize_route_prefix(prefix: &str) -> Result<String> {
    let trimmed = prefix.trim();
    if !trimmed.starts_with('/') {
        anyhow::bail!("route prefix '{}' must start with '/'", prefix);
    }
    if trimmed.contains('?') || trimmed.contains('#') || trimmed.chars().any(|c| c.is_whitespace())
    {
        anyhow::bail!(
            "route prefix '{}' must not contain whitespace, '?', or '#'",
            prefix
        );
    }
    let stripped = trimmed.trim_end_matches('/');
    if stripped.is_empty() {
        Ok("/".to_string())
    } else {
        Ok(stripped.to_string())
    }
}

pub fn normalize_upstream_addr(upstream: &str) -> Result<String> {
    let trimmed = upstream.trim();
    let rest = if let Some(r) = trimmed.strip_prefix("http://") {
        r
    } else if trimmed.starts_with("https://") {
        anyhow::bail!(
            "https:// upstream '{}' is not supported yet; use plain http://host:port or host:port",
            upstream
        );
    } else {
        trimmed
    };
    let host_port = rest.trim_end_matches('/');
    if host_port.contains('/') || host_port.contains('?') || host_port.contains('#') {
        anyhow::bail!(
            "upstream '{}' must be host:port without a path (e.g. 127.0.0.1:3000)",
            upstream
        );
    }
    let (host, port_str) = host_port.rsplit_once(':').with_context(|| {
        format!(
            "upstream '{}' must include a port (e.g. 127.0.0.1:3000)",
            upstream
        )
    })?;
    if host.is_empty() {
        anyhow::bail!("upstream '{}' is missing a host", upstream);
    }
    let port: u16 = port_str
        .parse()
        .with_context(|| format!("invalid port '{}' in upstream '{}'", port_str, upstream))?;
    if port == 0 {
        anyhow::bail!("upstream port must be 1..65535");
    }
    Ok(format!("{}:{}", host, port))
}

pub fn extract_listen_port(listen: &str) -> Result<u16> {
    let (_host, port_str) = listen
        .rsplit_once(':')
        .with_context(|| format!("invalid proxy listen address '{}'", listen))?;
    let port: u16 = port_str
        .parse()
        .with_context(|| format!("invalid port in proxy listen address '{}'", listen))?;
    if port == 0 {
        anyhow::bail!("proxy listen port must be 1..65535");
    }
    Ok(port)
}

pub fn sample_config_toml() -> &'static str {
    r#"# boxpilot configuration
# Add services manually or run:
#   boxpilot run my-app --health-port 3000 -- node server.js
# Add proxy routes:
#   boxpilot proxy route /game --static-dir /root/my-game
#   boxpilot proxy route /ai --upstream 127.0.0.1:8000
# Or launch Docker-free Supabase Core:
#   boxpilot supabase up

[proxy]
enabled = false
listen = "127.0.0.1:18080"

# [proxy.routes."/game"]
# static_dir = "/root/my-game"
# strip_prefix = true

# [proxy.routes."/ai"]
# upstream = "127.0.0.1:8000"
# strip_prefix = true

# [services.ai-agent]
# command = "python3 agent.py"
# cwd = "/root/ai-agent"
# restart = "always"
# restart_delay_ms = 2000
# max_restart_delay_ms = 30000
# max_restarts = 10
# autostart = true

# [services.browser-game]
# command = "node server.js"
# cwd = "/root/game"
# health_port = 3000
# health_check_interval_secs = 10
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
        cfg.proxy.enabled = true;
        cfg.proxy.listen = "127.0.0.1:18080".to_string();
        cfg.proxy.supabase_api_keys = vec!["anon-key".to_string(), "service-key".to_string()];
        cfg.proxy.routes.insert(
            "/game".to_string(),
            RouteConfig {
                upstream: None,
                static_dir: Some("/root/game".to_string()),
                strip_prefix: true,
                cors: false,
                supabase_apikey_auth: false,
            },
        );
        cfg.proxy.routes.insert(
            "/rest/v1".to_string(),
            RouteConfig {
                upstream: Some("127.0.0.1:13000".to_string()),
                static_dir: None,
                strip_prefix: true,
                cors: true,
                supabase_apikey_auth: true,
            },
        );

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
                ..ServiceConfig::default()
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
                ..ServiceConfig::default()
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

    #[test]
    fn test_normalize_route_prefix() {
        assert_eq!(normalize_route_prefix("/").unwrap(), "/");
        assert_eq!(normalize_route_prefix("///").unwrap(), "/");
        assert_eq!(normalize_route_prefix("/game/").unwrap(), "/game");
        assert_eq!(normalize_route_prefix("/game/api").unwrap(), "/game/api");
        assert!(normalize_route_prefix("game").is_err());
        assert!(normalize_route_prefix("/game?foo=1").is_err());
        assert!(normalize_route_prefix("/game#top").is_err());
        assert!(normalize_route_prefix("/my game").is_err());
    }

    #[test]
    fn test_normalize_upstream_addr() {
        assert_eq!(
            normalize_upstream_addr("127.0.0.1:3000").unwrap(),
            "127.0.0.1:3000"
        );
        assert_eq!(
            normalize_upstream_addr("http://127.0.0.1:8080/").unwrap(),
            "127.0.0.1:8080"
        );
        assert_eq!(
            normalize_upstream_addr("localhost:9000").unwrap(),
            "localhost:9000"
        );
        assert!(normalize_upstream_addr("https://127.0.0.1:8443").is_err());
        assert!(normalize_upstream_addr("127.0.0.1:3000/api").is_err());
        assert!(normalize_upstream_addr("127.0.0.1").is_err());
        assert!(normalize_upstream_addr("127.0.0.1:0").is_err());
    }
}
