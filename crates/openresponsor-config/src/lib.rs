use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use directories::ProjectDirs;
use openresponsor_core::MasterKeySource;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const ENV_DATA_DIR: &str = "OPENRESPONSOR_DATA_DIR";
pub const ENV_LISTEN: &str = "OPENRESPONSOR_LISTEN";
pub const ENV_ALLOW_REMOTE: &str = "OPENRESPONSOR_ALLOW_REMOTE";
pub const ENV_LOG_LEVEL: &str = "OPENRESPONSOR_LOG_LEVEL";
pub const ENV_LOG_FORMAT: &str = "OPENRESPONSOR_LOG_FORMAT";
pub const ENV_ALLOW_ANONYMOUS_LOCALHOST: &str = "OPENRESPONSOR_ALLOW_ANONYMOUS_LOCALHOST";

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read configuration file {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse configuration file {path}: {source}")]
    Parse {
        path: PathBuf,
        #[source]
        source: Box<toml::de::Error>,
    },
    #[error("invalid configuration: {0}")]
    Invalid(String),
    #[error("invalid environment variable {name}: {message}")]
    Env { name: String, message: String },
    #[error("cannot determine the platform data directory: {0}")]
    DataDir(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum LogFormat {
    #[default]
    Pretty,
    Json,
}

impl LogFormat {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pretty => "pretty",
            Self::Json => "json",
        }
    }
}

impl FromStr for LogFormat {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "pretty" | "text" => Ok(Self::Pretty),
            "json" => Ok(Self::Json),
            other => Err(format!("unknown log format: {other}")),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ServerConfig {
    pub listen: String,
    pub allow_remote: bool,
    pub shutdown_grace_secs: u64,
    pub request_body_limit_bytes: usize,
    pub connect_timeout_secs: u64,
    pub upstream_read_timeout_secs: u64,
    pub upstream_total_timeout_secs: u64,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1:8787".to_string(),
            allow_remote: false,
            shutdown_grace_secs: 30,
            request_body_limit_bytes: 10 * 1024 * 1024,
            connect_timeout_secs: 10,
            upstream_read_timeout_secs: 120,
            upstream_total_timeout_secs: 600,
        }
    }
}

impl ServerConfig {
    pub fn listen_addr(&self) -> Result<SocketAddr, ConfigError> {
        self.listen
            .parse::<SocketAddr>()
            .map_err(|e| ConfigError::Invalid(format!("server.listen '{}': {e}", self.listen)))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct DataConfig {
    /// Optional portable data directory. CLI `--data-dir` and `OPENRESPONSOR_DATA_DIR` win.
    pub dir: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct LoggingConfig {
    pub level: String,
    pub format: LogFormat,
    pub retention_days: u32,
    pub capture_bodies: bool,
    /// Enable the background retention task. Disabled by default so startup never
    /// deletes observability data without an explicit configuration change.
    pub retention_cleanup_enabled: bool,
    /// How often the background retention task runs, in seconds.
    pub retention_cleanup_interval_secs: u64,
    /// Run one cleanup immediately after the gateway starts.
    pub retention_cleanup_on_start: bool,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: "info".to_string(),
            format: LogFormat::Pretty,
            retention_days: 30,
            capture_bodies: false,
            retention_cleanup_enabled: false,
            retention_cleanup_interval_secs: 86_400,
            retention_cleanup_on_start: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SecurityConfig {
    pub master_key_source: MasterKeySource,
    pub allow_anonymous_localhost: bool,
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            master_key_source: MasterKeySource::Auto,
            allow_anonymous_localhost: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct WebConfig {
    pub enabled: bool,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct MetricsConfig {
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct BootstrapConfig {
    pub server: ServerConfig,
    pub data: DataConfig,
    pub logging: LoggingConfig,
    pub security: SecurityConfig,
    pub web: WebConfig,
    pub metrics: MetricsConfig,
}

impl BootstrapConfig {
    pub fn parse_toml(input: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(input)
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        let addr = self.server.listen_addr()?;
        if !addr.ip().is_loopback() && !self.server.allow_remote {
            return Err(ConfigError::Invalid(format!(
                "server.listen '{}' is not a loopback address; set server.allow_remote = true to expose the proxy",
                self.server.listen
            )));
        }
        if self.server.request_body_limit_bytes == 0 {
            return Err(ConfigError::Invalid(
                "server.request_body_limit_bytes must be greater than 0".to_string(),
            ));
        }
        if self.server.connect_timeout_secs == 0 {
            return Err(ConfigError::Invalid(
                "server.connect_timeout_secs must be greater than 0".to_string(),
            ));
        }
        if self.server.upstream_read_timeout_secs == 0 {
            return Err(ConfigError::Invalid(
                "server.upstream_read_timeout_secs must be greater than 0".to_string(),
            ));
        }
        if self.server.upstream_total_timeout_secs == 0 {
            return Err(ConfigError::Invalid(
                "server.upstream_total_timeout_secs must be greater than 0".to_string(),
            ));
        }
        if self.logging.level.trim().is_empty() {
            return Err(ConfigError::Invalid(
                "logging.level must not be empty".to_string(),
            ));
        }
        if self.logging.retention_cleanup_enabled
            && self.logging.retention_cleanup_interval_secs == 0
        {
            return Err(ConfigError::Invalid(
                "logging.retention_cleanup_interval_secs must be greater than 0 when retention cleanup is enabled"
                    .to_string(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct LoadedConfig {
    pub config: BootstrapConfig,
    pub data_dir: PathBuf,
    pub config_path: PathBuf,
    pub config_exists: bool,
}

/// Platform default data directory (e.g. `%APPDATA%\\OpenResponsor` on Windows).
pub fn default_data_dir() -> Result<PathBuf, ConfigError> {
    ProjectDirs::from("", "", "OpenResponsor")
        .map(|dirs| dirs.data_dir().to_path_buf())
        .ok_or_else(|| {
            ConfigError::DataDir(
                "no home directory available; pass --data-dir or OPENRESPONSOR_DATA_DIR"
                    .to_string(),
            )
        })
}

/// Load bootstrap config using precedence: CLI > environment > config.toml > defaults.
pub fn load(
    cli_data_dir: Option<&Path>,
    cli_config: Option<&Path>,
) -> Result<LoadedConfig, ConfigError> {
    let env_data_dir = std::env::var(ENV_DATA_DIR)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from);

    let explicit_data_dir = cli_data_dir.is_some() || env_data_dir.is_some();
    let mut data_dir = match (cli_data_dir, &env_data_dir) {
        (Some(dir), _) => dir.to_path_buf(),
        (None, Some(dir)) => dir.clone(),
        (None, None) => default_data_dir()?,
    };

    let mut config_path = match cli_config {
        Some(path) => path.to_path_buf(),
        None => data_dir.join("config.toml"),
    };

    let (mut config, config_exists) = if config_path.exists() {
        let text = fs::read_to_string(&config_path).map_err(|source| ConfigError::Io {
            path: config_path.clone(),
            source,
        })?;
        let parsed = BootstrapConfig::parse_toml(&text).map_err(|source| ConfigError::Parse {
            path: config_path.clone(),
            source: Box::new(source),
        })?;
        (parsed, true)
    } else {
        (BootstrapConfig::default(), false)
    };

    if !explicit_data_dir && cli_config.is_none() && !config.data.dir.trim().is_empty() {
        data_dir = PathBuf::from(expand_tilde(config.data.dir.trim()));
        config_path = data_dir.join("config.toml");
    }

    apply_env_overrides_with(&mut config, &|name| {
        std::env::var(name).ok().filter(|v| !v.trim().is_empty())
    })?;
    config.validate()?;

    Ok(LoadedConfig {
        config,
        data_dir,
        config_path,
        config_exists,
    })
}

/// Apply environment overrides using a supplied getter (kept pure for tests).
pub fn apply_env_overrides_with(
    config: &mut BootstrapConfig,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<(), ConfigError> {
    if let Some(value) = env(ENV_LISTEN) {
        config.server.listen = value;
    }
    if let Some(value) = env(ENV_ALLOW_REMOTE) {
        config.server.allow_remote =
            parse_bool(ENV_ALLOW_REMOTE, &value).map_err(|message| ConfigError::Env {
                name: ENV_ALLOW_REMOTE.to_string(),
                message,
            })?;
    }
    if let Some(value) = env(ENV_LOG_LEVEL) {
        config.logging.level = value;
    }
    if let Some(value) = env(ENV_LOG_FORMAT) {
        config.logging.format = value.parse().map_err(|message| ConfigError::Env {
            name: ENV_LOG_FORMAT.to_string(),
            message,
        })?;
    }
    if let Some(value) = env(ENV_ALLOW_ANONYMOUS_LOCALHOST) {
        config.security.allow_anonymous_localhost =
            parse_bool(ENV_ALLOW_ANONYMOUS_LOCALHOST, &value).map_err(|message| {
                ConfigError::Env {
                    name: ENV_ALLOW_ANONYMOUS_LOCALHOST.to_string(),
                    message,
                }
            })?;
    }
    Ok(())
}

fn parse_bool(name: &str, value: &str) -> Result<bool, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(format!("{name} expects a boolean, got '{value}'")),
    }
}

fn expand_tilde(input: &str) -> String {
    if input == "~" || input.starts_with("~/") || input.starts_with("~\\") {
        if let Some(home) = directories::BaseDirs::new().map(|d| d.home_dir().to_path_buf()) {
            if input.len() == 1 {
                return home.to_string_lossy().into_owned();
            }
            return home.join(&input[2..]).to_string_lossy().into_owned();
        }
    }
    input.to_string()
}

/// Template written by `openresponsor init`.
pub fn default_config_toml() -> String {
    let body = toml::to_string_pretty(&BootstrapConfig::default())
        .expect("default bootstrap config is serializable");
    let header = "\
# OpenResponsor bootstrap configuration.
# Providers, credentials, models and API keys are managed in SQLite via CLI/Admin API/Web UI.
# Environment variables (OPENRESPONSOR_*) override values in this file.
";
    format!("{header}\n{body}")
}

pub fn write_default_config_if_missing(path: &Path) -> Result<bool, ConfigError> {
    if path.exists() {
        return Ok(false);
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|source| ConfigError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    fs::write(path, default_config_toml()).map_err(|source| ConfigError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_loopback_and_valid() {
        let config = BootstrapConfig::default();
        config.validate().expect("default config should be valid");
        assert_eq!(config.server.listen, "127.0.0.1:8787");
        assert!(!config.server.allow_remote);
        assert!(!config.security.allow_anonymous_localhost);
        assert!(!config.logging.retention_cleanup_enabled);
        assert_eq!(config.logging.retention_cleanup_interval_secs, 86_400);
    }

    #[test]
    fn partial_toml_keeps_defaults() {
        let config = BootstrapConfig::parse_toml(
            r#"
            [server]
            listen = "127.0.0.1:9000"
            [logging]
            format = "json"
            "#,
        )
        .expect("partial toml parses");
        assert_eq!(config.server.listen, "127.0.0.1:9000");
        assert_eq!(config.logging.format, LogFormat::Json);
        assert_eq!(config.logging.level, "info");
        assert_eq!(config.server.upstream_read_timeout_secs, 120);
    }

    #[test]
    fn default_template_roundtrips() {
        let template = default_config_toml();
        let parsed = BootstrapConfig::parse_toml(&template).expect("template parses");
        assert_eq!(parsed, BootstrapConfig::default());
    }

    #[test]
    fn non_loopback_requires_allow_remote() {
        let mut config = BootstrapConfig::default();
        config.server.listen = "0.0.0.0:8787".to_string();
        let err = config.validate().expect_err("must reject public bind");
        assert!(err.to_string().contains("allow_remote"));
        config.server.allow_remote = true;
        config
            .validate()
            .expect("explicit allow_remote is accepted");
    }

    #[test]
    fn env_overrides_are_applied() {
        let mut config = BootstrapConfig::default();
        let env = |name: &str| match name {
            ENV_LISTEN => Some("127.0.0.1:9999".to_string()),
            ENV_LOG_LEVEL => Some("debug".to_string()),
            ENV_LOG_FORMAT => Some("json".to_string()),
            ENV_ALLOW_REMOTE => Some("true".to_string()),
            _ => None,
        };
        apply_env_overrides_with(&mut config, &env).expect("env applies");
        assert_eq!(config.server.listen, "127.0.0.1:9999");
        assert_eq!(config.logging.level, "debug");
        assert_eq!(config.logging.format, LogFormat::Json);
        assert!(config.server.allow_remote);
    }

    #[test]
    fn invalid_bool_env_is_reported() {
        let mut config = BootstrapConfig::default();
        let env = |name: &str| {
            if name == ENV_ALLOW_REMOTE {
                Some("maybe".to_string())
            } else {
                None
            }
        };
        let err = apply_env_overrides_with(&mut config, &env).expect_err("must reject");
        assert!(err.to_string().contains(ENV_ALLOW_REMOTE));
    }

    #[test]
    fn retention_cleanup_requires_a_positive_interval_when_enabled() {
        let mut config = BootstrapConfig::default();
        config.logging.retention_cleanup_enabled = true;
        config.logging.retention_cleanup_interval_secs = 0;
        let error = config.validate().expect_err("zero interval must fail");
        assert!(error
            .to_string()
            .contains("retention_cleanup_interval_secs"));
    }

    #[test]
    fn retention_cleanup_settings_roundtrip() {
        let config = BootstrapConfig::parse_toml(
            r#"
            [logging]
            retention_days = 14
            retention_cleanup_enabled = true
            retention_cleanup_interval_secs = 3600
            retention_cleanup_on_start = true
            "#,
        )
        .expect("cleanup settings parse");
        assert_eq!(config.logging.retention_days, 14);
        assert!(config.logging.retention_cleanup_enabled);
        assert_eq!(config.logging.retention_cleanup_interval_secs, 3600);
        assert!(config.logging.retention_cleanup_on_start);
    }
}
