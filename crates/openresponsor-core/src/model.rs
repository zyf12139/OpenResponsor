use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    OpenAi,
    OpenAiCompatible,
    AzureOpenAi,
    Anthropic,
    Gemini,
    Ollama,
}

impl ProviderKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::OpenAiCompatible => "openai_compatible",
            Self::AzureOpenAi => "azure_openai",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
            Self::Ollama => "ollama",
        }
    }

    /// Whether this provider speaks the Anthropic Messages wire protocol.
    pub fn is_anthropic(&self) -> bool {
        matches!(self, Self::Anthropic)
    }
}

impl fmt::Display for ProviderKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ProviderKind {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().replace('-', "_").as_str() {
            "openai" => Ok(Self::OpenAi),
            "openai_compatible" | "compatible" => Ok(Self::OpenAiCompatible),
            "azure" | "azure_openai" | "azure_openai_compatible" => Ok(Self::AzureOpenAi),
            "anthropic" => Ok(Self::Anthropic),
            "gemini" | "google_gemini" => Ok(Self::Gemini),
            "ollama" => Ok(Self::Ollama),
            other => Err(format!("unknown provider kind: {other}")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthType {
    Bearer,
    Header,
    None,
}

impl AuthType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Bearer => "bearer",
            Self::Header => "header",
            Self::None => "none",
        }
    }
}

impl fmt::Display for AuthType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AuthType {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "bearer" => Ok(Self::Bearer),
            "header" => Ok(Self::Header),
            "none" => Ok(Self::None),
            other => Err(format!("unknown auth type: {other}")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MasterKeySource {
    /// Environment variable, then OS keychain, then local file.
    #[default]
    Auto,
    Keychain,
    Env,
    File,
}

impl MasterKeySource {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Keychain => "keychain",
            Self::Env => "env",
            Self::File => "file",
        }
    }
}

impl fmt::Display for MasterKeySource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for MasterKeySource {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "keychain" => Ok(Self::Keychain),
            "env" => Ok(Self::Env),
            "file" => Ok(Self::File),
            other => Err(format!("unknown master key source: {other}")),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProviderSettings {
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub api_version: Option<String>,
    /// Azure resource name when the provider uses an Azure OpenAI endpoint.
    ///
    /// Older settings JSON does not contain this field and remains valid.
    #[serde(default)]
    pub azure_resource: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Provider {
    pub id: String,
    pub name: String,
    pub kind: ProviderKind,
    pub display_name: Option<String>,
    pub base_url: String,
    pub auth_type: AuthType,
    pub auth_header: Option<String>,
    pub settings: ProviderSettings,
    pub enabled: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Credential {
    pub id: String,
    pub provider_id: String,
    pub label: String,
    /// AEAD-encrypted secret. Never log or expose this value.
    pub secret_encrypted: Vec<u8>,
    pub metadata: Value,
    pub priority: i32,
    pub enabled: bool,
    pub expires_at: Option<DateTime<Utc>>,
    pub last_used_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl fmt::Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credential")
            .field("id", &self.id)
            .field("provider_id", &self.provider_id)
            .field("label", &self.label)
            .field("secret_encrypted", &"<redacted>")
            .field("priority", &self.priority)
            .field("enabled", &self.enabled)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Capabilities {
    pub chat: bool,
    pub streaming: bool,
    pub tools: bool,
    pub vision: bool,
    pub structured_output: bool,
    pub reasoning: bool,
    pub embeddings: bool,
    pub images: bool,
    pub image_edit: bool,
    pub image_variation: bool,
    pub audio: bool,
}

impl Default for Capabilities {
    fn default() -> Self {
        // Default to permissive chat capabilities so freshly discovered models are usable
        // until an administrator narrows them explicitly.
        Self {
            chat: true,
            streaming: true,
            tools: true,
            vision: true,
            structured_output: true,
            reasoning: false,
            embeddings: false,
            images: false,
            image_edit: false,
            image_variation: false,
            audio: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RoutingStrategy {
    #[default]
    Failover,
    Weighted,
    RoundRobin,
}

impl RoutingStrategy {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Failover => "failover",
            Self::Weighted => "weighted",
            Self::RoundRobin => "round_robin",
        }
    }
}

impl fmt::Display for RoutingStrategy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for RoutingStrategy {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().replace('-', "_").as_str() {
            "failover" | "priority" => Ok(Self::Failover),
            "weighted" => Ok(Self::Weighted),
            "round_robin" | "roundrobin" => Ok(Self::RoundRobin),
            other => Err(format!("unknown routing strategy: {other}")),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RoutingConstraints {
    pub min_context_window: Option<u32>,
    pub provider_allow: Option<Vec<String>>,
    pub provider_deny: Vec<String>,
}

impl RoutingConstraints {
    pub fn validate(&self) -> Result<(), String> {
        if self.min_context_window == Some(0) {
            return Err("min_context_window must be greater than 0".to_string());
        }
        for provider in self
            .provider_allow
            .iter()
            .flatten()
            .chain(self.provider_deny.iter())
        {
            if provider.trim().is_empty() {
                return Err("provider constraints must not contain empty names".to_string());
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RouteTargetConditions {
    pub user: Option<String>,
    pub max_tokens_min: Option<u32>,
    pub max_tokens_max: Option<u32>,
    pub temperature_min: Option<f64>,
    pub temperature_max: Option<f64>,
    pub top_p_min: Option<f64>,
    pub top_p_max: Option<f64>,
    pub context_window_min: Option<u32>,
    pub context_window_max: Option<u32>,
}

impl RouteTargetConditions {
    pub fn validate(&self) -> Result<(), String> {
        if let Some(user) = &self.user {
            if user.trim().is_empty() {
                return Err("route target user condition must not be empty".to_string());
            }
            if user.len() > 256 {
                return Err("route target user condition must be at most 256 bytes".to_string());
            }
        }
        validate_integer_range("max_tokens", self.max_tokens_min, self.max_tokens_max)?;
        validate_integer_range(
            "context_window",
            self.context_window_min,
            self.context_window_max,
        )?;
        validate_parameter_range(
            "temperature",
            self.temperature_min,
            self.temperature_max,
            0.0,
            2.0,
        )?;
        validate_parameter_range("top_p", self.top_p_min, self.top_p_max, 0.0, 1.0)?;
        Ok(())
    }

    pub fn uses_user(&self) -> bool {
        self.user.is_some()
    }

    pub fn uses_max_tokens(&self) -> bool {
        self.max_tokens_min.is_some() || self.max_tokens_max.is_some()
    }

    pub fn uses_temperature(&self) -> bool {
        self.temperature_min.is_some() || self.temperature_max.is_some()
    }

    pub fn uses_top_p(&self) -> bool {
        self.top_p_min.is_some() || self.top_p_max.is_some()
    }

    pub fn is_empty(&self) -> bool {
        !self.uses_user()
            && !self.uses_max_tokens()
            && !self.uses_temperature()
            && !self.uses_top_p()
            && self.context_window_min.is_none()
            && self.context_window_max.is_none()
    }
}

fn validate_integer_range<T: Copy + PartialOrd + Default>(
    name: &str,
    minimum: Option<T>,
    maximum: Option<T>,
) -> Result<(), String> {
    for value in [minimum, maximum].into_iter().flatten() {
        if value == T::default() {
            return Err(format!("{name} bounds must be greater than 0"));
        }
    }
    if let (Some(minimum), Some(maximum)) = (minimum, maximum) {
        if minimum > maximum {
            return Err(format!("{name}_min must not exceed {name}_max"));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ParameterPolicy {
    pub max_tokens: Option<u32>,
    pub temperature_min: Option<f64>,
    pub temperature_max: Option<f64>,
    pub top_p_min: Option<f64>,
    pub top_p_max: Option<f64>,
}

impl ParameterPolicy {
    pub fn validate(&self) -> Result<(), String> {
        if self.max_tokens == Some(0) {
            return Err("max_tokens must be greater than 0".to_string());
        }
        validate_parameter_range(
            "temperature",
            self.temperature_min,
            self.temperature_max,
            0.0,
            2.0,
        )?;
        validate_parameter_range("top_p", self.top_p_min, self.top_p_max, 0.0, 1.0)?;
        Ok(())
    }
}

fn validate_parameter_range(
    name: &str,
    minimum: Option<f64>,
    maximum: Option<f64>,
    lower: f64,
    upper: f64,
) -> Result<(), String> {
    for value in [minimum, maximum].into_iter().flatten() {
        if !value.is_finite() || value < lower || value > upper {
            return Err(format!(
                "{name} policy values must be finite and between {lower} and {upper}"
            ));
        }
    }
    if let (Some(minimum), Some(maximum)) = (minimum, maximum) {
        if minimum > maximum {
            return Err(format!("{name}_min must not exceed {name}_max"));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VirtualModel {
    /// Public model name exposed to clients (e.g. `coding`).
    pub id: String,
    pub display_name: Option<String>,
    pub description: Option<String>,
    pub strategy: RoutingStrategy,
    pub enabled: bool,
    #[serde(default)]
    pub constraints: RoutingConstraints,
    #[serde(default)]
    pub parameter_policy: ParameterPolicy,
    pub metadata: Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteTarget {
    pub id: String,
    pub virtual_model_id: String,
    /// Canonical model id (`<provider>/<upstream-model-id>`).
    pub model_id: String,
    /// Lower values are tried first under the `failover` strategy.
    pub priority: i32,
    /// Relative selection weight within the same priority (failover) or overall (weighted).
    pub weight: u32,
    pub enabled: bool,
    #[serde(default)]
    pub constraints: RoutingConstraints,
    #[serde(default)]
    pub conditions: RouteTargetConditions,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelSource {
    Manual,
    Discovered,
    Builtin,
}

impl ModelSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Discovered => "discovered",
            Self::Builtin => "builtin",
        }
    }
}

impl FromStr for ModelSource {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "manual" => Ok(Self::Manual),
            "discovered" => Ok(Self::Discovered),
            "builtin" => Ok(Self::Builtin),
            other => Err(format!("unknown model source: {other}")),
        }
    }
}

fn default_currency() -> String {
    "USD".to_string()
}

/// Prices are expressed in currency units per one million tokens.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pricing {
    #[serde(default = "default_currency")]
    pub currency: String,
    pub input_per_million: f64,
    pub output_per_million: f64,
    #[serde(default)]
    pub cached_input_per_million: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Model {
    /// Canonical id: `<provider-name>/<upstream-model-id>`.
    pub id: String,
    pub provider_id: String,
    pub upstream_model_id: String,
    pub display_name: Option<String>,
    pub capabilities: Capabilities,
    pub context_window: Option<u32>,
    pub max_output_tokens: Option<u32>,
    pub pricing: Option<Pricing>,
    pub enabled: bool,
    pub source: ModelSource,
    pub metadata: Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Budget {
    /// Maximum cost in micros of the pricing currency per UTC day.
    #[serde(default)]
    pub daily_cost_micros: Option<i64>,
    /// Maximum cost in micros of the pricing currency per UTC calendar month.
    #[serde(default)]
    pub monthly_cost_micros: Option<i64>,
}

impl Budget {
    pub fn is_unlimited(&self) -> bool {
        self.daily_cost_micros.is_none() && self.monthly_cost_micros.is_none()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiKey {
    pub id: String,
    pub name: String,
    pub key_prefix: String,
    pub key_hash: String,
    pub scopes: Vec<String>,
    pub allowed_models: Option<Vec<String>>,
    pub rpm_limit: Option<u32>,
    pub tpm_limit: Option<u64>,
    pub concurrency_limit: Option<u32>,
    #[serde(default)]
    pub budget: Budget,
    #[serde(default)]
    pub parameter_policy: ParameterPolicy,
    pub expires_at: Option<DateTime<Utc>>,
    pub enabled: bool,
    pub last_used_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisteredTool {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub parameters: Value,
    /// Hash of the optional callback token. The plaintext token is never persisted.
    #[serde(skip)]
    pub callback_token_hash: Option<String>,
    pub enabled: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolRunStatus {
    PendingApproval,
    Approved,
    Rejected,
    OutputSubmitted,
    Expired,
}

impl ToolRunStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::PendingApproval => "pending_approval",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
            Self::OutputSubmitted => "output_submitted",
            Self::Expired => "expired",
        }
    }
}

impl fmt::Display for ToolRunStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ToolRunStatus {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "pending_approval" => Ok(Self::PendingApproval),
            "approved" => Ok(Self::Approved),
            "rejected" => Ok(Self::Rejected),
            "output_submitted" => Ok(Self::OutputSubmitted),
            "expired" => Ok(Self::Expired),
            other => Err(format!("unknown tool run status: {other}")),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolRun {
    pub id: String,
    pub response_id: String,
    pub api_key_id: String,
    pub tool_id: String,
    pub call_id: String,
    pub tool_name: String,
    pub arguments: Value,
    pub status: ToolRunStatus,
    pub output: Option<Value>,
    pub rejection_reason: Option<String>,
    pub expires_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContinuationStatus {
    Pending,
    Running,
    Completed,
    Failed,
    Cancelled,
    Expired,
}

impl ContinuationStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Expired => "expired",
        }
    }
}

impl fmt::Display for ContinuationStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ContinuationStatus {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "pending" => Ok(Self::Pending),
            "running" => Ok(Self::Running),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            "cancelled" | "canceled" => Ok(Self::Cancelled),
            "expired" => Ok(Self::Expired),
            other => Err(format!("unknown continuation status: {other}")),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContinuationJob {
    pub id: String,
    pub response_id: String,
    pub api_key_id: String,
    /// Encrypted client API key used only by the continuation worker.
    #[serde(skip)]
    pub api_key_encrypted: Vec<u8>,
    pub status: ContinuationStatus,
    pub result_response_id: Option<String>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub expires_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: i64,
    pub output_tokens: i64,
    #[serde(default)]
    pub cached_input_tokens: i64,
    #[serde(default)]
    pub reasoning_tokens: i64,
    #[serde(default)]
    pub estimated: bool,
}

impl TokenUsage {
    pub fn total(&self) -> i64 {
        self.input_tokens + self.output_tokens
    }

    pub fn is_empty(&self) -> bool {
        self.input_tokens == 0 && self.output_tokens == 0
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageRecord {
    pub id: String,
    pub request_id: String,
    pub created_at: DateTime<Utc>,
    pub api_key_id: Option<String>,
    pub virtual_model: Option<String>,
    pub model_id: Option<String>,
    pub provider_id: Option<String>,
    pub credential_id: Option<String>,
    pub endpoint: String,
    pub stream: bool,
    pub status: i32,
    pub error_class: Option<String>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cached_input_tokens: i64,
    pub reasoning_tokens: i64,
    pub cost_micros: Option<i64>,
    pub currency: Option<String>,
    pub latency_ms: i64,
    pub ttft_ms: Option<i64>,
    pub upstream_status: Option<i32>,
    pub usage_estimated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestLog {
    pub request_id: String,
    pub created_at: DateTime<Utc>,
    pub method: String,
    pub path: String,
    pub api_key_id: Option<String>,
    pub model: Option<String>,
    pub resolved_model: Option<String>,
    pub provider_id: Option<String>,
    pub credential_id: Option<String>,
    pub status: i32,
    pub error_code: Option<String>,
    pub latency_ms: i64,
    pub ttft_ms: Option<i64>,
    pub bytes_in: i64,
    pub bytes_out: i64,
    pub client_ip: Option<String>,
    pub user_agent: Option<String>,
    pub metadata: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsageSummary {
    pub requests: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cost_micros: i64,
    pub estimated_requests: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditLog {
    pub id: String,
    pub created_at: DateTime<Utc>,
    pub actor: String,
    pub action: String,
    pub resource_type: String,
    pub resource_id: Option<String>,
    pub before: Option<Value>,
    pub after: Option<Value>,
    pub ip: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::{ParameterPolicy, RouteTargetConditions, RoutingConstraints};

    #[test]
    fn routing_constraints_validate_provider_names() {
        let valid = RoutingConstraints {
            min_context_window: Some(8_192),
            provider_allow: Some(vec!["openai".to_string()]),
            provider_deny: vec!["legacy".to_string()],
        };
        assert!(valid.validate().is_ok());

        let invalid = RoutingConstraints {
            provider_allow: Some(vec![String::new()]),
            ..RoutingConstraints::default()
        };
        assert!(invalid.validate().is_err());

        let invalid_context = RoutingConstraints {
            min_context_window: Some(0),
            ..RoutingConstraints::default()
        };
        assert!(invalid_context.validate().is_err());
    }

    #[test]
    fn routing_constraints_default_preserves_legacy_behavior() {
        let constraints = RoutingConstraints::default();
        assert_eq!(constraints.min_context_window, None);
        assert_eq!(constraints.provider_allow, None);
        assert!(constraints.provider_deny.is_empty());
    }

    #[test]
    fn route_target_conditions_validate_bounds_and_reject_unknown_fields() {
        assert!(RouteTargetConditions::default().validate().is_ok());
        assert!(RouteTargetConditions {
            user: Some("tenant".to_string()),
            max_tokens_min: Some(8),
            max_tokens_max: Some(32),
            temperature_min: Some(0.2),
            temperature_max: Some(0.8),
            top_p_min: Some(0.1),
            top_p_max: Some(0.9),
            context_window_min: Some(4_096),
            context_window_max: Some(32_768),
        }
        .validate()
        .is_ok());
        assert!(RouteTargetConditions {
            max_tokens_min: Some(32),
            max_tokens_max: Some(8),
            ..RouteTargetConditions::default()
        }
        .validate()
        .is_err());
        assert!(RouteTargetConditions {
            context_window_min: Some(32_768),
            context_window_max: Some(4_096),
            ..RouteTargetConditions::default()
        }
        .validate()
        .is_err());
        assert!(
            serde_json::from_value::<RouteTargetConditions>(serde_json::json!({
                "user": "tenant",
                "expression": "true"
            }))
            .is_err()
        );
    }

    #[test]
    fn parameter_policy_validates_ranges_and_defaults_to_unlimited() {
        assert!(ParameterPolicy::default().validate().is_ok());
        assert!(ParameterPolicy {
            max_tokens: Some(0),
            ..ParameterPolicy::default()
        }
        .validate()
        .is_err());
        assert!(ParameterPolicy {
            temperature_min: Some(1.5),
            temperature_max: Some(0.5),
            ..ParameterPolicy::default()
        }
        .validate()
        .is_err());
        assert!(ParameterPolicy {
            top_p_max: Some(1.1),
            ..ParameterPolicy::default()
        }
        .validate()
        .is_err());
    }
}
