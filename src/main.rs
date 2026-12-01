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
                set_status(&weak, "Select a team first", true);
                return;
            }
            let base = normalize_url(&raw_url);
            let team = team.to_string();
            let password = password.to_string();
            let state = state.clone();
            let weak = weak.clone();
            set_busy(&weak, true);
            set_status(&weak, "Signing in...", false);

            rt.spawn(async move {
                let res = state
                    .client
                    .post(format!("{}/api/login", base))
                    .json(&LoginRequest { team, password })
                    .send()
                    .await;

                match res {
                    Ok(resp) if resp.status().is_success() => {
                        match resp.json::<LoginResponse>().await {
                            Ok(data) => {
                                *state.base_url.lock().await = base.clone();
                                *state.token.lock().await = data.token.clone();

                                match load_files(&state.client, &base, &data.token).await {
                                    Ok(files) => {
                                        let count = files.len();
                                        let w = weak.clone();
                                        let _ = slint::invoke_from_event_loop(move || {
                                            if let Some(ui) = w.upgrade() {
                                                ui.set_password("".into());
                                                ui.set_logged_in(true);
                                            }
                                        });
                                        apply_files(&weak, files, format!("Files: {}", count));
                                    }
                                    Err(e) => {
                                        set_status(&weak, e, true);
                                        set_busy(&weak, false);
                                    }
                                }
                            }
                            Err(e) => {
                                set_status(&weak, format!("Auth parse error: {}", e), true);
                                set_busy(&weak, false);
                            }
                        }
                    }
                    Ok(_) => {
                        set_status(&weak, "Wrong team or password", true);
                        set_busy(&weak, false);
                    }
                    Err(e) => {
                        set_status(&weak, format!("Connection failed: {}", e), true);
                        set_busy(&weak, false);
                    }
                }
            });
        });
    }

    // Выход
    {
        let rt = rt.clone();
        let state = state.clone();
        let weak = ui.as_weak();
        ui.on_logout(move || {
            let state = state.clone();
            rt.spawn(async move {
                state.token.lock().await.clear();
            });
            if let Some(ui) = weak.upgrade() {
                ui.set_files(ModelRc::new(VecModel::from(Vec::<FileItem>::new())));
                ui.set_logged_in(false);
                ui.set_status_text("Signed out".into());
                ui.set_status_error(false);
            }
        });
    }

    // Обновить список
    {
        let rt = rt.clone();
        let state = state.clone();
        let weak = ui.as_weak();
        ui.on_refresh_files(move || {
            let state = state.clone();
            let weak = weak.clone();
            set_busy(&weak, true);
            set_status(&weak, "Syncing...", false);

            rt.spawn(async move {
                let base = state.base_url.lock().await.clone();
                let token = state.token.lock().await.clone();
                match load_files(&state.client, &base, &token).await {
                    Ok(files) => {
                        let count = files.len();
                        apply_files(&weak, files, format!("Files: {}", count));
                    }
                    Err(e) => {
                        set_status(&weak, e, true);
                        set_busy(&weak, false);
                    }
                }
            });
        });
    }

    // Загрузка файла на сервер
    {
        let rt = rt.clone();
        let state = state.clone();
        let weak = ui.as_weak();
        ui.on_upload_file(move || {
            let state = state.clone();
            let weak = weak.clone();

            rt.spawn(async move {
                let Some(picked) = AsyncFileDialog::new().pick_file().await else {
                    return;
                };
                let path = picked.path().to_path_buf();
                let Some(name) = path.file_name().and_then(|n| n.to_str()).map(String::from)
                else {
                    set_status(&weak, "Invalid file name", true);
                    return;
                };

                set_busy(&weak, true);
                set_status(&weak, format!("Uploading {}...", name), false);

                let file = match File::open(&path).await {
                    Ok(f) => f,
                    Err(e) => {
                        set_status(&weak, format!("Read error: {}", e), true);
                        set_busy(&weak, false);
                        return;
                    }
                };

                let base = state.base_url.lock().await.clone();
                let token = state.token.lock().await.clone();
                let stream = ReaderStream::new(file);
                let body = Body::wrap_stream(stream);

                let resp = state
                    .client
                    .post(format!("{}/api/files/{}", base, encode_name(&name)))
                    .header("X-Auth-Token", &token)
                    .body(body)
                    .send()
                    .await;

                match resp {
                    Ok(r) if r.status().is_success() => {
                        match load_files(&state.client, &base, &token).await {
                            Ok(files) => apply_files(&weak, files, format!("Uploaded {}", name)),
                            Err(e) => {
                                set_status(&weak, e, true);
                                set_busy(&weak, false);
                            }
                        }
                    }
                    Ok(r) => {
                        set_status(&weak, format!("Upload failed: {}", r.status()), true);
                        set_busy(&weak, false);
                    }
                    Err(e) => {
                        set_status(&weak, format!("Upload error: {}", e), true);
                        set_busy(&weak, false);
                    }
                }
            });
        });
    }

    // Скачивание файла с сервера
    {
        let rt = rt.clone();
        let state = state.clone();
        let weak = ui.as_weak();
        ui.on_download_file(move |name| {
            let name = name.to_string();
            let state = state.clone();
            let weak = weak.clone();

            rt.spawn(async move {
                let Some(dest) = AsyncFileDialog::new().set_file_name(&name).save_file().await
                else {
                    return;
                };
                let path = dest.path().to_path_buf();

                set_busy(&weak, true);
                set_status(&weak, format!("Downloading {}...", name), false);

                let base = state.base_url.lock().await.clone();
                let token = state.token.lock().await.clone();

                let resp = state
                    .client
                    .get(format!("{}/api/files/{}", base, encode_name(&name)))
                    .header("X-Auth-Token", &token)
                    .send()
                    .await;

                match resp {
                    Ok(mut r) if r.status().is_success() => {
                        let mut file = match File::create(&path).await {
                            Ok(f) => f,
                            Err(e) => {
                                set_status(&weak, format!("Save error: {}", e), true);
                                set_busy(&weak, false);
                                return;
                            }
                        };

                        loop {
                            match r.chunk().await {
                                Ok(Some(chunk)) => {
                                    if let Err(e) = file.write_all(&chunk).await {
                                        set_status(&weak, format!("Write error: {}", e), true);
                                        set_busy(&weak, false);
                                        return;
                                    }
                                }
                                Ok(None) => break,
                                Err(e) => {
                                    set_status(&weak, format!("Stream error: {}", e), true);
                                    set_busy(&weak, false);
                                    return;
                                }
                            }
                        }

                        set_status(&weak, format!("Saved {}", name), false);
                        set_busy(&weak, false);
                    }
                    Ok(r) => {
                        set_status(&weak, format!("Download failed: {}", r.status()), true);
                        set_busy(&weak, false);
                    }
                    Err(e) => {
                        set_status(&weak, format!("Download error: {}", e), true);
                        set_busy(&weak, false);
                    }
                }
            });
        });
    }

    // Удаление файла на сервере
    {
        let rt = rt.clone();
        let state = state.clone();
        let weak = ui.as_weak();
        ui.on_delete_file(move |name| {
            let name = name.to_string();
            let state = state.clone();
            let weak = weak.clone();
            set_busy(&weak, true);
            set_status(&weak, format!("Deleting {}...", name), false);

            rt.spawn(async move {
                let base = state.base_url.lock().await.clone();
                let token = state.token.lock().await.clone();

                let resp = state
                    .client
                    .delete(format!("{}/api/files/{}", base, encode_name(&name)))
                    .header("X-Auth-Token", &token)
                    .send()
                    .await;

                match resp {
                    Ok(r) if r.status().is_success() => {
                        match load_files(&state.client, &base, &token).await {
                            Ok(files) => apply_files(&weak, files, format!("Deleted {}", name)),
                            Err(e) => {
                                set_status(&weak, e, true);
                                set_busy(&weak, false);
                            }
                        }
                    }
                    Ok(r) => {
                        set_status(&weak, format!("Delete failed: {}", r.status()), true);
                        set_busy(&weak, false);
                    }
                    Err(e) => {
                        set_status(&weak, format!("Delete error: {}", e), true);
                        set_busy(&weak, false);
                    }
                }
            });
        });
    }

    ui.run()
}