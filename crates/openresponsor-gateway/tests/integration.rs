use std::sync::Arc;
use std::time::Duration;

use openresponsor_config::BootstrapConfig;
use openresponsor_core::{
    new_id, now, ApiKey, AuditLog, AuthType, Budget, Capabilities, ContinuationJob,
    ContinuationStatus, Credential, Model, ModelSource, ParameterPolicy, Pricing, Provider,
    ProviderKind, ProviderSettings, RequestLog, RouteTarget, RouteTargetConditions,
    RoutingConstraints, RoutingStrategy, ToolRun, ToolRunStatus, UsageRecord, VirtualModel,
};
use openresponsor_gateway::{serve, GatewayState};
use openresponsor_secrets::{generate_api_key, hash_secret, Vault};
use openresponsor_store::{ResponseState, Store};
use openresponsor_testkit::MockUpstream;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

type UsageRow = (
    i64,
    Option<String>,
    i64,
    i64,
    i64,
    Option<i64>,
    Option<String>,
    bool,
    Option<i64>,
);

type LogRow = (
    i64,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    i64,
    i64,
);

struct Harness {
    base_url: String,
    store: Store,
    vault: Arc<Vault>,
    mock: MockUpstream,
    shutdown: Option<oneshot::Sender<()>>,
    join: Option<JoinHandle<()>>,
}

impl Harness {
    async fn start() -> Self {
        Self::start_with_config(BootstrapConfig::default()).await
    }

    async fn start_with_config(config: BootstrapConfig) -> Self {
        let mock = MockUpstream::start().await.expect("mock upstream");
        let store = Store::in_memory().await.expect("store");
        let vault = Arc::new(Vault::generate());
        let state = GatewayState::new(config, store.clone(), vault.clone()).expect("gateway state");
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test listener");
        let addr = listener.local_addr().expect("listener addr");
        let (tx, rx) = oneshot::channel::<()>();
        let join = tokio::spawn(async move {
            let _ = serve(listener, state, async move {
                let _ = rx.await;
            })
            .await;
        });
        Self {
            base_url: format!("http://{addr}"),
            store,
            vault,
            mock,
            shutdown: Some(tx),
            join: Some(join),
        }
    }

    fn client(&self) -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(15))
            .build()
            .expect("http client")
    }

    async fn seed_openai_provider(
        &self,
        secrets: &[&str],
        pricing: Option<Pricing>,
    ) -> (Provider, Model) {
        let ts = now();
        let provider = Provider {
            id: new_id(),
            name: "mock".to_string(),
            kind: ProviderKind::OpenAiCompatible,
            display_name: Some("Mock".to_string()),
            base_url: format!("{}/v1", self.mock.base_url()),
            auth_type: AuthType::Bearer,
            auth_header: None,
            settings: ProviderSettings::default(),
            enabled: true,
            created_at: ts,
            updated_at: ts,
        };
        self.store
            .insert_provider(&provider)
            .await
            .expect("insert provider");
        for (index, secret) in secrets.iter().enumerate() {
            let credential = Credential {
                id: new_id(),
                provider_id: provider.id.clone(),
                label: format!("cred-{index}"),
                secret_encrypted: self.vault.encrypt(secret).expect("encrypt credential"),
                metadata: json!({}),
                priority: (index + 1) as i32,
                enabled: true,
                expires_at: None,
                last_used_at: None,
                last_error: None,
                created_at: ts,
                updated_at: ts,
            };
            self.store
                .insert_credential(&credential)
                .await
                .expect("insert credential");
        }
        let model = Model {
            id: "mock/mock-model".to_string(),
            provider_id: provider.id.clone(),
            upstream_model_id: "mock-model".to_string(),
            display_name: Some("Mock Model".to_string()),
            capabilities: Capabilities::default(),
            context_window: Some(8192),
            max_output_tokens: None,
            pricing,
            enabled: true,
            source: ModelSource::Manual,
            metadata: json!({}),
            created_at: ts,
            updated_at: ts,
        };
        self.store.insert_model(&model).await.expect("insert model");
        (provider, model)
    }

    async fn seed_azure_provider(&self, secret: &str) -> (Provider, Model) {
        let ts = now();
        let provider = Provider {
            id: new_id(),
            name: "azure".to_string(),
            kind: ProviderKind::AzureOpenAi,
            display_name: Some("Mock Azure OpenAI".to_string()),
            base_url: self.mock.base_url(),
            auth_type: AuthType::Header,
            auth_header: None,
            settings: ProviderSettings {
                api_version: Some("2024-06-01".to_string()),
                azure_resource: None,
                ..ProviderSettings::default()
            },
            enabled: true,
            created_at: ts,
            updated_at: ts,
        };
        self.store
            .insert_provider(&provider)
            .await
            .expect("insert Azure provider");
        let credential = Credential {
            id: new_id(),
            provider_id: provider.id.clone(),
            label: "azure-cred".to_string(),
            secret_encrypted: self
                .vault
                .encrypt(secret)
                .expect("encrypt Azure credential"),
            metadata: json!({}),
            priority: 1,
            enabled: true,
            expires_at: None,
            last_used_at: None,
            last_error: None,
            created_at: ts,
            updated_at: ts,
        };
        self.store
            .insert_credential(&credential)
            .await
            .expect("insert Azure credential");
        let model = self.add_model(&provider, "gpt-4o-deployment", None).await;
        (provider, model)
    }

    async fn add_model(
        &self,
        provider: &Provider,
        upstream_id: &str,
        pricing: Option<Pricing>,
    ) -> Model {
        let ts = now();
        let upstream_lower = upstream_id.to_ascii_lowercase();
        let capabilities = if upstream_lower.contains("embedding") {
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
        } else if upstream_lower.contains("dall-e")
            || upstream_lower.contains("image-generation")
            || upstream_lower.contains("image_gen")
            || upstream_lower.contains("imagen")
        {
            Capabilities {
                chat: false,
                streaming: false,
                tools: false,
                vision: false,
                structured_output: false,
                reasoning: false,
                embeddings: false,
                images: true,
                image_edit: upstream_lower.contains("dall-e-2"),
                image_variation: upstream_lower.contains("dall-e-2"),
                audio: false,
            }
        } else if upstream_lower.contains("whisper")
            || upstream_lower.contains("transcri")
            || upstream_lower.contains("speech-to-text")
            || upstream_lower.contains("text-to-speech")
            || upstream_lower.contains("speech_generation")
            || upstream_lower.contains("tts-")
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
        };
        let model = Model {
            id: format!("{}/{}", provider.name, upstream_id),
            provider_id: provider.id.clone(),
            upstream_model_id: upstream_id.to_string(),
            display_name: Some(upstream_id.to_string()),
            capabilities,
            context_window: None,
            max_output_tokens: None,
            pricing,
            enabled: true,
            source: ModelSource::Manual,
            metadata: json!({}),
            created_at: ts,
            updated_at: ts,
        };
        self.store.insert_model(&model).await.expect("insert model");
        model
    }

    async fn seed_anthropic_provider(
        &self,
        secrets: &[&str],
        pricing: Option<Pricing>,
    ) -> (Provider, Model) {
        let ts = now();
        let provider = Provider {
            id: new_id(),
            name: "claude".to_string(),
            kind: ProviderKind::Anthropic,
            display_name: Some("Mock Anthropic".to_string()),
            base_url: format!("{}/v1", self.mock.base_url()),
            auth_type: AuthType::Header,
            auth_header: Some("x-api-key".to_string()),
            settings: ProviderSettings::default(),
            enabled: true,
            created_at: ts,
            updated_at: ts,
        };
        self.store
            .insert_provider(&provider)
            .await
            .expect("insert anthropic provider");
        for (index, secret) in secrets.iter().enumerate() {
            let credential = Credential {
                id: new_id(),
                provider_id: provider.id.clone(),
                label: format!("claude-cred-{index}"),
                secret_encrypted: self.vault.encrypt(secret).expect("encrypt credential"),
                metadata: json!({}),
                priority: (index + 1) as i32,
                enabled: true,
                expires_at: None,
                last_used_at: None,
                last_error: None,
                created_at: ts,
                updated_at: ts,
            };
            self.store
                .insert_credential(&credential)
                .await
                .expect("insert credential");
        }
        let model = self.add_model(&provider, "claude-mock", pricing).await;
        (provider, model)
    }

    async fn seed_gemini_provider(
        &self,
        secrets: &[&str],
        pricing: Option<Pricing>,
    ) -> (Provider, Model) {
        let ts = now();
        let provider = Provider {
            id: new_id(),
            name: "gemini".to_string(),
            kind: ProviderKind::Gemini,
            display_name: Some("Mock Gemini".to_string()),
            base_url: format!("{}/v1beta", self.mock.base_url()),
            auth_type: AuthType::Header,
            auth_header: Some("x-goog-api-key".to_string()),
            settings: ProviderSettings::default(),
            enabled: true,
            created_at: ts,
            updated_at: ts,
        };
        self.store
            .insert_provider(&provider)
            .await
            .expect("insert Gemini provider");
        for (index, secret) in secrets.iter().enumerate() {
            let credential = Credential {
                id: new_id(),
                provider_id: provider.id.clone(),
                label: format!("gemini-cred-{index}"),
                secret_encrypted: self.vault.encrypt(secret).expect("encrypt credential"),
                metadata: json!({}),
                priority: (index + 1) as i32,
                enabled: true,
                expires_at: None,
                last_used_at: None,
                last_error: None,
                created_at: ts,
                updated_at: ts,
            };
            self.store
                .insert_credential(&credential)
                .await
                .expect("insert Gemini credential");
        }
        let model = self.add_model(&provider, "gemini-2.0-flash", pricing).await;
        (provider, model)
    }

    async fn add_virtual(
        &self,
        name: &str,
        strategy: RoutingStrategy,
        targets: &[(&str, i32, u32)],
    ) {
        let ts = now();
        let virtual_model = VirtualModel {
            id: name.to_string(),
            display_name: Some(name.to_string()),
            description: None,
            strategy,
            enabled: true,
            constraints: RoutingConstraints::default(),
            parameter_policy: ParameterPolicy::default(),
            metadata: json!({}),
            created_at: ts,
            updated_at: ts,
        };
        self.store
            .insert_virtual_model(&virtual_model)
            .await
            .expect("insert virtual model");
        for (model_id, priority, weight) in targets {
            let target = RouteTarget {
                id: new_id(),
                virtual_model_id: name.to_string(),
                model_id: model_id.to_string(),
                priority: *priority,
                weight: *weight,
                enabled: true,
                constraints: RoutingConstraints::default(),
                conditions: RouteTargetConditions::default(),
                created_at: ts,
                updated_at: ts,
            };
            self.store
                .insert_route_target(&target)
                .await
                .expect("insert route target");
        }
    }

    async fn usage_meta(
        &self,
        request_id: &str,
    ) -> Option<(String, Option<String>, Option<String>)> {
        sqlx::query_as::<_, (String, Option<String>, Option<String>)>(
            "SELECT endpoint, model_id, virtual_model FROM usage_records WHERE request_id = ?",
        )
        .bind(request_id)
        .fetch_optional(self.store.pool())
        .await
        .expect("query usage meta")
    }

    async fn create_key(&self, allowed_models: Option<Vec<&str>>) -> (String, ApiKey) {
        self.create_key_with_limits(allowed_models, None, None, None, Budget::default())
            .await
    }

    async fn create_key_with_limits(
        &self,
        allowed_models: Option<Vec<&str>>,
        rpm_limit: Option<u32>,
        tpm_limit: Option<u64>,
        concurrency_limit: Option<u32>,
        budget: Budget,
    ) -> (String, ApiKey) {
        let generated = generate_api_key();
        let ts = now();
        let key = ApiKey {
            id: new_id(),
            name: "test".to_string(),
            key_prefix: generated.prefix,
            key_hash: generated.hash,
            scopes: vec!["models".to_string(), "chat".to_string()],
            allowed_models: allowed_models.map(|models| {
                models
                    .into_iter()
                    .map(ToString::to_string)
                    .collect::<Vec<String>>()
            }),
            rpm_limit,
            tpm_limit,
            concurrency_limit,
            budget,
            parameter_policy: ParameterPolicy::default(),
            expires_at: None,
            enabled: true,
            last_used_at: None,
            created_at: ts,
            updated_at: ts,
        };
        self.store
            .insert_api_key(&key)
            .await
            .expect("insert api key");
        (generated.plaintext, key)
    }

    async fn usage_row(&self, request_id: &str) -> Option<UsageRow> {
        sqlx::query_as::<_, UsageRow>(
            "SELECT status, error_class, input_tokens, output_tokens, cached_input_tokens, cost_micros, currency, usage_estimated, ttft_ms
             FROM usage_records WHERE request_id = ?",
        )
        .bind(request_id)
        .fetch_optional(self.store.pool())
        .await
        .expect("query usage row")
    }

    async fn request_log_row(&self, request_id: &str) -> Option<LogRow> {
        sqlx::query_as::<_, LogRow>(
            "SELECT status, model, resolved_model, provider_id, credential_id, bytes_in, bytes_out
             FROM request_logs WHERE request_id = ?",
        )
        .bind(request_id)
        .fetch_optional(self.store.pool())
        .await
        .expect("query request log row")
    }

    async fn set_admin_token(&self, token: &str) {
        self.store
            .set_setting("admin_token_hash", &hash_secret(token))
            .await
            .expect("set admin token");
    }

    async fn insert_old_observability(&self, api_key_id: Option<&str>) {
        let old = now() - chrono::Duration::days(2);
        let request_id = new_id();
        self.store
            .insert_request_log(&RequestLog {
                request_id: request_id.clone(),
                created_at: old,
                method: "GET".to_string(),
                path: "/old".to_string(),
                api_key_id: api_key_id.map(ToString::to_string),
                model: Some("old-model".to_string()),
                resolved_model: None,
                provider_id: None,
                credential_id: None,
                status: 200,
                error_code: None,
                latency_ms: 1,
                ttft_ms: None,
                bytes_in: 0,
                bytes_out: 0,
                client_ip: None,
                user_agent: None,
                metadata: json!({}),
            })
            .await
            .expect("insert old request log");
        self.store
            .insert_usage_record(&UsageRecord {
                id: new_id(),
                request_id,
                created_at: old,
                api_key_id: api_key_id.map(ToString::to_string),
                virtual_model: None,
                model_id: Some("old-model".to_string()),
                provider_id: None,
                credential_id: None,
                endpoint: "chat.completions".to_string(),
                stream: false,
                status: 200,
                error_class: None,
                input_tokens: 1,
                output_tokens: 1,
                cached_input_tokens: 0,
                reasoning_tokens: 0,
                cost_micros: Some(1),
                currency: Some("USD".to_string()),
                latency_ms: 1,
                ttft_ms: None,
                upstream_status: Some(200),
                usage_estimated: false,
            })
            .await
            .expect("insert old usage");
        self.store
            .insert_audit_log(&AuditLog {
                id: new_id(),
                created_at: old,
                actor: "test".to_string(),
                action: "old".to_string(),
                resource_type: "test".to_string(),
                resource_id: None,
                before: None,
                after: None,
                ip: None,
            })
            .await
            .expect("insert old audit");
        if let Some(api_key_id) = api_key_id {
            self.store
                .insert_response_state(&ResponseState {
                    id: new_id(),
                    api_key_id: api_key_id.to_string(),
                    created_at: old,
                    model: "old-model".to_string(),
                    status: "completed".to_string(),
                    previous_response_id: None,
                    conversation_id: None,
                    output: json!([]),
                    messages: json!([]),
                    expires_at: old,
                })
                .await
                .expect("insert old response state");
        }
    }

    async fn observability_counts(&self) -> (i64, i64, i64, i64) {
        let logs = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM request_logs")
            .fetch_one(self.store.pool())
            .await
            .expect("count logs");
        let usage = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM usage_records")
            .fetch_one(self.store.pool())
            .await
            .expect("count usage");
        let responses = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM response_states")
            .fetch_one(self.store.pool())
            .await
            .expect("count responses");
        let audit = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM audit_logs")
            .fetch_one(self.store.pool())
            .await
            .expect("count audit");
        (logs, usage, responses, audit)
    }

    async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(join) = self.join.take() {
            let _ = tokio::time::timeout(Duration::from_secs(3), join).await;
        }
        self.mock.shutdown().await;
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(join) = self.join.take() {
            join.abort();
        }
    }
}

fn pricing(input: f64, output: f64) -> Pricing {
    Pricing {
        currency: "USD".to_string(),
        input_per_million: input,
        output_per_million: output,
        cached_input_per_million: None,
    }
}

async fn post_chat(
    client: &reqwest::Client,
    base_url: &str,
    key: &str,
    body: &Value,
) -> reqwest::Response {
    client
        .post(format!("{base_url}/v1/chat/completions"))
        .header("authorization", format!("Bearer {key}"))
        .json(body)
        .send()
        .await
        .expect("send chat request")
}

async fn post_embeddings(
    client: &reqwest::Client,
    base_url: &str,
    key: &str,
    body: &Value,
) -> reqwest::Response {
    client
        .post(format!("{base_url}/v1/embeddings"))
        .header("authorization", format!("Bearer {key}"))
        .json(body)
        .send()
        .await
        .expect("send embeddings request")
}

async fn post_images(
    client: &reqwest::Client,
    base_url: &str,
    key: &str,
    body: &Value,
) -> reqwest::Response {
    client
        .post(format!("{base_url}/v1/images/generations"))
        .header("authorization", format!("Bearer {key}"))
        .json(body)
        .send()
        .await
        .expect("send image generation request")
}

async fn post_image_multipart(
    client: &reqwest::Client,
    base_url: &str,
    path: &str,
    key: Option<&str>,
    form: reqwest::multipart::Form,
) -> reqwest::Response {
    let mut request = client.post(format!("{base_url}{path}")).multipart(form);
    if let Some(key) = key {
        request = request.header("authorization", format!("Bearer {key}"));
    }
    request.send().await.expect("send image multipart request")
}

async fn post_audio(
    client: &reqwest::Client,
    base_url: &str,
    key: Option<&str>,
    form: reqwest::multipart::Form,
) -> reqwest::Response {
    let mut request = client
        .post(format!("{base_url}/v1/audio/transcriptions"))
        .multipart(form);
    if let Some(key) = key {
        request = request.header("authorization", format!("Bearer {key}"));
    }
    request
        .send()
        .await
        .expect("send audio transcription request")
}

async fn post_speech(
    client: &reqwest::Client,
    base_url: &str,
    key: Option<&str>,
    body: &Value,
) -> reqwest::Response {
    let mut request = client
        .post(format!("{base_url}/v1/audio/speech"))
        .json(body);
    if let Some(key) = key {
        request = request.header("authorization", format!("Bearer {key}"));
    }
    request.send().await.expect("send audio speech request")
}

#[tokio::test]
async fn image_generation_supports_urls_base64_and_errors() {
    let harness = Harness::start().await;
    let client = harness.client();
    let (provider, _chat_model) = harness
        .seed_openai_provider(&["sk-test"], Some(pricing(2.0, 0.0)))
        .await;
    let image_model = harness
        .add_model(&provider, "dall-e-3", Some(pricing(2.0, 0.0)))
        .await;
    let (key, _) = harness.create_key(None).await;

    let response = post_images(
        &client,
        &harness.base_url,
        &key,
        &json!({
            "model": image_model.id.clone(),
            "prompt": "a red kite over a lake",
            "n": 2,
            "size": "1024x1024",
            "quality": "hd",
            "style": "vivid",
            "response_format": "url",
            "user": "integration-test"
        }),
    )
    .await;
    assert_eq!(response.status(), 200);
    let request_id = header_value(&response, "x-request-id");
    let body: Value = response.json().await.expect("image response");
    assert_eq!(body["data"].as_array().expect("image data").len(), 2);
    assert!(body["data"][0]["url"].as_str().is_some());
    let upstream = harness
        .mock
        .requests()
        .into_iter()
        .find(|request| request.path == "/v1/images/generations")
        .expect("image upstream request");
    assert_eq!(upstream.body["model"], "dall-e-3");
    assert_eq!(upstream.body["prompt"], "a red kite over a lake");
    assert_eq!(upstream.body["n"], 2);
    assert_eq!(upstream.body["quality"], "hd");
    assert_eq!(upstream.body["style"], "vivid");
    assert_eq!(upstream.body["response_format"], "url");
    let usage = harness
        .usage_row(&request_id)
        .await
        .expect("image usage row");
    assert_eq!(usage.0, 200);
    assert!(usage.2 > 0);
    assert!(usage.8.is_none());
    assert_eq!(
        harness
            .usage_meta(&request_id)
            .await
            .expect("image usage metadata")
            .0,
        "/v1/images/generations"
    );

    let response = post_images(
        &client,
        &harness.base_url,
        &key,
        &json!({
            "model": image_model.id.clone(),
            "prompt": "a blue kite",
            "n": 2,
            "response_format": "b64_json"
        }),
    )
    .await;
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.expect("base64 image response");
    assert_eq!(body["data"].as_array().expect("base64 image data").len(), 2);
    assert!(body["data"][0]["b64_json"].as_str().is_some());

    let before = harness.mock.request_count();
    let response = post_images(
        &client,
        &harness.base_url,
        &key,
        &json!({
            "model": image_model.id.clone(),
            "prompt": "a green kite",
            "stream": true
        }),
    )
    .await;
    assert_eq!(response.status(), 400);
    let body: Value = response
        .json()
        .await
        .expect("unsupported image field error");
    assert_eq!(body["error"]["code"], "invalid_request");
    assert_eq!(harness.mock.request_count(), before);

    let response = post_images(
        &client,
        &harness.base_url,
        "sk-missing",
        &json!({"model": image_model.id.clone(), "prompt": "a kite"}),
    )
    .await;
    assert_eq!(response.status(), 401);

    let response = post_images(
        &client,
        &harness.base_url,
        &key,
        &json!({"prompt": "a kite"}),
    )
    .await;
    assert_eq!(response.status(), 400);

    let response = post_images(
        &client,
        &harness.base_url,
        &key,
        &json!({"model": "mock/does-not-exist", "prompt": "a kite"}),
    )
    .await;
    assert_eq!(response.status(), 404);

    harness.mock.force_error_for_model(
        "dall-e-3",
        400,
        json!({
            "error": {
                "message": "bad image request",
                "type": "invalid_request_error",
                "code": "bad_input"
            }
        }),
    );
    let response = post_images(
        &client,
        &harness.base_url,
        &key,
        &json!({"model": image_model.id, "prompt": "a kite"}),
    )
    .await;
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.expect("image upstream error");
    assert_eq!(body["error"]["code"], "bad_input");

    harness.shutdown().await;
}

#[tokio::test]
async fn image_edits_and_variations_support_multipart_and_limits() {
    let harness = Harness::start().await;
    let client = harness.client();
    let (provider, _chat_model) = harness
        .seed_openai_provider(&["sk-test"], Some(pricing(2.0, 0.0)))
        .await;
    let image_model = harness
        .add_model(&provider, "dall-e-2", Some(pricing(2.0, 0.0)))
        .await;
    let (key, _) = harness.create_key(None).await;

    let edit_form = reqwest::multipart::Form::new()
        .part(
            "image",
            reqwest::multipart::Part::bytes(b"fake-image".to_vec())
                .file_name("source.png")
                .mime_str("image/png")
                .expect("image mime"),
        )
        .part(
            "mask",
            reqwest::multipart::Part::bytes(b"fake-mask".to_vec())
                .file_name("mask.png")
                .mime_str("image/png")
                .expect("mask mime"),
        )
        .text("model", image_model.id.clone())
        .text("prompt", "replace the sky")
        .text("n", "2")
        .text("size", "512x512")
        .text("response_format", "b64_json")
        .text("user", "integration-test");
    let response = post_image_multipart(
        &client,
        &harness.base_url,
        "/v1/images/edits",
        Some(&key),
        edit_form,
    )
    .await;
    assert_eq!(response.status(), 200);
    let request_id = header_value(&response, "x-request-id");
    let body: Value = response.json().await.expect("image edit response");
    assert_eq!(body["data"].as_array().expect("edit data").len(), 2);
    assert!(body["data"][0]["b64_json"].as_str().is_some());
    let upstream = harness
        .mock
        .requests()
        .into_iter()
        .find(|request| request.path == "/v1/images/edits")
        .expect("image edit upstream request");
    assert_eq!(upstream.body["model"], "dall-e-2");
    assert_eq!(upstream.body["prompt"], "replace the sky");
    assert_eq!(upstream.body["n"], "2");
    assert_eq!(upstream.body["image"]["filename"], "source.png");
    assert_eq!(upstream.body["image"]["bytes"], 10);
    assert_eq!(upstream.body["mask"]["filename"], "mask.png");
    assert_eq!(upstream.body["mask"]["bytes"], 9);
    assert_eq!(
        harness
            .usage_meta(&request_id)
            .await
            .expect("image edit usage metadata")
            .0,
        "/v1/images/edits"
    );

    let variation_form = reqwest::multipart::Form::new()
        .part(
            "image",
            reqwest::multipart::Part::bytes(b"variation".to_vec())
                .file_name("source.webp")
                .mime_str("image/webp")
                .expect("variation mime"),
        )
        .text("model", image_model.id.clone())
        .text("n", "2")
        .text("response_format", "url");
    let response = post_image_multipart(
        &client,
        &harness.base_url,
        "/v1/images/variations",
        Some(&key),
        variation_form,
    )
    .await;
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.expect("image variation response");
    assert_eq!(body["data"].as_array().expect("variation data").len(), 2);
    assert!(body["data"][0]["url"].as_str().is_some());

    let before = harness.mock.request_count();
    let invalid_form = reqwest::multipart::Form::new()
        .part(
            "image",
            reqwest::multipart::Part::bytes(b"image".to_vec())
                .file_name("source.png")
                .mime_str("image/png")
                .expect("image mime"),
        )
        .text("model", image_model.id.clone())
        .text("prompt", "not supported");
    let response = post_image_multipart(
        &client,
        &harness.base_url,
        "/v1/images/variations",
        Some(&key),
        invalid_form,
    )
    .await;
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.expect("variation field error");
    assert_eq!(body["error"]["code"], "invalid_request");
    assert_eq!(harness.mock.request_count(), before);

    let invalid_type_form = reqwest::multipart::Form::new()
        .part(
            "image",
            reqwest::multipart::Part::bytes(b"image".to_vec())
                .file_name("source.txt")
                .mime_str("text/plain")
                .expect("text mime"),
        )
        .text("model", image_model.id.clone())
        .text("prompt", "edit");
    let response = post_image_multipart(
        &client,
        &harness.base_url,
        "/v1/images/edits",
        Some(&key),
        invalid_type_form,
    )
    .await;
    assert_eq!(response.status(), 400);

    let missing_model_form = reqwest::multipart::Form::new().part(
        "image",
        reqwest::multipart::Part::bytes(b"image".to_vec())
            .file_name("source.png")
            .mime_str("image/png")
            .expect("image mime"),
    );
    let response = post_image_multipart(
        &client,
        &harness.base_url,
        "/v1/images/edits",
        Some(&key),
        missing_model_form,
    )
    .await;
    assert_eq!(response.status(), 400);

    let auth_form = reqwest::multipart::Form::new()
        .part(
            "image",
            reqwest::multipart::Part::bytes(b"image".to_vec())
                .file_name("source.png")
                .mime_str("image/png")
                .expect("image mime"),
        )
        .text("model", image_model.id.clone())
        .text("prompt", "edit");
    let response = post_image_multipart(
        &client,
        &harness.base_url,
        "/v1/images/edits",
        None,
        auth_form,
    )
    .await;
    assert_eq!(response.status(), 401);

    harness.mock.force_error_for_model(
        "dall-e-2",
        400,
        json!({
            "error": {
                "message": "bad image edit request",
                "type": "invalid_request_error",
                "code": "bad_input"
            }
        }),
    );
    let upstream_error_form = reqwest::multipart::Form::new()
        .part(
            "image",
            reqwest::multipart::Part::bytes(b"image".to_vec())
                .file_name("source.png")
                .mime_str("image/png")
                .expect("image mime"),
        )
        .text("model", image_model.id.clone())
        .text("prompt", "edit");
    let response = post_image_multipart(
        &client,
        &harness.base_url,
        "/v1/images/edits",
        Some(&key),
        upstream_error_form,
    )
    .await;
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.expect("image edit upstream error");
    assert_eq!(body["error"]["code"], "bad_input");

    harness.shutdown().await;

    let mut config = BootstrapConfig::default();
    config.server.request_body_limit_bytes = 128;
    let limited = Harness::start_with_config(config).await;
    let limited_client = limited.client();
    let (provider, _chat_model) = limited.seed_openai_provider(&["sk-test"], None).await;
    let image_model = limited.add_model(&provider, "dall-e-2", None).await;
    let (key, _) = limited.create_key(None).await;
    let large_form = reqwest::multipart::Form::new()
        .part(
            "image",
            reqwest::multipart::Part::bytes(vec![b'x'; 1024])
                .file_name("large.png")
                .mime_str("image/png")
                .expect("image mime"),
        )
        .text("model", image_model.id)
        .text("prompt", "edit");
    let response = post_image_multipart(
        &limited_client,
        &limited.base_url,
        "/v1/images/edits",
        Some(&key),
        large_form,
    )
    .await;
    assert_eq!(response.status(), 400);
    assert_eq!(limited.mock.request_count(), 0);
    limited.shutdown().await;
}

#[tokio::test]
async fn audio_transcriptions_support_multipart_formats_and_limits() {
    let harness = Harness::start().await;
    let client = harness.client();
    let (provider, _chat_model) = harness
        .seed_openai_provider(&["sk-test"], Some(pricing(2.0, 0.0)))
        .await;
    let audio_model = harness
        .add_model(&provider, "whisper-1", Some(pricing(2.0, 0.0)))
        .await;
    let (key, _) = harness.create_key(None).await;

    let form = reqwest::multipart::Form::new()
        .part(
            "file",
            reqwest::multipart::Part::bytes(b"fake-wav-data".to_vec())
                .file_name("sample.wav")
                .mime_str("audio/wav")
                .expect("audio mime"),
        )
        .text("model", audio_model.id.clone())
        .text("language", "en")
        .text("prompt", "technical terms")
        .text("response_format", "verbose_json")
        .text("temperature", "0.2")
        .text("timestamp_granularities[]", "segment")
        .text("timestamp_granularities[]", "word");
    let response = post_audio(&client, &harness.base_url, Some(&key), form).await;
    assert_eq!(response.status(), 200);
    let request_id = header_value(&response, "x-request-id");
    let body: Value = response
        .json()
        .await
        .expect("verbose transcription response");
    assert_eq!(body["text"], "Hello from transcription");
    assert_eq!(body["segments"][0]["start"], 0.0);
    let upstream = harness
        .mock
        .requests()
        .into_iter()
        .find(|request| request.path == "/v1/audio/transcriptions")
        .expect("audio upstream request");
    assert_eq!(upstream.body["model"], "whisper-1");
    assert_eq!(upstream.body["language"], "en");
    assert_eq!(upstream.body["response_format"], "verbose_json");
    assert_eq!(upstream.body["timestamp_granularities"][1], "word");
    assert_eq!(upstream.body["file"]["filename"], "sample.wav");
    assert_eq!(upstream.body["file"]["bytes"], 13);
    let usage = harness
        .usage_row(&request_id)
        .await
        .expect("audio usage row");
    assert_eq!(usage.0, 200);
    assert!(usage.2 > 0);
    assert_eq!(
        harness
            .usage_meta(&request_id)
            .await
            .expect("audio usage metadata")
            .0,
        "/v1/audio/transcriptions"
    );

    for (format, expected_content_type) in [
        ("json", "application/json"),
        ("text", "text/plain"),
        ("srt", "text/plain"),
        ("vtt", "text/vtt"),
    ] {
        let form = reqwest::multipart::Form::new()
            .part(
                "file",
                reqwest::multipart::Part::bytes(b"fake-audio".to_vec())
                    .file_name("sample.mp3")
                    .mime_str("audio/mpeg")
                    .expect("audio mime"),
            )
            .text("model", audio_model.id.clone())
            .text("response_format", format);
        let response = post_audio(&client, &harness.base_url, Some(&key), form).await;
        assert_eq!(response.status(), 200);
        assert_eq!(
            response
                .headers()
                .get("content-type")
                .and_then(|value| value.to_str().ok()),
            Some(expected_content_type)
        );
        if format == "json" {
            let body: Value = response.json().await.expect("json transcription response");
            assert_eq!(body["text"], "Hello from transcription");
        } else {
            assert!(response
                .text()
                .await
                .expect("text transcription response")
                .contains("Hello"));
        }
    }

    let before = harness.mock.request_count();
    let form = reqwest::multipart::Form::new()
        .part(
            "file",
            reqwest::multipart::Part::bytes(b"fake-audio".to_vec()).file_name("sample.mp3"),
        )
        .text("model", audio_model.id.clone())
        .text("stream", "true");
    let response = post_audio(&client, &harness.base_url, Some(&key), form).await;
    assert_eq!(response.status(), 400);
    let body: Value = response
        .json()
        .await
        .expect("unsupported audio field error");
    assert_eq!(body["error"]["code"], "unsupported_field");
    assert_eq!(harness.mock.request_count(), before);

    let form = reqwest::multipart::Form::new().part(
        "file",
        reqwest::multipart::Part::bytes(b"fake-audio".to_vec()).file_name("sample.mp3"),
    );
    let response = post_audio(&client, &harness.base_url, None, form).await;
    assert_eq!(response.status(), 401);

    let form = reqwest::multipart::Form::new().part(
        "file",
        reqwest::multipart::Part::bytes(b"fake-audio".to_vec()).file_name("sample.mp3"),
    );
    let response = post_audio(&client, &harness.base_url, Some(&key), form).await;
    assert_eq!(response.status(), 400);

    harness.mock.force_error_for_model(
        "whisper-1",
        400,
        json!({
            "error": {
                "message": "bad transcription request",
                "type": "invalid_request_error",
                "code": "bad_input"
            }
        }),
    );
    let form = reqwest::multipart::Form::new()
        .part(
            "file",
            reqwest::multipart::Part::bytes(b"fake-audio".to_vec()).file_name("sample.mp3"),
        )
        .text("model", audio_model.id.clone());
    let response = post_audio(&client, &harness.base_url, Some(&key), form).await;
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.expect("audio upstream error");
    assert_eq!(body["error"]["code"], "bad_input");

    harness.shutdown().await;

    let mut config = BootstrapConfig::default();
    config.server.request_body_limit_bytes = 128;
    let limited = Harness::start_with_config(config).await;
    let limited_client = limited.client();
    let (provider, _chat_model) = limited.seed_openai_provider(&["sk-test"], None).await;
    let audio_model = limited.add_model(&provider, "whisper-1", None).await;
    let (key, _) = limited.create_key(None).await;
    let form = reqwest::multipart::Form::new()
        .part(
            "file",
            reqwest::multipart::Part::bytes(vec![b'x'; 1024]).file_name("large.wav"),
        )
        .text("model", audio_model.id);
    let response = post_audio(&limited_client, &limited.base_url, Some(&key), form).await;
    assert_eq!(response.status(), 400);
    assert_eq!(limited.mock.request_count(), 0);
    limited.shutdown().await;
}

#[tokio::test]
async fn audio_speech_supports_json_audio_and_errors() {
    let harness = Harness::start().await;
    let client = harness.client();
    let (provider, _chat_model) = harness
        .seed_openai_provider(&["sk-test"], Some(pricing(2.0, 0.0)))
        .await;
    let speech_model = harness
        .add_model(&provider, "tts-1", Some(pricing(2.0, 0.0)))
        .await;
    let (key, _) = harness.create_key(None).await;

    let response = post_speech(
        &client,
        &harness.base_url,
        Some(&key),
        &json!({
            "model": speech_model.id.clone(),
            "input": "Hello from OpenResponsor",
            "voice": "alloy",
            "response_format": "wav",
            "speed": 1.25
        }),
    )
    .await;
    assert_eq!(response.status(), 200);
    let request_id = header_value(&response, "x-request-id");
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("audio/wav")
    );
    let audio = response.bytes().await.expect("speech audio bytes");
    assert_eq!(audio.as_ref(), b"FAKE-WAV");
    let upstream = harness
        .mock
        .requests()
        .into_iter()
        .find(|request| request.path == "/v1/audio/speech")
        .expect("speech upstream request");
    assert_eq!(upstream.body["model"], "tts-1");
    assert_eq!(upstream.body["input"], "Hello from OpenResponsor");
    assert_eq!(upstream.body["voice"], "alloy");
    assert_eq!(upstream.body["response_format"], "wav");
    assert_eq!(upstream.body["speed"], 1.25);
    let usage = harness
        .usage_row(&request_id)
        .await
        .expect("speech usage row");
    assert_eq!(usage.0, 200);
    assert!(usage.2 > 0);
    assert_eq!(
        harness
            .usage_meta(&request_id)
            .await
            .expect("speech usage metadata")
            .0,
        "/v1/audio/speech"
    );

    for (format, expected_content_type, expected_body) in [
        ("mp3", "audio/mpeg", b"FAKE-MP3".as_slice()),
        ("opus", "audio/ogg", b"FAKE-OPUS".as_slice()),
        ("aac", "audio/aac", b"FAKE-AAC".as_slice()),
        ("flac", "audio/flac", b"FAKE-FLAC".as_slice()),
        ("pcm", "audio/pcm", b"FAKE-PCM".as_slice()),
    ] {
        let response = post_speech(
            &client,
            &harness.base_url,
            Some(&key),
            &json!({
                "model": speech_model.id.clone(),
                "input": "format check",
                "voice": "nova",
                "response_format": format
            }),
        )
        .await;
        assert_eq!(response.status(), 200);
        assert_eq!(
            response
                .headers()
                .get("content-type")
                .and_then(|value| value.to_str().ok()),
            Some(expected_content_type)
        );
        assert_eq!(
            response
                .bytes()
                .await
                .expect("speech format bytes")
                .as_ref(),
            expected_body
        );
    }

    let before = harness.mock.request_count();
    let response = post_speech(
        &client,
        &harness.base_url,
        Some(&key),
        &json!({
            "model": speech_model.id.clone(),
            "input": "hello",
            "voice": "alloy",
            "instructions": "unsupported"
        }),
    )
    .await;
    assert_eq!(response.status(), 400);
    let body: Value = response
        .json()
        .await
        .expect("unsupported speech field error");
    assert_eq!(body["error"]["code"], "invalid_request");
    assert_eq!(harness.mock.request_count(), before);

    let response = post_speech(
        &client,
        &harness.base_url,
        None,
        &json!({
            "model": speech_model.id.clone(),
            "input": "hello",
            "voice": "alloy"
        }),
    )
    .await;
    assert_eq!(response.status(), 401);

    let response = post_speech(
        &client,
        &harness.base_url,
        Some(&key),
        &json!({"input": "hello", "voice": "alloy"}),
    )
    .await;
    assert_eq!(response.status(), 400);

    harness.mock.force_error_for_model(
        "tts-1",
        400,
        json!({
            "error": {
                "message": "bad speech request",
                "type": "invalid_request_error",
                "code": "bad_input"
            }
        }),
    );
    let response = post_speech(
        &client,
        &harness.base_url,
        Some(&key),
        &json!({
            "model": speech_model.id,
            "input": "hello",
            "voice": "alloy"
        }),
    )
    .await;
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.expect("speech upstream error");
    assert_eq!(body["error"]["code"], "bad_input");

    harness.shutdown().await;
}

#[tokio::test]
async fn embeddings_proxy_supports_strings_arrays_limits_and_errors() {
    let harness = Harness::start().await;
    let client = harness.client();
    let (provider, _chat_model) = harness
        .seed_openai_provider(&["sk-test"], Some(pricing(2.0, 0.0)))
        .await;
    let embedding_model = harness
        .add_model(&provider, "text-embedding-3-small", Some(pricing(2.0, 0.0)))
        .await;
    let (key, _) = harness.create_key(None).await;

    let response = post_embeddings(
        &client,
        &harness.base_url,
        &key,
        &json!({
            "model": embedding_model.id.clone(),
            "input": "hello embeddings",
            "encoding_format": "float",
            "dimensions": 3,
            "user": "integration-test"
        }),
    )
    .await;
    assert_eq!(response.status(), 200);
    let request_id = header_value(&response, "x-request-id");
    let body: Value = response.json().await.expect("embedding response");
    assert_eq!(body["object"], "list");
    assert_eq!(body["data"][0]["object"], "embedding");
    assert_eq!(body["usage"]["prompt_tokens"], 7);
    let upstream = harness
        .mock
        .requests()
        .into_iter()
        .find(|request| request.path == "/v1/embeddings")
        .expect("embedding upstream request");
    assert_eq!(upstream.body["model"], "text-embedding-3-small");
    assert_eq!(upstream.body["input"], "hello embeddings");
    assert_eq!(upstream.body["dimensions"], 3);
    assert_eq!(upstream.body["encoding_format"], "float");
    let usage = harness.usage_row(&request_id).await.expect("usage row");
    assert_eq!(usage.0, 200);
    assert_eq!(usage.2, 7);
    assert_eq!(usage.3, 0);
    assert_eq!(
        harness
            .usage_meta(&request_id)
            .await
            .expect("usage metadata")
            .0,
        "/v1/embeddings"
    );

    let response = post_embeddings(
        &client,
        &harness.base_url,
        &key,
        &json!({
            "model": embedding_model.id.clone(),
            "input": ["one", "two"]
        }),
    )
    .await;
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.expect("array embedding response");
    assert_eq!(body["data"].as_array().expect("embedding data").len(), 2);

    let before = harness.mock.request_count();
    let response = post_embeddings(
        &client,
        &harness.base_url,
        &key,
        &json!({
            "model": embedding_model.id.clone(),
            "input": "hello",
            "stream": true
        }),
    )
    .await;
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.expect("unsupported field error");
    assert_eq!(body["error"]["code"], "invalid_request");
    assert_eq!(harness.mock.request_count(), before);

    let response = post_embeddings(
        &client,
        &harness.base_url,
        "sk-missing",
        &json!({
            "model": embedding_model.id.clone(),
            "input": "hello"
        }),
    )
    .await;
    assert_eq!(response.status(), 401);

    let response = post_embeddings(
        &client,
        &harness.base_url,
        &key,
        &json!({"model": "mock/does-not-exist", "input": "hello"}),
    )
    .await;
    assert_eq!(response.status(), 404);

    harness
        .mock
        .force_error_for_model("text-embedding-3-small", 400, json!({
            "error": {"message": "bad embedding request", "type": "invalid_request_error", "code": "bad_input"}
        }));
    let response = post_embeddings(
        &client,
        &harness.base_url,
        &key,
        &json!({"model": embedding_model.id, "input": "hello"}),
    )
    .await;
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.expect("upstream error");
    assert_eq!(body["error"]["code"], "bad_input");

    harness.shutdown().await;
}

#[tokio::test]
async fn azure_openai_uses_deployment_urls_and_api_key_header() {
    let harness = Harness::start().await;
    let client = harness.client();
    let (provider, chat_model) = harness.seed_azure_provider("azure-upstream-secret").await;
    let embedding_model = harness
        .add_model(&provider, "text-embedding-deployment", None)
        .await;
    let (key, _) = harness.create_key(None).await;

    let response = post_chat(
        &client,
        &harness.base_url,
        &key,
        &json!({
            "model": chat_model.id,
            "messages": [{"role": "user", "content": "hello Azure"}]
        }),
    )
    .await;
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.expect("Azure chat response");
    assert_eq!(body["object"], "chat.completion");

    let chat_request = harness
        .mock
        .requests()
        .into_iter()
        .find(|request| {
            request
                .path
                .contains("/openai/deployments/gpt-4o-deployment/")
        })
        .expect("Azure chat upstream request");
    assert_eq!(
        chat_request.path,
        "/openai/deployments/gpt-4o-deployment/chat/completions?api-version=2024-06-01"
    );
    assert_eq!(
        chat_request.api_key_header.as_deref(),
        Some("azure-upstream-secret")
    );
    assert!(chat_request.authorization.is_none());
    assert_eq!(chat_request.body["model"], "gpt-4o-deployment");

    let response = post_embeddings(
        &client,
        &harness.base_url,
        &key,
        &json!({
            "model": embedding_model.id,
            "input": ["one", "two"]
        }),
    )
    .await;
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.expect("Azure embeddings response");
    assert_eq!(body["data"].as_array().expect("embedding data").len(), 2);

    let embedding_request = harness
        .mock
        .requests()
        .into_iter()
        .find(|request| {
            request
                .path
                .contains("/openai/deployments/text-embedding-deployment/")
        })
        .expect("Azure embeddings upstream request");
    assert_eq!(
        embedding_request.path,
        "/openai/deployments/text-embedding-deployment/embeddings?api-version=2024-06-01"
    );
    assert_eq!(
        embedding_request.api_key_header.as_deref(),
        Some("azure-upstream-secret")
    );
    assert_eq!(embedding_request.body["model"], "text-embedding-deployment");

    harness.mock.force_error_for_model(
        "gpt-4o-deployment",
        400,
        json!({
            "error": {
                "message": "invalid Azure credential",
                "type": "invalid_request_error",
                "code": "invalid_api_key"
            }
        }),
    );
    let response = post_chat(
        &client,
        &harness.base_url,
        &key,
        &json!({
            "model": chat_model.id,
            "messages": [{"role": "user", "content": "this should fail"}]
        }),
    )
    .await;
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.expect("Azure upstream error");
    assert_eq!(body["error"]["code"], "invalid_api_key");

    harness.shutdown().await;
}

#[tokio::test]
async fn azure_model_sync_explains_manual_deployments() {
    let harness = Harness::start().await;
    let client = harness.client();
    harness.seed_azure_provider("azure-upstream-secret").await;
    harness.set_admin_token("admin-test-token").await;

    let response = client
        .post(format!("{}/api/v1/providers/azure/sync", harness.base_url))
        .header("authorization", "Bearer admin-test-token")
        .send()
        .await
        .expect("sync Azure models");
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.expect("Azure sync response");
    assert_eq!(body["results"][0]["provider"], "azure");
    assert_eq!(body["results"][0]["discovered"], 0);
    assert_eq!(
        body["results"][0]["error"],
        "operation is not supported: Azure OpenAI model discovery is not available; add each deployment manually with its deployment name as the upstream model id"
    );

    harness.shutdown().await;
}

fn header_value(response: &reqwest::Response, name: &str) -> String {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string()
}

#[tokio::test]
async fn health_models_and_authentication() {
    let harness = Harness::start().await;
    let client = harness.client();

    let response = client
        .get(format!("{}/healthz", harness.base_url))
        .send()
        .await
        .expect("healthz");
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["status"], "ok");

    let response = client
        .get(format!("{}/v1/models", harness.base_url))
        .send()
        .await
        .expect("models without key");
    assert_eq!(response.status(), 401);
    let request_id = header_value(&response, "x-request-id");
    assert!(!request_id.is_empty());
    let body: Value = response.json().await.expect("error json");
    assert_eq!(body["error"]["code"], "invalid_api_key");

    harness.seed_openai_provider(&["sk-good"], None).await;
    let (key, _) = harness.create_key(None).await;

    let response = client
        .get(format!("{}/v1/models", harness.base_url))
        .header("x-api-key", &key)
        .send()
        .await
        .expect("models with key");
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.expect("models json");
    assert_eq!(body["object"], "list");
    let ids: Vec<&str> = body["data"]
        .as_array()
        .expect("data array")
        .iter()
        .filter_map(|model| model["id"].as_str())
        .collect();
    assert!(ids.contains(&"mock/mock-model"));

    let response = client
        .get(format!("{}/v1/models", harness.base_url))
        .header("authorization", "Bearer definitely-wrong")
        .send()
        .await
        .expect("models with wrong key");
    assert_eq!(response.status(), 401);

    harness.shutdown().await;
}

#[tokio::test]
async fn gemini_provider_handles_non_streaming_streaming_and_tools() {
    let harness = Harness::start().await;
    let client = harness.client();
    let (_provider, model) = harness.seed_gemini_provider(&["gemini-secret"], None).await;
    let (key, _) = harness.create_key(None).await;

    let body = json!({
        "model": model.id,
        "messages": [
            {"role": "system", "content": "Be concise"},
            {"role": "user", "content": "What is the weather?"}
        ],
        "tools": [{
            "type": "function",
            "function": {
                "name": "weather",
                "description": "Get weather",
                "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}
            }
        }]
    });
    let response = post_chat(&client, &harness.base_url, &key, &body).await;
    assert_eq!(response.status(), 200);
    let request_id = header_value(&response, "x-request-id");
    let output: Value = response.json().await.expect("Gemini JSON response");
    assert_eq!(
        output["choices"][0]["message"]["content"],
        "Hello from Gemini"
    );
    assert_eq!(output["usage"]["prompt_tokens"], 6);

    let requests = harness.mock.requests();
    let request = requests
        .iter()
        .find(|request| request.path.ends_with(":generateContent"))
        .expect("Gemini generateContent request");
    assert_eq!(request.api_key_header.as_deref(), Some("gemini-secret"));
    assert_eq!(
        request.body["systemInstruction"]["parts"][0]["text"],
        "Be concise"
    );
    assert_eq!(request.body["contents"][0]["role"], "user");
    assert_eq!(
        request.body["tools"][0]["functionDeclarations"][0]["name"],
        "weather"
    );
    assert_eq!(
        harness
            .usage_row(&request_id)
            .await
            .expect("Gemini usage row")
            .2,
        6
    );

    let stream_body = json!({
        "model": model.id,
        "messages": [{"role": "user", "content": "Say hello"}],
        "stream": true
    });
    let response = post_chat(&client, &harness.base_url, &key, &stream_body).await;
    assert_eq!(response.status(), 200);
    assert!(header_value(&response, "content-type").contains("text/event-stream"));
    let stream = response.text().await.expect("Gemini stream body");
    assert!(stream.contains("Hello"));
    assert!(stream.contains("from Gemini"));
    assert!(stream.contains("data: [DONE]"));
    assert!(harness
        .mock
        .requests()
        .iter()
        .any(|request| request.path.ends_with(":streamGenerateContent")));

    let response = post_chat(
        &client,
        &harness.base_url,
        &key,
        &json!({
            "model": model.id,
            "messages": [{"role": "user", "content": "hello"}],
            "response_format": {"type": "json_object"}
        }),
    )
    .await;
    assert_eq!(response.status(), 400);
    let body = response
        .text()
        .await
        .expect("unsupported Gemini field body");
    assert!(body.contains("response_format"));

    let response = client
        .post(format!("{}/v1/messages", harness.base_url))
        .header("x-api-key", &key)
        .json(&json!({
            "model": model.id,
            "max_tokens": 64,
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .send()
        .await
        .expect("Anthropic ingress to Gemini");
    assert_eq!(response.status(), 200);
    let anthropic: Value = response.json().await.expect("Anthropic response");
    assert_eq!(anthropic["content"][0]["text"], "Hello from Gemini");
}

#[tokio::test]
async fn gemini_model_sync_discovers_canonical_models() {
    let harness = Harness::start().await;
    harness
        .seed_gemini_provider(&["gemini-sync-secret"], None)
        .await;
    harness.set_admin_token("admin-secret").await;
    let client = harness.client();

    let response = client
        .post(format!("{}/api/v1/providers/gemini/sync", harness.base_url))
        .header("x-admin-token", "admin-secret")
        .send()
        .await
        .expect("sync Gemini models");
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.expect("sync response");
    assert_eq!(body["results"][0]["discovered"], 1);
    assert_eq!(body["results"][0]["stored"], 1);
    let model = harness
        .store
        .get_model("gemini/gemini-2.0-flash")
        .await
        .expect("load synced Gemini model")
        .expect("synced Gemini model exists");
    assert_eq!(model.upstream_model_id, "gemini-2.0-flash");
}

#[tokio::test]
async fn gemini_upstream_auth_error_is_mapped_without_exposing_secret() {
    let harness = Harness::start().await;
    let client = harness.client();
    let (_provider, model) = harness.seed_gemini_provider(&["gemini-secret"], None).await;
    let (key, _) = harness.create_key(None).await;
    harness.mock.force_error(
        401,
        json!({"error": {"message": "invalid API key", "status": "UNAUTHENTICATED"}}),
    );

    let response = post_chat(
        &client,
        &harness.base_url,
        &key,
        &json!({
            "model": model.id,
            "messages": [{"role": "user", "content": "hello"}]
        }),
    )
    .await;
    assert_eq!(response.status(), 502);
    let body = response.text().await.expect("Gemini auth error body");
    assert!(!body.contains("gemini-secret"));
    assert!(body.contains("upstream_auth_failed") || body.contains("invalid_api_key"));
}

#[tokio::test]
async fn non_streaming_chat_records_usage_and_cost() {
    let harness = Harness::start().await;
    harness
        .seed_openai_provider(&["sk-good"], Some(pricing(2.0, 8.0)))
        .await;
    let (key, api_key) = harness.create_key(None).await;
    let client = harness.client();

    let response = post_chat(
        &client,
        &harness.base_url,
        &key,
        &json!({
            "model": "mock/mock-model",
            "messages": [{"role": "user", "content": "hi"}],
            "vendor_extra": {"keep": true}
        }),
    )
    .await;
    assert_eq!(response.status(), 200);
    let request_id = header_value(&response, "x-request-id");
    assert_eq!(
        header_value(&response, "x-openresponsor-model"),
        "mock/mock-model"
    );

    let body: Value = response.json().await.expect("chat json");
    assert_eq!(body["model"], "mock-model");
    assert_eq!(body["choices"][0]["message"]["content"], "Hello from mock");

    let requests = harness.mock.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].authorization.as_deref(), Some("Bearer sk-good"));
    assert_eq!(requests[0].body["model"], "mock-model");
    assert_eq!(requests[0].body["vendor_extra"]["keep"], true);

    let usage = harness
        .usage_row(&request_id)
        .await
        .expect("usage record exists");
    assert_eq!(usage.0, 200);
    assert!(usage.1.is_none());
    assert_eq!(usage.2, 5);
    assert_eq!(usage.3, 3);
    assert_eq!(usage.4, 0);
    assert_eq!(usage.5, Some(34));
    assert_eq!(usage.6.as_deref(), Some("USD"));
    assert!(!usage.7, "upstream provided usage, so it is not estimated");

    let log = harness
        .request_log_row(&request_id)
        .await
        .expect("request log exists");
    assert_eq!(log.0, 200);
    assert_eq!(log.1.as_deref(), Some("mock/mock-model"));
    assert_eq!(log.2.as_deref(), Some("mock/mock-model"));
    assert!(log.3.is_some());
    assert!(log.4.is_some());
    assert!(log.5 > 0);
    assert!(log.6 > 0);

    let api_key_id: Option<String> =
        sqlx::query_scalar("SELECT api_key_id FROM usage_records WHERE request_id = ?")
            .bind(&request_id)
            .fetch_one(harness.store.pool())
            .await
            .expect("query api_key_id");
    assert_eq!(api_key_id.as_deref(), Some(api_key.id.as_str()));

    harness.shutdown().await;
}

#[tokio::test]
async fn streaming_chat_passes_through_and_records_usage() {
    let harness = Harness::start().await;
    harness
        .seed_openai_provider(&["sk-good"], Some(pricing(2.0, 8.0)))
        .await;
    let (key, _) = harness.create_key(None).await;
    harness.mock.set_stream_timing(5, 1);
    let client = harness.client();

    let response = post_chat(
        &client,
        &harness.base_url,
        &key,
        &json!({
            "model": "mock/mock-model",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true
        }),
    )
    .await;
    assert_eq!(response.status(), 200);
    let content_type = header_value(&response, "content-type");
    assert!(
        content_type.contains("text/event-stream"),
        "unexpected content type: {content_type}"
    );
    let request_id = header_value(&response, "x-request-id");
    assert!(!request_id.is_empty());

    let text = response.text().await.expect("stream body");
    assert!(text.contains("\"content\":\"Hello\""));
    assert!(text.contains("\"content\":\" world\""));
    assert!(text.trim_end().ends_with("data: [DONE]"));

    let requests = harness.mock.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].authorization.as_deref(), Some("Bearer sk-good"));
    assert_eq!(requests[0].body["model"], "mock-model");
    assert_eq!(requests[0].body["stream"], true);
    assert_eq!(requests[0].body["stream_options"]["include_usage"], true);

    let usage = harness
        .usage_row(&request_id)
        .await
        .expect("stream usage record exists");
    assert_eq!(usage.0, 200);
    assert!(usage.1.is_none());
    assert_eq!(usage.2, 5);
    assert_eq!(usage.3, 2);
    assert_eq!(usage.4, 1);
    // 5 prompt tokens (1 cached, priced at input rate), 2 completion tokens:
    // (5 - 1) * 2.0 + 1 * 2.0 + 2 * 8.0 = 26 micros.
    assert_eq!(usage.5, Some(26));
    assert_eq!(usage.6.as_deref(), Some("USD"));
    assert!(!usage.7);
    assert!(usage.8.is_some(), "time to first token should be recorded");

    let log = harness
        .request_log_row(&request_id)
        .await
        .expect("stream request log exists");
    assert_eq!(log.0, 200);
    assert!(log.6 > 0);

    harness.shutdown().await;
}

#[tokio::test]
async fn rotates_credentials_on_rate_limit() {
    let harness = Harness::start().await;
    let (provider, _) = harness
        .seed_openai_provider(&["sk-limited", "sk-good"], None)
        .await;
    harness.mock.rate_limit_secret("sk-limited");
    let (key, _) = harness.create_key(None).await;
    let client = harness.client();

    let response = post_chat(
        &client,
        &harness.base_url,
        &key,
        &json!({
            "model": "mock/mock-model",
            "messages": [{"role": "user", "content": "hi"}]
        }),
    )
    .await;
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.expect("chat json");
    assert_eq!(body["choices"][0]["message"]["content"], "Hello from mock");

    let requests = harness.mock.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0].authorization.as_deref(),
        Some("Bearer sk-limited")
    );
    assert_eq!(requests[1].authorization.as_deref(), Some("Bearer sk-good"));

    let credentials = harness
        .store
        .list_credentials_by_provider(&provider.id)
        .await
        .expect("credentials");
    let limited = credentials
        .iter()
        .find(|credential| credential.label == "cred-0")
        .expect("cred-0");
    assert!(limited
        .last_error
        .as_deref()
        .is_some_and(|error| error.contains("429")));
    assert!(limited.last_used_at.is_none());
    let good = credentials
        .iter()
        .find(|credential| credential.label == "cred-1")
        .expect("cred-1");
    assert!(good.last_error.is_none());
    assert!(good.last_used_at.is_some());

    harness.shutdown().await;
}

#[tokio::test]
async fn non_retryable_upstream_error_is_passed_through() {
    let harness = Harness::start().await;
    harness.seed_openai_provider(&["sk-good"], None).await;
    let (key, _) = harness.create_key(None).await;
    let forced = json!({
        "error": {
            "message": "bad upstream request",
            "type": "invalid_request_error",
            "param": null,
            "code": "invalid_request"
        }
    });
    harness.mock.force_error(400, forced.clone());
    let client = harness.client();

    let response = post_chat(
        &client,
        &harness.base_url,
        &key,
        &json!({
            "model": "mock/mock-model",
            "messages": [{"role": "user", "content": "hi"}]
        }),
    )
    .await;
    assert_eq!(response.status(), 400);
    let request_id = header_value(&response, "x-request-id");
    let body: Value = response.json().await.expect("error json");
    assert_eq!(body, forced);

    assert_eq!(harness.mock.request_count(), 1);
    let usage = harness
        .usage_row(&request_id)
        .await
        .expect("failure usage record exists");
    assert_eq!(usage.0, 400);
    assert_eq!(usage.1.as_deref(), Some("bad_request"));
    assert_eq!(usage.2, 0);
    assert_eq!(usage.3, 0);
    assert_eq!(usage.5, None);

    harness.shutdown().await;
}

#[tokio::test]
async fn model_not_found_and_disabled_model_are_rejected() {
    let harness = Harness::start().await;
    harness.seed_openai_provider(&["sk-good"], None).await;
    let (key, _) = harness.create_key(None).await;
    let client = harness.client();

    let response = post_chat(
        &client,
        &harness.base_url,
        &key,
        &json!({
            "model": "missing/model",
            "messages": [{"role": "user", "content": "hi"}]
        }),
    )
    .await;
    assert_eq!(response.status(), 404);
    let body: Value = response.json().await.expect("error json");
    assert_eq!(body["error"]["code"], "model_not_found");

    harness
        .store
        .set_model_enabled("mock/mock-model", false)
        .await
        .expect("disable model");
    let response = post_chat(
        &client,
        &harness.base_url,
        &key,
        &json!({
            "model": "mock/mock-model",
            "messages": [{"role": "user", "content": "hi"}]
        }),
    )
    .await;
    assert_eq!(response.status(), 404);
    assert_eq!(harness.mock.request_count(), 0);

    harness.shutdown().await;
}

#[tokio::test]
async fn allowed_models_are_enforced_for_models_and_chat() {
    let harness = Harness::start().await;
    harness.seed_openai_provider(&["sk-good"], None).await;
    let (restricted_key, _) = harness.create_key(Some(vec!["other/model"])).await;
    let (wildcard_key, _) = harness.create_key(Some(vec!["mock/*"])).await;
    let client = harness.client();

    let response = client
        .get(format!("{}/v1/models", harness.base_url))
        .header("authorization", format!("Bearer {restricted_key}"))
        .send()
        .await
        .expect("models restricted");
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.expect("models json");
    assert!(body["data"].as_array().expect("data").is_empty());

    let response = post_chat(
        &client,
        &harness.base_url,
        &restricted_key,
        &json!({
            "model": "mock/mock-model",
            "messages": [{"role": "user", "content": "hi"}]
        }),
    )
    .await;
    assert_eq!(response.status(), 403);
    let body: Value = response.json().await.expect("error json");
    assert_eq!(body["error"]["code"], "model_not_allowed");
    assert_eq!(harness.mock.request_count(), 0);

    let response = client
        .get(format!("{}/v1/models", harness.base_url))
        .header("authorization", format!("Bearer {wildcard_key}"))
        .send()
        .await
        .expect("models wildcard");
    let body: Value = response.json().await.expect("models json");
    assert_eq!(body["data"].as_array().expect("data").len(), 1);

    let response = post_chat(
        &client,
        &harness.base_url,
        &wildcard_key,
        &json!({
            "model": "mock/mock-model",
            "messages": [{"role": "user", "content": "hi"}]
        }),
    )
    .await;
    assert_eq!(response.status(), 200);
    assert_eq!(harness.mock.request_count(), 1);

    harness.shutdown().await;
}

#[tokio::test]
async fn no_auth_provider_works_without_credentials() {
    let harness = Harness::start().await;
    let ts = now();
    let provider = Provider {
        id: new_id(),
        name: "local".to_string(),
        kind: ProviderKind::Ollama,
        display_name: Some("Local Ollama".to_string()),
        base_url: format!("{}/v1", harness.mock.base_url()),
        auth_type: AuthType::None,
        auth_header: None,
        settings: ProviderSettings::default(),
        enabled: true,
        created_at: ts,
        updated_at: ts,
    };
    harness
        .store
        .insert_provider(&provider)
        .await
        .expect("insert provider");
    let model = Model {
        id: "local/mock-model".to_string(),
        provider_id: provider.id.clone(),
        upstream_model_id: "mock-model".to_string(),
        display_name: None,
        capabilities: Capabilities::default(),
        context_window: None,
        max_output_tokens: None,
        pricing: None,
        enabled: true,
        source: ModelSource::Manual,
        metadata: json!({}),
        created_at: ts,
        updated_at: ts,
    };
    harness
        .store
        .insert_model(&model)
        .await
        .expect("insert model");
    let (key, _) = harness.create_key(None).await;
    let client = harness.client();

    let response = post_chat(
        &client,
        &harness.base_url,
        &key,
        &json!({
            "model": "local/mock-model",
            "messages": [{"role": "user", "content": "hi"}]
        }),
    )
    .await;
    assert_eq!(response.status(), 200);
    let request_id = header_value(&response, "x-request-id");
    let body: Value = response.json().await.expect("chat json");
    assert_eq!(body["choices"][0]["message"]["content"], "Hello from mock");

    let requests = harness.mock.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].authorization.is_none());
    assert!(requests[0].api_key_header.is_none());

    let usage = harness
        .usage_row(&request_id)
        .await
        .expect("usage record exists");
    assert_eq!(usage.0, 200);
    let log = harness
        .request_log_row(&request_id)
        .await
        .expect("request log exists");
    assert_eq!(log.0, 200);
    assert!(log.4.is_none(), "no credential id for auth_type none");

    harness.shutdown().await;
}

#[tokio::test]
async fn client_disconnect_is_recorded_as_cancelled() {
    let harness = Harness::start().await;
    harness.seed_openai_provider(&["sk-good"], None).await;
    let (key, _) = harness.create_key(None).await;
    // Many small delayed chunks keep the stream alive long enough to disconnect mid-stream.
    harness.mock.set_stream_timing(4, 20);
    let client = harness.client();

    let mut response = post_chat(
        &client,
        &harness.base_url,
        &key,
        &json!({
            "model": "mock/mock-model",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true
        }),
    )
    .await;
    assert_eq!(response.status(), 200);
    let request_id = header_value(&response, "x-request-id");
    let first_chunk = response.chunk().await.expect("read first chunk");
    assert!(first_chunk.is_some());
    drop(response);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut recorded = None;
    while tokio::time::Instant::now() < deadline {
        if let Some(row) = harness.usage_row(&request_id).await {
            recorded = Some(row);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let usage = recorded.expect("cancelled stream should be recorded");
    assert_eq!(usage.0, 499);
    assert_eq!(usage.1.as_deref(), Some("cancelled"));

    harness.shutdown().await;
}

async fn post_anthropic(
    client: &reqwest::Client,
    base_url: &str,
    key: &str,
    body: &Value,
) -> reqwest::Response {
    client
        .post(format!("{base_url}/v1/messages"))
        .header("x-api-key", key)
        .json(body)
        .send()
        .await
        .expect("send anthropic request")
}

#[tokio::test]
async fn anthropic_ingress_to_openai_upstream_non_stream_and_stream() {
    let harness = Harness::start().await;
    harness
        .seed_openai_provider(&["sk-good"], Some(pricing(2.0, 8.0)))
        .await;
    let (key, _) = harness.create_key(None).await;
    let client = harness.client();

    // Anthropic errors use the Anthropic envelope.
    let unauthorized = client
        .post(format!("{}/v1/messages", harness.base_url))
        .json(&json!({"model": "mock/mock-model", "max_tokens": 10, "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .expect("unauthorized anthropic");
    assert_eq!(unauthorized.status(), 401);
    let body: Value = unauthorized.json().await.expect("json");
    assert_eq!(body["type"], "error");
    assert_eq!(body["error"]["type"], "authentication_error");

    let response = post_anthropic(
        &client,
        &harness.base_url,
        &key,
        &json!({
            "model": "mock/mock-model",
            "max_tokens": 128,
            "system": "Be brief",
            "messages": [{"role": "user", "content": "hi"}]
        }),
    )
    .await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        header_value(&response, "x-openresponsor-model"),
        "mock/mock-model"
    );
    let request_id = header_value(&response, "x-request-id");
    let body: Value = response.json().await.expect("anthropic message");
    assert_eq!(body["type"], "message");
    assert_eq!(body["role"], "assistant");
    assert_eq!(body["content"][0]["type"], "text");
    assert_eq!(body["content"][0]["text"], "Hello from mock");
    assert_eq!(body["stop_reason"], "end_turn");
    assert_eq!(body["usage"]["input_tokens"], 5);
    assert_eq!(body["usage"]["output_tokens"], 3);

    let requests = harness.mock.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/v1/chat/completions");
    assert_eq!(requests[0].authorization.as_deref(), Some("Bearer sk-good"));
    assert_eq!(requests[0].body["model"], "mock-model");
    assert_eq!(requests[0].body["max_tokens"], 128);
    assert_eq!(requests[0].body["messages"][0]["role"], "system");
    assert_eq!(requests[0].body["messages"][0]["content"], "Be brief");
    assert_eq!(requests[0].body["messages"][1]["role"], "user");

    let usage = harness.usage_row(&request_id).await.expect("usage");
    assert_eq!(usage.0, 200);
    assert_eq!(usage.2, 5);
    assert_eq!(usage.3, 3);
    assert_eq!(usage.5, Some(34));
    assert!(!usage.7);
    let (endpoint, model_id, virtual_model) =
        harness.usage_meta(&request_id).await.expect("usage meta");
    assert_eq!(endpoint, "/v1/messages");
    assert_eq!(model_id.as_deref(), Some("mock/mock-model"));
    assert_eq!(virtual_model.as_deref(), Some("mock/mock-model"));

    // Streaming translation: OpenAI SSE upstream -> Anthropic SSE downstream.
    harness.mock.clear_requests();
    let response = post_anthropic(
        &client,
        &harness.base_url,
        &key,
        &json!({
            "model": "mock/mock-model",
            "max_tokens": 64,
            "stream": true,
            "messages": [{"role": "user", "content": "hi"}]
        }),
    )
    .await;
    assert_eq!(response.status(), 200);
    assert!(header_value(&response, "content-type").contains("text/event-stream"));
    let request_id = header_value(&response, "x-request-id");
    let text = response.text().await.expect("anthropic stream body");
    assert!(text.contains("event: message_start"));
    assert!(text.contains("\"type\":\"text_delta\""));
    assert!(text.contains("\"text\":\"Hello\""));
    assert!(text.contains("\"text\":\" world\""));
    assert!(text.contains("\"stop_reason\":\"end_turn\""));
    assert!(text.contains("event: message_stop"));

    let requests = harness.mock.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body["stream"], true);
    assert_eq!(requests[0].body["stream_options"]["include_usage"], true);

    let usage = harness.usage_row(&request_id).await.expect("stream usage");
    assert_eq!(usage.0, 200);
    assert_eq!(usage.2, 5);
    assert_eq!(usage.3, 2);
    assert_eq!(usage.4, 1);
    assert_eq!(usage.5, Some(26));
    assert!(!usage.7);
    assert!(usage.8.is_some());

    harness.shutdown().await;
}

#[tokio::test]
async fn openai_ingress_to_anthropic_upstream_non_stream_and_stream() {
    let harness = Harness::start().await;
    harness
        .seed_anthropic_provider(&["sk-ant-good"], Some(pricing(3.0, 15.0)))
        .await;
    let (key, _) = harness.create_key(None).await;
    let client = harness.client();

    let response = post_chat(
        &client,
        &harness.base_url,
        &key,
        &json!({
            "model": "claude/claude-mock",
            "messages": [{"role": "user", "content": "hi"}]
        }),
    )
    .await;
    assert_eq!(response.status(), 200);
    let request_id = header_value(&response, "x-request-id");
    let body: Value = response.json().await.expect("openai completion");
    assert_eq!(body["object"], "chat.completion");
    assert_eq!(
        body["choices"][0]["message"]["content"],
        "Hello from anthropic"
    );
    assert_eq!(body["choices"][0]["finish_reason"], "stop");
    assert_eq!(body["usage"]["prompt_tokens"], 9);
    assert_eq!(body["usage"]["completion_tokens"], 5);
    assert_eq!(body["usage"]["total_tokens"], 14);
    assert_eq!(body["usage"]["prompt_tokens_details"]["cached_tokens"], 2);

    let requests = harness.mock.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/v1/messages");
    assert_eq!(requests[0].api_key_header.as_deref(), Some("sk-ant-good"));
    assert!(requests[0].authorization.is_none());
    assert_eq!(requests[0].body["model"], "claude-mock");
    assert_eq!(requests[0].body["max_tokens"], 4096);
    assert_eq!(requests[0].body["messages"][0]["role"], "user");
    assert_eq!(
        requests[0].body["messages"][0]["content"][0]["type"],
        "text"
    );

    let usage = harness.usage_row(&request_id).await.expect("usage");
    assert_eq!(usage.0, 200);
    assert_eq!(usage.2, 9);
    assert_eq!(usage.3, 5);
    assert_eq!(usage.4, 2);
    assert_eq!(usage.5, Some(102));
    assert_eq!(usage.6.as_deref(), Some("USD"));
    assert!(!usage.7);

    // Streaming translation: Anthropic SSE upstream -> OpenAI SSE downstream.
    harness.mock.clear_requests();
    let response = post_chat(
        &client,
        &harness.base_url,
        &key,
        &json!({
            "model": "claude/claude-mock",
            "stream": true,
            "messages": [{"role": "user", "content": "hi"}]
        }),
    )
    .await;
    assert_eq!(response.status(), 200);
    assert!(header_value(&response, "content-type").contains("text/event-stream"));
    let request_id = header_value(&response, "x-request-id");
    let text = response.text().await.expect("openai stream body");
    assert!(text.contains("\"content\":\"Hello\""));
    assert!(text.contains("\"content\":\" from anthropic\""));
    assert!(text.contains("\"finish_reason\":\"stop\""));
    assert!(text.contains("\"prompt_tokens\":9"));
    assert!(text.trim_end().ends_with("data: [DONE]"));

    let requests = harness.mock.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/v1/messages");
    assert_eq!(requests[0].body["stream"], true);
    assert!(requests[0].body.get("stream_options").is_none());

    let usage = harness.usage_row(&request_id).await.expect("stream usage");
    assert_eq!(usage.0, 200);
    assert_eq!(usage.2, 9);
    assert_eq!(usage.3, 5);
    assert_eq!(usage.4, 2);
    assert_eq!(usage.5, Some(102));
    assert!(!usage.7);
    assert!(usage.8.is_some());
    let (endpoint, model_id, _) = harness.usage_meta(&request_id).await.expect("usage meta");
    assert_eq!(endpoint, "/v1/chat/completions");
    assert_eq!(model_id.as_deref(), Some("claude/claude-mock"));

    harness.shutdown().await;
}

#[tokio::test]
async fn anthropic_passthrough_records_usage() {
    let harness = Harness::start().await;
    harness
        .seed_anthropic_provider(&["sk-ant-good"], Some(pricing(3.0, 15.0)))
        .await;
    let (key, _) = harness.create_key(None).await;
    let client = harness.client();

    let response = post_anthropic(
        &client,
        &harness.base_url,
        &key,
        &json!({
            "model": "claude/claude-mock",
            "max_tokens": 100,
            "messages": [{"role": "user", "content": "hi"}]
        }),
    )
    .await;
    assert_eq!(response.status(), 200);
    let request_id = header_value(&response, "x-request-id");
    let body: Value = response.json().await.expect("anthropic response");
    assert_eq!(body["content"][0]["text"], "Hello from anthropic");
    assert_eq!(body["usage"]["input_tokens"], 7);
    assert_eq!(body["usage"]["cache_read_input_tokens"], 2);

    let requests = harness.mock.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/v1/messages");
    assert_eq!(requests[0].body["model"], "claude-mock");
    assert_eq!(requests[0].body["max_tokens"], 100);

    let usage = harness.usage_row(&request_id).await.expect("usage");
    assert_eq!(usage.2, 9);
    assert_eq!(usage.3, 5);
    assert_eq!(usage.4, 2);
    assert_eq!(usage.5, Some(102));

    harness.mock.clear_requests();
    let response = post_anthropic(
        &client,
        &harness.base_url,
        &key,
        &json!({
            "model": "claude/claude-mock",
            "max_tokens": 100,
            "stream": true,
            "messages": [{"role": "user", "content": "hi"}]
        }),
    )
    .await;
    assert_eq!(response.status(), 200);
    let request_id = header_value(&response, "x-request-id");
    let text = response.text().await.expect("anthropic passthrough stream");
    assert!(text.contains("event: message_start"));
    assert!(text.contains("\"text\":\"Hello\""));
    assert!(text.contains("event: message_stop"));

    let usage = harness.usage_row(&request_id).await.expect("stream usage");
    assert_eq!(usage.0, 200);
    assert_eq!(usage.2, 9);
    assert_eq!(usage.3, 5);
    assert_eq!(usage.4, 2);
    assert_eq!(usage.5, Some(102));
    assert!(!usage.7);
    let (endpoint, _, _) = harness.usage_meta(&request_id).await.expect("meta");
    assert_eq!(endpoint, "/v1/messages");

    harness.shutdown().await;
}

#[tokio::test]
async fn virtual_model_failover_and_models_listing() {
    let harness = Harness::start().await;
    let (provider, _) = harness.seed_openai_provider(&["sk-good"], None).await;
    harness
        .add_model(&provider, "primary-model", Some(pricing(5.0, 10.0)))
        .await;
    let secondary = harness
        .add_model(&provider, "mock-model-secondary", Some(pricing(1.0, 2.0)))
        .await;
    harness
        .add_virtual(
            "coding",
            RoutingStrategy::Failover,
            &[
                ("mock/primary-model", 1, 1),
                ("mock/mock-model-secondary", 2, 1),
            ],
        )
        .await;
    harness.mock.force_error_for_model(
        "primary-model",
        500,
        json!({"error": {"message": "primary exploded", "type": "server_error", "code": "upstream_error"}}),
    );
    let (key, _) = harness.create_key(None).await;
    let client = harness.client();

    let response = client
        .get(format!("{}/v1/models", harness.base_url))
        .header("authorization", format!("Bearer {key}"))
        .send()
        .await
        .expect("models");
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.expect("models json");
    let entries = body["data"].as_array().expect("data");
    let virtual_entry = entries
        .iter()
        .find(|entry| entry["id"] == "coding")
        .expect("virtual model listed");
    assert_eq!(virtual_entry["is_virtual"], true);
    assert_eq!(virtual_entry["strategy"], "failover");
    assert_eq!(
        virtual_entry["targets"].as_array().expect("targets").len(),
        2
    );
    assert!(entries.iter().any(|entry| entry["id"] == "mock/mock-model"));

    harness.mock.clear_requests();
    let response = post_chat(
        &client,
        &harness.base_url,
        &key,
        &json!({
            "model": "coding",
            "messages": [{"role": "user", "content": "hi"}]
        }),
    )
    .await;
    assert_eq!(response.status(), 200);
    let request_id = header_value(&response, "x-request-id");
    assert_eq!(
        header_value(&response, "x-openresponsor-model"),
        secondary.id
    );
    let body: Value = response.json().await.expect("chat json");
    assert_eq!(body["choices"][0]["message"]["content"], "Hello from mock");

    let requests = harness.mock.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].body["model"], "primary-model");
    assert_eq!(requests[1].body["model"], "mock-model-secondary");

    let (endpoint, model_id, virtual_model) =
        harness.usage_meta(&request_id).await.expect("usage meta");
    assert_eq!(endpoint, "/v1/chat/completions");
    assert_eq!(model_id.as_deref(), Some(secondary.id.as_str()));
    assert_eq!(virtual_model.as_deref(), Some("coding"));
    let usage = harness.usage_row(&request_id).await.expect("usage");
    assert_eq!(usage.0, 200);
    // OpenAI mock usage: 5 prompt, 3 completion at 1/2 USD per million => 11 micros.
    assert_eq!(usage.5, Some(11));

    let log = harness
        .request_log_row(&request_id)
        .await
        .expect("request log");
    assert_eq!(log.0, 200);
    assert_eq!(log.1.as_deref(), Some("coding"));
    assert_eq!(log.2.as_deref(), Some(secondary.id.as_str()));

    harness.shutdown().await;
}

#[tokio::test]
async fn virtual_model_round_robin_rotates_targets() {
    let harness = Harness::start().await;
    let (provider, _) = harness.seed_openai_provider(&["sk-good"], None).await;
    harness.add_model(&provider, "second-model", None).await;
    harness
        .add_virtual(
            "rr-group",
            RoutingStrategy::RoundRobin,
            &[("mock/mock-model", 1, 1), ("mock/second-model", 1, 1)],
        )
        .await;
    let (key, _) = harness.create_key(None).await;
    let client = harness.client();

    for _ in 0..4 {
        let response = post_chat(
            &client,
            &harness.base_url,
            &key,
            &json!({
                "model": "rr-group",
                "messages": [{"role": "user", "content": "hi"}]
            }),
        )
        .await;
        assert_eq!(response.status(), 200);
    }

    let models: Vec<String> = harness
        .mock
        .requests()
        .iter()
        .map(|request| {
            request.body["model"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .collect();
    assert_eq!(
        models,
        vec!["mock-model", "second-model", "mock-model", "second-model"]
    );

    harness.shutdown().await;
}

#[tokio::test]
async fn circuit_breaker_skips_repeatedly_failing_target() {
    let harness = Harness::start().await;
    let (provider, _) = harness.seed_openai_provider(&["sk-good"], None).await;
    harness.add_model(&provider, "primary-model", None).await;
    harness
        .add_virtual(
            "failover-group",
            RoutingStrategy::Failover,
            &[("mock/primary-model", 1, 1), ("mock/mock-model", 2, 1)],
        )
        .await;
    harness.mock.force_error_for_model(
        "primary-model",
        500,
        json!({"error": {"message": "down", "type": "server_error", "code": "upstream_error"}}),
    );
    let (key, _) = harness.create_key(None).await;
    let client = harness.client();

    // Failure threshold is 3 consecutive failures per target.
    for _ in 0..3 {
        let response = post_chat(
            &client,
            &harness.base_url,
            &key,
            &json!({
                "model": "failover-group",
                "messages": [{"role": "user", "content": "hi"}]
            }),
        )
        .await;
        assert_eq!(response.status(), 200);
    }
    let requests = harness.mock.requests();
    assert_eq!(requests.len(), 6);
    let primary_hits = requests
        .iter()
        .filter(|request| request.body["model"] == "primary-model")
        .count();
    assert_eq!(primary_hits, 3);

    // The circuit is now open: the fourth request goes straight to the secondary target.
    harness.mock.clear_requests();
    let response = post_chat(
        &client,
        &harness.base_url,
        &key,
        &json!({
            "model": "failover-group",
            "messages": [{"role": "user", "content": "hi"}]
        }),
    )
    .await;
    assert_eq!(response.status(), 200);
    let requests = harness.mock.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body["model"], "mock-model");

    harness.shutdown().await;
}

#[tokio::test]
async fn capability_filtering_skips_or_rejects_incapable_models() {
    let harness = Harness::start().await;
    let (provider, mut model) = harness.seed_openai_provider(&["sk-good"], None).await;
    let mut stored = harness
        .store
        .get_model(&model.id)
        .await
        .expect("get")
        .expect("exists");
    stored.capabilities.tools = false;
    stored.capabilities.vision = false;
    stored.capabilities.streaming = false;
    harness
        .store
        .update_model(&stored)
        .await
        .expect("update model");
    model = stored;
    assert!(!model.capabilities.tools);
    harness.add_model(&provider, "capable-model", None).await;
    harness
        .add_virtual(
            "smart-group",
            RoutingStrategy::Failover,
            &[("mock/mock-model", 1, 1), ("mock/capable-model", 2, 1)],
        )
        .await;
    let (key, _) = harness.create_key(None).await;
    let client = harness.client();

    let tools_body = json!({
        "model": "mock/mock-model",
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [{"type": "function", "function": {"name": "lookup", "parameters": {"type": "object"}}}]
    });
    let response = post_chat(&client, &harness.base_url, &key, &tools_body).await;
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.expect("error json");
    assert_eq!(body["error"]["code"], "capability_not_supported");
    assert_eq!(harness.mock.request_count(), 0);

    let stream_body = json!({
        "model": "mock/mock-model",
        "stream": true,
        "messages": [{"role": "user", "content": "hi"}]
    });
    let response = post_chat(&client, &harness.base_url, &key, &stream_body).await;
    assert_eq!(response.status(), 400);
    assert_eq!(harness.mock.request_count(), 0);

    let vision_body = json!({
        "model": "mock/mock-model",
        "messages": [{"role": "user", "content": [
            {"type": "text", "text": "see"},
            {"type": "image_url", "image_url": {"url": "https://example.test/image.png"}}
        ]}]
    });
    let response = post_chat(&client, &harness.base_url, &key, &vision_body).await;
    assert_eq!(response.status(), 400);
    assert_eq!(harness.mock.request_count(), 0);

    // A virtual model with tools skips the incapable primary and uses the capable target.
    let virtual_body = json!({
        "model": "smart-group",
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [{"type": "function", "function": {"name": "lookup", "parameters": {"type": "object"}}}]
    });
    let response = post_chat(&client, &harness.base_url, &key, &virtual_body).await;
    assert_eq!(response.status(), 200);
    let requests = harness.mock.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body["model"], "capable-model");

    harness.shutdown().await;
}

#[tokio::test]
async fn routing_constraints_filter_targets_before_ordering() {
    let harness = Harness::start().await;
    let (provider, mut small_model) = harness.seed_openai_provider(&["sk-good"], None).await;
    let large_model = harness.add_model(&provider, "large-model", None).await;

    small_model.context_window = Some(4_096);
    harness
        .store
        .update_model(&small_model)
        .await
        .expect("update small model");
    let mut large_model = harness
        .store
        .get_model(&large_model.id)
        .await
        .expect("get large model")
        .expect("large model exists");
    large_model.context_window = Some(16_384);
    harness
        .store
        .update_model(&large_model)
        .await
        .expect("update large model");

    harness
        .add_virtual(
            "constrained",
            RoutingStrategy::Failover,
            &[("mock/mock-model", 1, 1), ("mock/large-model", 2, 1)],
        )
        .await;
    let mut virtual_model = harness
        .store
        .get_virtual_model("constrained")
        .await
        .expect("get virtual model")
        .expect("virtual model exists");
    virtual_model.constraints.provider_allow = Some(vec!["mock".to_string()]);
    harness
        .store
        .update_virtual_model(&virtual_model)
        .await
        .expect("update virtual constraints");
    let targets = harness
        .store
        .list_route_targets("constrained")
        .await
        .expect("list constrained targets");
    let primary = targets
        .iter()
        .find(|target| target.model_id == "mock/mock-model")
        .expect("primary target");
    harness
        .store
        .update_route_target(
            &primary.id,
            primary.priority,
            primary.weight,
            primary.enabled,
            &RoutingConstraints {
                min_context_window: Some(12_000),
                ..RoutingConstraints::default()
            },
            &RouteTargetConditions::default(),
        )
        .await
        .expect("update target constraints");

    let (key, _) = harness.create_key(None).await;
    let client = harness.client();
    let response = post_chat(
        &client,
        &harness.base_url,
        &key,
        &json!({
            "model": "constrained",
            "messages": [{"role": "user", "content": "hi"}]
        }),
    )
    .await;
    assert_eq!(response.status(), 200);
    let requests = harness.mock.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body["model"], "large-model");

    virtual_model.constraints.provider_allow = Some(vec!["blocked".to_string()]);
    harness
        .store
        .update_virtual_model(&virtual_model)
        .await
        .expect("deny all providers");
    harness.mock.clear_requests();
    let response = post_chat(
        &client,
        &harness.base_url,
        &key,
        &json!({
            "model": "constrained",
            "messages": [{"role": "user", "content": "hi"}]
        }),
    )
    .await;
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.expect("constraint error");
    assert_eq!(body["error"]["code"], "routing_constraints_no_match");
    assert!(harness.mock.requests().is_empty());

    harness.shutdown().await;
}

#[tokio::test]
async fn dynamic_route_conditions_filter_before_failover_and_reject_invalid_inputs() {
    let harness = Harness::start().await;
    let (provider, _) = harness.seed_openai_provider(&["sk-good"], None).await;
    let primary = harness.add_model(&provider, "tenant-a-model", None).await;
    let secondary = harness.add_model(&provider, "tenant-b-model", None).await;
    let mut primary = primary;
    primary.context_window = Some(16_384);
    harness
        .store
        .update_model(&primary)
        .await
        .expect("primary model");
    let mut secondary = secondary;
    secondary.context_window = Some(48_000);
    harness
        .store
        .update_model(&secondary)
        .await
        .expect("secondary model");
    harness
        .add_virtual(
            "tenant-route",
            RoutingStrategy::Failover,
            &[("mock/tenant-a-model", 1, 1), ("mock/tenant-b-model", 2, 1)],
        )
        .await;
    let targets = harness
        .store
        .list_route_targets("tenant-route")
        .await
        .expect("targets");
    let primary_target = targets
        .iter()
        .find(|target| target.model_id == primary.id)
        .expect("primary target");
    let secondary_target = targets
        .iter()
        .find(|target| target.model_id == secondary.id)
        .expect("secondary target");
    harness
        .store
        .update_route_target(
            &primary_target.id,
            primary_target.priority,
            primary_target.weight,
            true,
            &primary_target.constraints,
            &RouteTargetConditions {
                user: Some("tenant-a".to_string()),
                max_tokens_min: Some(8),
                max_tokens_max: Some(32),
                temperature_min: Some(0.2),
                temperature_max: Some(0.8),
                top_p_min: Some(0.3),
                top_p_max: Some(0.7),
                context_window_min: Some(12_000),
                context_window_max: Some(20_000),
            },
        )
        .await
        .expect("configure primary conditions");
    harness
        .store
        .update_route_target(
            &secondary_target.id,
            secondary_target.priority,
            secondary_target.weight,
            true,
            &secondary_target.constraints,
            &RouteTargetConditions {
                user: Some("tenant-b".to_string()),
                context_window_min: Some(32_000),
                context_window_max: Some(64_000),
                ..RouteTargetConditions::default()
            },
        )
        .await
        .expect("configure secondary conditions");
    let (key, _) = harness.create_key(None).await;
    let client = harness.client();

    let response = post_chat(
        &client,
        &harness.base_url,
        &key,
        &json!({
            "model": "tenant-route",
            "user": "tenant-a",
            "messages": [{"role": "user", "content": "hi"}],
            "max_tokens": 8,
            "temperature": 0.2,
            "top_p": 0.7
        }),
    )
    .await;
    assert_eq!(response.status(), 200);
    assert_eq!(header_value(&response, "x-openresponsor-model"), primary.id);

    harness.mock.clear_requests();
    let response = post_chat(
        &client,
        &harness.base_url,
        &key,
        &json!({
            "model": "tenant-route",
            "user": "tenant-b",
            "messages": [{"role": "user", "content": "hi"}]
        }),
    )
    .await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        header_value(&response, "x-openresponsor-model"),
        secondary.id
    );

    for (body, expected_code) in [
        (
            json!({
                "model": "tenant-route",
                "messages": [{"role": "user", "content": "hi"}]
            }),
            "dynamic_route_conditions_no_match",
        ),
        (
            json!({
                "model": "tenant-route",
                "user": 7,
                "messages": [{"role": "user", "content": "hi"}]
            }),
            "invalid_route_condition_input",
        ),
        (
            json!({
                "model": "tenant-route",
                "user": "tenant-a",
                "messages": [{"role": "user", "content": "hi"}],
                "max_tokens": "8",
                "temperature": 0.5,
                "top_p": 0.5
            }),
            "invalid_route_condition_input",
        ),
    ] {
        let response = post_chat(&client, &harness.base_url, &key, &body).await;
        assert_eq!(response.status(), 400);
        let error: Value = response.json().await.expect("condition error");
        assert_eq!(error["error"]["code"], expected_code);
    }

    harness.mock.force_error_for_model(
        "tenant-a-model",
        500,
        json!({"error": {"message": "primary unavailable"}}),
    );
    harness.mock.clear_requests();
    let response = post_chat(
        &client,
        &harness.base_url,
        &key,
        &json!({
            "model": "tenant-route",
            "user": "tenant-a",
            "messages": [{"role": "user", "content": "hi"}],
            "max_tokens": 16,
            "temperature": 0.5,
            "top_p": 0.5
        }),
    )
    .await;
    assert_eq!(response.status(), 502);
    let requests = harness.mock.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body["model"], "tenant-a-model");

    harness.shutdown().await;
}

#[tokio::test]
async fn parameter_policies_reject_excessive_request_parameters() {
    let harness = Harness::start().await;
    let (provider, _) = harness.seed_openai_provider(&["sk-good"], None).await;
    harness
        .add_virtual(
            "policy-route",
            RoutingStrategy::Failover,
            &[("mock/mock-model", 1, 1)],
        )
        .await;

    let mut virtual_model = harness
        .store
        .get_virtual_model("policy-route")
        .await
        .expect("get virtual model")
        .expect("virtual model exists");
    virtual_model.parameter_policy = ParameterPolicy {
        max_tokens: Some(8),
        temperature_min: Some(0.2),
        temperature_max: Some(0.8),
        top_p_min: Some(0.1),
        top_p_max: Some(0.9),
    };
    harness
        .store
        .update_virtual_model(&virtual_model)
        .await
        .expect("update virtual parameter policy");

    let (key, mut api_key) = harness.create_key(None).await;
    api_key.parameter_policy.max_tokens = Some(12);
    harness
        .store
        .update_api_key(&api_key)
        .await
        .expect("update key parameter policy");
    let client = harness.client();

    let response = post_chat(
        &client,
        &harness.base_url,
        &key,
        &json!({
            "model": "policy-route",
            "messages": [{"role": "user", "content": "hi"}],
            "max_tokens": 10
        }),
    )
    .await;
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.expect("key policy error");
    assert_eq!(body["error"]["code"], "parameter_policy_violation");
    assert!(harness.mock.requests().is_empty());

    let response = post_chat(
        &client,
        &harness.base_url,
        &key,
        &json!({
            "model": "policy-route",
            "messages": [{"role": "user", "content": "hi"}],
            "max_tokens": 4,
            "temperature": 1.0
        }),
    )
    .await;
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.expect("virtual policy error");
    assert_eq!(body["error"]["code"], "parameter_policy_violation");
    assert!(harness.mock.requests().is_empty());

    let response = post_chat(
        &client,
        &harness.base_url,
        &key,
        &json!({
            "model": "policy-route",
            "messages": [{"role": "user", "content": "hi"}],
            "max_tokens": 4,
            "temperature": 0.5,
            "top_p": 0.5
        }),
    )
    .await;
    assert_eq!(response.status(), 200);
    assert_eq!(harness.mock.requests().len(), 1);

    let _ = provider;
    harness.shutdown().await;
}

#[tokio::test]
async fn virtual_model_failover_across_protocols() {
    let harness = Harness::start().await;
    harness.seed_openai_provider(&["sk-openai"], None).await;
    harness
        .seed_anthropic_provider(&["sk-ant"], Some(pricing(3.0, 15.0)))
        .await;
    harness.mock.force_error_for_model(
        "claude-mock",
        500,
        json!({"type": "error", "error": {"type": "api_error", "message": "overloaded"}}),
    );
    harness
        .add_virtual(
            "mixed",
            RoutingStrategy::Failover,
            &[("claude/claude-mock", 1, 1), ("mock/mock-model", 2, 1)],
        )
        .await;
    let (key, _) = harness.create_key(None).await;
    let client = harness.client();

    let response = post_chat(
        &client,
        &harness.base_url,
        &key,
        &json!({
            "model": "mixed",
            "messages": [{"role": "user", "content": "hi"}]
        }),
    )
    .await;
    assert_eq!(response.status(), 200);
    let request_id = header_value(&response, "x-request-id");
    let body: Value = response.json().await.expect("chat json");
    assert_eq!(body["choices"][0]["message"]["content"], "Hello from mock");

    let requests = harness.mock.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].path, "/v1/messages");
    assert_eq!(requests[0].body["model"], "claude-mock");
    assert_eq!(requests[1].path, "/v1/chat/completions");
    assert_eq!(requests[1].body["model"], "mock-model");

    let (_, model_id, virtual_model) = harness.usage_meta(&request_id).await.expect("meta");
    assert_eq!(model_id.as_deref(), Some("mock/mock-model"));
    assert_eq!(virtual_model.as_deref(), Some("mixed"));

    harness.shutdown().await;
}

#[tokio::test]
async fn client_quota_limits_budget_and_retry_after_are_enforced() {
    let harness = Harness::start().await;
    harness
        .seed_openai_provider(&["sk-good"], Some(pricing(2.0, 8.0)))
        .await;
    let client = harness.client();

    let (rpm_key, _) = harness
        .create_key_with_limits(None, Some(1), None, None, Budget::default())
        .await;
    let body = json!({
        "model": "mock/mock-model",
        "messages": [{"role": "user", "content": "hi"}]
    });
    let response = post_chat(&client, &harness.base_url, &rpm_key, &body).await;
    assert_eq!(response.status(), 200);

    let response = post_chat(&client, &harness.base_url, &rpm_key, &body).await;
    assert_eq!(response.status(), 429);
    let retry_after = header_value(&response, "retry-after");
    assert!(!retry_after.is_empty());
    assert!(retry_after.parse::<u64>().expect("retry-after integer") >= 1);
    let error: Value = response.json().await.expect("rate limit error");
    assert_eq!(error["error"]["code"], "rate_limit_exceeded");

    let (budget_key, _) = harness
        .create_key_with_limits(
            None,
            None,
            None,
            None,
            Budget {
                daily_cost_micros: Some(1),
                monthly_cost_micros: None,
            },
        )
        .await;
    let response = post_chat(&client, &harness.base_url, &budget_key, &body).await;
    assert_eq!(response.status(), 200);

    let response = post_chat(&client, &harness.base_url, &budget_key, &body).await;
    assert_eq!(response.status(), 429);
    let error: Value = response.json().await.expect("budget error");
    assert_eq!(error["error"]["type"], "insufficient_quota");
    assert_eq!(error["error"]["code"], "quota_exceeded");

    harness.shutdown().await;
}

#[tokio::test]
async fn tpm_and_concurrency_limits_reject_requests() {
    let harness = Harness::start().await;
    harness.seed_openai_provider(&["sk-good"], None).await;
    let client = harness.client();
    let body = json!({
        "model": "mock/mock-model",
        "messages": [{"role": "user", "content": "hi"}]
    });

    let (tpm_key, _) = harness
        .create_key_with_limits(None, None, Some(1), None, Budget::default())
        .await;
    let response = post_chat(&client, &harness.base_url, &tpm_key, &body).await;
    assert_eq!(response.status(), 429);
    assert_eq!(
        response.json::<Value>().await.expect("tpm error")["error"]["code"],
        "rate_limit_exceeded"
    );

    harness.mock.set_stream_timing(4096, 200);
    let (concurrency_key, _) = harness
        .create_key_with_limits(None, None, None, Some(1), Budget::default())
        .await;
    let stream_body = json!({
        "model": "mock/mock-model",
        "stream": true,
        "messages": [{"role": "user", "content": "hi"}]
    });
    let first = post_chat(&client, &harness.base_url, &concurrency_key, &stream_body).await;
    assert_eq!(first.status(), 200);

    let second = post_chat(&client, &harness.base_url, &concurrency_key, &body).await;
    assert_eq!(second.status(), 429);
    assert_eq!(
        second.json::<Value>().await.expect("concurrency error")["error"]["code"],
        "concurrency_limit_exceeded"
    );

    let _ = first.text().await.expect("consume stream");
    harness.shutdown().await;
}

#[tokio::test]
async fn embedded_web_ui_is_served_and_can_be_disabled() {
    let harness = Harness::start().await;
    let client = harness.client();

    let response = client
        .get(format!("{}/", harness.base_url))
        .send()
        .await
        .expect("web index");
    assert_eq!(response.status(), 200);
    assert!(header_value(&response, "content-type").contains("text/html"));
    let index = response.text().await.expect("web index body");
    assert!(index.contains("OpenResponsor Control Plane"));
    assert!(index.contains("data-view=\"playground\""));
    assert!(index.contains("id=\"playground-form\""));
    assert!(index.contains("value=\"anthropic\""));
    assert!(index.contains("id=\"playground-tools\""));
    assert!(index.contains("id=\"playground-request-preview\""));
    assert!(index.contains("data-playground-tab=\"images\""));
    assert!(index.contains("data-playground-tab=\"audio\""));
    assert!(index.contains("id=\"playground-images-form\""));
    assert!(index.contains("id=\"playground-audio-form\""));
    assert!(!index.contains("admin-secret"));

    let response = client
        .get(format!("{}/assets/app.js", harness.base_url))
        .send()
        .await
        .expect("web app javascript");
    assert_eq!(response.status(), 200);
    assert!(header_value(&response, "content-type").contains("text/javascript"));
    let app = response.text().await.expect("web app javascript body");
    assert!(app.contains("/api/v1/overview"));
    assert!(app.contains("openresponsor.playgroundApiKey"));
    assert!(app.contains("/v1/responses"));
    assert!(app.contains("/v1/messages"));
    assert!(app.contains("content_block_delta"));
    assert!(app.contains("/v1/images/generations"));
    assert!(app.contains("/v1/images/edits"));
    assert!(app.contains("/v1/images/variations"));
    assert!(app.contains("/v1/audio/transcriptions"));
    assert!(app.contains("/v1/audio/speech"));
    assert!(app.contains("PLAYGROUND_MAX_UPLOAD_BYTES"));

    harness.shutdown().await;

    let mut config = BootstrapConfig::default();
    config.web.enabled = false;
    let harness = Harness::start_with_config(config).await;

    let response = client
        .get(format!("{}/", harness.base_url))
        .send()
        .await
        .expect("disabled web index");
    assert_eq!(response.status(), 404);

    let response = client
        .get(format!("{}/assets/styles.css", harness.base_url))
        .send()
        .await
        .expect("disabled web stylesheet");
    assert_eq!(response.status(), 404);

    let response = client
        .get(format!("{}/healthz", harness.base_url))
        .send()
        .await
        .expect("healthz with disabled web");
    assert_eq!(response.status(), 200);
    harness.shutdown().await;
}

#[tokio::test]
async fn responses_api_converts_inputs_tools_and_non_streaming_output() {
    let harness = Harness::start().await;
    harness.seed_openai_provider(&["sk-responses"], None).await;
    let (key, _) = harness.create_key(None).await;
    let client = harness.client();

    let response = client
        .post(format!("{}/v1/responses", harness.base_url))
        .header("authorization", format!("Bearer {key}"))
        .json(&json!({
            "model": "mock/mock-model",
            "instructions": "Be concise.",
            "input": [
                {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "Hello"}]
                },
                {"type": "function_call_output", "call_id": "call_1", "output": {"ok": true}}
            ],
            "tools": [{
                "type": "function",
                "name": "lookup",
                "description": "Look up a value",
                "parameters": {"type": "object", "properties": {"key": {"type": "string"}}}
            }],
            "tool_choice": {"type": "function", "name": "lookup"},
            "max_output_tokens": 64,
            "metadata": {"test": "responses"}
        }))
        .send()
        .await
        .expect("responses request");
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.expect("responses json");
    assert_eq!(body["object"], "response");
    assert_eq!(body["model"], "mock/mock-model");
    assert_eq!(body["status"], "completed");
    assert_eq!(body["output"][0]["type"], "message");
    assert_eq!(body["output"][0]["content"][0]["text"], "Hello from mock");
    assert_eq!(body["usage"]["total_tokens"], 8);

    let upstream = harness.mock.requests();
    let request = upstream
        .iter()
        .find(|request| request.path == "/v1/chat/completions")
        .expect("chat upstream request");
    assert_eq!(request.body["model"], "mock-model");
    assert_eq!(request.body["messages"][0]["role"], "system");
    assert_eq!(request.body["messages"][1]["role"], "user");
    assert_eq!(request.body["messages"][2]["role"], "tool");
    assert_eq!(request.body["messages"][2]["tool_call_id"], "call_1");
    assert_eq!(request.body["tools"][0]["function"]["name"], "lookup");
    assert_eq!(request.body["tool_choice"]["function"]["name"], "lookup");
    assert_eq!(request.body["max_completion_tokens"], 64);
    assert_eq!(request.body["metadata"]["test"], "responses");

    harness.shutdown().await;
}

#[tokio::test]
async fn responses_api_accepts_images_and_keeps_inline_bytes_out_of_state() {
    let harness = Harness::start().await;
    harness
        .seed_openai_provider(&["sk-responses-images"], None)
        .await;
    let (key, api_key) = harness.create_key(None).await;
    let client = harness.client();

    let response = client
        .post(format!("{}/v1/responses", harness.base_url))
        .header("authorization", format!("Bearer {key}"))
        .json(&json!({
            "model": "mock/mock-model",
            "store": true,
            "input": [{
                "type": "message",
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "Describe these images."},
                    {
                        "type": "input_image",
                        "image_url": "data:image/png;base64,aGVsbG8=",
                        "detail": "high"
                    },
                    {
                        "type": "image_url",
                        "image_url": {"url": "https://example.test/image.webp", "detail": "low"}
                    }
                ]
            }]
        }))
        .send()
        .await
        .expect("responses image request");
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.expect("responses image json");
    assert_eq!(body["status"], "completed");

    let request = harness
        .mock
        .requests()
        .into_iter()
        .find(|request| request.path == "/v1/chat/completions")
        .expect("image upstream request");
    let content = request.body["messages"][0]["content"]
        .as_array()
        .expect("image content array");
    assert_eq!(content[0]["text"], "Describe these images.");
    assert_eq!(
        content[1]["image_url"]["url"],
        "data:image/png;base64,aGVsbG8="
    );
    assert_eq!(content[1]["image_url"]["detail"], "high");
    assert_eq!(
        content[2]["image_url"]["url"],
        "https://example.test/image.webp"
    );
    assert_eq!(content[2]["image_url"]["detail"], "low");

    let response_id = body["id"].as_str().expect("response id");
    let stored_messages: String = sqlx::query_scalar(
        "SELECT messages_json FROM response_states WHERE id = ? AND api_key_id = ?",
    )
    .bind(response_id)
    .bind(&api_key.id)
    .fetch_one(harness.store.pool())
    .await
    .expect("stored image messages");
    assert!(!stored_messages.contains("aGVsbG8="));
    assert!(stored_messages.contains("https://example.test/image.webp"));

    let response = client
        .post(format!("{}/v1/responses", harness.base_url))
        .header("authorization", format!("Bearer {key}"))
        .json(&json!({
            "model": "mock/mock-model",
            "input": [{
                "type": "message",
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "Stream this."},
                    {
                        "type": "input_image",
                        "image_url": "https://example.test/stream.png",
                        "detail": "auto"
                    }
                ]
            }],
            "stream": true
        }))
        .send()
        .await
        .expect("streaming image request");
    assert_eq!(response.status(), 200);
    let stream = response.text().await.expect("streaming image body");
    assert!(stream.contains("event: response.created"));
    assert!(stream.contains("event: response.completed"));

    harness.shutdown().await;
}

#[tokio::test]
async fn responses_api_rejects_invalid_images_and_filters_incapable_vision_models() {
    let harness = Harness::start().await;
    let (provider, model) = harness
        .seed_openai_provider(&["sk-responses-image-errors"], None)
        .await;
    let mut stored = harness
        .store
        .get_model(&model.id)
        .await
        .expect("get image model")
        .expect("image model exists");
    stored.capabilities.vision = false;
    harness
        .store
        .update_model(&stored)
        .await
        .expect("disable vision capability");
    harness.add_model(&provider, "vision-model", None).await;
    let (key, _) = harness.create_key(None).await;
    let client = harness.client();

    let response = client
        .post(format!("{}/v1/responses", harness.base_url))
        .json(&json!({
            "model": "mock/mock-model",
            "input": [{
                "type": "input_image",
                "image_url": "https://example.test/image.png"
            }]
        }))
        .send()
        .await
        .expect("unauthenticated image request");
    assert_eq!(response.status(), 401);
    let error: Value = response.json().await.expect("unauthenticated image error");
    assert_eq!(error["error"]["code"], "invalid_api_key");

    let response = client
        .post(format!("{}/v1/responses", harness.base_url))
        .header("authorization", format!("Bearer {key}"))
        .json(&json!({
            "model": "mock/mock-model",
            "input": [{
                "type": "message",
                "role": "user",
                "content": [{"type": "input_image", "image_url": 42}]
            }]
        }))
        .send()
        .await
        .expect("non-string image URL request");
    assert_eq!(response.status(), 400);
    let error: Value = response.json().await.expect("non-string image URL error");
    assert_eq!(error["error"]["code"], "invalid_request");
    assert!(error["error"]["message"]
        .as_str()
        .expect("image URL error message")
        .contains("image_url"));

    let response = client
        .post(format!("{}/v1/responses", harness.base_url))
        .header("authorization", format!("Bearer {key}"))
        .json(&json!({
            "model": "mock/mock-model",
            "input": [{
                "type": "message",
                "role": "user",
                "content": [{
                    "type": "input_image",
                    "image_url": "data:image/png;base64,aGVsbG8=",
                    "unexpected": true
                }]
            }]
        }))
        .send()
        .await
        .expect("unknown image field request");
    assert_eq!(response.status(), 400);
    let error: Value = response.json().await.expect("unknown image field error");
    assert!(error["error"]["message"]
        .as_str()
        .expect("unknown image field message")
        .contains("unexpected"));

    let response = client
        .post(format!("{}/v1/responses", harness.base_url))
        .header("authorization", format!("Bearer {key}"))
        .json(&json!({
            "model": "mock/mock-model",
            "input": [{
                "type": "message",
                "role": "user",
                "content": [{
                    "type": "input_image",
                    "image_url": "https://example.test/image.png"
                }]
            }]
        }))
        .send()
        .await
        .expect("vision capability request");
    assert_eq!(response.status(), 400);
    let error: Value = response.json().await.expect("vision capability error");
    assert_eq!(error["error"]["code"], "capability_not_supported");
    assert_eq!(harness.mock.request_count(), 0);

    harness.shutdown().await;
}

#[tokio::test]
async fn responses_api_persists_store_true_and_resumes_same_key_context() {
    let harness = Harness::start().await;
    harness
        .seed_openai_provider(&["sk-responses-state"], None)
        .await;
    let (key, api_key) = harness.create_key(None).await;
    let (other_key, other_api_key) = harness.create_key(None).await;
    let client = harness.client();

    let response = client
        .post(format!("{}/v1/responses", harness.base_url))
        .header("authorization", format!("Bearer {key}"))
        .json(&json!({
            "model": "mock/mock-model",
            "input": "First turn",
            "conversation": "conv-1",
            "store": true
        }))
        .send()
        .await
        .expect("stored responses request");
    assert_eq!(response.status(), 200);
    let first: Value = response.json().await.expect("stored response json");
    let first_id = first["id"]
        .as_str()
        .expect("stored response id")
        .to_string();

    let stored_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM response_states WHERE id = ? AND api_key_id = ?")
            .bind(&first_id)
            .bind(&api_key.id)
            .fetch_one(harness.store.pool())
            .await
            .expect("stored response count");
    assert_eq!(stored_count, 1);

    let response = client
        .post(format!("{}/v1/responses", harness.base_url))
        .header("authorization", format!("Bearer {key}"))
        .json(&json!({
            "model": "mock/mock-model",
            "input": "Second turn",
            "previous_response_id": first_id,
            "conversation": "conv-1"
        }))
        .send()
        .await
        .expect("continued responses request");
    assert_eq!(response.status(), 200);
    let second: Value = response.json().await.expect("continued response json");
    assert_eq!(second["status"], "completed");

    let request = harness
        .mock
        .requests()
        .into_iter()
        .rfind(|request| request.path == "/v1/chat/completions")
        .expect("continued upstream request");
    assert_eq!(request.body["messages"].as_array().map(Vec::len), Some(3));
    assert_eq!(request.body["messages"][0]["content"], "First turn");
    assert_eq!(request.body["messages"][1]["role"], "assistant");
    assert_eq!(request.body["messages"][1]["content"], "Hello from mock");
    assert_eq!(request.body["messages"][2]["content"], "Second turn");

    let response = client
        .post(format!("{}/v1/responses", harness.base_url))
        .header("authorization", format!("Bearer {key}"))
        .json(&json!({
            "model": "mock/mock-model",
            "input": "No persistence",
            "store": false
        }))
        .send()
        .await
        .expect("non-stored responses request");
    assert_eq!(response.status(), 200);
    let count_after_false: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM response_states WHERE api_key_id = ?")
            .bind(&api_key.id)
            .fetch_one(harness.store.pool())
            .await
            .expect("non-stored response count");
    assert_eq!(count_after_false, 1);

    let response = client
        .post(format!("{}/v1/responses", harness.base_url))
        .header("authorization", format!("Bearer {other_key}"))
        .json(&json!({
            "model": "mock/mock-model",
            "input": "Cross key",
            "previous_response_id": first_id
        }))
        .send()
        .await
        .expect("cross-key response request");
    assert_eq!(response.status(), 404);
    let error: Value = response.json().await.expect("cross-key response error");
    assert_eq!(error["error"]["code"], "response_not_found");
    assert!(!error["error"]["message"]
        .as_str()
        .expect("cross-key error message")
        .contains(&other_api_key.id));

    harness.shutdown().await;
}

#[tokio::test]
async fn responses_api_retrieves_and_deletes_stored_state_by_api_key() {
    let harness = Harness::start().await;
    harness
        .seed_openai_provider(&["sk-responses-lifecycle"], None)
        .await;
    let (key, _) = harness.create_key(None).await;
    let (other_key, _) = harness.create_key(None).await;
    let client = harness.client();

    let response = client
        .post(format!("{}/v1/responses", harness.base_url))
        .header("authorization", format!("Bearer {key}"))
        .json(&json!({
            "model": "mock/mock-model",
            "input": "Persist this response",
            "store": true
        }))
        .send()
        .await
        .expect("stored response");
    assert_eq!(response.status(), 200);
    let stored: Value = response.json().await.expect("stored response json");
    let id = stored["id"].as_str().expect("stored response id");

    let response = client
        .get(format!("{}/v1/responses/{id}", harness.base_url))
        .header("authorization", format!("Bearer {key}"))
        .send()
        .await
        .expect("retrieve stored response");
    assert_eq!(response.status(), 200);
    let retrieved: Value = response.json().await.expect("retrieved response json");
    assert_eq!(retrieved["id"], id);
    assert_eq!(retrieved["status"], "completed");

    let response = client
        .get(format!("{}/v1/responses/{id}", harness.base_url))
        .header("authorization", format!("Bearer {other_key}"))
        .send()
        .await
        .expect("cross-key retrieve");
    assert_eq!(response.status(), 404);
    let error: Value = response.json().await.expect("cross-key retrieve error");
    assert_eq!(error["error"]["code"], "response_not_found");

    let response = client
        .delete(format!("{}/v1/responses/{id}", harness.base_url))
        .header("authorization", format!("Bearer {key}"))
        .send()
        .await
        .expect("delete stored response");
    assert_eq!(response.status(), 200);
    let deleted: Value = response.json().await.expect("deleted response json");
    assert_eq!(deleted["id"], id);
    assert_eq!(deleted["object"], "response.deleted");
    assert_eq!(deleted["deleted"], true);

    let response = client
        .get(format!("{}/v1/responses/{id}", harness.base_url))
        .header("authorization", format!("Bearer {key}"))
        .send()
        .await
        .expect("retrieve deleted response");
    assert_eq!(response.status(), 404);
    let error: Value = response.json().await.expect("deleted retrieve error");
    assert_eq!(error["error"]["code"], "response_not_found");

    harness.shutdown().await;
}

#[tokio::test]
async fn responses_api_rejects_malformed_and_expired_state() {
    let harness = Harness::start().await;
    harness
        .seed_openai_provider(&["sk-responses-state-errors"], None)
        .await;
    let (key, api_key) = harness.create_key(None).await;
    let client = harness.client();

    let response = client
        .post(format!("{}/v1/responses", harness.base_url))
        .header("authorization", format!("Bearer {key}"))
        .json(&json!({
            "model": "mock/mock-model",
            "input": "Bad state",
            "previous_response_id": 42
        }))
        .send()
        .await
        .expect("malformed state request");
    assert_eq!(response.status(), 400);
    let error: Value = response.json().await.expect("malformed state error");
    assert_eq!(error["error"]["code"], "invalid_request");

    let expired_at = now() - chrono::Duration::days(1);
    harness
        .store
        .insert_response_state(&ResponseState {
            id: "resp_expired".to_string(),
            api_key_id: api_key.id,
            created_at: expired_at,
            model: "mock/mock-model".to_string(),
            status: "completed".to_string(),
            previous_response_id: None,
            conversation_id: None,
            output: json!({"id": "resp_expired"}),
            messages: json!([{"role": "user", "content": "old"}]),
            expires_at: expired_at,
        })
        .await
        .expect("insert expired state");

    let response = client
        .post(format!("{}/v1/responses", harness.base_url))
        .header("authorization", format!("Bearer {key}"))
        .json(&json!({
            "model": "mock/mock-model",
            "input": "Expired state",
            "previous_response_id": "resp_expired"
        }))
        .send()
        .await
        .expect("expired state request");
    assert_eq!(response.status(), 404);
    let error: Value = response.json().await.expect("expired state error");
    assert_eq!(error["error"]["code"], "response_not_found");

    harness.shutdown().await;
}

#[tokio::test]
async fn responses_api_persists_completed_stream_only() {
    let harness = Harness::start().await;
    harness
        .seed_openai_provider(&["sk-responses-state-stream"], None)
        .await;
    let (key, api_key) = harness.create_key(None).await;
    let client = harness.client();

    let response = client
        .post(format!("{}/v1/responses", harness.base_url))
        .header("authorization", format!("Bearer {key}"))
        .json(&json!({
            "model": "mock/mock-model",
            "input": "Stream and store",
            "stream": true,
            "store": true
        }))
        .send()
        .await
        .expect("stored stream request");
    assert_eq!(response.status(), 200);
    let stream = response.text().await.expect("stored stream body");
    assert!(stream.contains("event: response.completed"));
    let stored_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM response_states WHERE api_key_id = ?")
            .bind(&api_key.id)
            .fetch_one(harness.store.pool())
            .await
            .expect("stored stream count");
    assert_eq!(stored_count, 1);

    harness.shutdown().await;
}

#[tokio::test]
async fn responses_api_does_not_persist_cancelled_or_failed_stream() {
    let harness = Harness::start().await;
    harness
        .seed_openai_provider(&["sk-responses-state-abort"], None)
        .await;
    let (key, api_key) = harness.create_key(None).await;
    let client = harness.client();

    harness.mock.set_stream_timing(1, 200);
    let response = client
        .post(format!("{}/v1/responses", harness.base_url))
        .header("authorization", format!("Bearer {key}"))
        .json(&json!({
            "model": "mock/mock-model",
            "input": "Cancel this stream",
            "stream": true,
            "store": true
        }))
        .send()
        .await
        .expect("cancelled stream request");
    assert_eq!(response.status(), 200);
    drop(response);
    tokio::time::sleep(Duration::from_millis(100)).await;

    let cancelled_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM response_states WHERE api_key_id = ?")
            .bind(&api_key.id)
            .fetch_one(harness.store.pool())
            .await
            .expect("cancelled stream count");
    assert_eq!(cancelled_count, 0);

    harness
        .mock
        .force_error(502, json!({"error": {"message": "upstream failed"}}));
    let response = client
        .post(format!("{}/v1/responses", harness.base_url))
        .header("authorization", format!("Bearer {key}"))
        .json(&json!({
            "model": "mock/mock-model",
            "input": "Fail this stream",
            "stream": true,
            "store": true
        }))
        .send()
        .await
        .expect("failed stream request");
    assert_eq!(response.status(), 502);
    let failed_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM response_states WHERE api_key_id = ?")
            .bind(&api_key.id)
            .fetch_one(harness.store.pool())
            .await
            .expect("failed stream count");
    assert_eq!(failed_count, 0);

    harness.shutdown().await;
}

#[tokio::test]
async fn responses_api_maps_reasoning_and_function_call_metadata() {
    let harness = Harness::start().await;
    harness
        .seed_openai_provider(&["sk-responses-tools"], None)
        .await;
    harness
        .mock
        .set_chat_reasoning("The lookup tool is needed.");
    harness
        .mock
        .set_chat_tool_call("call_lookup", "lookup", "{\"key\":\"x\"}");
    let (key, _) = harness.create_key(None).await;
    let client = harness.client();

    let response = client
        .post(format!("{}/v1/responses", harness.base_url))
        .header("authorization", format!("Bearer {key}"))
        .json(&json!({
            "model": "mock/mock-model",
            "input": "Look up x",
            "reasoning": {"effort": "high", "summary": "concise"},
            "tools": [{
                "type": "function",
                "name": "lookup",
                "parameters": {"type": "object", "properties": {"key": {"type": "string"}}}
            }],
            "store": true
        }))
        .send()
        .await
        .expect("responses reasoning request");
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.expect("responses reasoning json");
    assert_eq!(body["status"], "incomplete");
    assert_eq!(body["incomplete_details"]["reason"], "tool_calls");
    assert_eq!(body["required_action"]["type"], "submit_tool_outputs");
    assert_eq!(
        body["required_action"]["tool_calls"][0]["id"],
        "call_lookup"
    );
    assert_eq!(
        body["required_action"]["tool_calls"][0]["function"]["name"],
        "lookup"
    );
    assert_eq!(
        body["required_action"]["tool_calls"][0]["function"]["arguments"],
        "{\"key\":\"x\"}"
    );
    assert_eq!(body["output_text"], "");
    assert_eq!(body["reasoning_summary"], "The lookup tool is needed.");
    assert_eq!(body["reasoning"]["effort"], "high");
    assert_eq!(body["output"][0]["type"], "reasoning");
    assert_eq!(body["output"][1]["type"], "function_call");
    assert_eq!(body["output"][1]["call_id"], "call_lookup");
    assert_eq!(body["output"][1]["name"], "lookup");
    assert_eq!(body["output"][1]["arguments"], "{\"key\":\"x\"}");
    let response_id = body["id"].as_str().expect("tool response id").to_string();

    let request = harness
        .mock
        .requests()
        .into_iter()
        .find(|request| request.path == "/v1/chat/completions")
        .expect("reasoning upstream request");
    assert_eq!(request.body["reasoning"]["effort"], "high");
    assert_eq!(request.body["reasoning_effort"], "high");
    assert_eq!(request.body["reasoning_summary"], "concise");

    harness.mock.clear_chat_semantics();
    let response = client
        .post(format!("{}/v1/responses", harness.base_url))
        .header("authorization", format!("Bearer {key}"))
        .json(&json!({
            "model": "mock/mock-model",
            "previous_response_id": response_id,
            "input": [{
                "type": "function_call_output",
                "call_id": "call_lookup",
                "output": {"value": "found"}
            }]
        }))
        .send()
        .await
        .expect("responses tool continuation request");
    assert_eq!(response.status(), 200);
    let continuation: Value = response
        .json()
        .await
        .expect("responses tool continuation json");
    assert_eq!(continuation["status"], "completed");
    assert_eq!(continuation["output_text"], "Hello from mock");

    let continuation_request = harness
        .mock
        .requests()
        .into_iter()
        .rfind(|request| request.path == "/v1/chat/completions")
        .expect("tool continuation upstream request");
    assert_eq!(
        continuation_request.body["messages"][1]["role"],
        "assistant"
    );
    assert_eq!(
        continuation_request.body["messages"][1]["tool_calls"][0]["id"],
        "call_lookup"
    );
    assert_eq!(continuation_request.body["messages"][2]["role"], "tool");
    assert_eq!(
        continuation_request.body["messages"][2]["tool_call_id"],
        "call_lookup"
    );

    harness.shutdown().await;
}

#[tokio::test]
async fn registered_tools_require_approval_and_accept_scoped_callback_output() {
    let harness = Harness::start().await;
    harness
        .seed_openai_provider(&["sk-registered-tools"], None)
        .await;
    harness.set_admin_token("tool-admin").await;
    let (key, _) = harness.create_key(None).await;
    let client = harness.client();

    let response = client
        .post(format!("{}/api/v1/tools", harness.base_url))
        .header("x-admin-token", "tool-admin")
        .json(&json!({
            "name": "lookup",
            "description": "Look up a value",
            "parameters": {
                "type": "object",
                "properties": {"key": {"type": "string"}},
                "required": ["key"]
            },
            "callback_token": "callback-secret"
        }))
        .send()
        .await
        .expect("register tool");
    assert_eq!(response.status(), 201);
    let registered: Value = response.json().await.expect("registered tool response");
    assert_eq!(registered["name"], "lookup");
    assert_eq!(registered["callback_configured"], true);
    assert!(registered.get("callback_token_hash").is_none());

    harness
        .mock
        .set_chat_tool_call("call_approved", "lookup", "{\"key\":\"x\"}");
    let response = client
        .post(format!("{}/v1/responses", harness.base_url))
        .header("authorization", format!("Bearer {key}"))
        .json(&json!({
            "model": "mock/mock-model",
            "input": "Look up x",
            "tools": [{
                "type": "function",
                "name": "lookup",
                "parameters": {"type": "object"}
            }],
            "store": true
        }))
        .send()
        .await
        .expect("registered tool response");
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.expect("registered tool json");
    assert_eq!(body["required_action"]["approval_required"], true);
    let response_id = body["id"].as_str().expect("response id").to_string();
    let run_id = body["required_action"]["tool_runs"][0]["id"]
        .as_str()
        .expect("tool run id")
        .to_string();
    assert_eq!(
        body["required_action"]["tool_runs"][0]["status"],
        "pending_approval"
    );

    let response = client
        .post(format!("{}/v1/responses", harness.base_url))
        .header("authorization", format!("Bearer {key}"))
        .json(&json!({
            "model": "mock/mock-model",
            "previous_response_id": response_id,
            "input": [{
                "type": "function_call_output",
                "call_id": "call_approved",
                "output": {"value": "blocked"}
            }]
        }))
        .send()
        .await
        .expect("unapproved tool continuation");
    assert_eq!(response.status(), 400);
    let error: Value = response.json().await.expect("unapproved tool error");
    assert_eq!(error["error"]["code"], "tool_output_invalid");

    let response = client
        .post(format!(
            "{}/api/v1/tool-runs/{run_id}/approve",
            harness.base_url
        ))
        .header("x-admin-token", "tool-admin")
        .send()
        .await
        .expect("approve tool run");
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.expect("approved run")["status"],
        "approved"
    );

    let response = client
        .post(format!(
            "{}/api/v1/tool-runs/{run_id}/output",
            harness.base_url
        ))
        .header("x-tool-callback-token", "callback-secret")
        .json(&json!({"output": {"value": "found"}}))
        .send()
        .await
        .expect("submit callback output");
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.expect("callback output")["status"],
        "output_submitted"
    );

    harness.mock.clear_chat_semantics();
    let response = client
        .post(format!("{}/v1/responses", harness.base_url))
        .header("authorization", format!("Bearer {key}"))
        .json(&json!({
            "model": "mock/mock-model",
            "previous_response_id": response_id,
            "input": []
        }))
        .send()
        .await
        .expect("callback continuation");
    assert_eq!(response.status(), 200);
    let continuation: Value = response.json().await.expect("callback continuation json");
    assert_eq!(continuation["status"], "completed");
    let continuation_request = harness
        .mock
        .requests()
        .into_iter()
        .rfind(|request| request.path == "/v1/chat/completions")
        .expect("callback continuation upstream request");
    assert_eq!(continuation_request.body["messages"][2]["role"], "tool");
    assert_eq!(
        continuation_request.body["messages"][2]["tool_call_id"],
        "call_approved"
    );

    let response = client
        .post(format!(
            "{}/v1/responses/{response_id}/continue",
            harness.base_url
        ))
        .header("authorization", format!("Bearer {key}"))
        .send()
        .await
        .expect("enqueue async continuation");
    assert_eq!(response.status(), 202);
    let job: Value = response.json().await.expect("continuation job");
    let job_id = job["id"].as_str().expect("continuation job id").to_string();
    assert_eq!(job["status"], "pending");

    let mut completed = None;
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let response = client
            .get(format!("{}/v1/continuations/{job_id}", harness.base_url))
            .header("authorization", format!("Bearer {key}"))
            .send()
            .await
            .expect("get continuation job");
        assert_eq!(response.status(), 200);
        let value: Value = response.json().await.expect("continuation status");
        if value["status"] == "completed" {
            completed = Some(value);
            break;
        }
        assert!(value["status"] != "failed", "continuation failed: {value}");
    }
    let completed = completed.expect("async continuation completed");
    assert_eq!(completed["result_response_id"], "resp_chatcmpl-mock");

    let response = client
        .post(format!(
            "{}/v1/responses/{response_id}/continue",
            harness.base_url
        ))
        .header("authorization", format!("Bearer {key}"))
        .send()
        .await
        .expect("idempotent async continuation");
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.expect("idempotent job")["id"],
        job_id
    );

    let (other_key, _) = harness.create_key(None).await;
    let response = client
        .post(format!("{}/v1/responses", harness.base_url))
        .header("authorization", format!("Bearer {other_key}"))
        .json(&json!({
            "model": "mock/mock-model",
            "previous_response_id": response_id,
            "input": []
        }))
        .send()
        .await
        .expect("cross-key continuation");
    assert_eq!(response.status(), 404);

    let tool = harness
        .store
        .get_registered_tool_by_name("lookup")
        .await
        .expect("load registered tool")
        .expect("registered tool");
    let rejected_run_id = new_id();
    harness
        .store
        .insert_tool_run(&ToolRun {
            id: rejected_run_id.clone(),
            response_id: response_id.clone(),
            api_key_id: harness
                .store
                .find_api_key_by_hash(&hash_secret(&key))
                .await
                .expect("load api key")
                .expect("api key")
                .id,
            tool_id: tool.id,
            call_id: "call_rejected".to_string(),
            tool_name: "lookup".to_string(),
            arguments: json!({"key": "no"}),
            status: ToolRunStatus::PendingApproval,
            output: None,
            rejection_reason: None,
            expires_at: now() + chrono::Duration::minutes(15),
            created_at: now(),
            updated_at: now(),
        })
        .await
        .expect("insert rejected tool run");
    let response = client
        .post(format!(
            "{}/api/v1/tool-runs/{rejected_run_id}/reject",
            harness.base_url
        ))
        .header("x-admin-token", "tool-admin")
        .json(&json!({"reason": "manual review denied"}))
        .send()
        .await
        .expect("reject tool run");
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.expect("rejected run")["status"],
        "rejected"
    );

    let response = client
        .get(format!("{}/api/v1/export", harness.base_url))
        .header("x-admin-token", "tool-admin")
        .send()
        .await
        .expect("export registered tools");
    assert_eq!(response.status(), 200);
    let bundle: Value = response.json().await.expect("registered tools export");
    assert_eq!(bundle["tools"][0]["name"], "lookup");
    assert!(bundle["tools"][0].get("callback_token_hash").is_none());

    let response = client
        .delete(format!("{}/api/v1/tools/lookup", harness.base_url))
        .header("x-admin-token", "tool-admin")
        .send()
        .await
        .expect("delete registered tool");
    assert_eq!(response.status(), 200);
    let response = client
        .post(format!("{}/api/v1/import", harness.base_url))
        .header("x-admin-token", "tool-admin")
        .json(&bundle)
        .send()
        .await
        .expect("import registered tools");
    assert_eq!(response.status(), 200);
    let response = client
        .get(format!("{}/api/v1/tools", harness.base_url))
        .header("x-admin-token", "tool-admin")
        .send()
        .await
        .expect("list restored tools");
    assert_eq!(response.status(), 200);
    let restored: Value = response.json().await.expect("restored tools");
    assert_eq!(restored["data"][0]["name"], "lookup");
    assert_eq!(restored["data"][0]["callback_configured"], false);

    harness.shutdown().await;
}

#[tokio::test]
async fn response_continuation_cancel_is_idempotent_and_key_scoped() {
    let harness = Harness::start().await;
    let (key, _) = harness.create_key(None).await;
    let (other_key, _) = harness.create_key(None).await;
    let api_key = harness
        .store
        .find_api_key_by_hash(&hash_secret(&key))
        .await
        .expect("load api key")
        .expect("api key");
    let created_at = now();
    let job_id = new_id();
    harness
        .store
        .insert_continuation_job(&ContinuationJob {
            id: job_id.clone(),
            response_id: "resp-cancel".to_string(),
            api_key_id: api_key.id,
            api_key_encrypted: harness.vault.encrypt(&key).expect("encrypt key"),
            status: ContinuationStatus::Pending,
            result_response_id: None,
            error_code: None,
            error_message: None,
            expires_at: created_at + chrono::Duration::minutes(15),
            created_at,
            updated_at: created_at,
            started_at: None,
            completed_at: None,
        })
        .await
        .expect("insert continuation job");
    let client = harness.client();

    let response = client
        .get(format!("{}/v1/continuations/{job_id}", harness.base_url))
        .header("authorization", format!("Bearer {other_key}"))
        .send()
        .await
        .expect("cross-key continuation lookup");
    assert_eq!(response.status(), 404);

    let response = client
        .post(format!(
            "{}/v1/continuations/{job_id}/cancel",
            harness.base_url
        ))
        .header("authorization", format!("Bearer {key}"))
        .send()
        .await
        .expect("cancel continuation");
    assert_eq!(response.status(), 200);
    assert_eq!(
        response
            .json::<Value>()
            .await
            .expect("cancelled continuation")["status"],
        "cancelled"
    );

    let response = client
        .post(format!(
            "{}/v1/continuations/{job_id}/cancel",
            harness.base_url
        ))
        .header("authorization", format!("Bearer {key}"))
        .send()
        .await
        .expect("repeat cancel continuation");
    assert_eq!(response.status(), 200);
}

#[tokio::test]
async fn responses_api_streams_reasoning_and_function_call_events_in_order() {
    let harness = Harness::start().await;
    harness
        .seed_openai_provider(&["sk-responses-tools-stream"], None)
        .await;
    harness.mock.set_chat_reasoning("Think before calling.");
    harness
        .mock
        .set_chat_tool_call("call_stream", "lookup", "{\"key\":\"y\"}");
    let (key, _) = harness.create_key(None).await;
    let client = harness.client();

    let response = client
        .post(format!("{}/v1/responses", harness.base_url))
        .header("authorization", format!("Bearer {key}"))
        .json(&json!({
            "model": "mock/mock-model",
            "input": "Look up y",
            "stream": true,
            "reasoning": {"effort": "low", "summary": "auto"},
            "tools": [{
                "type": "function",
                "name": "lookup",
                "parameters": {"type": "object"}
            }]
        }))
        .send()
        .await
        .expect("streaming reasoning request");
    assert_eq!(response.status(), 200);
    let stream = response.text().await.expect("reasoning stream");
    let created = stream
        .find("event: response.created")
        .expect("created event");
    let reasoning = stream
        .find("event: response.reasoning_summary_text.delta")
        .expect("reasoning delta");
    let arguments = stream
        .find("event: response.function_call_arguments.delta")
        .expect("arguments delta");
    let arguments_done = stream
        .find("event: response.function_call_arguments.done")
        .expect("arguments done");
    let completed = stream
        .find("event: response.completed")
        .expect("completed event");
    assert!(created < reasoning);
    assert!(reasoning < arguments);
    assert!(arguments < arguments_done);
    assert!(arguments_done < completed);
    assert!(stream.contains("\"reasoning\":{\"effort\":\"low\",\"summary\":\"auto\"}"));
    assert!(stream.contains("\"call_id\":\"call_stream\""));
    assert!(stream.contains("\"arguments\":\"{\\\"key\\\":\\\"y\\\"}\""));
    assert!(stream.contains("\"status\":\"incomplete\""));
    assert!(stream.contains("\"incomplete_details\":{\"reason\":\"tool_calls\"}"));
    assert!(stream.contains("\"required_action\":{\"tool_calls\""));
    assert!(stream.contains("\"type\":\"submit_tool_outputs\""));
    assert!(stream.contains("\"id\":\"call_stream\""));

    harness.shutdown().await;
}

#[tokio::test]
async fn responses_api_converts_anthropic_upstream_response() {
    let harness = Harness::start().await;
    harness
        .seed_anthropic_provider(&["sk-responses-anthropic"], None)
        .await;
    let (key, _) = harness.create_key(None).await;
    let client = harness.client();

    let response = client
        .post(format!("{}/v1/responses", harness.base_url))
        .header("authorization", format!("Bearer {key}"))
        .json(&json!({
            "model": "claude/claude-mock",
            "input": "Hello"
        }))
        .send()
        .await
        .expect("responses anthropic request");
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.expect("responses anthropic json");
    assert_eq!(body["object"], "response");
    assert_eq!(
        body["output"][0]["content"][0]["text"],
        "Hello from anthropic"
    );
    assert_eq!(body["usage"]["input_tokens"], 9);
    assert_eq!(body["usage"]["output_tokens"], 5);

    harness.shutdown().await;
}

#[tokio::test]
async fn responses_api_streams_anthropic_upstream_events() {
    let harness = Harness::start().await;
    harness
        .seed_anthropic_provider(&["sk-responses-anthropic-stream"], None)
        .await;
    let (key, _) = harness.create_key(None).await;
    let client = harness.client();

    let response = client
        .post(format!("{}/v1/responses", harness.base_url))
        .header("authorization", format!("Bearer {key}"))
        .json(&json!({
            "model": "claude/claude-mock",
            "input": "Hello",
            "stream": true
        }))
        .send()
        .await
        .expect("streaming responses anthropic request");
    assert_eq!(response.status(), 200);
    let stream = response.text().await.expect("responses anthropic stream");
    assert!(stream.contains("event: response.created"));
    assert!(stream.contains("event: response.output_text.delta"));
    assert!(stream.contains("Hello from anthropic"));
    assert!(stream.contains("event: response.completed"));

    harness.shutdown().await;
}

#[tokio::test]
async fn responses_api_streams_events_and_requires_authentication() {
    let harness = Harness::start().await;
    harness
        .seed_openai_provider(&["sk-responses-stream"], None)
        .await;
    let (key, _) = harness.create_key(None).await;
    let client = harness.client();

    let response = client
        .post(format!("{}/v1/responses", harness.base_url))
        .json(&json!({
            "model": "mock/mock-model",
            "input": "Hello",
            "stream": true
        }))
        .send()
        .await
        .expect("responses request without auth");
    assert_eq!(response.status(), 401);
    let error: Value = response.json().await.expect("responses auth error");
    assert_eq!(error["error"]["code"], "invalid_api_key");

    let response = client
        .post(format!("{}/v1/responses", harness.base_url))
        .header("x-api-key", &key)
        .json(&json!({
            "model": "mock/mock-model",
            "input": "Hello",
            "stream": true
        }))
        .send()
        .await
        .expect("streaming responses request");
    assert_eq!(response.status(), 200);
    assert!(header_value(&response, "content-type").contains("text/event-stream"));
    let stream = response.text().await.expect("responses stream");
    assert!(stream.contains("event: response.created"));
    assert!(stream.contains("event: response.output_text.delta"));
    assert!(stream.contains("Hello"));
    assert!(stream.contains("event: response.completed"));

    harness.shutdown().await;
}

#[tokio::test]
async fn responses_api_rejects_unsupported_semantics_explicitly() {
    let harness = Harness::start().await;
    harness
        .seed_openai_provider(&["sk-responses-invalid"], None)
        .await;
    let (key, _) = harness.create_key(None).await;
    let client = harness.client();

    let response = client
        .post(format!("{}/v1/responses", harness.base_url))
        .header("authorization", format!("Bearer {key}"))
        .json(&json!({
            "model": "mock/mock-model",
            "input": "Hello",
            "previous_response_id": 42
        }))
        .send()
        .await
        .expect("unsupported responses request");
    assert_eq!(response.status(), 400);
    let error: Value = response.json().await.expect("unsupported responses error");
    assert_eq!(error["error"]["code"], "invalid_request");
    assert!(error["error"]["message"]
        .as_str()
        .expect("error message")
        .contains("previous_response_id"));

    let response = client
        .post(format!("{}/v1/responses", harness.base_url))
        .header("authorization", format!("Bearer {key}"))
        .json(&json!({
            "model": "mock/mock-model",
            "input": "Hello",
            "execute_tools": true
        }))
        .send()
        .await
        .expect("server-side tool execution request");
    assert_eq!(response.status(), 400);
    let error: Value = response
        .json()
        .await
        .expect("server-side tool execution error");
    assert_eq!(error["error"]["code"], "invalid_request");
    assert_eq!(
        error["error"]["message"],
        "protocol conversion failed: 'execute_tools' is not supported; OpenResponsor does not execute tools server-side; submit 'function_call_output'"
    );
    assert_eq!(harness.mock.request_count(), 0);

    harness.shutdown().await;
}

#[tokio::test]
async fn admin_management_actions_cover_provider_model_routing_and_keys() {
    let harness = Harness::start().await;
    harness.set_admin_token("admin-secret").await;
    let client = harness.client();
    let admin = "admin-secret";
    let base_url = format!("{}/v1", harness.mock.base_url());

    let response = client
        .post(format!("{}/api/v1/providers", harness.base_url))
        .header("x-admin-token", admin)
        .json(&json!({
            "name": "managed-mock",
            "kind": "openai-compatible",
            "base_url": base_url,
            "credential": {
                "label": "primary",
                "secret": "sk-primary",
                "priority": 1
            }
        }))
        .send()
        .await
        .expect("create managed provider");
    assert_eq!(response.status(), 201);
    let provider: Value = response.json().await.expect("provider response");
    let primary_credential_id = provider["credentials"][0]["id"]
        .as_str()
        .expect("primary credential id")
        .to_string();

    let response = client
        .post(format!(
            "{}/api/v1/providers/managed-mock/credentials",
            harness.base_url
        ))
        .header("x-admin-token", admin)
        .json(&json!({
            "label": "backup",
            "secret": "sk-backup",
            "priority": 2
        }))
        .send()
        .await
        .expect("add backup credential");
    assert_eq!(response.status(), 201);
    let backup: Value = response.json().await.expect("backup credential response");
    let backup_id = backup["id"].as_str().expect("backup credential id");

    let response = client
        .post(format!(
            "{}/api/v1/providers/managed-mock/test",
            harness.base_url
        ))
        .header("x-admin-token", admin)
        .send()
        .await
        .expect("test managed provider");
    assert_eq!(response.status(), 200);
    let tested: Value = response.json().await.expect("provider test response");
    assert_eq!(tested["ok"], true);
    assert!(!tested["models"]
        .as_array()
        .expect("tested models")
        .is_empty());

    let response = client
        .post(format!(
            "{}/api/v1/providers/managed-mock/sync",
            harness.base_url
        ))
        .header("x-admin-token", admin)
        .send()
        .await
        .expect("sync managed provider");
    assert_eq!(response.status(), 200);
    let synced: Value = response.json().await.expect("provider sync response");
    assert!(synced["results"][0]["stored"].as_u64().unwrap_or(0) > 0);

    let response = client
        .delete(format!(
            "{}/api/v1/providers/managed-mock/credentials/{}",
            harness.base_url, backup_id
        ))
        .header("x-admin-token", admin)
        .send()
        .await
        .expect("delete backup credential");
    assert_eq!(response.status(), 200);

    let response = client
        .post(format!("{}/api/v1/models", harness.base_url))
        .header("x-admin-token", admin)
        .json(&json!({
            "provider": "managed-mock",
            "upstream_id": "manual-model",
            "input_price": 1.0,
            "output_price": 2.0
        }))
        .send()
        .await
        .expect("create managed model");
    assert_eq!(response.status(), 201);

    let response = client
        .patch(format!(
            "{}/api/v1/models/managed-mock%2Fmanual-model",
            harness.base_url
        ))
        .header("x-admin-token", admin)
        .json(&json!({
            "display_name": "Managed model",
            "enabled": false,
            "tools": false,
            "context_window": 4096
        }))
        .send()
        .await
        .expect("update managed model");
    assert_eq!(response.status(), 200);
    let model: Value = response.json().await.expect("model update response");
    assert_eq!(model["display_name"], "Managed model");
    assert_eq!(model["enabled"], false);
    assert_eq!(model["context_window"], 4096);

    let response = client
        .post(format!("{}/api/v1/virtual-models", harness.base_url))
        .header("x-admin-token", admin)
        .json(&json!({
            "name": "managed-route",
            "strategy": "failover",
            "constraints": {
                "min_context_window": 8192,
                "provider_allow": ["managed-mock"],
                "provider_deny": ["legacy-provider"]
            },
            "parameter_policy": {
                "max_tokens": 512,
                "temperature_min": 0.1,
                "temperature_max": 0.9
            }
        }))
        .send()
        .await
        .expect("create managed virtual model");
    assert_eq!(response.status(), 201);

    let response = client
        .patch(format!(
            "{}/api/v1/virtual-models/managed-route",
            harness.base_url
        ))
        .header("x-admin-token", admin)
        .json(&json!({
            "strategy": "weighted",
            "enabled": false,
            "description": "Updated route"
        }))
        .send()
        .await
        .expect("update managed virtual model");
    assert_eq!(response.status(), 200);
    let virtual_model: Value = response
        .json()
        .await
        .expect("virtual model update response");
    assert_eq!(virtual_model["strategy"], "weighted");
    assert_eq!(virtual_model["enabled"], false);
    assert_eq!(virtual_model["constraints"]["min_context_window"], 8192);
    assert_eq!(
        virtual_model["constraints"]["provider_allow"][0],
        "managed-mock"
    );
    assert_eq!(virtual_model["parameter_policy"]["max_tokens"], 512);

    let response = client
        .post(format!(
            "{}/api/v1/virtual-models/managed-route/targets",
            harness.base_url
        ))
        .header("x-admin-token", admin)
        .json(&json!({
            "model": "managed-mock/manual-model",
            "priority": 1,
            "weight": 2,
            "constraints": {
                "min_context_window": 4096,
                "provider_allow": ["managed-mock"]
            },
            "conditions": {
                "user": "operator-a",
                "max_tokens_min": 16,
                "temperature_max": 0.8,
                "context_window_min": 2048,
                "context_window_max": 8192
            }
        }))
        .send()
        .await
        .expect("add managed route target");
    assert_eq!(response.status(), 201);
    let target: Value = response.json().await.expect("route target response");
    let target_id = target["id"].as_str().expect("route target id");
    assert_eq!(target["constraints"]["min_context_window"], 4096);
    assert_eq!(target["conditions"]["user"], "operator-a");
    assert_eq!(target["conditions"]["context_window_max"], 8192);

    let response = client
        .patch(format!(
            "{}/api/v1/route-targets/{}",
            harness.base_url, target_id
        ))
        .header("x-admin-token", admin)
        .json(&json!({
            "priority": 3,
            "weight": 4,
            "enabled": false,
            "constraints": {
                "min_context_window": 16384,
                "provider_deny": ["legacy-provider"]
            },
            "conditions": {
                "user": "operator-b",
                "max_tokens_max": 256,
                "top_p_min": 0.2
            }
        }))
        .send()
        .await
        .expect("update managed route target");
    assert_eq!(response.status(), 200);
    let target: Value = response.json().await.expect("route target update response");
    assert_eq!(target["priority"], 3);
    assert_eq!(target["weight"], 4);
    assert_eq!(target["enabled"], false);
    assert_eq!(target["constraints"]["min_context_window"], 16384);
    assert_eq!(target["constraints"]["provider_deny"][0], "legacy-provider");
    assert_eq!(target["conditions"]["user"], "operator-b");
    assert_eq!(target["conditions"]["max_tokens_max"], 256);

    let response = client
        .patch(format!(
            "{}/api/v1/route-targets/{}",
            harness.base_url, target_id
        ))
        .header("x-admin-token", admin)
        .json(&json!({
            "conditions": {
                "script": "return true"
            }
        }))
        .send()
        .await
        .expect("reject unsupported route condition");
    assert_eq!(response.status(), 400);

    let response = client
        .get(format!("{}/api/v1/export", harness.base_url))
        .header("x-admin-token", "admin-secret")
        .send()
        .await
        .expect("export");
    assert_eq!(response.status(), 200);
    let bundle: Value = response.json().await.expect("export json");
    assert_eq!(
        bundle["virtual_models"][0]["constraints"]["min_context_window"],
        8192
    );
    assert_eq!(
        bundle["route_targets"][0]["constraints"]["min_context_window"],
        16384
    );
    assert_eq!(
        bundle["route_targets"][0]["conditions"]["user"],
        "operator-b"
    );
    assert_eq!(
        bundle["virtual_models"][0]["parameter_policy"]["max_tokens"],
        512
    );

    let response = client
        .delete(format!(
            "{}/api/v1/virtual-models/managed-route/targets/managed-mock%2Fmanual-model",
            harness.base_url
        ))
        .header("x-admin-token", admin)
        .send()
        .await
        .expect("delete managed route target");
    assert_eq!(response.status(), 200);

    let response = client
        .delete(format!(
            "{}/api/v1/virtual-models/managed-route",
            harness.base_url
        ))
        .header("x-admin-token", admin)
        .send()
        .await
        .expect("delete managed virtual model");
    assert_eq!(response.status(), 200);

    let response = client
        .post(format!("{}/api/v1/import", harness.base_url))
        .header("x-admin-token", admin)
        .json(&bundle)
        .send()
        .await
        .expect("import managed routing bundle");
    assert_eq!(response.status(), 200);
    let response = client
        .get(format!("{}/api/v1/virtual-models", harness.base_url))
        .header("x-admin-token", admin)
        .send()
        .await
        .expect("list restored managed route");
    assert_eq!(response.status(), 200);
    let restored: Value = response.json().await.expect("restored managed routes");
    let restored_route = restored["data"]
        .as_array()
        .expect("virtual model data")
        .iter()
        .find(|item| item["id"] == "managed-route")
        .expect("restored managed route");
    assert_eq!(restored_route["constraints"]["min_context_window"], 8192);
    assert_eq!(restored_route["parameter_policy"]["max_tokens"], 512);
    assert_eq!(
        restored_route["targets"][0]["constraints"]["min_context_window"],
        16384
    );

    let response = client
        .post(format!("{}/api/v1/keys", harness.base_url))
        .header("x-admin-token", admin)
        .json(&json!({
            "name": "managed-key",
            "scopes": ["models", "chat"],
            "parameter_policy": {
                "max_tokens": 256,
                "top_p_max": 0.8
            }
        }))
        .send()
        .await
        .expect("create managed key");
    assert_eq!(response.status(), 201);
    let key: Value = response.json().await.expect("managed key response");
    let key_id = key["key"]["id"].as_str().expect("managed key id");
    assert_eq!(key["key"]["parameter_policy"]["max_tokens"], 256);

    let response = client
        .patch(format!("{}/api/v1/keys/{}", harness.base_url, key_id))
        .header("x-admin-token", admin)
        .json(&json!({
            "name": "managed-key-updated",
            "allowed_models": ["managed-mock/*"],
            "rpm_limit": 12,
            "tpm_limit": 1200,
            "concurrency_limit": 2,
            "budget": {
                "daily_cost_micros": 1000,
                "monthly_cost_micros": 2000
            },
            "parameter_policy": {
                "max_tokens": 128,
                "top_p_min": 0.2
            },
            "expires_at": "2030-01-01T00:00:00Z",
            "enabled": false
        }))
        .send()
        .await
        .expect("update managed key");
    assert_eq!(response.status(), 200);
    let key: Value = response.json().await.expect("managed key update response");
    assert_eq!(key["name"], "managed-key-updated");
    assert_eq!(key["rpm_limit"], 12);
    assert_eq!(key["budget"]["daily_cost_micros"], 1000);
    assert_eq!(key["parameter_policy"]["max_tokens"], 128);
    assert_eq!(key["enabled"], false);

    let response = client
        .patch(format!(
            "{}/api/v1/providers/managed-mock",
            harness.base_url
        ))
        .header("x-admin-token", admin)
        .json(&json!({ "enabled": false }))
        .send()
        .await
        .expect("disable managed provider");
    assert_eq!(response.status(), 200);
    let provider: Value = response.json().await.expect("provider update response");
    assert_eq!(provider["enabled"], false);

    let response = client
        .patch(format!(
            "{}/api/v1/providers/managed-mock/credentials/{}",
            harness.base_url, primary_credential_id
        ))
        .header("x-admin-token", admin)
        .json(&json!({
            "priority": 7,
            "enabled": false,
            "expires_at": "2030-01-01T00:00:00Z"
        }))
        .send()
        .await
        .expect("update managed credential");
    assert_eq!(response.status(), 200);
    let credential: Value = response.json().await.expect("credential update response");
    assert_eq!(credential["priority"], 7);
    assert_eq!(credential["enabled"], false);
    assert_eq!(credential["expires_at"], "2030-01-01T00:00:00Z");
    assert!(credential.get("secret").is_none());

    assert_ne!(primary_credential_id, backup_id);
    harness.shutdown().await;
}

#[tokio::test]
async fn admin_rejects_priority_overflow_and_redacts_provider_headers() {
    let harness = Harness::start().await;
    harness.set_admin_token("admin-hardening-token").await;
    let client = harness.client();
    let admin = "admin-hardening-token";

    let response = client
        .post(format!("{}/api/v1/providers", harness.base_url))
        .header("x-admin-token", admin)
        .json(&json!({
            "name": "redaction-mock",
            "kind": "openai-compatible",
            "base_url": format!("{}/v1", harness.mock.base_url()),
            "headers": {
                "Authorization": "Bearer provider-secret",
                "http-referer": "https://example.test"
            },
            "credential": {
                "label": "primary",
                "secret": "sk-provider",
                "priority": 1
            }
        }))
        .send()
        .await
        .expect("create redaction provider");
    assert_eq!(response.status(), 201);
    let provider: Value = response.json().await.expect("redaction provider response");
    assert_eq!(provider["headers"]["Authorization"], "[REDACTED]");
    assert_eq!(provider["headers"]["http-referer"], "https://example.test");

    let response = client
        .post(format!(
            "{}/api/v1/providers/redaction-mock/credentials",
            harness.base_url
        ))
        .header("x-admin-token", admin)
        .json(&json!({
            "label": "overflow",
            "secret": "sk-overflow",
            "priority": i64::MAX
        }))
        .send()
        .await
        .expect("overflow credential request");
    assert_eq!(response.status(), 400);

    let response = client
        .post(format!("{}/api/v1/models", harness.base_url))
        .header("x-admin-token", admin)
        .json(&json!({
            "provider": "redaction-mock",
            "upstream_id": "route-model"
        }))
        .send()
        .await
        .expect("create route model");
    assert_eq!(response.status(), 201);

    let response = client
        .post(format!("{}/api/v1/virtual-models", harness.base_url))
        .header("x-admin-token", admin)
        .json(&json!({ "name": "overflow-route" }))
        .send()
        .await
        .expect("create overflow route");
    assert_eq!(response.status(), 201);

    let response = client
        .post(format!(
            "{}/api/v1/virtual-models/overflow-route/targets",
            harness.base_url
        ))
        .header("x-admin-token", admin)
        .json(&json!({
            "model": "redaction-mock/route-model",
            "priority": i64::MAX
        }))
        .send()
        .await
        .expect("overflow route target request");
    assert_eq!(response.status(), 400);

    let response = client
        .get(format!("{}/api/v1/audit", harness.base_url))
        .header("x-admin-token", admin)
        .send()
        .await
        .expect("audit list");
    assert_eq!(response.status(), 200);
    let audit_text = response.text().await.expect("audit response text");
    assert!(!audit_text.contains("provider-secret"));

    harness.shutdown().await;
}

#[tokio::test]
async fn proxy_rejects_excessive_json_nesting_before_routing() {
    let harness = Harness::start().await;
    let (_provider, _) = harness.seed_openai_provider(&["sk-test"], None).await;
    let (key, _) = harness.create_key(None).await;
    let mut nested = json!({ "model": "mock/mock-model" });
    for _ in 0..(openresponsor_core::MAX_JSON_NESTING_DEPTH + 1) {
        nested = json!({ "nested": nested });
    }

    let response = harness
        .client()
        .post(format!("{}/v1/chat/completions", harness.base_url))
        .header("authorization", format!("Bearer {key}"))
        .json(&nested)
        .send()
        .await
        .expect("nested request");
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.expect("nested error");
    assert!(body["error"]["message"]
        .as_str()
        .expect("nested error message")
        .contains("maximum nesting depth"));
    assert_eq!(harness.mock.request_count(), 0);

    harness.shutdown().await;
}

#[tokio::test]
async fn upstream_total_timeout_returns_promptly_and_sanitizes_credential_status() {
    let mut config = BootstrapConfig::default();
    config.server.upstream_total_timeout_secs = 1;
    let harness = Harness::start_with_config(config).await;
    harness.mock.set_response_delay(1_500);
    let (provider, _) = harness.seed_openai_provider(&["sk-timeout"], None).await;
    let (key, _) = harness.create_key(None).await;

    let response = tokio::time::timeout(
        Duration::from_secs(4),
        post_chat(
            &harness.client(),
            &harness.base_url,
            &key,
            &json!({
                "model": "mock/mock-model",
                "messages": [{"role": "user", "content": "timeout"}]
            }),
        ),
    )
    .await
    .expect("gateway should enforce upstream timeout");
    assert_eq!(response.status(), 504);

    let credentials = harness
        .store
        .list_credentials_by_provider(&provider.id)
        .await
        .expect("timeout credentials");
    assert_eq!(
        credentials[0].last_error.as_deref(),
        Some("upstream transport failure")
    );

    harness.shutdown().await;
}

#[tokio::test]
async fn admin_model_catalog_apply_and_probe_are_local_and_manual_safe() {
    let harness = Harness::start().await;
    harness.set_admin_token("admin-catalog-token").await;
    let (provider, _) = harness.seed_openai_provider(&["sk-catalog"], None).await;
    let ts = now();
    harness
        .store
        .insert_model(&Model {
            id: "mock/gpt-4.1".to_string(),
            provider_id: provider.id.clone(),
            upstream_model_id: "gpt-4.1".to_string(),
            display_name: Some("GPT-4.1".to_string()),
            capabilities: Capabilities::default(),
            context_window: None,
            max_output_tokens: None,
            pricing: None,
            enabled: true,
            source: ModelSource::Discovered,
            metadata: json!({}),
            created_at: ts,
            updated_at: ts,
        })
        .await
        .expect("insert discovered model");
    let client = harness.client();

    let response = client
        .post(format!("{}/api/v1/model-catalog/apply", harness.base_url))
        .header("x-admin-token", "admin-catalog-token")
        .json(&json!({}))
        .send()
        .await
        .expect("apply catalog");
    assert_eq!(response.status(), 200);
    let applied: Value = response.json().await.expect("catalog apply response");
    assert_eq!(
        applied["catalog_version"],
        openresponsor_core::MODEL_CATALOG_VERSION
    );
    assert_eq!(applied["matched"], 1);
    assert_eq!(applied["updated"], 1);

    let model = harness
        .store
        .get_model("mock/gpt-4.1")
        .await
        .expect("get catalog model")
        .expect("catalog model exists");
    assert_eq!(model.source, ModelSource::Builtin);
    assert_eq!(model.pricing.expect("catalog pricing").currency, "USD");

    let response = client
        .post(format!("{}/api/v1/model-catalog/probe", harness.base_url))
        .header("x-admin-token", "admin-catalog-token")
        .json(&json!({}))
        .send()
        .await
        .expect("probe catalog");
    assert_eq!(response.status(), 200);
    let probed: Value = response.json().await.expect("catalog probe response");
    assert_eq!(
        probed["catalog_version"],
        openresponsor_core::MODEL_CATALOG_VERSION
    );
    assert!(probed["results"].is_array());

    harness.shutdown().await;
}

#[tokio::test]
async fn retention_cleanup_disabled_keeps_records_and_reports_disabled_status() {
    let harness = Harness::start().await;
    harness.set_admin_token("retention-disabled-token").await;
    let (_, key) = harness.create_key(None).await;
    harness.insert_old_observability(Some(&key.id)).await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    assert_eq!(harness.observability_counts().await, (1, 1, 1, 1));
    let response = harness
        .client()
        .get(format!("{}/api/v1/status", harness.base_url))
        .header("x-admin-token", "retention-disabled-token")
        .send()
        .await
        .expect("status");
    assert_eq!(response.status(), 200);
    let status: Value = response.json().await.expect("status response");
    assert_eq!(status["retention_cleanup"]["enabled"], false);
    assert!(status["retention_cleanup"]["last_run_at"].is_null());
    harness.shutdown().await;
}

#[tokio::test]
async fn retention_cleanup_runs_idempotently_and_preserves_audit_logs() {
    let mut config = BootstrapConfig::default();
    config.logging.retention_cleanup_enabled = true;
    config.logging.retention_cleanup_interval_secs = 1;
    config.logging.retention_days = 1;
    let harness = Harness::start_with_config(config).await;
    harness.set_admin_token("retention-enabled-token").await;
    let (_, key) = harness.create_key(None).await;
    harness.insert_old_observability(Some(&key.id)).await;
    tokio::time::sleep(Duration::from_millis(1_250)).await;

    assert_eq!(harness.observability_counts().await, (0, 0, 0, 1));
    let first_status = harness
        .client()
        .get(format!("{}/api/v1/status", harness.base_url))
        .header("x-admin-token", "retention-enabled-token")
        .send()
        .await
        .expect("status")
        .json::<Value>()
        .await
        .expect("status json");
    assert_eq!(first_status["retention_cleanup"]["enabled"], true);
    assert_eq!(
        first_status["retention_cleanup"]["last_deleted"]["request_logs_deleted"],
        1
    );
    assert!(first_status["retention_cleanup"]["last_run_at"].is_string());

    tokio::time::sleep(Duration::from_millis(1_100)).await;
    assert_eq!(harness.observability_counts().await, (0, 0, 0, 1));
    harness.shutdown().await;
}

#[tokio::test]
async fn retention_cleanup_database_failure_is_visible_and_shutdown_is_clean() {
    let mut config = BootstrapConfig::default();
    config.logging.retention_cleanup_enabled = true;
    config.logging.retention_cleanup_interval_secs = 1;
    let harness = Harness::start_with_config(config).await;
    harness.set_admin_token("retention-error-token").await;
    sqlx::query("DROP TABLE request_logs")
        .execute(harness.store.pool())
        .await
        .expect("drop request logs table");
    tokio::time::sleep(Duration::from_millis(1_150)).await;

    let response = harness
        .client()
        .get(format!("{}/api/v1/status", harness.base_url))
        .header("x-admin-token", "retention-error-token")
        .send()
        .await
        .expect("status");
    assert_eq!(response.status(), 200);
    let status: Value = response.json().await.expect("status response");
    assert!(status["retention_cleanup"]["last_error"]
        .as_str()
        .is_some_and(|message| !message.is_empty()));
    harness.shutdown().await;
}

#[tokio::test]
async fn admin_api_audit_export_import_and_metrics_work() {
    let mut config = BootstrapConfig::default();
    config.metrics.enabled = true;
    let harness = Harness::start_with_config(config).await;
    harness.set_admin_token("admin-secret").await;
    let client = harness.client();

    let response = client
        .get(format!("{}/api/v1/status", harness.base_url))
        .header("x-admin-token", "admin-secret")
        .send()
        .await
        .expect("status");
    assert_eq!(response.status(), 200);
    let status: Value = response.json().await.expect("status json");
    assert_eq!(status["status"], "ok");
    assert_eq!(status["admin_token_configured"], true);
    assert_eq!(status["version"], openresponsor_core::VERSION);
    assert_eq!(
        status["build"]["profile"],
        openresponsor_core::BUILD_PROFILE
    );
    assert_eq!(status["schema"]["compatible"], true);
    assert_eq!(
        status["schema"]["current_version"],
        status["schema"]["latest_version"]
    );
    assert!(status.get("admin_token_hash").is_none());

    let response = client
        .get(format!("{}/api/v1/providers", harness.base_url))
        .send()
        .await
        .expect("providers without admin token");
    assert_eq!(response.status(), 401);

    let response = client
        .post(format!("{}/api/v1/providers", harness.base_url))
        .header("x-admin-token", "admin-secret")
        .json(&json!({
            "name": "admin-mock",
            "kind": "openai-compatible",
            "base_url": format!("{}/v1", harness.mock.base_url()),
            "credential": {
                "label": "default",
                "secret": "sk-admin",
                "priority": 1
            }
        }))
        .send()
        .await
        .expect("create provider");
    assert_eq!(response.status(), 201);
    let provider: Value = response.json().await.expect("provider json");
    assert_eq!(provider["name"], "admin-mock");
    assert_eq!(
        provider["credentials"]
            .as_array()
            .expect("credentials")
            .len(),
        1
    );

    let response = client
        .post(format!("{}/api/v1/models", harness.base_url))
        .header("x-admin-token", "admin-secret")
        .json(&json!({
            "provider": "admin-mock",
            "upstream_id": "mock-model",
            "input_price": 1.0,
            "output_price": 2.0
        }))
        .send()
        .await
        .expect("create model");
    assert_eq!(response.status(), 201);
    let model: Value = response.json().await.expect("model json");
    assert_eq!(model["id"], "admin-mock/mock-model");

    let response = client
        .post(format!("{}/api/v1/keys", harness.base_url))
        .header("x-admin-token", "admin-secret")
        .json(&json!({
            "name": "admin-key",
            "allowed_models": ["admin-mock/*"],
            "budget": {"daily_cost_micros": 1000}
        }))
        .send()
        .await
        .expect("create admin key");
    assert_eq!(response.status(), 201);
    let key: Value = response.json().await.expect("key json");
    assert!(key["api_key"]
        .as_str()
        .expect("plaintext key")
        .starts_with("or_live_"));
    assert_eq!(key["key"]["budget"]["daily_cost_micros"], 1000);

    let response = client
        .get(format!("{}/api/v1/export", harness.base_url))
        .header("x-admin-token", "admin-secret")
        .send()
        .await
        .expect("export");
    assert_eq!(response.status(), 200);
    let bundle: Value = response.json().await.expect("export json");
    assert_eq!(bundle["providers"][0]["name"], "admin-mock");
    assert!(bundle["providers"][0]["credentials"][0]
        .get("secret")
        .is_none());

    let response = client
        .post(format!("{}/api/v1/import", harness.base_url))
        .header("x-admin-token", "admin-secret")
        .json(&bundle)
        .send()
        .await
        .expect("import");
    assert_eq!(response.status(), 200);

    let response = client
        .get(format!("{}/metrics", harness.base_url))
        .header("x-admin-token", "admin-secret")
        .send()
        .await
        .expect("metrics");
    assert_eq!(response.status(), 200);
    let content_type = header_value(&response, "content-type");
    assert!(content_type.contains("text/plain"));
    let metrics = response.text().await.expect("metrics text");
    assert!(metrics.contains("openresponsor_http_responses_total{status=\"2xx\"}"));
    assert!(metrics.contains("openresponsor_rate_limited_total{reason=\"rpm\"}"));

    let response = client
        .get(format!("{}/api/v1/audit", harness.base_url))
        .header("x-admin-token", "admin-secret")
        .send()
        .await
        .expect("audit");
    assert_eq!(response.status(), 200);
    let audit: Value = response.json().await.expect("audit json");
    assert!(audit["data"].as_array().expect("audit data").len() >= 3);

    let response = client
        .post(format!("{}/api/v1/maintenance/prune", harness.base_url))
        .header("x-admin-token", "admin-secret")
        .json(&json!({ "days": 30 }))
        .send()
        .await
        .expect("prune observability data");
    assert_eq!(response.status(), 200);
    let prune: Value = response.json().await.expect("prune json");
    assert_eq!(prune["days"], 30);
    assert!(prune.get("request_logs_deleted").is_some());
    assert!(prune.get("usage_records_deleted").is_some());

    harness.shutdown().await;
}

#[test]
fn release_artifacts_and_upgrade_docs_are_self_consistent() {
    let cargo_toml = include_str!("../../../Cargo.toml");
    let readme = include_str!("../../../README.md");
    let changelog = include_str!("../../../CHANGELOG.md");
    let deployment = include_str!("../../../docs/deployment.md");
    let dockerfile = include_str!("../../../Dockerfile");
    let dockerignore = include_str!("../../../.dockerignore");
    let config_example = include_str!("../../../config.example.toml");
    let migration_init = include_str!("../../openresponsor-store/migrations/0001_init.sql");
    let migration_routing = include_str!("../../openresponsor-store/migrations/0002_routing.sql");
    let migration_responses =
        include_str!("../../openresponsor-store/migrations/0003_responses.sql");
    let migration_policies =
        include_str!("../../openresponsor-store/migrations/0004_routing_policies.sql");
    let app_js = include_str!("../web/app.js");
    let index_html = include_str!("../web/index.html");

    assert!(cargo_toml.contains(&format!("version = \"{}\"", openresponsor_core::VERSION)));
    assert!(readme.contains(&format!("当前版本：`{}`", openresponsor_core::VERSION)));
    assert!(readme.contains("openresponsor about"));
    assert!(readme.contains("openresponsor --data-dir ./data upgrade-check"));
    assert!(changelog.contains(&format!(
        "## [{}] - 2027-01-03",
        openresponsor_core::VERSION
    )));
    assert!(deployment.contains("openresponsor --data-dir <data-dir> upgrade-check"));
    assert!(deployment.contains("control-plane.json"));
    assert!(deployment.contains("docker buildx build --platform"));
    assert!(dockerfile.contains("COPY Cargo.toml Cargo.lock ./"));
    assert!(dockerfile.contains("COPY crates ./crates"));
    assert!(dockerfile.contains("VOLUME [\"/var/lib/openresponsor\"]"));
    assert!(dockerfile.contains("USER openresponsor:openresponsor"));
    assert!(dockerfile.contains("ENV OPENRESPONSOR_DATA_DIR=/var/lib/openresponsor"));
    assert!(dockerfile.contains("HEALTHCHECK"));
    assert!(dockerignore.contains("target"));
    assert!(dockerignore.contains("data"));
    assert!(config_example.contains("[web]"));
    assert!(migration_init.contains("CREATE TABLE IF NOT EXISTS providers"));
    assert!(migration_routing.contains("CREATE TABLE IF NOT EXISTS virtual_models"));
    assert!(migration_responses.contains("CREATE TABLE IF NOT EXISTS response_states"));
    assert!(migration_policies.contains("ADD COLUMN constraints_json"));
    assert!(index_html.contains("id=\"configuration-info\""));
    assert!(app_js.contains("status.version"));
    assert!(app_js.contains("schema.compatible"));
    assert!(app_js.contains("min_context_window"));
    assert!(app_js.contains("provider_allow"));
    assert!(app_js.contains("provider_deny"));
}
