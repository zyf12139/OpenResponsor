use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use clap::Parser;
use eframe::egui;
use serde_json::Value;

#[derive(Debug, Clone, Parser)]
#[command(
    name = "openresponsor-desktop",
    version = openresponsor_core::VERSION,
    about = "Desktop control window for a local OpenResponsor gateway"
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
    message: String,
}

#[derive(Debug, Clone)]
struct ServiceSnapshot {
    health: String,
    admin_status: String,
    details: String,
    health_ok: bool,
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
            message: "Enter a data directory and connect to a gateway.".to_string(),
        }
    }

    fn service_url(&self) -> Result<String> {
        let host = validate_host(&self.host)?;
        let port = self
            .port
            .trim()
            .parse::<u16>()
            .map_err(|_| anyhow!("port must be a number between 1 and 65535"))?;
        let host = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]")
        } else {
            host.to_string()
        };
        Ok(format!("http://{host}:{port}"))
    }

    fn listen_address(&self) -> Result<String> {
        let host = validate_host(&self.host)?;
        let port = self
            .port
            .trim()
            .parse::<u16>()
            .map_err(|_| anyhow!("port must be a number between 1 and 65535"))?;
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

    fn poll_child(&mut self) {
        let Some(child) = self.child.as_mut() else {
            return;
        };
        match child.try_wait() {
            Ok(Some(status)) => {
                self.child = None;
                self.message = format!("Local server exited with {status}.");
            }
            Ok(None) => {}
            Err(error) => {
                self.child = None;
                self.message = format!("Could not inspect the local server: {error}");
            }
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
            Ok(()) => self.message = format!("Opened {url} in the default browser."),
            Err(error) => self.message = error.to_string(),
        }
    }
}

impl eframe::App for DesktopApp {
    fn update(&mut self, context: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_status();
        self.poll_child();
        context.request_repaint_after(Duration::from_millis(200));

        egui::CentralPanel::default().show(context, |ui| {
            ui.heading("OpenResponsor Desktop");
            ui.label("Connect to a gateway or manage a local server process.");
            ui.separator();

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

            ui.small("The admin token is kept in this process only and is never written to logs or disk.");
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
                let refresh = ui
                    .add_enabled(!self.busy, egui::Button::new("Refresh health/status"))
                    .clicked();
                if refresh {
                    self.refresh_status();
                }
            });

            ui.separator();
            ui.horizontal(|ui| {
                if ui.button("Open management UI").clicked() {
                    self.open_url("/");
                }
                if ui.button("Open Playground").clicked() {
                    self.open_url("/#playground");
                }
            });

            if let Some(snapshot) = &self.snapshot {
                ui.separator();
                ui.heading("Service status");
                ui.colored_label(
                    if snapshot.health_ok {
                        egui::Color32::GREEN
                    } else {
                        egui::Color32::RED
                    },
                    format!("Health: {}", snapshot.health),
                );
                ui.label(format!("Admin status: {}", snapshot.admin_status));
            }
            ui.separator();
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
            .with_inner_size([760.0, 560.0])
            .with_min_inner_size([620.0, 420.0]),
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
    use super::{default_server_binary, validate_host};

    #[test]
    fn validates_local_and_ipv6_hosts() {
        assert_eq!(validate_host("127.0.0.1").expect("host"), "127.0.0.1");
        assert_eq!(validate_host("[::1]").expect("host"), "[::1]");
        assert!(validate_host("http://127.0.0.1").is_err());
        assert!(validate_host("127.0.0.1/path").is_err());
    }

    #[test]
    fn server_binary_has_expected_name() {
        assert!(default_server_binary()
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("openresponsor")));
    }
}
