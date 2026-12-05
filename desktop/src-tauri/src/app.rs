//! Starts the HTTP server and the background jobs (storage setup, metadata, maintenance, recorders, DNS-SD).

use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::config::{Config, STORAGE_RETRY_SECONDS, VERSION};
use crate::{http, media};
use crate::network::{self, Advertiser};
use crate::recorder;
use crate::store::{MetadataQueue, Store};
use crate::util::token_urlsafe;

pub struct Shared {
    pub store: Arc<Store>,
    pub host: String,
    pub port: u16,
    pub nonce: String,
    pub media_warnings: Mutex<Vec<String>>,
    pub network_warnings: Mutex<network::NetworkWarnings>,
    pub log_warning: Option<String>,
    pub log_dir: Option<std::path::PathBuf>,
    /// Fatal problem, such as the port already being in use.
    pub error: Mutex<Option<String>>,
    /// Why the album is not ready yet, if it is not.
    pub storage_message: Mutex<Option<String>>,
}

/// Spawns the HTTP server and background jobs. Returns immediately; problems are reported through `Shared`.
pub fn spawn(config: Config, log_warning: Option<String>, log_dir: Option<std::path::PathBuf>) -> Arc<Shared> {
    let store = Arc::new(Store::new(config.paths.clone()));
    let shared = Arc::new(Shared {
        store,
        host: config.host.clone(),
        port: config.port,
        nonce: token_urlsafe(32),
        media_warnings: Mutex::new(Vec::new()),
        network_warnings: Mutex::new(network::NetworkWarnings::default()),
        log_warning,
        log_dir,
        error: Mutex::new(None),
        storage_message: Mutex::new(Some("Starting".to_string())),
    });

    // Refresh independent warnings off the runtime so staff can resolve them in place.
    let checks_shared = shared.clone();
    std::thread::spawn(move || {
        network::monitor(&checks_shared.host, checks_shared.port, |report| {
            let mut previous = checks_shared.network_warnings.lock().unwrap_or_else(|p| p.into_inner());
            if *previous != report {
                for warning in report.profile.iter().chain(&report.other) {
                    if !previous.profile.iter().chain(&previous.other).any(|old| old == warning) {
                        log::warn!("{warning}");
                    }
                }
                *previous = report;
            }
        });
    });

    let checks_shared = shared.clone();
    tauri::async_runtime::spawn(async move {
        loop {
            let warnings = match tokio::task::spawn_blocking(media::availability_warnings).await {
                Ok(warnings) => warnings,
                Err(error) => vec![format!("Could not check FFmpeg availability. {error}")],
            };
            let interval = Duration::from_secs(if warnings.is_empty() { 600 } else { 60 });
            {
                let mut previous = checks_shared.media_warnings.lock().unwrap_or_else(|p| p.into_inner());
                if *previous != warnings {
                    if warnings.is_empty() {
                        log::info!("FFmpeg and ffprobe are available again.");
                    }
                    for warning in &warnings {
                        log::warn!("{warning}");
                    }
                    *previous = warnings;
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(interval) => {},
                _ = checks_shared.store.media_recheck.notified() => {},
            }
        }
    });

    let serve_shared = shared.clone();
    let bind_address = format!("{}:{}", config.host, config.port);
    tauri::async_runtime::spawn(async move {
        let listener = match bind_listener(&bind_address).await {
            Ok(listener) => listener,
            Err(error) => {
                let message = format!("Cannot listen on {bind_address}. Check that the port is free. {error}");
                log::error!("{message}");
                *serve_shared.error.lock().unwrap_or_else(|p| p.into_inner()) = Some(message);
                return;
            }
        };
        log::info!("Fotoshare {VERSION} listening on {bind_address} (album: {})", serve_shared.store.paths.album.display());

        let app = http::router(serve_shared.clone()).into_make_service_with_connect_info::<SocketAddr>();
        spawn_background(serve_shared.clone());
        if let Err(error) = axum::serve(listener, app).await {
            log::error!("Server stopped: {error}");
            *serve_shared.error.lock().unwrap_or_else(|p| p.into_inner()) = Some(format!("Server stopped: {error}"));
        }
    });
    shared
}

#[cfg(windows)]
async fn bind_listener(address: &str) -> io::Result<tokio::net::TcpListener> {
    use std::os::windows::io::AsRawSocket;
    use tokio::net::TcpSocket;
    use windows_sys::Win32::Networking::WinSock::{
        SO_EXCLUSIVEADDRUSE, SOCKET_ERROR, SOL_SOCKET, WSAGetLastError, setsockopt,
    };

    let mut last_error = io::Error::new(io::ErrorKind::AddrNotAvailable, "no bind address");
    for address in tokio::net::lookup_host(address).await? {
        let listener = (|| {
            let socket = if address.is_ipv4() { TcpSocket::new_v4()? } else { TcpSocket::new_v6()? };
            let enabled = 1_i32;
            // The socket and option value are valid for the duration of setsockopt.
            unsafe {
                if setsockopt(socket.as_raw_socket() as usize, SOL_SOCKET, SO_EXCLUSIVEADDRUSE,
                    (&enabled as *const i32).cast(), size_of::<i32>() as i32) == SOCKET_ERROR
                {
                    return Err(io::Error::from_raw_os_error(WSAGetLastError()));
                }
            }
            socket.bind(address)?;
            socket.listen(1024)
        })();
        match listener {
            Ok(listener) => return Ok(listener),
            Err(error) => last_error = error,
        }
    }
    Err(last_error)
}

#[cfg(not(windows))]
async fn bind_listener(address: &str) -> io::Result<tokio::net::TcpListener> {
    tokio::net::TcpListener::bind(address).await
}

/// Storage setup retries until the album is available, then the periodic jobs start.
fn spawn_background(shared: Arc<Shared>) {
    std::thread::spawn(move || {
        let mut last_message: Option<String> = None;
        loop {
            match shared.store.initialise() {
                Ok(()) => break,
                Err(message) => {
                    if last_message.as_deref() != Some(message.as_str()) {
                        log::warn!("{message}");
                        last_message = Some(message.clone());
                    }
                    *shared.storage_message.lock().unwrap_or_else(|p| p.into_inner()) = Some(message);
                    std::thread::sleep(Duration::from_secs(STORAGE_RETRY_SECONDS));
                }
            }
        }
        *shared.storage_message.lock().unwrap_or_else(|p| p.into_inner()) = None;
        log::info!("Pair a device from the Fotoshare Server window, or at http://127.0.0.1:{}/pair", shared.port);

        // Metadata: one video per second, so a large album never blocks the server.
        let metadata = shared.clone();
        std::thread::spawn(move || {
            let mut queue = MetadataQueue::default();
            loop {
                metadata.store.enrich_one_video(&mut queue);
                std::thread::sleep(Duration::from_secs(1));
            }
        });

        // Upload cleanup and album reconciliation.
        let maintenance = shared.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(15));
            maintenance.store.cleanup_uploads();
            maintenance.store.reconcile_album();
        });

        // Recorder status: re-evaluate every 30 seconds, and on each heartbeat.
        let recorders = shared.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(30));
            if let Err(problem) = recorder::evaluate(&recorders.store, None) {
                log::warn!("Recorder status: {problem}");
            }
        });

        // DNS-SD on the booth address, re-advertised when that address changes.
        let advertise = shared;
        std::thread::spawn(move || {
            let mut advertiser = Advertiser::new();
            let server_id = advertise.store.pairing_secrets().map(|(_, id)| id).unwrap_or_default();
            loop {
                let address = network::local_ip(&advertise.host);
                if let Err(message) = advertiser.update(address, advertise.port, &server_id) {
                    log::warn!("{message}");
                }
                std::thread::sleep(Duration::from_secs(5));
            }
        });
    });
}
