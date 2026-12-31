use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{anyhow, bail, Context, Result};
use clap::{Parser, Subcommand};
use openresponsor_app::{
    default_auth_type, AddModelInput, AddProviderInput, AddRouteTargetInput, AddVirtualModelInput,
    App, CreateKeyInput, SecretInput, UpdateModelInput,
};
use openresponsor_config::{LoadedConfig, LogFormat};
use openresponsor_core::{ApiKey, AuthType, Model, ProviderKind, RouteTarget, RoutingStrategy};
use serde::Serialize;
use serde_json::json;
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "openresponsor",
    version,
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
    /// Initialize data directory, config template, database, master key and admin token
    Init,
    /// Check configuration, database, master key and admin setup
    Doctor,
    /// Run the gateway server in the foreground
    Serve,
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
        /// Comma-separated scopes (default: models,chat)
        #[arg(long, value_delimiter = ',')]
        scopes: Vec<String>,
    },
    /// List client API keys (without plaintext secrets)
    List,
    /// Revoke an API key by id or prefix
    Revoke { id_or_prefix: String },
}

#[derive(Debug, Subcommand)]
enum UsageCommand {
    /// Show total requests, tokens and cost
    Summary,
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
    let loaded = openresponsor_config::load(data_dir.as_deref(), config.as_deref())?;

    match command {
        Command::Init => cmd_init(loaded, json).await,
        Command::Doctor => cmd_doctor(loaded, json).await,
        Command::Serve => cmd_serve(loaded).await,
        Command::Provider { command } => cmd_provider(loaded, command, json).await,
        Command::Model { command } => cmd_model(loaded, command, json).await,
        Command::VirtualModel { command } => cmd_virtual_model(loaded, command, json).await,
        Command::Key { command } => cmd_key(loaded, command, json).await,
        Command::Usage { command } => cmd_usage(loaded, command, json).await,
    }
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

async fn cmd_serve(loaded: LoadedConfig) -> Result<i32> {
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
                Some(auth_header.unwrap_or_else(|| "x-api-key".to_string()))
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
                    "Model '{}' updated (tools={}, vision={}, streaming={}, enabled={}).",
                    model.id,
                    model.capabilities.tools,
                    model.capabilities.vision,
                    model.capabilities.streaming,
                    model.enabled
                );
            }
            Ok(0)
        }
    }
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
        } => {
            let target = app
                .add_route_target(AddRouteTargetInput {
                    virtual_model,
                    model_id: model,
                    priority,
                    weight,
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
        } => {
            let target = app
                .update_route_target(&id, priority, weight, enabled)
                .await?;
            if json {
                print_json(&target)?;
            } else {
                println!(
                    "Route target '{}' updated (priority {}, weight {}, enabled {}).",
                    target.id, target.priority, target.weight, target.enabled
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
            scopes,
        } => {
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
    }
    Ok(0)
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
        "{:<38} {:<34} {:<9} {:<7} ENABLED",
        "TARGET ID", "MODEL", "PRIORITY", "WEIGHT"
    );
    for target in targets {
        println!(
            "{:<38} {:<34} {:<9} {:<7} {}",
            target.id, target.model_id, target.priority, target.weight, target.enabled
        );
    }
}

fn print_keys_table(keys: &[ApiKey]) {
    println!(
        "{:<38} {:<18} {:<20} {:<8} {:<8} ALLOWED MODELS",
        "ID", "NAME", "PREFIX", "ENABLED", "RPM"
    );
    for key in keys {
        let rpm = key
            .rpm_limit
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".to_string());
        let allowed = key
            .allowed_models
            .as_ref()
            .map(|models| models.join(","))
            .unwrap_or_else(|| "*".to_string());
        println!(
            "{:<38} {:<18} {:<20} {:<8} {:<8} {}",
            key.id, key.name, key.key_prefix, key.enabled, rpm, allowed
        );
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
