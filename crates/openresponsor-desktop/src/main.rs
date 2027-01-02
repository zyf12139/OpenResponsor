use std::collections::{BTreeMap, HashMap};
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
enum AppSection {
    Overview,
    Providers,
    Models,
    Routing,
    ApiKeys,
    Playground,
    Settings,
}

impl AppSection {
    const ALL: [Self; 7] = [
        Self::Overview,
        Self::Providers,
        Self::Models,
        Self::Routing,
        Self::ApiKeys,
        Self::Playground,
        Self::Settings,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Providers => "Providers",
            Self::Models => "Models",
            Self::Routing => "Routing",
            Self::ApiKeys => "API Keys",
            Self::Playground => "Playground",
            Self::Settings => "Settings",
        }
    }

    fn eyebrow(self) -> &'static str {
        match self {
            Self::Overview => "Workspace overview",
            Self::Providers => "Upstream workspace",
            Self::Models => "Model resources",
            Self::Routing => "Routing orchestration",
            Self::ApiKeys => "Client access",
            Self::Playground => "Request laboratory",
            Self::Settings => "Gateway configuration",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
enum InspectorSelection {
    #[default]
    None,
    NewProvider,
    NewVirtualModel,
    Provider(String),
    Model(String),
    VirtualModel(String),
    RouteTarget {
        virtual_model: String,
        target_id: String,
    },
}

#[derive(Debug, Clone)]
enum RouteDragPayload {
    Model(String),
}

#[derive(Debug, Clone)]
struct ManagementState {
    overview: Option<Value>,
    providers: Option<Value>,
    models: Option<Value>,
    virtual_models: Option<Value>,
    keys: Option<Value>,
    status: Option<Value>,
    provider_name: String,
    provider_kind: String,
    provider_base_url: String,
    provider_secret: String,
    provider_filter: String,
    provider_group_by_kind: bool,
    model_search: String,
    model_provider_filter: String,
    key_name: String,
    virtual_name: String,
    virtual_strategy: String,
    last_created_key: String,
    inspector: InspectorSelection,
    provider_edit_display: String,
    provider_edit_base_url: String,
    provider_edit_enabled: bool,
    virtual_edit_display: String,
    virtual_edit_description: String,
    virtual_edit_strategy: String,
    virtual_edit_enabled: bool,
    route_edit_priority: String,
    route_edit_weight: String,
    route_edit_enabled: bool,
    selected_virtual_model: String,
    routing_positions: HashMap<String, [f32; 2]>,
    routing_priority_drafts: HashMap<String, i32>,
    routing_validation: Vec<String>,
    routing_dirty: bool,
    provider_health: HashMap<String, String>,
}

impl Default for ManagementState {
    fn default() -> Self {
        Self {
            overview: None,
            providers: None,
            models: None,
            virtual_models: None,
            keys: None,
            status: None,
            provider_name: String::new(),
            provider_kind: "openai_compatible".to_string(),
            provider_base_url: "https://api.openai.com/v1".to_string(),
            provider_secret: String::new(),
            provider_filter: String::new(),
            provider_group_by_kind: false,
            model_search: String::new(),
            model_provider_filter: String::new(),
            key_name: "desktop-client".to_string(),
            virtual_name: "default".to_string(),
            virtual_strategy: "failover".to_string(),
            last_created_key: String::new(),
            inspector: InspectorSelection::None,
            provider_edit_display: String::new(),
            provider_edit_base_url: String::new(),
            provider_edit_enabled: true,
            virtual_edit_display: String::new(),
            virtual_edit_description: String::new(),
            virtual_edit_strategy: "failover".to_string(),
            virtual_edit_enabled: true,
            route_edit_priority: "1".to_string(),
            route_edit_weight: "1".to_string(),
            route_edit_enabled: true,
            selected_virtual_model: String::new(),
            routing_positions: HashMap::new(),
            routing_priority_drafts: HashMap::new(),
            routing_validation: Vec::new(),
            routing_dirty: false,
            provider_health: HashMap::new(),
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
    LoadStatus,
    ProviderAction { name: String, action: String },
    ModelAction(String),
    KeyAction(String),
    RoutingAction(String),
    SaveRoutingOrder(String),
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
    section: AppSection,
    sidebar_collapsed: bool,
    show_connection: bool,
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
            section: AppSection::Overview,
            sidebar_collapsed: false,
            show_connection: false,
            management: ManagementState::default(),
            playground: PlaygroundState::default(),
            message: "Connect to a gateway or start a local serve process.".to_string(),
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
            self.message = "Admin token is required for management operations.".to_string();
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
            ApiOperation::LoadVirtualModels => {
                self.management.virtual_models = Some(result.value);
                self.ensure_selected_virtual_model();
            }
            ApiOperation::LoadKeys => self.management.keys = Some(result.value),
            ApiOperation::LoadStatus => self.management.status = Some(result.value),
            ApiOperation::ProviderAction { name, action } => {
                if action == "test" {
                    let state = if result.value.get("ok").and_then(Value::as_bool) == Some(true) {
                        "Healthy"
                    } else {
                        "Error"
                    };
                    self.management
                        .provider_health
                        .insert(name.clone(), state.to_string());
                }
                self.management.providers = None;
                self.message = format!("Provider {name} {action} completed.");
            }
            ApiOperation::ModelAction(model) => {
                self.management.models = None;
                self.message = format!("Model action completed for {model}.");
            }
            ApiOperation::KeyAction(key) => {
                self.management.keys = None;
                self.message = format!("API key action completed for {key}.");
            }
            ApiOperation::RoutingAction(action) => {
                self.management.virtual_models = None;
                self.management.routing_dirty = false;
                self.message = format!("Routing {action} completed.");
            }
            ApiOperation::SaveRoutingOrder(name) => {
                self.management.virtual_models = None;
                self.management.routing_dirty = false;
                self.management.routing_priority_drafts.clear();
                self.message = format!("Routing order for {name} saved.");
            }
            ApiOperation::CreateProvider => {
                self.management.providers = None;
                self.message = "Provider created.".to_string();
            }
            ApiOperation::CreateVirtualModel => {
                self.management.virtual_models = None;
                self.management.inspector = InspectorSelection::None;
                self.message = "Virtual model created.".to_string();
            }
            ApiOperation::CreateKey => {
                self.management.last_created_key = result
                    .value
                    .get("api_key")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                self.management.keys = None;
                self.message =
                    "API key created. Copy the plaintext now; it is not stored by this desktop."
                        .to_string();
            }
            ApiOperation::PlaygroundModels => self.playground.models = Some(result.value),
            ApiOperation::PlaygroundRequest => {
                self.playground.response = Some(result.value);
                self.message = "Playground request completed.".to_string();
            }
        }
    }

    fn ensure_selected_virtual_model(&mut self) {
        let Some(value) = self.management.virtual_models.as_ref() else {
            return;
        };
        let rows = data_array(value);
        if rows.is_empty() {
            self.management.selected_virtual_model.clear();
            return;
        }
        if !rows
            .iter()
            .any(|item| string_field(item, "id") == self.management.selected_virtual_model)
        {
            self.management.selected_virtual_model = string_field(&rows[0], "id");
        }
    }

    fn select_provider(&mut self, name: String) {
        self.management.inspector = InspectorSelection::Provider(name.clone());
        self.management.provider_filter = name.clone();
        self.management.model_provider_filter = name.clone();
        if let Some(provider) = self.find_provider(&name) {
            self.management.provider_edit_display = string_field(&provider, "display_name");
            self.management.provider_edit_base_url = string_field(&provider, "base_url");
            self.management.provider_edit_enabled = bool_field(&provider, "enabled");
        }
    }

    fn select_model(&mut self, model_id: String) {
        self.management.inspector = InspectorSelection::Model(model_id);
    }

    fn select_virtual_model(&mut self, name: String) {
        self.management.selected_virtual_model = name.clone();
        self.management.inspector = InspectorSelection::VirtualModel(name.clone());
        if let Some(model) = self.find_virtual_model(&name) {
            self.management.virtual_edit_display = string_field(&model, "display_name");
            self.management.virtual_edit_description = string_field(&model, "description");
            self.management.virtual_edit_strategy =
                string_field_or(&model, "strategy", "failover").to_string();
            self.management.virtual_edit_enabled = bool_field(&model, "enabled");
        }
    }

    fn select_route_target(&mut self, virtual_model: String, target: &Value) {
        let target_id = string_field(target, "id");
        self.management.inspector = InspectorSelection::RouteTarget {
            virtual_model,
            target_id: target_id.clone(),
        };
        self.management.route_edit_priority = self
            .management
            .routing_priority_drafts
            .get(&target_id)
            .map_or_else(
                || string_field_or(target, "priority", "1").to_string(),
                ToString::to_string,
            );
        self.management.route_edit_weight = string_field_or(target, "weight", "1").to_string();
        self.management.route_edit_enabled = bool_field(target, "enabled");
    }

    fn find_provider(&self, name: &str) -> Option<Value> {
        self.management
            .providers
            .as_ref()
            .and_then(|value| {
                data_array(value)
                    .iter()
                    .find(|item| string_field(item, "name") == name)
            })
            .cloned()
    }

    fn find_model(&self, model_id: &str) -> Option<Value> {
        self.management
            .models
            .as_ref()
            .and_then(|value| {
                data_array(value)
                    .iter()
                    .find(|item| string_field(item, "id") == model_id)
            })
            .cloned()
    }

    fn find_virtual_model(&self, name: &str) -> Option<Value> {
        self.management
            .virtual_models
            .as_ref()
            .and_then(|value| {
                data_array(value)
                    .iter()
                    .find(|item| string_field(item, "id") == name)
            })
            .cloned()
    }

    fn provider_model_count(&self, provider: &str) -> usize {
        self.management.models.as_ref().map_or(0, |value| {
            data_array(value)
                .iter()
                .filter(|model| provider_name(&string_field(model, "id")) == provider)
                .count()
        })
    }

    fn provider_credential_count(provider: &Value) -> usize {
        provider
            .get("credentials")
            .and_then(Value::as_array)
            .map_or(0, Vec::len)
    }

    fn draw_sidebar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if ui
                .button(if self.sidebar_collapsed { "»" } else { "«" })
                .on_hover_text("Collapse navigation")
                .clicked()
            {
                self.sidebar_collapsed = !self.sidebar_collapsed;
            }
            if !self.sidebar_collapsed {
                ui.strong("Workspace");
            }
        });
        ui.separator();
        for section in AppSection::ALL {
            let label = if self.sidebar_collapsed {
                section.label().chars().next().unwrap_or('?').to_string()
            } else {
                section.label().to_string()
            };
            if ui
                .selectable_label(self.section == section, label)
                .on_hover_text(section.label())
                .clicked()
            {
                self.section = section;
                if section == AppSection::Routing {
                    self.management.inspector = InspectorSelection::None;
                }
            }
        }
        ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
            if !self.sidebar_collapsed {
                ui.small("Local first control plane");
                ui.small("OpenResponsor");
            }
        });
    }

    fn draw_topbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(
                    egui::RichText::new(self.section.eyebrow())
                        .small()
                        .color(egui::Color32::from_rgb(110, 120, 140)),
                );
                ui.heading(self.section.label());
            });
            ui.separator();
            let health_text = self
                .snapshot
                .as_ref()
                .map(|snapshot| format!("● {}", snapshot.health))
                .unwrap_or_else(|| "○ Offline".to_string());
            let health_color = self
                .snapshot
                .as_ref()
                .map_or(egui::Color32::GRAY, |snapshot| {
                    if snapshot.health_ok {
                        egui::Color32::from_rgb(35, 170, 110)
                    } else {
                        egui::Color32::from_rgb(220, 90, 90)
                    }
                });
            ui.colored_label(health_color, health_text);
            ui.label(format!(
                "{} · admin {}",
                if self.child.is_some() {
                    "Local serve running"
                } else {
                    "Connected service"
                },
                self.snapshot
                    .as_ref()
                    .map(|snapshot| snapshot.admin_status.as_str())
                    .unwrap_or("not checked")
            ));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Connection").clicked() {
                    self.show_connection = !self.show_connection;
                }
                if ui.button("Refresh status").clicked() {
                    self.refresh_status();
                }
                if self.child.is_some() {
                    if ui.button("Stop serve").clicked() {
                        self.stop_server();
                    }
                } else if ui.button("Start serve").clicked() {
                    self.start_server();
                }
            });
        });
    }

    fn draw_connection_panel(&mut self, ui: &mut egui::Ui) {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.strong("Connection workspace");
                ui.small("Credentials remain in memory");
            });
            egui::Grid::new("connection-grid")
                .num_columns(4)
                .spacing([10.0, 6.0])
                .show(ui, |ui| {
                    ui.label("Data directory");
                    ui.text_edit_singleline(&mut self.data_dir);
                    ui.label("Server");
                    ui.text_edit_singleline(&mut self.server_bin);
                    ui.end_row();
                    ui.label("Address");
                    ui.text_edit_singleline(&mut self.host);
                    ui.label("Port");
                    ui.text_edit_singleline(&mut self.port);
                    ui.end_row();
                    ui.label("Admin token");
                    ui.add_sized(
                        [260.0, 22.0],
                        egui::TextEdit::singleline(&mut self.admin_token).password(true),
                    );
                    ui.label("Gateway");
                    ui.monospace(self.service_url().unwrap_or_else(|_| "invalid".to_string()));
                    ui.end_row();
                });
            ui.horizontal(|ui| {
                if ui.button("Initialize data dir").clicked() {
                    self.initialize_data_dir();
                }
                if ui.button("Open Web UI helper").clicked() {
                    self.open_url("/");
                }
                ui.small("The browser helper is optional; Management and Playground run here.");
            });
        });
    }

    fn draw_inspector(&mut self, ui: &mut egui::Ui) {
        ui.heading("Inspector");
        ui.label("Selected resource");
        ui.separator();
        match self.management.inspector.clone() {
            InspectorSelection::None => {
                ui.label("Select a provider, model, virtual model, or route node to inspect it.");
                if self.section == AppSection::Routing {
                    ui.small(
                        "Drag a model from the palette onto the canvas to add a route target.",
                    );
                }
            }
            InspectorSelection::NewProvider => self.draw_new_provider_inspector(ui),
            InspectorSelection::NewVirtualModel => self.draw_new_virtual_inspector(ui),
            InspectorSelection::Provider(name) => self.draw_provider_inspector(ui, &name),
            InspectorSelection::Model(model_id) => self.draw_model_inspector(ui, &model_id),
            InspectorSelection::VirtualModel(name) => self.draw_virtual_inspector(ui, &name),
            InspectorSelection::RouteTarget {
                virtual_model,
                target_id,
            } => self.draw_route_target_inspector(ui, &virtual_model, &target_id),
        }
    }

    fn draw_new_provider_inspector(&mut self, ui: &mut egui::Ui) {
        ui.label("Create a provider connection");
        ui.text_edit_singleline(&mut self.management.provider_name)
            .on_hover_text("Stable provider identifier");
        ui.text_edit_singleline(&mut self.management.provider_base_url);
        egui::ComboBox::from_id_salt("new-provider-kind")
            .selected_text(&self.management.provider_kind)
            .show_ui(ui, |ui| {
                for kind in ["openai_compatible", "anthropic", "gemini", "azure_openai"] {
                    ui.selectable_value(&mut self.management.provider_kind, kind.to_string(), kind);
                }
            });
        ui.add(egui::TextEdit::singleline(&mut self.management.provider_secret).password(true));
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
    }

    fn draw_new_virtual_inspector(&mut self, ui: &mut egui::Ui) {
        ui.label("Create a virtual model");
        ui.text_edit_singleline(&mut self.management.virtual_name);
        egui::ComboBox::from_id_salt("new-virtual-strategy")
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
        ui.small("Targets can be added from the Routing palette after creation.");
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
    }

    fn draw_provider_inspector(&mut self, ui: &mut egui::Ui, name: &str) {
        let Some(provider) = self.find_provider(name) else {
            ui.label("Provider is no longer present. Refresh the provider list.");
            return;
        };
        ui.heading(name);
        ui.label(format!(
            "{} · {} models · {} credentials",
            string_field(&provider, "kind"),
            self.provider_model_count(name),
            Self::provider_credential_count(&provider)
        ));
        ui.text_edit_singleline(&mut self.management.provider_edit_display);
        ui.text_edit_singleline(&mut self.management.provider_edit_base_url);
        ui.checkbox(&mut self.management.provider_edit_enabled, "Enabled");
        let health = self
            .management
            .provider_health
            .get(name)
            .cloned()
            .unwrap_or_else(|| "Not tested".to_string());
        ui.colored_label(
            status_color(health == "Healthy"),
            format!("Health: {health}"),
        );
        ui.horizontal(|ui| {
            if ui.button("Save changes").clicked() {
                self.launch_admin_action(
                    ApiOperation::ProviderAction {
                        name: name.to_string(),
                        action: "update".to_string(),
                    },
                    "PATCH",
                    format!("/api/v1/providers/{}", encode_path(name)),
                    Some(json!({
                        "display_name": self.management.provider_edit_display,
                        "base_url": self.management.provider_edit_base_url,
                        "enabled": self.management.provider_edit_enabled,
                    })),
                );
            }
            if ui.button("Test").clicked() {
                self.launch_admin_action(
                    ApiOperation::ProviderAction {
                        name: name.to_string(),
                        action: "test".to_string(),
                    },
                    "POST",
                    format!("/api/v1/providers/{}/test", encode_path(name)),
                    None,
                );
            }
            if ui.button("Sync").clicked() {
                self.launch_admin_action(
                    ApiOperation::ProviderAction {
                        name: name.to_string(),
                        action: "sync".to_string(),
                    },
                    "POST",
                    format!("/api/v1/providers/{}/sync", encode_path(name)),
                    None,
                );
            }
        });
        ui.separator();
        ui.label("Redacted provider settings");
        render_json(
            ui,
            "Configuration",
            &json!({
                "auth_type": provider.get("auth_type"),
                "api_version": provider.get("api_version"),
                "azure_resource": provider.get("azure_resource"),
                "credentials": provider.get("credentials"),
            }),
        );
    }

    fn draw_model_inspector(&mut self, ui: &mut egui::Ui, model_id: &str) {
        let Some(model) = self.find_model(model_id) else {
            ui.label("Model is no longer present. Refresh the model list.");
            return;
        };
        ui.heading(model_id);
        ui.label(format!(
            "{} · provider {}",
            string_field(&model, "display_name"),
            provider_name(model_id)
        ));
        ui.colored_label(
            status_color(bool_field(&model, "enabled")),
            if bool_field(&model, "enabled") {
                "Enabled"
            } else {
                "Disabled"
            },
        );
        ui.label(format!(
            "Context window: {}",
            format_optional(model.get("context_window"))
        ));
        ui.label(format!(
            "Max output: {}",
            format_optional(model.get("max_output_tokens"))
        ));
        render_json(
            ui,
            "Capabilities and pricing",
            &json!({
                "capabilities": model.get("capabilities"),
                "pricing": model.get("pricing"),
                "source": model.get("source"),
            }),
        );
        if ui
            .button(if bool_field(&model, "enabled") {
                "Disable model"
            } else {
                "Enable model"
            })
            .clicked()
        {
            self.launch_admin_action(
                ApiOperation::ModelAction(model_id.to_string()),
                "PATCH",
                format!("/api/v1/models/{}", encode_path(model_id)),
                Some(json!({ "enabled": !bool_field(&model, "enabled") })),
            );
        }
    }

    fn draw_virtual_inspector(&mut self, ui: &mut egui::Ui, name: &str) {
        let Some(model) = self.find_virtual_model(name) else {
            ui.label("Virtual model is no longer present. Refresh routing.");
            return;
        };
        ui.heading(name);
        ui.text_edit_singleline(&mut self.management.virtual_edit_display);
        ui.text_edit_multiline(&mut self.management.virtual_edit_description);
        egui::ComboBox::from_id_salt("virtual-inspector-strategy")
            .selected_text(&self.management.virtual_edit_strategy)
            .show_ui(ui, |ui| {
                for strategy in ["failover", "weighted", "round_robin"] {
                    ui.selectable_value(
                        &mut self.management.virtual_edit_strategy,
                        strategy.to_string(),
                        strategy,
                    );
                }
            });
        ui.checkbox(&mut self.management.virtual_edit_enabled, "Enabled");
        let targets = model
            .get("targets")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        ui.label(format!("{targets} route target(s)"));
        if ui.button("Save virtual model").clicked() {
            self.launch_admin_action(
                ApiOperation::RoutingAction(format!("{name} settings")),
                "PATCH",
                format!("/api/v1/virtual-models/{}", encode_path(name)),
                Some(json!({
                    "display_name": self.management.virtual_edit_display,
                    "description": self.management.virtual_edit_description,
                    "strategy": self.management.virtual_edit_strategy,
                    "enabled": self.management.virtual_edit_enabled,
                })),
            );
        }
        if self.section == AppSection::Routing {
            ui.separator();
            ui.label("Routing validation");
            if self.management.routing_validation.is_empty() {
                ui.colored_label(status_color(true), "No conflicts detected.");
            } else {
                for error in &self.management.routing_validation {
                    ui.colored_label(status_color(false), format!("• {error}"));
                }
            }
        }
    }

    fn draw_route_target_inspector(
        &mut self,
        ui: &mut egui::Ui,
        virtual_name: &str,
        target_id: &str,
    ) {
        let Some(target) = self.find_route_target(virtual_name, target_id) else {
            ui.label("Route target is no longer present. Refresh routing.");
            return;
        };
        ui.heading("Route target");
        ui.strong(string_field(&target, "model_id"));
        ui.label(format!("Virtual model: {virtual_name}"));
        ui.add(
            egui::TextEdit::singleline(&mut self.management.route_edit_priority)
                .hint_text("Priority"),
        );
        ui.add(
            egui::TextEdit::singleline(&mut self.management.route_edit_weight).hint_text("Weight"),
        );
        ui.checkbox(&mut self.management.route_edit_enabled, "Enabled");
        ui.label("Conditions");
        render_json(
            ui,
            "Condition schema",
            target.get("conditions").unwrap_or(&Value::Null),
        );
        render_json(
            ui,
            "Static constraints",
            target.get("constraints").unwrap_or(&Value::Null),
        );
        ui.horizontal(|ui| {
            if ui.button("Save target").clicked() {
                let priority = self.management.route_edit_priority.trim().parse::<i32>();
                let weight = self.management.route_edit_weight.trim().parse::<u32>();
                match (priority, weight) {
                    (Ok(priority), Ok(weight)) if weight > 0 => {
                        self.management
                            .routing_priority_drafts
                            .insert(target_id.to_string(), priority);
                        self.launch_admin_action(
                            ApiOperation::RoutingAction(format!("{virtual_name} target update")),
                            "PATCH",
                            format!("/api/v1/route-targets/{}", encode_path(target_id)),
                            Some(json!({
                                "priority": priority,
                                "weight": weight,
                                "enabled": self.management.route_edit_enabled,
                            })),
                        );
                    }
                    (Ok(_), Ok(_)) => {
                        self.message = "Route target weight must be greater than zero.".to_string()
                    }
                    _ => {
                        self.message =
                            "Priority must be an integer and weight must be a positive integer."
                                .to_string()
                    }
                }
            }
            if ui.button("Delete target").clicked() {
                self.launch_admin_action(
                    ApiOperation::RoutingAction(format!("{virtual_name} target delete")),
                    "DELETE",
                    format!(
                        "/api/v1/virtual-models/{}/targets/{}",
                        encode_path(virtual_name),
                        encode_path(&string_field(&target, "model_id"))
                    ),
                    None,
                );
                self.management.inspector = InspectorSelection::None;
            }
        });
    }

    fn find_route_target(&self, virtual_name: &str, target_id: &str) -> Option<Value> {
        self.find_virtual_model(virtual_name).and_then(|model| {
            model
                .get("targets")
                .and_then(Value::as_array)
                .and_then(|targets| {
                    targets
                        .iter()
                        .find(|target| string_field(target, "id") == target_id)
                })
                .cloned()
        })
    }

    fn draw_overview(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("Workspace health, routing inventory and recent control-plane activity.");
            if ui
                .add_enabled(!self.api_busy, egui::Button::new("Load overview"))
                .clicked()
            {
                self.launch_admin_get(ApiOperation::LoadOverview, "/api/v1/overview");
            }
        });
        let Some(value) = self.management.overview.as_ref() else {
            draw_empty_state(
                ui,
                "No overview loaded",
                "Use Load overview after entering an admin token.",
            );
            return;
        };
        let counts = value.get("counts").and_then(Value::as_object);
        ui.columns(4, |columns| {
            for (column, key) in
                columns
                    .iter_mut()
                    .zip(["providers", "models", "virtual_models", "api_keys"])
            {
                stat_card(
                    column,
                    key.replace('_', " ").as_str(),
                    counts
                        .and_then(|items| items.get(key))
                        .map(format_value)
                        .unwrap_or_else(|| "0".to_string()),
                    egui::Color32::from_rgb(80, 120, 210),
                );
            }
        });
        ui.add_space(12.0);
        ui.columns(2, |columns| {
            egui::Frame::group(columns[0].style()).show(&mut columns[0], |ui| {
                ui.strong("Usage summary");
                render_json(ui, "Totals", value.get("usage").unwrap_or(&Value::Null));
            });
            egui::Frame::group(columns[1].style()).show(&mut columns[1], |ui| {
                ui.strong("Suggested workflow");
                ui.label("1. Configure Providers");
                ui.label("2. Review Models");
                ui.label("3. Drag models into Routing");
                ui.label("4. Validate and save a virtual model");
            });
        });
    }

    fn draw_providers(&mut self, ui: &mut egui::Ui) {
        let rows = self
            .management
            .providers
            .as_ref()
            .map(|value| data_array(value).to_vec())
            .unwrap_or_default();
        ui.horizontal(|ui| {
            ui.label("Upstream connections");
            ui.text_edit_singleline(&mut self.management.provider_filter)
                .on_hover_text("Filter provider cards");
            if ui.button("Add provider").clicked() {
                self.management.inspector = InspectorSelection::NewProvider;
            }
            if ui.button("Refresh").clicked() {
                self.launch_admin_get(ApiOperation::LoadProviders, "/api/v1/providers");
                self.launch_admin_get(ApiOperation::LoadModels, "/api/v1/models");
            }
            ui.checkbox(&mut self.management.provider_group_by_kind, "Group by kind");
        });
        if rows.is_empty() {
            draw_empty_state(
                ui,
                "No providers loaded",
                "Refresh after connecting to the Admin API.",
            );
            return;
        }
        let filter = self.management.provider_filter.to_lowercase();
        let mut visible = rows
            .into_iter()
            .filter(|provider| {
                filter.is_empty()
                    || string_field(provider, "name")
                        .to_lowercase()
                        .contains(&filter)
                    || string_field(provider, "kind")
                        .to_lowercase()
                        .contains(&filter)
            })
            .collect::<Vec<_>>();
        if self.management.provider_group_by_kind {
            let mut groups = BTreeMap::<String, Vec<Value>>::new();
            for provider in visible {
                groups
                    .entry(string_field(&provider, "kind"))
                    .or_default()
                    .push(provider);
            }
            for (kind, providers) in groups {
                ui.add_space(10.0);
                ui.heading(kind);
                for provider in providers {
                    self.draw_provider_card(ui, provider);
                }
            }
        } else {
            visible.sort_by_key(|provider| string_field(provider, "name"));
            egui::ScrollArea::vertical().show(ui, |ui| {
                for provider in visible {
                    self.draw_provider_card(ui, provider);
                }
            });
        }
    }

    fn draw_provider_card(&mut self, ui: &mut egui::Ui, provider: Value) {
        let name = string_field(&provider, "name");
        let enabled = bool_field(&provider, "enabled");
        let health = self
            .management
            .provider_health
            .get(&name)
            .cloned()
            .unwrap_or_else(|| "Not tested".to_string());
        let model_count = self.provider_model_count(&name);
        let credential_count = Self::provider_credential_count(&provider);
        let card = egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal(|ui| {
                let response = ui.selectable_label(
                    matches!(
                        &self.management.inspector,
                        InspectorSelection::Provider(selected) if selected == &name
                    ),
                    &name,
                );
                if response.clicked() {
                    self.select_provider(name.clone());
                }
                ui.label(string_field(&provider, "kind"));
                ui.colored_label(
                    status_color(enabled),
                    if enabled { "Enabled" } else { "Disabled" },
                );
                ui.colored_label(
                    status_color(health == "Healthy"),
                    format!("Health: {health}"),
                );
            });
            ui.label(string_field(&provider, "base_url"));
            ui.horizontal_wrapped(|ui| {
                metric_pill(ui, "Models", model_count.to_string());
                metric_pill(ui, "Credentials", credential_count.to_string());
                metric_pill(ui, "Auth", string_field(&provider, "auth_type"));
                if ui.button("Inspect").clicked() {
                    self.select_provider(name.clone());
                }
                if ui
                    .button(if enabled { "Disable" } else { "Enable" })
                    .clicked()
                {
                    self.launch_admin_action(
                        ApiOperation::ProviderAction {
                            name: name.clone(),
                            action: "toggle".to_string(),
                        },
                        "PATCH",
                        format!("/api/v1/providers/{}", encode_path(&name)),
                        Some(json!({ "enabled": !enabled })),
                    );
                }
                if ui.button("Test").clicked() {
                    self.launch_admin_action(
                        ApiOperation::ProviderAction {
                            name: name.clone(),
                            action: "test".to_string(),
                        },
                        "POST",
                        format!("/api/v1/providers/{}/test", encode_path(&name)),
                        None,
                    );
                }
                if ui.button("Sync").clicked() {
                    self.launch_admin_action(
                        ApiOperation::ProviderAction {
                            name: name.clone(),
                            action: "sync".to_string(),
                        },
                        "POST",
                        format!("/api/v1/providers/{}/sync", encode_path(&name)),
                        None,
                    );
                }
            });
        });
        let _ = card;
    }

    fn draw_models(&mut self, ui: &mut egui::Ui) {
        let rows = self
            .management
            .models
            .as_ref()
            .map(|value| data_array(value).to_vec())
            .unwrap_or_default();
        ui.horizontal(|ui| {
            ui.label("Model resources");
            ui.text_edit_singleline(&mut self.management.model_search);
            ui.label("Provider");
            let providers = self.provider_names();
            egui::ComboBox::from_id_salt("model-provider-filter")
                .selected_text(if self.management.model_provider_filter.is_empty() {
                    "All providers".to_string()
                } else {
                    self.management.model_provider_filter.clone()
                })
                .show_ui(ui, |ui| {
                    if ui
                        .selectable_label(
                            self.management.model_provider_filter.is_empty(),
                            "All providers",
                        )
                        .clicked()
                    {
                        self.management.model_provider_filter.clear();
                    }
                    for provider in providers {
                        if ui
                            .selectable_label(
                                self.management.model_provider_filter == provider,
                                &provider,
                            )
                            .clicked()
                        {
                            self.management.model_provider_filter = provider;
                        }
                    }
                });
            if ui.button("Refresh").clicked() {
                self.launch_admin_get(ApiOperation::LoadModels, "/api/v1/models");
            }
        });
        if rows.is_empty() {
            draw_empty_state(
                ui,
                "No model resources loaded",
                "Refresh after syncing a provider.",
            );
            return;
        }
        let search = self.management.model_search.to_lowercase();
        let provider_filter = self.management.model_provider_filter.clone();
        let mut groups = BTreeMap::<String, Vec<Value>>::new();
        for model in rows {
            let id = string_field(&model, "id");
            if (!search.is_empty()
                && !id.to_lowercase().contains(&search)
                && !string_field(&model, "display_name")
                    .to_lowercase()
                    .contains(&search))
                || (!provider_filter.is_empty() && provider_name(&id) != provider_filter)
            {
                continue;
            }
            groups
                .entry(provider_name(&id).to_string())
                .or_default()
                .push(model);
        }
        egui::ScrollArea::vertical().show(ui, |ui| {
            for (provider, models) in groups {
                ui.add_space(8.0);
                ui.heading(provider);
                for model in models {
                    self.draw_model_card(ui, model);
                }
            }
        });
    }

    fn draw_model_card(&mut self, ui: &mut egui::Ui, model: Value) {
        let id = string_field(&model, "id");
        let enabled = bool_field(&model, "enabled");
        let capabilities = model
            .get("capabilities")
            .and_then(Value::as_object)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|(key, value)| {
                        value.as_bool().filter(|enabled| *enabled).map(|_| key)
                    })
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal(|ui| {
                let response = ui.selectable_label(
                    matches!(
                        &self.management.inspector,
                        InspectorSelection::Model(selected) if selected == &id
                    ),
                    string_field(&model, "display_name"),
                );
                if response.clicked() {
                    self.select_model(id.clone());
                }
                ui.monospace(&id);
                ui.colored_label(
                    status_color(enabled),
                    if enabled { "Active" } else { "Disabled" },
                );
            });
            ui.horizontal_wrapped(|ui| {
                metric_pill(ui, "Context", format_optional(model.get("context_window")));
                metric_pill(ui, "Source", string_field(&model, "source"));
                for capability in capabilities.iter().take(6) {
                    capability_pill(ui, capability);
                }
                if ui.button("Inspect").clicked() {
                    self.select_model(id.clone());
                }
                if ui.button("Add to routing").clicked() {
                    self.section = AppSection::Routing;
                    self.management.inspector = InspectorSelection::None;
                    self.message = format!("Drag {id} onto the selected routing canvas.");
                }
            });
        });
    }

    fn provider_names(&self) -> Vec<String> {
        self.management
            .providers
            .as_ref()
            .map(|value| {
                data_array(value)
                    .iter()
                    .map(|provider| string_field(provider, "name"))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn draw_routing(&mut self, ui: &mut egui::Ui) {
        let virtual_models = self
            .management
            .virtual_models
            .as_ref()
            .map(|value| data_array(value).to_vec())
            .unwrap_or_default();
        ui.horizontal(|ui| {
            ui.label("Virtual model");
            let selected = if self.management.selected_virtual_model.is_empty() {
                "Choose a virtual model".to_string()
            } else {
                self.management.selected_virtual_model.clone()
            };
            egui::ComboBox::from_id_salt("routing-virtual-model")
                .selected_text(selected)
                .show_ui(ui, |ui| {
                    for model in &virtual_models {
                        let name = string_field(model, "id");
                        if ui
                            .selectable_label(self.management.selected_virtual_model == name, &name)
                            .clicked()
                        {
                            self.select_virtual_model(name);
                        }
                    }
                });
            if ui.button("New virtual model").clicked() {
                self.management.inspector = InspectorSelection::NewVirtualModel;
            }
            if ui.button("Refresh").clicked() {
                self.launch_admin_get(ApiOperation::LoadVirtualModels, "/api/v1/virtual-models");
                self.launch_admin_get(ApiOperation::LoadModels, "/api/v1/models");
            }
            if ui.button("Validate").clicked() {
                self.validate_selected_routing();
            }
            if ui
                .add_enabled(
                    !self.api_busy && self.management.routing_dirty,
                    egui::Button::new("Save routing order"),
                )
                .clicked()
            {
                self.save_routing_order();
            }
            if ui.button("Cancel layout").clicked() {
                self.management.routing_positions.clear();
                self.management.routing_priority_drafts.clear();
                self.management.routing_validation.clear();
                self.management.routing_dirty = false;
                self.message = "Local routing layout changes cancelled.".to_string();
            }
        });
        if self.management.selected_virtual_model.is_empty() {
            draw_empty_state(
                ui,
                "No virtual model selected",
                "Create or refresh a virtual model, then select it to open the canvas.",
            );
            return;
        }
        let Some(selected_model) = virtual_models
            .iter()
            .find(|model| string_field(model, "id") == self.management.selected_virtual_model)
            .cloned()
        else {
            draw_empty_state(
                ui,
                "Virtual model not found",
                "Refresh the routing workspace.",
            );
            return;
        };
        let targets = selected_model
            .get("targets")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if self.management.routing_validation.is_empty() && self.management.routing_dirty {
            self.management.routing_validation = validate_route_graph(
                &selected_model,
                &targets,
                &self.management.routing_priority_drafts,
            );
        }
        ui.columns(2, |columns| {
            self.draw_route_palette(&mut columns[0]);
            self.draw_route_canvas(&mut columns[1], &selected_model, &targets);
        });
        if !self.management.routing_validation.is_empty() {
            ui.separator();
            ui.colored_label(
                status_color(false),
                "Routing requires attention before saving:",
            );
            for error in &self.management.routing_validation {
                ui.label(format!("• {error}"));
            }
        }
    }

    fn draw_route_palette(&mut self, ui: &mut egui::Ui) {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.heading("Model palette");
            ui.small("Drag a model card onto the canvas to add it as a target.");
            let search = self.management.model_search.to_lowercase();
            let provider_filter = self.management.model_provider_filter.clone();
            let models = self
                .management
                .models
                .as_ref()
                .map(|value| data_array(value).to_vec())
                .unwrap_or_default();
            egui::ScrollArea::vertical()
                .max_height(500.0)
                .show(ui, |ui| {
                    for model in models {
                        let id = string_field(&model, "id");
                        if (!search.is_empty() && !id.to_lowercase().contains(&search))
                            || (!provider_filter.is_empty()
                                && provider_name(&id) != provider_filter)
                        {
                            continue;
                        }
                        let enabled = bool_field(&model, "enabled");
                        let drag = ui.dnd_drag_source(
                            egui::Id::new(("route-palette-model", id.clone())),
                            RouteDragPayload::Model(id.clone()),
                            |ui| {
                                ui.horizontal(|ui| {
                                    ui.strong(&id);
                                    ui.colored_label(
                                        status_color(enabled),
                                        if enabled { "active" } else { "disabled" },
                                    );
                                });
                                ui.small(string_field(&model, "display_name"));
                            },
                        );
                        if drag.response.clicked() {
                            self.select_model(id);
                        }
                        ui.add_space(4.0);
                    }
                });
        });
    }

    fn draw_route_canvas(&mut self, ui: &mut egui::Ui, virtual_model: &Value, targets: &[Value]) {
        let canvas_width = ui.available_width().max(570.0);
        let (inner, dropped) = ui.dnd_drop_zone::<RouteDragPayload, _>(
            egui::Frame::group(ui.style()),
            |ui| {
                ui.heading(format!(
                    "{} · {}",
                    string_field(virtual_model, "id"),
                    string_field(virtual_model, "strategy")
                ));
                ui.small("Drag nodes to change their visual order. Save the selected node in the Inspector to persist priority/weight.");
                let desired = egui::vec2(canvas_width, 520.0);
                let (canvas_rect, _) = ui.allocate_exact_size(desired, egui::Sense::hover());
                let painter = ui.painter_at(canvas_rect);
                let virtual_center = egui::pos2(canvas_rect.left() + 110.0, canvas_rect.center().y);
                let mut target_centers = Vec::new();
                let mut updates = Vec::new();
                for (index, target) in targets.iter().enumerate() {
                    let target_id = string_field(target, "id");
                    let default = [
                        0.70,
                        (0.16 + index as f32 * 0.17).min(0.84),
                    ];
                    let normalized = self
                        .management
                        .routing_positions
                        .entry(target_id.clone())
                        .or_insert(default);
                    let center = egui::pos2(
                        canvas_rect.left() + normalized[0] * canvas_rect.width(),
                        canvas_rect.top() + normalized[1] * canvas_rect.height(),
                    );
                    target_centers.push((target_id.clone(), center));
                    painter.line_segment(
                        [virtual_center, center],
                        egui::Stroke::new(2.0_f32, egui::Color32::from_rgb(130, 145, 175)),
                    );
                }
                let virtual_rect = egui::Rect::from_center_size(
                    virtual_center,
                    egui::vec2(190.0, 90.0),
                );
                painter.rect_filled(
                    virtual_rect,
                    8.0,
                    egui::Color32::from_rgb(55, 80, 135),
                );
                painter.text(
                    virtual_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    string_field(virtual_model, "id"),
                    egui::TextStyle::Button.resolve(ui.style()),
                    egui::Color32::WHITE,
                );
                for (index, target) in targets.iter().enumerate() {
                    let target_id = string_field(target, "id");
                    let Some((_, center)) = target_centers.iter().find(|(id, _)| id == &target_id)
                    else {
                        continue;
                    };
                    let priority = self
                        .management
                        .routing_priority_drafts
                        .get(&target_id)
                        .copied()
                        .unwrap_or_else(|| int_field(target, "priority", index as i32 + 1));
                    let enabled = bool_field(target, "enabled");
                    let node_rect =
                        egui::Rect::from_center_size(*center, egui::vec2(250.0, 84.0));
                    let response = ui.allocate_rect(node_rect, egui::Sense::click_and_drag());
                    if response.clicked() {
                        self.select_route_target(
                            string_field(virtual_model, "id"),
                            target,
                        );
                    }
                    if response.dragged() {
                        let next = [
                            ((center.x + response.drag_delta().x - canvas_rect.left())
                                / canvas_rect.width())
                                .clamp(0.28, 0.88),
                            ((center.y + response.drag_delta().y - canvas_rect.top())
                                / canvas_rect.height())
                                .clamp(0.10, 0.90),
                        ];
                        updates.push((target_id.clone(), next));
                        self.management.routing_priority_drafts.insert(
                            target_id.clone(),
                            (((next[1] - 0.08) / 0.18).round() as i32).max(1),
                        );
                        self.management.routing_dirty = true;
                    }
                    let fill = if enabled {
                        egui::Color32::from_rgb(42, 65, 90)
                    } else {
                        egui::Color32::from_rgb(80, 72, 74)
                    };
                    painter.rect_filled(node_rect, 8.0, fill);
                    painter.text(
                        node_rect.left_center() + egui::vec2(12.0, -16.0),
                        egui::Align2::LEFT_CENTER,
                        string_field(target, "model_id"),
                        egui::TextStyle::Body.resolve(ui.style()),
                        egui::Color32::WHITE,
                    );
                    painter.text(
                        node_rect.left_center() + egui::vec2(12.0, 8.0),
                        egui::Align2::LEFT_CENTER,
                        format!(
                            "{} · weight {} · {}",
                            provider_name(&string_field(target, "model_id")),
                            string_field_or(target, "weight", "1"),
                            if enabled { "enabled" } else { "disabled" }
                        ),
                        egui::TextStyle::Small.resolve(ui.style()),
                        egui::Color32::from_rgb(190, 205, 225),
                    );
                    painter.text(
                        node_rect.right_center() - egui::vec2(10.0, 16.0),
                        egui::Align2::RIGHT_CENTER,
                        format!("#{priority}"),
                        egui::TextStyle::Button.resolve(ui.style()),
                        egui::Color32::from_rgb(245, 200, 105),
                    );
                    let conditions = target.get("conditions").unwrap_or(&Value::Null);
                    if !conditions.is_null() && conditions != &json!({}) {
                        painter.text(
                            node_rect.right_center() - egui::vec2(10.0, -12.0),
                            egui::Align2::RIGHT_CENTER,
                            "conditions",
                            egui::TextStyle::Small.resolve(ui.style()),
                            egui::Color32::from_rgb(160, 200, 245),
                        );
                    }
                }
                for (target_id, position) in updates {
                    self.management.routing_positions.insert(target_id, position);
                }
            },
        );
        let _ = inner;
        if let Some(payload) = dropped {
            match payload.as_ref() {
                RouteDragPayload::Model(model_id) => self.drop_model_on_routing_canvas(
                    string_field(virtual_model, "id"),
                    model_id,
                    targets,
                ),
            }
        }
    }

    fn drop_model_on_routing_canvas(
        &mut self,
        virtual_name: String,
        model_id: &str,
        targets: &[Value],
    ) {
        if targets
            .iter()
            .any(|target| string_field(target, "model_id") == model_id)
        {
            self.message = format!("{model_id} is already a target of {virtual_name}.");
            return;
        }
        if self
            .find_model(model_id)
            .is_some_and(|model| !bool_field(&model, "enabled"))
        {
            self.message = format!("{model_id} is disabled and cannot be routed.");
            return;
        }
        self.launch_admin_action(
            ApiOperation::RoutingAction(format!("{virtual_name} target add")),
            "POST",
            format!(
                "/api/v1/virtual-models/{}/targets",
                encode_path(&virtual_name)
            ),
            Some(json!({
                "model": model_id,
                "priority": targets.len() as i32 + 1,
                "weight": 1,
            })),
        );
    }

    fn validate_selected_routing(&mut self) {
        let Some(model) = self.find_virtual_model(&self.management.selected_virtual_model) else {
            self.management.routing_validation = vec!["Select a virtual model first.".to_string()];
            return;
        };
        let targets = model
            .get("targets")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        self.management.routing_validation =
            validate_route_graph(&model, &targets, &self.management.routing_priority_drafts);
        for target in targets
            .iter()
            .filter(|target| bool_field(target, "enabled"))
        {
            let model_id = string_field(target, "model_id");
            if self
                .find_model(&model_id)
                .is_some_and(|model| !bool_field(&model, "enabled"))
            {
                self.management.routing_validation.push(format!(
                    "Route target {model_id} is enabled but its model is disabled."
                ));
            }
        }
        self.management.routing_dirty = true;
        if self.management.routing_validation.is_empty() {
            self.message = "Routing graph is valid and ready to save.".to_string();
        } else {
            self.message = "Routing graph has validation errors.".to_string();
        }
    }

    fn save_routing_order(&mut self) {
        self.validate_selected_routing();
        if !self.management.routing_validation.is_empty() {
            return;
        }
        let Some(model) = self.find_virtual_model(&self.management.selected_virtual_model) else {
            return;
        };
        let targets = model
            .get("targets")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let updates = targets
            .iter()
            .filter_map(|target| {
                let id = string_field(target, "id");
                self.management
                    .routing_priority_drafts
                    .get(&id)
                    .copied()
                    .map(|priority| {
                        (
                            id,
                            priority,
                            int_field(target, "weight", 1),
                            bool_field(target, "enabled"),
                        )
                    })
            })
            .collect::<Vec<_>>();
        if updates.is_empty() {
            self.message = "No routing order changes to save.".to_string();
            return;
        }
        if self.api_busy {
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
        let virtual_name = self.management.selected_virtual_model.clone();
        let (tx, rx) = mpsc::channel();
        self.api_rx = Some(rx);
        self.api_busy = true;
        thread::spawn(move || {
            let result = (|| -> Result<ApiResult> {
                let runtime = tokio::runtime::Runtime::new()
                    .context("failed to create the routing save runtime")?;
                runtime.block_on(async move {
                    for (id, priority, weight, enabled) in updates {
                        fetch_json(
                            &base_url,
                            "PATCH",
                            &format!("/api/v1/route-targets/{}", encode_path(&id)),
                            Some(json!({
                                "priority": priority,
                                "weight": weight,
                                "enabled": enabled,
                            })),
                            &token,
                            ApiAuth::Admin,
                        )
                        .await
                        .with_context(|| format!("failed to save route target {id}"))?;
                    }
                    Ok(ApiResult {
                        operation: ApiOperation::SaveRoutingOrder(virtual_name),
                        value: Value::Null,
                    })
                })
            })()
            .map_err(|error| error.to_string());
            let _ = tx.send(result);
        });
    }

    fn draw_api_keys(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("Client credentials");
            if ui.button("Create API key").clicked() {
                self.management.inspector = InspectorSelection::None;
                self.message =
                    "Use the API key editor below to create a scoped client key.".to_string();
            }
            if ui.button("Refresh").clicked() {
                self.launch_admin_get(ApiOperation::LoadKeys, "/api/v1/keys");
            }
        });
        ui.collapsing("Create client key", |ui| {
            ui.horizontal(|ui| {
                ui.label("Name");
                ui.text_edit_singleline(&mut self.management.key_name);
                if ui.button("Create").clicked() {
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
                    "Copy this key now; the plaintext is not stored by this desktop.",
                );
                ui.monospace(&self.management.last_created_key);
            }
        });
        let rows = self
            .management
            .keys
            .as_ref()
            .map(|value| data_array(value).to_vec())
            .unwrap_or_default();
        egui::ScrollArea::vertical().show(ui, |ui| {
            for key in rows {
                let id = string_field(&key, "id");
                let enabled = bool_field(&key, "enabled");
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.strong(string_field(&key, "name"));
                        ui.monospace(string_field(&key, "key_prefix"));
                        ui.colored_label(
                            status_color(enabled),
                            if enabled { "Active" } else { "Revoked" },
                        );
                        if enabled && ui.button("Revoke").clicked() {
                            self.launch_admin_action(
                                ApiOperation::KeyAction(id.clone()),
                                "POST",
                                format!("/api/v1/keys/{}/revoke", encode_path(&id)),
                                None,
                            );
                        }
                    });
                    ui.horizontal_wrapped(|ui| {
                        metric_pill(ui, "RPM", format_optional(key.get("rpm_limit")));
                        metric_pill(ui, "TPM", format_optional(key.get("tpm_limit")));
                        metric_pill(ui, "Scopes", string_field(&key, "scopes"));
                    });
                });
            }
        });
    }

    fn draw_settings(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("Runtime and security");
            if ui.button("Refresh status").clicked() {
                self.launch_admin_get(ApiOperation::LoadStatus, "/api/v1/status");
            }
        });
        if let Some(value) = self.management.status.as_ref() {
            render_json(ui, "Gateway status", value);
        } else {
            draw_empty_state(
                ui,
                "No status loaded",
                "Refresh status to inspect runtime configuration.",
            );
        }
        ui.separator();
        ui.small("Admin tokens, client keys, and provider secrets are held in process memory by this desktop window.");
    }

    fn draw_playground(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("Send a client request without leaving the workspace.");
            ui.colored_label(
                status_color(!self.playground.api_key.trim().is_empty()),
                if self.playground.api_key.trim().is_empty() {
                    "Client key missing"
                } else {
                    "Client key loaded"
                },
            );
        });
        egui::Frame::group(ui.style()).show(ui, |ui| {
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
                        egui::Button::new("Load models"),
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
                                messages.push(
                                    json!({"role": "system", "content": self.playground.system}),
                                );
                            }
                            messages
                                .push(json!({"role": "user", "content": self.playground.prompt}));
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
        });
        if let Some(value) = self.playground.models.as_ref() {
            render_json(ui, "Client-visible models", value);
        }
        if let Some(value) = self.playground.response.as_ref() {
            render_json(ui, "Latest response", value);
        }
    }

    fn draw_center(&mut self, ui: &mut egui::Ui) {
        match self.section {
            AppSection::Overview => self.draw_overview(ui),
            AppSection::Providers => self.draw_providers(ui),
            AppSection::Models => self.draw_models(ui),
            AppSection::Routing => self.draw_routing(ui),
            AppSection::ApiKeys => self.draw_api_keys(ui),
            AppSection::Playground => self.draw_playground(ui),
            AppSection::Settings => self.draw_settings(ui),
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

        egui::TopBottomPanel::top("workspace-topbar")
            .frame(egui::Frame::NONE.inner_margin(egui::Margin::same(12)))
            .show(context, |ui| self.draw_topbar(ui));
        if self.show_connection {
            egui::TopBottomPanel::top("connection-bar")
                .frame(egui::Frame::NONE.inner_margin(egui::Margin::same(10)))
                .show(context, |ui| self.draw_connection_panel(ui));
        }
        egui::SidePanel::left("workspace-navigation")
            .resizable(false)
            .default_width(if self.sidebar_collapsed { 48.0 } else { 170.0 })
            .width_range(if self.sidebar_collapsed {
                48.0..=48.0
            } else {
                140.0..=220.0
            })
            .show(context, |ui| self.draw_sidebar(ui));
        egui::SidePanel::right("workspace-inspector")
            .resizable(true)
            .default_width(300.0)
            .width_range(250.0..=380.0)
            .show(context, |ui| self.draw_inspector(ui));
        egui::TopBottomPanel::bottom("workspace-status")
            .frame(egui::Frame::NONE.inner_margin(egui::Margin::same(8)))
            .show(context, |ui| {
                ui.horizontal(|ui| {
                    if self.api_busy {
                        ui.spinner();
                    }
                    ui.label(&self.message);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.small(if self.child.is_some() {
                            "local serve"
                        } else {
                            "remote/local gateway"
                        });
                    });
                });
            });
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.inner_margin(egui::Margin::same(16)))
            .show(context, |ui| self.draw_center(ui));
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
        ApiAuth::Admin => request = request.header("x-admin-token", token),
        ApiAuth::Client => request = request.bearer_auth(token),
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

fn validate_route_graph(
    virtual_model: &Value,
    targets: &[Value],
    priority_drafts: &HashMap<String, i32>,
) -> Vec<String> {
    let mut errors = Vec::new();
    if targets.is_empty() {
        errors.push("Virtual model has no route targets.".to_string());
    }
    if bool_field(virtual_model, "enabled")
        && !targets.iter().any(|target| {
            bool_field(target, "enabled")
                && priority_drafts
                    .get(&string_field(target, "id"))
                    .copied()
                    .unwrap_or_else(|| int_field(target, "priority", 1))
                    > 0
        })
    {
        errors.push("Enabled virtual model has no enabled target.".to_string());
    }
    let mut seen = HashMap::<String, usize>::new();
    for target in targets {
        let model_id = string_field(target, "model_id");
        let count = seen.entry(model_id.clone()).or_default();
        *count += 1;
        if *count > 1 {
            errors.push(format!("Duplicate route target: {model_id}."));
        }
        let weight = int_field(target, "weight", 1);
        if weight <= 0 {
            errors.push(format!(
                "Route target {model_id} has a non-positive weight."
            ));
        }
        let priority = priority_drafts
            .get(&string_field(target, "id"))
            .copied()
            .unwrap_or_else(|| int_field(target, "priority", 1));
        if priority <= 0 {
            errors.push(format!(
                "Route target {model_id} has a non-positive priority."
            ));
        }
    }
    errors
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

fn string_field_or<'a>(value: &'a Value, field: &str, fallback: &'a str) -> &'a str {
    value.get(field).and_then(Value::as_str).unwrap_or(fallback)
}

fn int_field(value: &Value, field: &str, fallback: i32) -> i32 {
    value
        .get(field)
        .and_then(Value::as_i64)
        .and_then(|value| i32::try_from(value).ok())
        .unwrap_or(fallback)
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

fn provider_name(model_id: &str) -> &str {
    model_id.split('/').next().unwrap_or(model_id)
}

fn status_color(ok: bool) -> egui::Color32 {
    if ok {
        egui::Color32::from_rgb(45, 175, 112)
    } else {
        egui::Color32::from_rgb(218, 90, 92)
    }
}

fn metric_pill(ui: &mut egui::Ui, label: &str, value: String) {
    ui.label(
        egui::RichText::new(format!("{label} {value}"))
            .small()
            .color(egui::Color32::from_rgb(175, 190, 210)),
    );
}

fn capability_pill(ui: &mut egui::Ui, capability: &str) {
    ui.label(
        egui::RichText::new(capability)
            .small()
            .color(egui::Color32::from_rgb(120, 185, 245)),
    );
}

fn stat_card(ui: &mut egui::Ui, title: &str, value: String, color: egui::Color32) {
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.label(
            egui::RichText::new(title)
                .small()
                .color(egui::Color32::from_rgb(130, 145, 170)),
        );
        ui.heading(egui::RichText::new(value).color(color));
    });
}

fn draw_empty_state(ui: &mut egui::Ui, title: &str, detail: &str) {
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.vertical_centered(|ui| {
            ui.add_space(18.0);
            ui.heading(title);
            ui.label(detail);
            ui.add_space(18.0);
        });
    });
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
            .with_inner_size([1440.0, 900.0])
            .with_min_inner_size([1080.0, 700.0]),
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
    use super::{default_server_binary, encode_path, validate_host, validate_route_graph};
    use serde_json::json;
    use std::collections::HashMap;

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
    fn routing_validation_reports_empty_and_duplicate_targets() {
        let model = json!({"id": "chat-fast", "enabled": true});
        let empty = validate_route_graph(&model, &[], &HashMap::new());
        assert!(empty.iter().any(|error| error.contains("no route targets")));
        let targets = vec![
            json!({"id": "a", "model_id": "one/gpt", "priority": 1, "weight": 1, "enabled": true}),
            json!({"id": "b", "model_id": "one/gpt", "priority": 1, "weight": 1, "enabled": true}),
        ];
        let duplicate = validate_route_graph(&model, &targets, &HashMap::new());
        assert!(duplicate.iter().any(|error| error.contains("Duplicate")));
    }

    #[test]
    fn server_binary_has_expected_name() {
        assert!(default_server_binary()
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("openresponsor")));
    }
}
