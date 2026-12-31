use std::fs;
use std::path::{Path, PathBuf};

use openresponsor_config::{BootstrapConfig, ConfigError, LoadedConfig};
use openresponsor_core::{
    new_id, now, ApiKey, AuthType, Capabilities, Credential, MasterKeySource, Model, ModelSource,
    Pricing, Provider, ProviderKind, ProviderSettings, RouteTarget, RoutingStrategy, UsageSummary,
    VirtualModel,
};
use openresponsor_provider::{ProviderClient, ProviderError, UpstreamTimeouts};
use openresponsor_secrets::{
    generate_admin_token, generate_api_key, load_existing_master_key, load_or_create_master_key,
    load_vault, KeyLocation, SecretError, Vault,
};
use openresponsor_store::{Store, StoreError};
use serde_json::Value;
use thiserror::Error;

pub const ADMIN_TOKEN_SETTING: &str = "admin_token_hash";
pub const DEFAULT_KEY_SCOPES: [&str; 2] = ["models", "chat"];

#[derive(Debug, Error)]
pub enum AppError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Secret(#[from] SecretError),
    #[error(transparent)]
    Provider(#[from] ProviderError),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("already exists: {0}")]
    AlreadyExists(String),
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("master key is not initialized; run `openresponsor init` first")]
    MissingVault,
    #[error("failed to create directory {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

pub struct App {
    pub loaded: LoadedConfig,
    pub store: Store,
    pub vault: Option<Vault>,
}

pub struct InitOutcome {
    pub data_dir: PathBuf,
    pub config_path: PathBuf,
    pub config_created: bool,
    pub database_path: PathBuf,
    pub master_key_location: KeyLocation,
    pub admin_token: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DoctorCheck {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Default)]
pub struct DoctorReport {
    pub checks: Vec<DoctorCheck>,
}

impl DoctorReport {
    pub fn all_ok(&self) -> bool {
        self.checks.iter().all(|check| check.ok)
    }

    fn push(&mut self, name: &str, ok: bool, detail: impl Into<String>) {
        self.checks.push(DoctorCheck {
            name: name.to_string(),
            ok,
            detail: detail.into(),
        });
    }
}

pub fn database_path(data_dir: &Path) -> PathBuf {
    data_dir.join("data").join("openresponsor.db")
}

/// Initialize data directories, config template, database, master key and admin token.
pub async fn init(loaded: LoadedConfig) -> Result<InitOutcome, AppError> {
    loaded.config.validate()?;
    fs::create_dir_all(&loaded.data_dir).map_err(|source| AppError::Io {
        path: loaded.data_dir.clone(),
        source,
    })?;
    let db_path = database_path(&loaded.data_dir);
    if let Some(parent) = db_path.parent() {
        fs::create_dir_all(parent).map_err(|source| AppError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let logs_dir = loaded.data_dir.join("logs");
    fs::create_dir_all(&logs_dir).map_err(|source| AppError::Io {
        path: logs_dir,
        source,
    })?;

    let config_created =
        openresponsor_config::write_default_config_if_missing(&loaded.config_path)?;

    let store = Store::connect(&db_path).await?;
    let (_, master_key_location) =
        load_or_create_master_key(loaded.config.security.master_key_source, &loaded.data_dir)?;

    let admin_token = if store.get_setting(ADMIN_TOKEN_SETTING).await?.is_none() {
        let token = generate_admin_token();
        store.set_setting(ADMIN_TOKEN_SETTING, &token.hash).await?;
        Some(token.plaintext)
    } else {
        None
    };

    Ok(InitOutcome {
        data_dir: loaded.data_dir.clone(),
        config_path: loaded.config_path.clone(),
        config_created,
        database_path: db_path,
        master_key_location,
        admin_token,
    })
}

pub async fn doctor(loaded: &LoadedConfig) -> DoctorReport {
    let mut report = DoctorReport::default();

    match loaded.config.validate() {
        Ok(()) => report.push(
            "config",
            true,
            format!("valid ({})", loaded.config_path.display()),
        ),
        Err(err) => report.push("config", false, err.to_string()),
    }

    let db_path = database_path(&loaded.data_dir);
    let store = if db_path.exists() {
        match Store::connect(&db_path).await {
            Ok(store) => match store.ping().await {
                Ok(()) => {
                    report.push("database", true, format!("ok ({})", db_path.display()));
                    Some(store)
                }
                Err(err) => {
                    report.push("database", false, err.to_string());
                    None
                }
            },
            Err(err) => {
                report.push("database", false, err.to_string());
                None
            }
        }
    } else {
        report.push(
            "database",
            false,
            format!(
                "not initialized at {}; run `openresponsor init`",
                db_path.display()
            ),
        );
        None
    };

    match load_existing_master_key(loaded.config.security.master_key_source, &loaded.data_dir) {
        Ok(Some((_, location))) => report.push(
            "master key",
            true,
            format!("available in {}", location.describe()),
        ),
        Ok(None) => report.push(
            "master key",
            false,
            "not found; run `openresponsor init` or set OPENRESPONSOR_MASTER_KEY",
        ),
        Err(err) => report.push("master key", false, err.to_string()),
    }

    if let Some(store) = &store {
        match store.get_setting(ADMIN_TOKEN_SETTING).await {
            Ok(Some(_)) => report.push("admin token", true, "configured"),
            Ok(None) => report.push(
                "admin token",
                false,
                "not configured; re-run `openresponsor init`",
            ),
            Err(err) => report.push("admin token", false, err.to_string()),
        }
    }

    report.push(
        "listen",
        true,
        format!(
            "{} (allow_remote={})",
            loaded.config.server.listen, loaded.config.server.allow_remote
        ),
    );

    report
}

impl App {
    pub async fn open(loaded: LoadedConfig) -> Result<Self, AppError> {
        let db_path = database_path(&loaded.data_dir);
        let store = Store::connect(&db_path).await?;
        let vault = load_vault(loaded.config.security.master_key_source, &loaded.data_dir)?
            .map(|(vault, _)| vault);
        Ok(Self {
            loaded,
            store,
            vault,
        })
    }

    pub fn vault(&self) -> Result<&Vault, AppError> {
        self.vault.as_ref().ok_or(AppError::MissingVault)
    }

    pub fn take_vault(&mut self) -> Result<Vault, AppError> {
        self.vault.take().ok_or(AppError::MissingVault)
    }

    pub fn provider_client(&self) -> Result<ProviderClient, AppError> {
        let config = &self.loaded.config;
        let timeouts = UpstreamTimeouts {
            connect: std::time::Duration::from_secs(config.server.connect_timeout_secs),
            read: std::time::Duration::from_secs(config.server.upstream_read_timeout_secs),
            total: std::time::Duration::from_secs(config.server.upstream_total_timeout_secs),
        };
        Ok(ProviderClient::new(timeouts)?)
    }

    // ----- providers -----

    pub async fn add_provider(
        &self,
        input: AddProviderInput,
        secret: Option<SecretInput>,
    ) -> Result<Provider, AppError> {
        let name = input.name.trim().to_string();
        validate_provider_name(&name)?;
        let base_url = normalize_base_url(&input.base_url)?;
        if self.store.get_provider_by_name(&name).await?.is_some() {
            return Err(AppError::AlreadyExists(format!(
                "provider '{name}' already exists"
            )));
        }
        if let Some(secret) = &secret {
            if input.auth_type == AuthType::None && !secret.secret.is_empty() {
                return Err(AppError::InvalidInput(
                    "auth_type 'none' cannot be combined with a credential secret".to_string(),
                ));
            }
        }

        let ts = now();
        let auth_header = input.auth_header.or_else(|| {
            (input.kind.is_anthropic() && input.auth_type == AuthType::Header)
                .then(|| "x-api-key".to_string())
        });
        let provider = Provider {
            id: new_id(),
            name: name.clone(),
            kind: input.kind,
            display_name: input.display_name.or(Some(name.clone())),
            base_url,
            auth_type: input.auth_type,
            auth_header,
            settings: ProviderSettings {
                headers: input.headers,
            },
            enabled: true,
            created_at: ts,
            updated_at: ts,
        };
        self.store.insert_provider(&provider).await?;

        if let Some(secret) = secret {
            if let Err(err) = self
                .add_credential(&provider, &secret.label, &secret.secret, secret.priority)
                .await
            {
                let _ = self.store.delete_provider(&provider.id).await;
                return Err(err);
            }
        }
        Ok(provider)
    }

    pub async fn add_credential(
        &self,
        provider: &Provider,
        label: &str,
        secret: &str,
        priority: i32,
    ) -> Result<Credential, AppError> {
        let label = label.trim();
        if label.is_empty() {
            return Err(AppError::InvalidInput(
                "credential label must not be empty".to_string(),
            ));
        }
        if secret.is_empty() {
            return Err(AppError::InvalidInput(
                "credential secret must not be empty".to_string(),
            ));
        }
        let existing = self
            .store
            .list_credentials_by_provider(&provider.id)
            .await?;
        if existing.iter().any(|credential| credential.label == label) {
            return Err(AppError::AlreadyExists(format!(
                "credential '{label}' already exists for provider '{}'",
                provider.name
            )));
        }
        let encrypted = self.vault()?.encrypt(secret)?;
        let ts = now();
        let credential = Credential {
            id: new_id(),
            provider_id: provider.id.clone(),
            label: label.to_string(),
            secret_encrypted: encrypted,
            metadata: Value::Object(Default::default()),
            priority,
            enabled: true,
            expires_at: None,
            last_used_at: None,
            last_error: None,
            created_at: ts,
            updated_at: ts,
        };
        self.store.insert_credential(&credential).await?;
        Ok(credential)
    }

    pub async fn list_providers(&self) -> Result<Vec<Provider>, AppError> {
        Ok(self.store.list_providers().await?)
    }

    pub async fn get_provider(&self, name: &str) -> Result<Provider, AppError> {
        self.store
            .get_provider_by_name(name)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("provider '{name}'")))
    }

    pub async fn remove_provider(&self, name: &str) -> Result<(), AppError> {
        let provider = self.get_provider(name).await?;
        if !self.store.delete_provider(&provider.id).await? {
            return Err(AppError::NotFound(format!("provider '{name}'")));
        }
        Ok(())
    }

    async fn provider_secret(&self, provider: &Provider) -> Result<Option<String>, AppError> {
        if provider.auth_type == AuthType::None {
            return Ok(None);
        }
        let credentials = self.store.list_enabled_credentials(&provider.id).await?;
        let credential = credentials.first().ok_or_else(|| {
            AppError::NotFound(format!(
                "no enabled credential for provider '{}'",
                provider.name
            ))
        })?;
        let secret = self.vault()?.decrypt(&credential.secret_encrypted)?;
        Ok(Some(secret))
    }

    pub async fn test_provider(&self, name: &str) -> Result<Vec<String>, AppError> {
        let provider = self.get_provider(name).await?;
        let secret = self.provider_secret(&provider).await?;
        let client = self.provider_client()?;
        let models = client.list_models(&provider, secret.as_deref()).await?;
        Ok(models.into_iter().map(|model| model.id).collect())
    }

    // ----- models -----

    pub async fn list_models(&self, provider_name: Option<&str>) -> Result<Vec<Model>, AppError> {
        let provider_id = match provider_name {
            Some(name) => Some(self.get_provider(name).await?.id),
            None => None,
        };
        Ok(self.store.list_models(provider_id.as_deref()).await?)
    }

    pub async fn add_model(&self, input: AddModelInput) -> Result<Model, AppError> {
        let provider = self.get_provider(&input.provider_name).await?;
        let upstream_model_id = input.upstream_model_id.trim().to_string();
        if upstream_model_id.is_empty() {
            return Err(AppError::InvalidInput(
                "upstream model id must not be empty".to_string(),
            ));
        }
        let id = format!("{}/{}", provider.name, upstream_model_id);
        if self.store.get_model(&id).await?.is_some() {
            return Err(AppError::AlreadyExists(format!(
                "model '{id}' already exists"
            )));
        }
        let pricing = match (
            input.input_price_per_million,
            input.output_price_per_million,
        ) {
            (Some(input_price), Some(output_price)) => Some(build_pricing(
                input_price,
                output_price,
                input.cached_input_price_per_million,
                input.currency,
            )?),
            (None, None) => None,
            _ => {
                return Err(AppError::InvalidInput(
                    "input and output prices must be provided together".to_string(),
                ));
            }
        };
        if input.context_window == Some(0) || input.max_output_tokens == Some(0) {
            return Err(AppError::InvalidInput(
                "context window and max output tokens must be greater than 0".to_string(),
            ));
        }
        let ts = now();
        let model = Model {
            id,
            provider_id: provider.id,
            upstream_model_id,
            display_name: input.display_name,
            capabilities: Capabilities::default(),
            context_window: input.context_window,
            max_output_tokens: input.max_output_tokens,
            pricing,
            enabled: true,
            source: ModelSource::Manual,
            metadata: Value::Object(Default::default()),
            created_at: ts,
            updated_at: ts,
        };
        self.store.insert_model(&model).await?;
        Ok(model)
    }

    pub async fn sync_models(
        &self,
        provider_name: Option<&str>,
    ) -> Result<Vec<SyncResult>, AppError> {
        let providers = match provider_name {
            Some(name) => vec![self.get_provider(name).await?],
            None => self.list_providers().await?,
        };
        let client = self.provider_client()?;
        let mut results = Vec::new();
        for provider in providers {
            if !provider.enabled {
                results.push(SyncResult {
                    provider: provider.name.clone(),
                    discovered: 0,
                    stored: 0,
                    error: Some("provider is disabled".to_string()),
                });
                continue;
            }
            let secret = match self.provider_secret(&provider).await {
                Ok(secret) => secret,
                Err(err) => {
                    results.push(SyncResult {
                        provider: provider.name.clone(),
                        discovered: 0,
                        stored: 0,
                        error: Some(err.to_string()),
                    });
                    continue;
                }
            };
            let remote_models = match client.list_models(&provider, secret.as_deref()).await {
                Ok(models) => models,
                Err(err) => {
                    results.push(SyncResult {
                        provider: provider.name.clone(),
                        discovered: 0,
                        stored: 0,
                        error: Some(err.to_string()),
                    });
                    continue;
                }
            };
            let discovered = remote_models.len();
            let mut stored = 0usize;
            let mut errors = Vec::new();
            for remote in remote_models {
                let ts = now();
                let model = Model {
                    id: format!("{}/{}", provider.name, remote.id),
                    provider_id: provider.id.clone(),
                    upstream_model_id: remote.id.clone(),
                    display_name: remote.display_name.or(Some(remote.id)),
                    capabilities: Capabilities::default(),
                    context_window: None,
                    max_output_tokens: None,
                    pricing: None,
                    enabled: true,
                    source: ModelSource::Discovered,
                    metadata: remote.metadata,
                    created_at: ts,
                    updated_at: ts,
                };
                match self.store.upsert_discovered_model(&model).await {
                    Ok(()) => stored += 1,
                    Err(err) => errors.push(format!("{}: {err}", model.id)),
                }
            }
            let error = if errors.is_empty() {
                None
            } else {
                Some(format!(
                    "{} model(s) failed to store: {}",
                    errors.len(),
                    errors.join("; ")
                ))
            };
            results.push(SyncResult {
                provider: provider.name.clone(),
                discovered,
                stored,
                error,
            });
        }
        Ok(results)
    }

    // ----- API keys -----

    pub async fn create_key(&self, input: CreateKeyInput) -> Result<CreatedKey, AppError> {
        let name = input.name.trim().to_string();
        if name.is_empty() {
            return Err(AppError::InvalidInput(
                "API key name must not be empty".to_string(),
            ));
        }
        let generated = generate_api_key();
        let ts = now();
        let scopes = input
            .scopes
            .filter(|scopes| !scopes.is_empty())
            .unwrap_or_else(|| {
                DEFAULT_KEY_SCOPES
                    .iter()
                    .map(|scope| scope.to_string())
                    .collect()
            });
        let allowed_models = input
            .allowed_models
            .map(|models| {
                models
                    .into_iter()
                    .map(|m| m.trim().to_string())
                    .filter(|m| !m.is_empty())
                    .collect::<Vec<_>>()
            })
            .filter(|models| !models.is_empty());
        let key = ApiKey {
            id: new_id(),
            name,
            key_prefix: generated.prefix,
            key_hash: generated.hash,
            scopes,
            allowed_models,
            rpm_limit: input.rpm_limit,
            tpm_limit: input.tpm_limit,
            concurrency_limit: input.concurrency_limit,
            expires_at: None,
            enabled: true,
            last_used_at: None,
            created_at: ts,
            updated_at: ts,
        };
        self.store.insert_api_key(&key).await?;
        Ok(CreatedKey {
            api_key: key,
            plaintext: generated.plaintext,
        })
    }

    pub async fn list_keys(&self) -> Result<Vec<ApiKey>, AppError> {
        Ok(self.store.list_api_keys().await?)
    }

    pub async fn revoke_key(&self, id_or_prefix: &str) -> Result<ApiKey, AppError> {
        let keys = self.store.list_api_keys().await?;
        let key = keys
            .into_iter()
            .find(|key| key.id == id_or_prefix || key.key_prefix == id_or_prefix)
            .ok_or_else(|| AppError::NotFound(format!("API key '{id_or_prefix}'")))?;
        self.store.set_api_key_enabled(&key.id, false).await?;
        self.store
            .get_api_key(&key.id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("API key '{id_or_prefix}'")))
    }

    pub async fn usage_summary(&self) -> Result<UsageSummary, AppError> {
        Ok(self.store.usage_summary().await?)
    }

    // ----- virtual models and routing -----

    pub async fn add_virtual_model(
        &self,
        input: AddVirtualModelInput,
    ) -> Result<VirtualModel, AppError> {
        let name = input.name.trim().to_string();
        validate_virtual_model_name(&name)?;
        if self.store.get_virtual_model(&name).await?.is_some() {
            return Err(AppError::AlreadyExists(format!(
                "virtual model '{name}' already exists"
            )));
        }
        if self.store.get_model(&name).await?.is_some() {
            return Err(AppError::AlreadyExists(format!(
                "a canonical model with id '{name}' already exists"
            )));
        }
        let ts = now();
        let virtual_model = VirtualModel {
            id: name.clone(),
            display_name: input.display_name.or(Some(name)),
            description: input.description,
            strategy: input.strategy,
            enabled: true,
            metadata: Value::Object(Default::default()),
            created_at: ts,
            updated_at: ts,
        };
        self.store.insert_virtual_model(&virtual_model).await?;
        Ok(virtual_model)
    }

    pub async fn list_virtual_models(&self) -> Result<Vec<VirtualModel>, AppError> {
        Ok(self.store.list_virtual_models().await?)
    }

    pub async fn get_virtual_model(&self, name: &str) -> Result<VirtualModel, AppError> {
        self.store
            .get_virtual_model(name)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("virtual model '{name}'")))
    }

    pub async fn remove_virtual_model(&self, name: &str) -> Result<(), AppError> {
        if !self.store.delete_virtual_model(name).await? {
            return Err(AppError::NotFound(format!("virtual model '{name}'")));
        }
        Ok(())
    }

    pub async fn add_route_target(
        &self,
        input: AddRouteTargetInput,
    ) -> Result<RouteTarget, AppError> {
        let virtual_model = self.get_virtual_model(&input.virtual_model).await?;
        let model = self
            .store
            .get_model(&input.model_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("model '{}'", input.model_id)))?;
        if input.weight == 0 {
            return Err(AppError::InvalidInput(
                "route target weight must be greater than 0".to_string(),
            ));
        }
        let existing = self.store.list_route_targets(&virtual_model.id).await?;
        if existing.iter().any(|target| target.model_id == model.id) {
            return Err(AppError::AlreadyExists(format!(
                "model '{}' is already a target of virtual model '{}'",
                model.id, virtual_model.id
            )));
        }
        let ts = now();
        let target = RouteTarget {
            id: new_id(),
            virtual_model_id: virtual_model.id,
            model_id: model.id,
            priority: input.priority,
            weight: input.weight,
            enabled: true,
            created_at: ts,
            updated_at: ts,
        };
        self.store.insert_route_target(&target).await?;
        Ok(target)
    }

    pub async fn list_route_targets(
        &self,
        virtual_model: &str,
    ) -> Result<Vec<RouteTarget>, AppError> {
        let virtual_model = self.get_virtual_model(virtual_model).await?;
        Ok(self.store.list_route_targets(&virtual_model.id).await?)
    }

    pub async fn remove_route_target(
        &self,
        virtual_model: &str,
        model_id: &str,
    ) -> Result<(), AppError> {
        let virtual_model = self.get_virtual_model(virtual_model).await?;
        if !self
            .store
            .delete_route_target_by_model(&virtual_model.id, model_id)
            .await?
        {
            return Err(AppError::NotFound(format!(
                "route target '{model_id}' on virtual model '{}'",
                virtual_model.id
            )));
        }
        Ok(())
    }

    pub async fn update_route_target(
        &self,
        target_id: &str,
        priority: Option<i32>,
        weight: Option<u32>,
        enabled: Option<bool>,
    ) -> Result<RouteTarget, AppError> {
        let target = self
            .store
            .get_route_target(target_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("route target '{target_id}'")))?;
        let weight = weight.unwrap_or(target.weight);
        if weight == 0 {
            return Err(AppError::InvalidInput(
                "route target weight must be greater than 0".to_string(),
            ));
        }
        let priority = priority.unwrap_or(target.priority);
        let enabled = enabled.unwrap_or(target.enabled);
        self.store
            .update_route_target(&target.id, priority, weight, enabled)
            .await?;
        self.store
            .get_route_target(&target.id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("route target '{target_id}'")))
    }

    // ----- model updates -----

    pub async fn update_model(&self, input: UpdateModelInput) -> Result<Model, AppError> {
        let mut model = self
            .store
            .get_model(&input.model_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("model '{}'", input.model_id)))?;

        if let Some(display_name) = input.display_name {
            model.display_name = Some(display_name);
        }
        if let Some(enabled) = input.enabled {
            model.enabled = enabled;
        }
        if let Some(tools) = input.tools {
            model.capabilities.tools = tools;
        }
        if let Some(vision) = input.vision {
            model.capabilities.vision = vision;
        }
        if let Some(streaming) = input.streaming {
            model.capabilities.streaming = streaming;
        }
        if let Some(context_window) = input.context_window {
            if context_window == 0 {
                return Err(AppError::InvalidInput(
                    "context window must be greater than 0".to_string(),
                ));
            }
            model.context_window = Some(context_window);
        }
        if let Some(max_output_tokens) = input.max_output_tokens {
            if max_output_tokens == 0 {
                return Err(AppError::InvalidInput(
                    "max output tokens must be greater than 0".to_string(),
                ));
            }
            model.max_output_tokens = Some(max_output_tokens);
        }
        match (
            input.input_price_per_million,
            input.output_price_per_million,
        ) {
            (Some(input_price), Some(output_price)) => {
                model.pricing = Some(build_pricing(
                    input_price,
                    output_price,
                    input.cached_input_price_per_million,
                    input.currency,
                )?);
            }
            (None, None) => {
                if let Some(cached) = input.cached_input_price_per_million {
                    if !cached.is_finite() || cached < 0.0 {
                        return Err(AppError::InvalidInput(
                            "cached input price must be finite and non-negative".to_string(),
                        ));
                    }
                    let Some(existing) = model.pricing.as_mut() else {
                        return Err(AppError::InvalidInput(
                            "set input and output prices together with cached input price"
                                .to_string(),
                        ));
                    };
                    existing.cached_input_per_million = Some(cached);
                }
            }
            _ => {
                return Err(AppError::InvalidInput(
                    "input and output prices must be provided together".to_string(),
                ));
            }
        }
        model.source = ModelSource::Manual;
        if !self.store.update_model(&model).await? {
            return Err(AppError::NotFound(format!("model '{}'", input.model_id)));
        }
        self.store
            .get_model(&input.model_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("model '{}'", input.model_id)))
    }
}

pub struct AddProviderInput {
    pub name: String,
    pub kind: ProviderKind,
    pub display_name: Option<String>,
    pub base_url: String,
    pub auth_type: AuthType,
    pub auth_header: Option<String>,
    pub headers: std::collections::BTreeMap<String, String>,
}

pub struct SecretInput {
    pub label: String,
    pub secret: String,
    pub priority: i32,
}

pub struct AddModelInput {
    pub provider_name: String,
    pub upstream_model_id: String,
    pub display_name: Option<String>,
    pub context_window: Option<u32>,
    pub max_output_tokens: Option<u32>,
    pub input_price_per_million: Option<f64>,
    pub output_price_per_million: Option<f64>,
    pub cached_input_price_per_million: Option<f64>,
    pub currency: Option<String>,
}

pub struct SyncResult {
    pub provider: String,
    pub discovered: usize,
    pub stored: usize,
    pub error: Option<String>,
}

pub struct CreateKeyInput {
    pub name: String,
    pub allowed_models: Option<Vec<String>>,
    pub rpm_limit: Option<u32>,
    pub tpm_limit: Option<u64>,
    pub concurrency_limit: Option<u32>,
    pub scopes: Option<Vec<String>>,
}

pub struct CreatedKey {
    pub api_key: ApiKey,
    pub plaintext: String,
}

pub struct AddVirtualModelInput {
    pub name: String,
    pub display_name: Option<String>,
    pub description: Option<String>,
    pub strategy: RoutingStrategy,
}

pub struct AddRouteTargetInput {
    pub virtual_model: String,
    pub model_id: String,
    pub priority: i32,
    pub weight: u32,
}

pub struct UpdateModelInput {
    pub model_id: String,
    pub display_name: Option<String>,
    pub enabled: Option<bool>,
    pub tools: Option<bool>,
    pub vision: Option<bool>,
    pub streaming: Option<bool>,
    pub context_window: Option<u32>,
    pub max_output_tokens: Option<u32>,
    pub input_price_per_million: Option<f64>,
    pub output_price_per_million: Option<f64>,
    pub cached_input_price_per_million: Option<f64>,
    pub currency: Option<String>,
}

fn build_pricing(
    input_price: f64,
    output_price: f64,
    cached: Option<f64>,
    currency: Option<String>,
) -> Result<Pricing, AppError> {
    if !input_price.is_finite()
        || !output_price.is_finite()
        || input_price < 0.0
        || output_price < 0.0
    {
        return Err(AppError::InvalidInput(
            "prices must be finite and non-negative".to_string(),
        ));
    }
    if let Some(cached) = cached {
        if !cached.is_finite() || cached < 0.0 {
            return Err(AppError::InvalidInput(
                "cached input price must be finite and non-negative".to_string(),
            ));
        }
    }
    Ok(Pricing {
        currency: currency.unwrap_or_else(|| "USD".to_string()),
        input_per_million: input_price,
        output_per_million: output_price,
        cached_input_per_million: cached,
    })
}

fn validate_virtual_model_name(name: &str) -> Result<(), AppError> {
    if name.is_empty() || name.len() > 64 {
        return Err(AppError::InvalidInput(
            "virtual model name must be 1-64 characters".to_string(),
        ));
    }
    if name.contains('/') {
        return Err(AppError::InvalidInput(
            "virtual model name must not contain '/'".to_string(),
        ));
    }
    let valid = name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_' || c == '.')
        && name
            .chars()
            .next()
            .map(|c| c.is_ascii_alphanumeric())
            .unwrap_or(false);
    if !valid {
        return Err(AppError::InvalidInput(
            "virtual model name must use lowercase letters, digits, '-', '_' or '.' and start alphanumeric"
                .to_string(),
        ));
    }
    Ok(())
}

fn validate_provider_name(name: &str) -> Result<(), AppError> {
    if name.is_empty() || name.len() > 48 {
        return Err(AppError::InvalidInput(
            "provider name must be 1-48 characters".to_string(),
        ));
    }
    let valid = name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
        && name
            .chars()
            .next()
            .map(|c| c.is_ascii_alphanumeric())
            .unwrap_or(false);
    if !valid {
        return Err(AppError::InvalidInput(
            "provider name must use lowercase letters, digits, '-' or '_' and start alphanumeric"
                .to_string(),
        ));
    }
    Ok(())
}

fn normalize_base_url(input: &str) -> Result<String, AppError> {
    let trimmed = input.trim().trim_end_matches('/');
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"));
    let Some(rest) = rest else {
        return Err(AppError::InvalidInput(
            "base URL must start with http:// or https://".to_string(),
        ));
    };
    if rest.is_empty() || rest.starts_with('/') || rest.contains(char::is_whitespace) {
        return Err(AppError::InvalidInput(
            "base URL must include a host".to_string(),
        ));
    }
    Ok(trimmed.to_string())
}

pub fn default_auth_type(kind: ProviderKind) -> AuthType {
    match kind {
        ProviderKind::Ollama => AuthType::None,
        ProviderKind::Anthropic => AuthType::Header,
        ProviderKind::OpenAi | ProviderKind::OpenAiCompatible => AuthType::Bearer,
    }
}

pub fn default_master_key_source() -> MasterKeySource {
    BootstrapConfig::default().security.master_key_source
}

#[cfg(test)]
mod tests {
    use super::*;
    use openresponsor_config::LoadedConfig;
    use std::collections::BTreeMap;

    fn loaded_with_file_key(dir: &Path) -> LoadedConfig {
        let mut config = BootstrapConfig::default();
        config.security.master_key_source = MasterKeySource::File;
        LoadedConfig {
            config,
            data_dir: dir.to_path_buf(),
            config_path: dir.join("config.toml"),
            config_exists: false,
        }
    }

    #[tokio::test]
    async fn init_creates_structure_and_admin_token_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let loaded = loaded_with_file_key(dir.path());
        let outcome = init(loaded.clone()).await.expect("init");
        assert!(outcome.config_created);
        assert!(outcome.config_path.exists());
        assert!(outcome.database_path.exists());
        assert!(outcome.admin_token.is_some());
        assert!(matches!(outcome.master_key_location, KeyLocation::File(_)));

        let second = init(loaded).await.expect("second init");
        assert!(!second.config_created);
        assert!(second.admin_token.is_none());

        let app = App::open(loaded_with_file_key(dir.path()))
            .await
            .expect("open");
        assert!(app
            .store
            .get_setting(ADMIN_TOKEN_SETTING)
            .await
            .expect("setting")
            .is_some());
        let report = doctor(&app.loaded).await;
        assert!(report.all_ok(), "doctor report: {:?}", report.checks);
    }

    #[tokio::test]
    async fn provider_credential_and_keys_workflow() {
        let dir = tempfile::tempdir().expect("tempdir");
        let loaded = loaded_with_file_key(dir.path());
        init(loaded.clone()).await.expect("init");
        let app = App::open(loaded).await.expect("open");

        let provider = app
            .add_provider(
                AddProviderInput {
                    name: "openai-main".to_string(),
                    kind: ProviderKind::OpenAi,
                    display_name: None,
                    base_url: "https://api.openai.com/v1/".to_string(),
                    auth_type: AuthType::Bearer,
                    auth_header: None,
                    headers: BTreeMap::new(),
                },
                Some(SecretInput {
                    label: "primary".to_string(),
                    secret: "sk-test-secret".to_string(),
                    priority: 1,
                }),
            )
            .await
            .expect("add provider");
        assert_eq!(provider.base_url, "https://api.openai.com/v1");

        let credentials = app
            .store
            .list_enabled_credentials(&provider.id)
            .await
            .expect("credentials");
        assert_eq!(credentials.len(), 1);
        let decrypted = app
            .vault()
            .expect("vault")
            .decrypt(&credentials[0].secret_encrypted)
            .expect("decrypt");
        assert_eq!(decrypted, "sk-test-secret");
        assert!(!format!("{:?}", credentials[0]).contains("sk-test-secret"));

        let duplicate = app
            .add_provider(
                AddProviderInput {
                    name: "openai-main".to_string(),
                    kind: ProviderKind::OpenAi,
                    display_name: None,
                    base_url: "https://api.openai.com/v1".to_string(),
                    auth_type: AuthType::Bearer,
                    auth_header: None,
                    headers: BTreeMap::new(),
                },
                None,
            )
            .await;
        assert!(matches!(duplicate, Err(AppError::AlreadyExists(_))));

        let model = app
            .add_model(AddModelInput {
                provider_name: "openai-main".to_string(),
                upstream_model_id: "gpt-4.1".to_string(),
                display_name: Some("GPT-4.1".to_string()),
                context_window: Some(128_000),
                max_output_tokens: Some(16_384),
                input_price_per_million: Some(2.0),
                output_price_per_million: Some(8.0),
                cached_input_price_per_million: None,
                currency: None,
            })
            .await
            .expect("add model");
        assert_eq!(model.id, "openai-main/gpt-4.1");
        assert_eq!(model.source, ModelSource::Manual);

        let created = app
            .create_key(CreateKeyInput {
                name: "dev".to_string(),
                allowed_models: Some(vec!["openai-main/gpt-4.1".to_string()]),
                rpm_limit: Some(60),
                tpm_limit: None,
                concurrency_limit: None,
                scopes: None,
            })
            .await
            .expect("create key");
        assert!(created.plaintext.starts_with("or_live_"));
        let found = app
            .store
            .find_api_key_by_hash(&openresponsor_secrets::hash_secret(&created.plaintext))
            .await
            .expect("find")
            .expect("key exists");
        assert_eq!(found.id, created.api_key.id);
        assert_eq!(
            found.allowed_models,
            Some(vec!["openai-main/gpt-4.1".to_string()])
        );

        let revoked = app.revoke_key(&created.api_key.id).await.expect("revoke");
        assert!(!revoked.enabled);
    }

    #[tokio::test]
    async fn invalid_inputs_are_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let loaded = loaded_with_file_key(dir.path());
        init(loaded.clone()).await.expect("init");
        let app = App::open(loaded).await.expect("open");

        let bad_name = app
            .add_provider(
                AddProviderInput {
                    name: "Bad Name".to_string(),
                    kind: ProviderKind::OpenAi,
                    display_name: None,
                    base_url: "https://example.test/v1".to_string(),
                    auth_type: AuthType::Bearer,
                    auth_header: None,
                    headers: BTreeMap::new(),
                },
                None,
            )
            .await;
        assert!(matches!(bad_name, Err(AppError::InvalidInput(_))));

        let bad_url = app
            .add_provider(
                AddProviderInput {
                    name: "bad-url".to_string(),
                    kind: ProviderKind::OpenAi,
                    display_name: None,
                    base_url: "ftp://example.test".to_string(),
                    auth_type: AuthType::Bearer,
                    auth_header: None,
                    headers: BTreeMap::new(),
                },
                None,
            )
            .await;
        assert!(matches!(bad_url, Err(AppError::InvalidInput(_))));
    }

    #[tokio::test]
    async fn sync_models_uses_mock_upstream() {
        let mut mock = openresponsor_testkit::MockUpstream::start()
            .await
            .expect("mock");
        let dir = tempfile::tempdir().expect("tempdir");
        let loaded = loaded_with_file_key(dir.path());
        init(loaded.clone()).await.expect("init");
        let app = App::open(loaded).await.expect("open");

        app.add_provider(
            AddProviderInput {
                name: "mock".to_string(),
                kind: ProviderKind::OpenAiCompatible,
                display_name: None,
                base_url: format!("{}/v1", mock.base_url()),
                auth_type: AuthType::Bearer,
                auth_header: None,
                headers: BTreeMap::new(),
            },
            Some(SecretInput {
                label: "test".to_string(),
                secret: "sk-test".to_string(),
                priority: 1,
            }),
        )
        .await
        .expect("add provider");

        let results = app.sync_models(Some("mock")).await.expect("sync");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].error, None);
        assert!(results[0].discovered >= 1);
        let models = app.list_models(Some("mock")).await.expect("list models");
        assert!(models.iter().any(|m| m.id == "mock/mock-model"));
        assert!(models.iter().all(|m| m.source == ModelSource::Discovered));

        let tested = app.test_provider("mock").await.expect("test provider");
        assert!(!tested.is_empty());
        mock.shutdown().await;
    }

    #[tokio::test]
    async fn virtual_models_and_model_updates_workflow() {
        let dir = tempfile::tempdir().expect("tempdir");
        let loaded = loaded_with_file_key(dir.path());
        init(loaded.clone()).await.expect("init");
        let app = App::open(loaded).await.expect("open");

        let provider = app
            .add_provider(
                AddProviderInput {
                    name: "anthropic-main".to_string(),
                    kind: ProviderKind::Anthropic,
                    display_name: None,
                    base_url: "https://api.anthropic.com/v1".to_string(),
                    auth_type: default_auth_type(ProviderKind::Anthropic),
                    auth_header: None,
                    headers: BTreeMap::new(),
                },
                Some(SecretInput {
                    label: "work".to_string(),
                    secret: "sk-ant-test".to_string(),
                    priority: 1,
                }),
            )
            .await
            .expect("add anthropic provider");
        assert_eq!(provider.auth_type, AuthType::Header);
        assert_eq!(provider.auth_header.as_deref(), Some("x-api-key"));

        app.add_provider(
            AddProviderInput {
                name: "openai-main".to_string(),
                kind: ProviderKind::OpenAi,
                display_name: None,
                base_url: "https://api.openai.com/v1".to_string(),
                auth_type: AuthType::Bearer,
                auth_header: None,
                headers: BTreeMap::new(),
            },
            Some(SecretInput {
                label: "work".to_string(),
                secret: "sk-test".to_string(),
                priority: 1,
            }),
        )
        .await
        .expect("add openai provider");

        for (provider_name, upstream_id) in [
            ("anthropic-main", "claude-sonnet-4-5"),
            ("openai-main", "gpt-4.1"),
        ] {
            app.add_model(AddModelInput {
                provider_name: provider_name.to_string(),
                upstream_model_id: upstream_id.to_string(),
                display_name: None,
                context_window: None,
                max_output_tokens: None,
                input_price_per_million: None,
                output_price_per_million: None,
                cached_input_price_per_million: None,
                currency: None,
            })
            .await
            .expect("add model");
        }

        let virtual_model = app
            .add_virtual_model(AddVirtualModelInput {
                name: "coding".to_string(),
                display_name: Some("Coding".to_string()),
                description: None,
                strategy: RoutingStrategy::Failover,
            })
            .await
            .expect("add virtual");
        assert_eq!(virtual_model.id, "coding");

        let duplicate = app
            .add_virtual_model(AddVirtualModelInput {
                name: "coding".to_string(),
                display_name: None,
                description: None,
                strategy: RoutingStrategy::Failover,
            })
            .await;
        assert!(matches!(duplicate, Err(AppError::AlreadyExists(_))));

        let invalid = app
            .add_virtual_model(AddVirtualModelInput {
                name: "Bad/Name".to_string(),
                display_name: None,
                description: None,
                strategy: RoutingStrategy::Failover,
            })
            .await;
        assert!(matches!(invalid, Err(AppError::InvalidInput(_))));

        let _primary = app
            .add_route_target(AddRouteTargetInput {
                virtual_model: "coding".to_string(),
                model_id: "anthropic-main/claude-sonnet-4-5".to_string(),
                priority: 1,
                weight: 1,
            })
            .await
            .expect("primary target");
        let secondary = app
            .add_route_target(AddRouteTargetInput {
                virtual_model: "coding".to_string(),
                model_id: "openai-main/gpt-4.1".to_string(),
                priority: 2,
                weight: 2,
            })
            .await
            .expect("secondary target");

        let duplicate_target = app
            .add_route_target(AddRouteTargetInput {
                virtual_model: "coding".to_string(),
                model_id: "openai-main/gpt-4.1".to_string(),
                priority: 1,
                weight: 1,
            })
            .await;
        assert!(matches!(duplicate_target, Err(AppError::AlreadyExists(_))));

        let missing_model = app
            .add_route_target(AddRouteTargetInput {
                virtual_model: "coding".to_string(),
                model_id: "openai-main/missing".to_string(),
                priority: 1,
                weight: 1,
            })
            .await;
        assert!(matches!(missing_model, Err(AppError::NotFound(_))));

        let zero_weight = app
            .add_route_target(AddRouteTargetInput {
                virtual_model: "coding".to_string(),
                model_id: "openai-main/gpt-4.1".to_string(),
                priority: 1,
                weight: 0,
            })
            .await;
        assert!(matches!(
            zero_weight,
            Err(AppError::AlreadyExists(_) | AppError::InvalidInput(_))
        ));

        let targets = app.list_route_targets("coding").await.expect("targets");
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].model_id, "anthropic-main/claude-sonnet-4-5");

        let updated = app
            .update_route_target(&secondary.id, Some(1), Some(5), None)
            .await
            .expect("update target");
        assert_eq!(updated.weight, 5);
        assert_eq!(updated.priority, 1);

        app.remove_route_target("coding", "openai-main/gpt-4.1")
            .await
            .expect("remove target");
        assert_eq!(
            app.list_route_targets("coding")
                .await
                .expect("targets")
                .len(),
            1
        );
        app.remove_route_target("coding", "openai-main/gpt-4.1")
            .await
            .expect_err("already removed");

        let model = app
            .update_model(UpdateModelInput {
                model_id: "openai-main/gpt-4.1".to_string(),
                display_name: Some("GPT-4.1".to_string()),
                enabled: Some(true),
                tools: Some(false),
                vision: Some(false),
                streaming: Some(true),
                context_window: Some(128_000),
                max_output_tokens: Some(16_384),
                input_price_per_million: Some(2.0),
                output_price_per_million: Some(8.0),
                cached_input_price_per_million: Some(0.5),
                currency: Some("USD".to_string()),
            })
            .await
            .expect("update model");
        assert!(!model.capabilities.tools);
        assert!(!model.capabilities.vision);
        assert_eq!(model.context_window, Some(128_000));
        assert_eq!(model.source, ModelSource::Manual);
        let pricing = model.pricing.expect("pricing");
        assert_eq!(pricing.input_per_million, 2.0);
        assert_eq!(pricing.cached_input_per_million, Some(0.5));

        let bad_pricing = app
            .update_model(UpdateModelInput {
                model_id: "openai-main/gpt-4.1".to_string(),
                display_name: None,
                enabled: None,
                tools: None,
                vision: None,
                streaming: None,
                context_window: None,
                max_output_tokens: None,
                input_price_per_million: Some(-1.0),
                output_price_per_million: Some(1.0),
                cached_input_price_per_million: None,
                currency: None,
            })
            .await;
        assert!(matches!(bad_pricing, Err(AppError::InvalidInput(_))));

        app.remove_virtual_model("coding").await.expect("remove vm");
        assert!(app.list_virtual_models().await.expect("list").is_empty());
        app.remove_virtual_model("coding")
            .await
            .expect_err("already removed");
    }
}
