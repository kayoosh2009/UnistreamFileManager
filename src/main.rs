#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use reqwest::{Body, Client};
use rfd::AsyncFileDialog;
use serde::{Deserialize, Serialize};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::sync::Arc;
use tokio::fs::File;
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;
use tokio_util::io::ReaderStream;

slint::include_modules!();

#[derive(Serialize)]
struct LoginRequest {
    team: String,
    password: String,
}

#[derive(Deserialize)]
struct LoginResponse {
    token: String,
}

#[derive(Deserialize)]
struct ApiFile {
    name: String,
    size: u64,
}

struct AppState {
    client: Client,
    base_url: Mutex<String>,
    token: Mutex<String>,
}

fn normalize_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        format!("http://{}", trimmed)
    }
}

fn encode_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for b in name.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{} B", bytes)
    }
}

fn set_status(weak: &slint::Weak<AppWindow>, msg: impl Into<String>, error: bool) {
    let msg = msg.into();
    let weak = weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_status_text(msg.into());
            ui.set_status_error(error);
        }
    });
}

fn set_busy(weak: &slint::Weak<AppWindow>, busy: bool) {
    let weak = weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_busy(busy);
        }
    });
}

async fn load_files(client: &Client, base: &str, token: &str) -> Result<Vec<ApiFile>, String> {
    let resp = client
        .get(format!("{}/api/files", base))
        .header("X-Auth-Token", token)
        .send()
        .await
        .map_err(|e| format!("Network error: {}", e))?;

    if !resp.status().is_success() {
        return Err(format!("Server error: {}", resp.status()));
    }

    resp.json::<Vec<ApiFile>>()
        .await
        .map_err(|e| format!("Parse error: {}", e))
}

fn apply_files(weak: &slint::Weak<AppWindow>, list: Vec<ApiFile>, status: String) {
    let weak = weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            let items: Vec<FileItem> = list
                .into_iter()
                .map(|f| FileItem {
                    name: f.name.into(),
                    size: format_size(f.size).into(),
                })
                .collect();
            ui.set_files(ModelRc::new(VecModel::from(items)));
            ui.set_status_text(status.into());
            ui.set_status_error(false);
            ui.set_busy(false);
        }
    });
}

fn main() -> Result<(), slint::PlatformError> {
    let rt = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
    let state = Arc::new(AppState {
        client: Client::new(),
        base_url: Mutex::new(String::new()),
        token: Mutex::new(String::new()),
    });

    let ui = AppWindow::new()?;

    // Подгружаем список команд с сервера
    {
        let rt = rt.clone();
        let state = state.clone();
        let weak = ui.as_weak();
        ui.on_fetch_teams(move |raw_url| {
            let base = normalize_url(&raw_url);
            let state = state.clone();
            let weak = weak.clone();
            set_busy(&weak, true);
            set_status(&weak, "Loading teams...", false);

            rt.spawn(async move {
                let res = state
                    .client
                    .get(format!("{}/api/teams", base))
                    .send()
                    .await;

                match res {
                    Ok(resp) if resp.status().is_success() => {
                        match resp.json::<Vec<String>>().await {
                            Ok(teams) => {
                                let w = weak.clone();
                                let _ = slint::invoke_from_event_loop(move || {
                                    if let Some(ui) = w.upgrade() {
                                        let count = teams.len();
                                        let first = teams.first().cloned().unwrap_or_default();
                                        let model: Vec<SharedString> =
                                            teams.into_iter().map(SharedString::from).collect();
                                        ui.set_teams(ModelRc::new(VecModel::from(model)));
                                        ui.set_selected_team(first.into());
                                        ui.set_status_text(format!("Teams: {}", count).into());
                                        ui.set_status_error(false);
                                        ui.set_busy(false);
                                    }
                                });
                            }
                            Err(e) => {
                                set_status(&weak, format!("Bad response: {}", e), true);
                                set_busy(&weak, false);
                            }
                        }
                    }
                    Ok(resp) => {
                        set_status(&weak, format!("HTTP {}", resp.status()), true);
                        set_busy(&weak, false);
                    }
                    Err(e) => {
                        set_status(&weak, format!("Offline: {}", e), true);
                        set_busy(&weak, false);
                    }
                }
            });
        });
    }

    // Авторизация команды
    {
        let rt = rt.clone();
        let state = state.clone();
        let weak = ui.as_weak();
        ui.on_login(move |raw_url, team, password| {
            if team.trim().is_empty() {