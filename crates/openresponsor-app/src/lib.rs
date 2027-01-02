use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use openresponsor_config::{BootstrapConfig, ConfigError, LoadedConfig};
use openresponsor_core::{
    find_model_preset, json_exceeds_nesting_depth, new_id, now, ApiKey, AuditLog, AuthType, Budget,
    Capabilities, Credential, MasterKeySource, Model, ModelPreset, ModelSource, ParameterPolicy,
    Pricing, Provider, ProviderKind, ProviderSettings, RegisteredTool, RequestLog, RouteTarget,
    RouteTargetConditions, RoutingConstraints, RoutingStrategy, ToolRun, ToolRunStatus,
    UsageSummary, VirtualModel, AZURE_DEFAULT_API_VERSION, MAX_JSON_NESTING_DEPTH,
    MODEL_CATALOG_VERSION,
};
use openresponsor_provider::{ProviderClient, ProviderError, UpstreamTimeouts};
use openresponsor_secrets::{
    generate_admin_token, generate_api_key, hash_secret, load_existing_master_key,
    load_or_create_master_key, load_vault, KeyLocation, SecretError, Vault,
};
use openresponsor_store::{PruneStats, RequestLogFilter, Store, StoreError, UsageBreakdownRow};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use thiserror::Error;

pub const ADMIN_TOKEN_SETTING: &str = "admin_token_hash";
pub const DEFAULT_KEY_SCOPES: [&str; 2] = ["models", "chat"];

fn discovered_capabilities(model_id: &str, metadata: &Value) -> Capabilities {
    let searchable = format!("{model_id} {metadata}").to_ascii_lowercase();
    if searchable.contains("embedding") {
        Capabilities {
            chat: false,
            streaming: false,
            tools: false,
            vision: false,
            structured_output: false,
            reasoning: false,
            embeddings: true,
            images: false,
            image_edit: false,
            image_variation: false,
            audio: false,
        }
    } else if searchable.contains("dall-e")
        || searchable.contains("image-generation")
        || searchable.contains("image_gen")
        || searchable.contains("imagen")
    {
        let multipart_images = searchable.contains("dall-e-2")
            || metadata
                .get("image_edit")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            || metadata
                .get("image_variation")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        Capabilities {
            chat: false,
            streaming: false,
            tools: false,
            vision: false,
            structured_output: false,
            reasoning: false,
            embeddings: false,
            images: true,
            image_edit: multipart_images,
            image_variation: multipart_images,
            audio: false,
        }
    } else if searchable.contains("whisper")
        || searchable.contains("transcri")
        || searchable.contains("speech-to-text")
        || searchable.contains("text-to-speech")
        || searchable.contains("speech_generation")
        || searchable.contains("tts-")
    {
        Capabilities {
            chat: false,
            streaming: false,
            tools: false,
            vision: false,
            structured_output: false,
            reasoning: false,
            embeddings: false,
            images: false,
            image_edit: false,
            image_variation: false,
            audio: true,
        }
    } else {
        Capabilities::default()
    }
}

fn catalog_metadata(metadata: Value, preset: Option<&ModelPreset>) -> Value {
    let mut object = match metadata {
        Value::Object(object) => object,
        other => {
            let mut object = serde_json::Map::new();
            object.insert("upstream_metadata".to_string(), other);
            object
        }
    };
    object.insert(
        "catalog_version".to_string(),
        Value::String(MODEL_CATALOG_VERSION.to_string()),
    );
    if let Some(preset) = preset {
        object.insert(
            "catalog_preset".to_string(),
            Value::String(preset.id.clone()),
        );
        object.insert(
            "catalog_family".to_string(),
            Value::String(preset.family.clone()),
        );
        object.insert(
            "catalog_pricing_source".to_string(),
            Value::String(preset.pricing_source.clone()),
        );
    } else {
        object.insert(
            "catalog_status".to_string(),
            Value::String("unknown".to_string()),
        );
    }
    Value::Object(object)
}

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

impl App {
    /// Assemble an App from in-memory components (used by the gateway admin API).
    pub fn from_parts(config: BootstrapConfig, store: Store, vault: Option<Vault>) -> Self {
        Self {
            loaded: LoadedConfig {
                config,
                data_dir: PathBuf::new(),
                config_path: PathBuf::new(),
                config_exists: false,
            },
            store,
            vault,
        }
    }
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

    match fs::metadata(&loaded.data_dir) {
        Ok(metadata) if metadata.is_dir() => report.push(
            "data directory",
            true,
            format!("{}", loaded.data_dir.display()),
        ),
        Ok(_) => report.push(
            "data directory",
            false,
            format!("{} is not a directory", loaded.data_dir.display()),
        ),
        Err(err) => report.push(
            "data directory",
            false,
            format!("{} is unavailable: {err}", loaded.data_dir.display()),
        ),
    }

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
                    match store.migration_status().await {
                        Ok(status) => {
                            let current = status
                                .current_version
                                .map_or_else(|| "none".to_string(), |value| value.to_string());
                            let latest = status
                                .latest_version
                                .map_or_else(|| "none".to_string(), |value| value.to_string());
                            report.push(
                                "schema",
                                status.compatible,
                                format!(
                                    "migration {current}/{latest}; pending={}, unexpected={}, failed={}",
                                    status.pending.len(),
                                    status.unexpected.len(),
                                    status.failed.len()
                                ),
                            );
                        }
                        Err(err) => report.push("schema", false, err.to_string()),
                    }
                    Some(store)
                }
                Err(err) => {
                    report.push(
                        "database",
                        false,
                        format!(
                            "{err}; the database may be corrupt or its schema incompatible. Back up the file, restore from a backup, or move it aside and re-run `openresponsor init` then import a control-plane export"
                        ),
                    );
                    None
                }
            },
            Err(err) => {
                report.push(
                    "database",
                    false,
                    format!(
                        "{err}; the database may be corrupt or its schema incompatible. Back up the file, restore from a backup, or move it aside and re-run `openresponsor init` then import a control-plane export"
                    ),
                );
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
            if input.auth_type == AuthType::Header {
                if input.kind == ProviderKind::Gemini {
                    Some("x-goog-api-key".to_string())
                } else if input.kind.is_anthropic() {
                    Some("x-api-key".to_string())
                } else if input.kind == ProviderKind::AzureOpenAi {
                    Some("api-key".to_string())
                } else {
                    None
                }
            } else {
                None
            }
        });
        let (api_version, azure_resource) = validate_azure_provider_config(
            input.kind,
            &base_url,
            input.auth_type,
            auth_header.as_deref(),
            input.api_version,
            input.azure_resource,
        )?;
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
                api_version,
                azure_resource,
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

    pub async fn update_credential(
        &self,
        provider_name: &str,
        credential_id: &str,
        priority: Option<i32>,
        enabled: Option<bool>,
        expires_at: Option<Option<DateTime<Utc>>>,
    ) -> Result<Credential, AppError> {
        let provider = self.get_provider(provider_name).await?;
        let credentials = self
            .store
            .list_credentials_by_provider(&provider.id)
            .await?;
        let credential = credentials
            .into_iter()
            .find(|credential| credential.id == credential_id)
            .ok_or_else(|| {
                AppError::NotFound(format!(
                    "credential '{credential_id}' on provider '{}'",
                    provider.name
                ))
            })?;
        let next_priority = priority.unwrap_or(credential.priority);
        let next_enabled = enabled.unwrap_or(credential.enabled);
        let next_expires_at = expires_at.unwrap_or(credential.expires_at);
        if !self
            .store
            .update_credential_controls(
                &credential.id,
                next_priority,
                next_enabled,
                next_expires_at,
            )
            .await?
        {
            return Err(AppError::NotFound(format!(
                "credential '{credential_id}' on provider '{}'",
                provider.name
            )));
        }
        self.store
            .list_credentials_by_provider(&provider.id)
            .await?
            .into_iter()
            .find(|item| item.id == credential_id)
            .ok_or_else(|| {
                AppError::NotFound(format!(
                    "credential '{credential_id}' on provider '{}'",
                    provider.name
                ))
            })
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

    pub async fn set_provider_enabled(
        &self,
        name: &str,
        enabled: bool,
    ) -> Result<Provider, AppError> {
        let provider = self.get_provider(name).await?;
        if !self
            .store
            .set_provider_enabled(&provider.id, enabled)
            .await?
        {
            return Err(AppError::NotFound(format!("provider '{name}'")));
        }
        self.get_provider(name).await
    }

    pub async fn update_provider(
        &self,
        name: &str,
        input: UpdateProviderInput,
    ) -> Result<Provider, AppError> {
        let mut provider = self.get_provider(name).await?;
        if let Some(display_name) = input.display_name {
            provider.display_name = Some(display_name);
        }
        if let Some(base_url) = input.base_url {
            provider.base_url = normalize_base_url(&base_url)?;
        }
        if let Some(auth_type) = input.auth_type {
            provider.auth_type = auth_type;
        }
        if let Some(auth_header) = input.auth_header {
            provider.auth_header = Some(auth_header);
        } else if provider.auth_type == AuthType::Header && provider.auth_header.is_none() {
            provider.auth_header = Some(if provider.kind == ProviderKind::Gemini {
                "x-goog-api-key".to_string()
            } else if provider.kind.is_anthropic() {
                "x-api-key".to_string()
            } else if provider.kind == ProviderKind::AzureOpenAi {
                "api-key".to_string()
            } else {
                "x-api-key".to_string()
            });
        }
        if let Some(headers) = input.headers {
            provider.settings.headers = headers;
        }
        if let Some(api_version) = input.api_version {
            provider.settings.api_version = Some(api_version);
        }
        if let Some(azure_resource) = input.azure_resource {
            provider.settings.azure_resource = Some(azure_resource);
        }
        if let Some(enabled) = input.enabled {
            provider.enabled = enabled;
        }
        let (api_version, azure_resource) = validate_azure_provider_config(
            provider.kind,
            &provider.base_url,
            provider.auth_type,
            provider.auth_header.as_deref(),
            provider.settings.api_version.take(),
            provider.settings.azure_resource.take(),
        )?;
        provider.settings.api_version = api_version;
        provider.settings.azure_resource = azure_resource;
        provider.updated_at = now();
        if !self.store.update_provider(&provider).await? {
            return Err(AppError::NotFound(format!("provider '{name}'")));
        }
        self.get_provider(name).await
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
        if provider.kind == ProviderKind::AzureOpenAi {
            validate_azure_deployment_name(&upstream_model_id)?;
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
                let remote_id = remote.id;
                let metadata = remote.metadata;
                let preset = find_model_preset(provider.kind, &remote_id);
                let enriched_metadata = catalog_metadata(metadata, preset.as_ref());
                let model = Model {
                    id: format!("{}/{}", provider.name, remote_id),
                    provider_id: provider.id.clone(),
                    upstream_model_id: remote_id.clone(),
                    display_name: remote.display_name.or(Some(remote_id.clone())),
                    capabilities: preset
                        .as_ref()
                        .map(|item| item.capabilities.clone())
                        .unwrap_or_else(|| discovered_capabilities(&remote_id, &enriched_metadata)),
                    context_window: preset.as_ref().and_then(|item| item.context_window),
                    max_output_tokens: preset.as_ref().and_then(|item| item.max_output_tokens),
                    pricing: preset.as_ref().and_then(|item| item.pricing.clone()),
                    enabled: true,
                    source: if preset.is_some() {
                        ModelSource::Builtin
                    } else {
                        ModelSource::Discovered
                    },
                    metadata: enriched_metadata,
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

    pub async fn apply_model_catalog(
        &self,
        provider_name: Option<&str>,
    ) -> Result<ModelCatalogApplyResult, AppError> {
        let providers = match provider_name {
            Some(name) => vec![self.get_provider(name).await?],
            None => self.list_providers().await?,
        };
        let mut result = ModelCatalogApplyResult {
            catalog_version: MODEL_CATALOG_VERSION.to_string(),
            scanned: 0,
            matched: 0,
            updated: 0,
            skipped_manual: 0,
            unknown: 0,
        };
        for provider in providers {
            let models = self.list_models(Some(&provider.name)).await?;
            for mut model in models {
                result.scanned += 1;
                if model.source == ModelSource::Manual {
                    result.skipped_manual += 1;
                    continue;
                }
                let Some(preset) = find_model_preset(provider.kind, &model.upstream_model_id)
                else {
                    result.unknown += 1;
                    continue;
                };
                result.matched += 1;
                model.capabilities = preset.capabilities.clone();
                model.context_window = preset.context_window.or(model.context_window);
                model.max_output_tokens = preset.max_output_tokens.or(model.max_output_tokens);
                model.pricing = preset.pricing.clone().or(model.pricing);
                model.source = ModelSource::Builtin;
                model.metadata = catalog_metadata(model.metadata, Some(&preset));
                if self.store.update_model(&model).await? {
                    result.updated += 1;
                }
            }
        }
        Ok(result)
    }

    pub async fn probe_model_catalog(
        &self,
        provider_name: Option<&str>,
    ) -> Result<Vec<ModelCatalogProbeResult>, AppError> {
        let providers = match provider_name {
            Some(name) => vec![self.get_provider(name).await?],
            None => self.list_providers().await?,
        };
        let client = self.provider_client()?;
        let mut results = Vec::new();
        for provider in providers {
            let secret = self.provider_secret(&provider).await?;
            let remote_models = client.list_models(&provider, secret.as_deref()).await?;
            let models = remote_models
                .into_iter()
                .map(|remote| {
                    let preset = find_model_preset(provider.kind, &remote.id);
                    ModelCatalogProbeModel {
                        upstream_model_id: remote.id,
                        preset_id: preset.as_ref().map(|item| item.id.clone()),
                        family: preset.as_ref().map(|item| item.family.clone()),
                        known: preset.is_some(),
                    }
                })
                .collect();
            results.push(ModelCatalogProbeResult {
                provider: provider.name,
                provider_kind: provider.kind,
                models,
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
        input
            .parameter_policy
            .validate()
            .map_err(AppError::InvalidInput)?;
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
            budget: input.budget,
            parameter_policy: input.parameter_policy,
            expires_at: input.expires_at,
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

    pub async fn get_key(&self, id: &str) -> Result<ApiKey, AppError> {
        self.store
            .get_api_key(id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("API key '{id}'")))
    }

    /// Persist an already-merged API key update.
    pub async fn update_key(&self, key: &ApiKey) -> Result<ApiKey, AppError> {
        key.parameter_policy
            .validate()
            .map_err(AppError::InvalidInput)?;
        if !self.store.update_api_key(key).await? {
            return Err(AppError::NotFound(format!("API key '{}'", key.id)));
        }
        self.store
            .get_api_key(&key.id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("API key '{}'", key.id)))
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

    // ----- observability and control-plane helpers -----

    pub async fn list_request_logs(
        &self,
        filter: &RequestLogFilter,
    ) -> Result<Vec<RequestLog>, AppError> {
        Ok(self.store.list_request_logs(filter).await?)
    }

    pub async fn list_audit_logs(
        &self,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<AuditLog>, AppError> {
        Ok(self.store.list_audit_logs(limit, offset).await?)
    }

    pub async fn prune_observability(&self, retention_days: u32) -> Result<PruneStats, AppError> {
        Ok(self.store.prune_observability(retention_days).await?)
    }

    pub async fn usage_breakdowns(
        &self,
    ) -> Result<(Vec<UsageBreakdownRow>, Vec<UsageBreakdownRow>), AppError> {
        Ok((
            self.store.usage_by_model().await?,
            self.store.usage_by_api_key().await?,
        ))
    }

    pub async fn remove_model(&self, id: &str) -> Result<(), AppError> {
        if !self.store.delete_model(id).await? {
            return Err(AppError::NotFound(format!("model '{id}'")));
        }
        Ok(())
    }

    // ----- registered tools and approval runs -----

    pub async fn register_tool(
        &self,
        input: RegisterToolInput,
    ) -> Result<RegisteredTool, AppError> {
        let name = input.name.trim().to_string();
        validate_tool_name(&name)?;
        validate_tool_parameters(&input.parameters)?;
        if self
            .store
            .get_registered_tool_by_name(&name)
            .await?
            .is_some()
        {
            return Err(AppError::AlreadyExists(format!(
                "tool '{name}' already exists"
            )));
        }
        let callback_token_hash = input
            .callback_token
            .as_deref()
            .map(str::trim)
            .filter(|token| !token.is_empty())
            .map(hash_secret);
        let timestamp = now();
        let tool = RegisteredTool {
            id: new_id(),
            name,
            description: input.description,
            parameters: input.parameters,
            callback_token_hash,
            enabled: true,
            created_at: timestamp,
            updated_at: timestamp,
        };
        self.store.insert_registered_tool(&tool).await?;
        Ok(tool)
    }

    pub async fn list_tools(&self) -> Result<Vec<RegisteredTool>, AppError> {
        Ok(self.store.list_registered_tools().await?)
    }

    pub async fn get_tool(&self, name: &str) -> Result<RegisteredTool, AppError> {
        self.store
            .get_registered_tool_by_name(name)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("tool '{name}'")))
    }

    pub async fn update_tool(
        &self,
        name: &str,
        input: UpdateToolInput,
    ) -> Result<RegisteredTool, AppError> {
        let mut tool = self.get_tool(name).await?;
        if let Some(description) = input.description {
            tool.description = Some(description);
        }
        if let Some(parameters) = input.parameters {
            validate_tool_parameters(&parameters)?;
            tool.parameters = parameters;
        }
        if let Some(enabled) = input.enabled {
            tool.enabled = enabled;
        }
        if let Some(callback_token) = input.callback_token {
            tool.callback_token_hash = callback_token
                .as_deref()
                .map(str::trim)
                .filter(|token| !token.is_empty())
                .map(hash_secret);
        }
        tool.updated_at = now();
        if !self.store.update_registered_tool(&tool).await? {
            return Err(AppError::NotFound(format!("tool '{name}'")));
        }
        self.get_tool(name).await
    }

    pub async fn remove_tool(&self, name: &str) -> Result<(), AppError> {
        let tool = self.get_tool(name).await?;
        if !self.store.delete_registered_tool(&tool.id).await? {
            return Err(AppError::NotFound(format!("tool '{name}'")));
        }
        Ok(())
    }

    pub async fn list_tool_runs(
        &self,
        response_id: Option<&str>,
        status: Option<ToolRunStatus>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<ToolRun>, AppError> {
        self.store.expire_tool_runs().await?;
        Ok(self
            .store
            .list_tool_runs(response_id, status, limit, offset)
            .await?)
    }

    // ----- export / import -----

    /// Export control-plane configuration (providers, credentials metadata, models, virtual models,
    /// route targets). API key plaintext can never be exported; only metadata is included.
    pub async fn export_control_plane(&self, include_secrets: bool) -> Result<Value, AppError> {
        let providers = self.store.list_providers().await?;
        let mut provider_map: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        let mut exported_providers = Vec::new();
        for provider in &providers {
            provider_map.insert(provider.id.clone(), provider.name.clone());
            let credentials = self
                .store
                .list_credentials_by_provider(&provider.id)
                .await?;
            let mut exported_credentials = Vec::new();
            for credential in credentials {
                let mut entry = json!({
                    "label": credential.label,
                    "priority": credential.priority,
                    "enabled": credential.enabled,
                    "expires_at": credential.expires_at,
                });
                if include_secrets {
                    let secret = if let Some(vault) = &self.vault {
                        vault.decrypt(&credential.secret_encrypted).ok()
                    } else {
                        None
                    };
                    if let Some(secret) = secret {
                        entry["secret"] = json!(secret);
                    }
                }
                exported_credentials.push(entry);
            }
            exported_providers.push(json!({
                "name": provider.name,
                "kind": provider.kind.as_str(),
                "display_name": provider.display_name,
                "base_url": provider.base_url,
                "auth_type": provider.auth_type.as_str(),
                "auth_header": provider.auth_header,
                "headers": provider.settings.headers,
                "api_version": provider.settings.api_version,
                "azure_resource": provider.settings.azure_resource,
                "enabled": provider.enabled,
                "credentials": exported_credentials,
            }));
        }

        let tools = self.store.list_registered_tools().await?;
        let exported_tools: Vec<Value> = tools
            .iter()
            .map(|tool| {
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.parameters,
                    "enabled": tool.enabled,
                })
            })
            .collect();

        let models = self.store.list_models(None).await?;
        let exported_models: Vec<Value> = models
            .iter()
            .map(|model| {
                json!({
                    "id": model.id,
                    "provider": provider_map.get(&model.provider_id).cloned().unwrap_or_default(),
                    "upstream_model_id": model.upstream_model_id,
                    "display_name": model.display_name,
                    "capabilities": model.capabilities,
                    "context_window": model.context_window,
                    "max_output_tokens": model.max_output_tokens,
                    "pricing": model.pricing,
                    "enabled": model.enabled,
                    "source": model.source.as_str(),
                    "metadata": model.metadata,
                })
            })
            .collect();

        let virtual_models = self.store.list_virtual_models().await?;
        let exported_virtual: Vec<Value> = virtual_models
            .iter()
            .map(|virtual_model| {
                json!({
                    "id": virtual_model.id,
                    "display_name": virtual_model.display_name,
                    "description": virtual_model.description,
                    "strategy": virtual_model.strategy.as_str(),
                    "enabled": virtual_model.enabled,
                    "constraints": virtual_model.constraints,
                    "parameter_policy": virtual_model.parameter_policy,
                    "metadata": virtual_model.metadata,
                })
            })
            .collect();

        let targets = self.store.list_all_route_targets().await?;
        let exported_targets: Vec<Value> = targets
            .iter()
            .map(|target| {
                json!({
                    "virtual_model": target.virtual_model_id,
                    "model": target.model_id,
                    "priority": target.priority,
                    "weight": target.weight,
                    "enabled": target.enabled,
                    "constraints": target.constraints,
                    "conditions": target.conditions,
                })
            })
            .collect();

        let api_keys = self.store.list_api_keys().await?;
        let exported_keys: Vec<Value> = api_keys
            .iter()
            .map(|key| {
                let mut entry = json!({
                    "name": key.name,
                    "key_prefix": key.key_prefix,
                    "scopes": key.scopes,
                    "allowed_models": key.allowed_models,
                    "rpm_limit": key.rpm_limit,
                    "tpm_limit": key.tpm_limit,
                    "concurrency_limit": key.concurrency_limit,
                    "budget": key.budget,
                    "parameter_policy": key.parameter_policy,
                    "expires_at": key.expires_at,
                    "enabled": key.enabled,
                });
                if include_secrets {
                    entry["id"] = json!(key.id);
                    entry["key_hash"] = json!(key.key_hash);
                    entry["created_at"] = json!(key.created_at);
                }
                entry
            })
            .collect();

        Ok(json!({
            "version": 1,
            "exported_at": now(),
            "providers": exported_providers,
            "tools": exported_tools,
            "models": exported_models,
            "virtual_models": exported_virtual,
            "route_targets": exported_targets,
            "api_keys": exported_keys,
        }))
    }

    /// Import control-plane entries, skipping anything that already exists.
    pub async fn import_control_plane(
        &mut self,
        bundle: &Value,
    ) -> Result<ImportSummary, AppError> {
        let mut summary = ImportSummary::default();
        let mut provider_ids: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();

        let providers = bundle
            .get("providers")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for entry in providers {
            let Some(name) = entry.get("name").and_then(Value::as_str) else {
                summary.skipped += 1;
                continue;
            };
            let provider = match self.get_provider(name).await {
                Ok(existing) => {
                    summary.skipped += 1;
                    existing
                }
                Err(AppError::NotFound(_)) => {
                    let kind = entry
                        .get("kind")
                        .and_then(Value::as_str)
                        .unwrap_or("openai_compatible")
                        .parse::<ProviderKind>()
                        .map_err(AppError::InvalidInput)?;
                    let auth_type = entry
                        .get("auth_type")
                        .and_then(Value::as_str)
                        .map(str::parse::<AuthType>)
                        .transpose()
                        .map_err(AppError::InvalidInput)?
                        .unwrap_or_else(|| default_auth_type(kind));
                    let headers: std::collections::BTreeMap<String, String> = entry
                        .get("headers")
                        .cloned()
                        .map(serde_json::from_value)
                        .transpose()
                        .map_err(|err| AppError::InvalidInput(format!("invalid headers: {err}")))?
                        .unwrap_or_default();
                    let base_url = entry
                        .get("base_url")
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            AppError::InvalidInput(format!("provider '{name}' has no base_url"))
                        })?
                        .to_string();
                    match self
                        .add_provider(
                            AddProviderInput {
                                name: name.to_string(),
                                kind,
                                display_name: entry
                                    .get("display_name")
                                    .and_then(Value::as_str)
                                    .map(ToString::to_string),
                                base_url,
                                auth_type,
                                auth_header: entry
                                    .get("auth_header")
                                    .and_then(Value::as_str)
                                    .map(ToString::to_string),
                                headers,
                                api_version: entry
                                    .get("api_version")
                                    .and_then(Value::as_str)
                                    .map(ToString::to_string),
                                azure_resource: entry
                                    .get("azure_resource")
                                    .and_then(Value::as_str)
                                    .map(ToString::to_string),
                            },
                            None,
                        )
                        .await
                    {
                        Ok(provider) => {
                            summary.providers_created += 1;
                            provider
                        }
                        Err(err) => {
                            summary.errors.push(format!("provider '{name}': {err}"));
                            summary.skipped += 1;
                            continue;
                        }
                    }
                }
                Err(err) => {
                    summary.errors.push(format!("provider '{name}': {err}"));
                    summary.skipped += 1;
                    continue;
                }
            };
            if let Some(enabled) = entry.get("enabled").and_then(Value::as_bool) {
                if !enabled {
                    let _ = self.store.set_provider_enabled(&provider.id, false).await;
                }
            }
            provider_ids.insert(name.to_string(), provider.id.clone());

            if let Some(credentials) = entry.get("credentials").and_then(Value::as_array) {
                for credential in credentials {
                    let label = credential
                        .get("label")
                        .and_then(Value::as_str)
                        .unwrap_or("default");
                    let Some(secret) = credential.get("secret").and_then(Value::as_str) else {
                        summary.secrets_skipped += 1;
                        continue;
                    };
                    let priority = credential
                        .get("priority")
                        .and_then(Value::as_i64)
                        .unwrap_or(100) as i32;
                    match self
                        .add_credential(&provider, label, secret, priority)
                        .await
                    {
                        Ok(_) => summary.credentials_created += 1,
                        Err(AppError::AlreadyExists(_)) => summary.skipped += 1,
                        Err(err) => summary
                            .errors
                            .push(format!("credential '{label}' on '{name}': {err}")),
                    }
                }
            }
        }

        // Registered tools. Callback tokens are intentionally not exportable.
        let tools = bundle
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for entry in tools {
            let Some(name) = entry.get("name").and_then(Value::as_str) else {
                summary.skipped += 1;
                continue;
            };
            if self
                .store
                .get_registered_tool_by_name(name)
                .await?
                .is_some()
            {
                summary.skipped += 1;
                continue;
            }
            let parameters = entry
                .get("parameters")
                .cloned()
                .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
            match self
                .register_tool(RegisterToolInput {
                    name: name.to_string(),
                    description: entry
                        .get("description")
                        .and_then(Value::as_str)
                        .map(ToString::to_string),
                    parameters,
                    callback_token: None,
                })
                .await
            {
                Ok(tool) => {
                    if entry.get("enabled").and_then(Value::as_bool) == Some(false) {
                        let _ = self
                            .update_tool(
                                &tool.name,
                                UpdateToolInput {
                                    description: None,
                                    parameters: None,
                                    callback_token: None,
                                    enabled: Some(false),
                                },
                            )
                            .await;
                    }
                    summary.tools_created += 1;
                }
                Err(err) => {
                    summary.errors.push(format!("tool '{name}': {err}"));
                    summary.skipped += 1;
                }
            }
        }

        // Models
        let models = bundle
            .get("models")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for entry in models {
            let Some(provider_name) = entry.get("provider").and_then(Value::as_str) else {
                summary.skipped += 1;
                continue;
            };
            let Some(provider_id) = provider_ids.get(provider_name).cloned() else {
                summary
                    .errors
                    .push(format!("model for unknown provider '{provider_name}'"));
                summary.skipped += 1;
                continue;
            };
            let Some(id) = entry.get("id").and_then(Value::as_str) else {
                summary.skipped += 1;
                continue;
            };
            if self.store.get_model(id).await?.is_some() {
                summary.skipped += 1;
                continue;
            }
            let Some(upstream_model_id) = entry.get("upstream_model_id").and_then(Value::as_str)
            else {
                summary.skipped += 1;
                continue;
            };
            let capabilities: Capabilities = entry
                .get("capabilities")
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|err| AppError::InvalidInput(format!("invalid capabilities: {err}")))?
                .unwrap_or_default();
            let pricing: Option<Pricing> = entry
                .get("pricing")
                .filter(|value| !value.is_null())
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|err| AppError::InvalidInput(format!("invalid pricing: {err}")))?;
            let source = entry
                .get("source")
                .and_then(Value::as_str)
                .and_then(|value| value.parse::<ModelSource>().ok())
                .unwrap_or(ModelSource::Manual);
            let ts = now();
            let model = Model {
                id: id.to_string(),
                provider_id,
                upstream_model_id: upstream_model_id.to_string(),
                display_name: entry
                    .get("display_name")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                capabilities,
                context_window: entry
                    .get("context_window")
                    .and_then(Value::as_u64)
                    .map(|value| value as u32),
                max_output_tokens: entry
                    .get("max_output_tokens")
                    .and_then(Value::as_u64)
                    .map(|value| value as u32),
                pricing,
                enabled: entry
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
                source,
                metadata: entry.get("metadata").cloned().unwrap_or(Value::Null),
                created_at: ts,
                updated_at: ts,
            };
            match self.store.insert_model(&model).await {
                Ok(()) => summary.models_created += 1,
                Err(err) => summary.errors.push(format!("model '{id}': {err}")),
            }
        }

        // Virtual models
        let virtual_models = bundle
            .get("virtual_models")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for entry in virtual_models {
            let Some(name) = entry.get("id").and_then(Value::as_str) else {
                summary.skipped += 1;
                continue;
            };
            if self.store.get_virtual_model(name).await?.is_some() {
                summary.skipped += 1;
                continue;
            }
            let strategy = entry
                .get("strategy")
                .and_then(Value::as_str)
                .and_then(|value| value.parse::<RoutingStrategy>().ok())
                .unwrap_or(RoutingStrategy::Failover);
            let constraints = parse_policy_value::<RoutingConstraints>(&entry, "constraints")?;
            constraints.validate().map_err(AppError::InvalidInput)?;
            let parameter_policy =
                parse_policy_value::<ParameterPolicy>(&entry, "parameter_policy")?;
            parameter_policy
                .validate()
                .map_err(AppError::InvalidInput)?;
            match self
                .add_virtual_model(AddVirtualModelInput {
                    name: name.to_string(),
                    display_name: entry
                        .get("display_name")
                        .and_then(Value::as_str)
                        .map(ToString::to_string),
                    description: entry
                        .get("description")
                        .and_then(Value::as_str)
                        .map(ToString::to_string),
                    strategy,
                    constraints,
                    parameter_policy,
                })
                .await
            {
                Ok(_) => summary.virtual_models_created += 1,
                Err(err) => summary
                    .errors
                    .push(format!("virtual model '{name}': {err}")),
            }
        }

        // Route targets
        let targets = bundle
            .get("route_targets")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for entry in targets {
            let Some(virtual_model) = entry.get("virtual_model").and_then(Value::as_str) else {
                summary.skipped += 1;
                continue;
            };
            let Some(model_id) = entry.get("model").and_then(Value::as_str) else {
                summary.skipped += 1;
                continue;
            };
            let priority = entry.get("priority").and_then(Value::as_i64).unwrap_or(1) as i32;
            let weight = entry.get("weight").and_then(Value::as_u64).unwrap_or(1) as u32;
            let constraints = parse_policy_value::<RoutingConstraints>(&entry, "constraints")?;
            constraints.validate().map_err(AppError::InvalidInput)?;
            match self
                .add_route_target(AddRouteTargetInput {
                    virtual_model: virtual_model.to_string(),
                    model_id: model_id.to_string(),
                    priority,
                    weight: weight.max(1),
                    constraints,
                    conditions: parse_policy_value::<RouteTargetConditions>(&entry, "conditions")?,
                })
                .await
            {
                Ok(_) => summary.route_targets_created += 1,
                Err(AppError::AlreadyExists(_)) => summary.skipped += 1,
                Err(err) => summary.errors.push(format!(
                    "route target '{model_id}' on '{virtual_model}': {err}"
                )),
            }
        }

        // API keys can only be restored when the export explicitly included their
        // non-plaintext verifier. A metadata-only export cannot create a usable key.
        let api_keys = bundle
            .get("api_keys")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for entry in api_keys {
            let name = entry
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("unnamed");
            let Some(key_hash) = entry.get("key_hash").and_then(Value::as_str) else {
                summary.skipped += 1;
                summary.errors.push(format!(
                    "API key '{name}' was skipped because the export did not include its verifier; re-create it or export with include_secrets"
                ));
                continue;
            };
            let existing_by_id = match entry.get("id").and_then(Value::as_str) {
                Some(id) => self.store.get_api_key(id).await?,
                None => None,
            };
            let existing_by_hash = self.store.find_api_key_by_hash(key_hash).await?;
            if existing_by_id.is_some() || existing_by_hash.is_some() {
                summary.skipped += 1;
                continue;
            }
            let Some(key_prefix) = entry.get("key_prefix").and_then(Value::as_str) else {
                summary.skipped += 1;
                summary
                    .errors
                    .push(format!("API key '{name}' has no key_prefix"));
                continue;
            };
            let scopes = entry
                .get("scopes")
                .cloned()
                .map(serde_json::from_value::<Vec<String>>)
                .transpose()
                .map_err(|err| {
                    AppError::InvalidInput(format!("invalid scopes for API key '{name}': {err}"))
                })?
                .unwrap_or_else(|| vec!["models".to_string(), "chat".to_string()]);
            let allowed_models = entry
                .get("allowed_models")
                .cloned()
                .filter(|value| !value.is_null())
                .map(serde_json::from_value::<Vec<String>>)
                .transpose()
                .map_err(|err| {
                    AppError::InvalidInput(format!(
                        "invalid allowed_models for API key '{name}': {err}"
                    ))
                })?;
            let budget = entry
                .get("budget")
                .cloned()
                .map(serde_json::from_value::<Budget>)
                .transpose()
                .map_err(|err| {
                    AppError::InvalidInput(format!("invalid budget for API key '{name}': {err}"))
                })?
                .unwrap_or_default();
            let parameter_policy =
                parse_policy_value::<ParameterPolicy>(&entry, "parameter_policy")?;
            parameter_policy
                .validate()
                .map_err(AppError::InvalidInput)?;
            let expires_at = entry
                .get("expires_at")
                .cloned()
                .filter(|value| !value.is_null())
                .map(serde_json::from_value::<DateTime<Utc>>)
                .transpose()
                .map_err(|err| {
                    AppError::InvalidInput(format!(
                        "invalid expires_at for API key '{name}': {err}"
                    ))
                })?;
            let ts = now();
            let key = ApiKey {
                id: entry
                    .get("id")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
                    .unwrap_or_else(new_id),
                name: name.to_string(),
                key_prefix: key_prefix.to_string(),
                key_hash: key_hash.to_string(),
                scopes,
                allowed_models,
                rpm_limit: entry
                    .get("rpm_limit")
                    .and_then(Value::as_u64)
                    .map(|value| value as u32),
                tpm_limit: entry.get("tpm_limit").and_then(Value::as_u64),
                concurrency_limit: entry
                    .get("concurrency_limit")
                    .and_then(Value::as_u64)
                    .map(|value| value as u32),
                budget,
                parameter_policy,
                expires_at,
                enabled: entry
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
                last_used_at: None,
                created_at: ts,
                updated_at: ts,
            };
            match self.store.insert_api_key(&key).await {
                Ok(()) => summary.api_keys_created += 1,
                Err(err) => summary.errors.push(format!("API key '{name}': {err}")),
            }
        }

        Ok(summary)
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
        input
            .constraints
            .validate()
            .map_err(AppError::InvalidInput)?;
        input
            .parameter_policy
            .validate()
            .map_err(AppError::InvalidInput)?;
        let ts = now();
        let virtual_model = VirtualModel {
            id: name.clone(),
            display_name: input.display_name.or(Some(name)),
            description: input.description,
            strategy: input.strategy,
            enabled: true,
            constraints: input.constraints,
            parameter_policy: input.parameter_policy,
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

    pub async fn update_virtual_model(
        &self,
        input: UpdateVirtualModelInput,
    ) -> Result<VirtualModel, AppError> {
        let mut virtual_model = self.get_virtual_model(&input.name).await?;
        if let Some(display_name) = input.display_name {
            virtual_model.display_name = Some(display_name);
        }
        if let Some(description) = input.description {
            virtual_model.description = Some(description);
        }
        if let Some(strategy) = input.strategy {
            virtual_model.strategy = strategy;
        }
        if let Some(enabled) = input.enabled {
            virtual_model.enabled = enabled;
        }
        if let Some(constraints) = input.constraints {
            constraints.validate().map_err(AppError::InvalidInput)?;
            virtual_model.constraints = constraints;
        }
        if let Some(parameter_policy) = input.parameter_policy {
            parameter_policy
                .validate()
                .map_err(AppError::InvalidInput)?;
            virtual_model.parameter_policy = parameter_policy;
        }
        if !self.store.update_virtual_model(&virtual_model).await? {
            return Err(AppError::NotFound(format!(
                "virtual model '{}'",
                input.name
            )));
        }
        self.get_virtual_model(&input.name).await
    }

    pub async fn remove_credential(
        &self,
        provider_name: &str,
        credential_id: &str,
    ) -> Result<(), AppError> {
        let provider = self.get_provider(provider_name).await?;
        let credentials = self
            .store
            .list_credentials_by_provider(&provider.id)
            .await?;
        if !credentials
            .iter()
            .any(|credential| credential.id == credential_id)
        {
            return Err(AppError::NotFound(format!(
                "credential '{credential_id}' on provider '{}'",
                provider.name
            )));
        }
        if !self.store.delete_credential(credential_id).await? {
            return Err(AppError::NotFound(format!(
                "credential '{credential_id}' on provider '{}'",
                provider.name
            )));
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
        input
            .constraints
            .validate()
            .map_err(AppError::InvalidInput)?;
        input
            .conditions
            .validate()
            .map_err(AppError::InvalidInput)?;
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
            constraints: input.constraints,
            conditions: input.conditions,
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
        constraints: Option<RoutingConstraints>,
        conditions: Option<RouteTargetConditions>,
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
        let constraints = constraints.unwrap_or(target.constraints);
        constraints.validate().map_err(AppError::InvalidInput)?;
        let conditions = conditions.unwrap_or(target.conditions);
        conditions.validate().map_err(AppError::InvalidInput)?;
        self.store
            .update_route_target(
                &target.id,
                priority,
                weight,
                enabled,
                &constraints,
                &conditions,
            )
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
        if let Some(images) = input.images {
            model.capabilities.images = images;
        }
        if let Some(image_edit) = input.image_edit {
            model.capabilities.image_edit = image_edit;
        }
        if let Some(image_variation) = input.image_variation {
            model.capabilities.image_variation = image_variation;
        }
        if let Some(audio) = input.audio {
            model.capabilities.audio = audio;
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
    pub api_version: Option<String>,
    pub azure_resource: Option<String>,
}

pub struct UpdateProviderInput {
    pub display_name: Option<String>,
    pub base_url: Option<String>,
    pub auth_type: Option<AuthType>,
    pub auth_header: Option<String>,
    pub headers: Option<std::collections::BTreeMap<String, String>>,
    pub api_version: Option<String>,
    pub azure_resource: Option<String>,
    pub enabled: Option<bool>,
}

pub struct RegisterToolInput {
    pub name: String,
    pub description: Option<String>,
    pub parameters: Value,
    pub callback_token: Option<String>,
}

pub struct UpdateToolInput {
    pub description: Option<String>,
    pub parameters: Option<Value>,
    pub callback_token: Option<Option<String>>,
    pub enabled: Option<bool>,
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

#[derive(Debug, Clone, serde::Serialize)]
pub struct ModelCatalogApplyResult {
    pub catalog_version: String,
    pub scanned: usize,
    pub matched: usize,
    pub updated: usize,
    pub skipped_manual: usize,
    pub unknown: usize,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ModelCatalogProbeModel {
    pub upstream_model_id: String,
    pub preset_id: Option<String>,
    pub family: Option<String>,
    pub known: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ModelCatalogProbeResult {
    pub provider: String,
    pub provider_kind: ProviderKind,
    pub models: Vec<ModelCatalogProbeModel>,
}

pub struct CreateKeyInput {
    pub name: String,
    pub allowed_models: Option<Vec<String>>,
    pub rpm_limit: Option<u32>,
    pub tpm_limit: Option<u64>,
    pub concurrency_limit: Option<u32>,
    pub budget: Budget,
    pub parameter_policy: ParameterPolicy,
    pub expires_at: Option<chrono::DateTime<chrono::Utc>>,
    pub scopes: Option<Vec<String>>,
}

pub struct CreatedKey {
    pub api_key: ApiKey,
    pub plaintext: String,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ImportSummary {
    pub providers_created: usize,
    pub credentials_created: usize,
    pub tools_created: usize,
    pub models_created: usize,
    pub virtual_models_created: usize,
    pub route_targets_created: usize,
    pub api_keys_created: usize,
    pub skipped: usize,
    pub secrets_skipped: usize,
    pub errors: Vec<String>,
}

pub struct AddVirtualModelInput {
    pub name: String,
    pub display_name: Option<String>,
    pub description: Option<String>,
    pub strategy: RoutingStrategy,
    pub constraints: RoutingConstraints,
    pub parameter_policy: ParameterPolicy,
}

pub struct UpdateVirtualModelInput {
    pub name: String,
    pub display_name: Option<String>,
    pub description: Option<String>,
    pub strategy: Option<RoutingStrategy>,
    pub enabled: Option<bool>,
    pub constraints: Option<RoutingConstraints>,
    pub parameter_policy: Option<ParameterPolicy>,
}

pub struct AddRouteTargetInput {
    pub virtual_model: String,
    pub model_id: String,
    pub priority: i32,
    pub weight: u32,
    pub constraints: RoutingConstraints,
    pub conditions: RouteTargetConditions,
}

pub struct UpdateModelInput {
    pub model_id: String,
    pub display_name: Option<String>,
    pub enabled: Option<bool>,
    pub tools: Option<bool>,
    pub vision: Option<bool>,
    pub streaming: Option<bool>,
    pub images: Option<bool>,
    pub image_edit: Option<bool>,
    pub image_variation: Option<bool>,
    pub audio: Option<bool>,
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

fn parse_policy_value<T>(entry: &Value, field: &str) -> Result<T, AppError>
where
    T: DeserializeOwned + Default,
{
    let value = entry
        .get(field)
        .cloned()
        .filter(|value| !value.is_null())
        .map(serde_json::from_value)
        .transpose()
        .map_err(|err| AppError::InvalidInput(format!("invalid {field}: {err}")))?;
    Ok(value.unwrap_or_default())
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

fn validate_azure_provider_config(
    kind: ProviderKind,
    base_url: &str,
    auth_type: AuthType,
    auth_header: Option<&str>,
    api_version: Option<String>,
    azure_resource: Option<String>,
) -> Result<(Option<String>, Option<String>), AppError> {
    if kind != ProviderKind::AzureOpenAi {
        if azure_resource.is_some() {
            return Err(AppError::InvalidInput(
                "azure_resource is only valid for azure_openai providers".to_string(),
            ));
        }
        return Ok((api_version, None));
    }
    if !base_url.starts_with("https://") {
        return Err(AppError::InvalidInput(
            "Azure OpenAI base URL must use https://".to_string(),
        ));
    }
    let rest = base_url.strip_prefix("https://").unwrap_or_default();
    let authority = rest.split('/').next().unwrap_or_default();
    if authority.is_empty() || authority.contains('?') || authority.contains('#') {
        return Err(AppError::InvalidInput(
            "Azure OpenAI base URL must include a valid resource host".to_string(),
        ));
    }
    let path = &rest[authority.len()..];
    if !path.is_empty() && path != "/openai" {
        return Err(AppError::InvalidInput(
            "Azure OpenAI base URL must be the resource root or end with /openai".to_string(),
        ));
    }
    if auth_type != AuthType::Header
        || !auth_header
            .unwrap_or_default()
            .eq_ignore_ascii_case("api-key")
    {
        return Err(AppError::InvalidInput(
            "Azure OpenAI providers must use the api-key header authentication".to_string(),
        ));
    }
    let api_version = api_version
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| AZURE_DEFAULT_API_VERSION.to_string());
    if api_version.len() > 64
        || !api_version
            .chars()
            .all(|character| character.is_ascii_graphic() || character == ' ')
        || api_version.contains('?')
        || api_version.contains('&')
        || api_version.contains('#')
    {
        return Err(AppError::InvalidInput(
            "Azure OpenAI api_version must be a printable value without query delimiters"
                .to_string(),
        ));
    }
    let azure_resource = azure_resource
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    if let Some(resource) = &azure_resource {
        validate_azure_resource_name(resource)?;
        let host = authority.split(':').next().unwrap_or(authority);
        if let Some(prefix) = host.strip_suffix(".openai.azure.com") {
            if !prefix.is_empty() && prefix != resource {
                return Err(AppError::InvalidInput(
                    "azure_resource must match the resource host in the Azure base URL".to_string(),
                ));
            }
        }
    }
    Ok((Some(api_version), azure_resource))
}

fn validate_azure_resource_name(resource: &str) -> Result<(), AppError> {
    if resource.is_empty()
        || resource.len() > 63
        || !resource
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '-')
        || !resource
            .chars()
            .next()
            .is_some_and(|character| character.is_ascii_alphanumeric())
        || !resource
            .chars()
            .last()
            .is_some_and(|character| character.is_ascii_alphanumeric())
    {
        return Err(AppError::InvalidInput(
            "azure_resource must be 1-63 characters using letters, digits, or '-' and start/end alphanumeric"
                .to_string(),
        ));
    }
    Ok(())
}

fn validate_azure_deployment_name(name: &str) -> Result<(), AppError> {
    if name.is_empty()
        || name.len() > 128
        || !name.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
        })
        || !name
            .chars()
            .next()
            .is_some_and(|character| character.is_ascii_alphanumeric())
    {
        return Err(AppError::InvalidInput(
            "Azure deployment name must be 1-128 characters using letters, digits, '-', '_' or '.' and start alphanumeric"
                .to_string(),
        ));
    }
    Ok(())
}

fn validate_tool_name(name: &str) -> Result<(), AppError> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '-'))
        || !name
            .chars()
            .next()
            .is_some_and(|character| character.is_ascii_alphanumeric() || character == '_')
    {
        return Err(AppError::InvalidInput(
            "tool name must be 1-64 characters using letters, digits, '_' or '-' and start with a letter, digit, or '_'"
                .to_string(),
        ));
    }
    Ok(())
}

fn validate_tool_parameters(parameters: &Value) -> Result<(), AppError> {
    if !parameters.is_object() {
        return Err(AppError::InvalidInput(
            "tool parameters must be a JSON Schema object".to_string(),
        ));
    }
    if json_exceeds_nesting_depth(parameters, MAX_JSON_NESTING_DEPTH) {
        return Err(AppError::InvalidInput(
            "tool parameters exceed the maximum JSON nesting depth".to_string(),
        ));
    }
    if let Some(schema_type) = parameters.get("type") {
        if schema_type.as_str() != Some("object") {
            return Err(AppError::InvalidInput(
                "tool parameters schema 'type' must be 'object'".to_string(),
            ));
        }
    }
    Ok(())
}

pub fn default_auth_type(kind: ProviderKind) -> AuthType {
    match kind {
        ProviderKind::Ollama => AuthType::None,
        ProviderKind::Anthropic | ProviderKind::Gemini | ProviderKind::AzureOpenAi => {
            AuthType::Header
        }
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
                    api_version: None,
                    azure_resource: None,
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
                    api_version: None,
                    azure_resource: None,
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
                budget: Budget::default(),
                parameter_policy: ParameterPolicy::default(),
                expires_at: None,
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
                    api_version: None,
                    azure_resource: None,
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
                    api_version: None,
                    azure_resource: None,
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
                api_version: None,
                azure_resource: None,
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
        let embedding = models
            .iter()
            .find(|m| m.id == "mock/text-embedding-3-small")
            .expect("embedding model");
        assert!(embedding.capabilities.embeddings);
        assert!(!embedding.capabilities.chat);
        let image = models
            .iter()
            .find(|m| m.id == "mock/dall-e-3")
            .expect("image model");
        assert!(image.capabilities.images);
        assert!(!image.capabilities.image_edit);
        assert!(!image.capabilities.image_variation);
        assert!(!image.capabilities.chat);
        let audio = models
            .iter()
            .find(|m| m.id == "mock/whisper-1")
            .expect("audio model");
        assert!(audio.capabilities.audio);
        assert!(!audio.capabilities.chat);
        let speech = models
            .iter()
            .find(|m| m.id == "mock/tts-1")
            .expect("speech model");
        assert!(speech.capabilities.audio);
        assert!(!speech.capabilities.chat);
        assert_eq!(
            models
                .iter()
                .find(|model| model.id == "mock/mock-model")
                .expect("unknown model")
                .source,
            ModelSource::Discovered
        );
        assert!(models.iter().all(|model| {
            if model.id == "mock/mock-model" || model.id == "mock/mock-model-2" {
                model.source == ModelSource::Discovered
            } else {
                model.source == ModelSource::Builtin
            }
        }));

        let tested = app.test_provider("mock").await.expect("test provider");
        assert!(!tested.is_empty());
        mock.shutdown().await;
    }

    #[tokio::test]
    async fn model_catalog_enriches_discovered_models_and_preserves_manual_models() {
        let dir = tempfile::tempdir().expect("tempdir");
        let loaded = loaded_with_file_key(dir.path());
        init(loaded.clone()).await.expect("init");
        let app = App::open(loaded).await.expect("open");
        let provider = app
            .add_provider(
                AddProviderInput {
                    name: "openai".to_string(),
                    kind: ProviderKind::OpenAi,
                    display_name: None,
                    base_url: "https://api.openai.com/v1".to_string(),
                    auth_type: AuthType::Bearer,
                    auth_header: None,
                    headers: BTreeMap::new(),
                    api_version: None,
                    azure_resource: None,
                },
                None,
            )
            .await
            .expect("provider");
        let ts = now();
        for (upstream_id, source, pricing) in [
            ("gpt-4.1", ModelSource::Discovered, None),
            ("future-model", ModelSource::Discovered, None),
            (
                "gpt-4o",
                ModelSource::Manual,
                Some(Pricing {
                    currency: "EUR".to_string(),
                    input_per_million: 9.0,
                    output_per_million: 10.0,
                    cached_input_per_million: None,
                }),
            ),
        ] {
            app.store
                .insert_model(&Model {
                    id: format!("openai/{upstream_id}"),
                    provider_id: provider.id.clone(),
                    upstream_model_id: upstream_id.to_string(),
                    display_name: Some(upstream_id.to_string()),
                    capabilities: Capabilities::default(),
                    context_window: None,
                    max_output_tokens: None,
                    pricing,
                    enabled: true,
                    source,
                    metadata: json!({}),
                    created_at: ts,
                    updated_at: ts,
                })
                .await
                .expect("model");
        }

        let result = app.apply_model_catalog(None).await.expect("apply catalog");
        assert_eq!(result.catalog_version, MODEL_CATALOG_VERSION);
        assert_eq!(result.scanned, 3);
        assert_eq!(result.matched, 1);
        assert_eq!(result.updated, 1);
        assert_eq!(result.skipped_manual, 1);
        assert_eq!(result.unknown, 1);

        let builtin = app
            .store
            .get_model("openai/gpt-4.1")
            .await
            .expect("get builtin")
            .expect("builtin exists");
        assert_eq!(builtin.source, ModelSource::Builtin);
        assert_eq!(builtin.context_window, Some(128_000));
        assert_eq!(
            builtin.pricing.expect("builtin pricing").input_per_million,
            2.0
        );

        let manual = app
            .store
            .get_model("openai/gpt-4o")
            .await
            .expect("get manual")
            .expect("manual exists");
        assert_eq!(manual.source, ModelSource::Manual);
        assert_eq!(manual.pricing.expect("manual pricing").currency, "EUR");

        let unknown = app
            .store
            .get_model("openai/future-model")
            .await
            .expect("get unknown")
            .expect("unknown exists");
        assert_eq!(unknown.pricing, None);
        assert_eq!(unknown.source, ModelSource::Discovered);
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
                    api_version: None,
                    azure_resource: None,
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
                api_version: None,
                azure_resource: None,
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
                constraints: RoutingConstraints::default(),
                parameter_policy: ParameterPolicy::default(),
            })
            .await
            .expect("add virtual");
        assert_eq!(virtual_model.id, "coding");
        assert_eq!(virtual_model.constraints, RoutingConstraints::default());

        let constrained = app
            .update_virtual_model(UpdateVirtualModelInput {
                name: "coding".to_string(),
                display_name: None,
                description: None,
                strategy: None,
                enabled: None,
                constraints: Some(RoutingConstraints {
                    min_context_window: Some(8_192),
                    provider_allow: Some(vec!["anthropic-main".to_string()]),
                    provider_deny: vec![],
                }),
                parameter_policy: None,
            })
            .await
            .expect("update virtual constraints");
        assert_eq!(constrained.constraints.min_context_window, Some(8_192));

        let duplicate = app
            .add_virtual_model(AddVirtualModelInput {
                name: "coding".to_string(),
                display_name: None,
                description: None,
                strategy: RoutingStrategy::Failover,
                constraints: RoutingConstraints::default(),
                parameter_policy: ParameterPolicy::default(),
            })
            .await;
        assert!(matches!(duplicate, Err(AppError::AlreadyExists(_))));

        let invalid = app
            .add_virtual_model(AddVirtualModelInput {
                name: "Bad/Name".to_string(),
                display_name: None,
                description: None,
                strategy: RoutingStrategy::Failover,
                constraints: RoutingConstraints::default(),
                parameter_policy: ParameterPolicy::default(),
            })
            .await;
        assert!(matches!(invalid, Err(AppError::InvalidInput(_))));

        let _primary = app
            .add_route_target(AddRouteTargetInput {
                virtual_model: "coding".to_string(),
                model_id: "anthropic-main/claude-sonnet-4-5".to_string(),
                priority: 1,
                weight: 1,
                constraints: RoutingConstraints::default(),
                conditions: RouteTargetConditions::default(),
            })
            .await
            .expect("primary target");
        let secondary = app
            .add_route_target(AddRouteTargetInput {
                virtual_model: "coding".to_string(),
                model_id: "openai-main/gpt-4.1".to_string(),
                priority: 2,
                weight: 2,
                constraints: RoutingConstraints::default(),
                conditions: RouteTargetConditions::default(),
            })
            .await
            .expect("secondary target");

        let duplicate_target = app
            .add_route_target(AddRouteTargetInput {
                virtual_model: "coding".to_string(),
                model_id: "openai-main/gpt-4.1".to_string(),
                priority: 1,
                weight: 1,
                constraints: RoutingConstraints::default(),
                conditions: RouteTargetConditions::default(),
            })
            .await;
        assert!(matches!(duplicate_target, Err(AppError::AlreadyExists(_))));

        let missing_model = app
            .add_route_target(AddRouteTargetInput {
                virtual_model: "coding".to_string(),
                model_id: "openai-main/missing".to_string(),
                priority: 1,
                weight: 1,
                constraints: RoutingConstraints::default(),
                conditions: RouteTargetConditions::default(),
            })
            .await;
        assert!(matches!(missing_model, Err(AppError::NotFound(_))));

        let zero_weight = app
            .add_route_target(AddRouteTargetInput {
                virtual_model: "coding".to_string(),
                model_id: "openai-main/gpt-4.1".to_string(),
                priority: 1,
                weight: 0,
                constraints: RoutingConstraints::default(),
                conditions: RouteTargetConditions::default(),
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
            .update_route_target(
                &secondary.id,
                Some(1),
                Some(5),
                None,
                Some(RoutingConstraints {
                    min_context_window: Some(16_384),
                    provider_allow: Some(vec!["openai-main".to_string()]),
                    provider_deny: vec![],
                }),
                Some(RouteTargetConditions {
                    user: Some("engineering".to_string()),
                    max_tokens_min: Some(8),
                    max_tokens_max: Some(128),
                    ..RouteTargetConditions::default()
                }),
            )
            .await
            .expect("update target");
        assert_eq!(updated.weight, 5);
        assert_eq!(updated.priority, 1);
        assert_eq!(updated.constraints.min_context_window, Some(16_384));
        assert_eq!(updated.conditions.user.as_deref(), Some("engineering"));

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
                images: None,
                image_edit: None,
                image_variation: None,
                audio: None,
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
                images: None,
                image_edit: None,
                image_variation: None,
                audio: None,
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
