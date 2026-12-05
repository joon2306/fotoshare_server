#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

//! Fotoshare Server desktop app: the booth album server with a staff window for pairing and recorder status.

mod app;
mod config;
mod db;
mod http;
mod media;
mod network;
mod pages;
mod problem;
mod qr;
mod recorder;
#[cfg(windows)]
mod startup;
mod staff;
mod store;
mod util;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use serde_json::{json, Value};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Manager, State, WindowEvent};

use app::Shared;

type SharedState = Arc<Shared>;

/// Everything the staff window shows, gathered in one call.
#[tauri::command]
async fn dashboard(state: State<'_, SharedState>) -> Result<Value, String> {
    let shared = state.inner().clone();
    let snapshot = tauri::async_runtime::spawn_blocking(move || build_dashboard(&shared))
        .await
        .map_err(|error| error.to_string())?;
    Ok(snapshot)
}

fn build_dashboard(shared: &Shared) -> Value {
    let store = &shared.store;
    let ready = store.is_ready();
    let storage_message = shared.storage_message.lock().unwrap_or_else(|p| p.into_inner()).clone();
    let error = shared.error.lock().unwrap_or_else(|p| p.into_inner()).clone();
    let mut warnings = shared.media_warnings.lock().unwrap_or_else(|p| p.into_inner()).clone();
    let network_warnings = shared.network_warnings.lock().unwrap_or_else(|p| p.into_inner());
    warnings.extend(network_warnings.other.iter().cloned());
    warnings.extend(shared.log_warning.iter().cloned());
    let network_warning = network_warnings.profile.clone();
    drop(network_warnings);

    // Same details the Python server put in the pairing QR code.
    let (address, qr_svg) = match network::local_ip(&shared.host) {
        Some(ip) => {
            let base = format!("http://{ip}:{}", shared.port);
            let qr_svg = store
                .pairing_secrets()
                .ok()
                .and_then(|(token, server_id)| {
                    let details = json!({"address": base, "pairingToken": token, "serverId": server_id});
                    qr::svg(&details.to_string()).ok()
                });
            (Some(base), qr_svg)
        }
        None => (None, None),
    };

    let overview = if ready {
        staff::overview(store, chrono::Utc::now()).unwrap_or_else(|error| {
            warnings.push(format!("Could not read the event and device information. {error}"));
            Value::Null
        })
    } else {
        Value::Null
    };

    #[cfg(windows)]
    let start_with_windows = startup::enabled().ok();
    #[cfg(not(windows))]
    let start_with_windows: Option<bool> = None;
    json!({
        "startWithWindows": start_with_windows,
        "version": config::VERSION,
        "port": shared.port,
        "albumPath": store.paths.album.to_string_lossy(),
        "freeBytes": store.free_bytes(),
        "ready": ready,
        "storageMessage": storage_message,
        "error": error,
        "warnings": warnings,
        "networkWarning": network_warning,
        "address": address,
        "qrSvg": qr_svg,
        "overview": overview,
        "logPath": shared.log_dir.as_deref().map(|path| path.to_string_lossy()),
        "generatedAt": chrono::Utc::now().to_rfc3339(),
    })
}

#[tauri::command]
async fn event_videos(state: State<'_, SharedState>, folder: String, offset: u32) -> Result<Value, String> {
    let shared = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        staff::event_videos(&shared.store, &folder, offset).map_err(|error| error.to_string())
    }).await.map_err(|error| error.to_string())?
}

#[tauri::command]
async fn event_thumbnail(state: State<'_, SharedState>, id: String) -> Result<Option<String>, String> {
    use base64::Engine;
    let shared = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let Ok(video) = shared.store.video(&id) else { return None };
        let path = video.thumbnail?;
        let jpeg = std::fs::read(path).ok()?;
        Some(format!("data:image/jpeg;base64,{}", base64::engine::general_purpose::STANDARD.encode(jpeg)))
    }).await.map_err(|error| error.to_string())
}

#[tauri::command]
fn open_log_folder(state: State<'_, SharedState>) -> Result<(), String> {
    let folder = state.log_dir.as_deref().ok_or("The log folder is unavailable.")?;
    if !folder.is_dir() {
        return Err(format!("The log folder does not exist at {}", folder.display()));
    }
    std::process::Command::new("explorer.exe").arg(folder).spawn()
        .map(|_| ()).map_err(|error| error.to_string())
}

#[tauri::command]
async fn renew_pairing(state: State<'_, SharedState>) -> Result<(), String> {
    let shared = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || shared.store.renew_pairing().map(|_| ()).map_err(|p| p.to_string()))
        .await
        .map_err(|error| error.to_string())?
}

#[tauri::command]
async fn remove_device(state: State<'_, SharedState>, device: String) -> Result<(), String> {
    let shared = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || shared.store.remove_device(&device).map_err(|p| p.to_string()))
        .await
        .map_err(|error| error.to_string())?
}

#[tauri::command]
fn set_start_with_windows(enabled: bool) -> Result<(), String> {
    #[cfg(windows)]
    return startup::set_enabled(enabled).map_err(|error| error.to_string());
    #[cfg(not(windows))]
    {
        let _ = enabled;
        Err("Windows sign-in settings are unavailable.".to_string())
    }
}

fn show_staff_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

fn setup_tray(app: &tauri::App) -> tauri::Result<()> {
    let open = MenuItem::with_id(app, "open", "Open Fotoshare Server", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit Fotoshare Server", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open, &quit])?;
    let mut tray = TrayIconBuilder::with_id("server")
        .tooltip("Fotoshare Server")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "open" => show_staff_window(app),
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if matches!(event, TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. }) {
                show_staff_window(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.build(app)?;
    Ok(())
}

fn main() {
    let builder = tauri::Builder::default();
    #[cfg(windows)]
    let builder = builder.plugin(tauri_plugin_single_instance::init(|app, args, _| {
        if !args.iter().skip(1).any(|arg| arg == "--background") {
            show_staff_window(app);
        }
    }));

    builder
        .setup(|app| {
            use tauri_plugin_log::{RotationStrategy, Target, TargetKind};
            let file_name = Some("fotoshare-server".to_string());
            let override_dir = std::env::var_os("FOTOSHARE_LOG_DIR").filter(|path| !path.is_empty());
            let log_dir = match &override_dir {
                Some(path) => std::path::absolute(path).ok(),
                None => app.path().app_log_dir().ok(),
            };
            let target = match override_dir {
                Some(path) => TargetKind::Folder { path: log_dir.clone().unwrap_or_else(|| path.into()), file_name },
                None => TargetKind::LogDir { file_name },
            };
            let logger = tauri_plugin_log::Builder::new()
                .targets([Target::new(target), Target::new(TargetKind::Stdout)])
                .filter(|metadata| metadata.target().starts_with("fotoshare_desktop"))
                .level(log::LevelFilter::Info)
                .max_file_size(2 * 1024 * 1024)
                .rotation_strategy(RotationStrategy::KeepSome(3))
                .build();
            let log_warning = app.handle().plugin(logger).err()
                .map(|error| format!("Could not open the Fotoshare diagnostic log. {error}"));
            setup_tray(app)?;
            let shared = app::spawn(config::Config::from_env(), log_warning, log_dir);
            app.manage(shared);
            if !std::env::args_os().any(|arg| arg == "--background") {
                show_staff_window(app.handle());
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            if window.label() == "main" {
                if let WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .invoke_handler(tauri::generate_handler![dashboard, event_videos, event_thumbnail, open_log_folder, renew_pairing, remove_device, set_start_with_windows])
        .run(tauri::generate_context!())
        .expect("error while running Fotoshare Server");
}
