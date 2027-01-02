use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{
    mpsc::{self, Receiver},
    Arc,
};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use clap::Parser;
use directories::ProjectDirs;
use eframe::egui;
use image::ImageFormat;
use rfd::FileDialog;
use serde::{Deserialize, Serialize};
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
    #[arg(long)]
    host: Option<String>,
    /// Initial server port.
    #[arg(long)]
    port: Option<u16>,
    /// Path to the OpenResponsor server binary. Defaults to a sibling binary or PATH lookup.
    #[arg(long, env = "OPENRESPONSOR_SERVER_BIN", value_name = "FILE")]
    server_bin: Option<PathBuf>,
}

#[derive(Debug, Clone)]
struct ServiceSnapshot {
    health: String,
    ready: String,
    admin_status: String,
    details: String,
    health_ok: bool,
    ready_ok: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
enum Language {
    #[default]
    Chinese,
    English,
}

const UI_SCALE_PRESETS: [u16; 6] = [80, 90, 100, 110, 125, 150];
const CJK_FONT_NAME: &str = "openresponsor-system-cjk";
const MODEL_TEST_IMAGE_BYTES_LIMIT: usize = 5 * 1024 * 1024;

fn default_sidebar_width() -> u16 {
    244
}

fn default_nav_column_widths() -> [u16; 3] {
    [200, 190, 220]
}

fn default_nav_column_collapsed() -> [bool; 3] {
    [false, false, false]
}

const NAV_COLLAPSED_WIDTH: f32 = 56.0;
const NAV_SEPARATOR_WIDTH: f32 = 10.0;
const NAV_COLUMN_MIN_WIDTH: f32 = 150.0;
const NAV_COLUMN_MAX_WIDTH: f32 = 360.0;
const NAV_MIN_MAIN_CONTENT_WIDTH: f32 = 480.0;
const NAV_MAX_TOTAL_WIDTH: f32 = 720.0;

fn calculate_navigation_layout(
    available_width: f32,
    stored_widths: [f32; 3],
    stored_collapsed: [bool; 3],
) -> ([f32; 3], [bool; 3]) {
    let minimum_total = NAV_COLLAPSED_WIDTH * 3.0 + NAV_SEPARATOR_WIDTH * 2.0;
    let maximum_total = (available_width - NAV_MIN_MAIN_CONTENT_WIDTH)
        .max(minimum_total)
        .min(NAV_MAX_TOTAL_WIDTH);
    let mut collapsed = stored_collapsed;
    let mut widths = [0.0; 3];
    loop {
        for index in 0..3 {
            widths[index] = if collapsed[index] {
                NAV_COLLAPSED_WIDTH
            } else {
                stored_widths[index].clamp(NAV_COLUMN_MIN_WIDTH, NAV_COLUMN_MAX_WIDTH)
            };
        }
        let total = widths.iter().sum::<f32>() + NAV_SEPARATOR_WIDTH * 2.0;
        if total <= maximum_total || collapsed.iter().all(|value| *value) {
            break;
        }
        if let Some(index) = [2usize, 1, 0].into_iter().find(|index| !collapsed[*index]) {
            collapsed[index] = true;
        } else {
            break;
        }
    }
    (widths, collapsed)
}

impl Language {
    fn label(self) -> &'static str {
        match self {
            Self::Chinese => "中文",
            Self::English => "English",
        }
    }
}

fn normalize_scale_percent(scale_percent: u16) -> u16 {
    UI_SCALE_PRESETS
        .into_iter()
        .min_by_key(|candidate| (*candidate as i32 - scale_percent as i32).unsigned_abs())
        .unwrap_or(100)
}

fn apply_ui_scale(context: &egui::Context, scale_percent: u16) {
    let zoom = f32::from(normalize_scale_percent(scale_percent)) / 100.0;
    if (context.zoom_factor() - zoom).abs() > f32::EPSILON {
        context.set_zoom_factor(zoom);
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct DesktopSettings {
    language: Language,
    scale_percent: u16,
    prefer_graphic_mode: bool,
    data_dir: String,
    host: String,
    port: String,
    listen_host: String,
    api_base_url: String,
    server_bin: String,
    allow_remote: bool,
    sidebar_collapsed: bool,
    #[serde(default = "default_sidebar_width")]
    sidebar_width: u16,
    #[serde(default = "default_nav_column_widths")]
    nav_column_widths: [u16; 3],
    #[serde(default = "default_nav_column_collapsed")]
    nav_column_collapsed: [bool; 3],
}

impl Default for DesktopSettings {
    fn default() -> Self {
        Self {
            language: Language::default(),
            scale_percent: 100,
            prefer_graphic_mode: true,
            data_dir: String::new(),
            host: "127.0.0.1".to_string(),
            port: "8787".to_string(),
            listen_host: "0.0.0.0".to_string(),
            api_base_url: String::new(),
            server_bin: String::new(),
            allow_remote: false,
            sidebar_collapsed: false,
            sidebar_width: 244,
            nav_column_widths: default_nav_column_widths(),
            nav_column_collapsed: default_nav_column_collapsed(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppSection {
    Overview,
    Providers,
    Models,
    Routing,
    ApiKeys,
    Playground,
}

impl AppSection {
    fn label(self, language: Language) -> &'static str {
        match self {
            Self::Overview => translate(language, "Overview"),
            Self::Providers => translate(language, "Providers"),
            Self::Models => translate(language, "Models"),
            Self::Routing => translate(language, "Routing"),
            Self::ApiKeys => translate(language, "API Keys"),
            Self::Playground => translate(language, "Model Testing"),
        }
    }

    fn eyebrow(self, language: Language) -> &'static str {
        match self {
            Self::Overview => translate(language, "Workspace overview"),
            Self::Providers => translate(language, "Upstream workspace"),
            Self::Models => translate(language, "Model resources"),
            Self::Routing => translate(language, "Routing orchestration"),
            Self::ApiKeys => translate(language, "Client access"),
            Self::Playground => translate(language, "Model connectivity and capability checks"),
        }
    }

    fn icon(self) -> IconGlyph {
        match self {
            Self::Overview => IconGlyph::Overview,
            Self::Providers => IconGlyph::Provider,
            Self::Models => IconGlyph::Model,
            Self::Routing => IconGlyph::Routing,
            Self::ApiKeys => IconGlyph::Key,
            Self::Playground => IconGlyph::Testing,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NavGroup {
    Workbench,
    ModelResources,
    Routing,
    AccessControl,
    Observability,
    System,
}

impl NavGroup {
    const ALL: [Self; 6] = [
        Self::Workbench,
        Self::ModelResources,
        Self::Routing,
        Self::AccessControl,
        Self::Observability,
        Self::System,
    ];

    fn index(self) -> usize {
        match self {
            Self::Workbench => 0,
            Self::ModelResources => 1,
            Self::Routing => 2,
            Self::AccessControl => 3,
            Self::Observability => 4,
            Self::System => 5,
        }
    }

    fn label(self, language: Language) -> &'static str {
        match self {
            Self::Workbench => translate(language, "Workbench"),
            Self::ModelResources => translate(language, "Model resources"),
            Self::Routing => translate(language, "Routing orchestration"),
            Self::AccessControl => translate(language, "Access control"),
            Self::Observability => translate(language, "Observability and operations"),
            Self::System => translate(language, "System settings"),
        }
    }

    fn icon(self) -> IconGlyph {
        match self {
            Self::Workbench => IconGlyph::Monitor,
            Self::ModelResources => IconGlyph::Database,
            Self::Routing => IconGlyph::Routing,
            Self::AccessControl => IconGlyph::Key,
            Self::Observability => IconGlyph::Logs,
            Self::System => IconGlyph::Gear,
        }
    }

    fn subsections(self) -> &'static [NavSubsection] {
        match self {
            Self::Workbench => &[NavSubsection::Overview, NavSubsection::ModelTesting],
            Self::ModelResources => &[NavSubsection::Providers, NavSubsection::Models],
            Self::Routing => &[NavSubsection::RouteRules],
            Self::AccessControl => &[NavSubsection::ApiKeys],
            Self::Observability => &[NavSubsection::LogsUsage],
            Self::System => &[NavSubsection::Preferences, NavSubsection::Connection],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NavSubsection {
    Overview,
    ModelTesting,
    Providers,
    Models,
    RouteRules,
    ApiKeys,
    LogsUsage,
    Preferences,
    Connection,
}

impl NavSubsection {
    fn index(self) -> usize {
        match self {
            Self::Overview => 0,
            Self::ModelTesting => 1,
            Self::Providers => 2,
            Self::Models => 3,
            Self::RouteRules => 4,
            Self::ApiKeys => 5,
            Self::LogsUsage => 6,
            Self::Preferences => 7,
            Self::Connection => 8,
        }
    }

    fn label(self, language: Language) -> &'static str {
        match self {
            Self::Overview => translate(language, "Overview"),
            Self::ModelTesting => translate(language, "Model Testing"),
            Self::Providers => translate(language, "Providers and connections"),
            Self::Models => translate(language, "Model catalog"),
            Self::RouteRules => translate(language, "Route rules"),
            Self::ApiKeys => translate(language, "API Keys"),
            Self::LogsUsage => translate(language, "Logs and usage"),
            Self::Preferences => translate(language, "Preferences"),
            Self::Connection => translate(language, "Gateway connection"),
        }
    }

    fn icon(self) -> IconGlyph {
        match self {
            Self::Overview => IconGlyph::Overview,
            Self::ModelTesting => IconGlyph::Testing,
            Self::Providers => IconGlyph::Database,
            Self::Models => IconGlyph::Model,
            Self::RouteRules => IconGlyph::Routing,
            Self::ApiKeys => IconGlyph::Key,
            Self::LogsUsage => IconGlyph::Logs,
            Self::Preferences => IconGlyph::Gear,
            Self::Connection => IconGlyph::Connection,
        }
    }

    fn section(self) -> Option<AppSection> {
        match self {
            Self::Overview | Self::LogsUsage => Some(AppSection::Overview),
            Self::ModelTesting => Some(AppSection::Playground),
            Self::Providers => Some(AppSection::Providers),
            Self::Models => Some(AppSection::Models),
            Self::RouteRules => Some(AppSection::Routing),
            Self::ApiKeys => Some(AppSection::ApiKeys),
            Self::Preferences | Self::Connection => None,
        }
    }

    fn actions(self) -> &'static [NavAction] {
        match self {
            Self::Overview => &[NavAction::RefreshDashboard, NavAction::GatewayStatus],
            Self::ModelTesting => &[NavAction::ConnectionTest, NavAction::ChatTest],
            Self::Providers => &[
                NavAction::AddProvider,
                NavAction::SyncProviders,
                NavAction::FilterProviders,
            ],
            Self::Models => &[
                NavAction::AddModel,
                NavAction::SyncModels,
                NavAction::FilterModels,
            ],
            Self::RouteRules => &[
                NavAction::NewRoute,
                NavAction::RouteTargets,
                NavAction::ValidateRoutes,
            ],
            Self::ApiKeys => &[NavAction::CreateKey],
            Self::LogsUsage => &[NavAction::RecentRequests, NavAction::Usage],
            Self::Preferences => &[NavAction::OpenPreferences],
            Self::Connection => &[NavAction::OpenConnection],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NavAction {
    RefreshDashboard,
    GatewayStatus,
    ConnectionTest,
    ChatTest,
    AddProvider,
    SyncProviders,
    AddModel,
    SyncModels,
    FilterProviders,
    FilterModels,
    NewRoute,
    RouteTargets,
    ValidateRoutes,
    CreateKey,
    RecentRequests,
    Usage,
    OpenPreferences,
    OpenConnection,
}

impl NavAction {
    fn label(self, language: Language) -> &'static str {
        match self {
            Self::RefreshDashboard => translate(language, "Refresh dashboard"),
            Self::GatewayStatus => translate(language, "Gateway status"),
            Self::ConnectionTest => translate(language, "Connection test"),
            Self::ChatTest => translate(language, "Text and image chat"),
            Self::AddProvider => translate(language, "Add provider"),
            Self::SyncProviders => translate(language, "Sync providers"),
            Self::AddModel => translate(language, "Add model"),
            Self::SyncModels => translate(language, "Sync models"),
            Self::FilterProviders => translate(language, "Filter providers"),
            Self::FilterModels => translate(language, "Search models"),
            Self::NewRoute => translate(language, "New virtual model"),
            Self::RouteTargets => translate(language, "Route targets"),
            Self::ValidateRoutes => translate(language, "Validate routes"),
            Self::CreateKey => translate(language, "Create API key"),
            Self::RecentRequests => translate(language, "Recent requests"),
            Self::Usage => translate(language, "Usage"),
            Self::OpenPreferences => translate(language, "Open preferences"),
            Self::OpenConnection => translate(language, "Open gateway connection"),
        }
    }

    fn icon(self) -> IconGlyph {
        match self {
            Self::RefreshDashboard | Self::SyncProviders | Self::SyncModels => IconGlyph::Refresh,
            Self::GatewayStatus | Self::OpenConnection => IconGlyph::Connection,
            Self::ConnectionTest | Self::ChatTest | Self::ValidateRoutes => IconGlyph::Test,
            Self::AddProvider | Self::AddModel | Self::NewRoute | Self::CreateKey => IconGlyph::Add,
            Self::FilterProviders | Self::FilterModels => IconGlyph::Filter,
            Self::RouteTargets => IconGlyph::Routing,
            Self::RecentRequests | Self::Usage => IconGlyph::Logs,
            Self::OpenPreferences => IconGlyph::Gear,
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum IconGlyph {
    Back,
    Collapse,
    Expand,
    Overview,
    Provider,
    Model,
    Routing,
    Key,
    Testing,
    Language,
    Add,
    Refresh,
    Edit,
    Delete,
    Test,
    Sync,
    Toggle,
    Connection,
    Protocol,
    Load,
    Send,
    Image,
    Clear,
    Remove,
    Gear,
    Audio,
    Monitor,
    Database,
    Logs,
    Filter,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum ModelTestingMode {
    Connection,
    #[default]
    Chat,
}

impl ModelTestingMode {
    fn label(self) -> &'static str {
        match self {
            Self::Connection => "Connection test · minimal tokens",
            Self::Chat => "Text and image chat",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
enum InspectorSelection {
    #[default]
    None,
    NewProvider,
    NewModel,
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
    logs: Option<Value>,
    usage: Option<Value>,
    provider_name: String,
    provider_kind: String,
    provider_base_url: String,
    provider_secret: String,
    provider_filter: String,
    provider_kind_filter: String,
    provider_health_filter: String,
    provider_group_by_kind: bool,
    provider_sort: String,
    model_search: String,
    model_provider_filter: String,
    model_sort: String,
    model_add_provider: String,
    model_add_upstream_id: String,
    model_add_display_name: String,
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
    provider_activity: HashMap<String, String>,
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
            logs: None,
            usage: None,
            provider_name: String::new(),
            provider_kind: "openai_compatible".to_string(),
            provider_base_url: "https://api.openai.com/v1".to_string(),
            provider_secret: String::new(),
            provider_filter: String::new(),
            provider_kind_filter: String::new(),
            provider_health_filter: String::new(),
            provider_group_by_kind: false,
            provider_sort: "name".to_string(),
            model_search: String::new(),
            model_provider_filter: String::new(),
            model_sort: "name".to_string(),
            model_add_provider: String::new(),
            model_add_upstream_id: String::new(),
            model_add_display_name: String::new(),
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
            provider_activity: HashMap::new(),
        }
    }
}

#[derive(Default)]
struct PlaygroundState {
    api_key: String,
    model: String,
    system: String,
    prompt: String,
    mode: ModelTestingMode,
    protocol: PlaygroundProtocol,
    models: Option<Value>,
    images: Vec<SelectedImage>,
    test_result: Option<ModelTestOutcome>,
}

struct SelectedImage {
    name: String,
    payload: ImagePayload,
    preview: egui::TextureHandle,
}

#[derive(Debug, Clone)]
struct ImagePayload {
    mime_type: &'static str,
    bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
struct ModelTestOutcome {
    connection_test: bool,
    status_code: Option<u16>,
    elapsed_ms: u128,
    response: Option<Value>,
    response_text: Option<String>,
    answer: Option<String>,
    error: Option<String>,
}

impl ModelTestOutcome {
    fn succeeded(&self) -> bool {
        self.status_code
            .is_some_and(|status| (200..300).contains(&status))
            && self.error.is_none()
    }
}

struct ModelTestingRequest {
    path: &'static str,
    protocol: PlaygroundProtocol,
    connection_test: bool,
    body: Value,
}

const MODEL_TEST_REQUEST_BYTES_LIMIT: usize = 8 * 1024 * 1024;
const MODEL_TEST_IMAGE_COUNT_LIMIT: usize = 4;

fn validate_request_size(body: &Value) -> Result<()> {
    let encoded = serde_json::to_vec(body).context("failed to encode model testing request")?;
    if encoded.len() > MODEL_TEST_REQUEST_BYTES_LIMIT {
        bail!(
            "Model testing request exceeds the {} byte desktop limit.",
            MODEL_TEST_REQUEST_BYTES_LIMIT
        );
    }
    Ok(())
}

fn image_mime_type(bytes: &[u8]) -> Result<&'static str> {
    let format = image::guess_format(bytes)
        .context("Unsupported image file. Choose a PNG, JPEG, GIF, or WebP image.")?;
    match format {
        ImageFormat::Png => Ok("image/png"),
        ImageFormat::Jpeg => Ok("image/jpeg"),
        ImageFormat::Gif => Ok("image/gif"),
        ImageFormat::WebP => Ok("image/webp"),
        _ => bail!("Unsupported image format. Choose a PNG, JPEG, GIF, or WebP image."),
    }
}

fn decode_image_preview(bytes: &[u8]) -> Result<egui::ColorImage> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .context("failed to identify image preview format")?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let thumbnail = reader
        .decode()
        .context("failed to decode image preview")?
        .thumbnail(320, 240)
        .to_rgba8();
    Ok(egui::ColorImage::from_rgba_unmultiplied(
        [thumbnail.width() as usize, thumbnail.height() as usize],
        thumbnail.as_raw(),
    ))
}

fn image_data_url(image: &ImagePayload) -> Result<String> {
    if image.bytes.is_empty() {
        bail!("Image file is empty.");
    }
    if image.bytes.len() > MODEL_TEST_IMAGE_BYTES_LIMIT {
        bail!(
            "Image exceeds the {} byte per-file limit.",
            MODEL_TEST_IMAGE_BYTES_LIMIT
        );
    }
    let detected_mime = image_mime_type(&image.bytes)?;
    if detected_mime != image.mime_type {
        bail!("Image content type does not match its detected format.");
    }
    let data_url = format!(
        "data:{};base64,{}",
        image.mime_type,
        STANDARD.encode(&image.bytes)
    );
    if data_url.len() > openresponsor_protocol::MAX_RESPONSES_IMAGE_DATA_URL_BYTES {
        bail!(
            "Image data URL exceeds the {} byte API limit.",
            openresponsor_protocol::MAX_RESPONSES_IMAGE_DATA_URL_BYTES
        );
    }
    Ok(data_url)
}

fn model_answer(response: &Value, protocol: PlaygroundProtocol) -> Option<String> {
    fn append_text(value: &Value, output: &mut String) {
        match value {
            Value::String(text) => output.push_str(text),
            Value::Array(parts) => {
                for part in parts {
                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                        output.push_str(text);
                    }
                }
            }
            _ => {}
        }
    }

    let mut answer = String::new();
    match protocol {
        PlaygroundProtocol::Chat => {
            if let Some(choices) = response.get("choices").and_then(Value::as_array) {
                for choice in choices {
                    if let Some(content) = choice.pointer("/message/content") {
                        append_text(content, &mut answer);
                    }
                }
            }
        }
        PlaygroundProtocol::Responses => {
            if let Some(text) = response
                .get("output_text")
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
            {
                answer.push_str(text);
            } else if let Some(output) = response.get("output").and_then(Value::as_array) {
                for item in output {
                    if let Some(content) = item.get("content").and_then(Value::as_array) {
                        for part in content {
                            if let Some(text) = part.get("text").and_then(Value::as_str) {
                                answer.push_str(text);
                            }
                        }
                    }
                }
            }
        }
    }
    (!answer.trim().is_empty()).then_some(answer)
}

fn build_connection_test_request(
    protocol: PlaygroundProtocol,
    model: &str,
) -> Result<ModelTestingRequest> {
    let model = model.trim();
    if model.is_empty() {
        bail!("Select a model before running the connection test.");
    }
    let request = match protocol {
        PlaygroundProtocol::Chat => ModelTestingRequest {
            path: "/v1/chat/completions",
            protocol,
            connection_test: true,
            body: json!({
                "model": model,
                "messages": [{"role": "user", "content": "Reply with OK."}],
                "max_tokens": 1,
            }),
        },
        PlaygroundProtocol::Responses => ModelTestingRequest {
            path: "/v1/responses",
            protocol,
            connection_test: true,
            body: json!({
                "model": model,
                "input": "Reply with OK.",
                "max_output_tokens": 1,
            }),
        },
    };
    validate_request_size(&request.body)?;
    Ok(request)
}

fn build_chat_request(
    protocol: PlaygroundProtocol,
    model: &str,
    system: &str,
    prompt: &str,
    images: &[ImagePayload],
) -> Result<ModelTestingRequest> {
    let model = model.trim();
    if model.is_empty() {
        bail!("Select a model before sending a chat request.");
    }
    if prompt.trim().is_empty() {
        bail!("Enter a message before sending a chat request.");
    }
    if images.len() > MODEL_TEST_IMAGE_COUNT_LIMIT {
        bail!("Select no more than {MODEL_TEST_IMAGE_COUNT_LIMIT} images for one request.");
    }

    let request = match protocol {
        PlaygroundProtocol::Chat => {
            let mut messages = Vec::new();
            if !system.trim().is_empty() {
                messages.push(json!({"role": "system", "content": system}));
            }
            let content = if images.is_empty() {
                json!(prompt)
            } else {
                let mut parts = vec![json!({"type": "text", "text": prompt})];
                for image in images {
                    parts.push(json!({
                        "type": "image_url",
                        "image_url": {"url": image_data_url(image)?},
                    }));
                }
                Value::Array(parts)
            };
            messages.push(json!({"role": "user", "content": content}));
            ModelTestingRequest {
                path: "/v1/chat/completions",
                protocol,
                connection_test: false,
                body: json!({"model": model, "messages": messages}),
            }
        }
        PlaygroundProtocol::Responses => {
            let input = if images.is_empty() {
                json!(prompt)
            } else {
                let mut content = vec![json!({"type": "input_text", "text": prompt})];
                for image in images {
                    content.push(json!({
                        "type": "input_image",
                        "image_url": image_data_url(image)?,
                    }));
                }
                json!([{"role": "user", "content": content}])
            };
            let mut body = json!({"model": model, "input": input});
            if !system.trim().is_empty() {
                body["instructions"] = json!(system);
            }
            ModelTestingRequest {
                path: "/v1/responses",
                protocol,
                connection_test: false,
                body,
            }
        }
    };
    validate_request_size(&request.body)?;
    Ok(request)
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
    LoadDashboard,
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
    CreateModel,
    CreateVirtualModel,
    CreateKey,
    PlaygroundModels,
    PlaygroundRequest,
    ModelTestingConnectionTest,
}

#[derive(Debug)]
struct ApiResult {
    operation: ApiOperation,
    value: Value,
    model_test: Option<ModelTestOutcome>,
}

#[derive(Debug, Clone, Copy)]
enum ApiAuth {
    Admin,
    Client,
}

struct DesktopApp {
    settings: DesktopSettings,
    saved_settings: DesktopSettings,
    settings_path: PathBuf,
    data_dir: String,
    host: String,
    port: String,
    listen_host: String,
    api_base_url: String,
    allow_remote: bool,
    admin_token: String,
    server_bin: String,
    child: Option<Child>,
    status_rx: Option<Receiver<Result<ServiceSnapshot, String>>>,
    snapshot: Option<ServiceSnapshot>,
    busy: bool,
    api_busy: bool,
    api_rx: Option<Receiver<Result<ApiResult, String>>>,
    section: AppSection,
    nav_column_widths: [f32; 3],
    nav_column_collapsed: [bool; 3],
    active_nav_group: NavGroup,
    active_nav_subsection: NavSubsection,
    show_connection: bool,
    show_settings: bool,
    provider_logo_textures: HashMap<String, egui::TextureHandle>,
    management: ManagementState,
    playground: PlaygroundState,
    message: String,
    last_dashboard_refresh: Option<Instant>,
    dashboard_refresh_seconds: u64,
    dashboard_paused: bool,
}

impl DesktopApp {
    fn new(cli: Cli) -> Self {
        let (settings_path, mut settings, settings_error) = load_desktop_settings();
        if let Some(data_dir) = cli.data_dir {
            settings.data_dir = data_dir.to_string_lossy().into_owned();
        } else if settings.data_dir.is_empty() {
            settings.data_dir = default_data_dir().to_string_lossy().into_owned();
        }
        if let Some(host) = cli.host {
            settings.host = host;
        }
        if let Some(port) = cli.port {
            settings.port = port.to_string();
        }
        if let Some(server_bin) = cli.server_bin {
            settings.server_bin = server_bin.to_string_lossy().into_owned();
        }
        let message = settings_error
            .unwrap_or_else(|| "Connect to a gateway or start a local serve process.".to_string());
        let mut nav_column_widths = settings.nav_column_widths;
        if nav_column_widths == default_nav_column_widths() && settings.sidebar_width != 244 {
            nav_column_widths[0] = settings.sidebar_width.clamp(180, 360);
        }
        let nav_column_collapsed = if settings.sidebar_collapsed {
            [true; 3]
        } else {
            settings.nav_column_collapsed
        };
        let saved_settings = settings.clone();
        Self {
            settings_path,
            data_dir: settings.data_dir.clone(),
            host: settings.host.clone(),
            port: settings.port.clone(),
            listen_host: settings.listen_host.clone(),
            api_base_url: settings.api_base_url.clone(),
            allow_remote: settings.allow_remote,
            admin_token: String::new(),
            server_bin: settings.server_bin.clone(),
            child: None,
            status_rx: None,
            snapshot: None,
            busy: false,
            api_busy: false,
            api_rx: None,
            section: AppSection::Overview,
            nav_column_widths: nav_column_widths.map(f32::from),
            nav_column_collapsed,
            active_nav_group: NavGroup::Workbench,
            active_nav_subsection: NavSubsection::Overview,
            show_connection: false,
            show_settings: false,
            provider_logo_textures: HashMap::new(),
            management: ManagementState::default(),
            playground: PlaygroundState::default(),
            message,
            settings,
            saved_settings,
            last_dashboard_refresh: None,
            dashboard_refresh_seconds: 10,
            dashboard_paused: false,
        }
    }

    fn service_url(&self) -> Result<String> {
        if !self.api_base_url.trim().is_empty() {
            return validate_api_base_url(&self.api_base_url);
        }
        let host = validate_host(&self.host)?;
        let port = parse_port(&self.port)?;
        let host = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]")
        } else {
            host.to_string()
        };
        Ok(format!("http://{host}:{port}"))
    }

    fn current_settings(&self) -> DesktopSettings {
        DesktopSettings {
            language: self.settings.language,
            scale_percent: self.settings.scale_percent,
            prefer_graphic_mode: self.settings.prefer_graphic_mode,
            data_dir: self.data_dir.clone(),
            host: self.host.clone(),
            port: self.port.clone(),
            listen_host: self.listen_host.clone(),
            api_base_url: self.api_base_url.clone(),
            server_bin: self.server_bin.clone(),
            allow_remote: self.allow_remote,
            sidebar_collapsed: self.nav_column_collapsed.iter().all(|value| *value),
            sidebar_width: self.nav_column_widths[0]
                .round()
                .clamp(NAV_COLUMN_MIN_WIDTH, NAV_COLUMN_MAX_WIDTH)
                as u16,
            nav_column_widths: self.nav_column_widths.map(|width| {
                width
                    .round()
                    .clamp(NAV_COLUMN_MIN_WIDTH, NAV_COLUMN_MAX_WIDTH) as u16
            }),
            nav_column_collapsed: self.nav_column_collapsed,
        }
    }

    fn write_settings(&mut self, settings: DesktopSettings, announce: bool) {
        let result = (|| -> Result<()> {
            if let Some(parent) = self.settings_path.parent() {
                fs::create_dir_all(parent).context("failed to create desktop settings folder")?;
            }
            let bytes = serde_json::to_vec_pretty(&settings)
                .context("failed to encode desktop settings")?;
            let temporary_path = self.settings_path.with_extension("json.tmp");
            fs::write(&temporary_path, bytes).context("failed to write desktop settings")?;
            fs::rename(&temporary_path, &self.settings_path)
                .context("failed to save desktop settings")?;
            Ok(())
        })();
        match result {
            Ok(()) => {
                self.settings = settings.clone();
                self.saved_settings = settings;
                if announce {
                    self.message = format!(
                        "{} {}.",
                        self.tr("Settings saved to"),
                        self.settings_path.display()
                    );
                }
            }
            Err(error) => self.message = error.to_string(),
        }
    }

    fn save_settings(&mut self) {
        self.write_settings(self.current_settings(), true);
    }

    fn persist_settings_if_changed(&mut self) {
        let current = self.current_settings();
        if current != self.saved_settings {
            self.write_settings(current, false);
        }
    }

    fn tr(&self, english: &'static str) -> &'static str {
        translate(self.settings.language, english)
    }

    fn graphic_mode(&self) -> bool {
        self.settings.prefer_graphic_mode
    }

    fn listen_address(&self) -> Result<String> {
        let host = if self.allow_remote {
            validate_host(&self.listen_host)?
        } else {
            "127.0.0.1"
        };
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
            .env("OPENRESPONSOR_ALLOW_REMOTE", self.allow_remote.to_string())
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

    fn refresh_dashboard(&mut self) {
        if self.api_busy {
            return;
        }
        if self.admin_token.trim().is_empty() {
            self.message = self
                .tr("Enter an admin token in Settings or Connection, then refresh.")
                .to_string();
            return;
        }
        self.refresh_status();
        let base_url = match self.service_url() {
            Ok(value) => value,
            Err(error) => {
                self.message = error.to_string();
                return;
            }
        };
        let token = self.admin_token.clone();
        let (tx, rx) = mpsc::channel();
        self.api_rx = Some(rx);
        self.api_busy = true;
        self.last_dashboard_refresh = Some(Instant::now());
        thread::spawn(move || {
            let result = (|| -> Result<ApiResult> {
                let runtime = tokio::runtime::Runtime::new()
                    .context("failed to create the dashboard refresh runtime")?;
                runtime.block_on(async move {
                    let mut value = serde_json::Map::new();
                    for (key, path) in [
                        ("overview", "/api/v1/overview"),
                        ("providers", "/api/v1/providers"),
                        ("models", "/api/v1/models"),
                        ("virtual_models", "/api/v1/virtual-models"),
                        ("usage", "/api/v1/usage"),
                        ("logs", "/api/v1/logs?limit=10"),
                        ("status", "/api/v1/status"),
                    ] {
                        value.insert(
                            key.to_string(),
                            fetch_json(&base_url, "GET", path, None, &token, ApiAuth::Admin)
                                .await
                                .with_context(|| format!("failed to load dashboard {key}"))?,
                        );
                    }
                    Ok(ApiResult {
                        operation: ApiOperation::LoadDashboard,
                        value: Value::Object(value),
                        model_test: None,
                    })
                })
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
            self.message = "Client API key is required for model testing.".to_string();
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
                Ok(ApiResult {
                    operation,
                    value,
                    model_test: None,
                })
            })()
            .map_err(|error| error.to_string());
            let _ = tx.send(result);
        });
    }

    fn launch_model_test(&mut self, request: ModelTestingRequest, connection_test: bool) {
        if self.api_busy {
            return;
        }
        if self.playground.api_key.trim().is_empty() {
            self.message = self
                .tr("Client API key is required for model testing.")
                .to_string();
            return;
        }
        let base_url = match self.service_url() {
            Ok(value) => value,
            Err(error) => {
                self.message = error.to_string();
                return;
            }
        };
        let token = self.playground.api_key.clone();
        let operation = if connection_test {
            ApiOperation::ModelTestingConnectionTest
        } else {
            ApiOperation::PlaygroundRequest
        };
        let (tx, rx) = mpsc::channel();
        self.api_rx = Some(rx);
        self.api_busy = true;
        thread::spawn(move || {
            let result = (|| -> Result<ApiResult> {
                let runtime = tokio::runtime::Runtime::new()
                    .context("failed to create the model testing runtime")?;
                let outcome = runtime.block_on(fetch_model_test(
                    &base_url,
                    &request,
                    &token,
                    ApiAuth::Client,
                ));
                Ok(ApiResult {
                    operation,
                    value: outcome.response.clone().unwrap_or(Value::Null),
                    model_test: Some(outcome),
                })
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
            ApiOperation::LoadDashboard => {
                self.management.overview = result.value.get("overview").cloned();
                self.management.providers = result.value.get("providers").cloned();
                self.management.models = result.value.get("models").cloned();
                self.management.virtual_models = result.value.get("virtual_models").cloned();
                self.management.usage = result.value.get("usage").cloned();
                self.management.logs = result.value.get("logs").cloned();
                self.management.status = result.value.get("status").cloned();
                self.ensure_selected_virtual_model();
                self.message = self.tr("Dashboard refreshed.").to_string();
                self.refresh_status();
            }
            ApiOperation::LoadProviders => self.management.providers = Some(result.value),
            ApiOperation::LoadModels => self.management.models = Some(result.value),
            ApiOperation::LoadVirtualModels => {
                self.management.virtual_models = Some(result.value);
                self.ensure_selected_virtual_model();
            }
            ApiOperation::LoadKeys => self.management.keys = Some(result.value),
            ApiOperation::LoadStatus => self.management.status = Some(result.value),
            ApiOperation::ProviderAction { name, action } => {
                if action == "update" {
                    self.management.inspector = InspectorSelection::None;
                }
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
                self.management.provider_activity.insert(
                    name.clone(),
                    format!(
                        "{} · {}",
                        action,
                        result
                            .value
                            .get("checked_at")
                            .and_then(Value::as_str)
                            .unwrap_or("just now")
                    ),
                );
                self.message = format!("Provider {name} {action} completed.");
                if action == "sync" {
                    self.management.models = None;
                    self.launch_admin_get(ApiOperation::LoadModels, "/api/v1/models");
                } else if action != "test" {
                    self.management.providers = None;
                    self.launch_admin_get(ApiOperation::LoadProviders, "/api/v1/providers");
                }
            }
            ApiOperation::ModelAction(model) => {
                self.management.models = None;
                self.message = format!("Model action completed for {model}.");
                self.launch_admin_get(ApiOperation::LoadModels, "/api/v1/models");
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
                self.management.inspector = InspectorSelection::None;
                self.message = "Provider created.".to_string();
                self.launch_admin_get(ApiOperation::LoadProviders, "/api/v1/providers");
            }
            ApiOperation::CreateModel => {
                self.management.models = None;
                self.management.inspector = InspectorSelection::None;
                self.message = "Model added.".to_string();
                self.launch_admin_get(ApiOperation::LoadModels, "/api/v1/models");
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
                self.playground.test_result = result.model_test;
                self.message = if self
                    .playground
                    .test_result
                    .as_ref()
                    .is_some_and(ModelTestOutcome::succeeded)
                {
                    self.tr("Model testing chat request completed.").to_string()
                } else {
                    self.tr("Model testing chat request failed.").to_string()
                };
            }
            ApiOperation::ModelTestingConnectionTest => {
                self.playground.test_result = result.model_test;
                self.message = if self
                    .playground
                    .test_result
                    .as_ref()
                    .is_some_and(ModelTestOutcome::succeeded)
                {
                    self.tr("Connection test succeeded.").to_string()
                } else {
                    self.tr("Connection test failed.").to_string()
                };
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

    fn draw_provider_mark(
        &mut self,
        ui: &mut egui::Ui,
        brand: ProviderBrand,
        label: &str,
        graphic_mode: bool,
    ) -> egui::Response {
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(118.0, 38.0), egui::Sense::click());
        let painter = ui.painter();
        let inner = rect.shrink(2.0);
        painter.rect_filled(
            inner,
            egui::CornerRadius::same(7),
            brand.color.gamma_multiply(0.10),
        );
        painter.rect_stroke(
            inner,
            egui::CornerRadius::same(7),
            egui::Stroke::new(1.0_f32, brand.color.gamma_multiply(0.45)),
            egui::StrokeKind::Middle,
        );
        if let Some(svg) = brand.logo {
            let texture = if let Some(texture) = self.provider_logo_textures.get(brand.wordmark) {
                Some(texture.clone())
            } else {
                match egui_extras::image::load_svg_bytes(svg) {
                    Ok(image) => {
                        let texture = ui.ctx().load_texture(
                            format!("provider-logo-{}", brand.wordmark),
                            image,
                            egui::TextureOptions::LINEAR,
                        );
                        self.provider_logo_textures
                            .insert(brand.wordmark.to_string(), texture.clone());
                        Some(texture)
                    }
                    Err(error) => {
                        self.message = format!("Could not load {} logo: {error}", brand.wordmark);
                        None
                    }
                }
            };
            if let Some(texture) = texture {
                let source_size = texture.size_vec2();
                let scale = (inner.width() * 0.88 / source_size.x)
                    .min(inner.height() * 0.78 / source_size.y);
                let image_size = source_size * scale;
                let image_rect = egui::Rect::from_center_size(inner.center(), image_size);
                painter.image(
                    texture.id(),
                    image_rect,
                    egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
                    egui::Color32::WHITE,
                );
            } else {
                paint_icon(painter, inner.shrink(8.0), IconGlyph::Provider, brand.color);
            }
        } else {
            paint_icon(painter, inner.shrink(8.0), IconGlyph::Provider, brand.color);
            if !graphic_mode {
                painter.text(
                    egui::pos2(inner.center().x, inner.bottom() - 5.0),
                    egui::Align2::CENTER_CENTER,
                    brand.wordmark,
                    egui::FontId::proportional(8.0),
                    brand.color,
                );
            }
        }
        response.on_hover_text(label)
    }

    fn draw_card_feedback(
        &self,
        ui: &mut egui::Ui,
        rect: egui::Rect,
        selected: bool,
        accent: egui::Color32,
    ) {
        let hovered = ui.ctx().input(|input| {
            input
                .pointer
                .hover_pos()
                .is_some_and(|pos| rect.contains(pos))
        });
        if hovered || selected {
            ui.painter().rect_stroke(
                rect.shrink(1.0),
                egui::CornerRadius::same(8),
                egui::Stroke::new(
                    if hovered { 2.0_f32 } else { 1.0_f32 },
                    if hovered {
                        accent
                    } else {
                        accent.gamma_multiply(0.65)
                    },
                ),
                egui::StrokeKind::Inside,
            );
        }
    }

    fn draw_sidebar(&mut self, ui: &mut egui::Ui, widths: [f32; 3], collapsed: [bool; 3]) {
        let column_height = ui.available_height().max(160.0);
        ui.horizontal(|ui| {
            self.draw_nav_group_column(ui, widths[0], column_height, collapsed[0]);
            self.draw_nav_separator(ui, column_height, 0, collapsed[0], collapsed[1]);
            self.draw_nav_subsection_column(ui, widths[1], column_height, collapsed[1]);
            self.draw_nav_separator(ui, column_height, 1, collapsed[1], collapsed[2]);
            self.draw_nav_action_column(ui, widths[2], column_height, collapsed[2]);
        });
    }

    fn draw_nav_column_header(
        &mut self,
        ui: &mut egui::Ui,
        index: usize,
        title: &'static str,
        collapsed: bool,
    ) {
        ui.horizontal(|ui| {
            if !collapsed {
                ui.strong(self.tr(title));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let label = if collapsed {
                    self.tr("Expand column")
                } else {
                    self.tr("Collapse column")
                };
                if icon_button(
                    ui,
                    if collapsed {
                        IconGlyph::Expand
                    } else {
                        IconGlyph::Collapse
                    },
                    label,
                )
                .clicked()
                {
                    self.nav_column_collapsed[index] = !collapsed;
                }
            });
        });
    }

    fn draw_nav_group_column(
        &mut self,
        ui: &mut egui::Ui,
        width: f32,
        height: f32,
        collapsed: bool,
    ) {
        let language = self.settings.language;
        let selected = self.active_nav_group;
        egui::Frame::new()
            .fill(egui::Color32::from_rgb(15, 24, 39))
            .stroke(egui::Stroke::new(
                1.0_f32,
                egui::Color32::from_rgb(46, 70, 98),
            ))
            .inner_margin(egui::Margin::same(7))
            .show(ui, |ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2((width - 14.0).max(120.0), (height - 14.0).max(120.0)),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        self.draw_nav_column_header(ui, 0, "Workspaces", collapsed);
                        egui::ScrollArea::vertical()
                            .id_salt("navigation-groups")
                            .show(ui, |ui| {
                                if collapsed {
                                    for group in NavGroup::ALL {
                                        if self
                                            .draw_nav_icon_tile(
                                                ui,
                                                &format!("collapsed-group-{}", group.index()),
                                                group.label(language),
                                                group.icon(),
                                                selected == group,
                                                icon_color(group.icon()),
                                            )
                                            .clicked()
                                        {
                                            self.activate_nav_group(group);
                                        }
                                    }
                                } else {
                                    ui.horizontal_wrapped(|ui| {
                                        let tile_width =
                                            ((ui.available_width() - 8.0) / 2.0).max(62.0);
                                        for group in NavGroup::ALL {
                                            if self
                                                .draw_nav_tile(
                                                    ui,
                                                    tile_width,
                                                    76.0,
                                                    &format!("group-{}", group.index()),
                                                    group.label(language),
                                                    group.icon(),
                                                    selected == group,
                                                    icon_color(group.icon()),
                                                )
                                                .clicked()
                                            {
                                                self.activate_nav_group(group);
                                            }
                                        }
                                    });
                                }
                            });
                    },
                );
            });
    }

    fn draw_nav_subsection_column(
        &mut self,
        ui: &mut egui::Ui,
        width: f32,
        height: f32,
        collapsed: bool,
    ) {
        let language = self.settings.language;
        let group = self.active_nav_group;
        let selected = self.active_nav_subsection;
        egui::Frame::new()
            .fill(egui::Color32::from_rgb(18, 29, 47))
            .stroke(egui::Stroke::new(
                1.0_f32,
                egui::Color32::from_rgb(56, 80, 111),
            ))
            .inner_margin(egui::Margin::same(7))
            .show(ui, |ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2((width - 14.0).max(120.0), (height - 14.0).max(120.0)),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        self.draw_nav_column_header(ui, 1, "Functions", collapsed);
                        egui::ScrollArea::vertical()
                            .id_salt("navigation-subsections")
                            .show(ui, |ui| {
                                if collapsed {
                                    for subsection in group.subsections().iter().copied() {
                                        if self
                                            .draw_nav_icon_tile(
                                                ui,
                                                &format!(
                                                    "collapsed-subsection-{}",
                                                    subsection.index()
                                                ),
                                                subsection.label(language),
                                                subsection.icon(),
                                                selected == subsection,
                                                icon_color(subsection.icon()),
                                            )
                                            .clicked()
                                        {
                                            self.select_nav_subsection(subsection);
                                        }
                                    }
                                } else {
                                    ui.horizontal_wrapped(|ui| {
                                        let tile_width =
                                            ((ui.available_width() - 8.0) / 2.0).max(62.0);
                                        for subsection in group.subsections().iter().copied() {
                                            if self
                                                .draw_nav_tile(
                                                    ui,
                                                    tile_width,
                                                    76.0,
                                                    &format!("subsection-{}", subsection.index()),
                                                    subsection.label(language),
                                                    subsection.icon(),
                                                    selected == subsection,
                                                    icon_color(subsection.icon()),
                                                )
                                                .clicked()
                                            {
                                                self.select_nav_subsection(subsection);
                                            }
                                        }
                                    });
                                }
                            });
                    },
                );
            });
    }

    fn draw_nav_action_column(
        &mut self,
        ui: &mut egui::Ui,
        width: f32,
        height: f32,
        collapsed: bool,
    ) {
        let language = self.settings.language;
        let subsection = self.active_nav_subsection;
        egui::Frame::new()
            .fill(egui::Color32::from_rgb(21, 34, 54))
            .stroke(egui::Stroke::new(
                1.0_f32,
                egui::Color32::from_rgb(65, 91, 124),
            ))
            .inner_margin(egui::Margin::same(7))
            .show(ui, |ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2((width - 14.0).max(120.0), (height - 14.0).max(120.0)),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        self.draw_nav_column_header(ui, 2, "Actions", collapsed);
                        egui::ScrollArea::vertical()
                            .id_salt("navigation-actions")
                            .show(ui, |ui| {
                                if collapsed {
                                    for action in subsection.actions().iter().copied() {
                                        if self
                                            .draw_nav_icon_tile(
                                                ui,
                                                &format!(
                                                    "collapsed-action-{}-{}",
                                                    subsection.index(),
                                                    action as u8
                                                ),
                                                action.label(language),
                                                action.icon(),
                                                false,
                                                icon_color(action.icon()),
                                            )
                                            .clicked()
                                        {
                                            self.execute_nav_action(action);
                                        }
                                    }
                                } else {
                                    ui.horizontal_wrapped(|ui| {
                                        let tile_width =
                                            ((ui.available_width() - 8.0) / 2.0).max(62.0);
                                        for action in subsection.actions().iter().copied() {
                                            if self
                                                .draw_nav_tile(
                                                    ui,
                                                    tile_width,
                                                    82.0,
                                                    &format!(
                                                        "action-{}-{}",
                                                        subsection.index(),
                                                        action as u8
                                                    ),
                                                    action.label(language),
                                                    action.icon(),
                                                    false,
                                                    icon_color(action.icon()),
                                                )
                                                .clicked()
                                            {
                                                self.execute_nav_action(action);
                                            }
                                        }
                                    });
                                }
                            });
                    },
                );
            });
    }

    fn draw_nav_icon_tile(
        &self,
        ui: &mut egui::Ui,
        id: &str,
        label: &str,
        icon: IconGlyph,
        selected: bool,
        accent: egui::Color32,
    ) -> egui::Response {
        ui.push_id(id, |ui| {
            let width = ui.available_width().clamp(40.0, 52.0);
            let (rect, response) =
                ui.allocate_exact_size(egui::vec2(width, 48.0), egui::Sense::click());
            let hovered = response.hovered();
            let focused = response.has_focus();
            let fill = if selected {
                accent.gamma_multiply(0.34)
            } else if hovered {
                egui::Color32::from_rgb(42, 71, 104)
            } else {
                egui::Color32::from_rgb(26, 43, 67)
            };
            ui.painter()
                .rect_filled(rect.shrink(2.0), egui::CornerRadius::same(4), fill);
            ui.painter().rect_stroke(
                rect.shrink(2.0),
                egui::CornerRadius::same(4),
                egui::Stroke::new(
                    if focused { 2.0_f32 } else { 1.0_f32 },
                    if focused || selected || hovered {
                        accent
                    } else {
                        egui::Color32::from_rgb(69, 99, 133)
                    },
                ),
                egui::StrokeKind::Inside,
            );
            paint_icon(
                ui.painter(),
                rect.shrink(12.0),
                icon,
                accent.gamma_multiply(if hovered || focused { 1.25 } else { 1.0 }),
            );
            response.on_hover_text(label)
        })
        .inner
    }

    fn draw_nav_separator(
        &mut self,
        ui: &mut egui::Ui,
        height: f32,
        separator_index: usize,
        left_collapsed: bool,
        right_collapsed: bool,
    ) {
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(NAV_SEPARATOR_WIDTH, height), egui::Sense::drag());
        let hovered = response.hovered() || response.dragged();
        ui.painter().rect_filled(
            rect.shrink2(egui::vec2(2.0, 0.0)),
            egui::CornerRadius::same(2),
            if hovered {
                egui::Color32::from_rgb(85, 175, 240)
            } else {
                egui::Color32::from_rgb(47, 72, 101)
            },
        );
        if response.dragged() && !left_collapsed && !right_collapsed {
            let delta = ui.input(|input| input.pointer.delta().x);
            let left = (self.nav_column_widths[separator_index] + delta)
                .clamp(NAV_COLUMN_MIN_WIDTH, NAV_COLUMN_MAX_WIDTH);
            let right = (self.nav_column_widths[separator_index + 1] - delta)
                .clamp(NAV_COLUMN_MIN_WIDTH, NAV_COLUMN_MAX_WIDTH);
            self.nav_column_widths[separator_index] = left;
            self.nav_column_widths[separator_index + 1] = right;
        }
        response.on_hover_text(if left_collapsed || right_collapsed {
            self.tr("Expand columns to resize")
        } else {
            self.tr("Drag to resize columns")
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_nav_tile(
        &self,
        ui: &mut egui::Ui,
        width: f32,
        height: f32,
        id: &str,
        label: &str,
        icon: IconGlyph,
        selected: bool,
        accent: egui::Color32,
    ) -> egui::Response {
        ui.push_id(id, |ui| {
            let (rect, response) =
                ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::click());
            let hovered = response.hovered();
            let focused = response.has_focus();
            let fill = if selected {
                accent.gamma_multiply(0.34)
            } else if hovered {
                egui::Color32::from_rgb(42, 71, 104)
            } else {
                egui::Color32::from_rgb(26, 43, 67)
            };
            ui.painter()
                .rect_filled(rect.shrink(2.0), egui::CornerRadius::same(4), fill);
            ui.painter().rect_stroke(
                rect.shrink(2.0),
                egui::CornerRadius::same(4),
                egui::Stroke::new(
                    if focused { 2.0_f32 } else { 1.0_f32 },
                    if focused {
                        egui::Color32::from_rgb(133, 222, 255)
                    } else if selected || hovered {
                        accent
                    } else {
                        egui::Color32::from_rgb(69, 99, 133)
                    },
                ),
                egui::StrokeKind::Inside,
            );
            let icon_size = (height * 0.38).clamp(22.0, 34.0);
            let icon_rect = egui::Rect::from_center_size(
                egui::pos2(rect.center().x, rect.top() + icon_size * 0.72),
                egui::vec2(icon_size, icon_size),
            );
            paint_icon(
                ui.painter(),
                icon_rect,
                icon,
                accent.gamma_multiply(if hovered || focused { 1.25 } else { 1.0 }),
            );
            ui.painter().text(
                egui::pos2(rect.center().x, rect.bottom() - 15.0),
                egui::Align2::CENTER_CENTER,
                label,
                egui::FontId::proportional(11.0),
                if selected || hovered {
                    egui::Color32::from_rgb(245, 249, 255)
                } else {
                    egui::Color32::from_rgb(190, 207, 229)
                },
            );
            response.on_hover_text(label)
        })
        .inner
    }

    fn activate_nav_group(&mut self, group: NavGroup) {
        self.active_nav_group = group;
        if let Some(subsection) = group.subsections().first().copied() {
            self.active_nav_subsection = subsection;
            if let Some(section) = subsection.section() {
                self.select_section(section);
            }
        }
    }

    fn select_section(&mut self, section: AppSection) {
        self.section = section;
        let (group, subsection) = match section {
            AppSection::Overview => (NavGroup::Workbench, NavSubsection::Overview),
            AppSection::Providers => (NavGroup::ModelResources, NavSubsection::Providers),
            AppSection::Models => (NavGroup::ModelResources, NavSubsection::Models),
            AppSection::Routing => (NavGroup::Routing, NavSubsection::RouteRules),
            AppSection::ApiKeys => (NavGroup::AccessControl, NavSubsection::ApiKeys),
            AppSection::Playground => (NavGroup::Workbench, NavSubsection::ModelTesting),
        };
        self.active_nav_group = group;
        self.active_nav_subsection = subsection;
        if section == AppSection::Routing {
            self.management.inspector = InspectorSelection::None;
        }
    }

    fn select_nav_subsection(&mut self, subsection: NavSubsection) {
        self.active_nav_subsection = subsection;
        for group in NavGroup::ALL {
            if group.subsections().contains(&subsection) {
                self.active_nav_group = group;
                break;
            }
        }
        if let Some(section) = subsection.section() {
            self.select_section(section);
        }
        match subsection {
            NavSubsection::Preferences => {
                self.show_settings = true;
                self.show_connection = false;
                self.management.inspector = InspectorSelection::None;
            }
            NavSubsection::Connection => {
                self.show_connection = true;
                self.show_settings = false;
                self.management.inspector = InspectorSelection::None;
            }
            _ => {}
        }
    }

    fn execute_nav_action(&mut self, action: NavAction) {
        match action {
            NavAction::RefreshDashboard => {
                self.select_section(AppSection::Overview);
                self.dashboard_paused = false;
                self.refresh_dashboard();
            }
            NavAction::GatewayStatus => {
                self.select_section(AppSection::Overview);
                self.refresh_status();
            }
            NavAction::ConnectionTest => {
                self.select_nav_subsection(NavSubsection::ModelTesting);
                self.playground.mode = ModelTestingMode::Connection;
            }
            NavAction::ChatTest => {
                self.select_nav_subsection(NavSubsection::ModelTesting);
                self.playground.mode = ModelTestingMode::Chat;
            }
            NavAction::AddProvider => {
                self.select_nav_subsection(NavSubsection::Providers);
                self.management.inspector = InspectorSelection::NewProvider;
            }
            NavAction::SyncProviders => {
                self.select_nav_subsection(NavSubsection::Providers);
                self.launch_admin_get(ApiOperation::LoadProviders, "/api/v1/providers");
                self.launch_admin_get(ApiOperation::LoadModels, "/api/v1/models");
            }
            NavAction::AddModel => {
                self.select_nav_subsection(NavSubsection::Models);
                self.management.inspector = InspectorSelection::NewModel;
            }
            NavAction::SyncModels => {
                self.select_nav_subsection(NavSubsection::Models);
                self.launch_admin_get(ApiOperation::LoadModels, "/api/v1/models");
            }
            NavAction::FilterProviders => {
                self.select_nav_subsection(NavSubsection::Providers);
            }
            NavAction::FilterModels => {
                self.select_nav_subsection(NavSubsection::Models);
            }
            NavAction::NewRoute => {
                self.select_nav_subsection(NavSubsection::RouteRules);
                self.management.inspector = InspectorSelection::NewVirtualModel;
            }
            NavAction::RouteTargets => {
                self.select_nav_subsection(NavSubsection::RouteRules);
            }
            NavAction::ValidateRoutes => {
                self.select_nav_subsection(NavSubsection::RouteRules);
                self.validate_selected_routing();
            }
            NavAction::CreateKey => {
                self.select_nav_subsection(NavSubsection::ApiKeys);
            }
            NavAction::RecentRequests | NavAction::Usage => {
                self.select_nav_subsection(NavSubsection::LogsUsage);
                self.dashboard_paused = false;
                self.refresh_dashboard();
            }
            NavAction::OpenPreferences => {
                self.select_nav_subsection(NavSubsection::Preferences);
            }
            NavAction::OpenConnection => {
                self.select_nav_subsection(NavSubsection::Connection);
            }
        }
    }

    fn draw_topbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            draw_icon(ui, self.section.icon(), 18.0);
            ui.strong(
                egui::RichText::new(self.section.label(self.settings.language))
                    .color(egui::Color32::from_rgb(238, 244, 255)),
            );
            ui.small(
                egui::RichText::new(self.section.eyebrow(self.settings.language))
                    .color(egui::Color32::from_rgb(147, 166, 191)),
            );
            ui.separator();
            let health_text = self
                .snapshot
                .as_ref()
                .map(|snapshot| format!("● {}", snapshot.health))
                .unwrap_or_else(|| format!("○ {}", self.tr("Offline")));
            let health_color = self
                .snapshot
                .as_ref()
                .map_or(egui::Color32::GRAY, |snapshot| {
                    if snapshot.health_ok {
                        egui::Color32::from_rgb(70, 220, 145)
                    } else {
                        egui::Color32::from_rgb(250, 110, 120)
                    }
                });
            ui.colored_label(health_color, health_text);
            ui.small(
                egui::RichText::new(format!(
                    "{} · {} {}",
                    if self.child.is_some() {
                        self.tr("Local serve running")
                    } else {
                        self.tr("Connected service")
                    },
                    self.tr("admin"),
                    self.snapshot
                        .as_ref()
                        .map(|snapshot| snapshot.admin_status.as_str())
                        .unwrap_or("not checked")
                ))
                .color(egui::Color32::from_rgb(177, 193, 214)),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if icon_button(
                    ui,
                    IconGlyph::Connection,
                    self.tr("Open gateway connection"),
                )
                .clicked()
                {
                    self.show_connection = !self.show_connection;
                }
                if icon_button(ui, IconGlyph::Refresh, self.tr("Refresh status")).clicked() {
                    self.refresh_status();
                }
                if self.child.is_some() {
                    if icon_button(ui, IconGlyph::Toggle, self.tr("Stop serve")).clicked() {
                        self.stop_server();
                    }
                } else if icon_button(ui, IconGlyph::Toggle, self.tr("Start serve")).clicked() {
                    self.start_server();
                }
            });
        });
    }

    fn draw_connection_panel(&mut self, ui: &mut egui::Ui) {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            egui::Grid::new("connection-grid")
                .num_columns(4)
                .spacing([10.0, 6.0])
                .show(ui, |ui| {
                    ui.label(self.tr("Data directory"));
                    ui.text_edit_singleline(&mut self.data_dir);
                    ui.label(self.tr("Server"));
                    ui.text_edit_singleline(&mut self.server_bin);
                    ui.end_row();
                    ui.label(self.tr("Address"));
                    ui.text_edit_singleline(&mut self.host);
                    ui.label(self.tr("Port"));
                    ui.text_edit_singleline(&mut self.port);
                    ui.end_row();
                    ui.label(self.tr("Admin token"));
                    ui.add_sized(
                        [260.0, 22.0],
                        egui::TextEdit::singleline(&mut self.admin_token).password(true),
                    );
                    ui.label(self.tr("Gateway"));
                    ui.monospace(self.service_url().unwrap_or_else(|_| "invalid".to_string()));
                    ui.end_row();
                });
            ui.horizontal(|ui| {
                if graphic_button(
                    ui,
                    self.graphic_mode(),
                    IconGlyph::Add,
                    self.tr("Initialize data dir"),
                )
                .clicked()
                {
                    self.initialize_data_dir();
                }
                if graphic_button(
                    ui,
                    self.graphic_mode(),
                    IconGlyph::Connection,
                    self.tr("Open Web UI helper"),
                )
                .clicked()
                {
                    self.open_url("/");
                }
            });
        });
    }

    fn draw_inspector(&mut self, ui: &mut egui::Ui) {
        match self.management.inspector.clone() {
            InspectorSelection::None => {}
            InspectorSelection::NewProvider => self.draw_new_provider_inspector(ui),
            InspectorSelection::NewModel => self.draw_new_model_inspector(ui),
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
        ui.text_edit_singleline(&mut self.management.provider_name)
            .on_hover_text(self.tr("Stable provider identifier"));
        ui.text_edit_singleline(&mut self.management.provider_base_url);
        egui::ComboBox::from_id_salt("new-provider-kind")
            .selected_text(&self.management.provider_kind)
            .show_ui(ui, |ui| {
                for kind in ["openai_compatible", "anthropic", "gemini", "azure_openai"] {
                    ui.selectable_value(&mut self.management.provider_kind, kind.to_string(), kind);
                }
            });
        let brand = provider_brand(
            &self.management.provider_name,
            &self.management.provider_kind,
            &self.management.provider_base_url,
        );
        let provider_name = self.management.provider_name.clone();
        let graphic_mode = self.graphic_mode();
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal(|ui| {
                self.draw_provider_mark(ui, brand, &provider_name, graphic_mode);
                ui.vertical(|ui| {
                    ui.strong(if provider_name.is_empty() {
                        self.tr("Provider")
                    } else {
                        &provider_name
                    });
                    protocol_pill(
                        ui,
                        protocol_badge(
                            &self.management.provider_kind,
                            &self.management.provider_name,
                            &self.management.provider_base_url,
                        ),
                        graphic_mode,
                    );
                });
            });
        });
        ui.add(egui::TextEdit::singleline(&mut self.management.provider_secret).password(true));
        if graphic_button(
            ui,
            self.graphic_mode(),
            IconGlyph::Add,
            self.tr("Create provider"),
        )
        .clicked()
        {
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

    fn draw_new_model_inspector(&mut self, ui: &mut egui::Ui) {
        let providers = self
            .management
            .providers
            .as_ref()
            .map(|value| {
                data_array(value)
                    .iter()
                    .map(|provider| string_field(provider, "name"))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if providers.is_empty() {
            draw_empty_state(
                ui,
                self.tr("No providers loaded"),
                self.tr("Create or refresh a provider before adding a model."),
            );
            return;
        }
        egui::ComboBox::from_id_salt("new-model-provider")
            .selected_text(if self.management.model_add_provider.is_empty() {
                self.tr("Select a provider")
            } else {
                &self.management.model_add_provider
            })
            .show_ui(ui, |ui| {
                for provider in &providers {
                    ui.selectable_value(
                        &mut self.management.model_add_provider,
                        provider.clone(),
                        provider,
                    );
                }
            });
        if let Some(provider) = self.find_provider(&self.management.model_add_provider) {
            let name = string_field(&provider, "name");
            let brand = provider_brand(
                &name,
                &string_field(&provider, "kind"),
                &string_field(&provider, "base_url"),
            );
            ui.horizontal(|ui| {
                self.draw_provider_mark(ui, brand, &name, self.graphic_mode());
                ui.vertical(|ui| {
                    ui.strong(&name);
                    ui.small(string_field(&provider, "base_url"));
                    let protocol = protocol_badge(
                        &string_field(&provider, "kind"),
                        &name,
                        &string_field(&provider, "base_url"),
                    );
                    protocol_pill(ui, protocol, self.graphic_mode());
                });
            });
        }
        ui.text_edit_singleline(&mut self.management.model_add_upstream_id)
            .on_hover_text(self.tr("Model ID"));
        ui.text_edit_singleline(&mut self.management.model_add_display_name);
        if graphic_button(
            ui,
            self.graphic_mode(),
            IconGlyph::Add,
            self.tr("Add model"),
        )
        .clicked()
        {
            let provider = self.management.model_add_provider.trim().to_string();
            let upstream_id = self.management.model_add_upstream_id.trim().to_string();
            if provider.is_empty() || upstream_id.is_empty() {
                self.message = self
                    .tr("Choose a provider and enter a model ID.")
                    .to_string();
            } else {
                let mut body = json!({
                    "provider": provider,
                    "upstream_id": upstream_id,
                });
                let display_name = self.management.model_add_display_name.trim();
                if !display_name.is_empty() {
                    body["display_name"] = json!(display_name);
                }
                self.launch_admin_action(
                    ApiOperation::CreateModel,
                    "POST",
                    "/api/v1/models".to_string(),
                    Some(body),
                );
            }
        }
    }

    fn draw_new_virtual_inspector(&mut self, ui: &mut egui::Ui) {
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
        if graphic_button(
            ui,
            self.graphic_mode(),
            IconGlyph::Add,
            self.tr("Create virtual model"),
        )
        .clicked()
        {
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
            ui.label(self.tr("Provider is no longer present. Refresh the provider list."));
            return;
        };
        let kind = string_field(&provider, "kind");
        let base_url = string_field(&provider, "base_url");
        let brand = provider_brand(name, &kind, &base_url);
        ui.horizontal(|ui| {
            self.draw_provider_mark(ui, brand, name, self.graphic_mode());
            ui.vertical(|ui| {
                ui.heading(name);
                protocol_pill(
                    ui,
                    protocol_badge(&kind, name, &base_url),
                    self.graphic_mode(),
                );
            });
        });
        ui.label(format!(
            "{} · {} {} · {} {}",
            string_field(&provider, "kind"),
            self.provider_model_count(name),
            self.tr("models"),
            Self::provider_credential_count(&provider),
            self.tr("credentials")
        ));
        ui.text_edit_singleline(&mut self.management.provider_edit_display);
        ui.text_edit_singleline(&mut self.management.provider_edit_base_url);
        let enabled_label = self.tr("Enabled");
        ui.checkbox(&mut self.management.provider_edit_enabled, enabled_label);
        let health = self
            .management
            .provider_health
            .get(name)
            .cloned()
            .unwrap_or_else(|| self.tr("Not tested").to_string());
        ui.colored_label(
            status_color(health == "Healthy"),
            format!("{}: {health}", self.tr("Health")),
        );
        ui.horizontal(|ui| {
            if graphic_button(
                ui,
                self.graphic_mode(),
                IconGlyph::Test,
                self.tr("Save changes"),
            )
            .clicked()
            {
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
            if graphic_button(ui, self.graphic_mode(), IconGlyph::Test, self.tr("Test")).clicked() {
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
            if graphic_button(ui, self.graphic_mode(), IconGlyph::Sync, self.tr("Sync")).clicked() {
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
        ui.label(self.tr("Redacted provider settings"));
        render_json(
            ui,
            self.tr("Configuration"),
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
            ui.label(self.tr("Model is no longer present. Refresh the model list."));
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
                self.tr("Enabled")
            } else {
                self.tr("Disabled")
            },
        );
        ui.label(format!(
            "{}: {}",
            self.tr("Context window"),
            format_optional(model.get("context_window"))
        ));
        ui.label(format!(
            "{}: {}",
            self.tr("Max output"),
            format_optional(model.get("max_output_tokens"))
        ));
        render_json(
            ui,
            self.tr("Capabilities and pricing"),
            &json!({
                "capabilities": model.get("capabilities"),
                "pricing": model.get("pricing"),
                "source": model.get("source"),
            }),
        );
        if graphic_button(
            ui,
            self.graphic_mode(),
            IconGlyph::Toggle,
            if bool_field(&model, "enabled") {
                self.tr("Disable model")
            } else {
                self.tr("Enable model")
            },
        )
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
            ui.label(self.tr("Virtual model is no longer present. Refresh routing."));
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
        let enabled_label = self.tr("Enabled");
        ui.checkbox(&mut self.management.virtual_edit_enabled, enabled_label);
        let targets = model
            .get("targets")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        ui.label(format!("{targets} {}", self.tr("route target(s)")));
        if graphic_button(
            ui,
            self.graphic_mode(),
            IconGlyph::Test,
            self.tr("Save virtual model"),
        )
        .clicked()
        {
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
            ui.label(self.tr("Routing validation"));
            if self.management.routing_validation.is_empty() {
                ui.colored_label(status_color(true), self.tr("No conflicts detected."));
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
            ui.label(self.tr("Route target is no longer present. Refresh routing."));
            return;
        };
        ui.heading(self.tr("Route target"));
        ui.strong(string_field(&target, "model_id"));
        ui.label(format!("{}: {virtual_name}", self.tr("Virtual model")));
        ui.add(
            egui::TextEdit::singleline(&mut self.management.route_edit_priority)
                .hint_text("Priority"),
        );
        ui.add(
            egui::TextEdit::singleline(&mut self.management.route_edit_weight).hint_text("Weight"),
        );
        let enabled_label = self.tr("Enabled");
        ui.checkbox(&mut self.management.route_edit_enabled, enabled_label);
        ui.label(self.tr("Conditions"));
        render_json(
            ui,
            self.tr("Condition schema"),
            target.get("conditions").unwrap_or(&Value::Null),
        );
        render_json(
            ui,
            self.tr("Static constraints"),
            target.get("constraints").unwrap_or(&Value::Null),
        );
        ui.horizontal(|ui| {
            if graphic_button(
                ui,
                self.graphic_mode(),
                IconGlyph::Test,
                self.tr("Save target"),
            )
            .clicked()
            {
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
            if graphic_button(
                ui,
                self.graphic_mode(),
                IconGlyph::Delete,
                self.tr("Delete target"),
            )
            .clicked()
            {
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
            ui.label(
                self.tr("Workspace health, routing inventory and recent control-plane activity."),
            );
            let pause_label = self.tr("Pause refresh");
            ui.checkbox(&mut self.dashboard_paused, pause_label);
            egui::ComboBox::from_id_salt("dashboard-refresh-rate")
                .selected_text(format!("{}s", self.dashboard_refresh_seconds))
                .show_ui(ui, |ui| {
                    for seconds in [5_u64, 10, 30, 60] {
                        ui.selectable_value(
                            &mut self.dashboard_refresh_seconds,
                            seconds,
                            format!("{seconds}s"),
                        );
                    }
                });
            if graphic_button_enabled(
                ui,
                self.graphic_mode(),
                !self.api_busy,
                IconGlyph::Refresh,
                self.tr("Refresh dashboard"),
            )
            .clicked()
            {
                self.refresh_dashboard();
            }
        });
        let Some(value) = self.management.overview.clone() else {
            draw_empty_state(
                ui,
                self.tr("Waiting for dashboard data"),
                self.tr("Enter an admin token in Settings or Connection, then refresh."),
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
                    match key {
                        "providers" => self.tr("Providers"),
                        "models" => self.tr("Models"),
                        "virtual_models" => self.tr("Virtual models"),
                        _ => self.tr("API keys"),
                    },
                    counts
                        .and_then(|items| items.get(key))
                        .map(format_value)
                        .unwrap_or_else(|| "0".to_string()),
                    egui::Color32::from_rgb(80, 120, 210),
                );
            }
        });
        ui.add_space(12.0);
        ui.columns(3, |columns| {
            egui::Frame::group(columns[0].style()).show(&mut columns[0], |ui| {
                ui.strong(self.tr("Usage summary"));
                let summary = self
                    .management
                    .usage
                    .as_ref()
                    .and_then(|usage| usage.get("summary"))
                    .cloned()
                    .unwrap_or_else(|| value.get("usage").cloned().unwrap_or(Value::Null));
                for (label, field) in [
                    (self.tr("Requests"), "requests"),
                    (self.tr("Input tokens"), "input_tokens"),
                    (self.tr("Output tokens"), "output_tokens"),
                    (self.tr("Cost (micros)"), "cost_micros"),
                ] {
                    metric_pill(ui, label, format_optional(summary.get(field)));
                }
            });
            egui::Frame::group(columns[1].style()).show(&mut columns[1], |ui| {
                ui.strong(self.tr("Provider health"));
                let providers = self
                    .management
                    .providers
                    .as_ref()
                    .map(|data| data_array(data).to_vec())
                    .unwrap_or_default();
                if providers.is_empty() {
                    ui.label(self.tr("No providers loaded"));
                }
                for provider in providers.iter().take(6) {
                    let name = string_field(provider, "name");
                    let state = self
                        .management
                        .provider_health
                        .get(&name)
                        .cloned()
                        .unwrap_or_else(|| {
                            if bool_field(provider, "enabled") {
                                self.tr("Configured").to_string()
                            } else {
                                self.tr("Disabled").to_string()
                            }
                        });
                    ui.horizontal(|ui| {
                        ui.label(name);
                        ui.colored_label(
                            status_color(state == "Healthy" || state == "Configured"),
                            state,
                        );
                    });
                }
            });
            egui::Frame::group(columns[2].style()).show(&mut columns[2], |ui| {
                ui.strong(self.tr("Gateway readiness"));
                if let Some(snapshot) = self.snapshot.as_ref() {
                    ui.colored_label(
                        status_color(snapshot.health_ok),
                        format!("Health: {}", snapshot.health),
                    );
                    ui.colored_label(
                        status_color(snapshot.ready_ok),
                        format!("Ready: {}", snapshot.ready),
                    );
                    ui.label(format!("Admin: {}", snapshot.admin_status));
                } else {
                    ui.label(self.tr("Status has not been checked."));
                }
            });
        });
        ui.add_space(12.0);
        ui.columns(2, |columns| {
            egui::Frame::group(columns[0].style()).show(&mut columns[0], |ui| {
                ui.strong(self.tr("Routing targets"));
                let virtual_models = self
                    .management
                    .virtual_models
                    .as_ref()
                    .map(|data| data_array(data).to_vec())
                    .unwrap_or_default();
                for virtual_model in virtual_models.iter().take(8) {
                    let name = string_field(virtual_model, "id");
                    let targets = virtual_model
                        .get("targets")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    ui.horizontal(|ui| {
                        ui.strong(name);
                        ui.label(format!("{} {}", targets.len(), self.tr("targets")));
                    });
                    for target in targets.iter().take(4) {
                        ui.label(format!(
                            "  {} · p{} · {}",
                            string_field(target, "model_id"),
                            string_field_or(target, "priority", "?"),
                            if bool_field(target, "enabled") {
                                self.tr("enabled")
                            } else {
                                self.tr("disabled")
                            },
                        ));
                    }
                }
                if virtual_models.is_empty() {
                    ui.label(self.tr("No virtual models loaded"));
                }
            });
            egui::Frame::group(columns[1].style()).show(&mut columns[1], |ui| {
                ui.strong(self.tr("Recent requests"));
                let logs = self
                    .management
                    .logs
                    .as_ref()
                    .map(|data| data_array(data).to_vec())
                    .unwrap_or_default();
                for log in logs.iter().take(8) {
                    ui.horizontal(|ui| {
                        ui.colored_label(
                            status_color(int_field(log, "status", 500) < 400),
                            format!("{}", int_field(log, "status", 0)),
                        );
                        ui.label(string_field(log, "model"));
                        ui.label(format!("{} ms", int_field(log, "latency_ms", 0)));
                        ui.small(string_field(log, "created_at"));
                    });
                }
                if logs.is_empty() {
                    ui.label(self.tr("No recent requests"));
                }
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
            icon_badge(
                ui,
                IconGlyph::Provider,
                self.tr("Upstream connections"),
                self.graphic_mode(),
            );
            ui.text_edit_singleline(&mut self.management.provider_filter)
                .on_hover_text(self.tr("Filter provider cards"));
            let kinds = self
                .management
                .providers
                .as_ref()
                .map(|value| {
                    data_array(value)
                        .iter()
                        .map(|provider| string_field(provider, "kind"))
                        .collect::<std::collections::BTreeSet<_>>()
                        .into_iter()
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            egui::ComboBox::from_id_salt("provider-kind-filter")
                .selected_text(if self.management.provider_kind_filter.is_empty() {
                    self.tr("All kinds")
                } else {
                    &self.management.provider_kind_filter
                })
                .show_ui(ui, |ui| {
                    if ui
                        .selectable_label(
                            self.management.provider_kind_filter.is_empty(),
                            self.tr("All kinds"),
                        )
                        .clicked()
                    {
                        self.management.provider_kind_filter.clear();
                    }
                    for kind in kinds {
                        ui.selectable_value(
                            &mut self.management.provider_kind_filter,
                            kind.clone(),
                            kind,
                        );
                    }
                });
            egui::ComboBox::from_id_salt("provider-sort")
                .selected_text(match self.management.provider_sort.as_str() {
                    "kind" => self.tr("Sort: kind"),
                    "health" => self.tr("Sort: health"),
                    _ => self.tr("Sort: name"),
                })
                .show_ui(ui, |ui| {
                    let sort_name = self.tr("Sort: name");
                    let sort_kind = self.tr("Sort: kind");
                    let sort_health = self.tr("Sort: health");
                    ui.selectable_value(
                        &mut self.management.provider_sort,
                        "name".to_string(),
                        sort_name,
                    );
                    ui.selectable_value(
                        &mut self.management.provider_sort,
                        "kind".to_string(),
                        sort_kind,
                    );
                    ui.selectable_value(
                        &mut self.management.provider_sort,
                        "health".to_string(),
                        sort_health,
                    );
                });
            let health_options = [
                ("", self.tr("All health states")),
                ("Healthy", self.tr("Healthy")),
                ("Error", self.tr("Error")),
                ("Not tested", self.tr("Not tested")),
            ];
            egui::ComboBox::from_id_salt("provider-health-filter")
                .selected_text(if self.management.provider_health_filter.is_empty() {
                    self.tr("All health states")
                } else {
                    &self.management.provider_health_filter
                })
                .show_ui(ui, |ui| {
                    for (value, label) in health_options {
                        ui.selectable_value(
                            &mut self.management.provider_health_filter,
                            value.to_string(),
                            label,
                        );
                    }
                });
            if graphic_button(
                ui,
                self.graphic_mode(),
                IconGlyph::Add,
                self.tr("Add provider"),
            )
            .clicked()
            {
                self.management.inspector = InspectorSelection::NewProvider;
            }
            if graphic_button(
                ui,
                self.graphic_mode(),
                IconGlyph::Refresh,
                self.tr("Refresh"),
            )
            .clicked()
            {
                self.launch_admin_get(ApiOperation::LoadProviders, "/api/v1/providers");
                self.launch_admin_get(ApiOperation::LoadModels, "/api/v1/models");
            }
            let group_label = self.tr("Group by kind");
            ui.checkbox(&mut self.management.provider_group_by_kind, group_label);
        });
        if rows.is_empty() {
            draw_empty_state(
                ui,
                self.tr("No providers loaded"),
                self.tr("Refresh after connecting to the Admin API."),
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
            .filter(|provider| {
                self.management.provider_kind_filter.is_empty()
                    || string_field(provider, "kind") == self.management.provider_kind_filter
            })
            .filter(|provider| {
                self.management.provider_health_filter.is_empty()
                    || self
                        .management
                        .provider_health
                        .get(&string_field(provider, "name"))
                        .map(String::as_str)
                        .unwrap_or("Not tested")
                        == self.management.provider_health_filter
            })
            .collect::<Vec<_>>();
        visible.sort_by_key(|provider| match self.management.provider_sort.as_str() {
            "kind" => format!(
                "{}:{}",
                string_field(provider, "kind"),
                string_field(provider, "name")
            ),
            "health" => format!(
                "{}:{}",
                self.management
                    .provider_health
                    .get(&string_field(provider, "name"))
                    .cloned()
                    .unwrap_or_default(),
                string_field(provider, "name")
            ),
            _ => string_field(provider, "name"),
        });
        if self.management.provider_group_by_kind {
            let mut groups = BTreeMap::<String, Vec<Value>>::new();
            for provider in visible {
                groups
                    .entry(string_field(&provider, "kind"))
                    .or_default()
                    .push(provider);
            }
            egui::ScrollArea::vertical().show(ui, |ui| {
                for (kind, providers) in groups {
                    ui.add_space(10.0);
                    ui.heading(kind);
                    for provider in providers {
                        self.draw_provider_card(ui, provider);
                    }
                }
            });
        } else {
            visible.sort_by_key(|provider| match self.management.provider_sort.as_str() {
                "kind" => format!(
                    "{}:{}",
                    string_field(provider, "kind"),
                    string_field(provider, "name")
                ),
                "health" => format!(
                    "{}:{}",
                    self.management
                        .provider_health
                        .get(&string_field(provider, "name"))
                        .cloned()
                        .unwrap_or_default(),
                    string_field(provider, "name")
                ),
                _ => string_field(provider, "name"),
            });
            egui::ScrollArea::vertical().show(ui, |ui| {
                for provider in visible {
                    self.draw_provider_card(ui, provider);
                }
            });
        }
    }

    fn draw_provider_card(&mut self, ui: &mut egui::Ui, provider: Value) {
        let name = string_field(&provider, "name");
        let kind = string_field(&provider, "kind");
        let base_url = string_field(&provider, "base_url");
        let enabled = bool_field(&provider, "enabled");
        let graphic_mode = self.graphic_mode();
        let health = self
            .management
            .provider_health
            .get(&name)
            .cloned()
            .unwrap_or_else(|| "Not tested".to_string());
        let model_count = self.provider_model_count(&name);
        let credential_count = Self::provider_credential_count(&provider);
        let recent_activity = self.management.provider_activity.get(&name).cloned();
        let brand = provider_brand(&name, &kind, &base_url);
        let protocol = protocol_badge(&kind, &name, &base_url);
        let mut card_focused = false;
        let card = egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal(|ui| {
                if self
                    .draw_provider_mark(ui, brand, &name, graphic_mode)
                    .clicked()
                {
                    self.select_provider(name.clone());
                }
                let response = ui.selectable_label(
                    matches!(
                        &self.management.inspector,
                        InspectorSelection::Provider(selected) if selected == &name
                    ),
                    &name,
                );
                card_focused |= response.has_focus();
                if response.clicked() {
                    self.select_provider(name.clone());
                }
                ui.vertical(|ui| {
                    ui.strong(&name);
                    ui.small(&kind);
                });
                protocol_pill(ui, protocol, graphic_mode);
                ui.colored_label(
                    status_color(enabled),
                    if enabled {
                        self.tr("Enabled")
                    } else {
                        self.tr("Disabled")
                    },
                );
                ui.colored_label(
                    if health == "Healthy" {
                        status_color(true)
                    } else if health == "Error" {
                        status_color(false)
                    } else {
                        egui::Color32::from_rgb(164, 174, 190)
                    },
                    format!("{}: {health}", self.tr("Health")),
                );
            });
            ui.horizontal_wrapped(|ui| {
                metric_pill(ui, self.tr("Models"), model_count.to_string());
                ui.colored_label(
                    if credential_count == 0 {
                        egui::Color32::from_rgb(232, 169, 70)
                    } else {
                        egui::Color32::from_rgb(87, 198, 145)
                    },
                    format!(
                        "{}: {}",
                        self.tr(if credential_count == 0 {
                            "No credentials"
                        } else {
                            "Credentials configured"
                        }),
                        credential_count
                    ),
                );
                metric_pill(ui, self.tr("Auth"), string_field(&provider, "auth_type"));
                if graphic_button(ui, graphic_mode, IconGlyph::Edit, self.tr("Edit")).clicked() {
                    self.select_provider(name.clone());
                }
                if graphic_button(
                    ui,
                    graphic_mode,
                    IconGlyph::Toggle,
                    if enabled {
                        self.tr("Disable")
                    } else {
                        self.tr("Enable")
                    },
                )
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
                if graphic_button(ui, graphic_mode, IconGlyph::Test, self.tr("Test")).clicked() {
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
                if graphic_button(ui, graphic_mode, IconGlyph::Sync, self.tr("Sync")).clicked() {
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
                if graphic_button(ui, graphic_mode, IconGlyph::Add, self.tr("Add model")).clicked()
                {
                    self.management.model_add_provider = name.clone();
                    self.management.inspector = InspectorSelection::NewModel;
                }
            });
            ui.collapsing(self.tr("Details"), |ui| {
                ui.label(format!("{}: {base_url}", self.tr("API / connection")));
                protocol_pill(ui, protocol, graphic_mode);
                ui.label(format!(
                    "{}: {}",
                    self.tr("Last test / sync"),
                    recent_activity
                        .as_deref()
                        .unwrap_or(self.tr("No recent operation"))
                ));
                let models = self
                    .management
                    .models
                    .as_ref()
                    .map(|value| {
                        data_array(value)
                            .iter()
                            .filter(|model| provider_name(&string_field(model, "id")) == name)
                            .cloned()
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let mut connections = BTreeMap::<String, Vec<Value>>::new();
                for model in models {
                    connections
                        .entry(model_connection(&model, &base_url))
                        .or_default()
                        .push(model);
                }
                for (connection, models) in connections {
                    ui.collapsing(
                        format!(
                            "{}: {} ({})",
                            self.tr("API / connection"),
                            connection,
                            models.len()
                        ),
                        |ui| {
                            let mut owners = BTreeMap::<String, Vec<Value>>::new();
                            for model in models {
                                owners
                                    .entry(model_owner(&model, &name))
                                    .or_default()
                                    .push(model);
                            }
                            for (owner, models) in owners {
                                ui.collapsing(
                                    format!(
                                        "{}: {} ({})",
                                        self.tr("Model owner"),
                                        owner,
                                        models.len()
                                    ),
                                    |ui| {
                                        let mut protocols = BTreeMap::<String, Vec<Value>>::new();
                                        for model in models {
                                            protocols
                                                .entry(model_protocol(&model, &kind))
                                                .or_default()
                                                .push(model);
                                        }
                                        for (protocol_name, models) in protocols {
                                            ui.collapsing(
                                                format!(
                                                    "{}: {} ({})",
                                                    self.tr("Protocol"),
                                                    protocol_name,
                                                    models.len()
                                                ),
                                                |ui| {
                                                    for model in models {
                                                        self.draw_model_card(ui, model);
                                                    }
                                                },
                                            );
                                        }
                                    },
                                );
                            }
                        },
                    );
                }
                render_json(
                    ui,
                    self.tr("Credential metadata (redacted)"),
                    provider.get("credentials").unwrap_or(&Value::Null),
                );
            });
        });
        let selected = matches!(
            &self.management.inspector,
            InspectorSelection::Provider(selected) if selected == &name
        );
        self.draw_card_feedback(
            ui,
            card.response.rect,
            selected || card_focused,
            brand.color.gamma_multiply(1.15),
        );
    }

    fn draw_models(&mut self, ui: &mut egui::Ui) {
        let rows = self
            .management
            .models
            .as_ref()
            .map(|value| data_array(value).to_vec())
            .unwrap_or_default();
        ui.horizontal(|ui| {
            icon_badge(
                ui,
                IconGlyph::Model,
                self.tr("Model resources"),
                self.graphic_mode(),
            );
            ui.text_edit_singleline(&mut self.management.model_search)
                .on_hover_text(self.tr("Search model, owner, protocol, or capability"));
            ui.label(self.tr("Provider"));
            let providers = self.provider_names();
            egui::ComboBox::from_id_salt("model-provider-filter")
                .selected_text(if self.management.model_provider_filter.is_empty() {
                    self.tr("All providers").to_string()
                } else {
                    self.management.model_provider_filter.clone()
                })
                .show_ui(ui, |ui| {
                    if ui
                        .selectable_label(
                            self.management.model_provider_filter.is_empty(),
                            self.tr("All providers"),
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
            let sort_model = self.tr("Sort: model");
            let sort_provider = self.tr("Sort: provider");
            let sort_protocol = self.tr("Sort: protocol");
            egui::ComboBox::from_id_salt("model-sort")
                .selected_text(match self.management.model_sort.as_str() {
                    "provider" => self.tr("Sort: provider"),
                    "protocol" => self.tr("Sort: protocol"),
                    _ => self.tr("Sort: model"),
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(
                        &mut self.management.model_sort,
                        "name".to_string(),
                        sort_model,
                    );
                    ui.selectable_value(
                        &mut self.management.model_sort,
                        "provider".to_string(),
                        sort_provider,
                    );
                    ui.selectable_value(
                        &mut self.management.model_sort,
                        "protocol".to_string(),
                        sort_protocol,
                    );
                });
            if graphic_button(
                ui,
                self.graphic_mode(),
                IconGlyph::Add,
                self.tr("Add model"),
            )
            .clicked()
            {
                self.management.model_add_provider = self.management.model_provider_filter.clone();
                self.management.inspector = InspectorSelection::NewModel;
            }
            if graphic_button(
                ui,
                self.graphic_mode(),
                IconGlyph::Refresh,
                self.tr("Refresh"),
            )
            .clicked()
            {
                self.launch_admin_get(ApiOperation::LoadModels, "/api/v1/models");
            }
        });
        if rows.is_empty() {
            draw_empty_state(
                ui,
                self.tr("No model resources loaded"),
                self.tr("Refresh after syncing a provider."),
            );
            return;
        }
        let search = self.management.model_search.to_lowercase();
        let provider_filter = self.management.model_provider_filter.clone();
        let mut groups = BTreeMap::<String, Vec<Value>>::new();
        for model in rows {
            let id = string_field(&model, "id");
            let provider_kind = self
                .find_provider(provider_name(&id))
                .map(|provider| string_field(&provider, "kind"))
                .unwrap_or_default();
            if (!search.is_empty()
                && !id.to_lowercase().contains(&search)
                && !string_field(&model, "display_name")
                    .to_lowercase()
                    .contains(&search)
                && !model_owner(&model, provider_name(&id))
                    .to_lowercase()
                    .contains(&search)
                && !model_protocol(&model, &provider_kind)
                    .to_lowercase()
                    .contains(&search)
                && !model_capabilities(&model)
                    .join(" ")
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
            for (provider, mut models) in groups {
                models.sort_by_key(|model| match self.management.model_sort.as_str() {
                    "provider" => format!(
                        "{}:{}",
                        provider_name(&string_field(model, "id")),
                        string_field(model, "id")
                    ),
                    "protocol" => format!(
                        "{}:{}",
                        string_field(model, "protocol"),
                        string_field(model, "id")
                    ),
                    _ => string_field(model, "id"),
                });
                ui.add_space(8.0);
                let provider_value = self.find_provider(&provider);
                let (kind, base_url) = provider_value
                    .as_ref()
                    .map(|value| (string_field(value, "kind"), string_field(value, "base_url")))
                    .unwrap_or_default();
                let brand = provider_brand(&provider, &kind, &base_url);
                let card = egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        self.draw_provider_mark(ui, brand, &provider, self.graphic_mode());
                        ui.heading(format!(
                            "{} · {} {}",
                            provider,
                            self.tr("Models"),
                            models.len()
                        ));
                        protocol_pill(
                            ui,
                            protocol_badge(&kind, &provider, &base_url),
                            self.graphic_mode(),
                        );
                    });
                    let mut connections = BTreeMap::<String, Vec<Value>>::new();
                    for model in models {
                        connections
                            .entry(model_connection(&model, &base_url))
                            .or_default()
                            .push(model);
                    }
                    for (connection, models) in connections {
                        ui.collapsing(
                            format!(
                                "{}: {} ({})",
                                self.tr("API / connection"),
                                connection,
                                models.len()
                            ),
                            |ui| {
                                let mut owners = BTreeMap::<String, Vec<Value>>::new();
                                for model in models {
                                    owners
                                        .entry(model_owner(&model, &provider))
                                        .or_default()
                                        .push(model);
                                }
                                for (owner, models) in owners {
                                    ui.collapsing(
                                        format!(
                                            "{}: {} ({})",
                                            self.tr("Model owner"),
                                            owner,
                                            models.len()
                                        ),
                                        |ui| {
                                            let mut protocols =
                                                BTreeMap::<String, Vec<Value>>::new();
                                            for model in models {
                                                protocols
                                                    .entry(model_protocol(&model, &kind))
                                                    .or_default()
                                                    .push(model);
                                            }
                                            for (protocol, models) in protocols {
                                                ui.collapsing(
                                                    format!(
                                                        "{}: {} ({})",
                                                        self.tr("Protocol"),
                                                        protocol,
                                                        models.len()
                                                    ),
                                                    |ui| {
                                                        for model in models {
                                                            self.draw_model_card(ui, model);
                                                        }
                                                    },
                                                );
                                            }
                                        },
                                    );
                                }
                            },
                        );
                    }
                });
                self.draw_card_feedback(ui, card.response.rect, false, brand.color);
            }
        });
    }

    fn draw_model_card(&mut self, ui: &mut egui::Ui, model: Value) {
        let id = string_field(&model, "id");
        let enabled = bool_field(&model, "enabled");
        let owner = model_owner(&model, provider_name(&id));
        let provider = self.find_provider(provider_name(&id));
        let provider_kind = provider
            .as_ref()
            .map(|provider| string_field(provider, "kind"))
            .unwrap_or_default();
        let protocol = model_protocol(&model, &provider_kind);
        let graphic_mode = self.graphic_mode();
        let display_name = string_field(&model, "display_name");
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
        let mut card_focused = false;
        let card = egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal(|ui| {
                if icon_badge(ui, IconGlyph::Model, &owner, graphic_mode).clicked() {
                    self.select_model(id.clone());
                }
                let response = ui.selectable_label(
                    matches!(
                        &self.management.inspector,
                        InspectorSelection::Model(selected) if selected == &id
                    ),
                    if display_name.is_empty() {
                        id.as_str()
                    } else {
                        display_name.as_str()
                    },
                );
                card_focused |= response.has_focus();
                if response.clicked() {
                    self.select_model(id.clone());
                }
                ui.monospace(&id);
                protocol_pill(ui, protocol_badge(&protocol, &owner, ""), graphic_mode);
                ui.colored_label(
                    status_color(enabled),
                    if enabled {
                        self.tr("Active")
                    } else {
                        self.tr("Disabled")
                    },
                );
            });
            ui.horizontal_wrapped(|ui| {
                metric_pill(
                    ui,
                    self.tr("Context"),
                    format_optional(model.get("context_window")),
                );
                metric_pill(ui, self.tr("Source"), string_field(&model, "source"));
                for capability in capabilities.iter().take(6) {
                    capability_pill(ui, capability, graphic_mode, self.settings.language);
                }
                if graphic_button(ui, graphic_mode, IconGlyph::Edit, self.tr("Inspect")).clicked() {
                    self.select_model(id.clone());
                }
                if graphic_button(
                    ui,
                    graphic_mode,
                    IconGlyph::Toggle,
                    if enabled {
                        self.tr("Disable model")
                    } else {
                        self.tr("Enable model")
                    },
                )
                .clicked()
                {
                    self.launch_admin_action(
                        ApiOperation::ModelAction(id.clone()),
                        "PATCH",
                        format!("/api/v1/models/{}", encode_path(&id)),
                        Some(json!({ "enabled": !enabled })),
                    );
                }
                if graphic_button(
                    ui,
                    graphic_mode,
                    IconGlyph::Routing,
                    self.tr("Add to routing"),
                )
                .clicked()
                {
                    self.section = AppSection::Routing;
                    self.management.inspector = InspectorSelection::None;
                    self.message = format!("Drag {id} onto the selected routing canvas.");
                }
            });
        });
        let selected = matches!(
            &self.management.inspector,
            InspectorSelection::Model(selected) if selected == &id
        );
        self.draw_card_feedback(
            ui,
            card.response.rect,
            selected || card_focused,
            icon_color(IconGlyph::Model),
        );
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
            ui.label(self.tr("Virtual model"));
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
            if graphic_button(
                ui,
                self.graphic_mode(),
                IconGlyph::Add,
                self.tr("New virtual model"),
            )
            .clicked()
            {
                self.management.inspector = InspectorSelection::NewVirtualModel;
            }
            if graphic_button(
                ui,
                self.graphic_mode(),
                IconGlyph::Refresh,
                self.tr("Refresh"),
            )
            .clicked()
            {
                self.launch_admin_get(ApiOperation::LoadVirtualModels, "/api/v1/virtual-models");
                self.launch_admin_get(ApiOperation::LoadModels, "/api/v1/models");
            }
            if graphic_button(
                ui,
                self.graphic_mode(),
                IconGlyph::Test,
                self.tr("Validate"),
            )
            .clicked()
            {
                self.validate_selected_routing();
            }
            if graphic_button_enabled(
                ui,
                self.graphic_mode(),
                !self.api_busy && self.management.routing_dirty,
                IconGlyph::Test,
                self.tr("Save routing order"),
            )
            .clicked()
            {
                self.save_routing_order();
            }
            if graphic_button(
                ui,
                self.graphic_mode(),
                IconGlyph::Delete,
                self.tr("Cancel layout"),
            )
            .clicked()
            {
                self.management.routing_positions.clear();
                self.management.routing_priority_drafts.clear();
                self.management.routing_validation.clear();
                self.management.routing_dirty = false;
            }
        });
        if self.management.selected_virtual_model.is_empty() {
            draw_empty_state(
                ui,
                self.tr("No virtual model selected"),
                self.tr("Create or refresh a virtual model, then select it to open the canvas."),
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
                self.tr("Virtual model not found"),
                self.tr("Refresh the routing workspace."),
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
                self.tr("Routing requires attention before saving:"),
            );
            for error in &self.management.routing_validation {
                ui.label(format!("• {error}"));
            }
        }
    }

    fn draw_route_palette(&mut self, ui: &mut egui::Ui) {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.heading(self.tr("Model palette"));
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
                        let provider_name = provider_name(&id).to_string();
                        let provider = self.find_provider(&provider_name);
                        let (kind, base_url) = provider
                            .as_ref()
                            .map(|provider| {
                                (
                                    string_field(provider, "kind"),
                                    string_field(provider, "base_url"),
                                )
                            })
                            .unwrap_or_default();
                        let protocol = model_protocol(&model, &kind);
                        let owner = model_owner(&model, &provider_name);
                        let drag = ui.dnd_drag_source(
                            egui::Id::new(("route-palette-model", id.clone())),
                            RouteDragPayload::Model(id.clone()),
                            |ui| {
                                ui.horizontal(|ui| {
                                    self.draw_provider_mark(
                                        ui,
                                        provider_brand(&provider_name, &kind, &base_url),
                                        &provider_name,
                                        self.graphic_mode(),
                                    );
                                    ui.strong(&id);
                                    ui.colored_label(
                                        status_color(enabled),
                                        if enabled { "active" } else { "disabled" },
                                    );
                                });
                                ui.horizontal_wrapped(|ui| {
                                    icon_badge(ui, IconGlyph::Model, &owner, self.graphic_mode());
                                    protocol_pill(
                                        ui,
                                        protocol_badge(&protocol, &owner, &base_url),
                                        self.graphic_mode(),
                                    );
                                    for capability in model_capabilities(&model).iter().take(4) {
                                        capability_pill(
                                            ui,
                                            capability,
                                            self.graphic_mode(),
                                            self.settings.language,
                                        );
                                    }
                                });
                                let display_name = string_field(&model, "display_name");
                                ui.small(if display_name.is_empty() {
                                    id.as_str()
                                } else {
                                    display_name.as_str()
                                });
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
        let (inner, dropped) =
            ui.dnd_drop_zone::<RouteDragPayload, _>(egui::Frame::group(ui.style()), |ui| {
                ui.heading(format!(
                    "{} · {}",
                    string_field(virtual_model, "id"),
                    string_field(virtual_model, "strategy")
                ));
                let desired = egui::vec2(canvas_width, 520.0);
                let (canvas_rect, _) = ui.allocate_exact_size(desired, egui::Sense::hover());
                let painter = ui.painter_at(canvas_rect);
                let virtual_center = egui::pos2(canvas_rect.left() + 110.0, canvas_rect.center().y);
                let mut target_centers = Vec::new();
                let mut updates = Vec::new();
                for (index, target) in targets.iter().enumerate() {
                    let target_id = string_field(target, "id");
                    let default = [0.70, (0.16 + index as f32 * 0.17).min(0.84)];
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
                let virtual_rect =
                    egui::Rect::from_center_size(virtual_center, egui::vec2(190.0, 90.0));
                painter.rect_filled(virtual_rect, 8.0, egui::Color32::from_rgb(55, 80, 135));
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
                    let node_rect = egui::Rect::from_center_size(*center, egui::vec2(250.0, 84.0));
                    let response = ui.allocate_rect(node_rect, egui::Sense::click_and_drag());
                    if response.clicked() {
                        self.select_route_target(string_field(virtual_model, "id"), target);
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
                    self.management
                        .routing_positions
                        .insert(target_id, position);
                }
            });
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
                        model_test: None,
                    })
                })
            })()
            .map_err(|error| error.to_string());
            let _ = tx.send(result);
        });
    }

    fn draw_api_keys(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            icon_badge(
                ui,
                IconGlyph::Key,
                self.tr("Client credentials"),
                self.graphic_mode(),
            );
            if graphic_button(
                ui,
                self.graphic_mode(),
                IconGlyph::Refresh,
                self.tr("Refresh"),
            )
            .clicked()
            {
                self.launch_admin_get(ApiOperation::LoadKeys, "/api/v1/keys");
            }
        });
        ui.collapsing(self.tr("Create API key"), |ui| {
            ui.horizontal(|ui| {
                ui.label(self.tr("Name"));
                ui.text_edit_singleline(&mut self.management.key_name);
                if graphic_button(ui, self.graphic_mode(), IconGlyph::Add, self.tr("Create"))
                    .clicked()
                {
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
                        if enabled
                            && graphic_button(
                                ui,
                                self.graphic_mode(),
                                IconGlyph::Delete,
                                self.tr("Revoke"),
                            )
                            .clicked()
                        {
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
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(self.tr("Language"));
                icon_badge(
                    ui,
                    IconGlyph::Language,
                    self.tr("Chinese and English"),
                    self.graphic_mode(),
                );
                egui::ComboBox::from_id_salt("desktop-language")
                    .selected_text(self.settings.language.label())
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut self.settings.language,
                            Language::Chinese,
                            Language::Chinese.label(),
                        );
                        ui.selectable_value(
                            &mut self.settings.language,
                            Language::English,
                            Language::English.label(),
                        );
                    });
                if graphic_button(
                    ui,
                    self.graphic_mode(),
                    IconGlyph::Test,
                    self.tr("Save preferences"),
                )
                .clicked()
                {
                    self.save_settings();
                }
            });
            let graphic_label = self.tr("Prefer graphic mode");
            ui.checkbox(&mut self.settings.prefer_graphic_mode, graphic_label)
                .on_hover_text(self.tr(
                    "Show colorful icon badges and icon-led actions where their meaning is clear.",
                ));
            ui.separator();
            ui.label(self.tr("Text and interface scale"));
            ui.horizontal_wrapped(|ui| {
                for scale in UI_SCALE_PRESETS {
                    let response = ui.selectable_value(
                        &mut self.settings.scale_percent,
                        scale,
                        format!("{scale}%"),
                    );
                    if response.changed() {
                        apply_ui_scale(ui.ctx(), scale);
                        ui.ctx().request_repaint();
                        self.persist_settings_if_changed();
                    }
                }
            });
            ui.label(format!(
                "{}: {}%",
                self.tr("Current scale"),
                self.settings.scale_percent
            ));
        });
        ui.add_space(10.0);
        egui::Frame::group(ui.style()).show(ui, |ui| {
            egui::Grid::new("local-api-settings")
                .num_columns(2)
                .spacing([12.0, 8.0])
                .show(ui, |ui| {
                    ui.label(self.tr("API base URL"));
                    ui.text_edit_singleline(&mut self.api_base_url);
                    ui.end_row();
                    ui.label(self.tr("Listen host"));
                    ui.text_edit_singleline(&mut self.listen_host);
                    ui.end_row();
                    ui.label(self.tr("Listen port"));
                    ui.text_edit_singleline(&mut self.port);
                    ui.end_row();
                    ui.label(self.tr("Data directory"));
                    ui.text_edit_singleline(&mut self.data_dir);
                    ui.end_row();
                    ui.label(self.tr("Admin token (memory only)"));
                    ui.add(egui::TextEdit::singleline(&mut self.admin_token).password(true));
                    ui.end_row();
                });
            let remote_label = self.tr("Allow remote connections when starting local serve");
            ui.checkbox(&mut self.allow_remote, remote_label);
            ui.label(self.tr("Remote binding exposes the gateway on your network; use a firewall and protect the admin token."));
            let base = self.service_url().unwrap_or_else(|_| self.tr("Invalid API base URL").to_string());
            ui.horizontal_wrapped(|ui| {
                ui.label(format!("Health: {base}/healthz"));
                ui.label(format!("Ready: {base}/readyz"));
                ui.label(format!("Status: {base}/api/v1/status"));
            });
            ui.horizontal(|ui| {
                if graphic_button(
                    ui,
                    self.graphic_mode(),
                    IconGlyph::Connection,
                    self.tr("Check connection"),
                )
                .clicked()
                {
                    self.refresh_status();
                    self.launch_admin_get(ApiOperation::LoadStatus, "/api/v1/status");
                }
                if graphic_button(
                    ui,
                    self.graphic_mode(),
                    IconGlyph::Test,
                    self.tr("Save connection settings"),
                )
                .clicked()
                {
                    self.save_settings();
                }
                if graphic_button(
                    ui,
                    self.graphic_mode(),
                    IconGlyph::Add,
                    self.tr("Initialize data directory"),
                )
                .clicked()
                {
                    self.initialize_data_dir();
                }
            });
        });
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            if graphic_button(
                ui,
                self.graphic_mode(),
                IconGlyph::Refresh,
                self.tr("Refresh status"),
            )
            .clicked()
            {
                self.launch_admin_get(ApiOperation::LoadStatus, "/api/v1/status");
                self.refresh_status();
            }
        });
        if let Some(value) = self.management.status.as_ref() {
            render_json(ui, "Gateway status", value);
        } else {
            draw_empty_state(
                ui,
                self.tr("No status loaded"),
                self.tr("Refresh status to inspect runtime configuration."),
            );
        }
    }

    fn pick_model_testing_image(&mut self, context: &egui::Context) {
        if self.playground.images.len() >= MODEL_TEST_IMAGE_COUNT_LIMIT {
            self.message = format!(
                "Select no more than {MODEL_TEST_IMAGE_COUNT_LIMIT} images for one request."
            );
            return;
        }
        let Some(path) = FileDialog::new()
            .add_filter("Images", &["png", "jpg", "jpeg", "gif", "webp"])
            .pick_file()
        else {
            return;
        };
        let name = path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("image")
            .to_string();
        let result = (|| -> Result<SelectedImage> {
            let metadata =
                fs::metadata(&path).with_context(|| format!("failed to inspect {name}"))?;
            if !metadata.is_file() {
                bail!("Selected image is not a regular file.");
            }
            if metadata.len() > MODEL_TEST_IMAGE_BYTES_LIMIT as u64 {
                bail!(
                    "Image exceeds the {} byte per-file limit.",
                    MODEL_TEST_IMAGE_BYTES_LIMIT
                );
            }
            let bytes = fs::read(&path).with_context(|| format!("failed to read {name}"))?;
            if bytes.len() > MODEL_TEST_IMAGE_BYTES_LIMIT {
                bail!(
                    "Image exceeds the {} byte per-file limit.",
                    MODEL_TEST_IMAGE_BYTES_LIMIT
                );
            }
            let mime_type = image_mime_type(&bytes)?;
            let preview = decode_image_preview(&bytes)?;
            let preview = context.load_texture(
                format!(
                    "model-testing-image-{}-{name}",
                    self.playground.images.len()
                ),
                preview,
                egui::TextureOptions::LINEAR,
            );
            Ok(SelectedImage {
                name,
                payload: ImagePayload { mime_type, bytes },
                preview,
            })
        })();
        match result {
            Ok(image) => {
                self.playground.images.push(image);
                self.message = self.tr("Image added to the next model test.").to_string();
            }
            Err(error) => self.message = error.to_string(),
        }
    }

    fn clear_model_testing_session(&mut self) {
        self.playground.system.clear();
        self.playground.prompt.clear();
        self.playground.images.clear();
        self.playground.test_result = None;
        self.message = self.tr("Model testing session cleared.").to_string();
    }

    fn draw_playground(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(
                status_color(!self.playground.api_key.trim().is_empty()),
                if self.playground.api_key.trim().is_empty() {
                    self.tr("Client key missing")
                } else {
                    self.tr("Client key loaded")
                },
            );
        });
        egui::Frame::group(ui.style()).show(ui, |ui| {
            egui::Grid::new("model-testing-grid")
                .num_columns(2)
                .spacing([12.0, 8.0])
                .show(ui, |ui| {
                    ui.label(self.tr("Client API key"));
                    ui.add(egui::TextEdit::singleline(&mut self.playground.api_key).password(true));
                    ui.end_row();
                    ui.label(self.tr("Test mode"));
                    let connection_mode_label =
                        self.tr(ModelTestingMode::Connection.label()).to_string();
                    let chat_mode_label = self.tr(ModelTestingMode::Chat.label()).to_string();
                    egui::ComboBox::from_id_salt("model-testing-mode")
                        .selected_text(self.tr(self.playground.mode.label()))
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut self.playground.mode,
                                ModelTestingMode::Connection,
                                connection_mode_label,
                            );
                            ui.selectable_value(
                                &mut self.playground.mode,
                                ModelTestingMode::Chat,
                                chat_mode_label,
                            );
                        });
                    ui.end_row();
                    icon_badge(
                        ui,
                        IconGlyph::Protocol,
                        self.tr("Protocol"),
                        self.graphic_mode(),
                    );
                    egui::ComboBox::from_id_salt("model-testing-protocol")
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
                    ui.label(self.tr("Model"));
                    ui.horizontal(|ui| {
                        let selected_model = if self.playground.model.trim().is_empty() {
                            self.tr("Select a model").to_string()
                        } else {
                            self.playground.model.clone()
                        };
                        egui::ComboBox::from_id_salt("model-testing-model")
                            .selected_text(selected_model)
                            .show_ui(ui, |ui| {
                                if let Some(value) = self.playground.models.as_ref() {
                                    for model in data_array(value) {
                                        let id = string_field(model, "id");
                                        if !id.is_empty() {
                                            ui.selectable_value(
                                                &mut self.playground.model,
                                                id.clone(),
                                                id,
                                            );
                                        }
                                    }
                                }
                            });
                        ui.text_edit_singleline(&mut self.playground.model);
                    });
                    ui.end_row();
                    if self.playground.mode == ModelTestingMode::Chat {
                        ui.label(self.tr("System / instructions"));
                        ui.text_edit_multiline(&mut self.playground.system);
                        ui.end_row();
                        ui.label(self.tr("Message"));
                        ui.text_edit_multiline(&mut self.playground.prompt);
                        ui.end_row();
                    }
                });
            if self.playground.mode == ModelTestingMode::Connection {
                ui.small(
                    self.tr(
                        "This request uses a one-token output limit and may still incur charges.",
                    ),
                );
            } else {
                ui.small(
                    self.tr("Supported: PNG, JPEG, GIF, and WebP; 5 MiB per image; 8 MiB request."),
                );
            }
            ui.horizontal_wrapped(|ui| {
                if graphic_button_enabled(
                    ui,
                    self.graphic_mode(),
                    !self.api_busy && !self.playground.api_key.trim().is_empty(),
                    IconGlyph::Load,
                    self.tr("Load models"),
                )
                .clicked()
                {
                    self.launch_client_get(ApiOperation::PlaygroundModels, "/v1/models");
                }
                if graphic_button_enabled(
                    ui,
                    self.graphic_mode(),
                    !self.api_busy
                        && self.playground.mode == ModelTestingMode::Connection
                        && !self.playground.api_key.trim().is_empty()
                        && !self.playground.model.trim().is_empty(),
                    IconGlyph::Test,
                    self.tr("Run connection test"),
                )
                .clicked()
                {
                    match build_connection_test_request(
                        self.playground.protocol,
                        &self.playground.model,
                    ) {
                        Ok(request) => self.launch_model_test(request, true),
                        Err(error) => self.message = error.to_string(),
                    }
                }
                if graphic_button_enabled(
                    ui,
                    self.graphic_mode(),
                    !self.api_busy
                        && self.playground.mode == ModelTestingMode::Chat
                        && !self.playground.api_key.trim().is_empty()
                        && !self.playground.model.trim().is_empty()
                        && !self.playground.prompt.trim().is_empty(),
                    IconGlyph::Send,
                    self.tr("Send text/image chat"),
                )
                .clicked()
                {
                    let images = self
                        .playground
                        .images
                        .iter()
                        .map(|image| image.payload.clone())
                        .collect::<Vec<_>>();
                    match build_chat_request(
                        self.playground.protocol,
                        &self.playground.model,
                        &self.playground.system,
                        &self.playground.prompt,
                        &images,
                    ) {
                        Ok(request) => self.launch_model_test(request, false),
                        Err(error) => self.message = error.to_string(),
                    }
                }
                if self.playground.mode == ModelTestingMode::Chat
                    && graphic_button(
                        ui,
                        self.graphic_mode(),
                        IconGlyph::Image,
                        self.tr("Add image"),
                    )
                    .clicked()
                {
                    self.pick_model_testing_image(ui.ctx());
                }
                if graphic_button(
                    ui,
                    self.graphic_mode(),
                    IconGlyph::Clear,
                    self.tr("Clear session"),
                )
                .clicked()
                {
                    self.clear_model_testing_session();
                }
            });
            if self.playground.mode == ModelTestingMode::Chat && !self.playground.images.is_empty()
            {
                ui.separator();
                ui.label(self.tr("Images in next request"));
                let mut remove = None;
                ui.horizontal_wrapped(|ui| {
                    for (index, image) in self.playground.images.iter().enumerate() {
                        ui.vertical(|ui| {
                            ui.image((image.preview.id(), egui::vec2(120.0, 90.0)));
                            ui.label(&image.name);
                            if graphic_button(
                                ui,
                                self.graphic_mode(),
                                IconGlyph::Remove,
                                self.tr("Remove"),
                            )
                            .clicked()
                            {
                                remove = Some(index);
                            }
                        });
                    }
                });
                if let Some(index) = remove {
                    self.playground.images.remove(index);
                }
            }
        });
        if let Some(value) = self.playground.models.as_ref() {
            render_json(ui, self.tr("Client-visible models"), value);
        }
        if let Some(result) = self.playground.test_result.as_ref() {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                let ok = result.succeeded();
                ui.horizontal(|ui| {
                    ui.colored_label(
                        status_color(ok),
                        if ok {
                            self.tr("Request succeeded")
                        } else {
                            self.tr("Request failed")
                        },
                    );
                    if let Some(status) = result.status_code {
                        ui.label(format!("HTTP {status}"));
                    } else {
                        ui.label(self.tr("No HTTP response"));
                    }
                    ui.label(format!("{} ms", result.elapsed_ms));
                });
                if let Some(error) = result.error.as_deref() {
                    ui.colored_label(status_color(false), error);
                }
                if let Some(response) = result.response.as_ref() {
                    if let Some(usage) = response.get("usage") {
                        render_json(ui, self.tr("Actual usage"), usage);
                    } else if result.connection_test {
                        ui.small(self.tr("The gateway did not return usage data."));
                    }
                    if let Some(answer) = result.answer.as_deref() {
                        ui.label(self.tr("Model answer"));
                        let mut answer = answer.to_string();
                        ui.add(
                            egui::TextEdit::multiline(&mut answer)
                                .desired_rows(4)
                                .interactive(false),
                        );
                    }
                    render_json(ui, self.tr("Latest response"), response);
                } else if let Some(text) = result.response_text.as_deref() {
                    ui.label(self.tr("Raw response"));
                    let mut text = text.to_string();
                    ui.add(
                        egui::TextEdit::multiline(&mut text)
                            .desired_rows(4)
                            .interactive(false),
                    );
                }
            });
        }
    }

    fn draw_center(&mut self, ui: &mut egui::Ui) {
        if self.show_settings {
            ui.horizontal(|ui| {
                if icon_button(ui, IconGlyph::Back, self.tr("Back")).clicked() {
                    self.show_settings = false;
                }
                ui.strong(self.tr("Settings"));
            });
            ui.separator();
            egui::ScrollArea::vertical().show(ui, |ui| self.draw_settings(ui));
            return;
        }
        if self.show_connection {
            ui.horizontal(|ui| {
                if icon_button(ui, IconGlyph::Back, self.tr("Back")).clicked() {
                    self.show_connection = false;
                }
                ui.strong(self.tr("Connection"));
            });
            ui.separator();
            egui::ScrollArea::vertical().show(ui, |ui| self.draw_connection_panel(ui));
            return;
        }
        if self.management.inspector != InspectorSelection::None {
            ui.horizontal(|ui| {
                if icon_button(ui, IconGlyph::Back, self.tr("Cancel")).clicked() {
                    self.management.inspector = InspectorSelection::None;
                }
                ui.strong(self.tr("Edit"));
            });
            ui.separator();
            egui::ScrollArea::vertical().show(ui, |ui| self.draw_inspector(ui));
            return;
        }
        match self.section {
            AppSection::Overview => self.draw_overview(ui),
            AppSection::Providers => self.draw_providers(ui),
            AppSection::Models => self.draw_models(ui),
            AppSection::Routing => self.draw_routing(ui),
            AppSection::ApiKeys => self.draw_api_keys(ui),
            AppSection::Playground => self.draw_playground(ui),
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
        apply_ui_scale(context, self.settings.scale_percent);
        self.poll_status();
        self.poll_api();
        self.persist_settings_if_changed();
        if self.section == AppSection::Overview
            && !self.dashboard_paused
            && !self.api_busy
            && !self.admin_token.trim().is_empty()
            && self
                .last_dashboard_refresh
                .is_none_or(|last| last.elapsed().as_secs() >= self.dashboard_refresh_seconds)
        {
            self.refresh_dashboard();
        }
        context.request_repaint_after(Duration::from_millis(200));

        egui::TopBottomPanel::top("workspace-topbar")
            .frame(egui::Frame::NONE.inner_margin(egui::Margin::same(4)))
            .show(context, |ui| self.draw_topbar(ui));
        egui::TopBottomPanel::bottom("workspace-status")
            .frame(egui::Frame::NONE.inner_margin(egui::Margin::same(4)))
            .show(context, |ui| {
                ui.horizontal(|ui| {
                    if self.api_busy {
                        ui.spinner();
                    }
                    ui.label(&self.message);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let settings_label = self.tr("Settings");
                        let settings_clicked = ui
                            .horizontal(|ui| {
                                let clicked =
                                    icon_button(ui, IconGlyph::Gear, settings_label).clicked();
                                ui.small(settings_label);
                                clicked
                            })
                            .inner;
                        if settings_clicked {
                            self.show_settings = !self.show_settings;
                            if self.show_settings {
                                self.management.inspector = InspectorSelection::None;
                                self.show_connection = false;
                            }
                        }
                        ui.small(if self.child.is_some() {
                            "local serve"
                        } else {
                            "remote/local gateway"
                        });
                    });
                });
            });
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.inner_margin(egui::Margin::same(12)))
            .show(context, |ui| {
                let available = ui.available_size();
                let (widths, collapsed) = calculate_navigation_layout(
                    available.x,
                    self.nav_column_widths,
                    self.nav_column_collapsed,
                );
                let navigation_width = widths.iter().sum::<f32>() + NAV_SEPARATOR_WIDTH * 2.0;
                let content_width =
                    (available.x - navigation_width - 8.0).max(NAV_MIN_MAIN_CONTENT_WIDTH);
                ui.horizontal(|ui| {
                    ui.allocate_ui_with_layout(
                        egui::vec2(navigation_width, available.y),
                        egui::Layout::top_down(egui::Align::Min),
                        |navigation_ui| {
                            self.draw_sidebar(navigation_ui, widths, collapsed);
                        },
                    );
                    ui.add_space(8.0);
                    ui.allocate_ui_with_layout(
                        egui::vec2(content_width, available.y),
                        egui::Layout::top_down(egui::Align::Min),
                        |content_ui| self.draw_center(content_ui),
                    );
                });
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
    let ready_response = client
        .get(format!("{base_url}/readyz"))
        .send()
        .await
        .context("readiness request failed")?;
    let ready_status = ready_response.status();
    let ready_ok = ready_status.is_success();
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
        ready: ready_status.to_string(),
        admin_status: admin_status.clone(),
        details: format!(
            "Health {}; ready {}; admin status {}.",
            health_status, ready_status, admin_status
        ),
        health_ok,
        ready_ok,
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

async fn fetch_model_test(
    base_url: &str,
    request: &ModelTestingRequest,
    token: &str,
    auth: ApiAuth,
) -> ModelTestOutcome {
    let started = Instant::now();
    let request_result = async {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .context("failed to create the HTTP client")?;
        let mut outgoing = client
            .post(format!("{base_url}{}", request.path))
            .header("Accept", "application/json")
            .json(&request.body);
        match auth {
            ApiAuth::Admin => outgoing = outgoing.header("x-admin-token", token),
            ApiAuth::Client => outgoing = outgoing.bearer_auth(token),
        }
        let response = outgoing.send().await.context("gateway request failed")?;
        let status = response.status();
        let bytes = response
            .bytes()
            .await
            .context("failed to read gateway response")?;
        Ok::<_, anyhow::Error>((status, bytes))
    }
    .await;
    let elapsed_ms = started.elapsed().as_millis();
    match request_result {
        Ok((status, bytes)) => {
            let response = serde_json::from_slice::<Value>(&bytes).ok();
            let response_text = if bytes.is_empty() {
                None
            } else {
                Some(String::from_utf8_lossy(&bytes).into_owned())
            };
            let error = if status.is_success() {
                if response.is_none() {
                    Some(format!(
                        "HTTP {}: gateway returned an empty or non-JSON response",
                        status.as_u16()
                    ))
                } else {
                    None
                }
            } else {
                let detail = response
                    .as_ref()
                    .and_then(|value| value.get("error"))
                    .and_then(|value| value.get("message"))
                    .and_then(Value::as_str)
                    .or_else(|| {
                        response_text
                            .as_deref()
                            .filter(|text| !text.trim().is_empty())
                    })
                    .unwrap_or_else(|| {
                        status
                            .canonical_reason()
                            .unwrap_or("gateway request failed")
                    });
                Some(format!("HTTP {}: {detail}", status.as_u16()))
            };
            let answer = response
                .as_ref()
                .and_then(|value| model_answer(value, request.protocol));
            ModelTestOutcome {
                connection_test: request.connection_test,
                status_code: Some(status.as_u16()),
                elapsed_ms,
                response,
                response_text,
                answer,
                error,
            }
        }
        Err(error) => ModelTestOutcome {
            connection_test: request.connection_test,
            status_code: None,
            elapsed_ms,
            response: None,
            response_text: None,
            answer: None,
            error: Some(error.to_string()),
        },
    }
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

fn translate(language: Language, english: &'static str) -> &'static str {
    if language == Language::English {
        return english;
    }
    match english {
        "Overview" => "总览",
        "Providers" => "提供商",
        "Models" => "模型",
        "Routing" => "路由",
        "API Keys" => "API 密钥",
        "Model Testing" => "模型测试",
        "Settings" => "设置",
        "Workspace overview" => "工作区总览",
        "Upstream workspace" => "上游服务",
        "Model resources" => "模型资源",
        "Routing orchestration" => "路由编排",
        "Client access" => "客户端访问",
        "Model connectivity and capability checks" => "模型连通性与能力测试",
        "Gateway configuration" => "网关配置",
        "Workspace" => "工作区",
        "Resource management" => "资源管理",
        "models" => "个模型",
        "credentials" => "个凭据",
        "Enabled" => "已启用",
        "Health" => "健康状态",
        "Not tested" => "尚未测试",
        "Save changes" => "保存更改",
        "Test" => "测试",
        "Sync" => "同步",
        "Redacted provider settings" => "提供商设置（敏感字段已隐藏）",
        "Configuration" => "配置",
        "Context window" => "上下文窗口",
        "Max output" => "最大输出",
        "Capabilities and pricing" => "能力和价格",
        "Disable model" => "停用模型",
        "Enable model" => "启用模型",
        "route target(s)" => "个路由目标",
        "No conflicts detected." => "未发现冲突。",
        "Route target" => "路由目标",
        "Virtual model" => "虚拟模型",
        "Conditions" => "条件",
        "Condition schema" => "条件结构",
        "Static constraints" => "静态约束",
        "Save target" => "保存目标",
        "Delete target" => "删除目标",
        "Upstream connections" => "上游连接",
        "Filter provider cards" => "筛选提供商卡片",
        "Add provider" => "添加提供商",
        "Refresh" => "刷新",
        "Group by kind" => "按类型分组",
        "Refresh after connecting to the Admin API." => "连接管理 API 后刷新。",
        "Credentials" => "凭据",
        "Auth" => "认证方式",
        "Inspect" => "查看",
        "Disable" => "停用",
        "Enable" => "启用",
        "All providers" => "所有提供商",
        "Provider" => "提供商",
        "Select a provider" => "选择提供商",
        "Display name (optional)" => "显示名称（可选）",
        "Choose a provider and enter a model ID." => "请选择提供商并输入模型 ID。",
        "Search model, owner, protocol, or capability" => "搜索模型、所属方、协议或能力",
        "Sort: provider" => "排序：提供商",
        "Sort: protocol" => "排序：协议",
        "Sort: model" => "排序：模型",
        "Model owner" => "模型所属",
        "API / connection" => "API / 连接",
        "All health states" => "所有健康状态",
        "Healthy" => "健康",
        "Error" => "错误",
        "No credentials" => "无凭据",
        "Credentials configured" => "已配置凭据",
        "Chat" => "聊天",
        "Streaming" => "流式输出",
        "Tools" => "工具",
        "Vision" => "视觉",
        "Reasoning" => "推理",
        "Embeddings" => "嵌入",
        "Audio" => "音频",
        "Images" => "图像",
        "Structured output" => "结构化输出",
        "Image edit" => "图像编辑",
        "Image variation" => "图像变体",
        "Capability" => "能力",
        "Chinese and English" => "中文和 English",
        "Gateway connected" => "网关已连接",
        "Gateway status" => "网关状态",
        "Expand navigation" => "展开导航",
        "Expand column" => "展开栏",
        "Collapse column" => "收缩栏",
        "Cancel" => "取消",
        "Close" => "关闭",
        "Prefer graphic mode" => "优先图形模式",
        "Show colorful icon badges and icon-led actions where their meaning is clear." => {
            "在含义清晰的操作中显示彩色图标徽标并优先使用图标引导的操作。"
        }
        "Risky or ambiguous actions keep visible text; icon badges include tooltips." => {
            "危险或容易歧义的操作保留可见文字；图标徽标提供工具提示。"
        }
        "Add model" => "添加模型",
        "Context" => "上下文",
        "Source" => "来源",
        "Add to routing" => "添加到路由",
        "No model resources loaded" => "尚未加载模型资源",
        "Refresh after syncing a provider." => "同步提供商后刷新。",
        "New virtual model" => "新建虚拟模型",
        "Validate" => "验证",
        "Save routing order" => "保存路由顺序",
        "Cancel layout" => "取消布局更改",
        "No virtual model selected" => "未选择虚拟模型",
        "Create or refresh a virtual model, then select it to open the canvas." => "创建或刷新虚拟模型，然后选择它打开编排画布。",
        "Virtual model not found" => "未找到虚拟模型",
        "Refresh the routing workspace." => "请刷新路由工作区。",
        "Routing requires attention before saving:" => "保存前需要处理以下路由问题：",
        "Model palette" => "模型面板",
        "Client credentials" => "客户端凭据",
        "Create API key" => "创建 API 密钥",
        "Name" => "名称",
        "Create" => "创建",
        "Revoke" => "撤销",
        "Test the selected model connection or basic text and image capability." => {
            "测试所选模型的连接或基础图文能力。"
        }
        "Connection test · minimal tokens" => "连接测试 · 最小 Token",
        "Text and image chat" => "图文聊天",
        "Test mode" => "测试模式",
        "Message" => "消息",
        "Supported: PNG, JPEG, GIF, and WebP; 5 MiB per image." => {
            "支持 PNG、JPEG、GIF 和 WebP；每张图片最大 5 MiB。"
        }
        "Supported: PNG, JPEG, GIF, and WebP; 5 MiB per image; 8 MiB request." => {
            "支持 PNG、JPEG、GIF 和 WebP；每张图片最大 5 MiB；请求最大 8 MiB。"
        }
        "Vision support depends on the selected model." => "视觉能力取决于所选模型。",
        "Client API key is required for model testing." => "模型测试需要客户端 API 密钥。",
        "Select a model before running the connection test." => "运行连接测试前请选择模型。",
        "Select a model before sending a chat request." => "发送聊天请求前请选择模型。",
        "Connection test succeeded." => "连接测试成功。",
        "Connection test failed." => "连接测试失败。",
        "Image added to the next model test." => "图片已加入下一次模型测试。",
        "Select a model" => "选择模型",
        "This request uses a one-token output limit and may still incur charges." => {
            "此请求将输出限制为 1 个 Token，但仍可能产生费用。"
        }
        "Run connection test" => "运行连接测试",
        "Send text/image chat" => "发送图文聊天",
        "Add image" => "添加图片",
        "Clear session" => "清空会话",
        "Model testing session cleared." => "模型测试会话已清空。",
        "Images in next request" => "下一次请求中的图片",
        "Remove" => "移除",
        "Request succeeded" => "请求成功",
        "Request failed" => "请求失败",
        "Model testing chat request completed." => "模型测试聊天请求已完成。",
        "Model testing chat request failed." => "模型测试聊天请求失败。",
        "No HTTP response" => "未收到 HTTP 响应",
        "Actual usage" => "实际用量",
        "The gateway did not return usage data." => "网关未返回 usage 用量数据。",
        "Model answer" => "模型回答",
        "Latest response" => "最近响应",
        "Raw response" => "原始响应",
        "Client key missing" => "缺少客户端密钥",
        "Client key loaded" => "已载入客户端密钥",
        "Client API key" => "客户端 API 密钥",
        "Protocol" => "协议",
        "System / instructions" => "系统提示 / 指令",
        "Prompt" => "提示词",
        "Load models" => "加载模型",
        "Send request" => "发送请求",
        "Select a provider, model, virtual model, or route node to inspect it." => "选择提供商、模型、虚拟模型或路由节点以查看详情。",
        "Drag a model from the palette onto the canvas to add a route target." => "从模型面板拖动模型到画布以添加路由目标。",
        "Stable provider identifier" => "稳定的提供商标识",
        "Create provider" => "创建提供商",
        "Create a virtual model" => "创建虚拟模型",
        "Targets can be added from the Routing palette after creation." => "创建后可从路由模型面板添加目标。",
        "Create virtual model" => "创建虚拟模型",
        "Provider is no longer present. Refresh the provider list." => "提供商已不存在，请刷新列表。",
        "Model is no longer present. Refresh the model list." => "模型已不存在，请刷新列表。",
        "Virtual model is no longer present. Refresh routing." => "虚拟模型已不存在，请刷新路由。",
        "Route target is no longer present. Refresh routing." => "路由目标已不存在，请刷新路由。",
        "Scale" => "缩放",
        "Gateway address" => "网关地址",
        "Initialize data dir" => "初始化数据目录",
        "Initialize data directory" => "初始化数据目录",
        "Open Web UI helper" => "打开网页管理界面",
        "Inspector" => "检查器",
        "Selected resource" => "当前资源",
        "Settings saved to" => "设置已保存至",
        "Workspaces" => "工作区",
        "Functions" => "功能",
        "Actions" => "操作",
        "Dashboard refreshed." => "仪表盘已刷新。",
        "Workspace health, routing inventory and recent control-plane activity." => "工作区健康状态、路由资源和近期控制面活动。",
        "Pause refresh" => "暂停刷新",
        "Refresh dashboard" => "刷新仪表盘",
        "Waiting for dashboard data" => "等待仪表盘数据",
        "Enter an admin token in Settings or Connection, then refresh." => "请在设置或连接面板输入管理员令牌，然后刷新。",
        "Virtual models" => "虚拟模型",
        "API keys" => "API 密钥",
        "Usage summary" => "用量概览",
        "Requests" => "请求数",
        "Input tokens" => "输入 Token",
        "Output tokens" => "输出 Token",
        "Cost (micros)" => "成本（微单位）",
        "Provider health" => "提供商健康状态",
        "No providers loaded" => "尚未加载提供商",
        "Configured" => "已配置",
        "Disabled" => "已禁用",
        "Gateway readiness" => "网关就绪状态",
        "Status has not been checked." => "尚未检查状态。",
        "Routing targets" => "路由目标",
        "targets" => "个目标",
        "enabled" => "已启用",
        "disabled" => "已禁用",
        "No virtual models loaded" => "尚未加载虚拟模型",
        "Recent requests" => "近期请求",
        "No recent requests" => "没有近期请求",
        "All kinds" => "所有类型",
        "Sort: kind" => "排序：类型",
        "Sort: health" => "排序：健康状态",
        "Sort: name" => "排序：名称",
        "Connection and model details" => "连接和模型详情",
        "Last test / sync" => "最近测试 / 同步",
        "No recent operation" => "暂无操作记录",
        "Active" => "运行中",
        "Credential metadata (redacted)" => "凭据元数据（已隐藏）",
        "Preferences" => "偏好设置",
        "Language" => "语言",
        "Text and interface scale" => "文字和界面缩放",
        "Current scale" => "当前缩放",
        "UI scale" => "界面缩放",
        "Save preferences" => "保存偏好",
        "Local API connection" => "本地 API 连接",
        "API base URL" => "API 基础 URL",
        "Listen host" => "监听主机",
        "Listen port" => "监听端口",
        "Admin token (memory only)" => "管理员令牌（仅内存）",
        "Allow remote connections when starting local serve" => "启动本地服务时允许远程连接",
        "Remote binding exposes the gateway on your network; use a firewall and protect the admin token." => "远程监听会将网关暴露到网络；请配置防火墙并保护管理员令牌。",
        "Invalid API base URL" => "API 基础 URL 无效",
        "Check connection" => "检查连接",
        "Save connection settings" => "保存连接设置",
        "Runtime and security" => "运行状态和安全",
        "No status loaded" => "尚未加载状态",
        "Refresh status to inspect runtime configuration." => "刷新状态以检查运行时配置。",
        "Workbench" => "工作台",
        "Access control" => "访问控制",
        "Observability and operations" => "观测运维",
        "System settings" => "系统设置",
        "Providers and connections" => "供应商与连接",
        "Model catalog" => "模型目录",
        "Route rules" => "路由规则",
        "Logs and usage" => "日志与用量",
        "Gateway connection" => "网关连接",
        "Expand this workspace category." => "展开或收起此功能大类。",
        "Expand or collapse this workspace category." => "展开或收起此功能大类。",
        "Expand or collapse this function group." => "展开或收起此功能小类。",
        "Reload overview data from the Admin API." => "从管理 API 重新加载总览数据。",
        "Check health, readiness, and admin status." => "检查健康、就绪和管理员状态。",
        "Open model testing with a minimal-token request." => "打开最小 Token 连接测试。",
        "Open text and image model testing." => "打开图文模型测试。",
        "Reload providers and their discovered models." => "重新加载供应商及其发现的模型。",
        "Reload the model catalog from the gateway." => "从网关重新加载模型目录。",
        "Focus provider search and filters." => "聚焦供应商搜索和筛选。",
        "Focus model search and filters." => "聚焦模型搜索和筛选。",
        "Open route target orchestration." => "打开路由目标编排。",
        "Validate the selected route graph." => "验证当前路由图。",
        "Open API key management." => "打开 API 密钥管理。",
        "Show recent request logs in the overview." => "在总览中显示近期请求日志。",
        "Show usage and cost information in the overview." => "在总览中显示用量和成本。",
        "Select a virtual model to edit its route targets." => "请选择虚拟模型以编辑路由目标。",
        _ => english,
    }
}

fn load_desktop_settings() -> (PathBuf, DesktopSettings, Option<String>) {
    let path = ProjectDirs::from("com", "OpenResponsor", "OpenResponsor")
        .map(|directories| directories.config_dir().join("desktop.json"))
        .unwrap_or_else(|| PathBuf::from(".openresponsor-desktop").join("desktop.json"));
    match fs::read(&path) {
        Ok(bytes) => match serde_json::from_slice::<DesktopSettings>(&bytes) {
            Ok(mut settings) => {
                settings.scale_percent = normalize_scale_percent(settings.scale_percent);
                settings.sidebar_width = settings
                    .sidebar_width
                    .clamp(NAV_COLUMN_MIN_WIDTH as u16, NAV_COLUMN_MAX_WIDTH as u16);
                settings.nav_column_widths = settings.nav_column_widths.map(|width| {
                    width.clamp(NAV_COLUMN_MIN_WIDTH as u16, NAV_COLUMN_MAX_WIDTH as u16)
                });
                (path, settings, None)
            }
            Err(error) => (
                path,
                DesktopSettings::default(),
                Some(format!("Desktop settings could not be read: {error}")),
            ),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            (path, DesktopSettings::default(), None)
        }
        Err(error) => (
            path,
            DesktopSettings::default(),
            Some(format!("Desktop settings could not be loaded: {error}")),
        ),
    }
}

fn validate_api_base_url(value: &str) -> Result<String> {
    let value = value.trim().trim_end_matches('/');
    let valid_scheme = value.starts_with("http://") || value.starts_with("https://");
    if !valid_scheme
        || value.chars().any(char::is_whitespace)
        || value.contains('?')
        || value.contains('#')
    {
        bail!("API base URL must be an http(s) URL without query or fragment");
    }
    let authority = value
        .split_once("://")
        .map(|(_, remainder)| remainder)
        .unwrap_or_default()
        .split('/')
        .next()
        .unwrap_or_default();
    if authority.is_empty() || authority.contains('@') {
        bail!("API base URL must include a host and must not contain user credentials");
    }
    Ok(value.to_string())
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

fn model_owner(model: &Value, provider: &str) -> String {
    model
        .get("owned_by")
        .or_else(|| model.get("owner"))
        .or_else(|| model.get("model_owner"))
        .or_else(|| model.get("organization"))
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(provider)
        .to_string()
}

fn model_protocol(model: &Value, provider_kind: &str) -> String {
    model
        .get("protocol")
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .unwrap_or_else(|| provider_kind.to_string())
}

fn model_connection(model: &Value, base_url: &str) -> String {
    model
        .get("base_url")
        .or_else(|| model.get("api_base_url"))
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(base_url)
        .to_string()
}

fn model_capabilities(model: &Value) -> Vec<String> {
    model
        .get("capabilities")
        .and_then(Value::as_object)
        .map(|items| {
            items
                .iter()
                .filter_map(|(key, value)| {
                    value
                        .as_bool()
                        .filter(|enabled| *enabled)
                        .map(|_| key.clone())
                })
                .collect()
        })
        .unwrap_or_default()
}

fn capability_label(capability: &str) -> &'static str {
    match capability {
        "chat" => "Chat",
        "streaming" => "Streaming",
        "tools" => "Tools",
        "vision" => "Vision",
        "reasoning" => "Reasoning",
        "embeddings" => "Embeddings",
        "audio" => "Audio",
        "images" => "Images",
        "structured_output" => "Structured output",
        "image_edit" => "Image edit",
        "image_variation" => "Image variation",
        _ => "Capability",
    }
}

fn icon_color(icon: IconGlyph) -> egui::Color32 {
    match icon {
        IconGlyph::Provider => egui::Color32::from_rgb(112, 126, 255),
        IconGlyph::Model => egui::Color32::from_rgb(88, 206, 180),
        IconGlyph::Routing => egui::Color32::from_rgb(244, 174, 70),
        IconGlyph::Key => egui::Color32::from_rgb(243, 126, 205),
        IconGlyph::Testing => egui::Color32::from_rgb(246, 207, 80),
        IconGlyph::Language => egui::Color32::from_rgb(86, 190, 238),
        IconGlyph::Add => egui::Color32::from_rgb(68, 195, 132),
        IconGlyph::Refresh => egui::Color32::from_rgb(86, 164, 236),
        IconGlyph::Edit => egui::Color32::from_rgb(143, 157, 224),
        IconGlyph::Delete => egui::Color32::from_rgb(224, 92, 102),
        IconGlyph::Test => egui::Color32::from_rgb(92, 199, 146),
        IconGlyph::Sync => egui::Color32::from_rgb(83, 172, 230),
        IconGlyph::Toggle => egui::Color32::from_rgb(234, 169, 69),
        IconGlyph::Connection => egui::Color32::from_rgb(62, 207, 133),
        IconGlyph::Protocol => egui::Color32::from_rgb(165, 130, 245),
        IconGlyph::Load => egui::Color32::from_rgb(83, 172, 230),
        IconGlyph::Send => egui::Color32::from_rgb(92, 199, 146),
        IconGlyph::Image => egui::Color32::from_rgb(224, 144, 75),
        IconGlyph::Clear => egui::Color32::from_rgb(175, 145, 200),
        IconGlyph::Remove => egui::Color32::from_rgb(224, 92, 102),
        IconGlyph::Gear => egui::Color32::from_rgb(160, 174, 194),
        IconGlyph::Audio => egui::Color32::from_rgb(229, 120, 181),
        IconGlyph::Monitor => egui::Color32::from_rgb(79, 184, 255),
        IconGlyph::Database => egui::Color32::from_rgb(115, 216, 184),
        IconGlyph::Logs => egui::Color32::from_rgb(194, 151, 255),
        IconGlyph::Filter => egui::Color32::from_rgb(255, 184, 88),
        _ => egui::Color32::from_rgb(180, 190, 210),
    }
}

fn icon_hint(icon: IconGlyph) -> &'static str {
    match icon {
        IconGlyph::Back => "Return to the previous workspace",
        IconGlyph::Collapse | IconGlyph::Expand => "Expand or collapse",
        IconGlyph::Overview | IconGlyph::Monitor => "Open the workspace overview",
        IconGlyph::Provider | IconGlyph::Database => "Manage providers and connections",
        IconGlyph::Model => "Manage model resources",
        IconGlyph::Routing => "Open route orchestration",
        IconGlyph::Key => "Manage access credentials",
        IconGlyph::Testing | IconGlyph::Test => "Run a model test",
        IconGlyph::Language => "Change language",
        IconGlyph::Add => "Create a new resource",
        IconGlyph::Refresh | IconGlyph::Sync => "Reload current data",
        IconGlyph::Edit => "Edit this resource",
        IconGlyph::Delete | IconGlyph::Remove => "Remove or cancel this resource",
        IconGlyph::Toggle => "Start or stop the service",
        IconGlyph::Connection => "Open connection controls",
        IconGlyph::Protocol => "Show the protocol",
        IconGlyph::Load => "Load a local file",
        IconGlyph::Send => "Send the current request",
        IconGlyph::Image => "Add an image",
        IconGlyph::Clear => "Clear the current state",
        IconGlyph::Gear => "Open preferences",
        IconGlyph::Audio => "Audio capability",
        IconGlyph::Logs => "Open logs and usage",
        IconGlyph::Filter => "Filter the current list",
    }
}

fn draw_icon(ui: &mut egui::Ui, icon: IconGlyph, size: f32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    paint_icon(ui.painter(), rect, icon, icon_color(icon));
}

fn icon_button(ui: &mut egui::Ui, icon: IconGlyph, label: &str) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(34.0, 34.0), egui::Sense::click());
    if response.hovered() {
        ui.painter().rect_filled(
            rect,
            egui::CornerRadius::same(5),
            egui::Color32::from_rgb(37, 76, 112),
        );
    }
    if response.hovered() || response.has_focus() {
        ui.painter().rect_stroke(
            rect.shrink(1.0),
            egui::CornerRadius::same(5),
            egui::Stroke::new(
                if response.has_focus() {
                    2.0_f32
                } else {
                    1.0_f32
                },
                if response.has_focus() {
                    egui::Color32::from_rgb(105, 203, 255)
                } else {
                    egui::Color32::from_rgb(64, 143, 210)
                },
            ),
            egui::StrokeKind::Inside,
        );
    }
    paint_icon(
        ui.painter(),
        rect.shrink(8.0),
        icon,
        icon_color(icon).gamma_multiply(if response.hovered() || response.has_focus() {
            1.25
        } else {
            1.0
        }),
    );
    response.on_hover_text(format!("{label} — {}", icon_hint(icon)))
}

fn paint_icon(painter: &egui::Painter, rect: egui::Rect, icon: IconGlyph, color: egui::Color32) {
    let stroke = egui::Stroke::new((rect.width() * 0.11).clamp(1.55, 2.6), color);
    let center = rect.center();
    let radius = rect.width() * 0.34;
    let left = rect.left() + rect.width() * 0.2;
    let right = rect.right() - rect.width() * 0.2;
    let top = rect.top() + rect.height() * 0.2;
    let bottom = rect.bottom() - rect.height() * 0.2;
    let line = |from: egui::Pos2, to: egui::Pos2| painter.line_segment([from, to], stroke);
    match icon {
        IconGlyph::Back => {
            line(egui::pos2(right, center.y), egui::pos2(left, center.y));
            line(
                egui::pos2(left, center.y),
                egui::pos2(left + rect.width() * 0.24, top),
            );
            line(
                egui::pos2(left, center.y),
                egui::pos2(left + rect.width() * 0.24, bottom),
            );
        }
        IconGlyph::Collapse | IconGlyph::Expand => {
            let direction = if matches!(icon, IconGlyph::Collapse) {
                -1.0
            } else {
                1.0
            };
            line(
                center + egui::vec2(direction * radius * 0.55, -radius),
                center + egui::vec2(-direction * radius * 0.55, 0.0),
            );
            line(
                center + egui::vec2(-direction * radius * 0.55, 0.0),
                center + egui::vec2(direction * radius * 0.55, radius),
            );
        }
        IconGlyph::Overview => {
            let screen = egui::Rect::from_min_max(
                egui::pos2(left, top),
                egui::pos2(right, bottom - rect.height() * 0.18),
            );
            painter.rect_stroke(
                screen,
                egui::CornerRadius::same(2),
                stroke,
                egui::StrokeKind::Middle,
            );
            line(
                egui::pos2(center.x, screen.bottom()),
                egui::pos2(center.x, bottom),
            );
            line(
                egui::pos2(center.x - radius * 0.6, bottom),
                egui::pos2(center.x + radius * 0.6, bottom),
            );
        }
        IconGlyph::Provider | IconGlyph::Database => {
            if matches!(icon, IconGlyph::Database) {
                let body = egui::Rect::from_min_max(
                    egui::pos2(left, center.y - radius * 0.62),
                    egui::pos2(right, center.y + radius * 0.62),
                );
                painter.rect_filled(
                    body,
                    egui::CornerRadius::same(3),
                    color.gamma_multiply(0.16),
                );
                painter.rect_stroke(
                    body,
                    egui::CornerRadius::same(3),
                    stroke,
                    egui::StrokeKind::Middle,
                );
                line(
                    egui::pos2(body.left(), body.top()),
                    egui::pos2(body.right(), body.top()),
                );
                line(
                    egui::pos2(body.left(), body.bottom()),
                    egui::pos2(body.right(), body.bottom()),
                );
                return;
            }
            for offset in [-0.55, 0.0, 0.55] {
                let y = center.y + radius * offset;
                let box_rect = egui::Rect::from_center_size(
                    egui::pos2(center.x, y),
                    egui::vec2(rect.width() * 0.62, rect.height() * 0.35),
                );
                painter.rect_stroke(
                    box_rect,
                    egui::CornerRadius::same(2),
                    stroke,
                    egui::StrokeKind::Middle,
                );
                painter.rect_filled(
                    egui::Rect::from_center_size(
                        egui::pos2(box_rect.left() + box_rect.width() * 0.18, y),
                        egui::vec2(stroke.width * 1.6, stroke.width * 1.6),
                    ),
                    egui::CornerRadius::same(0),
                    color,
                );
            }
        }
        IconGlyph::Model => {
            let box_rect =
                egui::Rect::from_center_size(center, egui::vec2(radius * 1.65, radius * 1.65));
            painter.rect_stroke(
                box_rect,
                egui::CornerRadius::same(3),
                stroke,
                egui::StrokeKind::Middle,
            );
            line(
                egui::pos2(box_rect.left(), center.y),
                egui::pos2(box_rect.right(), center.y),
            );
            line(
                egui::pos2(center.x, box_rect.top()),
                egui::pos2(center.x, box_rect.bottom()),
            );
        }
        IconGlyph::Routing | IconGlyph::Connection => {
            let points = [
                egui::pos2(left + radius * 0.2, center.y),
                egui::pos2(right - radius * 0.2, top + radius * 0.1),
                egui::pos2(right - radius * 0.2, bottom - radius * 0.1),
            ];
            line(points[0], points[1]);
            line(points[0], points[2]);
            for point in points {
                painter.rect_filled(
                    egui::Rect::from_center_size(point, egui::vec2(radius * 0.42, radius * 0.42)),
                    egui::CornerRadius::same(1),
                    color,
                );
            }
        }
        IconGlyph::Key => {
            painter.rect_stroke(
                egui::Rect::from_center_size(
                    egui::pos2(left + radius * 0.55, center.y),
                    egui::vec2(radius * 0.78, radius * 0.78),
                ),
                egui::CornerRadius::same(1),
                stroke,
                egui::StrokeKind::Middle,
            );
            line(
                egui::pos2(left + radius, center.y),
                egui::pos2(right, center.y),
            );
            line(
                egui::pos2(right - radius * 0.35, center.y),
                egui::pos2(right - radius * 0.35, center.y + radius * 0.42),
            );
        }
        IconGlyph::Testing | IconGlyph::Test => {
            painter.rect_stroke(
                egui::Rect::from_center_size(center, egui::vec2(radius * 1.7, radius * 1.7)),
                egui::CornerRadius::same(2),
                stroke,
                egui::StrokeKind::Middle,
            );
            let points = [
                egui::pos2(center.x - radius * 0.25, center.y - radius * 0.42),
                egui::pos2(center.x + radius * 0.48, center.y),
                egui::pos2(center.x - radius * 0.25, center.y + radius * 0.42),
            ];
            painter.add(egui::Shape::convex_polygon(
                points.to_vec(),
                color,
                egui::Stroke::NONE,
            ));
        }
        IconGlyph::Gear => {
            painter.rect_stroke(
                egui::Rect::from_center_size(center, egui::vec2(radius * 1.2, radius * 1.2)),
                egui::CornerRadius::same(1),
                stroke,
                egui::StrokeKind::Middle,
            );
            painter.rect_filled(
                egui::Rect::from_center_size(center, egui::vec2(radius * 0.34, radius * 0.34)),
                egui::CornerRadius::same(0),
                color,
            );
            for index in 0..8 {
                let angle = std::f32::consts::TAU * index as f32 / 8.0;
                let direction = egui::vec2(angle.cos(), angle.sin());
                line(
                    center + direction * radius * 0.78,
                    center + direction * radius * 1.12,
                );
            }
        }
        IconGlyph::Language => {
            painter.rect_stroke(
                egui::Rect::from_center_size(center, egui::vec2(radius * 1.9, radius * 1.9)),
                egui::CornerRadius::same(1),
                stroke,
                egui::StrokeKind::Middle,
            );
            line(
                egui::pos2(center.x - radius, center.y),
                egui::pos2(center.x + radius, center.y),
            );
            line(
                egui::pos2(center.x, center.y - radius),
                egui::pos2(center.x, center.y + radius),
            );
        }
        IconGlyph::Add | IconGlyph::Remove => {
            line(
                egui::pos2(center.x - radius, center.y),
                egui::pos2(center.x + radius, center.y),
            );
            if matches!(icon, IconGlyph::Add) {
                line(
                    egui::pos2(center.x, center.y - radius),
                    egui::pos2(center.x, center.y + radius),
                );
            }
        }
        IconGlyph::Refresh | IconGlyph::Sync => {
            painter.rect_stroke(
                egui::Rect::from_center_size(center, egui::vec2(radius * 1.55, radius * 1.55)),
                egui::CornerRadius::same(1),
                stroke,
                egui::StrokeKind::Middle,
            );
            let arrow = if matches!(icon, IconGlyph::Refresh) {
                egui::pos2(center.x + radius * 0.65, center.y - radius * 0.45)
            } else {
                egui::pos2(center.x - radius * 0.65, center.y + radius * 0.45)
            };
            painter.rect_filled(
                egui::Rect::from_center_size(
                    arrow,
                    egui::vec2(stroke.width * 2.0, stroke.width * 2.0),
                ),
                egui::CornerRadius::same(0),
                color,
            );
            line(arrow, center + egui::vec2(0.0, -radius * 0.45));
        }
        IconGlyph::Edit => {
            line(
                egui::pos2(left + radius * 0.1, bottom - radius * 0.1),
                egui::pos2(right - radius * 0.1, top + radius * 0.1),
            );
            line(
                egui::pos2(left + radius * 0.1, bottom - radius * 0.1),
                egui::pos2(left + radius * 0.55, bottom - radius * 0.2),
            );
        }
        IconGlyph::Delete => {
            painter.rect_stroke(
                egui::Rect::from_min_max(
                    egui::pos2(left + radius * 0.2, top + radius * 0.35),
                    egui::pos2(right - radius * 0.2, bottom),
                ),
                egui::CornerRadius::same(2),
                stroke,
                egui::StrokeKind::Middle,
            );
            line(
                egui::pos2(left, top + radius * 0.25),
                egui::pos2(right, top + radius * 0.25),
            );
            line(
                egui::pos2(center.x - radius * 0.35, top),
                egui::pos2(center.x + radius * 0.35, top),
            );
        }
        IconGlyph::Toggle => {
            painter.rect_stroke(
                egui::Rect::from_center_size(center, egui::vec2(radius * 1.55, radius * 1.55)),
                egui::CornerRadius::same(1),
                stroke,
                egui::StrokeKind::Middle,
            );
            line(
                egui::pos2(center.x, top),
                egui::pos2(center.x, center.y + radius * 0.1),
            );
        }
        IconGlyph::Protocol => {
            let paper = egui::Rect::from_min_max(
                egui::pos2(left + radius * 0.25, top),
                egui::pos2(right - radius * 0.25, bottom),
            );
            painter.rect_stroke(
                paper,
                egui::CornerRadius::same(2),
                stroke,
                egui::StrokeKind::Middle,
            );
            for offset in [-0.35, 0.0, 0.35] {
                let y = center.y + radius * offset;
                line(
                    egui::pos2(paper.left() + radius * 0.2, y),
                    egui::pos2(paper.right() - radius * 0.2, y),
                );
            }
        }
        IconGlyph::Load => {
            line(
                egui::pos2(center.x, top),
                egui::pos2(center.x, center.y + radius * 0.25),
            );
            line(
                egui::pos2(center.x, center.y + radius * 0.25),
                egui::pos2(center.x - radius * 0.45, center.y - radius * 0.15),
            );
            line(
                egui::pos2(center.x, center.y + radius * 0.25),
                egui::pos2(center.x + radius * 0.45, center.y - radius * 0.15),
            );
            line(egui::pos2(left, bottom), egui::pos2(right, bottom));
        }
        IconGlyph::Send => {
            let points = [
                egui::pos2(left, top),
                egui::pos2(right, center.y),
                egui::pos2(left, bottom),
                egui::pos2(left + radius * 0.3, center.y),
                egui::pos2(left, top),
            ];
            painter.add(egui::Shape::line(points.to_vec(), stroke));
        }
        IconGlyph::Image => {
            let image_rect =
                egui::Rect::from_min_max(egui::pos2(left, top), egui::pos2(right, bottom));
            painter.rect_stroke(
                image_rect,
                egui::CornerRadius::same(2),
                stroke,
                egui::StrokeKind::Middle,
            );
            painter.rect_filled(
                egui::Rect::from_center_size(
                    egui::pos2(
                        image_rect.right() - radius * 0.35,
                        image_rect.top() + radius * 0.35,
                    ),
                    egui::vec2(radius * 0.24, radius * 0.24),
                ),
                egui::CornerRadius::same(0),
                color,
            );
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(
                        image_rect.left() + radius * 0.1,
                        image_rect.bottom() - radius * 0.1,
                    ),
                    egui::pos2(center.x - radius * 0.1, center.y),
                    egui::pos2(center.x + radius * 0.1, center.y + radius * 0.2),
                    egui::pos2(
                        image_rect.right() - radius * 0.1,
                        image_rect.top() + radius * 0.3,
                    ),
                ],
                stroke,
            ));
        }
        IconGlyph::Clear => {
            painter.rect_stroke(
                egui::Rect::from_center_size(center, egui::vec2(radius * 1.55, radius * 1.55)),
                egui::CornerRadius::same(1),
                stroke,
                egui::StrokeKind::Middle,
            );
            line(
                egui::pos2(center.x - radius * 0.35, center.y - radius * 0.35),
                egui::pos2(center.x + radius * 0.35, center.y + radius * 0.35),
            );
            line(
                egui::pos2(center.x + radius * 0.35, center.y - radius * 0.35),
                egui::pos2(center.x - radius * 0.35, center.y + radius * 0.35),
            );
        }
        IconGlyph::Audio => {
            for (offset, height) in [(-0.6, 0.35), (-0.25, 0.7), (0.1, 0.95), (0.45, 0.55)] {
                let x = center.x + radius * offset;
                line(
                    egui::pos2(x, center.y - radius * height),
                    egui::pos2(x, center.y + radius * height),
                );
            }
        }
        IconGlyph::Monitor => {
            let screen = egui::Rect::from_min_max(
                egui::pos2(left, top),
                egui::pos2(right, bottom - radius * 0.3),
            );
            painter.rect_filled(
                screen,
                egui::CornerRadius::same(3),
                color.gamma_multiply(0.14),
            );
            painter.rect_stroke(
                screen,
                egui::CornerRadius::same(3),
                stroke,
                egui::StrokeKind::Middle,
            );
            line(
                egui::pos2(center.x, screen.bottom()),
                egui::pos2(center.x, bottom),
            );
            line(
                egui::pos2(left + radius * 0.1, bottom),
                egui::pos2(right - radius * 0.1, bottom),
            );
        }
        IconGlyph::Logs => {
            let paper = egui::Rect::from_min_max(
                egui::pos2(left + radius * 0.18, top),
                egui::pos2(right - radius * 0.18, bottom),
            );
            painter.rect_filled(
                paper,
                egui::CornerRadius::same(2),
                color.gamma_multiply(0.12),
            );
            painter.rect_stroke(
                paper,
                egui::CornerRadius::same(2),
                stroke,
                egui::StrokeKind::Middle,
            );
            for offset in [-0.35, 0.0, 0.35] {
                let y = center.y + radius * offset;
                painter.rect_filled(
                    egui::Rect::from_center_size(
                        egui::pos2(paper.left() + radius * 0.22, y),
                        egui::vec2(stroke.width * 1.4, stroke.width * 1.4),
                    ),
                    egui::CornerRadius::same(0),
                    color,
                );
                line(
                    egui::pos2(paper.left() + radius * 0.48, y),
                    egui::pos2(paper.right() - radius * 0.18, y),
                );
            }
        }
        IconGlyph::Filter => {
            let points = vec![
                egui::pos2(left, top),
                egui::pos2(right, top),
                egui::pos2(center.x + radius * 0.18, center.y),
                egui::pos2(center.x + radius * 0.18, bottom),
                egui::pos2(center.x - radius * 0.18, bottom - radius * 0.18),
                egui::pos2(center.x - radius * 0.18, center.y),
            ];
            painter.add(egui::Shape::convex_polygon(
                points,
                color.gamma_multiply(0.18),
                stroke,
            ));
        }
    }
}

fn graphic_button(
    ui: &mut egui::Ui,
    graphic_mode: bool,
    icon: IconGlyph,
    label: &str,
) -> egui::Response {
    graphic_button_enabled(ui, graphic_mode, true, icon, label)
}

fn graphic_button_enabled(
    ui: &mut egui::Ui,
    graphic_mode: bool,
    enabled: bool,
    icon: IconGlyph,
    label: &str,
) -> egui::Response {
    let text_color = if enabled {
        ui.visuals().widgets.inactive.fg_stroke.color
    } else {
        ui.visuals()
            .widgets
            .noninteractive
            .fg_stroke
            .color
            .gamma_multiply(0.45)
    };
    let font = egui::TextStyle::Button.resolve(ui.style());
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font.clone(), text_color);
    let width = galley.size().x + ui.spacing().button_padding.x * 2.0 + 24.0;
    let height = ui.spacing().interact_size.y.max(30.0);
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), sense);
    if response.hovered() {
        ui.painter().rect_filled(
            rect,
            egui::CornerRadius::same(5),
            egui::Color32::from_rgb(37, 76, 112),
        );
    }
    if response.hovered() || response.has_focus() {
        ui.painter().rect_stroke(
            rect.shrink(1.0),
            egui::CornerRadius::same(5),
            egui::Stroke::new(
                if response.has_focus() {
                    2.0_f32
                } else {
                    1.0_f32
                },
                if response.has_focus() {
                    egui::Color32::from_rgb(105, 203, 255)
                } else {
                    egui::Color32::from_rgb(64, 143, 210)
                },
            ),
            egui::StrokeKind::Inside,
        );
    }
    let mut text_left = rect.left() + ui.spacing().button_padding.x;
    let icon_size = if graphic_mode { 18.0 } else { 16.0 };
    let icon_rect = egui::Rect::from_center_size(
        egui::pos2(text_left + 9.0, rect.center().y),
        egui::vec2(icon_size, icon_size),
    );
    paint_icon(
        ui.painter(),
        icon_rect,
        icon,
        icon_color(icon).gamma_multiply(if response.hovered() || response.has_focus() {
            1.25
        } else if graphic_mode {
            1.0
        } else {
            0.82
        }),
    );
    text_left += 22.0;
    ui.painter().galley(
        egui::pos2(text_left, rect.center().y - galley.size().y / 2.0),
        galley,
        text_color,
    );
    response.on_hover_text(format!("{label} — {}", icon_hint(icon)))
}

fn icon_badge(
    ui: &mut egui::Ui,
    icon: IconGlyph,
    label: &str,
    graphic_mode: bool,
) -> egui::Response {
    let response = ui
        .horizontal(|ui| {
            draw_icon(ui, icon, if graphic_mode { 15.0 } else { 13.0 });
            ui.label(egui::RichText::new(label).small().color(if graphic_mode {
                icon_color(icon)
            } else {
                egui::Color32::from_rgb(183, 195, 213)
            }))
            .on_hover_text(label);
            let rect = ui.min_rect();
            ui.interact(
                rect,
                ui.id().with(("icon-badge", label)),
                egui::Sense::click(),
            )
        })
        .inner;
    if response.hovered() || response.has_focus() {
        ui.painter().rect_stroke(
            response.rect.shrink(1.0),
            egui::CornerRadius::same(3),
            egui::Stroke::new(
                if response.has_focus() {
                    2.0_f32
                } else {
                    1.0_f32
                },
                icon_color(icon),
            ),
            egui::StrokeKind::Inside,
        );
    }
    response.on_hover_text(label)
}

#[derive(Debug, Clone, Copy)]
struct ProviderBrand {
    wordmark: &'static str,
    color: egui::Color32,
    logo: Option<&'static [u8]>,
}

const OPENAI_LOGO: &[u8] = include_bytes!("../assets/provider-logos/openai.svg");
const ANTHROPIC_LOGO: &[u8] = include_bytes!("../assets/provider-logos/anthropic.svg");
const GOOGLE_GEMINI_LOGO: &[u8] = include_bytes!("../assets/provider-logos/google_gemini.svg");
const AZURE_LOGO: &[u8] = include_bytes!("../assets/provider-logos/azure.svg");
const AWS_LOGO: &[u8] = include_bytes!("../assets/provider-logos/aws.svg");
const BEDROCK_LOGO: &[u8] = include_bytes!("../assets/provider-logos/bedrock.svg");
const MISTRAL_LOGO: &[u8] = include_bytes!("../assets/provider-logos/mistral.svg");
const GROQ_LOGO: &[u8] = include_bytes!("../assets/provider-logos/groq.svg");
const DEEPSEEK_LOGO: &[u8] = include_bytes!("../assets/provider-logos/deepseek.svg");
const QWEN_LOGO: &[u8] = include_bytes!("../assets/provider-logos/qwen.svg");
const ZHIPU_LOGO: &[u8] = include_bytes!("../assets/provider-logos/zhipu.svg");
const OLLAMA_LOGO: &[u8] = include_bytes!("../assets/provider-logos/ollama.svg");
const OPENROUTER_LOGO: &[u8] = include_bytes!("../assets/provider-logos/openrouter.svg");

fn provider_brand(name: &str, kind: &str, base_url: &str) -> ProviderBrand {
    let value = format!("{name} {kind} {base_url}").to_ascii_lowercase();
    if value.contains("anthropic") {
        ProviderBrand {
            wordmark: "Anthropic",
            color: egui::Color32::from_rgb(224, 132, 84),
            logo: Some(ANTHROPIC_LOGO),
        }
    } else if value.contains("gemini") || value.contains("google") {
        ProviderBrand {
            wordmark: "Google Gemini",
            color: egui::Color32::from_rgb(76, 155, 240),
            logo: Some(GOOGLE_GEMINI_LOGO),
        }
    } else if value.contains("azure") {
        ProviderBrand {
            wordmark: "Azure",
            color: egui::Color32::from_rgb(48, 153, 235),
            logo: Some(AZURE_LOGO),
        }
    } else if value.contains("bedrock") {
        ProviderBrand {
            wordmark: "Amazon Bedrock",
            color: egui::Color32::from_rgb(241, 165, 66),
            logo: Some(BEDROCK_LOGO),
        }
    } else if value.contains("aws") {
        ProviderBrand {
            wordmark: "AWS",
            color: egui::Color32::from_rgb(241, 165, 66),
            logo: Some(AWS_LOGO),
        }
    } else if value.contains("mistral") {
        ProviderBrand {
            wordmark: "Mistral",
            color: egui::Color32::from_rgb(235, 115, 78),
            logo: Some(MISTRAL_LOGO),
        }
    } else if value.contains("groq") {
        ProviderBrand {
            wordmark: "Groq",
            color: egui::Color32::from_rgb(218, 90, 156),
            logo: Some(GROQ_LOGO),
        }
    } else if value.contains("deepseek") {
        ProviderBrand {
            wordmark: "DeepSeek",
            color: egui::Color32::from_rgb(70, 150, 225),
            logo: Some(DEEPSEEK_LOGO),
        }
    } else if value.contains("qwen")
        || value.contains("aliyun")
        || value.contains("alibaba")
        || value.contains("通义")
        || value.contains("阿里")
    {
        ProviderBrand {
            wordmark: "Qwen",
            color: egui::Color32::from_rgb(102, 108, 226),
            logo: Some(QWEN_LOGO),
        }
    } else if value.contains("zhipu") || value.contains("glm") || value.contains("智谱") {
        ProviderBrand {
            wordmark: "Zhipu",
            color: egui::Color32::from_rgb(79, 178, 154),
            logo: Some(ZHIPU_LOGO),
        }
    } else if value.contains("ollama") {
        ProviderBrand {
            wordmark: "Ollama",
            color: egui::Color32::from_rgb(114, 192, 128),
            logo: Some(OLLAMA_LOGO),
        }
    } else if value.contains("openrouter") {
        ProviderBrand {
            wordmark: "OpenRouter",
            color: egui::Color32::from_rgb(160, 126, 235),
            logo: Some(OPENROUTER_LOGO),
        }
    } else if value.contains("openai") {
        ProviderBrand {
            wordmark: "OpenAI",
            color: egui::Color32::from_rgb(78, 194, 154),
            logo: Some(OPENAI_LOGO),
        }
    } else {
        ProviderBrand {
            wordmark: "Provider",
            color: egui::Color32::from_rgb(140, 151, 173),
            logo: None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct ProtocolBadge {
    label: &'static str,
    icon: IconGlyph,
    color: egui::Color32,
}

fn protocol_badge(kind: &str, name: &str, base_url: &str) -> ProtocolBadge {
    let value = format!("{kind} {name} {base_url}").to_ascii_lowercase();
    if value.contains("anthropic") {
        ProtocolBadge {
            label: "Anthropic",
            icon: IconGlyph::Protocol,
            color: egui::Color32::from_rgb(224, 132, 84),
        }
    } else if value.contains("gemini") || value.contains("google") {
        ProtocolBadge {
            label: "Gemini",
            icon: IconGlyph::Protocol,
            color: egui::Color32::from_rgb(76, 155, 240),
        }
    } else if value.contains("azure") {
        ProtocolBadge {
            label: "Azure",
            icon: IconGlyph::Protocol,
            color: egui::Color32::from_rgb(48, 153, 235),
        }
    } else if value.contains("bedrock") || value.contains("aws") {
        ProtocolBadge {
            label: "Bedrock",
            icon: IconGlyph::Protocol,
            color: egui::Color32::from_rgb(241, 165, 66),
        }
    } else {
        ProtocolBadge {
            label: "OpenAI-compatible",
            icon: IconGlyph::Protocol,
            color: egui::Color32::from_rgb(78, 194, 154),
        }
    }
}

fn protocol_pill(ui: &mut egui::Ui, badge: ProtocolBadge, graphic_mode: bool) {
    ui.horizontal(|ui| {
        if graphic_mode {
            draw_icon(ui, badge.icon, 13.0);
        }
        ui.label(egui::RichText::new(badge.label).small().color(badge.color))
            .on_hover_text(badge.label);
    });
}

fn capability_color(capability: &str) -> egui::Color32 {
    match capability {
        "vision" | "images" => egui::Color32::from_rgb(110, 172, 245),
        "reasoning" => egui::Color32::from_rgb(236, 163, 73),
        "embedding" | "embeddings" => egui::Color32::from_rgb(177, 125, 238),
        "audio" => egui::Color32::from_rgb(229, 120, 181),
        "tools" | "structured_output" => egui::Color32::from_rgb(82, 199, 157),
        _ => egui::Color32::from_rgb(143, 160, 184),
    }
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

fn capability_pill(ui: &mut egui::Ui, capability: &str, graphic_mode: bool, language: Language) {
    let label = translate(language, capability_label(capability));
    let icon = match capability {
        "vision" | "images" | "image_edit" | "image_variation" => IconGlyph::Image,
        "audio" => IconGlyph::Audio,
        "embeddings" => IconGlyph::Model,
        "tools" => IconGlyph::Routing,
        "streaming" => IconGlyph::Connection,
        "structured_output" => IconGlyph::Protocol,
        _ => IconGlyph::Testing,
    };
    ui.horizontal(|ui| {
        if graphic_mode {
            draw_icon(ui, icon, 13.0);
        }
        ui.label(
            egui::RichText::new(label)
                .small()
                .color(capability_color(capability)),
        )
        .on_hover_text(label);
    });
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

fn draw_empty_state(ui: &mut egui::Ui, title: &str, _detail: &str) {
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.vertical_centered(|ui| {
            ui.add_space(18.0);
            ui.heading(title);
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

fn system_cjk_font_candidates() -> Vec<PathBuf> {
    let mut candidates = Vec::new();

    #[cfg(target_os = "windows")]
    {
        if let Some(windows_dir) = std::env::var_os("WINDIR") {
            let font_dir = PathBuf::from(windows_dir).join("Fonts");
            for file_name in ["msyh.ttc", "Deng.ttf", "simsun.ttc", "NotoSansSC-VF.ttf"] {
                candidates.push(font_dir.join(file_name));
            }
        }
        if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
            let font_dir = PathBuf::from(local_app_data)
                .join("Microsoft")
                .join("Windows")
                .join("Fonts");
            for file_name in ["msyh.ttc", "Deng.ttf", "simsun.ttc", "NotoSansSC-VF.ttf"] {
                candidates.push(font_dir.join(file_name));
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        candidates.extend([
            PathBuf::from("/System/Library/Fonts/PingFang.ttc"),
            PathBuf::from("/System/Library/Fonts/Hiragino Sans GB.ttc"),
            PathBuf::from("/Library/Fonts/Arial Unicode.ttf"),
        ]);
    }

    #[cfg(target_os = "linux")]
    {
        candidates.extend([
            PathBuf::from("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc"),
            PathBuf::from("/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc"),
            PathBuf::from("/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc"),
            PathBuf::from("/usr/share/fonts/truetype/arphic/uming.ttc"),
        ]);
        if let Some(home) = std::env::var_os("HOME") {
            let home = PathBuf::from(home);
            candidates.extend([
                home.join(".local/share/fonts/NotoSansCJK-Regular.ttc"),
                home.join(".fonts/NotoSansCJK-Regular.ttc"),
            ]);
        }
    }

    candidates
}

fn has_supported_font_signature(bytes: &[u8]) -> bool {
    [b"\0\x01\0\0".as_slice(), b"OTTO", b"true", b"typ1", b"ttcf"]
        .iter()
        .any(|signature| bytes.starts_with(signature))
}

fn font_definitions_with_cjk_fallback(bytes: Vec<u8>) -> Option<egui::FontDefinitions> {
    if !has_supported_font_signature(&bytes) {
        return None;
    }

    let mut definitions = egui::FontDefinitions::default();
    definitions.font_data.insert(
        CJK_FONT_NAME.to_owned(),
        Arc::new(egui::FontData::from_owned(bytes)),
    );
    for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        definitions
            .families
            .entry(family)
            .or_default()
            .push(CJK_FONT_NAME.to_owned());
    }

    let valid = catch_unwind(AssertUnwindSafe(|| {
        let _fonts = egui::text::Fonts::new(1.0, 2048, definitions.clone());
    }))
    .is_ok();
    valid.then_some(definitions)
}

fn install_cjk_font_fallback(context: &egui::Context) -> Option<String> {
    for path in system_cjk_font_candidates() {
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let Some(definitions) = font_definitions_with_cjk_fallback(bytes) else {
            continue;
        };
        context.set_fonts(definitions);
        return None;
    }

    eprintln!(
        "OpenResponsor Desktop: no usable Chinese font was found; keeping built-in fonts. \
         Install Microsoft YaHei, DengXian, SimSun, or Noto Sans CJK for Chinese text."
    );
    Some(
        "Chinese font fallback unavailable; install Microsoft YaHei, DengXian, SimSun, or Noto Sans CJK."
            .to_string(),
    )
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
        Box::new(move |creation_context| {
            let font_warning = install_cjk_font_fallback(&creation_context.egui_ctx);
            let mut app = DesktopApp::new(cli);
            if let Some(font_warning) = font_warning {
                app.message = font_warning;
            }
            Ok(Box::new(app))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::{
        build_chat_request, build_connection_test_request, calculate_navigation_layout,
        default_server_binary, egui, encode_path, font_definitions_with_cjk_fallback,
        has_supported_font_signature, image_data_url, model_capabilities, model_connection,
        model_owner, model_protocol, normalize_scale_percent, protocol_badge, provider_brand,
        system_cjk_font_candidates, translate, validate_api_base_url, validate_host,
        validate_route_graph, DesktopSettings, IconGlyph, ImagePayload, Language, ModelTestingMode,
        NavAction, NavGroup, NavSubsection, PlaygroundProtocol, ANTHROPIC_LOGO, AWS_LOGO,
        AZURE_LOGO, BEDROCK_LOGO, DEEPSEEK_LOGO, GOOGLE_GEMINI_LOGO, GROQ_LOGO, MISTRAL_LOGO,
        NAV_COLLAPSED_WIDTH, NAV_MIN_MAIN_CONTENT_WIDTH, NAV_SEPARATOR_WIDTH, OLLAMA_LOGO,
        OPENAI_LOGO, OPENROUTER_LOGO, QWEN_LOGO, UI_SCALE_PRESETS, ZHIPU_LOGO,
    };
    use base64::{engine::general_purpose::STANDARD, Engine as _};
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

    #[test]
    fn chinese_is_the_default_and_translates_core_labels() {
        assert_eq!(Language::default(), Language::Chinese);
        assert_eq!(translate(Language::Chinese, "Overview"), "总览");
        assert_eq!(translate(Language::English, "Overview"), "Overview");
    }

    #[test]
    fn settings_defaults_are_non_sensitive_and_have_scale() {
        let settings = DesktopSettings::default();
        assert_eq!(settings.scale_percent, 100);
        assert_eq!(settings.sidebar_width, 244);
        assert!(settings.prefer_graphic_mode);
        assert_eq!(settings.nav_column_widths, [200, 190, 220]);
        assert_eq!(settings.nav_column_collapsed, [false, false, false]);
        assert_eq!(UI_SCALE_PRESETS, [80, 90, 100, 110, 125, 150]);
        assert!(!settings.allow_remote);
        let encoded = serde_json::to_string(&settings).expect("settings json");
        assert!(!encoded.contains("token"));
        assert!(!encoded.contains("secret"));
        assert!(!encoded.contains("api_key"));
    }

    #[test]
    fn three_level_navigation_has_real_actions_and_persists_width() {
        let settings = DesktopSettings {
            sidebar_width: 312,
            nav_column_widths: [240, 280, 320],
            ..DesktopSettings::default()
        };
        let encoded = serde_json::to_string(&settings).expect("settings json");
        let decoded =
            serde_json::from_str::<DesktopSettings>(&encoded).expect("settings deserialize");
        assert_eq!(decoded.sidebar_width, 312);
        assert_eq!(decoded.nav_column_widths, [240, 280, 320]);
        assert_eq!(decoded.nav_column_collapsed, [false, false, false]);
        assert_eq!(NavGroup::ALL.len(), 6);
        assert!(NavGroup::ALL
            .iter()
            .all(|group| !group.subsections().is_empty()));
        assert!(NavSubsection::Providers
            .actions()
            .contains(&NavAction::FilterProviders));
        assert!(NavSubsection::Models
            .actions()
            .contains(&NavAction::FilterModels));
    }

    #[test]
    fn desktop_editors_stay_inline_and_selection_labels_are_short() {
        let source = include_str!("main.rs");
        assert!(!source.contains(&format!("{}{}", "egui::", "Window")));
        assert!(!source.contains(&format!("{}{}", "Provider card ", "preview")));
        assert!(!source.contains(&format!("{}{}", "Create a provider ", "connection")));
        assert!(source.contains("draw_nav_group_column"));
        assert!(source.contains("draw_nav_subsection_column"));
        assert!(source.contains("draw_nav_action_column"));
    }

    #[test]
    fn navigation_layout_applies_widths_and_preserves_main_content() {
        let (wide, collapsed) =
            calculate_navigation_layout(1280.0, [200.0, 190.0, 220.0], [false; 3]);
        assert_eq!(collapsed, [false, false, false]);
        assert_eq!(wide, [200.0, 190.0, 220.0]);
        let total = wide.iter().sum::<f32>() + NAV_SEPARATOR_WIDTH * 2.0;
        assert!(1280.0 - total >= NAV_MIN_MAIN_CONTENT_WIDTH);

        let (narrow, narrow_collapsed) =
            calculate_navigation_layout(900.0, [200.0, 190.0, 220.0], [false; 3]);
        assert!(narrow_collapsed[2]);
        assert_eq!(narrow[2], NAV_COLLAPSED_WIDTH);
        assert!(
            900.0 - (narrow.iter().sum::<f32>() + NAV_SEPARATOR_WIDTH * 2.0)
                >= NAV_MIN_MAIN_CONTENT_WIDTH
        );
    }

    #[test]
    fn navigation_column_collapse_changes_applied_width() {
        let (expanded, _) = calculate_navigation_layout(1280.0, [200.0, 190.0, 220.0], [false; 3]);
        let (collapsed, state) =
            calculate_navigation_layout(1280.0, [200.0, 190.0, 220.0], [false, true, false]);
        assert_eq!(state, [false, true, false]);
        assert_eq!(expanded[1], 190.0);
        assert_eq!(collapsed[1], NAV_COLLAPSED_WIDTH);
        assert!(collapsed.iter().sum::<f32>() < expanded.iter().sum::<f32>());
    }

    #[test]
    fn interactive_icons_have_hover_descriptions() {
        assert!(super::icon_hint(IconGlyph::Gear).contains("preferences"));
        assert!(super::icon_hint(IconGlyph::Refresh).contains("Reload"));
        assert!(super::icon_hint(IconGlyph::Filter).contains("Filter"));
    }

    #[test]
    fn preferred_graphic_mode_round_trips_and_defaults_for_legacy_settings() {
        let settings = DesktopSettings {
            prefer_graphic_mode: false,
            ..DesktopSettings::default()
        };
        let encoded = serde_json::to_string(&settings).expect("settings json");
        let decoded =
            serde_json::from_str::<DesktopSettings>(&encoded).expect("settings deserialize");
        assert!(!decoded.prefer_graphic_mode);

        let legacy = serde_json::from_str::<DesktopSettings>(r#"{"language":"Chinese"}"#)
            .expect("legacy settings deserialize");
        assert!(legacy.prefer_graphic_mode);
    }

    #[test]
    fn provider_marks_and_protocols_recognize_local_brand_signals() {
        assert_eq!(
            provider_brand("custom", "openai_compatible", "https://api.deepseek.com/v1").wordmark,
            "DeepSeek"
        );
        assert_eq!(
            provider_brand("阿里云通义", "openai_compatible", "https://example.test").wordmark,
            "Qwen"
        );
        assert_eq!(
            protocol_badge("anthropic", "custom", "https://api.example.test").label,
            "Anthropic"
        );
    }

    #[test]
    fn model_hierarchy_uses_owner_connection_protocol_and_enabled_capabilities() {
        let model = json!({
            "owned_by": "research-team",
            "protocol": "gemini",
            "base_url": "https://api.example.test/v1",
            "capabilities": {"vision": true, "audio": false},
        });
        assert_eq!(model_owner(&model, "provider"), "research-team");
        assert_eq!(model_protocol(&model, "openai_compatible"), "gemini");
        assert_eq!(
            model_connection(&model, "https://fallback.example.test"),
            "https://api.example.test/v1"
        );
        assert_eq!(model_capabilities(&model), vec!["vision".to_string()]);
    }

    #[test]
    fn graphic_icon_wordmarks_and_shapes_are_local() {
        let icons = [
            IconGlyph::Collapse,
            IconGlyph::Expand,
            IconGlyph::Overview,
            IconGlyph::Provider,
            IconGlyph::Model,
            IconGlyph::Routing,
            IconGlyph::Key,
            IconGlyph::Testing,
            IconGlyph::Gear,
            IconGlyph::Language,
            IconGlyph::Add,
            IconGlyph::Refresh,
            IconGlyph::Edit,
            IconGlyph::Delete,
            IconGlyph::Test,
            IconGlyph::Sync,
            IconGlyph::Toggle,
            IconGlyph::Connection,
            IconGlyph::Protocol,
            IconGlyph::Load,
            IconGlyph::Send,
            IconGlyph::Image,
            IconGlyph::Clear,
            IconGlyph::Remove,
            IconGlyph::Audio,
        ];
        assert_eq!(
            provider_brand("OpenAI", "openai_compatible", "https://api.openai.com/v1").wordmark,
            "OpenAI"
        );
        assert!(icons.len() >= 25);
    }

    #[test]
    fn bundled_provider_logos_are_valid_svg() {
        let logos = [
            OPENAI_LOGO,
            ANTHROPIC_LOGO,
            GOOGLE_GEMINI_LOGO,
            AZURE_LOGO,
            AWS_LOGO,
            BEDROCK_LOGO,
            MISTRAL_LOGO,
            GROQ_LOGO,
            DEEPSEEK_LOGO,
            QWEN_LOGO,
            ZHIPU_LOGO,
            OLLAMA_LOGO,
            OPENROUTER_LOGO,
        ];
        for logo in logos {
            assert!(egui_extras::image::load_svg_bytes(logo).is_ok());
        }
    }

    #[test]
    fn scale_values_normalize_to_the_nearest_supported_preset() {
        assert_eq!(normalize_scale_percent(100), 100);
        assert_eq!(normalize_scale_percent(123), 125);
        assert_eq!(normalize_scale_percent(70), 80);
        assert_eq!(normalize_scale_percent(200), 150);
    }

    #[test]
    fn font_fallback_accepts_supported_font_data_without_panicking() {
        assert!(has_supported_font_signature(b"\0\x01\0\0rest"));
        assert!(has_supported_font_signature(b"ttcfrest"));
        assert!(!has_supported_font_signature(b"not a font"));
        assert!(font_definitions_with_cjk_fallback(b"not a font".to_vec()).is_none());
        assert!(!system_cjk_font_candidates().is_empty());
    }

    #[test]
    fn installed_cjk_font_fallback_covers_chinese_text_when_available() {
        for path in system_cjk_font_candidates() {
            let Ok(bytes) = std::fs::read(path) else {
                continue;
            };
            let Some(definitions) = font_definitions_with_cjk_fallback(bytes) else {
                continue;
            };
            let fonts = egui::text::Fonts::new(1.0, 2048, definitions);
            assert!(fonts.has_glyphs(&egui::FontId::proportional(14.0), "中文字体"));
            assert!(fonts.has_glyphs(&egui::FontId::monospace(14.0), "中文字体"));
            return;
        }
    }

    #[test]
    fn validates_api_base_urls_without_credentials_or_fragments() {
        assert_eq!(
            validate_api_base_url("http://127.0.0.1:8787/").expect("url"),
            "http://127.0.0.1:8787"
        );
        assert!(validate_api_base_url("https://example.test/api?token=x").is_err());
        assert!(validate_api_base_url("https://user@example.test").is_err());
        assert!(validate_api_base_url("gateway.example.test").is_err());
    }

    #[test]
    fn connection_tests_use_protocol_specific_one_token_limits() {
        let chat =
            build_connection_test_request(PlaygroundProtocol::Chat, "virtual-fast").expect("chat");
        assert_eq!(chat.path, "/v1/chat/completions");
        assert_eq!(chat.body["max_tokens"], 1);
        assert_eq!(chat.body["messages"][0]["content"], "Reply with OK.");

        let responses =
            build_connection_test_request(PlaygroundProtocol::Responses, "virtual-fast")
                .expect("responses");
        assert_eq!(responses.path, "/v1/responses");
        assert_eq!(responses.body["max_output_tokens"], 1);
        assert_eq!(responses.body["input"], "Reply with OK.");
    }

    #[test]
    fn image_chat_builds_data_urls_and_enforces_image_limits() {
        let png = b"\x89PNG\r\n\x1a\nmodel-testing";
        let image = ImagePayload {
            mime_type: "image/png",
            bytes: png.to_vec(),
        };
        let data_url = image_data_url(&image).expect("data URL");
        assert!(data_url.starts_with("data:image/png;base64,"));
        assert_eq!(
            STANDARD
                .decode(data_url.trim_start_matches("data:image/png;base64,"))
                .expect("base64"),
            png
        );

        let request = build_chat_request(
            PlaygroundProtocol::Chat,
            "vision-model",
            "",
            "Describe this image.",
            std::slice::from_ref(&image),
        )
        .expect("image request");
        assert_eq!(
            request.body["messages"][0]["content"][1]["type"],
            "image_url"
        );
        assert!(
            request.body["messages"][0]["content"][1]["image_url"]["url"]
                .as_str()
                .is_some_and(|url| url.starts_with("data:image/png;base64,"))
        );

        let responses_request = build_chat_request(
            PlaygroundProtocol::Responses,
            "vision-model",
            "Keep it short.",
            "Describe this image.",
            std::slice::from_ref(&image),
        )
        .expect("Responses image request");
        assert_eq!(responses_request.path, "/v1/responses");
        assert_eq!(
            responses_request.body["input"][0]["content"][1]["type"],
            "input_image"
        );
        assert_eq!(responses_request.body["instructions"], "Keep it short.");

        let oversized = ImagePayload {
            mime_type: "image/png",
            bytes: vec![0; super::MODEL_TEST_IMAGE_BYTES_LIMIT + 1],
        };
        assert!(image_data_url(&oversized).is_err());
    }

    #[test]
    fn serialized_model_testing_requests_are_bounded() {
        let body = json!({"prompt": "x".repeat(super::MODEL_TEST_REQUEST_BYTES_LIMIT)});
        let error = super::validate_request_size(&body).expect_err("oversized request");
        assert!(error.to_string().contains("desktop limit"));
    }

    #[test]
    fn model_testing_mode_defaults_to_chat() {
        assert_eq!(ModelTestingMode::default(), ModelTestingMode::Chat);
    }
}
