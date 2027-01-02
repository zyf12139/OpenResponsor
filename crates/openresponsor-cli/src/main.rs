use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{anyhow, bail, Context, Result};
use clap::{Parser, Subcommand};
use openresponsor_app::{
    default_auth_type, AddModelInput, AddProviderInput, AddRouteTargetInput, AddVirtualModelInput,
    App, CreateKeyInput, RegisterToolInput, SecretInput, UpdateModelInput, UpdateVirtualModelInput,
};
use openresponsor_config::{LoadedConfig, LogFormat};
use openresponsor_core::{
    ApiKey, AuditLog, AuthType, Budget, Model, ParameterPolicy, ProviderKind, RequestLog,
    RouteTarget, RouteTargetConditions, RoutingConstraints, RoutingStrategy, ToolRunStatus,
};
use openresponsor_store::{RequestLogFilter, UsageBreakdownRow};
use serde::Serialize;
use serde_json::json;
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "openresponsor",
    version = openresponsor_core::VERSION,
    about = "Local-first model API gateway and centralized model manager"
)]
struct Cli {
    /// Data directory (overrides OPENRESPONSOR_DATA_DIR and platform default)
    #[arg(long, global = true, value_name = "DIR")]
    data_dir: Option<PathBuf>,
    /// Path to the bootstrap config file
    #[arg(long, global = true, value_name = "FILE")]
    config: Option<PathBuf>,
    /// Emit JSON output where supported
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Print version and build/runtime path information
    About,
    /// Print the application version
    Version,
    /// Initialize data directory, config template, database, master key and admin token
    Init,
    /// Check configuration, database, master key and admin setup
    Doctor,
    /// Check database migrations and local state before or after an upgrade
    UpgradeCheck,
    /// Run the gateway server in the foreground
    Serve {
        /// Enable the background retention cleanup for this process
        #[arg(long)]
        retention_cleanup_enabled: bool,
        /// Override the cleanup interval in seconds
        #[arg(long)]
        retention_cleanup_interval_secs: Option<u64>,
        /// Run retention cleanup once immediately after startup
        #[arg(long)]
        retention_cleanup_on_start: bool,
        /// Override the request/usage retention window in days
        #[arg(long)]
        retention_days: Option<u32>,
    },
    /// Manage model providers and their credentials
    Provider {
        #[command(subcommand)]
        command: ProviderCommand,
    },
    /// Manage the model catalog
    Model {
        #[command(subcommand)]
        command: ModelCommand,
    },
    /// Manage locally configured Azure OpenAI deployments
    Deployment {
        #[command(subcommand)]
        command: DeploymentCommand,
    },
    /// Manage locally registered tools (metadata only; never executes code)
    Tool {
        #[command(subcommand)]
        command: ToolCommand,
    },
    /// Review and submit controlled outputs for tool approval runs
    ToolRun {
        #[command(subcommand)]
        command: ToolRunCommand,
    },
    /// Manage virtual models (aliases / failover groups) and their route targets
    VirtualModel {
        #[command(subcommand)]
        command: VirtualModelCommand,
    },
    /// Manage client API keys
    Key {
        #[command(subcommand)]
        command: KeyCommand,
    },
    /// View usage and cost statistics
    Usage {
        #[command(subcommand)]
        command: UsageCommand,
    },
    /// Export control-plane configuration as a JSON bundle
    Export {
        /// Include decrypted provider credentials in the bundle (sensitive)
        #[arg(long)]
        include_secrets: bool,
        /// Write the bundle to a file instead of stdout
        #[arg(long, value_name = "FILE")]
        output: Option<PathBuf>,
    },
    /// Import a control-plane configuration bundle (existing entries are skipped)
    Import {
        #[arg(value_name = "FILE")]
        file: PathBuf,
    },
    /// Query recent request logs
    Logs {
        #[arg(long, default_value_t = 50)]
        limit: i64,
        #[arg(long, default_value_t = 0)]
        offset: i64,
        #[arg(long)]
        api_key_id: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        status: Option<i32>,
        /// Only show entries at or after this RFC3339 timestamp
        #[arg(long)]
        since: Option<String>,
    },
    /// Query admin audit logs
    Audit {
        #[arg(long, default_value_t = 100)]
        limit: i64,
        #[arg(long, default_value_t = 0)]
        offset: i64,
    },
    /// Delete request logs and usage records older than a retention window
    Prune {
        /// Retention in days (default: logging.retention_days from config)
        #[arg(long)]
        days: Option<u32>,
    },
}

#[derive(Debug, Subcommand)]
enum ProviderCommand {
    /// Add a provider, optionally with its first credential
    Add {
        #[arg(long)]
        name: String,
        #[arg(long)]
        kind: ProviderKind,
        #[arg(long)]
        base_url: String,
        #[arg(long)]
        display_name: Option<String>,
        #[arg(long)]
        auth_type: Option<AuthType>,
        #[arg(long)]
        auth_header: Option<String>,
        /// Azure OpenAI API version, for example 2024-02-01
        #[arg(long)]
        api_version: Option<String>,
        /// Azure resource name, for example my-resource
        #[arg(long)]
        azure_resource: Option<String>,
        /// Extra upstream header in NAME=VALUE form (repeatable)
        #[arg(long = "header", value_name = "NAME=VALUE")]
        headers: Vec<String>,
        /// Credential secret. Prefer --api-key-env to avoid shell history exposure.
        #[arg(long)]
        api_key: Option<String>,
        /// Read the credential secret from this environment variable
        #[arg(long)]
        api_key_env: Option<String>,
        #[arg(long, default_value = "default")]
        credential_label: String,
        #[arg(long, default_value_t = 1)]
        credential_priority: i32,
    },
    /// Add a credential to an existing provider
    CredentialAdd {
        #[arg(long)]
        provider: String,
        #[arg(long)]
        label: String,
        #[arg(long)]
        api_key: Option<String>,
        #[arg(long)]
        api_key_env: Option<String>,
        #[arg(long, default_value_t = 100)]
        priority: i32,
    },
    /// List configured providers
    List,
    /// Test provider connectivity and list remote models
    Test { name: String },
    /// Remove a provider and its credentials/models
    Remove { name: String },
}

#[derive(Debug, Subcommand)]
enum ModelCommand {
    /// Discover models from providers and store them in the catalog
    Sync {
        #[arg(long)]
        provider: Option<String>,
    },
    /// Apply the local built-in metadata catalog without changing manual models
    Catalog {
        #[command(subcommand)]
        command: ModelCatalogCommand,
    },
    /// List models in the catalog
    List {
        #[arg(long)]
        provider: Option<String>,
    },
    /// Add a manual model with optional metadata and pricing
    Add {
        #[arg(long)]
        provider: String,
        #[arg(long)]
        upstream_id: String,
        #[arg(long)]
        display_name: Option<String>,
        #[arg(long)]
        context_window: Option<u32>,
        #[arg(long)]
        max_output_tokens: Option<u32>,
        /// Input price in currency units per million tokens
        #[arg(long)]
        input_price: Option<f64>,
        /// Output price in currency units per million tokens
        #[arg(long)]
        output_price: Option<f64>,
        /// Cached input price in currency units per million tokens
        #[arg(long)]
        cached_input_price: Option<f64>,
        #[arg(long, default_value = "USD")]
        currency: String,
    },
    /// Update a model's capabilities, metadata, pricing, or enabled state
    Update {
        #[arg(long)]
        id: String,
        #[arg(long)]
        display_name: Option<String>,
        #[arg(long)]
        enabled: Option<bool>,
        #[arg(long)]
        tools: Option<bool>,
        #[arg(long)]
        vision: Option<bool>,
        #[arg(long)]
        streaming: Option<bool>,
        #[arg(long)]
        images: Option<bool>,
        #[arg(long)]
        image_edit: Option<bool>,
        #[arg(long)]
        image_variation: Option<bool>,
        #[arg(long)]
        audio: Option<bool>,
        #[arg(long)]
        context_window: Option<u32>,
        #[arg(long)]
        max_output_tokens: Option<u32>,
        #[arg(long)]
        input_price: Option<f64>,
        #[arg(long)]
        output_price: Option<f64>,
        #[arg(long)]
        cached_input_price: Option<f64>,
        #[arg(long)]
        currency: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum DeploymentCommand {
    /// List locally configured Azure deployments
    List {
        #[arg(long)]
        provider: String,
    },
    /// Add an Azure deployment without calling the Azure control plane
    Add {
        #[arg(long)]
        provider: String,
        #[arg(long)]
        deployment: String,
        #[arg(long)]
        display_name: Option<String>,
        #[arg(long)]
        context_window: Option<u32>,
        #[arg(long)]
        max_output_tokens: Option<u32>,
    },
    /// Update a locally configured Azure deployment
    Update {
        #[arg(long)]
        provider: String,
        #[arg(long)]
        deployment: String,
        #[arg(long)]
        display_name: Option<String>,
        #[arg(long)]
        enabled: Option<bool>,
        #[arg(long)]
        context_window: Option<u32>,
        #[arg(long)]
        max_output_tokens: Option<u32>,
    },
    /// Remove a locally configured Azure deployment
    Remove {
        #[arg(long)]
        provider: String,
        #[arg(long)]
        deployment: String,
    },
}

#[derive(Debug, Subcommand)]
enum ToolCommand {
    /// List registered tools
    List,
    /// Register a tool schema and optional callback token
    Add {
        #[arg(long)]
        name: String,
        #[arg(long)]
        description: Option<String>,
        /// JSON Schema object for the tool parameters
        #[arg(long, default_value = r#"{"type":"object","properties":{}}"#)]
        parameters: String,
        /// Callback token, preferably supplied with --callback-token-env
        #[arg(long)]
        callback_token: Option<String>,
        /// Read the callback token from an environment variable
        #[arg(long)]
        callback_token_env: Option<String>,
    },
    /// Remove a registered tool and its pending runs
    Remove { name: String },
}

#[derive(Debug, Subcommand)]
enum ToolRunCommand {
    /// List approval runs
    List {
        #[arg(long)]
        response_id: Option<String>,
        #[arg(long)]
        status: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: i64,
        #[arg(long, default_value_t = 0)]
        offset: i64,
    },
    /// Approve a pending run
    Approve { id: String },
    /// Reject a pending run
    Reject {
        id: String,
        #[arg(long)]
        reason: Option<String>,
    },
    /// Submit a JSON output for an approved run
    Output { id: String, output: String },
}

#[derive(Debug, Subcommand)]
enum ModelCatalogCommand {
    /// Apply catalog capabilities and metadata to discovered models
    Apply {
        #[arg(long)]
        provider: Option<String>,
    },
    /// Probe provider model-list endpoints and report catalog matches
    Probe {
        #[arg(long)]
        provider: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum VirtualModelCommand {
    /// Create a virtual model exposed to clients (e.g. `coding`)
    Add {
        #[arg(long)]
        name: String,
        #[arg(long)]
        display_name: Option<String>,
        #[arg(long)]
        description: Option<String>,
        /// failover | weighted | round_robin
        #[arg(long, default_value = "failover")]
        strategy: String,
        /// Minimum model context window required by every target
        #[arg(long)]
        min_context_window: Option<u32>,
        /// Comma-separated provider names or ids allowed by this route
        #[arg(long, value_delimiter = ',')]
        provider_allow: Vec<String>,
        /// Comma-separated provider names or ids denied by this route
        #[arg(long, value_delimiter = ',')]
        provider_deny: Vec<String>,
        #[arg(long)]
        max_tokens: Option<u32>,
        #[arg(long)]
        temperature_min: Option<f64>,
        #[arg(long)]
        temperature_max: Option<f64>,
        #[arg(long)]
        top_p_min: Option<f64>,
        #[arg(long)]
        top_p_max: Option<f64>,
    },
    /// Update virtual model metadata, status, strategy, or routing constraints
    Update {
        name: String,
        #[arg(long)]
        display_name: Option<String>,
        #[arg(long)]
        description: Option<String>,
        /// failover | weighted | round_robin
        #[arg(long)]
        strategy: Option<String>,
        #[arg(long)]
        enabled: Option<bool>,
        #[arg(long)]
        min_context_window: Option<u32>,
        #[arg(long, value_delimiter = ',')]
        provider_allow: Option<Vec<String>>,
        #[arg(long, value_delimiter = ',')]
        provider_deny: Option<Vec<String>>,
        #[arg(long)]
        max_tokens: Option<u32>,
        #[arg(long)]
        temperature_min: Option<f64>,
        #[arg(long)]
        temperature_max: Option<f64>,
        #[arg(long)]
        top_p_min: Option<f64>,
        #[arg(long)]
        top_p_max: Option<f64>,
    },
    /// List virtual models
    List,
    /// Remove a virtual model and its route targets
    Remove { name: String },
    /// Add a canonical model as a route target
    TargetAdd {
        #[arg(long = "virtual")]
        virtual_model: String,
        #[arg(long)]
        model: String,
        /// Lower values are tried first under failover
        #[arg(long, default_value_t = 1)]
        priority: i32,
        /// Relative selection weight (failover group or weighted strategy)
        #[arg(long, default_value_t = 1)]
        weight: u32,
        #[arg(long)]
        min_context_window: Option<u32>,
        #[arg(long, value_delimiter = ',')]
        provider_allow: Vec<String>,
        #[arg(long, value_delimiter = ',')]
        provider_deny: Vec<String>,
        #[arg(long)]
        match_user: Option<String>,
        #[arg(long)]
        max_tokens_min: Option<u32>,
        #[arg(long)]
        max_tokens_max: Option<u32>,
        #[arg(long)]
        temperature_min: Option<f64>,
        #[arg(long)]
        temperature_max: Option<f64>,
        #[arg(long)]
        top_p_min: Option<f64>,
        #[arg(long)]
        top_p_max: Option<f64>,
        #[arg(long)]
        context_window_min: Option<u32>,
        #[arg(long)]
        context_window_max: Option<u32>,
    },
    /// List route targets of a virtual model
    Targets {
        #[arg(long = "virtual")]
        virtual_model: String,
    },
    /// Remove a route target by model id
    TargetRemove {
        #[arg(long = "virtual")]
        virtual_model: String,
        #[arg(long)]
        model: String,
    },
    /// Update an existing route target by target id
    TargetUpdate {
        #[arg(long)]
        id: String,
        #[arg(long)]
        priority: Option<i32>,
        #[arg(long)]
        weight: Option<u32>,
        #[arg(long)]
        enabled: Option<bool>,
        #[arg(long)]
        min_context_window: Option<u32>,
        #[arg(long, value_delimiter = ',')]
        provider_allow: Option<Vec<String>>,
        #[arg(long, value_delimiter = ',')]
        provider_deny: Option<Vec<String>>,
        #[arg(long)]
        match_user: Option<String>,
        #[arg(long)]
        max_tokens_min: Option<u32>,
        #[arg(long)]
        max_tokens_max: Option<u32>,
        #[arg(long)]
        temperature_min: Option<f64>,
        #[arg(long)]
        temperature_max: Option<f64>,
        #[arg(long)]
        top_p_min: Option<f64>,
        #[arg(long)]
        top_p_max: Option<f64>,
        #[arg(long)]
        context_window_min: Option<u32>,
        #[arg(long)]
        context_window_max: Option<u32>,
        #[arg(long)]
        clear_conditions: bool,
    },
}

#[derive(Debug, Subcommand)]
enum KeyCommand {
    /// Create a client API key (plaintext is shown only once)
    Create {
        #[arg(long)]
        name: String,
        /// Comma-separated allowed model ids/patterns (empty means all models)
        #[arg(long, value_delimiter = ',')]
        allowed_models: Vec<String>,
        #[arg(long)]
        rpm_limit: Option<u32>,
        #[arg(long)]
        tpm_limit: Option<u64>,
        #[arg(long)]
        concurrency_limit: Option<u32>,
        /// Daily cost budget in currency units (e.g. 5.00 for 5 USD)
        #[arg(long)]
        daily_budget: Option<f64>,
        /// Monthly cost budget in currency units (e.g. 50.00 for 50 USD)
        #[arg(long)]
        monthly_budget: Option<f64>,
        /// Expiry timestamp in RFC3339 form (e.g. 2027-01-01T00:00:00Z)
        #[arg(long)]
        expires_at: Option<String>,
        /// Comma-separated scopes (default: models,chat)
        #[arg(long, value_delimiter = ',')]
        scopes: Vec<String>,
        #[arg(long)]
        max_tokens: Option<u32>,
        #[arg(long)]
        temperature_min: Option<f64>,
        #[arg(long)]
        temperature_max: Option<f64>,
        #[arg(long)]
        top_p_min: Option<f64>,
        #[arg(long)]
        top_p_max: Option<f64>,
    },
    /// List client API keys (without plaintext secrets)
    List,
    /// Update limits, budgets, expiry or metadata of an API key
    Update {
        id: String,
        #[arg(long)]
        name: Option<String>,
        /// Replace allowed models (comma-separated)
        #[arg(long, value_delimiter = ',')]
        allowed_models: Vec<String>,
        #[arg(long)]
        clear_allowed_models: bool,
        /// RPM limit; use `none` to clear
        #[arg(long)]
        rpm_limit: Option<String>,
        /// TPM limit; use `none` to clear
        #[arg(long)]
        tpm_limit: Option<String>,
        /// Concurrency limit; use `none` to clear
        #[arg(long)]
        concurrency_limit: Option<String>,
        /// Daily cost budget in currency units
        #[arg(long)]
        daily_budget: Option<f64>,
        /// Monthly cost budget in currency units
        #[arg(long)]
        monthly_budget: Option<f64>,
        /// Remove daily and monthly budgets
        #[arg(long)]
        clear_budget: bool,
        /// Expiry timestamp in RFC3339 form
        #[arg(long)]
        expires_at: Option<String>,
        /// Remove the expiry timestamp
        #[arg(long)]
        clear_expires_at: bool,
        #[arg(long)]
        enabled: Option<bool>,
        #[arg(long)]
        max_tokens: Option<String>,
        #[arg(long)]
        temperature_min: Option<String>,
        #[arg(long)]
        temperature_max: Option<String>,
        #[arg(long)]
        top_p_min: Option<String>,
        #[arg(long)]
        top_p_max: Option<String>,
    },
    /// Revoke an API key by id or prefix
    Revoke { id_or_prefix: String },
}

#[derive(Debug, Subcommand)]
enum UsageCommand {
    /// Show total requests, tokens and cost
    Summary,
    /// Show usage broken down by model and by API key
    Breakdown,
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    match run(cli).await {
        Ok(code) => std::process::exit(code),
        Err(err) => {
            eprintln!("Error: {err:#}");
            std::process::exit(1);
        }
    }
}

async fn run(cli: Cli) -> Result<i32> {
    let Cli {
        data_dir,
        config,
        json,
        command,
    } = cli;
    if matches!(&command, Command::Version) {
        return cmd_version(json);
    }
    let loaded = openresponsor_config::load(data_dir.as_deref(), config.as_deref())?;

    match command {
        Command::About => cmd_about(loaded, json),
        Command::Init => cmd_init(loaded, json).await,
        Command::Doctor => cmd_doctor(loaded, json).await,
        Command::UpgradeCheck => cmd_upgrade_check(loaded, json).await,
        Command::Serve {
            retention_cleanup_enabled,
            retention_cleanup_interval_secs,
            retention_cleanup_on_start,
            retention_days,
        } => {
            cmd_serve(
                loaded,
                retention_cleanup_enabled,
                retention_cleanup_interval_secs,
                retention_cleanup_on_start,
                retention_days,
            )
            .await
        }
        Command::Provider { command } => cmd_provider(loaded, command, json).await,
        Command::Model { command } => cmd_model(loaded, command, json).await,
        Command::Deployment { command } => cmd_deployment(loaded, command, json).await,
        Command::Tool { command } => cmd_tool(loaded, command, json).await,
        Command::ToolRun { command } => cmd_tool_run(loaded, command, json).await,
        Command::VirtualModel { command } => cmd_virtual_model(loaded, command, json).await,
        Command::Key { command } => cmd_key(loaded, command, json).await,
        Command::Usage { command } => cmd_usage(loaded, command, json).await,
        Command::Export {
            include_secrets,
            output,
        } => cmd_export(loaded, include_secrets, output, json).await,
        Command::Import { file } => cmd_import(loaded, file, json).await,
        Command::Logs {
            limit,
            offset,
            api_key_id,
            model,
            status,
            since,
        } => {
            cmd_logs(
                loaded,
                LogsArgs {
                    limit,
                    offset,
                    api_key_id,
                    model,
                    status,
                    since,
                },
                json,
            )
            .await
        }
        Command::Audit { limit, offset } => cmd_audit(loaded, limit, offset, json).await,
        Command::Prune { days } => cmd_prune(loaded, days, json).await,
        Command::Version => unreachable!("version is handled before configuration loading"),
    }
}

struct LogsArgs {
    limit: i64,
    offset: i64,
    api_key_id: Option<String>,
    model: Option<String>,
    status: Option<i32>,
    since: Option<String>,
}

fn about_value(loaded: &LoadedConfig) -> serde_json::Value {
    json!({
        "name": "OpenResponsor",
        "version": openresponsor_core::VERSION,
        "build": {
            "profile": openresponsor_core::BUILD_PROFILE,
            "commit": openresponsor_core::BUILD_COMMIT,
            "timestamp": openresponsor_core::BUILD_TIMESTAMP,
        },
        "data_dir": loaded.data_dir.to_string_lossy(),
        "config_path": loaded.config_path.to_string_lossy(),
        "config_exists": loaded.config_exists,
        "path_resolution": {
            "data_dir": "--data-dir > OPENRESPONSOR_DATA_DIR > config.data.dir > platform default",
            "config": "--config > <data-dir>/config.toml",
        },
        "master_key_source": loaded.config.security.master_key_source.as_str(),
    })
}

fn cmd_about(loaded: LoadedConfig, json_output: bool) -> Result<i32> {
    let details = about_value(&loaded);
    if json_output {
        print_json(&details)?;
    } else {
        println!("OpenResponsor {}", openresponsor_core::VERSION);
        println!(
            "  build:       {}",
            details["build"]["profile"].as_str().unwrap_or("unknown")
        );
        println!(
            "  commit:      {}",
            details["build"]["commit"].as_str().unwrap_or("not set")
        );
        println!(
            "  built:       {}",
            details["build"]["timestamp"].as_str().unwrap_or("not set")
        );
        println!("  data dir:    {}", loaded.data_dir.display());
        println!(
            "  config:      {} ({})",
            loaded.config_path.display(),
            if loaded.config_exists {
                "loaded"
            } else {
                "not found; defaults apply"
            }
        );
        println!(
            "  master key:  {}",
            loaded.config.security.master_key_source.as_str()
        );
        println!("  path source: --data-dir > OPENRESPONSOR_DATA_DIR > config.data.dir > platform default");
    }
    Ok(0)
}

fn cmd_version(json_output: bool) -> Result<i32> {
    if json_output {
        print_json(&json!({
            "name": "OpenResponsor",
            "version": openresponsor_core::VERSION,
        }))?;
    } else {
        println!("OpenResponsor {}", openresponsor_core::VERSION);
    }
    Ok(0)
}

async fn cmd_init(loaded: LoadedConfig, json: bool) -> Result<i32> {
    let outcome = openresponsor_app::init(loaded).await?;
    if json {
        print_json(&json!({
            "data_dir": outcome.data_dir.to_string_lossy(),
            "config_path": outcome.config_path.to_string_lossy(),
            "config_created": outcome.config_created,
            "database_path": outcome.database_path.to_string_lossy(),
            "master_key": outcome.master_key_location.describe(),
            "admin_token": outcome.admin_token,
        }))?;
    } else {
        println!("OpenResponsor initialized.");
        println!("  data dir:   {}", outcome.data_dir.display());
        println!(
            "  config:     {} ({})",
            outcome.config_path.display(),
            if outcome.config_created {
                "created"
            } else {
                "existing"
            }
        );
        println!("  database:   {}", outcome.database_path.display());
        println!("  master key: {}", outcome.master_key_location.describe());
        if let Some(token) = &outcome.admin_token {
            println!("  admin token: {token}");
            println!("  (the admin token is shown once; store it securely)");
        } else {
            println!("  admin token: already configured (unchanged)");
        }
    }
    Ok(0)
}

async fn cmd_doctor(loaded: LoadedConfig, json: bool) -> Result<i32> {
    let report = openresponsor_app::doctor(&loaded).await;
    let all_ok = report.all_ok();
    if json {
        let checks: Vec<_> = report
            .checks
            .iter()
            .map(|check| {
                json!({
                    "name": check.name,
                    "ok": check.ok,
                    "detail": check.detail,
                })
            })
            .collect();
        print_json(&json!({ "ok": all_ok, "checks": checks }))?;
    } else {
        for check in &report.checks {
            println!(
                "[{}] {}: {}",
                if check.ok { "OK" } else { "FAIL" },
                check.name,
                check.detail
            );
        }
    }
    Ok(if all_ok { 0 } else { 1 })
}

async fn cmd_upgrade_check(loaded: LoadedConfig, json: bool) -> Result<i32> {
    let report = openresponsor_app::doctor(&loaded).await;
    let all_ok = report.all_ok();
    if json {
        let checks: Vec<_> = report
            .checks
            .iter()
            .map(|check| {
                json!({
                    "name": check.name,
                    "ok": check.ok,
                    "detail": check.detail,
                })
            })
            .collect();
        print_json(&json!({
            "command": "upgrade-check",
            "version": openresponsor_core::VERSION,
            "data_dir": loaded.data_dir.to_string_lossy(),
            "config_path": loaded.config_path.to_string_lossy(),
            "compatible": all_ok,
            "checks": checks,
            "next": if all_ok {
                "safe to start this binary after reviewing the backup"
            } else {
                "resolve failed checks before starting or importing data"
            },
        }))?;
    } else {
        println!(
            "OpenResponsor upgrade check for {}",
            loaded.data_dir.display()
        );
        for check in &report.checks {
            println!(
                "[{}] {}: {}",
                if check.ok { "OK" } else { "FAIL" },
                check.name,
                check.detail
            );
        }
        println!(
            "{}",
            if all_ok {
                "Upgrade check passed. Keep the backup and start the new binary."
            } else {
                "Upgrade check failed. Resolve the checks before starting or importing data."
            }
        );
    }
    Ok(if all_ok { 0 } else { 1 })
}

async fn cmd_serve(
    mut loaded: LoadedConfig,
    retention_cleanup_enabled: bool,
    retention_cleanup_interval_secs: Option<u64>,
    retention_cleanup_on_start: bool,
    retention_days: Option<u32>,
) -> Result<i32> {
    if retention_cleanup_enabled {
        loaded.config.logging.retention_cleanup_enabled = true;
    }
    if let Some(interval_secs) = retention_cleanup_interval_secs {
        loaded.config.logging.retention_cleanup_interval_secs = interval_secs;
    }
    if retention_cleanup_on_start {
        loaded.config.logging.retention_cleanup_on_start = true;
    }
    if let Some(days) = retention_days {
        loaded.config.logging.retention_days = days;
    }
    loaded.config.validate()?;
    init_tracing(&loaded.config.logging.level, loaded.config.logging.format);
    let mut app = App::open(loaded.clone()).await?;
    let vault = app.take_vault().map_err(|err| anyhow!("{err}"))?;
    let state = openresponsor_gateway::GatewayState::new(
        loaded.config.clone(),
        app.store.clone(),
        std::sync::Arc::new(vault),
    )?;
    let addr = loaded.config.server.listen_addr()?;
    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("failed to bind {addr}"))?;
    let local = listener.local_addr()?;
    println!("OpenResponsor listening on http://{local}");
    if !local.ip().is_loopback() {
        tracing::warn!(
            "listening on a non-loopback address; protect the proxy with TLS/reverse proxy and API keys"
        );
    }
    openresponsor_gateway::serve(listener, state, shutdown_signal()).await?;
    println!("OpenResponsor stopped.");
    Ok(0)
}

async fn cmd_provider(loaded: LoadedConfig, command: ProviderCommand, json: bool) -> Result<i32> {
    let app = App::open(loaded).await?;
    match command {
        ProviderCommand::Add {
            name,
            kind,
            base_url,
            display_name,
            auth_type,
            auth_header,
            api_version,
            azure_resource,
            headers,
            api_key,
            api_key_env,
            credential_label,
            credential_priority,
        } => {
            let auth_type = auth_type.unwrap_or_else(|| default_auth_type(kind));
            if auth_header.is_some() && auth_type != AuthType::Header {
                bail!("--auth-header requires --auth-type header");
            }
            let auth_header = if auth_type == AuthType::Header {
                Some(auth_header.unwrap_or_else(|| {
                    if kind == ProviderKind::AzureOpenAi {
                        "api-key".to_string()
                    } else if kind == ProviderKind::Gemini {
                        "x-goog-api-key".to_string()
                    } else {
                        "x-api-key".to_string()
                    }
                }))
            } else {
                auth_header
            };
            let mut parsed_headers = BTreeMap::new();
            for raw in headers {
                let Some((key, value)) = raw.split_once('=') else {
                    bail!("--header expects NAME=VALUE, got '{raw}'");
                };
                if key.trim().is_empty() {
                    bail!("--header name must not be empty");
                }
                parsed_headers.insert(key.trim().to_string(), value.trim().to_string());
            }
            let secret = resolve_secret(api_key, api_key_env)?;
            let secret_input = secret.map(|secret| SecretInput {
                label: credential_label.clone(),
                secret,
                priority: credential_priority,
            });
            let has_secret = secret_input.is_some();
            let provider = app
                .add_provider(
                    AddProviderInput {
                        name,
                        kind,
                        display_name,
                        base_url,
                        auth_type,
                        auth_header,
                        headers: parsed_headers,
                        api_version,
                        azure_resource,
                    },
                    secret_input,
                )
                .await?;
            if json {
                print_json(&provider)?;
            } else {
                println!(
                    "Provider '{}' created (id {}, kind {}, auth {}).",
                    provider.name, provider.id, provider.kind, provider.auth_type
                );
                if has_secret {
                    println!("Credential '{}' stored encrypted.", credential_label);
                }
            }
        }
        ProviderCommand::CredentialAdd {
            provider,
            label,
            api_key,
            api_key_env,
            priority,
        } => {
            let provider = app.get_provider(&provider).await?;
            let secret = resolve_secret(api_key, api_key_env)?
                .ok_or_else(|| anyhow!("provide --api-key or --api-key-env"))?;
            let credential = app
                .add_credential(&provider, &label, &secret, priority)
                .await?;
            if json {
                print_json(&json!({
                    "id": credential.id,
                    "provider_id": credential.provider_id,
                    "label": credential.label,
                    "priority": credential.priority,
                }))?;
            } else {
                println!(
                    "Credential '{}' added to provider '{}' (id {}, priority {}).",
                    credential.label, provider.name, credential.id, credential.priority
                );
            }
        }
        ProviderCommand::List => {
            let providers = app.list_providers().await?;
            if json {
                print_json(&providers)?;
            } else if providers.is_empty() {
                println!("No providers configured.");
            } else {
                println!(
                    "{:<26} {:<14} {:<16} {:<34} ENABLED",
                    "NAME", "KIND", "AUTH", "BASE URL"
                );
                for provider in providers {
                    println!(
                        "{:<26} {:<14} {:<16} {:<34} {}",
                        provider.name,
                        provider.kind.as_str(),
                        provider.auth_type.as_str(),
                        provider.base_url,
                        provider.enabled
                    );
                }
            }
        }
        ProviderCommand::Test { name } => {
            let models = app.test_provider(&name).await?;
            if json {
                print_json(&json!({ "provider": name, "ok": true, "models": models }))?;
            } else {
                println!(
                    "OK: provider '{}' returned {} model(s).",
                    name,
                    models.len()
                );
                for model in &models {
                    println!("  - {model}");
                }
            }
        }
        ProviderCommand::Remove { name } => {
            app.remove_provider(&name).await?;
            if json {
                print_json(&json!({ "removed": name }))?;
            } else {
                println!("Removed provider '{name}'.");
            }
        }
    }
    Ok(0)
}

async fn cmd_model(loaded: LoadedConfig, command: ModelCommand, json: bool) -> Result<i32> {
    let app = App::open(loaded).await?;
    match command {
        ModelCommand::Sync { provider } => {
            let results = app.sync_models(provider.as_deref()).await?;
            let had_error = results.iter().any(|result| result.error.is_some());
            if json {
                let items: Vec<_> = results
                    .iter()
                    .map(|result| {
                        json!({
                            "provider": result.provider,
                            "discovered": result.discovered,
                            "stored": result.stored,
                            "error": result.error,
                        })
                    })
                    .collect();
                print_json(&json!({ "results": items, "ok": !had_error }))?;
            } else if results.is_empty() {
                println!("No providers configured.");
            } else {
                for result in &results {
                    match &result.error {
                        Some(error) => println!(
                            "Provider '{}': discovered {}, stored {} — ERROR: {}",
                            result.provider, result.discovered, result.stored, error
                        ),
                        None => println!(
                            "Provider '{}': discovered {}, stored {}.",
                            result.provider, result.discovered, result.stored
                        ),
                    }
                }
            }
            Ok(if had_error { 1 } else { 0 })
        }
        ModelCommand::Catalog { command } => match command {
            ModelCatalogCommand::Apply { provider } => {
                let result = app.apply_model_catalog(provider.as_deref()).await?;
                if json {
                    print_json(&result)?;
                } else {
                    println!(
                        "Catalog {}: scanned {}, matched {}, updated {}, skipped manual {}, unknown {}.",
                        result.catalog_version,
                        result.scanned,
                        result.matched,
                        result.updated,
                        result.skipped_manual,
                        result.unknown
                    );
                }
                Ok(0)
            }
            ModelCatalogCommand::Probe { provider } => {
                let results = app.probe_model_catalog(provider.as_deref()).await?;
                if json {
                    print_json(&json!({
                        "catalog_version": openresponsor_core::MODEL_CATALOG_VERSION,
                        "results": results,
                    }))?;
                } else if results.is_empty() {
                    println!("No providers configured.");
                } else {
                    for result in results {
                        println!("Provider '{}' ({})", result.provider, result.provider_kind);
                        for model in result.models {
                            match model.preset_id {
                                Some(preset) => println!(
                                    "  - {}: {} ({})",
                                    model.upstream_model_id,
                                    preset,
                                    model.family.unwrap_or_else(|| "known".to_string())
                                ),
                                None => println!(
                                    "  - {}: unknown (no built-in preset)",
                                    model.upstream_model_id
                                ),
                            }
                        }
                    }
                }
                Ok(0)
            }
        },
        ModelCommand::List { provider } => {
            let models = app.list_models(provider.as_deref()).await?;
            if json {
                print_json(&models)?;
            } else if models.is_empty() {
                println!("No models in the catalog. Run `openresponsor model sync` first.");
            } else {
                print_models_table(&models);
            }
            Ok(0)
        }
        ModelCommand::Add {
            provider,
            upstream_id,
            display_name,
            context_window,
            max_output_tokens,
            input_price,
            output_price,
            cached_input_price,
            currency,
        } => {
            let model = app
                .add_model(AddModelInput {
                    provider_name: provider,
                    upstream_model_id: upstream_id,
                    display_name,
                    context_window,
                    max_output_tokens,
                    input_price_per_million: input_price,
                    output_price_per_million: output_price,
                    cached_input_price_per_million: cached_input_price,
                    currency: Some(currency),
                })
                .await?;
            if json {
                print_json(&model)?;
            } else {
                println!(
                    "Model '{}' added (source {}, enabled {}).",
                    model.id,
                    model.source.as_str(),
                    model.enabled
                );
            }
            Ok(0)
        }
        ModelCommand::Update {
            id,
            display_name,
            enabled,
            tools,
            vision,
            streaming,
            images,
            image_edit,
            image_variation,
            audio,
            context_window,
            max_output_tokens,
            input_price,
            output_price,
            cached_input_price,
            currency,
        } => {
            let model = app
                .update_model(UpdateModelInput {
                    model_id: id,
                    display_name,
                    enabled,
                    tools,
                    vision,
                    streaming,
                    images,
                    image_edit,
                    image_variation,
                    audio,
                    context_window,
                    max_output_tokens,
                    input_price_per_million: input_price,
                    output_price_per_million: output_price,
                    cached_input_price_per_million: cached_input_price,
                    currency,
                })
                .await?;
            if json {
                print_json(&model)?;
            } else {
                println!(
                    "Model '{}' updated (tools={}, vision={}, streaming={}, images={}, image_edit={}, image_variation={}, audio={}, enabled={}).",
                    model.id,
                    model.capabilities.tools,
                    model.capabilities.vision,
                    model.capabilities.streaming,
                    model.capabilities.images,
                    model.capabilities.image_edit,
                    model.capabilities.image_variation,
                    model.capabilities.audio,
                    model.enabled
                );
            }
            Ok(0)
        }
    }
}

async fn cmd_deployment(
    loaded: LoadedConfig,
    command: DeploymentCommand,
    json: bool,
) -> Result<i32> {
    let app = App::open(loaded).await?;
    let app_ref = &app;
    let ensure_provider = move |provider: &str| {
        let provider = provider.to_owned();
        async move {
            let provider = app_ref.get_provider(&provider).await?;
            if provider.kind != ProviderKind::AzureOpenAi {
                bail!("deployment management only supports azure_openai providers");
            }
            Ok::<_, anyhow::Error>(provider)
        }
    };
    match command {
        DeploymentCommand::List { provider } => {
            ensure_provider(&provider).await?;
            let models = app.list_models(Some(&provider)).await?;
            if json {
                print_json(&json!({
                    "provider": provider,
                    "discovery_supported": false,
                    "data": models,
                }))?;
            } else if models.is_empty() {
                println!("No Azure deployments configured for provider '{provider}'.");
            } else {
                println!("{:<34} {:<28} ENABLED", "DEPLOYMENT", "MODEL ID");
                for model in models {
                    println!(
                        "{:<34} {:<28} {}",
                        model.upstream_model_id, model.id, model.enabled
                    );
                }
            }
        }
        DeploymentCommand::Add {
            provider,
            deployment,
            display_name,
            context_window,
            max_output_tokens,
        } => {
            ensure_provider(&provider).await?;
            let model = app
                .add_model(AddModelInput {
                    provider_name: provider.clone(),
                    upstream_model_id: deployment,
                    display_name,
                    context_window,
                    max_output_tokens,
                    input_price_per_million: None,
                    output_price_per_million: None,
                    cached_input_price_per_million: None,
                    currency: None,
                })
                .await?;
            if json {
                print_json(&model)?;
            } else {
                println!(
                    "Azure deployment '{}' added as model '{}'.",
                    model.upstream_model_id, model.id
                );
            }
        }
        DeploymentCommand::Update {
            provider,
            deployment,
            display_name,
            enabled,
            context_window,
            max_output_tokens,
        } => {
            ensure_provider(&provider).await?;
            let model = app
                .update_model(UpdateModelInput {
                    model_id: format!("{provider}/{deployment}"),
                    display_name,
                    enabled,
                    tools: None,
                    vision: None,
                    streaming: None,
                    images: None,
                    image_edit: None,
                    image_variation: None,
                    audio: None,
                    context_window,
                    max_output_tokens,
                    input_price_per_million: None,
                    output_price_per_million: None,
                    cached_input_price_per_million: None,
                    currency: None,
                })
                .await?;
            if json {
                print_json(&model)?;
            } else {
                println!("Azure deployment '{}' updated.", model.upstream_model_id);
            }
        }
        DeploymentCommand::Remove {
            provider,
            deployment,
        } => {
            ensure_provider(&provider).await?;
            app.remove_model(&format!("{provider}/{deployment}"))
                .await?;
            if json {
                print_json(&json!({"provider": provider, "removed": deployment}))?;
            } else {
                println!("Azure deployment '{deployment}' removed.");
            }
        }
    }
    Ok(0)
}

async fn cmd_tool(loaded: LoadedConfig, command: ToolCommand, json: bool) -> Result<i32> {
    let app = App::open(loaded).await?;
    match command {
        ToolCommand::List => {
            let tools = app.list_tools().await?;
            if json {
                let data: Vec<_> = tools
                    .iter()
                    .map(|tool| {
                        json!({
                            "id": tool.id,
                            "name": tool.name,
                            "description": tool.description,
                            "parameters": tool.parameters,
                            "enabled": tool.enabled,
                            "callback_configured": tool.callback_token_hash.is_some(),
                            "created_at": tool.created_at,
                            "updated_at": tool.updated_at,
                        })
                    })
                    .collect();
                print_json(&json!({ "data": data }))?;
            } else if tools.is_empty() {
                println!("No registered tools.");
            } else {
                println!("{:<28} {:<10} CALLBACK", "NAME", "ENABLED");
                for tool in tools {
                    println!(
                        "{:<28} {:<10} {}",
                        tool.name,
                        tool.enabled,
                        tool.callback_token_hash.is_some()
                    );
                }
            }
        }
        ToolCommand::Add {
            name,
            description,
            parameters,
            callback_token,
            callback_token_env,
        } => {
            let parameters: serde_json::Value = serde_json::from_str(&parameters)
                .context("--parameters must contain a valid JSON Schema object")?;
            let callback_token = resolve_secret(callback_token, callback_token_env)?;
            let tool = app
                .register_tool(RegisterToolInput {
                    name,
                    description,
                    parameters,
                    callback_token,
                })
                .await?;
            if json {
                print_json(&json!({
                    "id": tool.id,
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.parameters,
                    "enabled": tool.enabled,
                    "callback_configured": tool.callback_token_hash.is_some(),
                }))?;
            } else {
                println!("Registered tool '{}'.", tool.name);
            }
        }
        ToolCommand::Remove { name } => {
            app.remove_tool(&name).await?;
            if json {
                print_json(&json!({"removed": name}))?;
            } else {
                println!("Removed registered tool '{name}'.");
            }
        }
    }
    Ok(0)
}

async fn cmd_tool_run(loaded: LoadedConfig, command: ToolRunCommand, json: bool) -> Result<i32> {
    let app = App::open(loaded).await?;
    match command {
        ToolRunCommand::List {
            response_id,
            status,
            limit,
            offset,
        } => {
            let status = status
                .as_deref()
                .map(str::parse::<ToolRunStatus>)
                .transpose()
                .map_err(|err| anyhow!(err))?;
            let runs = app
                .list_tool_runs(
                    response_id.as_deref(),
                    status,
                    limit.clamp(1, 200),
                    offset.max(0),
                )
                .await?;
            if json {
                print_json(&json!({ "data": runs }))?;
            } else if runs.is_empty() {
                println!("No tool approval runs.");
            } else {
                println!("{:<36} {:<18} {:<20} STATUS", "ID", "TOOL", "CALL");
                for run in runs {
                    println!(
                        "{:<36} {:<18} {:<20} {}",
                        run.id, run.tool_name, run.call_id, run.status
                    );
                }
            }
        }
        ToolRunCommand::Approve { id } => {
            if !app.store.approve_tool_run(&id).await? {
                bail!("tool run '{id}' is not pending, expired, or missing");
            }
            let run = app
                .store
                .get_tool_run(&id)
                .await?
                .ok_or_else(|| anyhow!("tool run '{id}' not found"))?;
            if json {
                print_json(&run)?;
            } else {
                println!("Approved tool run '{}'.", run.id);
            }
        }
        ToolRunCommand::Reject { id, reason } => {
            if !app.store.reject_tool_run(&id, reason.as_deref()).await? {
                bail!("tool run '{id}' is not pending/approved, expired, or missing");
            }
            let run = app
                .store
                .get_tool_run(&id)
                .await?
                .ok_or_else(|| anyhow!("tool run '{id}' not found"))?;
            if json {
                print_json(&run)?;
            } else {
                println!("Rejected tool run '{}'.", run.id);
            }
        }
        ToolRunCommand::Output { id, output } => {
            let output: serde_json::Value =
                serde_json::from_str(&output).context("tool output must be valid JSON")?;
            if !app.store.submit_tool_run_output(&id, &output).await? {
                bail!("tool run '{id}' is not approved, expired, or missing");
            }
            let run = app
                .store
                .get_tool_run(&id)
                .await?
                .ok_or_else(|| anyhow!("tool run '{id}' not found"))?;
            if json {
                print_json(&run)?;
            } else {
                println!("Submitted output for tool run '{}'.", run.id);
            }
        }
    }
    Ok(0)
}

async fn cmd_virtual_model(
    loaded: LoadedConfig,
    command: VirtualModelCommand,
    json: bool,
) -> Result<i32> {
    let app = App::open(loaded).await?;
    match command {
        VirtualModelCommand::Add {
            name,
            display_name,
            description,
            strategy,
            min_context_window,
            provider_allow,
            provider_deny,
            max_tokens,
            temperature_min,
            temperature_max,
            top_p_min,
            top_p_max,
        } => {
            let strategy = strategy
                .parse::<RoutingStrategy>()
                .map_err(|err| anyhow!("invalid strategy: {err}"))?;
            let virtual_model = app
                .add_virtual_model(AddVirtualModelInput {
                    name,
                    display_name,
                    description,
                    strategy,
                    constraints: RoutingConstraints {
                        min_context_window,
                        provider_allow: (!provider_allow.is_empty()).then_some(provider_allow),
                        provider_deny,
                    },
                    parameter_policy: ParameterPolicy {
                        max_tokens,
                        temperature_min,
                        temperature_max,
                        top_p_min,
                        top_p_max,
                    },
                })
                .await?;
            if json {
                print_json(&virtual_model)?;
            } else {
                println!(
                    "Virtual model '{}' created (strategy {}, enabled {}).",
                    virtual_model.id, virtual_model.strategy, virtual_model.enabled
                );
            }
        }
        VirtualModelCommand::Update {
            name,
            display_name,
            description,
            strategy,
            enabled,
            min_context_window,
            provider_allow,
            provider_deny,
            max_tokens,
            temperature_min,
            temperature_max,
            top_p_min,
            top_p_max,
        } => {
            let strategy = strategy
                .map(|value| {
                    value
                        .parse::<RoutingStrategy>()
                        .map_err(|err| anyhow!("invalid strategy: {err}"))
                })
                .transpose()?;
            let constraints = (min_context_window.is_some()
                || provider_allow.is_some()
                || provider_deny.is_some())
            .then(|| RoutingConstraints {
                min_context_window,
                provider_allow,
                provider_deny: provider_deny.unwrap_or_default(),
            });
            let parameter_policy = (max_tokens.is_some()
                || temperature_min.is_some()
                || temperature_max.is_some()
                || top_p_min.is_some()
                || top_p_max.is_some())
            .then_some(ParameterPolicy {
                max_tokens,
                temperature_min,
                temperature_max,
                top_p_min,
                top_p_max,
            });
            let virtual_model = app
                .update_virtual_model(UpdateVirtualModelInput {
                    name,
                    display_name,
                    description,
                    strategy,
                    enabled,
                    constraints,
                    parameter_policy,
                })
                .await?;
            if json {
                print_json(&virtual_model)?;
            } else {
                println!(
                    "Virtual model '{}' updated (strategy {}, enabled {}).",
                    virtual_model.id, virtual_model.strategy, virtual_model.enabled
                );
                println!(
                    "Constraints: {}",
                    format_routing_constraints(&virtual_model.constraints)
                );
            }
        }
        VirtualModelCommand::List => {
            let models = app.list_virtual_models().await?;
            if json {
                print_json(&models)?;
            } else if models.is_empty() {
                println!("No virtual models configured.");
            } else {
                println!(
                    "{:<24} {:<14} {:<8} DISPLAY NAME",
                    "NAME", "STRATEGY", "ENABLED"
                );
                for model in models {
                    println!(
                        "{:<24} {:<14} {:<8} {}",
                        model.id,
                        model.strategy.as_str(),
                        model.enabled,
                        model.display_name.as_deref().unwrap_or("-")
                    );
                    println!(
                        "  constraints: {}",
                        format_routing_constraints(&model.constraints)
                    );
                }
            }
        }
        VirtualModelCommand::Remove { name } => {
            app.remove_virtual_model(&name).await?;
            if json {
                print_json(&json!({ "removed": name }))?;
            } else {
                println!("Removed virtual model '{name}'.");
            }
        }
        VirtualModelCommand::TargetAdd {
            virtual_model,
            model,
            priority,
            weight,
            min_context_window,
            provider_allow,
            provider_deny,
            match_user,
            max_tokens_min,
            max_tokens_max,
            temperature_min,
            temperature_max,
            top_p_min,
            top_p_max,
            context_window_min,
            context_window_max,
        } => {
            let target = app
                .add_route_target(AddRouteTargetInput {
                    virtual_model,
                    model_id: model,
                    priority,
                    weight,
                    constraints: RoutingConstraints {
                        min_context_window,
                        provider_allow: (!provider_allow.is_empty()).then_some(provider_allow),
                        provider_deny,
                    },
                    conditions: RouteTargetConditions {
                        user: match_user,
                        max_tokens_min,
                        max_tokens_max,
                        temperature_min,
                        temperature_max,
                        top_p_min,
                        top_p_max,
                        context_window_min,
                        context_window_max,
                    },
                })
                .await?;
            if json {
                print_json(&target)?;
            } else {
                println!(
                    "Target '{}' added to virtual model '{}' (id {}, priority {}, weight {}).",
                    target.model_id,
                    target.virtual_model_id,
                    target.id,
                    target.priority,
                    target.weight
                );
                println!(
                    "Conditions: {}",
                    format_route_target_conditions(&target.conditions)
                );
            }
        }
        VirtualModelCommand::Targets { virtual_model } => {
            let targets = app.list_route_targets(&virtual_model).await?;
            if json {
                print_json(&targets)?;
            } else if targets.is_empty() {
                println!("Virtual model '{virtual_model}' has no route targets.");
            } else {
                print_route_targets_table(&targets);
            }
        }
        VirtualModelCommand::TargetRemove {
            virtual_model,
            model,
        } => {
            app.remove_route_target(&virtual_model, &model).await?;
            if json {
                print_json(&json!({ "removed": model, "virtual_model": virtual_model }))?;
            } else {
                println!("Removed target '{model}' from virtual model '{virtual_model}'.");
            }
        }
        VirtualModelCommand::TargetUpdate {
            id,
            priority,
            weight,
            enabled,
            min_context_window,
            provider_allow,
            provider_deny,
            match_user,
            max_tokens_min,
            max_tokens_max,
            temperature_min,
            temperature_max,
            top_p_min,
            top_p_max,
            context_window_min,
            context_window_max,
            clear_conditions,
        } => {
            let constraints = (min_context_window.is_some()
                || provider_allow.is_some()
                || provider_deny.is_some())
            .then(|| RoutingConstraints {
                min_context_window,
                provider_allow,
                provider_deny: provider_deny.unwrap_or_default(),
            });
            let conditions = (clear_conditions
                || match_user.is_some()
                || max_tokens_min.is_some()
                || max_tokens_max.is_some()
                || temperature_min.is_some()
                || temperature_max.is_some()
                || top_p_min.is_some()
                || top_p_max.is_some()
                || context_window_min.is_some()
                || context_window_max.is_some())
            .then_some(RouteTargetConditions {
                user: match_user,
                max_tokens_min,
                max_tokens_max,
                temperature_min,
                temperature_max,
                top_p_min,
                top_p_max,
                context_window_min,
                context_window_max,
            });
            let target = app
                .update_route_target(&id, priority, weight, enabled, constraints, conditions)
                .await?;
            if json {
                print_json(&target)?;
            } else {
                println!(
                    "Route target '{}' updated (priority {}, weight {}, enabled {}).",
                    target.id, target.priority, target.weight, target.enabled
                );
                println!(
                    "Constraints: {}",
                    format_routing_constraints(&target.constraints)
                );
                println!(
                    "Conditions: {}",
                    format_route_target_conditions(&target.conditions)
                );
            }
        }
    }
    Ok(0)
}

async fn cmd_key(loaded: LoadedConfig, command: KeyCommand, json: bool) -> Result<i32> {
    let app = App::open(loaded).await?;
    match command {
        KeyCommand::Create {
            name,
            allowed_models,
            rpm_limit,
            tpm_limit,
            concurrency_limit,
            daily_budget,
            monthly_budget,
            expires_at,
            scopes,
            max_tokens,
            temperature_min,
            temperature_max,
            top_p_min,
            top_p_max,
        } => {
            let budget = Budget {
                daily_cost_micros: daily_budget
                    .map(|amount| parse_budget_micros(amount, "--daily-budget"))
                    .transpose()?,
                monthly_cost_micros: monthly_budget
                    .map(|amount| parse_budget_micros(amount, "--monthly-budget"))
                    .transpose()?,
            };
            let expires_at = parse_expires_at(expires_at)?;
            let created = app
                .create_key(CreateKeyInput {
                    name,
                    allowed_models: if allowed_models.is_empty() {
                        None
                    } else {
                        Some(allowed_models)
                    },
                    rpm_limit,
                    tpm_limit,
                    concurrency_limit,
                    budget,
                    parameter_policy: ParameterPolicy {
                        max_tokens,
                        temperature_min,
                        temperature_max,
                        top_p_min,
                        top_p_max,
                    },
                    expires_at,
                    scopes: if scopes.is_empty() {
                        None
                    } else {
                        Some(scopes)
                    },
                })
                .await?;
            if json {
                print_json(&json!({
                    "id": created.api_key.id,
                    "name": created.api_key.name,
                    "prefix": created.api_key.key_prefix,
                    "allowed_models": created.api_key.allowed_models,
                    "scopes": created.api_key.scopes,
                    "budget": created.api_key.budget,
                    "expires_at": created.api_key.expires_at,
                    "api_key": created.plaintext,
                }))?;
            } else {
                println!(
                    "Created API key '{}' (id {}, prefix {}).",
                    created.api_key.name, created.api_key.id, created.api_key.key_prefix
                );
                println!("API key (shown once, store it now): {}", created.plaintext);
            }
        }
        KeyCommand::List => {
            let keys = app.list_keys().await?;
            if json {
                print_json(&keys)?;
            } else if keys.is_empty() {
                println!("No API keys configured.");
            } else {
                print_keys_table(&keys);
            }
        }
        KeyCommand::Update {
            id,
            name,
            allowed_models,
            clear_allowed_models,
            rpm_limit,
            tpm_limit,
            concurrency_limit,
            daily_budget,
            monthly_budget,
            clear_budget,
            expires_at,
            clear_expires_at,
            enabled,
            max_tokens,
            temperature_min,
            temperature_max,
            top_p_min,
            top_p_max,
        } => {
            let mut key = app.get_key(&id).await?;
            if let Some(name) = name {
                if name.trim().is_empty() {
                    bail!("--name must not be empty");
                }
                key.name = name.trim().to_string();
            }
            if clear_allowed_models {
                key.allowed_models = None;
            } else if !allowed_models.is_empty() {
                key.allowed_models = Some(allowed_models);
            }
            if let Some(value) = rpm_limit {
                key.rpm_limit = parse_limit_arg::<u32>(&value, "--rpm-limit")?;
            }
            if let Some(value) = tpm_limit {
                key.tpm_limit = parse_limit_arg::<u64>(&value, "--tpm-limit")?;
            }
            if let Some(value) = concurrency_limit {
                key.concurrency_limit = parse_limit_arg::<u32>(&value, "--concurrency-limit")?;
            }
            if clear_budget {
                key.budget = Budget::default();
            } else {
                if let Some(amount) = daily_budget {
                    key.budget.daily_cost_micros =
                        Some(parse_budget_micros(amount, "--daily-budget")?);
                }
                if let Some(amount) = monthly_budget {
                    key.budget.monthly_cost_micros =
                        Some(parse_budget_micros(amount, "--monthly-budget")?);
                }
            }
            if clear_expires_at {
                key.expires_at = None;
            } else if let Some(value) = expires_at {
                key.expires_at = parse_expires_at(Some(value))?;
            }
            if let Some(value) = enabled {
                key.enabled = value;
            }
            if let Some(value) = max_tokens {
                key.parameter_policy.max_tokens = parse_limit_arg::<u32>(&value, "--max-tokens")?;
            }
            if let Some(value) = temperature_min {
                key.parameter_policy.temperature_min =
                    parse_limit_arg::<f64>(&value, "--temperature-min")?;
            }
            if let Some(value) = temperature_max {
                key.parameter_policy.temperature_max =
                    parse_limit_arg::<f64>(&value, "--temperature-max")?;
            }
            if let Some(value) = top_p_min {
                key.parameter_policy.top_p_min = parse_limit_arg::<f64>(&value, "--top-p-min")?;
            }
            if let Some(value) = top_p_max {
                key.parameter_policy.top_p_max = parse_limit_arg::<f64>(&value, "--top-p-max")?;
            }
            let updated = app.update_key(&key).await?;
            if json {
                print_json(&updated)?;
            } else {
                println!("Updated API key '{}' ({}).", updated.name, updated.id);
            }
        }
        KeyCommand::Revoke { id_or_prefix } => {
            let key = app.revoke_key(&id_or_prefix).await?;
            if json {
                print_json(&json!({
                    "id": key.id,
                    "name": key.name,
                    "prefix": key.key_prefix,
                    "enabled": key.enabled,
                }))?;
            } else {
                println!("Revoked API key '{}' ({}).", key.name, key.id);
            }
        }
    }
    Ok(0)
}

async fn cmd_usage(loaded: LoadedConfig, command: UsageCommand, json: bool) -> Result<i32> {
    let app = App::open(loaded).await?;
    match command {
        UsageCommand::Summary => {
            let summary = app.usage_summary().await?;
            if json {
                print_json(&summary)?;
            } else {
                println!("Requests:          {}", summary.requests);
                println!("Input tokens:      {}", summary.input_tokens);
                println!("Output tokens:     {}", summary.output_tokens);
                println!(
                    "Cost:              {:.6} (currency units; excludes models without pricing)",
                    summary.cost_micros as f64 / 1_000_000.0
                );
                println!(
                    "Estimated usage:   {} request(s) without upstream usage",
                    summary.estimated_requests
                );
            }
        }
        UsageCommand::Breakdown => {
            let (by_model, by_api_key) = app.usage_breakdowns().await?;
            if json {
                print_json(&json!({ "by_model": by_model, "by_api_key": by_api_key }))?;
            } else {
                println!("By model:");
                print_usage_breakdown_table(&by_model);
                println!();
                println!("By API key:");
                print_usage_breakdown_table(&by_api_key);
            }
        }
    }
    Ok(0)
}

async fn cmd_export(
    loaded: LoadedConfig,
    include_secrets: bool,
    output: Option<PathBuf>,
    json: bool,
) -> Result<i32> {
    let app = App::open(loaded).await?;
    let bundle = app.export_control_plane(include_secrets).await?;
    let text = serde_json::to_string_pretty(&bundle)?;
    if let Some(path) = output {
        std::fs::write(&path, text)
            .with_context(|| format!("failed to write export file {}", path.display()))?;
        if json {
            print_json(&json!({
                "output": path.to_string_lossy(),
                "include_secrets": include_secrets,
            }))?;
        } else {
            println!(
                "Exported control-plane configuration to {} (include_secrets={include_secrets}).",
                path.display()
            );
            if include_secrets {
                println!(
                    "Warning: the export contains decrypted provider credentials; protect it."
                );
            }
        }
    } else {
        println!("{text}");
    }
    Ok(0)
}

async fn cmd_import(loaded: LoadedConfig, file: PathBuf, json: bool) -> Result<i32> {
    let text = std::fs::read_to_string(&file)
        .with_context(|| format!("failed to read import file {}", file.display()))?;
    let bundle: serde_json::Value = serde_json::from_str(&text)
        .with_context(|| format!("invalid JSON in import file {}", file.display()))?;
    let mut app = App::open(loaded).await?;
    let summary = app.import_control_plane(&bundle).await?;
    if json {
        print_json(&summary)?;
    } else {
        println!(
            "Import complete: {} provider(s), {} credential(s), {} model(s), {} virtual model(s), {} route target(s) created.",
            summary.providers_created,
            summary.credentials_created,
            summary.models_created,
            summary.virtual_models_created,
            summary.route_targets_created
        );
        println!(
            "Skipped: {} existing/incomplete entry(ies); {} credential(s) without secrets; {} error(s).",
            summary.skipped, summary.secrets_skipped, summary.errors.len()
        );
        for error in &summary.errors {
            println!("  error: {error}");
        }
    }
    Ok(0)
}

async fn cmd_logs(loaded: LoadedConfig, args: LogsArgs, json: bool) -> Result<i32> {
    let since = match args.since {
        Some(text) => Some(parse_rfc3339(&text, "--since")?),
        None => None,
    };
    let filter = RequestLogFilter {
        api_key_id: args.api_key_id,
        model: args.model,
        status: args.status,
        since,
        limit: args.limit.clamp(1, 500),
        offset: args.offset.max(0),
    };
    let app = App::open(loaded).await?;
    let logs = app.list_request_logs(&filter).await?;
    if json {
        print_json(&logs)?;
    } else if logs.is_empty() {
        println!("No request logs matched.");
    } else {
        print_logs_table(&logs);
    }
    Ok(0)
}

async fn cmd_audit(loaded: LoadedConfig, limit: i64, offset: i64, json: bool) -> Result<i32> {
    let limit = limit.clamp(1, 500);
    let offset = offset.max(0);
    let app = App::open(loaded).await?;
    let logs = app.list_audit_logs(limit, offset).await?;
    if json {
        print_json(&logs)?;
    } else if logs.is_empty() {
        println!("No audit log entries.");
    } else {
        print_audit_table(&logs);
    }
    Ok(0)
}

async fn cmd_prune(loaded: LoadedConfig, days: Option<u32>, json: bool) -> Result<i32> {
    let retention_days = days.unwrap_or(loaded.config.logging.retention_days);
    let app = App::open(loaded).await?;
    let stats = app.prune_observability(retention_days).await?;
    if json {
        print_json(&json!({
            "retention_days": retention_days,
            "request_logs_deleted": stats.request_logs_deleted,
            "usage_records_deleted": stats.usage_records_deleted,
            "response_states_deleted": stats.response_states_deleted,
        }))?;
    } else {
        println!(
            "Pruned records older than {retention_days} day(s): {} request log(s), {} usage record(s), {} response state(s).",
            stats.request_logs_deleted, stats.usage_records_deleted, stats.response_states_deleted
        );
    }
    Ok(0)
}

fn parse_budget_micros(amount: f64, flag: &str) -> Result<i64> {
    if !amount.is_finite() || amount < 0.0 {
        bail!("{flag} must be a non-negative finite number");
    }
    let micros = (amount * 1_000_000.0).round();
    if micros > i64::MAX as f64 {
        bail!("{flag} is too large");
    }
    Ok(micros as i64)
}

fn parse_limit_arg<T>(value: &str, flag: &str) -> Result<Option<T>>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    let trimmed = value.trim();
    if trimmed.eq_ignore_ascii_case("none")
        || trimmed.eq_ignore_ascii_case("null")
        || trimmed.eq_ignore_ascii_case("clear")
    {
        return Ok(None);
    }
    trimmed
        .parse::<T>()
        .map(Some)
        .map_err(|err| anyhow!("invalid {flag}: {err}"))
}

fn parse_rfc3339(text: &str, flag: &str) -> Result<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(text.trim())
        .map(|parsed| parsed.with_timezone(&chrono::Utc))
        .map_err(|err| anyhow!("invalid {flag} (expected RFC3339): {err}"))
}

fn parse_expires_at(value: Option<String>) -> Result<Option<chrono::DateTime<chrono::Utc>>> {
    value
        .map(|text| parse_rfc3339(&text, "--expires-at"))
        .transpose()
}

fn print_usage_breakdown_table(rows: &[UsageBreakdownRow]) {
    if rows.is_empty() {
        println!("  (no usage recorded)");
        return;
    }
    println!(
        "{:<36} {:>9} {:>12} {:>12} {:>14}",
        "KEY", "REQUESTS", "INPUT", "OUTPUT", "COST"
    );
    for row in rows {
        println!(
            "{:<36} {:>9} {:>12} {:>12} {:>14.6}",
            row.key.as_deref().unwrap_or("-"),
            row.requests,
            row.input_tokens,
            row.output_tokens,
            row.cost_micros as f64 / 1_000_000.0
        );
    }
}

fn print_logs_table(logs: &[RequestLog]) {
    println!(
        "{:<20} {:<36} {:<6} {:<8} {:<24} {:<28} ERROR",
        "TIME (UTC)", "REQUEST ID", "STATUS", "LATENCY", "MODEL", "RESOLVED"
    );
    for log in logs {
        println!(
            "{:<20} {:<36} {:<6} {:<8} {:<24} {:<28} {}",
            log.created_at.format("%Y-%m-%d %H:%M:%S"),
            log.request_id,
            log.status,
            format!("{}ms", log.latency_ms),
            log.model.as_deref().unwrap_or("-"),
            log.resolved_model.as_deref().unwrap_or("-"),
            log.error_code.as_deref().unwrap_or("-")
        );
    }
}

fn print_audit_table(logs: &[AuditLog]) {
    println!(
        "{:<20} {:<8} {:<22} {:<14} {:<34} IP",
        "TIME (UTC)", "ACTOR", "ACTION", "RESOURCE", "RESOURCE ID"
    );
    for log in logs {
        println!(
            "{:<20} {:<8} {:<22} {:<14} {:<34} {}",
            log.created_at.format("%Y-%m-%d %H:%M:%S"),
            log.actor,
            log.action,
            log.resource_type,
            log.resource_id.as_deref().unwrap_or("-"),
            log.ip.as_deref().unwrap_or("-")
        );
    }
}

fn print_models_table(models: &[Model]) {
    println!(
        "{:<34} {:<28} {:<11} {:<10} {:<22} ENABLED",
        "ID", "UPSTREAM", "SOURCE", "CONTEXT", "PRICE (in/out)"
    );
    for model in models {
        let context = model
            .context_window
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".to_string());
        let price = match &model.pricing {
            Some(pricing) => format!(
                "{:.2}/{:.2} {}",
                pricing.input_per_million, pricing.output_per_million, pricing.currency
            ),
            None => "-".to_string(),
        };
        println!(
            "{:<34} {:<28} {:<11} {:<10} {:<22} {}",
            model.id,
            model.upstream_model_id,
            model.source.as_str(),
            context,
            price,
            model.enabled
        );
    }
}

fn print_route_targets_table(targets: &[RouteTarget]) {
    println!(
        "{:<38} {:<34} {:<9} {:<7} {:<8} CONSTRAINTS",
        "TARGET ID", "MODEL", "PRIORITY", "WEIGHT", "ENABLED"
    );
    for target in targets {
        println!(
            "{:<38} {:<34} {:<9} {:<7} {:<8} {}",
            target.id,
            target.model_id,
            target.priority,
            target.weight,
            target.enabled,
            format_routing_constraints(&target.constraints)
        );
    }
}

fn format_routing_constraints(constraints: &RoutingConstraints) -> String {
    let mut parts = Vec::new();
    if let Some(value) = constraints.min_context_window {
        parts.push(format!("min_context={value}"));
    }
    if let Some(values) = &constraints.provider_allow {
        parts.push(format!("allow={}", values.join(",")));
    }
    if !constraints.provider_deny.is_empty() {
        parts.push(format!("deny={}", constraints.provider_deny.join(",")));
    }
    if parts.is_empty() {
        "none".to_string()
    } else {
        parts.join("; ")
    }
}

fn format_route_target_conditions(conditions: &RouteTargetConditions) -> String {
    let mut parts = Vec::new();
    if let Some(value) = &conditions.user {
        parts.push(format!("user={value}"));
    }
    if conditions.max_tokens_min.is_some() || conditions.max_tokens_max.is_some() {
        parts.push(format!(
            "max_tokens={}..{}",
            conditions
                .max_tokens_min
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".to_string()),
            conditions
                .max_tokens_max
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".to_string())
        ));
    }
    if conditions.temperature_min.is_some() || conditions.temperature_max.is_some() {
        parts.push(format!(
            "temperature={}..{}",
            conditions
                .temperature_min
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".to_string()),
            conditions
                .temperature_max
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".to_string())
        ));
    }
    if conditions.top_p_min.is_some() || conditions.top_p_max.is_some() {
        parts.push(format!(
            "top_p={}..{}",
            conditions
                .top_p_min
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".to_string()),
            conditions
                .top_p_max
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".to_string())
        ));
    }
    if conditions.context_window_min.is_some() || conditions.context_window_max.is_some() {
        parts.push(format!(
            "context_window={}..{}",
            conditions
                .context_window_min
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".to_string()),
            conditions
                .context_window_max
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".to_string())
        ));
    }
    if parts.is_empty() {
        "none".to_string()
    } else {
        parts.join("; ")
    }
}

fn print_keys_table(keys: &[ApiKey]) {
    println!(
        "{:<38} {:<16} {:<22} {:<8} {:<6} {:<8} {:<6} {:<24} ALLOWED MODELS",
        "ID", "NAME", "PREFIX", "ENABLED", "RPM", "TPM", "CONC", "BUDGET (D/M)"
    );
    for key in keys {
        let rpm = key
            .rpm_limit
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".to_string());
        let tpm = key
            .tpm_limit
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".to_string());
        let conc = key
            .concurrency_limit
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".to_string());
        let budget = format_budget(&key.budget);
        let allowed = key
            .allowed_models
            .as_ref()
            .map(|models| models.join(","))
            .unwrap_or_else(|| "*".to_string());
        println!(
            "{:<38} {:<16} {:<22} {:<8} {:<6} {:<8} {:<6} {:<24} {}",
            key.id, key.name, key.key_prefix, key.enabled, rpm, tpm, conc, budget, allowed
        );
    }
}

fn format_budget(budget: &Budget) -> String {
    if budget.is_unlimited() {
        return "-".to_string();
    }
    let format_amount =
        |value: Option<i64>| value.map(|micros| format!("{:.2}", micros as f64 / 1_000_000.0));
    match (
        format_amount(budget.daily_cost_micros),
        format_amount(budget.monthly_cost_micros),
    ) {
        (Some(daily), Some(monthly)) => format!("{daily}/{monthly}"),
        (Some(daily), None) => format!("{daily}/-"),
        (None, Some(monthly)) => format!("-/{monthly}"),
        (None, None) => "-".to_string(),
    }
}

fn resolve_secret(api_key: Option<String>, api_key_env: Option<String>) -> Result<Option<String>> {
    match (api_key, api_key_env) {
        (Some(_), Some(_)) => bail!("provide only one of --api-key or --api-key-env"),
        (Some(secret), None) => Ok(Some(normalize_secret(secret)?)),
        (None, Some(var)) => {
            let value = std::env::var(&var)
                .with_context(|| format!("environment variable '{var}' is not set"))?;
            Ok(Some(normalize_secret(value)?))
        }
        (None, None) => Ok(None),
    }
}

fn normalize_secret(secret: String) -> Result<String> {
    let trimmed = secret.trim_end_matches(['\r', '\n']).to_string();
    if trimmed.trim().is_empty() {
        bail!("credential secret must not be empty");
    }
    Ok(trimmed)
}

fn print_json<T: Serialize>(value: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn init_tracing(level: &str, format: LogFormat) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(level));
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr);
    match format {
        LogFormat::Pretty => {
            let _ = builder.try_init();
        }
        LogFormat::Json => {
            let _ = builder.json().try_init();
        }
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut signal) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            signal.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

#[cfg(test)]
mod tests {
    use super::{about_value, cmd_version};
    use openresponsor_config::{BootstrapConfig, LoadedConfig};
    use std::path::PathBuf;

    #[test]
    fn about_reports_shared_version_and_resolved_paths() {
        let loaded = LoadedConfig {
            config: BootstrapConfig::default(),
            data_dir: PathBuf::from("data"),
            config_path: PathBuf::from("data/config.toml"),
            config_exists: false,
        };
        let value = about_value(&loaded);
        assert_eq!(value["version"], openresponsor_core::VERSION);
        assert_eq!(value["data_dir"], "data");
        assert_eq!(value["config_path"], "data/config.toml");
        assert_eq!(value["config_exists"], false);
        assert!(value["path_resolution"]["data_dir"]
            .as_str()
            .is_some_and(|text| text.contains("OPENRESPONSOR_DATA_DIR")));
    }

    #[test]
    fn version_command_does_not_need_configuration() {
        assert_eq!(cmd_version(true).expect("version output"), 0);
    }
}
