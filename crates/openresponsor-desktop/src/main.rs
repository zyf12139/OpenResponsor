use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use clap::Parser;
use eframe::egui;
use serde_json::{json, Value};

#[derive(Debug, Clone, Parser)]
#[command(
    name = "openresponsor-desktop",
    version = openresponsor_core::VERSION,
    about = "Unified desktop control window for a local OpenResponsor gateway"
)]
struct Cli {
    /// Initial data directory for local server operations.
    #[arg(long, value_name = "DIR")]
    data_dir: Option<PathBuf>,
    /// Initial server address without a scheme.
    #[arg(long, default_value = "127.0.0.1")]
    host: String,
    /// Initial server port.
    #[arg(long, default_value_t = 8787)]
    port: u16,
    /// Path to the OpenResponsor server binary. Defaults to a sibling binary or PATH lookup.
    #[arg(long, env = "OPENRESPONSOR_SERVER_BIN", value_name = "FILE")]
    server_bin: Option<PathBuf>,
}

#[derive(Debug, Clone)]
struct ServiceSnapshot {
    health: String,
    admin_status: String,
    details: String,
    health_ok: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MainView {
    Management,
    Playground,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ManagementTab {
    Dashboard,
    Providers,
    Models,
    Routes,
    Keys,
    Usage,
    Settings,
}

impl ManagementTab {
    const ALL: [Self; 7] = [
        Self::Dashboard,
        Self::Providers,
        Self::Models,
        Self::Routes,
        Self::Keys,
        Self::Usage,
        Self::Settings,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Dashboard => "Dashboard",
            Self::Providers => "Providers",
            Self::Models => "Models",
            Self::Routes => "Virtual models",
            Self::Keys => "API keys",
            Self::Usage => "Usage & logs",
            Self::Settings => "Settings",
        }
    }
}

#[derive(Debug, Clone)]
struct ManagementState {
    overview: Option<Value>,
    providers: Option<Value>,
    models: Option<Value>,
    virtual_models: Option<Value>,
    keys: Option<Value>,
    usage: Option<Value>,
    logs: Option<Value>,
    status: Option<Value>,
    provider_name: String,
    provider_kind: String,
    provider_base_url: String,
    provider_secret: String,
    key_name: String,
    virtual_name: String,
    virtual_strategy: String,
    last_created_key: String,
}

impl Default for ManagementState {
    fn default() -> Self {
        Self {
            overview: None,
            providers: None,
            models: None,
            virtual_models: None,
            keys: None,
            usage: None,
            logs: None,
            status: None,
            provider_name: String::new(),
            provider_kind: "openai_compatible".to_string(),
            provider_base_url: "https://api.openai.com/v1".to_string(),
            provider_secret: String::new(),
            key_name: "desktop-client".to_string(),
            virtual_name: "default".to_string(),
            virtual_strategy: "failover".to_string(),
            last_created_key: String::new(),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct PlaygroundState {
    api_key: String,
    model: String,
    system: String,
    prompt: String,
    protocol: PlaygroundProtocol,
    models: Option<Value>,
    response: Option<Value>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum PlaygroundProtocol {
    #[default]
    Chat,
    Responses,
}

impl PlaygroundProtocol {
    fn label(self) -> &'static str {
        match self {
            Self::Chat => "OpenAI Chat Completions",
            Self::Responses => "OpenAI Responses",
        }
    }
}

#[derive(Debug, Clone)]
enum ApiOperation {
    LoadOverview,
    LoadProviders,
    LoadModels,
    LoadVirtualModels,
    LoadKeys,
    LoadUsage,
    LoadLogs,
    LoadStatus,
    ProviderAction(String),
    ModelAction(String),
    KeyAction(String),
    CreateProvider,
    CreateVirtualModel,
    CreateKey,
    PlaygroundModels,
    PlaygroundRequest,
}

#[derive(Debug)]
struct ApiResult {
    operation: ApiOperation,
    value: Value,
}

#[derive(Debug, Clone, Copy)]
enum ApiAuth {
    Admin,
    Client,
}

struct DesktopApp {
    data_dir: String,
    host: String,
    port: String,
    admin_token: String,
    server_bin: String,
    child: Option<Child>,
    status_rx: Option<Receiver<Result<ServiceSnapshot, String>>>,
    snapshot: Option<ServiceSnapshot>,
    busy: bool,
    api_busy: bool,
    api_rx: Option<Receiver<Result<ApiResult, String>>>,
    main_view: MainView,
    management_tab: ManagementTab,
    management: ManagementState,
    playground: PlaygroundState,
    message: String,
}

impl DesktopApp {
    fn new(cli: Cli) -> Self {
        Self {
            data_dir: cli
                .data_dir
                .unwrap_or_else(default_data_dir)
                .to_string_lossy()
                .into_owned(),
            host: cli.host,
            port: cli.port.to_string(),
            admin_token: String::new(),
            server_bin: cli
                .server_bin
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default(),
            child: None,
            status_rx: None,
            snapshot: None,
            busy: false,
            api_busy: false,
            api_rx: None,
            main_view: MainView::Management,
            management_tab: ManagementTab::Dashboard,
            management: ManagementState::default(),
            playground: PlaygroundState::default(),
            message: "Enter a data directory and connect to a gateway.".to_string(),
        }
    }

    fn service_url(&self) -> Result<String> {
        let host = validate_host(&self.host)?;
        let port = parse_port(&self.port)?;
        let host = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]")
        } else {
            host.to_string()
        };
        Ok(format!("http://{host}:{port}"))
    }

    fn listen_address(&self) -> Result<String> {
        let host = validate_host(&self.host)?;
        let port = parse_port(&self.port)?;
        let host = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]")
        } else {
            host.to_string()
        };
        Ok(format!("{host}:{port}"))
    }

    fn server_binary(&self) -> PathBuf {
        if !self.server_bin.trim().is_empty() {
            return PathBuf::from(self.server_bin.trim());
        }
        default_server_binary()
    }

    fn initialize_data_dir(&mut self) {
        let data_dir = self.data_dir.trim().to_string();
        if data_dir.is_empty() {
            self.message = "Data directory is required.".to_string();
            return;
        }
        let command = self.server_binary();
        let result = (|| -> Result<()> {
            let output = Command::new(command)
                .args(["--data-dir", &data_dir, "--json", "init"])
                .stdin(Stdio::null())
                .output()
                .context("failed to launch the OpenResponsor server binary")?;
            if !output.status.success() {
                bail!("initialization failed with {}", output.status);
            }
            let value: Value = serde_json::from_slice(&output.stdout)
                .context("server returned invalid init JSON")?;
            if let Some(token) = value.get("admin_token").and_then(Value::as_str) {
                self.admin_token = token.to_string();
                self.message = "Data directory initialized; the new admin token is held in memory."
                    .to_string();
            } else {
                self.message = "Data directory already had an admin token.".to_string();
            }
            Ok(())
        })();
        if let Err(error) = result {
            self.message = error.to_string();
        }
    }

    fn start_server(&mut self) {
        if self.child.is_some() {
            self.message = "The local server is already running from this window.".to_string();
            return;
        }
        let data_dir = self.data_dir.trim();
        if data_dir.is_empty() {
            self.message = "Data directory is required.".to_string();
            return;
        }
        let listen = match self.listen_address() {
            Ok(value) => value,
            Err(error) => {
                self.message = error.to_string();
                return;
            }
        };
        let command = self.server_binary();
        let result = Command::new(&command)
            .args(["--data-dir", data_dir, "serve"])
            .env("OPENRESPONSOR_LISTEN", listen)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        match result {
            Ok(child) => {
                self.child = Some(child);
                self.message = format!("Started local server from {}.", command.display());
            }
            Err(error) => {
                self.message = format!("Could not start {}: {error}", command.display());
            }
        }
    }

    fn stop_server(&mut self) {
        let Some(mut child) = self.child.take() else {
            self.message = "No local server was started by this window.".to_string();
            return;
        };
        let _ = child.kill();
        let _ = child.wait();
        self.message = "Stopped the local server.".to_string();
    }

    fn refresh_status(&mut self) {
        if self.busy {
            return;
        }
        let base_url = match self.service_url() {
            Ok(value) => value,
            Err(error) => {
                self.message = error.to_string();
                return;
            }
        };
        let token = self.admin_token.clone();
        let (tx, rx) = mpsc::channel();
        self.status_rx = Some(rx);
        self.busy = true;
        thread::spawn(move || {
            let result = (|| -> Result<ServiceSnapshot> {
                let runtime = tokio::runtime::Runtime::new()
                    .context("failed to create the status-check runtime")?;
                runtime.block_on(async move { fetch_status(&base_url, &token).await })
            })()
            .map_err(|error| error.to_string());
            let _ = tx.send(result);
        });
    }

    fn launch_admin_get(&mut self, operation: ApiOperation, path: &str) {
        self.launch_api(operation, "GET", path, None, ApiAuth::Admin);
    }

    fn launch_admin_action(
        &mut self,
        operation: ApiOperation,
        method: &str,
        path: String,
        body: Option<Value>,
    ) {
        self.launch_api(operation, method, &path, body, ApiAuth::Admin);
    }

    fn launch_client_get(&mut self, operation: ApiOperation, path: &str) {
        self.launch_api(operation, "GET", path, None, ApiAuth::Client);
    }

    fn launch_api(
        &mut self,
        operation: ApiOperation,
        method: &str,
        path: &str,
        body: Option<Value>,
        auth: ApiAuth,
    ) {
        if self.api_busy {
            return;
        }
        if matches!(auth, ApiAuth::Admin) && self.admin_token.trim().is_empty() {
            self.message = "Admin token is required for Management.".to_string();
            return;
        }
        if matches!(auth, ApiAuth::Client) && self.playground.api_key.trim().is_empty() {
            self.message = "Client API key is required for Playground requests.".to_string();
            return;
        }
        let base_url = match self.service_url() {
            Ok(value) => value,
            Err(error) => {
                self.message = error.to_string();
                return;
            }
        };
        let token = match auth {
            ApiAuth::Admin => self.admin_token.clone(),
            ApiAuth::Client => self.playground.api_key.clone(),
        };
        let method = method.to_string();
        let path = path.to_string();
        let (tx, rx) = mpsc::channel();
        self.api_rx = Some(rx);
        self.api_busy = true;
        thread::spawn(move || {
            let result = (|| -> Result<ApiResult> {
                let runtime = tokio::runtime::Runtime::new()
                    .context("failed to create the API request runtime")?;
                let value = runtime.block_on(async move {
                    fetch_json(&base_url, &method, &path, body, &token, auth).await
                })?;
                Ok(ApiResult { operation, value })
            })()
            .map_err(|error| error.to_string());
            let _ = tx.send(result);
        });
    }

    fn poll_status(&mut self) {
        let Some(receiver) = self.status_rx.as_ref() else {
            return;
        };
        match receiver.try_recv() {
            Ok(result) => {
                self.busy = false;
                self.status_rx = None;
                match result {
                    Ok(snapshot) => {
                        self.message = snapshot.details.clone();
                        self.snapshot = Some(snapshot);
                    }
                    Err(error) => self.message = error,
                }
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.busy = false;
                self.status_rx = None;
                self.message = "Status check stopped unexpectedly.".to_string();
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }

    fn poll_api(&mut self) {
        let Some(receiver) = self.api_rx.as_ref() else {
            return;
        };
        match receiver.try_recv() {
            Ok(result) => {
                self.api_busy = false;
                self.api_rx = None;
                match result {
                    Ok(result) => self.apply_api_result(result),
                    Err(error) => self.message = error,
                }
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.api_busy = false;
                self.api_rx = None;
                self.message = "API request stopped unexpectedly.".to_string();
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }

    fn apply_api_result(&mut self, result: ApiResult) {
        match result.operation {
            ApiOperation::LoadOverview => self.management.overview = Some(result.value),
            ApiOperation::LoadProviders => self.management.providers = Some(result.value),
            ApiOperation::LoadModels => self.management.models = Some(result.value),
            ApiOperation::LoadVirtualModels => self.management.virtual_models = Some(result.value),
            ApiOperation::LoadKeys => self.management.keys = Some(result.value),
            ApiOperation::LoadUsage => self.management.usage = Some(result.value),
            ApiOperation::LoadLogs => self.management.logs = Some(result.value),
            ApiOperation::LoadStatus => self.management.status = Some(result.value),
            ApiOperation::ProviderAction(action) => {
                self.message = format!("Provider action completed: {action}.");
                self.management.providers = None;
            }
            ApiOperation::ModelAction(action) => {
                self.message = format!("Model action completed: {action}.");
                self.management.models = None;
            }
            ApiOperation::KeyAction(action) => {
                self.message = format!("API key action completed: {action}.");
                self.management.keys = None;
            }
            ApiOperation::CreateProvider => {
                self.message = "Provider created.".to_string();
                self.management.providers = None;
            }
            ApiOperation::CreateVirtualModel => {
                self.message = "Virtual model created.".to_string();
                self.management.virtual_models = None;
            }
            ApiOperation::CreateKey => {
                self.management.last_created_key = result
                    .value
                    .get("api_key")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                self.message =
                    "API key created. Copy the plaintext now; it is not stored by this desktop."
                        .to_string();
                self.management.keys = None;
            }
            ApiOperation::PlaygroundModels => self.playground.models = Some(result.value),
            ApiOperation::PlaygroundRequest => {
                self.playground.response = Some(result.value);
                self.message = "Playground request completed.".to_string();
            }
        }
    }

    fn draw_connection_panel(&mut self, ui: &mut egui::Ui) {
        ui.heading("Connection");
        egui::Grid::new("connection-grid")
            .num_columns(2)
            .spacing([12.0, 8.0])
            .show(ui, |ui| {
                ui.label("Data directory");
                ui.text_edit_singleline(&mut self.data_dir);
                ui.end_row();

                ui.label("Server address");
                ui.text_edit_singleline(&mut self.host);
                ui.end_row();

                ui.label("Port");
                ui.text_edit_singleline(&mut self.port);
                ui.end_row();

                ui.label("Admin token");
                ui.add(egui::TextEdit::singleline(&mut self.admin_token).password(true));
                ui.end_row();

                ui.label("Server binary");
                ui.text_edit_singleline(&mut self.server_bin);
                ui.end_row();
            });
        ui.small("The admin token is kept in memory only and is never written to logs or disk.");
        ui.horizontal(|ui| {
            if ui.button("Initialize data dir").clicked() {
                self.initialize_data_dir();
            }
            if ui.button("Start local serve").clicked() {
                self.start_server();
            }
            if ui.button("Stop local serve").clicked() {
                self.stop_server();
            }
            if ui
                .add_enabled(!self.busy, egui::Button::new("Refresh health/status"))
                .clicked()
            {
                self.refresh_status();
            }
            if ui.button("Open Web UI in browser").clicked() {
                self.open_url("/");
            }
        });
    }

    fn draw_management(&mut self, ui: &mut egui::Ui) {
        ui.heading("Management");
        ui.label("Use the embedded Admin API directly from this window.");
        ui.horizontal_wrapped(|ui| {
            for tab in ManagementTab::ALL {
                if ui
                    .selectable_label(self.management_tab == tab, tab.label())
                    .clicked()
                {
                    self.management_tab = tab;
                }
            }
        });
        ui.separator();
        match self.management_tab {
            ManagementTab::Dashboard => self.draw_dashboard(ui),
            ManagementTab::Providers => self.draw_providers(ui),
            ManagementTab::Models => self.draw_models(ui),
            ManagementTab::Routes => self.draw_routes(ui),
            ManagementTab::Keys => self.draw_keys(ui),
            ManagementTab::Usage => self.draw_usage(ui),
            ManagementTab::Settings => self.draw_settings(ui),
        }
    }

    fn draw_dashboard(&mut self, ui: &mut egui::Ui) {
        if ui
            .add_enabled(!self.api_busy, egui::Button::new("Refresh overview"))
            .clicked()
        {
            self.launch_admin_get(ApiOperation::LoadOverview, "/api/v1/overview");
        }
        let Some(value) = self.management.overview.as_ref() else {
            ui.label("Connect an admin token and refresh overview.");
            return;
        };
        let counts = value.get("counts").and_then(Value::as_object);
        egui::Grid::new("overview-grid")
            .num_columns(4)
            .spacing([20.0, 8.0])
            .show(ui, |ui| {
                for key in ["providers", "models", "virtual_models", "api_keys"] {
                    ui.label(key.replace('_', " "));
                }
                ui.end_row();
                for key in ["providers", "models", "virtual_models", "api_keys"] {
                    ui.heading(
                        counts
                            .and_then(|items| items.get(key))
                            .map(format_value)
                            .unwrap_or_else(|| "0".to_string()),
                    );
                }
                ui.end_row();
            });
        render_json(
            ui,
            "Usage summary",
            value.get("usage").unwrap_or(&Value::Null),
        );
    }

    fn draw_providers(&mut self, ui: &mut egui::Ui) {
        ui.collapsing("Create provider", |ui| {
            egui::Grid::new("provider-create-grid")
                .num_columns(2)
                .show(ui, |ui| {
                    ui.label("Name");
                    ui.text_edit_singleline(&mut self.management.provider_name);
                    ui.end_row();
                    ui.label("Kind");
                    egui::ComboBox::from_id_salt("provider-kind")
                        .selected_text(&self.management.provider_kind)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut self.management.provider_kind,
                                "openai_compatible".to_string(),
                                "openai_compatible",
                            );
                            ui.selectable_value(
                                &mut self.management.provider_kind,
                                "azure_openai".to_string(),
                                "azure_openai",
                            );
                            ui.selectable_value(
                                &mut self.management.provider_kind,
                                "anthropic".to_string(),
                                "anthropic",
                            );
                        });
                    ui.end_row();
                    ui.label("Base URL");
                    ui.text_edit_singleline(&mut self.management.provider_base_url);
                    ui.end_row();
                    ui.label("Credential (optional)");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.management.provider_secret)
                            .password(true),
                    );
                    ui.end_row();
                });
            if ui.button("Create provider").clicked() {
                let name = self.management.provider_name.trim().to_string();
                let base_url = self.management.provider_base_url.trim().to_string();
                if name.is_empty() || base_url.is_empty() {
                    self.message = "Provider name and base URL are required.".to_string();
                } else {
                    let mut body = json!({
                        "name": name,
                        "kind": self.management.provider_kind,
                        "base_url": base_url,
                    });
                    if !self.management.provider_secret.is_empty() {
                        body["credential"] = json!({
                            "label": "default",
                            "secret": self.management.provider_secret,
                            "priority": 1,
                        });
                    }
                    self.launch_admin_action(
                        ApiOperation::CreateProvider,
                        "POST",
                        "/api/v1/providers".to_string(),
                        Some(body),
                    );
                    self.management.provider_secret.clear();
                }
            }
        });
        ui.separator();
        if ui
            .add_enabled(!self.api_busy, egui::Button::new("Refresh providers"))
            .clicked()
        {
            self.launch_admin_get(ApiOperation::LoadProviders, "/api/v1/providers");
        }
        let Some(value) = self.management.providers.as_ref() else {
            ui.label("No provider data loaded.");
            return;
        };
        let rows = data_array(value).to_vec();
        egui::ScrollArea::vertical().show(ui, |ui| {
            for provider in &rows {
                let name = string_field(provider, "name");
                let enabled = bool_field(provider, "enabled");
                ui.group(|ui| {
                    ui.horizontal(|ui| {
                        ui.strong(if name.is_empty() {
                            "Unnamed provider"
                        } else {
                            &name
                        });
                        ui.label(format!(
                            "{} · {}",
                            string_field(provider, "kind"),
                            if enabled { "enabled" } else { "disabled" }
                        ));
                        if ui
                            .button(if enabled { "Disable" } else { "Enable" })
                            .clicked()
                        {
                            self.launch_admin_action(
                                ApiOperation::ProviderAction(name.clone()),
                                "PATCH",
                                format!("/api/v1/providers/{}", encode_path(&name)),
                                Some(json!({ "enabled": !enabled })),
                            );
                        }
                        if ui.button("Test").clicked() {
                            self.launch_admin_action(
                                ApiOperation::ProviderAction(format!("{name} test")),
                                "POST",
                                format!("/api/v1/providers/{}/test", encode_path(&name)),
                                None,
                            );
                        }
                        if ui.button("Sync").clicked() {
                            self.launch_admin_action(
                                ApiOperation::ProviderAction(format!("{name} sync")),
                                "POST",
                                format!("/api/v1/providers/{}/sync", encode_path(&name)),
                                None,
                            );
                        }
                    });
                    ui.label(format!("Base URL: {}", string_field(provider, "base_url")));
                    render_json(
                        ui,
                        "Credentials (redacted metadata)",
                        provider.get("credentials").unwrap_or(&Value::Null),
                    );
                });
            }
        });
    }

    fn draw_models(&mut self, ui: &mut egui::Ui) {
        if ui
            .add_enabled(!self.api_busy, egui::Button::new("Refresh models"))
            .clicked()
        {
            self.launch_admin_get(ApiOperation::LoadModels, "/api/v1/models");
        }
        let Some(value) = self.management.models.as_ref() else {
            ui.label("No model data loaded.");
            return;
        };
        let rows = data_array(value).to_vec();
        egui::ScrollArea::vertical().show(ui, |ui| {
            for model in &rows {
                let id = string_field(model, "id");
                let enabled = bool_field(model, "enabled");
                ui.group(|ui| {
                    ui.horizontal(|ui| {
                        ui.strong(&id);
                        ui.label(if enabled { "enabled" } else { "disabled" });
                        if ui
                            .button(if enabled { "Disable" } else { "Enable" })
                            .clicked()
                        {
                            self.launch_admin_action(
                                ApiOperation::ModelAction(id.clone()),
                                "PATCH",
                                format!("/api/v1/models/{}", encode_path(&id)),
                                Some(json!({ "enabled": !enabled })),
                            );
                        }
                    });
                    ui.label(format!(
                        "{} · context {} · source {}",
                        string_field(model, "display_name"),
                        format_optional(model.get("context_window")),
                        string_field(model, "source")
                    ));
                    render_json(
                        ui,
                        "Capabilities",
                        model.get("capabilities").unwrap_or(&Value::Null),
                    );
                });
            }
        });
    }

    fn draw_routes(&mut self, ui: &mut egui::Ui) {
        ui.collapsing("Create virtual model", |ui| {
            egui::Grid::new("virtual-create-grid")
                .num_columns(2)
                .show(ui, |ui| {
                    ui.label("Name");
                    ui.text_edit_singleline(&mut self.management.virtual_name);
                    ui.end_row();
                    ui.label("Strategy");
                    egui::ComboBox::from_id_salt("virtual-strategy")
                        .selected_text(&self.management.virtual_strategy)
                        .show_ui(ui, |ui| {
                            for strategy in ["failover", "weighted", "round_robin"] {
                                ui.selectable_value(
                                    &mut self.management.virtual_strategy,
                                    strategy.to_string(),
                                    strategy,
                                );
                            }
                        });
                    ui.end_row();
                });
            if ui.button("Create virtual model").clicked() {
                let name = self.management.virtual_name.trim().to_string();
                if name.is_empty() {
                    self.message = "Virtual model name is required.".to_string();
                } else {
                    self.launch_admin_action(
                        ApiOperation::CreateVirtualModel,
                        "POST",
                        "/api/v1/virtual-models".to_string(),
                        Some(json!({
                            "name": name,
                            "strategy": self.management.virtual_strategy,
                        })),
                    );
                }
            }
        });
        ui.separator();
        if ui
            .add_enabled(!self.api_busy, egui::Button::new("Refresh virtual models"))
            .clicked()
        {
            self.launch_admin_get(ApiOperation::LoadVirtualModels, "/api/v1/virtual-models");
        }
        let Some(value) = self.management.virtual_models.as_ref() else {
            ui.label("No virtual model data loaded.");
            return;
        };
        egui::ScrollArea::vertical().show(ui, |ui| {
            for model in data_array(value) {
                ui.group(|ui| {
                    ui.strong(string_field(model, "id"));
                    ui.label(format!(
                        "{} · {}",
                        string_field(model, "strategy"),
                        if bool_field(model, "enabled") {
                            "enabled"
                        } else {
                            "disabled"
                        }
                    ));
                    render_json(
                        ui,
                        "Route targets and conditions",
                        model.get("targets").unwrap_or(&Value::Null),
                    );
                });
            }
        });
    }

    fn draw_keys(&mut self, ui: &mut egui::Ui) {
        ui.collapsing("Create API key", |ui| {
            ui.horizontal(|ui| {
                ui.label("Name");
                ui.text_edit_singleline(&mut self.management.key_name);
                if ui.button("Create key").clicked() {
                    let name = self.management.key_name.trim().to_string();
                    if name.is_empty() {
                        self.message = "API key name is required.".to_string();
                    } else {
                        self.launch_admin_action(
                            ApiOperation::CreateKey,
                            "POST",
                            "/api/v1/keys".to_string(),
                            Some(json!({ "name": name })),
                        );
                    }
                }
            });
            if !self.management.last_created_key.is_empty() {
                ui.colored_label(
                    egui::Color32::YELLOW,
                    "Copy this key now; the plaintext is shown only in this process.",
                );
                ui.monospace(&self.management.last_created_key);
            }
        });
        ui.separator();
        if ui
            .add_enabled(!self.api_busy, egui::Button::new("Refresh API keys"))
            .clicked()
        {
            self.launch_admin_get(ApiOperation::LoadKeys, "/api/v1/keys");
        }
        let Some(value) = self.management.keys.as_ref() else {
            ui.label("No API key data loaded.");
            return;
        };
        let rows = data_array(value).to_vec();
        egui::ScrollArea::vertical().show(ui, |ui| {
            for key in &rows {
                let id = string_field(key, "id");
                let enabled = bool_field(key, "enabled");
                ui.group(|ui| {
                    ui.horizontal(|ui| {
                        ui.strong(string_field(key, "name"));
                        ui.label(string_field(key, "key_prefix"));
                        ui.label(if enabled { "active" } else { "revoked" });
                        if enabled && ui.button("Revoke").clicked() {
                            self.launch_admin_action(
                                ApiOperation::KeyAction(format!("{id} revoke")),
                                "POST",
                                format!("/api/v1/keys/{}/revoke", encode_path(&id)),
                                None,
                            );
                        }
                    });
                    render_json(ui, "Limits and scopes", key);
                });
            }
        });
    }

    fn draw_usage(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if ui
                .add_enabled(!self.api_busy, egui::Button::new("Refresh usage"))
                .clicked()
            {
                self.launch_admin_get(ApiOperation::LoadUsage, "/api/v1/usage");
            }
            if ui
                .add_enabled(!self.api_busy, egui::Button::new("Refresh logs"))
                .clicked()
            {
                self.launch_admin_get(ApiOperation::LoadLogs, "/api/v1/logs?limit=50");
            }
        });
        if let Some(value) = self.management.usage.as_ref() {
            render_json(ui, "Usage", value);
        } else {
            ui.label("No usage data loaded.");
        }
        if let Some(value) = self.management.logs.as_ref() {
            render_json(ui, "Recent request logs", value);
        }
    }

    fn draw_settings(&mut self, ui: &mut egui::Ui) {
        if ui
            .add_enabled(!self.api_busy, egui::Button::new("Refresh gateway status"))
            .clicked()
        {
            self.launch_admin_get(ApiOperation::LoadStatus, "/api/v1/status");
        }
        if let Some(value) = self.management.status.as_ref() {
            render_json(ui, "Gateway configuration and runtime", value);
        } else {
            ui.label("No gateway status loaded.");
        }
    }

    fn draw_playground(&mut self, ui: &mut egui::Ui) {
        ui.heading("Playground");
        ui.label("Send a basic client request through the gateway. The client key is kept in memory only.");
        egui::Grid::new("playground-grid")
            .num_columns(2)
            .spacing([12.0, 8.0])
            .show(ui, |ui| {
                ui.label("Client API key");
                ui.add(egui::TextEdit::singleline(&mut self.playground.api_key).password(true));
                ui.end_row();

                ui.label("Protocol");
                egui::ComboBox::from_id_salt("playground-protocol")
                    .selected_text(self.playground.protocol.label())
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut self.playground.protocol,
                            PlaygroundProtocol::Chat,
                            PlaygroundProtocol::Chat.label(),
                        );
                        ui.selectable_value(
                            &mut self.playground.protocol,
                            PlaygroundProtocol::Responses,
                            PlaygroundProtocol::Responses.label(),
                        );
                    });
                ui.end_row();

                ui.label("Model");
                ui.text_edit_singleline(&mut self.playground.model);
                ui.end_row();

                ui.label("System / instructions");
                ui.text_edit_multiline(&mut self.playground.system);
                ui.end_row();

                ui.label("Prompt");
                ui.text_edit_multiline(&mut self.playground.prompt);
                ui.end_row();
            });
        ui.horizontal(|ui| {
            if ui
                .add_enabled(
                    !self.api_busy && !self.playground.api_key.trim().is_empty(),
                    egui::Button::new("Load client models"),
                )
                .clicked()
            {
                self.launch_client_get(ApiOperation::PlaygroundModels, "/v1/models");
            }
            if ui
                .add_enabled(
                    !self.api_busy
                        && !self.playground.api_key.trim().is_empty()
                        && !self.playground.model.trim().is_empty()
                        && !self.playground.prompt.trim().is_empty(),
                    egui::Button::new("Send request"),
                )
                .clicked()
            {
                let body = match self.playground.protocol {
                    PlaygroundProtocol::Chat => {
                        let mut messages = Vec::new();
                        if !self.playground.system.trim().is_empty() {
                            messages
                                .push(json!({"role": "system", "content": self.playground.system}));
                        }
                        messages.push(json!({"role": "user", "content": self.playground.prompt}));
                        json!({"model": self.playground.model.trim(), "messages": messages})
                    }
                    PlaygroundProtocol::Responses => {
                        let mut body = json!({
                            "model": self.playground.model.trim(),
                            "input": self.playground.prompt,
                        });
                        if !self.playground.system.trim().is_empty() {
                            body["instructions"] = json!(self.playground.system);
                        }
                        body
                    }
                };
                let path = match self.playground.protocol {
                    PlaygroundProtocol::Chat => "/v1/chat/completions",
                    PlaygroundProtocol::Responses => "/v1/responses",
                };
                self.launch_api(
                    ApiOperation::PlaygroundRequest,
                    "POST",
                    path,
                    Some(body),
                    ApiAuth::Client,
                );
            }
        });
        if let Some(value) = self.playground.models.as_ref() {
            render_json(ui, "Client-visible models", value);
        }
        if let Some(value) = self.playground.response.as_ref() {
            render_json(ui, "Latest response", value);
        }
    }

    fn open_url(&mut self, suffix: &str) {
        let url = match self.service_url() {
            Ok(base) => format!("{base}{suffix}"),
            Err(error) => {
                self.message = error.to_string();
                return;
            }
        };
        match open_browser(&url) {
            Ok(()) => self.message = format!("Opened optional browser helper at {url}."),
            Err(error) => self.message = error.to_string(),
        }
    }
}

impl eframe::App for DesktopApp {
    fn update(&mut self, context: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_status();
        self.poll_api();
        context.request_repaint_after(Duration::from_millis(200));

        egui::TopBottomPanel::top("main-tabs").show(context, |ui| {
            ui.horizontal(|ui| {
                ui.heading("OpenResponsor Desktop");
                ui.separator();
                ui.selectable_value(&mut self.main_view, MainView::Management, "Management");
                ui.selectable_value(&mut self.main_view, MainView::Playground, "Playground");
                if self.api_busy {
                    ui.spinner();
                    ui.label("Request in progress...");
                }
            });
        });
        egui::SidePanel::left("connection-panel")
            .resizable(true)
            .default_width(330.0)
            .show(context, |ui| self.draw_connection_panel(ui));
        egui::CentralPanel::default().show(context, |ui| match self.main_view {
            MainView::Management => self.draw_management(ui),
            MainView::Playground => self.draw_playground(ui),
        });
        egui::TopBottomPanel::bottom("status-panel").show(context, |ui| {
            if let Some(snapshot) = &self.snapshot {
                ui.colored_label(
                    if snapshot.health_ok {
                        egui::Color32::GREEN
                    } else {
                        egui::Color32::RED
                    },
                    format!(
                        "Health: {} · Admin: {}",
                        snapshot.health, snapshot.admin_status
                    ),
                );
            }
            ui.label(&self.message);
        });
    }
}

impl Drop for DesktopApp {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

async fn fetch_status(base_url: &str, token: &str) -> Result<ServiceSnapshot> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .context("failed to create the HTTP client")?;
    let health_response = client
        .get(format!("{base_url}/healthz"))
        .send()
        .await
        .context("health request failed")?;
    let health_status = health_response.status();
    let health_ok = health_status.is_success();

    let admin_status = if token.trim().is_empty() {
        "not checked: enter an admin token".to_string()
    } else {
        let response = client
            .get(format!("{base_url}/api/v1/status"))
            .header("x-admin-token", token)
            .send()
            .await
            .context("admin status request failed")?;
        response.status().to_string()
    };

    Ok(ServiceSnapshot {
        health: health_status.to_string(),
        admin_status: admin_status.clone(),
        details: format!("Health {}; admin status {}.", health_status, admin_status),
        health_ok,
    })
}

async fn fetch_json(
    base_url: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
    token: &str,
    auth: ApiAuth,
) -> Result<Value> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .context("failed to create the HTTP client")?;
    let method = method
        .parse::<reqwest::Method>()
        .with_context(|| format!("invalid HTTP method {method}"))?;
    let mut request = client
        .request(method, format!("{base_url}{path}"))
        .header("Accept", "application/json");
    match auth {
        ApiAuth::Admin => {
            request = request.header("x-admin-token", token);
        }
        ApiAuth::Client => {
            request = request.bearer_auth(token);
        }
    }
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.context("gateway request failed")?;
    let status = response.status();
    let bytes = response
        .bytes()
        .await
        .context("failed to read gateway response")?;
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice::<Value>(&bytes).context("gateway returned a non-JSON response")?
    };
    if !status.is_success() {
        let detail = value
            .get("error")
            .and_then(|error| error.get("message"))
            .and_then(Value::as_str)
            .unwrap_or_else(|| {
                status
                    .canonical_reason()
                    .unwrap_or("gateway request failed")
            });
        bail!("gateway returned {}: {detail}", status.as_u16());
    }
    Ok(value)
}

fn data_array(value: &Value) -> &[Value] {
    value
        .get("data")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn string_field(value: &Value, field: &str) -> String {
    value
        .get(field)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn bool_field(value: &Value, field: &str) -> bool {
    value.get(field).and_then(Value::as_bool).unwrap_or(false)
}

fn format_value(value: &Value) -> String {
    match value {
        Value::Null => "—".to_string(),
        Value::String(value) => value.clone(),
        _ => value.to_string(),
    }
}

fn format_optional(value: Option<&Value>) -> String {
    value.map(format_value).unwrap_or_else(|| "—".to_string())
}

fn render_json(ui: &mut egui::Ui, title: &str, value: &Value) {
    ui.collapsing(title, |ui| {
        let text = serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
        egui::ScrollArea::vertical()
            .max_height(240.0)
            .show(ui, |ui| {
                ui.monospace(text);
            });
    });
}

fn parse_port(port: &str) -> Result<u16> {
    port.trim()
        .parse::<u16>()
        .ok()
        .filter(|value| *value != 0)
        .ok_or_else(|| anyhow!("port must be a number between 1 and 65535"))
}

fn default_data_dir() -> PathBuf {
    std::env::var_os("OPENRESPONSOR_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("data"))
}

fn default_server_binary() -> PathBuf {
    if let Ok(current) = std::env::current_exe() {
        if let Some(parent) = current.parent() {
            let candidate = parent.join(format!("openresponsor{}", std::env::consts::EXE_SUFFIX));
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    PathBuf::from(format!("openresponsor{}", std::env::consts::EXE_SUFFIX))
}

fn validate_host(host: &str) -> Result<&str> {
    let host = host.trim();
    if host.is_empty()
        || host.contains("://")
        || host.chars().any(|character| {
            character.is_control()
                || character.is_whitespace()
                || !matches!(character, 'a'..='z' | 'A'..='Z' | '0'..='9' | '.' | ':' | '[' | ']'
                    | '-')
        })
    {
        bail!("server address must be a host or IP address without a URL scheme");
    }
    Ok(host)
}

fn encode_path(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if matches!(
            byte,
            b'a'..=b'z'
                | b'A'..=b'Z'
                | b'0'..=b'9'
                | b'-'
                | b'_'
                | b'.'
                | b'~'
        ) {
            encoded.push(char::from(byte));
        } else {
            encoded.push('%');
            encoded.push(char::from(b"0123456789ABCDEF"[(byte >> 4) as usize]));
            encoded.push(char::from(b"0123456789ABCDEF"[(byte & 0x0F) as usize]));
        }
    }
    encoded
}

fn open_browser(url: &str) -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn()
            .context("failed to open the default browser")?;
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg(url)
            .spawn()
            .context("failed to open the default browser")?;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        Command::new("xdg-open")
            .arg(url)
            .spawn()
            .context("failed to open the default browser")?;
    }
    Ok(())
}

fn main() -> eframe::Result<()> {
    let cli = Cli::parse();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1280.0, 820.0])
            .with_min_inner_size([900.0, 620.0]),
        ..Default::default()
    };
    eframe::run_native(
        "OpenResponsor Desktop",
        options,
        Box::new(move |_context| Ok(Box::new(DesktopApp::new(cli)))),
    )
}

#[cfg(test)]
mod tests {
    use super::{default_server_binary, encode_path, validate_host};

    #[test]
    fn validates_local_and_ipv6_hosts() {
        assert_eq!(validate_host("127.0.0.1").expect("host"), "127.0.0.1");
        assert_eq!(validate_host("[::1]").expect("host"), "[::1]");
        assert!(validate_host("http://127.0.0.1").is_err());
        assert!(validate_host("127.0.0.1/path").is_err());
    }

    #[test]
    fn encodes_api_path_segments() {
        assert_eq!(encode_path("openai/gpt-4o"), "openai%2Fgpt-4o");
        assert_eq!(encode_path("a b"), "a%20b");
    }

    #[test]
    fn server_binary_has_expected_name() {
        assert!(default_server_binary()
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("openresponsor")));
    }
}
