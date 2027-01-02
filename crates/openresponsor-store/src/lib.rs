use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use chrono::{DateTime, Utc};
use openresponsor_core::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::{FromRow, SqlitePool};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Sqlx(#[from] sqlx::Error),
    #[error("database migration error: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),
    #[error("failed to create data directory {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("stored data is invalid: {0}")]
    InvalidData(String),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Clone)]
pub struct Store {
    pool: SqlitePool,
}

static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

#[derive(Debug, Clone, Default)]
pub struct RequestLogFilter {
    pub api_key_id: Option<String>,
    pub model: Option<String>,
    pub status: Option<i32>,
    pub since: Option<DateTime<Utc>>,
    pub limit: i64,
    pub offset: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct UsageBreakdownRow {
    pub key: Option<String>,
    pub requests: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cost_micros: i64,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct PruneStats {
    pub request_logs_deleted: u64,
    pub usage_records_deleted: u64,
    pub response_states_deleted: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MigrationInfo {
    pub version: i64,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MigrationStatus {
    pub current_version: Option<i64>,
    pub latest_version: Option<i64>,
    pub expected: Vec<MigrationInfo>,
    pub applied: Vec<MigrationInfo>,
    pub pending: Vec<MigrationInfo>,
    pub unexpected: Vec<MigrationInfo>,
    pub failed: Vec<MigrationInfo>,
    pub compatible: bool,
}

#[derive(Debug, FromRow)]
struct MigrationRow {
    version: i64,
    description: String,
    success: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponseState {
    pub id: String,
    pub api_key_id: String,
    pub created_at: DateTime<Utc>,
    pub model: String,
    pub status: String,
    pub previous_response_id: Option<String>,
    pub conversation_id: Option<String>,
    pub output: serde_json::Value,
    pub messages: serde_json::Value,
    pub expires_at: DateTime<Utc>,
}

impl Store {
    pub async fn connect(path: &Path) -> Result<Self, StoreError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| StoreError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(5)
            .connect_with(options)
            .await?;
        Self::from_pool(pool).await
    }

    pub async fn in_memory() -> Result<Self, StoreError> {
        let options = SqliteConnectOptions::from_str("sqlite::memory:")?.foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;
        Self::from_pool(pool).await
    }

    async fn from_pool(pool: SqlitePool) -> Result<Self, StoreError> {
        MIGRATOR.run(&pool).await?;
        Ok(Self { pool })
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    pub async fn ping(&self) -> Result<(), StoreError> {
        sqlx::query("SELECT 1").fetch_one(&self.pool).await?;
        Ok(())
    }

    pub async fn migration_status(&self) -> Result<MigrationStatus, StoreError> {
        let rows = sqlx::query_as::<_, MigrationRow>(
            "SELECT version, description, success
             FROM _sqlx_migrations
             ORDER BY version",
        )
        .fetch_all(&self.pool)
        .await?;

        let expected: Vec<MigrationInfo> = MIGRATOR
            .iter()
            .map(|migration| MigrationInfo {
                version: migration.version,
                description: migration.description.to_string(),
            })
            .collect();
        let expected_versions: std::collections::BTreeSet<i64> =
            expected.iter().map(|migration| migration.version).collect();
        let applied: Vec<MigrationInfo> = rows
            .iter()
            .filter(|row| row.success != 0 && expected_versions.contains(&row.version))
            .map(|row| MigrationInfo {
                version: row.version,
                description: row.description.clone(),
            })
            .collect();
        let failed: Vec<MigrationInfo> = rows
            .iter()
            .filter(|row| row.success == 0)
            .map(|row| MigrationInfo {
                version: row.version,
                description: row.description.clone(),
            })
            .collect();
        let unexpected: Vec<MigrationInfo> = rows
            .iter()
            .filter(|row| row.success != 0 && !expected_versions.contains(&row.version))
            .map(|row| MigrationInfo {
                version: row.version,
                description: row.description.clone(),
            })
            .collect();
        let applied_versions: std::collections::BTreeSet<i64> =
            applied.iter().map(|migration| migration.version).collect();
        let pending = expected
            .iter()
            .filter(|migration| !applied_versions.contains(&migration.version))
            .cloned()
            .collect::<Vec<_>>();
        let current_version = applied.iter().map(|migration| migration.version).max();
        let latest_version = expected.iter().map(|migration| migration.version).max();
        let compatible =
            failed.is_empty() && unexpected.is_empty() && pending.is_empty() && !applied.is_empty();

        Ok(MigrationStatus {
            current_version,
            latest_version,
            expected,
            applied,
            pending,
            unexpected,
            failed,
            compatible,
        })
    }

    // ----- settings -----

    pub async fn get_setting(&self, key: &str) -> Result<Option<String>, StoreError> {
        let row: Option<(String,)> =
            sqlx::query_as("SELECT value_json FROM settings WHERE key = ?")
                .bind(key)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.map(|(value,)| value))
    }

    pub async fn set_setting(&self, key: &str, value: &str) -> Result<(), StoreError> {
        let now = now();
        sqlx::query(
            "INSERT INTO settings (key, value_json, updated_at) VALUES (?, ?, ?)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
        )
        .bind(key)
        .bind(value)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    // ----- providers -----

    pub async fn insert_provider(&self, provider: &Provider) -> Result<(), StoreError> {
        let settings_json = serde_json::to_string(&provider.settings)?;
        sqlx::query(
            "INSERT INTO providers
             (id, name, kind, display_name, base_url, auth_type, auth_header, settings_json, enabled, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&provider.id)
        .bind(&provider.name)
        .bind(provider.kind.as_str())
        .bind(&provider.display_name)
        .bind(&provider.base_url)
        .bind(provider.auth_type.as_str())
        .bind(&provider.auth_header)
        .bind(settings_json)
        .bind(provider.enabled)
        .bind(provider.created_at)
        .bind(provider.updated_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn list_providers(&self) -> Result<Vec<Provider>, StoreError> {
        let rows = sqlx::query_as::<_, ProviderRow>(
            "SELECT id, name, kind, display_name, base_url, auth_type, auth_header, settings_json, enabled, created_at, updated_at
             FROM providers ORDER BY name",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(Provider::try_from).collect()
    }

    pub async fn get_provider_by_name(&self, name: &str) -> Result<Option<Provider>, StoreError> {
        let row = sqlx::query_as::<_, ProviderRow>(
            "SELECT id, name, kind, display_name, base_url, auth_type, auth_header, settings_json, enabled, created_at, updated_at
             FROM providers WHERE name = ?",
        )
        .bind(name)
        .fetch_optional(&self.pool)
        .await?;
        row.map(Provider::try_from).transpose()
    }

    pub async fn get_provider_by_id(&self, id: &str) -> Result<Option<Provider>, StoreError> {
        let row = sqlx::query_as::<_, ProviderRow>(
            "SELECT id, name, kind, display_name, base_url, auth_type, auth_header, settings_json, enabled, created_at, updated_at
             FROM providers WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(Provider::try_from).transpose()
    }

    pub async fn delete_provider(&self, id: &str) -> Result<bool, StoreError> {
        let result = sqlx::query("DELETE FROM providers WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn set_provider_enabled(&self, id: &str, enabled: bool) -> Result<bool, StoreError> {
        let result = sqlx::query("UPDATE providers SET enabled = ?, updated_at = ? WHERE id = ?")
            .bind(enabled)
            .bind(now())
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn update_provider(&self, provider: &Provider) -> Result<bool, StoreError> {
        let settings_json = serde_json::to_string(&provider.settings)?;
        let result = sqlx::query(
            "UPDATE providers
             SET display_name = ?, base_url = ?, auth_type = ?, auth_header = ?,
                 settings_json = ?, enabled = ?, updated_at = ?
             WHERE id = ?",
        )
        .bind(&provider.display_name)
        .bind(&provider.base_url)
        .bind(provider.auth_type.as_str())
        .bind(&provider.auth_header)
        .bind(settings_json)
        .bind(provider.enabled)
        .bind(provider.updated_at)
        .bind(&provider.id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    // ----- credentials -----

    pub async fn insert_credential(&self, credential: &Credential) -> Result<(), StoreError> {
        let metadata_json = serde_json::to_string(&credential.metadata)?;
        sqlx::query(
            "INSERT INTO credentials
             (id, provider_id, label, secret_encrypted, metadata_json, priority, enabled, expires_at, last_used_at, last_error, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&credential.id)
        .bind(&credential.provider_id)
        .bind(&credential.label)
        .bind(&credential.secret_encrypted)
        .bind(metadata_json)
        .bind(credential.priority as i64)
        .bind(credential.enabled)
        .bind(credential.expires_at)
        .bind(credential.last_used_at)
        .bind(&credential.last_error)
        .bind(credential.created_at)
        .bind(credential.updated_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn list_credentials_by_provider(
        &self,
        provider_id: &str,
    ) -> Result<Vec<Credential>, StoreError> {
        let rows = sqlx::query_as::<_, CredentialRow>(
            "SELECT id, provider_id, label, secret_encrypted, metadata_json, priority, enabled, expires_at, last_used_at, last_error, created_at, updated_at
             FROM credentials WHERE provider_id = ? ORDER BY priority ASC, created_at ASC",
        )
        .bind(provider_id)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(Credential::try_from).collect()
    }

    pub async fn list_enabled_credentials(
        &self,
        provider_id: &str,
    ) -> Result<Vec<Credential>, StoreError> {
        let rows = sqlx::query_as::<_, CredentialRow>(
            "SELECT id, provider_id, label, secret_encrypted, metadata_json, priority, enabled, expires_at, last_used_at, last_error, created_at, updated_at
             FROM credentials WHERE provider_id = ? AND enabled = 1 ORDER BY priority ASC, created_at ASC",
        )
        .bind(provider_id)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(Credential::try_from).collect()
    }

    pub async fn delete_credential(&self, id: &str) -> Result<bool, StoreError> {
        let result = sqlx::query("DELETE FROM credentials WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn update_credential_controls(
        &self,
        id: &str,
        priority: i32,
        enabled: bool,
        expires_at: Option<DateTime<Utc>>,
    ) -> Result<bool, StoreError> {
        let result = sqlx::query(
            "UPDATE credentials
             SET priority = ?, enabled = ?, expires_at = ?, updated_at = ?
             WHERE id = ?",
        )
        .bind(priority as i64)
        .bind(enabled)
        .bind(expires_at)
        .bind(now())
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn update_credential_status(
        &self,
        id: &str,
        last_error: Option<&str>,
        touch_used: bool,
    ) -> Result<(), StoreError> {
        let sanitized_error = last_error.map(openresponsor_core::sanitize_credential_error);
        let now = now();
        if touch_used {
            sqlx::query(
                "UPDATE credentials SET last_error = ?, last_used_at = ?, updated_at = ? WHERE id = ?",
            )
            .bind(sanitized_error.as_deref())
            .bind(now)
            .bind(now)
            .bind(id)
            .execute(&self.pool)
            .await?;
        } else {
            sqlx::query("UPDATE credentials SET last_error = ?, updated_at = ? WHERE id = ?")
                .bind(sanitized_error.as_deref())
                .bind(now)
                .bind(id)
                .execute(&self.pool)
                .await?;
        }
        Ok(())
    }

    // ----- models -----

    pub async fn insert_model(&self, model: &Model) -> Result<(), StoreError> {
        let capabilities_json = serde_json::to_string(&model.capabilities)?;
        let pricing_json = model
            .pricing
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let metadata_json = serde_json::to_string(&model.metadata)?;
        sqlx::query(
            "INSERT INTO models
             (id, provider_id, upstream_model_id, display_name, capabilities_json, context_window, max_output_tokens, pricing_json, enabled, source, metadata_json, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&model.id)
        .bind(&model.provider_id)
        .bind(&model.upstream_model_id)
        .bind(&model.display_name)
        .bind(capabilities_json)
        .bind(model.context_window.map(|v| v as i64))
        .bind(model.max_output_tokens.map(|v| v as i64))
        .bind(pricing_json)
        .bind(model.enabled)
        .bind(model.source.as_str())
        .bind(metadata_json)
        .bind(model.created_at)
        .bind(model.updated_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Insert or refresh a discovered model, never overwriting manual overrides.
    pub async fn upsert_discovered_model(&self, model: &Model) -> Result<(), StoreError> {
        let capabilities_json = serde_json::to_string(&model.capabilities)?;
        let pricing_json = model
            .pricing
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let metadata_json = serde_json::to_string(&model.metadata)?;
        sqlx::query(
            "INSERT INTO models
             (id, provider_id, upstream_model_id, display_name, capabilities_json, context_window, max_output_tokens, pricing_json, enabled, source, metadata_json, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(provider_id, upstream_model_id) DO UPDATE SET
                 display_name = excluded.display_name,
                 capabilities_json = excluded.capabilities_json,
                 context_window = excluded.context_window,
                 max_output_tokens = excluded.max_output_tokens,
                 pricing_json = excluded.pricing_json,
                 metadata_json = excluded.metadata_json,
                 source = excluded.source,
                 updated_at = excluded.updated_at
             WHERE models.source != 'manual'",
        )
        .bind(&model.id)
        .bind(&model.provider_id)
        .bind(&model.upstream_model_id)
        .bind(&model.display_name)
        .bind(capabilities_json)
        .bind(model.context_window.map(|v| v as i64))
        .bind(model.max_output_tokens.map(|v| v as i64))
        .bind(pricing_json)
        .bind(model.enabled)
        .bind(model.source.as_str())
        .bind(metadata_json)
        .bind(model.created_at)
        .bind(model.updated_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn list_models(&self, provider_id: Option<&str>) -> Result<Vec<Model>, StoreError> {
        let rows = match provider_id {
            Some(provider_id) => {
                sqlx::query_as::<_, ModelRow>(
                    "SELECT id, provider_id, upstream_model_id, display_name, capabilities_json, context_window, max_output_tokens, pricing_json, enabled, source, metadata_json, created_at, updated_at
                     FROM models WHERE provider_id = ? ORDER BY id",
                )
                .bind(provider_id)
                .fetch_all(&self.pool)
                .await?
            }
            None => {
                sqlx::query_as::<_, ModelRow>(
                    "SELECT id, provider_id, upstream_model_id, display_name, capabilities_json, context_window, max_output_tokens, pricing_json, enabled, source, metadata_json, created_at, updated_at
                     FROM models ORDER BY id",
                )
                .fetch_all(&self.pool)
                .await?
            }
        };
        rows.into_iter().map(Model::try_from).collect()
    }

    pub async fn get_model(&self, id: &str) -> Result<Option<Model>, StoreError> {
        let row = sqlx::query_as::<_, ModelRow>(
            "SELECT id, provider_id, upstream_model_id, display_name, capabilities_json, context_window, max_output_tokens, pricing_json, enabled, source, metadata_json, created_at, updated_at
             FROM models WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(Model::try_from).transpose()
    }

    pub async fn delete_model(&self, id: &str) -> Result<bool, StoreError> {
        let result = sqlx::query("DELETE FROM models WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn set_model_enabled(&self, id: &str, enabled: bool) -> Result<bool, StoreError> {
        let result = sqlx::query("UPDATE models SET enabled = ?, updated_at = ? WHERE id = ?")
            .bind(enabled)
            .bind(now())
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Update editable metadata/capabilities of an existing model (including manual overrides).
    pub async fn update_model(&self, model: &Model) -> Result<bool, StoreError> {
        let capabilities_json = serde_json::to_string(&model.capabilities)?;
        let pricing_json = model
            .pricing
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let metadata_json = serde_json::to_string(&model.metadata)?;
        let result = sqlx::query(
            "UPDATE models SET display_name = ?, capabilities_json = ?, context_window = ?, max_output_tokens = ?, pricing_json = ?, enabled = ?, source = ?, metadata_json = ?, updated_at = ? WHERE id = ?",
        )
        .bind(&model.display_name)
        .bind(capabilities_json)
        .bind(model.context_window.map(|v| v as i64))
        .bind(model.max_output_tokens.map(|v| v as i64))
        .bind(pricing_json)
        .bind(model.enabled)
        .bind(model.source.as_str())
        .bind(metadata_json)
        .bind(now())
        .bind(&model.id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    // ----- virtual models and route targets -----

    pub async fn insert_virtual_model(&self, model: &VirtualModel) -> Result<(), StoreError> {
        let metadata_json = serde_json::to_string(&model.metadata)?;
        let constraints_json = serde_json::to_string(&model.constraints)?;
        let parameter_policy_json = serde_json::to_string(&model.parameter_policy)?;
        sqlx::query(
            "INSERT INTO virtual_models
             (id, display_name, description, strategy, enabled, constraints_json, parameter_policy_json, metadata_json, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&model.id)
        .bind(&model.display_name)
        .bind(&model.description)
        .bind(model.strategy.as_str())
        .bind(model.enabled)
        .bind(constraints_json)
        .bind(parameter_policy_json)
        .bind(metadata_json)
        .bind(model.created_at)
        .bind(model.updated_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn list_virtual_models(&self) -> Result<Vec<VirtualModel>, StoreError> {
        let rows = sqlx::query_as::<_, VirtualModelRow>(
            "SELECT id, display_name, description, strategy, enabled, constraints_json, parameter_policy_json, metadata_json, created_at, updated_at
             FROM virtual_models ORDER BY id",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(VirtualModel::try_from).collect()
    }

    pub async fn get_virtual_model(&self, id: &str) -> Result<Option<VirtualModel>, StoreError> {
        let row = sqlx::query_as::<_, VirtualModelRow>(
            "SELECT id, display_name, description, strategy, enabled, constraints_json, parameter_policy_json, metadata_json, created_at, updated_at
             FROM virtual_models WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(VirtualModel::try_from).transpose()
    }

    pub async fn delete_virtual_model(&self, id: &str) -> Result<bool, StoreError> {
        let result = sqlx::query("DELETE FROM virtual_models WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn update_virtual_model(&self, model: &VirtualModel) -> Result<bool, StoreError> {
        let metadata_json = serde_json::to_string(&model.metadata)?;
        let constraints_json = serde_json::to_string(&model.constraints)?;
        let parameter_policy_json = serde_json::to_string(&model.parameter_policy)?;
        let result = sqlx::query(
            "UPDATE virtual_models
             SET display_name = ?, description = ?, strategy = ?, enabled = ?, constraints_json = ?, parameter_policy_json = ?, metadata_json = ?, updated_at = ?
             WHERE id = ?",
        )
        .bind(&model.display_name)
        .bind(&model.description)
        .bind(model.strategy.as_str())
        .bind(model.enabled)
        .bind(constraints_json)
        .bind(parameter_policy_json)
        .bind(metadata_json)
        .bind(now())
        .bind(&model.id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn set_virtual_model_enabled(
        &self,
        id: &str,
        enabled: bool,
    ) -> Result<bool, StoreError> {
        let result =
            sqlx::query("UPDATE virtual_models SET enabled = ?, updated_at = ? WHERE id = ?")
                .bind(enabled)
                .bind(now())
                .bind(id)
                .execute(&self.pool)
                .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn insert_route_target(&self, target: &RouteTarget) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO route_targets
             (id, virtual_model_id, model_id, priority, weight, enabled, constraints_json, conditions_json, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&target.id)
        .bind(&target.virtual_model_id)
        .bind(&target.model_id)
        .bind(target.priority)
        .bind(target.weight as i64)
        .bind(target.enabled)
        .bind(serde_json::to_string(&target.constraints)?)
        .bind(serde_json::to_string(&target.conditions)?)
        .bind(target.created_at)
        .bind(target.updated_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn list_route_targets(
        &self,
        virtual_model_id: &str,
    ) -> Result<Vec<RouteTarget>, StoreError> {
        let rows = sqlx::query_as::<_, RouteTargetRow>(
            "SELECT id, virtual_model_id, model_id, priority, weight, enabled, constraints_json, conditions_json, created_at, updated_at
             FROM route_targets WHERE virtual_model_id = ? ORDER BY priority ASC, created_at ASC, id ASC",
        )
        .bind(virtual_model_id)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(RouteTarget::try_from).collect()
    }

    pub async fn list_all_route_targets(&self) -> Result<Vec<RouteTarget>, StoreError> {
        let rows = sqlx::query_as::<_, RouteTargetRow>(
            "SELECT id, virtual_model_id, model_id, priority, weight, enabled, constraints_json, conditions_json, created_at, updated_at
             FROM route_targets ORDER BY virtual_model_id ASC, priority ASC, id ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(RouteTarget::try_from).collect()
    }

    pub async fn get_route_target(&self, id: &str) -> Result<Option<RouteTarget>, StoreError> {
        let row = sqlx::query_as::<_, RouteTargetRow>(
            "SELECT id, virtual_model_id, model_id, priority, weight, enabled, constraints_json, conditions_json, created_at, updated_at
             FROM route_targets WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(RouteTarget::try_from).transpose()
    }

    pub async fn delete_route_target(&self, id: &str) -> Result<bool, StoreError> {
        let result = sqlx::query("DELETE FROM route_targets WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn delete_route_target_by_model(
        &self,
        virtual_model_id: &str,
        model_id: &str,
    ) -> Result<bool, StoreError> {
        let result =
            sqlx::query("DELETE FROM route_targets WHERE virtual_model_id = ? AND model_id = ?")
                .bind(virtual_model_id)
                .bind(model_id)
                .execute(&self.pool)
                .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn set_route_target_enabled(
        &self,
        id: &str,
        enabled: bool,
    ) -> Result<bool, StoreError> {
        let result =
            sqlx::query("UPDATE route_targets SET enabled = ?, updated_at = ? WHERE id = ?")
                .bind(enabled)
                .bind(now())
                .bind(id)
                .execute(&self.pool)
                .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn update_route_target(
        &self,
        id: &str,
        priority: i32,
        weight: u32,
        enabled: bool,
        constraints: &openresponsor_core::RoutingConstraints,
        conditions: &openresponsor_core::RouteTargetConditions,
    ) -> Result<bool, StoreError> {
        let result = sqlx::query(
            "UPDATE route_targets SET priority = ?, weight = ?, enabled = ?, constraints_json = ?, conditions_json = ?, updated_at = ? WHERE id = ?",
        )
        .bind(priority)
        .bind(weight as i64)
        .bind(enabled)
        .bind(serde_json::to_string(constraints)?)
        .bind(serde_json::to_string(conditions)?)
        .bind(now())
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    // ----- API keys -----

    pub async fn insert_api_key(&self, key: &ApiKey) -> Result<(), StoreError> {
        let scopes_json = serde_json::to_string(&key.scopes)?;
        let allowed_models_json = key
            .allowed_models
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let budget_json = serde_json::to_string(&key.budget)?;
        let parameter_policy_json = serde_json::to_string(&key.parameter_policy)?;
        sqlx::query(
            "INSERT INTO api_keys
             (id, name, key_prefix, key_hash, scopes_json, allowed_models_json, rpm_limit, tpm_limit, concurrency_limit, budget_json, parameter_policy_json, expires_at, enabled, last_used_at, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&key.id)
        .bind(&key.name)
        .bind(&key.key_prefix)
        .bind(&key.key_hash)
        .bind(scopes_json)
        .bind(allowed_models_json)
        .bind(key.rpm_limit.map(|v| v as i64))
        .bind(key.tpm_limit.map(|v| v as i64))
        .bind(key.concurrency_limit.map(|v| v as i64))
        .bind(budget_json)
        .bind(parameter_policy_json)
        .bind(key.expires_at)
        .bind(key.enabled)
        .bind(key.last_used_at)
        .bind(key.created_at)
        .bind(key.updated_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn find_api_key_by_hash(&self, hash: &str) -> Result<Option<ApiKey>, StoreError> {
        let row = sqlx::query_as::<_, ApiKeyRow>(
            "SELECT id, name, key_prefix, key_hash, scopes_json, allowed_models_json, rpm_limit, tpm_limit, concurrency_limit, budget_json, parameter_policy_json, expires_at, enabled, last_used_at, created_at, updated_at
             FROM api_keys WHERE key_hash = ?",
        )
        .bind(hash)
        .fetch_optional(&self.pool)
        .await?;
        row.map(ApiKey::try_from).transpose()
    }

    pub async fn get_api_key(&self, id: &str) -> Result<Option<ApiKey>, StoreError> {
        let row = sqlx::query_as::<_, ApiKeyRow>(
            "SELECT id, name, key_prefix, key_hash, scopes_json, allowed_models_json, rpm_limit, tpm_limit, concurrency_limit, budget_json, parameter_policy_json, expires_at, enabled, last_used_at, created_at, updated_at
             FROM api_keys WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(ApiKey::try_from).transpose()
    }

    pub async fn list_api_keys(&self) -> Result<Vec<ApiKey>, StoreError> {
        let rows = sqlx::query_as::<_, ApiKeyRow>(
            "SELECT id, name, key_prefix, key_hash, scopes_json, allowed_models_json, rpm_limit, tpm_limit, concurrency_limit, budget_json, parameter_policy_json, expires_at, enabled, last_used_at, created_at, updated_at
             FROM api_keys ORDER BY created_at",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(ApiKey::try_from).collect()
    }

    /// Update mutable API key settings (everything except id, prefix, hash and timestamps).
    pub async fn update_api_key(&self, key: &ApiKey) -> Result<bool, StoreError> {
        let scopes_json = serde_json::to_string(&key.scopes)?;
        let allowed_models_json = key
            .allowed_models
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let budget_json = serde_json::to_string(&key.budget)?;
        let parameter_policy_json = serde_json::to_string(&key.parameter_policy)?;
        let result = sqlx::query(
            "UPDATE api_keys SET name = ?, scopes_json = ?, allowed_models_json = ?, rpm_limit = ?, tpm_limit = ?, concurrency_limit = ?, budget_json = ?, parameter_policy_json = ?, expires_at = ?, enabled = ?, updated_at = ? WHERE id = ?",
        )
        .bind(&key.name)
        .bind(scopes_json)
        .bind(allowed_models_json)
        .bind(key.rpm_limit.map(|v| v as i64))
        .bind(key.tpm_limit.map(|v| v as i64))
        .bind(key.concurrency_limit.map(|v| v as i64))
        .bind(budget_json)
        .bind(parameter_policy_json)
        .bind(key.expires_at)
        .bind(key.enabled)
        .bind(now())
        .bind(&key.id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn set_api_key_enabled(&self, id: &str, enabled: bool) -> Result<bool, StoreError> {
        let result = sqlx::query("UPDATE api_keys SET enabled = ?, updated_at = ? WHERE id = ?")
            .bind(enabled)
            .bind(now())
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn touch_api_key(&self, id: &str) -> Result<(), StoreError> {
        let now = now();
        sqlx::query("UPDATE api_keys SET last_used_at = ?, updated_at = ? WHERE id = ?")
            .bind(now)
            .bind(now)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // ----- Responses state -----

    pub async fn insert_response_state(&self, state: &ResponseState) -> Result<(), StoreError> {
        if !state.messages.is_array() {
            return Err(StoreError::InvalidData(
                "response state messages must be an array".to_string(),
            ));
        }
        let output_json = serde_json::to_string(&state.output)?;
        let messages_json = serde_json::to_string(&state.messages)?;
        sqlx::query(
            "INSERT INTO response_states
             (id, api_key_id, created_at, model, status, previous_response_id, conversation_id, output_json, messages_json, expires_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(id, api_key_id) DO UPDATE SET
                 created_at = excluded.created_at,
                 model = excluded.model,
                 status = excluded.status,
                 previous_response_id = excluded.previous_response_id,
                 conversation_id = excluded.conversation_id,
                 output_json = excluded.output_json,
                 messages_json = excluded.messages_json,
                 expires_at = excluded.expires_at",
        )
        .bind(&state.id)
        .bind(&state.api_key_id)
        .bind(state.created_at)
        .bind(&state.model)
        .bind(&state.status)
        .bind(&state.previous_response_id)
        .bind(&state.conversation_id)
        .bind(output_json)
        .bind(messages_json)
        .bind(state.expires_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Load a response only when it belongs to the requesting API key and has not expired.
    pub async fn get_response_state(
        &self,
        id: &str,
        api_key_id: &str,
    ) -> Result<Option<ResponseState>, StoreError> {
        let row = sqlx::query_as::<_, ResponseStateRow>(
            "SELECT id, api_key_id, created_at, model, status, previous_response_id,
                    conversation_id, output_json, messages_json, expires_at
             FROM response_states
             WHERE id = ? AND api_key_id = ? AND expires_at > ?",
        )
        .bind(id)
        .bind(api_key_id)
        .bind(now())
        .fetch_optional(&self.pool)
        .await?;
        row.map(ResponseState::try_from).transpose()
    }

    /// Delete a response only when it belongs to the requesting API key.
    pub async fn delete_response_state(
        &self,
        id: &str,
        api_key_id: &str,
    ) -> Result<bool, StoreError> {
        let result = sqlx::query(
            "DELETE FROM response_states
             WHERE id = ? AND api_key_id = ? AND expires_at > ?",
        )
        .bind(id)
        .bind(api_key_id)
        .bind(now())
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn delete_expired_response_states(&self) -> Result<u64, StoreError> {
        let result = sqlx::query("DELETE FROM response_states WHERE expires_at <= ?")
            .bind(now())
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected())
    }

    // ----- Registered tools and approval runs -----

    pub async fn insert_registered_tool(&self, tool: &RegisteredTool) -> Result<(), StoreError> {
        let parameters_json = serde_json::to_string(&tool.parameters)?;
        sqlx::query(
            "INSERT INTO registered_tools
             (id, name, description, parameters_json, callback_token_hash, enabled, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&tool.id)
        .bind(&tool.name)
        .bind(&tool.description)
        .bind(parameters_json)
        .bind(&tool.callback_token_hash)
        .bind(tool.enabled)
        .bind(tool.created_at)
        .bind(tool.updated_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn update_registered_tool(&self, tool: &RegisteredTool) -> Result<bool, StoreError> {
        let parameters_json = serde_json::to_string(&tool.parameters)?;
        let result = sqlx::query(
            "UPDATE registered_tools
             SET name = ?, description = ?, parameters_json = ?, callback_token_hash = ?,
                 enabled = ?, updated_at = ?
             WHERE id = ?",
        )
        .bind(&tool.name)
        .bind(&tool.description)
        .bind(parameters_json)
        .bind(&tool.callback_token_hash)
        .bind(tool.enabled)
        .bind(tool.updated_at)
        .bind(&tool.id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn list_registered_tools(&self) -> Result<Vec<RegisteredTool>, StoreError> {
        let rows = sqlx::query_as::<_, RegisteredToolRow>(
            "SELECT id, name, description, parameters_json, callback_token_hash, enabled,
                    created_at, updated_at
             FROM registered_tools
             ORDER BY name",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(RegisteredTool::try_from).collect()
    }

    pub async fn get_registered_tool_by_name(
        &self,
        name: &str,
    ) -> Result<Option<RegisteredTool>, StoreError> {
        let row = sqlx::query_as::<_, RegisteredToolRow>(
            "SELECT id, name, description, parameters_json, callback_token_hash, enabled,
                    created_at, updated_at
             FROM registered_tools
             WHERE name = ?",
        )
        .bind(name)
        .fetch_optional(&self.pool)
        .await?;
        row.map(RegisteredTool::try_from).transpose()
    }

    pub async fn get_registered_tool(
        &self,
        id: &str,
    ) -> Result<Option<RegisteredTool>, StoreError> {
        let row = sqlx::query_as::<_, RegisteredToolRow>(
            "SELECT id, name, description, parameters_json, callback_token_hash, enabled,
                    created_at, updated_at
             FROM registered_tools
             WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(RegisteredTool::try_from).transpose()
    }

    pub async fn delete_registered_tool(&self, id: &str) -> Result<bool, StoreError> {
        let result = sqlx::query("DELETE FROM registered_tools WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn insert_tool_run(&self, run: &ToolRun) -> Result<bool, StoreError> {
        let arguments_json = serde_json::to_string(&run.arguments)?;
        let output_json = run.output.as_ref().map(serde_json::to_string).transpose()?;
        let result = sqlx::query(
            "INSERT OR IGNORE INTO tool_runs
             (id, response_id, api_key_id, tool_id, call_id, tool_name, arguments_json, status,
              output_json, rejection_reason, expires_at, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&run.id)
        .bind(&run.response_id)
        .bind(&run.api_key_id)
        .bind(&run.tool_id)
        .bind(&run.call_id)
        .bind(&run.tool_name)
        .bind(arguments_json)
        .bind(run.status.as_str())
        .bind(output_json)
        .bind(&run.rejection_reason)
        .bind(run.expires_at)
        .bind(run.created_at)
        .bind(run.updated_at)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn get_tool_run(&self, id: &str) -> Result<Option<ToolRun>, StoreError> {
        let row = sqlx::query_as::<_, ToolRunRow>(
            "SELECT id, response_id, api_key_id, tool_id, call_id, tool_name, arguments_json,
                    status, output_json, rejection_reason, expires_at, created_at, updated_at
             FROM tool_runs
             WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(ToolRun::try_from).transpose()
    }

    pub async fn get_tool_run_for_call(
        &self,
        response_id: &str,
        api_key_id: &str,
        call_id: &str,
    ) -> Result<Option<ToolRun>, StoreError> {
        let row = sqlx::query_as::<_, ToolRunRow>(
            "SELECT id, response_id, api_key_id, tool_id, call_id, tool_name, arguments_json,
                    status, output_json, rejection_reason, expires_at, created_at, updated_at
             FROM tool_runs
             WHERE response_id = ? AND api_key_id = ? AND call_id = ?",
        )
        .bind(response_id)
        .bind(api_key_id)
        .bind(call_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(ToolRun::try_from).transpose()
    }

    pub async fn list_tool_runs(
        &self,
        response_id: Option<&str>,
        status: Option<ToolRunStatus>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<ToolRun>, StoreError> {
        let rows = match (response_id, status) {
            (Some(response_id), Some(status)) => {
                sqlx::query_as::<_, ToolRunRow>(
                    "SELECT id, response_id, api_key_id, tool_id, call_id, tool_name, arguments_json,
                            status, output_json, rejection_reason, expires_at, created_at, updated_at
                     FROM tool_runs
                     WHERE response_id = ? AND status = ?
                     ORDER BY created_at DESC LIMIT ? OFFSET ?",
                )
                .bind(response_id)
                .bind(status.as_str())
                .bind(limit)
                .bind(offset)
                .fetch_all(&self.pool)
                .await?
            }
            (Some(response_id), None) => {
                sqlx::query_as::<_, ToolRunRow>(
                    "SELECT id, response_id, api_key_id, tool_id, call_id, tool_name, arguments_json,
                            status, output_json, rejection_reason, expires_at, created_at, updated_at
                     FROM tool_runs
                     WHERE response_id = ?
                     ORDER BY created_at DESC LIMIT ? OFFSET ?",
                )
                .bind(response_id)
                .bind(limit)
                .bind(offset)
                .fetch_all(&self.pool)
                .await?
            }
            (None, Some(status)) => {
                sqlx::query_as::<_, ToolRunRow>(
                    "SELECT id, response_id, api_key_id, tool_id, call_id, tool_name, arguments_json,
                            status, output_json, rejection_reason, expires_at, created_at, updated_at
                     FROM tool_runs
                     WHERE status = ?
                     ORDER BY created_at DESC LIMIT ? OFFSET ?",
                )
                .bind(status.as_str())
                .bind(limit)
                .bind(offset)
                .fetch_all(&self.pool)
                .await?
            }
            (None, None) => {
                sqlx::query_as::<_, ToolRunRow>(
                    "SELECT id, response_id, api_key_id, tool_id, call_id, tool_name, arguments_json,
                            status, output_json, rejection_reason, expires_at, created_at, updated_at
                     FROM tool_runs
                     ORDER BY created_at DESC LIMIT ? OFFSET ?",
                )
                .bind(limit)
                .bind(offset)
                .fetch_all(&self.pool)
                .await?
            }
        };
        rows.into_iter().map(ToolRun::try_from).collect()
    }

    pub async fn list_tool_runs_for_key(
        &self,
        response_id: &str,
        api_key_id: &str,
        status: ToolRunStatus,
    ) -> Result<Vec<ToolRun>, StoreError> {
        let rows = sqlx::query_as::<_, ToolRunRow>(
            "SELECT id, response_id, api_key_id, tool_id, call_id, tool_name, arguments_json,
                    status, output_json, rejection_reason, expires_at, created_at, updated_at
             FROM tool_runs
             WHERE response_id = ? AND api_key_id = ? AND status = ?
             ORDER BY created_at",
        )
        .bind(response_id)
        .bind(api_key_id)
        .bind(status.as_str())
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(ToolRun::try_from).collect()
    }

    pub async fn expire_tool_runs(&self) -> Result<u64, StoreError> {
        let result = sqlx::query(
            "UPDATE tool_runs
             SET status = 'expired', updated_at = ?
             WHERE expires_at <= ? AND status IN ('pending_approval', 'approved')",
        )
        .bind(now())
        .bind(now())
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }

    pub async fn approve_tool_run(&self, id: &str) -> Result<bool, StoreError> {
        let current = now();
        let result = sqlx::query(
            "UPDATE tool_runs
             SET status = 'approved', updated_at = ?
             WHERE id = ? AND status = 'pending_approval' AND expires_at > ?",
        )
        .bind(current)
        .bind(id)
        .bind(current)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn reject_tool_run(
        &self,
        id: &str,
        reason: Option<&str>,
    ) -> Result<bool, StoreError> {
        let current = now();
        let result = sqlx::query(
            "UPDATE tool_runs
             SET status = 'rejected', rejection_reason = ?, updated_at = ?
             WHERE id = ? AND status IN ('pending_approval', 'approved') AND expires_at > ?",
        )
        .bind(reason)
        .bind(current)
        .bind(id)
        .bind(current)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn submit_tool_run_output(
        &self,
        id: &str,
        output: &Value,
    ) -> Result<bool, StoreError> {
        let current = now();
        let output_json = serde_json::to_string(output)?;
        let result = sqlx::query(
            "UPDATE tool_runs
             SET status = 'output_submitted', output_json = ?, updated_at = ?
             WHERE id = ? AND status = 'approved' AND expires_at > ?",
        )
        .bind(output_json)
        .bind(current)
        .bind(id)
        .bind(current)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn insert_continuation_job(&self, job: &ContinuationJob) -> Result<bool, StoreError> {
        let result = sqlx::query(
            "INSERT OR IGNORE INTO response_continuations
             (id, response_id, api_key_id, api_key_encrypted, status, result_response_id,
              error_code, error_message, expires_at, created_at, updated_at, started_at, completed_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&job.id)
        .bind(&job.response_id)
        .bind(&job.api_key_id)
        .bind(&job.api_key_encrypted)
        .bind(job.status.as_str())
        .bind(&job.result_response_id)
        .bind(&job.error_code)
        .bind(&job.error_message)
        .bind(job.expires_at)
        .bind(job.created_at)
        .bind(job.updated_at)
        .bind(job.started_at)
        .bind(job.completed_at)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn get_continuation_job(
        &self,
        id: &str,
    ) -> Result<Option<ContinuationJob>, StoreError> {
        let row = sqlx::query_as::<_, ContinuationJobRow>(
            "SELECT id, response_id, api_key_id, api_key_encrypted, status, result_response_id,
                    error_code, error_message, expires_at, created_at, updated_at, started_at,
                    completed_at
             FROM response_continuations
             WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(ContinuationJob::try_from).transpose()
    }

    pub async fn get_continuation_job_for_key(
        &self,
        response_id: &str,
        api_key_id: &str,
    ) -> Result<Option<ContinuationJob>, StoreError> {
        let row = sqlx::query_as::<_, ContinuationJobRow>(
            "SELECT id, response_id, api_key_id, api_key_encrypted, status, result_response_id,
                    error_code, error_message, expires_at, created_at, updated_at, started_at,
                    completed_at
             FROM response_continuations
             WHERE response_id = ? AND api_key_id = ?",
        )
        .bind(response_id)
        .bind(api_key_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(ContinuationJob::try_from).transpose()
    }

    pub async fn list_continuation_jobs(
        &self,
        status: Option<ContinuationStatus>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<ContinuationJob>, StoreError> {
        let rows = match status {
            Some(status) => {
                sqlx::query_as::<_, ContinuationJobRow>(
                    "SELECT id, response_id, api_key_id, api_key_encrypted, status,
                            result_response_id, error_code, error_message, expires_at,
                            created_at, updated_at, started_at, completed_at
                     FROM response_continuations
                     WHERE status = ?
                     ORDER BY created_at DESC LIMIT ? OFFSET ?",
                )
                .bind(status.as_str())
                .bind(limit)
                .bind(offset)
                .fetch_all(&self.pool)
                .await?
            }
            None => {
                sqlx::query_as::<_, ContinuationJobRow>(
                    "SELECT id, response_id, api_key_id, api_key_encrypted, status,
                            result_response_id, error_code, error_message, expires_at,
                            created_at, updated_at, started_at, completed_at
                     FROM response_continuations
                     ORDER BY created_at DESC LIMIT ? OFFSET ?",
                )
                .bind(limit)
                .bind(offset)
                .fetch_all(&self.pool)
                .await?
            }
        };
        rows.into_iter().map(ContinuationJob::try_from).collect()
    }

    pub async fn expire_continuation_jobs(&self) -> Result<u64, StoreError> {
        let current = now();
        let result = sqlx::query(
            "UPDATE response_continuations
             SET status = 'expired', updated_at = ?
             WHERE expires_at <= ? AND status IN ('pending', 'running')",
        )
        .bind(current)
        .bind(current)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }

    pub async fn claim_continuation_job(&self, id: &str) -> Result<bool, StoreError> {
        let current = now();
        let result = sqlx::query(
            "UPDATE response_continuations
             SET status = 'running', started_at = ?, updated_at = ?
             WHERE id = ? AND status = 'pending' AND expires_at > ?",
        )
        .bind(current)
        .bind(current)
        .bind(id)
        .bind(current)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn complete_continuation_job(
        &self,
        id: &str,
        result_response_id: &str,
    ) -> Result<bool, StoreError> {
        let current = now();
        let result = sqlx::query(
            "UPDATE response_continuations
             SET status = 'completed', result_response_id = ?, updated_at = ?, completed_at = ?
             WHERE id = ? AND status = 'running'",
        )
        .bind(result_response_id)
        .bind(current)
        .bind(current)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn fail_continuation_job(
        &self,
        id: &str,
        error_code: &str,
        error_message: &str,
    ) -> Result<bool, StoreError> {
        let current = now();
        let result = sqlx::query(
            "UPDATE response_continuations
             SET status = 'failed', error_code = ?, error_message = ?, updated_at = ?, completed_at = ?
             WHERE id = ? AND status = 'running'",
        )
        .bind(error_code)
        .bind(error_message)
        .bind(current)
        .bind(current)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn cancel_continuation_job(&self, id: &str) -> Result<bool, StoreError> {
        let current = now();
        let result = sqlx::query(
            "UPDATE response_continuations
             SET status = 'cancelled', updated_at = ?, completed_at = ?
             WHERE id = ? AND status IN ('pending', 'running') AND expires_at > ?",
        )
        .bind(current)
        .bind(current)
        .bind(id)
        .bind(current)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    // ----- observability -----

    pub async fn insert_request_log(&self, log: &RequestLog) -> Result<(), StoreError> {
        let metadata_json = serde_json::to_string(&log.metadata)?;
        sqlx::query(
            "INSERT OR REPLACE INTO request_logs
             (request_id, created_at, method, path, api_key_id, model, resolved_model, provider_id, credential_id, status, error_code, latency_ms, ttft_ms, bytes_in, bytes_out, client_ip, user_agent, metadata_json)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&log.request_id)
        .bind(log.created_at)
        .bind(&log.method)
        .bind(&log.path)
        .bind(&log.api_key_id)
        .bind(&log.model)
        .bind(&log.resolved_model)
        .bind(&log.provider_id)
        .bind(&log.credential_id)
        .bind(log.status as i64)
        .bind(&log.error_code)
        .bind(log.latency_ms)
        .bind(log.ttft_ms)
        .bind(log.bytes_in)
        .bind(log.bytes_out)
        .bind(&log.client_ip)
        .bind(&log.user_agent)
        .bind(metadata_json)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn insert_usage_record(&self, record: &UsageRecord) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT OR REPLACE INTO usage_records
             (id, request_id, created_at, api_key_id, virtual_model, model_id, provider_id, credential_id, endpoint, stream, status, error_class, input_tokens, output_tokens, cached_input_tokens, reasoning_tokens, cost_micros, currency, latency_ms, ttft_ms, upstream_status, usage_estimated)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&record.id)
        .bind(&record.request_id)
        .bind(record.created_at)
        .bind(&record.api_key_id)
        .bind(&record.virtual_model)
        .bind(&record.model_id)
        .bind(&record.provider_id)
        .bind(&record.credential_id)
        .bind(&record.endpoint)
        .bind(record.stream)
        .bind(record.status as i64)
        .bind(&record.error_class)
        .bind(record.input_tokens)
        .bind(record.output_tokens)
        .bind(record.cached_input_tokens)
        .bind(record.reasoning_tokens)
        .bind(record.cost_micros)
        .bind(&record.currency)
        .bind(record.latency_ms)
        .bind(record.ttft_ms)
        .bind(record.upstream_status.map(|v| v as i64))
        .bind(record.usage_estimated)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn insert_usage_and_log(
        &self,
        record: &UsageRecord,
        log: &RequestLog,
    ) -> Result<(), StoreError> {
        let metadata_json = serde_json::to_string(&log.metadata)?;
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "INSERT OR REPLACE INTO usage_records
             (id, request_id, created_at, api_key_id, virtual_model, model_id, provider_id, credential_id, endpoint, stream, status, error_class, input_tokens, output_tokens, cached_input_tokens, reasoning_tokens, cost_micros, currency, latency_ms, ttft_ms, upstream_status, usage_estimated)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&record.id)
        .bind(&record.request_id)
        .bind(record.created_at)
        .bind(&record.api_key_id)
        .bind(&record.virtual_model)
        .bind(&record.model_id)
        .bind(&record.provider_id)
        .bind(&record.credential_id)
        .bind(&record.endpoint)
        .bind(record.stream)
        .bind(record.status as i64)
        .bind(&record.error_class)
        .bind(record.input_tokens)
        .bind(record.output_tokens)
        .bind(record.cached_input_tokens)
        .bind(record.reasoning_tokens)
        .bind(record.cost_micros)
        .bind(&record.currency)
        .bind(record.latency_ms)
        .bind(record.ttft_ms)
        .bind(record.upstream_status.map(|v| v as i64))
        .bind(record.usage_estimated)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT OR REPLACE INTO request_logs
             (request_id, created_at, method, path, api_key_id, model, resolved_model, provider_id, credential_id, status, error_code, latency_ms, ttft_ms, bytes_in, bytes_out, client_ip, user_agent, metadata_json)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&log.request_id)
        .bind(log.created_at)
        .bind(&log.method)
        .bind(&log.path)
        .bind(&log.api_key_id)
        .bind(&log.model)
        .bind(&log.resolved_model)
        .bind(&log.provider_id)
        .bind(&log.credential_id)
        .bind(log.status as i64)
        .bind(&log.error_code)
        .bind(log.latency_ms)
        .bind(log.ttft_ms)
        .bind(log.bytes_in)
        .bind(log.bytes_out)
        .bind(&log.client_ip)
        .bind(&log.user_agent)
        .bind(metadata_json)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn usage_summary(&self) -> Result<UsageSummary, StoreError> {
        let row = sqlx::query_as::<_, UsageSummaryRow>(
            "SELECT COUNT(*) AS requests,
                    COALESCE(SUM(input_tokens), 0) AS input_tokens,
                    COALESCE(SUM(output_tokens), 0) AS output_tokens,
                    COALESCE(SUM(cost_micros), 0) AS cost_micros,
                    COALESCE(SUM(CASE WHEN usage_estimated THEN 1 ELSE 0 END), 0) AS estimated_requests
             FROM usage_records",
        )
        .fetch_one(&self.pool)
        .await?;
        Ok(UsageSummary {
            requests: row.requests,
            input_tokens: row.input_tokens,
            output_tokens: row.output_tokens,
            cost_micros: row.cost_micros,
            estimated_requests: row.estimated_requests,
        })
    }

    pub async fn insert_audit_log(&self, log: &AuditLog) -> Result<(), StoreError> {
        let before_json = log.before.as_ref().map(serde_json::to_string).transpose()?;
        let after_json = log.after.as_ref().map(serde_json::to_string).transpose()?;
        sqlx::query(
            "INSERT INTO audit_logs (id, created_at, actor, action, resource_type, resource_id, before_json, after_json, ip)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&log.id)
        .bind(log.created_at)
        .bind(&log.actor)
        .bind(&log.action)
        .bind(&log.resource_type)
        .bind(&log.resource_id)
        .bind(before_json)
        .bind(after_json)
        .bind(&log.ip)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn list_audit_logs(
        &self,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<AuditLog>, StoreError> {
        let rows = sqlx::query_as::<_, AuditLogRow>(
            "SELECT id, created_at, actor, action, resource_type, resource_id, before_json, after_json, ip
             FROM audit_logs ORDER BY created_at DESC LIMIT ? OFFSET ?",
        )
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(AuditLog::try_from).collect()
    }

    // ----- budget, logs and maintenance -----

    /// Sum of recorded cost micros for an API key since the given instant.
    pub async fn sum_cost_micros_for_key_since(
        &self,
        api_key_id: &str,
        since: DateTime<Utc>,
    ) -> Result<i64, StoreError> {
        let total: Option<i64> = sqlx::query_scalar(
            "SELECT SUM(cost_micros) FROM usage_records WHERE api_key_id = ? AND created_at >= ?",
        )
        .bind(api_key_id)
        .bind(since)
        .fetch_one(&self.pool)
        .await?;
        Ok(total.unwrap_or(0))
    }

    pub async fn usage_summary_since(
        &self,
        since: Option<DateTime<Utc>>,
    ) -> Result<UsageSummary, StoreError> {
        let row = match since {
            Some(since) => {
                sqlx::query_as::<_, UsageSummaryRow>(
                    "SELECT COUNT(*) AS requests,
                            COALESCE(SUM(input_tokens), 0) AS input_tokens,
                            COALESCE(SUM(output_tokens), 0) AS output_tokens,
                            COALESCE(SUM(cost_micros), 0) AS cost_micros,
                            COALESCE(SUM(CASE WHEN usage_estimated THEN 1 ELSE 0 END), 0) AS estimated_requests
                     FROM usage_records WHERE created_at >= ?",
                )
                .bind(since)
                .fetch_one(&self.pool)
                .await?
            }
            None => {
                sqlx::query_as::<_, UsageSummaryRow>(
                    "SELECT COUNT(*) AS requests,
                            COALESCE(SUM(input_tokens), 0) AS input_tokens,
                            COALESCE(SUM(output_tokens), 0) AS output_tokens,
                            COALESCE(SUM(cost_micros), 0) AS cost_micros,
                            COALESCE(SUM(CASE WHEN usage_estimated THEN 1 ELSE 0 END), 0) AS estimated_requests
                     FROM usage_records",
                )
                .fetch_one(&self.pool)
                .await?
            }
        };
        Ok(UsageSummary {
            requests: row.requests,
            input_tokens: row.input_tokens,
            output_tokens: row.output_tokens,
            cost_micros: row.cost_micros,
            estimated_requests: row.estimated_requests,
        })
    }

    pub async fn usage_by_model(&self) -> Result<Vec<UsageBreakdownRow>, StoreError> {
        let rows = sqlx::query_as::<_, UsageBreakdownRow>(
            "SELECT model_id AS key,
                    COUNT(*) AS requests,
                    COALESCE(SUM(input_tokens), 0) AS input_tokens,
                    COALESCE(SUM(output_tokens), 0) AS output_tokens,
                    COALESCE(SUM(cost_micros), 0) AS cost_micros
             FROM usage_records GROUP BY model_id ORDER BY requests DESC, key ASC LIMIT 100",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    pub async fn usage_by_api_key(&self) -> Result<Vec<UsageBreakdownRow>, StoreError> {
        let rows = sqlx::query_as::<_, UsageBreakdownRow>(
            "SELECT api_key_id AS key,
                    COUNT(*) AS requests,
                    COALESCE(SUM(input_tokens), 0) AS input_tokens,
                    COALESCE(SUM(output_tokens), 0) AS output_tokens,
                    COALESCE(SUM(cost_micros), 0) AS cost_micros
             FROM usage_records GROUP BY api_key_id ORDER BY requests DESC, key ASC LIMIT 100",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    pub async fn list_request_logs(
        &self,
        filter: &RequestLogFilter,
    ) -> Result<Vec<RequestLog>, StoreError> {
        let rows = sqlx::query_as::<_, RequestLogRow>(
            "SELECT request_id, created_at, method, path, api_key_id, model, resolved_model, provider_id, credential_id, status, error_code, latency_ms, ttft_ms, bytes_in, bytes_out, client_ip, user_agent, metadata_json
             FROM request_logs
             WHERE (? IS NULL OR api_key_id = ?)
               AND (? IS NULL OR model = ? OR resolved_model = ?)
               AND (? IS NULL OR status = ?)
               AND (? IS NULL OR created_at >= ?)
             ORDER BY created_at DESC
             LIMIT ? OFFSET ?",
        )
        .bind(&filter.api_key_id)
        .bind(&filter.api_key_id)
        .bind(&filter.model)
        .bind(&filter.model)
        .bind(&filter.model)
        .bind(filter.status.map(|status| status as i64))
        .bind(filter.status.map(|status| status as i64))
        .bind(filter.since)
        .bind(filter.since)
        .bind(filter.limit)
        .bind(filter.offset)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(RequestLog::try_from)
            .collect::<Result<Vec<_>, _>>()
    }

    /// Delete observability records older than `retention_days` and expired response states.
    pub async fn prune_observability(&self, retention_days: u32) -> Result<PruneStats, StoreError> {
        let current = now();
        let cutoff = current - chrono::Duration::days(retention_days as i64);
        let logs = sqlx::query("DELETE FROM request_logs WHERE created_at < ?")
            .bind(cutoff)
            .execute(&self.pool)
            .await?;
        let usage = sqlx::query("DELETE FROM usage_records WHERE created_at < ?")
            .bind(cutoff)
            .execute(&self.pool)
            .await?;
        let response_states = sqlx::query("DELETE FROM response_states WHERE expires_at <= ?")
            .bind(current)
            .execute(&self.pool)
            .await?;
        Ok(PruneStats {
            request_logs_deleted: logs.rows_affected(),
            usage_records_deleted: usage.rows_affected(),
            response_states_deleted: response_states.rows_affected(),
        })
    }
}

#[derive(FromRow)]
struct ResponseStateRow {
    id: String,
    api_key_id: String,
    created_at: DateTime<Utc>,
    model: String,
    status: String,
    previous_response_id: Option<String>,
    conversation_id: Option<String>,
    output_json: String,
    messages_json: String,
    expires_at: DateTime<Utc>,
}

impl TryFrom<ResponseStateRow> for ResponseState {
    type Error = StoreError;

    fn try_from(row: ResponseStateRow) -> Result<Self, Self::Error> {
        let output = serde_json::from_str(&row.output_json)?;
        let messages: serde_json::Value = serde_json::from_str(&row.messages_json)?;
        if !messages.is_array() {
            return Err(StoreError::InvalidData(
                "response state messages must be an array".to_string(),
            ));
        }
        Ok(Self {
            id: row.id,
            api_key_id: row.api_key_id,
            created_at: row.created_at,
            model: row.model,
            status: row.status,
            previous_response_id: row.previous_response_id,
            conversation_id: row.conversation_id,
            output,
            messages,
            expires_at: row.expires_at,
        })
    }
}

#[derive(FromRow)]
struct RegisteredToolRow {
    id: String,
    name: String,
    description: Option<String>,
    parameters_json: String,
    callback_token_hash: Option<String>,
    enabled: bool,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

impl TryFrom<RegisteredToolRow> for RegisteredTool {
    type Error = StoreError;

    fn try_from(row: RegisteredToolRow) -> Result<Self, Self::Error> {
        Ok(Self {
            id: row.id,
            name: row.name,
            description: row.description,
            parameters: serde_json::from_str(&row.parameters_json)?,
            callback_token_hash: row.callback_token_hash,
            enabled: row.enabled,
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
    }
}

#[derive(FromRow)]
struct ToolRunRow {
    id: String,
    response_id: String,
    api_key_id: String,
    tool_id: String,
    call_id: String,
    tool_name: String,
    arguments_json: String,
    status: String,
    output_json: Option<String>,
    rejection_reason: Option<String>,
    expires_at: DateTime<Utc>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

impl TryFrom<ToolRunRow> for ToolRun {
    type Error = StoreError;

    fn try_from(row: ToolRunRow) -> Result<Self, Self::Error> {
        let status = row
            .status
            .parse::<ToolRunStatus>()
            .map_err(StoreError::InvalidData)?;
        let output = row
            .output_json
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?;
        Ok(Self {
            id: row.id,
            response_id: row.response_id,
            api_key_id: row.api_key_id,
            tool_id: row.tool_id,
            call_id: row.call_id,
            tool_name: row.tool_name,
            arguments: serde_json::from_str(&row.arguments_json)?,
            status,
            output,
            rejection_reason: row.rejection_reason,
            expires_at: row.expires_at,
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
    }
}

#[derive(FromRow)]
struct ContinuationJobRow {
    id: String,
    response_id: String,
    api_key_id: String,
    api_key_encrypted: Vec<u8>,
    status: String,
    result_response_id: Option<String>,
    error_code: Option<String>,
    error_message: Option<String>,
    expires_at: DateTime<Utc>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    started_at: Option<DateTime<Utc>>,
    completed_at: Option<DateTime<Utc>>,
}

impl TryFrom<ContinuationJobRow> for ContinuationJob {
    type Error = StoreError;

    fn try_from(row: ContinuationJobRow) -> Result<Self, Self::Error> {
        Ok(Self {
            id: row.id,
            response_id: row.response_id,
            api_key_id: row.api_key_id,
            api_key_encrypted: row.api_key_encrypted,
            status: row
                .status
                .parse::<ContinuationStatus>()
                .map_err(StoreError::InvalidData)?,
            result_response_id: row.result_response_id,
            error_code: row.error_code,
            error_message: row.error_message,
            expires_at: row.expires_at,
            created_at: row.created_at,
            updated_at: row.updated_at,
            started_at: row.started_at,
            completed_at: row.completed_at,
        })
    }
}

#[derive(FromRow)]
struct ProviderRow {
    id: String,
    name: String,
    kind: String,
    display_name: Option<String>,
    base_url: String,
    auth_type: String,
    auth_header: Option<String>,
    settings_json: String,
    enabled: bool,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

impl TryFrom<ProviderRow> for Provider {
    type Error = StoreError;

    fn try_from(row: ProviderRow) -> Result<Self, Self::Error> {
        let kind = row
            .kind
            .parse::<ProviderKind>()
            .map_err(StoreError::InvalidData)?;
        let auth_type = row
            .auth_type
            .parse::<AuthType>()
            .map_err(StoreError::InvalidData)?;
        let settings = if row.settings_json.trim().is_empty() {
            ProviderSettings::default()
        } else {
            serde_json::from_str(&row.settings_json)?
        };
        Ok(Self {
            id: row.id,
            name: row.name,
            kind,
            display_name: row.display_name,
            base_url: row.base_url,
            auth_type,
            auth_header: row.auth_header,
            settings,
            enabled: row.enabled,
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
    }
}

#[derive(FromRow)]
struct CredentialRow {
    id: String,
    provider_id: String,
    label: String,
    secret_encrypted: Vec<u8>,
    metadata_json: String,
    priority: i64,
    enabled: bool,
    expires_at: Option<DateTime<Utc>>,
    last_used_at: Option<DateTime<Utc>>,
    last_error: Option<String>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

impl TryFrom<CredentialRow> for Credential {
    type Error = StoreError;

    fn try_from(row: CredentialRow) -> Result<Self, Self::Error> {
        let metadata = if row.metadata_json.trim().is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::from_str(&row.metadata_json)?
        };
        Ok(Self {
            id: row.id,
            provider_id: row.provider_id,
            label: row.label,
            secret_encrypted: row.secret_encrypted,
            metadata,
            priority: row.priority as i32,
            enabled: row.enabled,
            expires_at: row.expires_at,
            last_used_at: row.last_used_at,
            last_error: row.last_error,
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
    }
}

#[derive(FromRow)]
struct ModelRow {
    id: String,
    provider_id: String,
    upstream_model_id: String,
    display_name: Option<String>,
    capabilities_json: String,
    context_window: Option<i64>,
    max_output_tokens: Option<i64>,
    pricing_json: Option<String>,
    enabled: bool,
    source: String,
    metadata_json: String,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

impl TryFrom<ModelRow> for Model {
    type Error = StoreError;

    fn try_from(row: ModelRow) -> Result<Self, Self::Error> {
        let capabilities = if row.capabilities_json.trim().is_empty() {
            Capabilities::default()
        } else {
            serde_json::from_str(&row.capabilities_json)?
        };
        let pricing = row
            .pricing_json
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(serde_json::from_str::<Pricing>)
            .transpose()?;
        let metadata = if row.metadata_json.trim().is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::from_str(&row.metadata_json)?
        };
        let source = row
            .source
            .parse::<ModelSource>()
            .map_err(StoreError::InvalidData)?;
        Ok(Self {
            id: row.id,
            provider_id: row.provider_id,
            upstream_model_id: row.upstream_model_id,
            display_name: row.display_name,
            capabilities,
            context_window: row.context_window.map(|v| v as u32),
            max_output_tokens: row.max_output_tokens.map(|v| v as u32),
            pricing,
            enabled: row.enabled,
            source,
            metadata,
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
    }
}

#[derive(FromRow)]
struct VirtualModelRow {
    id: String,
    display_name: Option<String>,
    description: Option<String>,
    strategy: String,
    enabled: bool,
    constraints_json: String,
    parameter_policy_json: String,
    metadata_json: String,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

impl TryFrom<VirtualModelRow> for VirtualModel {
    type Error = StoreError;

    fn try_from(row: VirtualModelRow) -> Result<Self, Self::Error> {
        let strategy = row
            .strategy
            .parse::<RoutingStrategy>()
            .map_err(StoreError::InvalidData)?;
        let metadata = if row.metadata_json.trim().is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::from_str(&row.metadata_json)?
        };
        let constraints = if row.constraints_json.trim().is_empty() {
            RoutingConstraints::default()
        } else {
            serde_json::from_str(&row.constraints_json)?
        };
        let parameter_policy = if row.parameter_policy_json.trim().is_empty() {
            ParameterPolicy::default()
        } else {
            serde_json::from_str(&row.parameter_policy_json)?
        };
        Ok(Self {
            id: row.id,
            display_name: row.display_name,
            description: row.description,
            strategy,
            enabled: row.enabled,
            constraints,
            parameter_policy,
            metadata,
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
    }
}

#[derive(FromRow)]
struct RouteTargetRow {
    id: String,
    virtual_model_id: String,
    model_id: String,
    priority: i64,
    weight: i64,
    enabled: bool,
    constraints_json: String,
    conditions_json: String,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

impl TryFrom<RouteTargetRow> for RouteTarget {
    type Error = StoreError;

    fn try_from(row: RouteTargetRow) -> Result<Self, Self::Error> {
        if row.weight < 0 {
            return Err(StoreError::InvalidData(format!(
                "route target '{}' has negative weight {}",
                row.id, row.weight
            )));
        }
        let constraints = if row.constraints_json.trim().is_empty() {
            RoutingConstraints::default()
        } else {
            serde_json::from_str(&row.constraints_json)?
        };
        let conditions = if row.conditions_json.trim().is_empty() {
            openresponsor_core::RouteTargetConditions::default()
        } else {
            serde_json::from_str(&row.conditions_json)?
        };
        Ok(Self {
            id: row.id,
            virtual_model_id: row.virtual_model_id,
            model_id: row.model_id,
            priority: row.priority as i32,
            weight: row.weight as u32,
            enabled: row.enabled,
            constraints,
            conditions,
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
    }
}

#[derive(FromRow)]
struct ApiKeyRow {
    id: String,
    name: String,
    key_prefix: String,
    key_hash: String,
    scopes_json: String,
    allowed_models_json: Option<String>,
    rpm_limit: Option<i64>,
    tpm_limit: Option<i64>,
    concurrency_limit: Option<i64>,
    budget_json: String,
    parameter_policy_json: String,
    expires_at: Option<DateTime<Utc>>,
    enabled: bool,
    last_used_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

impl TryFrom<ApiKeyRow> for ApiKey {
    type Error = StoreError;

    fn try_from(row: ApiKeyRow) -> Result<Self, Self::Error> {
        let scopes: Vec<String> = if row.scopes_json.trim().is_empty() {
            Vec::new()
        } else {
            serde_json::from_str(&row.scopes_json)?
        };
        let allowed_models = row
            .allowed_models_json
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(serde_json::from_str::<Vec<String>>)
            .transpose()?;
        let budget: Budget = if row.budget_json.trim().is_empty() {
            Budget::default()
        } else {
            serde_json::from_str(&row.budget_json)?
        };
        let parameter_policy = if row.parameter_policy_json.trim().is_empty() {
            ParameterPolicy::default()
        } else {
            serde_json::from_str(&row.parameter_policy_json)?
        };
        Ok(Self {
            id: row.id,
            name: row.name,
            key_prefix: row.key_prefix,
            key_hash: row.key_hash,
            scopes,
            allowed_models,
            rpm_limit: row.rpm_limit.map(|v| v as u32),
            tpm_limit: row.tpm_limit.map(|v| v as u64),
            concurrency_limit: row.concurrency_limit.map(|v| v as u32),
            budget,
            parameter_policy,
            expires_at: row.expires_at,
            enabled: row.enabled,
            last_used_at: row.last_used_at,
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
    }
}

#[derive(FromRow)]
struct RequestLogRow {
    request_id: String,
    created_at: DateTime<Utc>,
    method: String,
    path: String,
    api_key_id: Option<String>,
    model: Option<String>,
    resolved_model: Option<String>,
    provider_id: Option<String>,
    credential_id: Option<String>,
    status: i64,
    error_code: Option<String>,
    latency_ms: i64,
    ttft_ms: Option<i64>,
    bytes_in: i64,
    bytes_out: i64,
    client_ip: Option<String>,
    user_agent: Option<String>,
    metadata_json: String,
}

impl TryFrom<RequestLogRow> for RequestLog {
    type Error = StoreError;

    fn try_from(row: RequestLogRow) -> Result<Self, Self::Error> {
        let metadata = if row.metadata_json.trim().is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::from_str(&row.metadata_json)?
        };
        Ok(Self {
            request_id: row.request_id,
            created_at: row.created_at,
            method: row.method,
            path: row.path,
            api_key_id: row.api_key_id,
            model: row.model,
            resolved_model: row.resolved_model,
            provider_id: row.provider_id,
            credential_id: row.credential_id,
            status: row.status as i32,
            error_code: row.error_code,
            latency_ms: row.latency_ms,
            ttft_ms: row.ttft_ms,
            bytes_in: row.bytes_in,
            bytes_out: row.bytes_out,
            client_ip: row.client_ip,
            user_agent: row.user_agent,
            metadata,
        })
    }
}

#[derive(FromRow)]
struct AuditLogRow {
    id: String,
    created_at: DateTime<Utc>,
    actor: String,
    action: String,
    resource_type: String,
    resource_id: Option<String>,
    before_json: Option<String>,
    after_json: Option<String>,
    ip: Option<String>,
}

impl TryFrom<AuditLogRow> for AuditLog {
    type Error = StoreError;

    fn try_from(row: AuditLogRow) -> Result<Self, Self::Error> {
        let before = row
            .before_json
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(serde_json::from_str)
            .transpose()?;
        let after = row
            .after_json
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(serde_json::from_str)
            .transpose()?;
        Ok(Self {
            id: row.id,
            created_at: row.created_at,
            actor: row.actor,
            action: row.action,
            resource_type: row.resource_type,
            resource_id: row.resource_id,
            before,
            after,
            ip: row.ip,
        })
    }
}

#[derive(FromRow)]
struct UsageSummaryRow {
    requests: i64,
    input_tokens: i64,
    output_tokens: i64,
    cost_micros: i64,
    estimated_requests: i64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_provider() -> Provider {
        let ts = now();
        Provider {
            id: new_id(),
            name: "openai-main".to_string(),
            kind: ProviderKind::OpenAi,
            display_name: Some("OpenAI".to_string()),
            base_url: "https://api.openai.com/v1".to_string(),
            auth_type: AuthType::Bearer,
            auth_header: None,
            settings: ProviderSettings::default(),
            enabled: true,
            created_at: ts,
            updated_at: ts,
        }
    }

    fn sample_credential(provider_id: &str) -> Credential {
        let ts = now();
        Credential {
            id: new_id(),
            provider_id: provider_id.to_string(),
            label: "primary".to_string(),
            secret_encrypted: vec![9, 8, 7],
            metadata: json!({}),
            priority: 1,
            enabled: true,
            expires_at: None,
            last_used_at: None,
            last_error: None,
            created_at: ts,
            updated_at: ts,
        }
    }

    fn sample_model(provider_id: &str) -> Model {
        let ts = now();
        Model {
            id: "openai-main/gpt-4.1".to_string(),
            provider_id: provider_id.to_string(),
            upstream_model_id: "gpt-4.1".to_string(),
            display_name: Some("GPT-4.1".to_string()),
            capabilities: Capabilities::default(),
            context_window: Some(128_000),
            max_output_tokens: Some(16_384),
            pricing: Some(Pricing {
                currency: "USD".to_string(),
                input_per_million: 2.0,
                output_per_million: 8.0,
                cached_input_per_million: None,
            }),
            enabled: true,
            source: ModelSource::Discovered,
            metadata: json!({"owned_by": "openai"}),
            created_at: ts,
            updated_at: ts,
        }
    }

    fn sample_api_key() -> ApiKey {
        let ts = now();
        ApiKey {
            id: new_id(),
            name: "dev".to_string(),
            key_prefix: "or_live_abcdef".to_string(),
            key_hash: "hash-1".to_string(),
            scopes: vec!["chat".to_string(), "models".to_string()],
            allowed_models: Some(vec!["openai-main/gpt-4.1".to_string()]),
            rpm_limit: Some(60),
            tpm_limit: None,
            concurrency_limit: Some(4),
            budget: Budget::default(),
            parameter_policy: ParameterPolicy::default(),
            expires_at: None,
            enabled: true,
            last_used_at: None,
            created_at: ts,
            updated_at: ts,
        }
    }

    #[tokio::test]
    async fn provider_crud_roundtrip() {
        let store = Store::in_memory().await.expect("store");
        let provider = sample_provider();
        store.insert_provider(&provider).await.expect("insert");
        let loaded = store
            .get_provider_by_name("openai-main")
            .await
            .expect("get")
            .expect("exists");
        assert_eq!(loaded.id, provider.id);
        assert_eq!(loaded.kind, ProviderKind::OpenAi);
        assert_eq!(store.list_providers().await.expect("list").len(), 1);
        assert!(store.delete_provider(&provider.id).await.expect("delete"));
        assert!(store.list_providers().await.expect("list").is_empty());
    }

    #[tokio::test]
    async fn migration_status_matches_embedded_schema() {
        let store = Store::in_memory().await.expect("store");
        let status = store.migration_status().await.expect("migration status");
        assert!(status.compatible);
        assert_eq!(status.current_version, status.latest_version);
        assert!(status.pending.is_empty());
        assert!(status.unexpected.is_empty());
        assert!(status.failed.is_empty());
        assert_eq!(status.applied.len(), status.expected.len());
    }

    #[tokio::test]
    async fn credential_roundtrip_and_status_update() {
        let store = Store::in_memory().await.expect("store");
        let provider = sample_provider();
        store
            .insert_provider(&provider)
            .await
            .expect("insert provider");
        let credential = sample_credential(&provider.id);
        store.insert_credential(&credential).await.expect("insert");
        let loaded = store
            .list_enabled_credentials(&provider.id)
            .await
            .expect("list");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].secret_encrypted, vec![9, 8, 7]);

        store
            .update_credential_status(&credential.id, Some("rate limited"), false)
            .await
            .expect("update");
        let loaded = store
            .list_credentials_by_provider(&provider.id)
            .await
            .expect("list");
        assert_eq!(loaded[0].last_error.as_deref(), Some("rate limited"));
        assert!(loaded[0].last_used_at.is_none());

        store
            .update_credential_status(&credential.id, None, true)
            .await
            .expect("update");
        let loaded = store
            .list_credentials_by_provider(&provider.id)
            .await
            .expect("list");
        assert!(loaded[0].last_error.is_none());
        assert!(loaded[0].last_used_at.is_some());

        // Deleting the provider cascades to credentials.
        assert!(store.delete_provider(&provider.id).await.expect("delete"));
        assert!(store
            .list_credentials_by_provider(&provider.id)
            .await
            .expect("list")
            .is_empty());
    }

    #[tokio::test]
    async fn discovered_upsert_does_not_overwrite_manual_model() {
        let store = Store::in_memory().await.expect("store");
        let provider = sample_provider();
        store
            .insert_provider(&provider)
            .await
            .expect("insert provider");

        let discovered = sample_model(&provider.id);
        store
            .upsert_discovered_model(&discovered)
            .await
            .expect("upsert");
        let loaded = store
            .get_model("openai-main/gpt-4.1")
            .await
            .expect("get")
            .expect("exists");
        assert_eq!(loaded.source, ModelSource::Discovered);

        let mut manual = sample_model(&provider.id);
        manual.source = ModelSource::Manual;
        manual.display_name = Some("Manual Name".to_string());
        manual.upstream_model_id = "manual-model".to_string();
        manual.id = "openai-main/manual-model".to_string();
        store.insert_model(&manual).await.expect("insert manual");

        // A second discovery pass with the same upstream id must not overwrite the manual row.
        let mut rediscovered = manual.clone();
        rediscovered.source = ModelSource::Discovered;
        rediscovered.display_name = Some("Discovery Name".to_string());
        store
            .upsert_discovered_model(&rediscovered)
            .await
            .expect("upsert manual conflict");
        let loaded = store
            .get_model("openai-main/manual-model")
            .await
            .expect("get")
            .expect("exists");
        assert_eq!(loaded.display_name.as_deref(), Some("Manual Name"));
        assert_eq!(loaded.source, ModelSource::Manual);
    }

    #[tokio::test]
    async fn api_key_lookup_and_revoke() {
        let store = Store::in_memory().await.expect("store");
        let key = sample_api_key();
        store.insert_api_key(&key).await.expect("insert");
        let loaded = store
            .find_api_key_by_hash("hash-1")
            .await
            .expect("find")
            .expect("exists");
        assert_eq!(loaded.name, "dev");
        assert_eq!(loaded.rpm_limit, Some(60));
        assert_eq!(
            loaded.allowed_models,
            Some(vec!["openai-main/gpt-4.1".to_string()])
        );
        store.touch_api_key(&key.id).await.expect("touch");
        let loaded = store
            .get_api_key(&key.id)
            .await
            .expect("get")
            .expect("exists");
        assert!(loaded.last_used_at.is_some());
        assert!(store
            .set_api_key_enabled(&key.id, false)
            .await
            .expect("revoke"));
        let loaded = store
            .get_api_key(&key.id)
            .await
            .expect("get")
            .expect("exists");
        assert!(!loaded.enabled);
    }

    #[tokio::test]
    async fn response_state_is_scoped_and_expires() {
        let store = Store::in_memory().await.expect("store");
        let key = sample_api_key();
        store.insert_api_key(&key).await.expect("insert key");
        let mut other_key = sample_api_key();
        other_key.id = new_id();
        other_key.key_hash = "hash-2".to_string();
        store
            .insert_api_key(&other_key)
            .await
            .expect("insert other key");

        let current = now();
        let state = ResponseState {
            id: "resp_state_1".to_string(),
            api_key_id: key.id.clone(),
            created_at: current,
            model: "openai-main/gpt-4.1".to_string(),
            status: "completed".to_string(),
            previous_response_id: None,
            conversation_id: Some("conv-1".to_string()),
            output: json!({"id": "resp_state_1", "status": "completed"}),
            messages: json!([{"role": "user", "content": "hello"}]),
            expires_at: current + chrono::Duration::days(30),
        };
        store
            .insert_response_state(&state)
            .await
            .expect("insert response state");
        assert_eq!(
            store
                .get_response_state(&state.id, &key.id)
                .await
                .expect("get response state")
                .expect("state exists")
                .conversation_id
                .as_deref(),
            Some("conv-1")
        );
        assert!(store
            .get_response_state(&state.id, &other_key.id)
            .await
            .expect("cross-key lookup")
            .is_none());
        assert!(!store
            .delete_response_state(&state.id, &other_key.id)
            .await
            .expect("cross-key delete"));
        assert!(store
            .delete_response_state(&state.id, &key.id)
            .await
            .expect("delete response state"));
        assert!(store
            .get_response_state(&state.id, &key.id)
            .await
            .expect("deleted lookup")
            .is_none());

        let expired = ResponseState {
            id: "resp_state_expired".to_string(),
            expires_at: current - chrono::Duration::seconds(1),
            ..state.clone()
        };
        store
            .insert_response_state(&expired)
            .await
            .expect("insert expired state");
        assert!(!store
            .delete_response_state(&expired.id, &key.id)
            .await
            .expect("delete expired response state"));
        assert!(store
            .get_response_state(&expired.id, &key.id)
            .await
            .expect("expired lookup")
            .is_none());
        assert_eq!(
            store
                .delete_expired_response_states()
                .await
                .expect("delete expired"),
            1
        );
    }

    #[tokio::test]
    async fn api_key_update_and_observability_queries_roundtrip() {
        let store = Store::in_memory().await.expect("store");
        let mut key = sample_api_key();
        store.insert_api_key(&key).await.expect("insert key");
        key.name = "updated".to_string();
        key.rpm_limit = Some(10);
        key.tpm_limit = Some(1_000);
        key.budget = Budget {
            daily_cost_micros: Some(500),
            monthly_cost_micros: Some(5_000),
        };
        key.parameter_policy = ParameterPolicy {
            max_tokens: Some(256),
            temperature_min: Some(0.1),
            temperature_max: Some(0.9),
            top_p_min: Some(0.2),
            top_p_max: Some(0.8),
        };
        key.enabled = false;
        assert!(store.update_api_key(&key).await.expect("update key"));
        let loaded = store
            .get_api_key(&key.id)
            .await
            .expect("get key")
            .expect("key exists");
        assert_eq!(loaded.name, "updated");
        assert_eq!(loaded.rpm_limit, Some(10));
        assert_eq!(loaded.tpm_limit, Some(1_000));
        assert_eq!(loaded.budget.daily_cost_micros, Some(500));
        assert_eq!(loaded.budget.monthly_cost_micros, Some(5_000));
        assert_eq!(loaded.parameter_policy, key.parameter_policy);
        assert!(!loaded.enabled);

        let current = now();
        let old = current - chrono::Duration::days(31);
        let make_pair = |request_id: &str,
                         created_at: chrono::DateTime<Utc>,
                         model: &str,
                         status: i32,
                         cost_micros: i64| {
            let usage = UsageRecord {
                id: new_id(),
                request_id: request_id.to_string(),
                created_at,
                api_key_id: Some(key.id.clone()),
                virtual_model: None,
                model_id: Some(model.to_string()),
                provider_id: None,
                credential_id: None,
                endpoint: "/v1/chat/completions".to_string(),
                stream: false,
                status,
                error_class: None,
                input_tokens: 10,
                output_tokens: 4,
                cached_input_tokens: 1,
                reasoning_tokens: 0,
                cost_micros: Some(cost_micros),
                currency: Some("USD".to_string()),
                latency_ms: 10,
                ttft_ms: None,
                upstream_status: Some(status),
                usage_estimated: false,
            };
            let log = RequestLog {
                request_id: request_id.to_string(),
                created_at,
                method: "POST".to_string(),
                path: "/v1/chat/completions".to_string(),
                api_key_id: Some(key.id.clone()),
                model: Some(model.to_string()),
                resolved_model: Some(model.to_string()),
                provider_id: None,
                credential_id: None,
                status,
                error_code: None,
                latency_ms: 10,
                ttft_ms: None,
                bytes_in: 100,
                bytes_out: 200,
                client_ip: None,
                user_agent: None,
                metadata: json!({}),
            };
            (usage, log)
        };

        let (old_usage, old_log) = make_pair("old-request", old, "openai-main/old", 500, 100);
        store
            .insert_usage_and_log(&old_usage, &old_log)
            .await
            .expect("insert old observability");
        let (current_usage, current_log) =
            make_pair("current-request", current, "openai-main/gpt-4.1", 200, 300);
        store
            .insert_usage_and_log(&current_usage, &current_log)
            .await
            .expect("insert current observability");

        assert_eq!(
            store
                .sum_cost_micros_for_key_since(&key.id, old - chrono::Duration::days(1))
                .await
                .expect("sum cost"),
            400
        );
        let recent = store
            .usage_summary_since(Some(current - chrono::Duration::days(1)))
            .await
            .expect("recent usage");
        assert_eq!(recent.requests, 1);
        assert_eq!(recent.cost_micros, 300);

        let by_model = store.usage_by_model().await.expect("usage by model");
        assert_eq!(by_model.len(), 2);
        assert_eq!(by_model[0].cost_micros, 300);
        let by_key = store.usage_by_api_key().await.expect("usage by key");
        assert_eq!(by_key.len(), 1);
        assert_eq!(by_key[0].key.as_deref(), Some(key.id.as_str()));

        let filtered = store
            .list_request_logs(&RequestLogFilter {
                api_key_id: Some(key.id.clone()),
                model: Some("openai-main/gpt-4.1".to_string()),
                status: Some(200),
                since: Some(current - chrono::Duration::days(1)),
                limit: 10,
                offset: 0,
            })
            .await
            .expect("filtered logs");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].request_id, "current-request");

        let audit = AuditLog {
            id: new_id(),
            created_at: current,
            actor: "admin".to_string(),
            action: "api_key.update".to_string(),
            resource_type: "api_key".to_string(),
            resource_id: Some(key.id.clone()),
            before: Some(json!({"enabled": true})),
            after: Some(json!({"enabled": false})),
            ip: Some("127.0.0.1".to_string()),
        };
        store.insert_audit_log(&audit).await.expect("insert audit");
        let audits = store.list_audit_logs(10, 0).await.expect("list audit");
        assert_eq!(audits.len(), 1);
        assert_eq!(audits[0].action, "api_key.update");
        assert_eq!(audits[0].after, audit.after);

        store
            .insert_response_state(&ResponseState {
                id: "expired-for-prune".to_string(),
                api_key_id: key.id.clone(),
                created_at: old,
                model: "openai-main/old".to_string(),
                status: "completed".to_string(),
                previous_response_id: None,
                conversation_id: None,
                output: json!({"id": "expired-for-prune"}),
                messages: json!([{"role": "user", "content": "old"}]),
                expires_at: old,
            })
            .await
            .expect("insert expired response state");
        let pruned = store.prune_observability(30).await.expect("prune");
        assert_eq!(pruned.request_logs_deleted, 1);
        assert_eq!(pruned.usage_records_deleted, 1);
        assert_eq!(pruned.response_states_deleted, 1);
        assert_eq!(store.usage_summary().await.expect("summary").requests, 1);
        assert_eq!(
            store
                .list_request_logs(&RequestLogFilter {
                    limit: 10,
                    offset: 0,
                    ..RequestLogFilter::default()
                })
                .await
                .expect("remaining logs")
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn usage_and_log_are_written_together() {
        let store = Store::in_memory().await.expect("store");
        let ts = now();
        let usage = UsageRecord {
            id: new_id(),
            request_id: "req-1".to_string(),
            created_at: ts,
            api_key_id: None,
            virtual_model: Some("openai-main/gpt-4.1".to_string()),
            model_id: Some("openai-main/gpt-4.1".to_string()),
            provider_id: None,
            credential_id: None,
            endpoint: "/v1/chat/completions".to_string(),
            stream: false,
            status: 200,
            error_class: None,
            input_tokens: 10,
            output_tokens: 20,
            cached_input_tokens: 0,
            reasoning_tokens: 0,
            cost_micros: Some(500),
            currency: Some("USD".to_string()),
            latency_ms: 12,
            ttft_ms: None,
            upstream_status: Some(200),
            usage_estimated: false,
        };
        let log = RequestLog {
            request_id: "req-1".to_string(),
            created_at: ts,
            method: "POST".to_string(),
            path: "/v1/chat/completions".to_string(),
            api_key_id: None,
            model: Some("openai-main/gpt-4.1".to_string()),
            resolved_model: Some("openai-main/gpt-4.1".to_string()),
            provider_id: None,
            credential_id: None,
            status: 200,
            error_code: None,
            latency_ms: 12,
            ttft_ms: None,
            bytes_in: 100,
            bytes_out: 200,
            client_ip: Some("127.0.0.1".to_string()),
            user_agent: None,
            metadata: json!({"attempts": 1}),
        };
        store
            .insert_usage_and_log(&usage, &log)
            .await
            .expect("insert pair");
        let summary = store.usage_summary().await.expect("summary");
        assert_eq!(summary.requests, 1);
        assert_eq!(summary.input_tokens, 10);
        assert_eq!(summary.output_tokens, 20);
        assert_eq!(summary.cost_micros, 500);
        assert_eq!(summary.estimated_requests, 0);
    }

    #[tokio::test]
    async fn settings_roundtrip() {
        let store = Store::in_memory().await.expect("store");
        assert!(store.get_setting("missing").await.expect("get").is_none());
        store
            .set_setting("admin_token_hash", "abc")
            .await
            .expect("set");
        store
            .set_setting("admin_token_hash", "def")
            .await
            .expect("update");
        assert_eq!(
            store.get_setting("admin_token_hash").await.expect("get"),
            Some("def".to_string())
        );
    }

    fn sample_virtual_model(id: &str, strategy: RoutingStrategy) -> VirtualModel {
        let ts = now();
        VirtualModel {
            id: id.to_string(),
            display_name: Some(id.to_string()),
            description: None,
            strategy,
            enabled: true,
            constraints: RoutingConstraints::default(),
            parameter_policy: ParameterPolicy::default(),
            metadata: json!({}),
            created_at: ts,
            updated_at: ts,
        }
    }

    fn sample_target(
        virtual_model_id: &str,
        model_id: &str,
        priority: i32,
        weight: u32,
    ) -> RouteTarget {
        let ts = now();
        RouteTarget {
            id: new_id(),
            virtual_model_id: virtual_model_id.to_string(),
            model_id: model_id.to_string(),
            priority,
            weight,
            enabled: true,
            constraints: RoutingConstraints::default(),
            conditions: openresponsor_core::RouteTargetConditions::default(),
            created_at: ts,
            updated_at: ts,
        }
    }

    #[tokio::test]
    async fn virtual_models_and_targets_roundtrip() {
        let store = Store::in_memory().await.expect("store");
        let provider = sample_provider();
        store.insert_provider(&provider).await.expect("provider");
        store
            .insert_model(&sample_model(&provider.id))
            .await
            .expect("model");

        let mut virtual_model = sample_virtual_model("coding", RoutingStrategy::Weighted);
        virtual_model.constraints = RoutingConstraints {
            min_context_window: Some(16_384),
            provider_allow: Some(vec!["mock".to_string()]),
            provider_deny: vec!["blocked".to_string()],
        };
        virtual_model.parameter_policy.max_tokens = Some(512);
        store
            .insert_virtual_model(&virtual_model)
            .await
            .expect("insert virtual");
        let loaded = store
            .get_virtual_model("coding")
            .await
            .expect("get")
            .expect("exists");
        assert_eq!(loaded.strategy, RoutingStrategy::Weighted);
        assert!(loaded.enabled);
        assert_eq!(loaded.constraints, virtual_model.constraints);
        assert_eq!(loaded.parameter_policy, virtual_model.parameter_policy);
        assert_eq!(store.list_virtual_models().await.expect("list").len(), 1);

        let mut low = sample_target("coding", "openai-main/gpt-4.1", 5, 1);
        low.constraints.provider_allow = Some(vec!["mock".to_string()]);
        low.constraints.min_context_window = Some(8_192);
        low.conditions = openresponsor_core::RouteTargetConditions {
            user: Some("staff".to_string()),
            max_tokens_min: Some(16),
            context_window_max: Some(32_768),
            ..openresponsor_core::RouteTargetConditions::default()
        };
        let high = sample_target("coding", "openai-main/gpt-4.1", 1, 3);
        // Unique (virtual_model_id, model_id) constraint rejects the duplicate target.
        store.insert_route_target(&low).await.expect("target low");
        assert!(store.insert_route_target(&high).await.is_err());

        let targets = store.list_route_targets("coding").await.expect("targets");
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].priority, 5);
        assert_eq!(targets[0].constraints, low.constraints);
        assert_eq!(targets[0].conditions, low.conditions);

        assert!(store
            .update_route_target(
                &low.id,
                1,
                4,
                false,
                &RoutingConstraints::default(),
                &openresponsor_core::RouteTargetConditions::default(),
            )
            .await
            .expect("update"));
        let updated = store
            .get_route_target(&low.id)
            .await
            .expect("get")
            .expect("exists");
        assert_eq!(updated.priority, 1);
        assert_eq!(updated.weight, 4);
        assert!(!updated.enabled);

        assert!(store
            .delete_route_target_by_model("coding", "openai-main/gpt-4.1")
            .await
            .expect("delete target"));
        assert!(store
            .list_route_targets("coding")
            .await
            .expect("targets")
            .is_empty());

        // Deleting the virtual model cascades to remaining targets.
        store
            .insert_route_target(&sample_target("coding", "openai-main/gpt-4.1", 1, 1))
            .await
            .expect("target again");
        assert!(store
            .delete_virtual_model("coding")
            .await
            .expect("delete vm"));
        assert!(store
            .get_virtual_model("coding")
            .await
            .expect("get")
            .is_none());
        assert!(store
            .list_all_route_targets()
            .await
            .expect("all targets")
            .is_empty());
    }

    #[tokio::test]
    async fn update_model_persists_capabilities_and_pricing() {
        let store = Store::in_memory().await.expect("store");
        let provider = sample_provider();
        store.insert_provider(&provider).await.expect("provider");
        let mut model = sample_model(&provider.id);
        store.insert_model(&model).await.expect("model");
        model.capabilities.vision = false;
        model.capabilities.tools = false;
        model.enabled = false;
        model.source = ModelSource::Manual;
        model.pricing = None;
        assert!(store.update_model(&model).await.expect("update"));

        let loaded = store
            .get_model("openai-main/gpt-4.1")
            .await
            .expect("get")
            .expect("exists");
        assert!(!loaded.capabilities.vision);
        assert!(!loaded.capabilities.tools);
        assert!(loaded.capabilities.streaming);
        assert!(!loaded.enabled);
        assert!(loaded.pricing.is_none());
        let mut missing = sample_model(&provider.id);
        missing.id = "openai-main/missing".to_string();
        assert!(!store.update_model(&missing).await.expect("update missing"));
    }
}
