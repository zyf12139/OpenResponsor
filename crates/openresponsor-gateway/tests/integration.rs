use std::sync::Arc;
use std::time::Duration;

use openresponsor_config::BootstrapConfig;
use openresponsor_core::{
    new_id, now, ApiKey, AuthType, Capabilities, Credential, Model, ModelSource, Pricing, Provider,
    ProviderKind, ProviderSettings,
};
use openresponsor_gateway::{serve, GatewayState};
use openresponsor_secrets::{generate_api_key, Vault};
use openresponsor_store::Store;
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
        let mock = MockUpstream::start().await.expect("mock upstream");
        let store = Store::in_memory().await.expect("store");
        let vault = Arc::new(Vault::generate());
        let state = GatewayState::new(BootstrapConfig::default(), store.clone(), vault.clone())
            .expect("gateway state");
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

    async fn create_key(&self, allowed_models: Option<Vec<&str>>) -> (String, ApiKey) {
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
            rpm_limit: None,
            tpm_limit: None,
            concurrency_limit: None,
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
