//! Locations and settings. Environment variables match the Python server.

use std::path::{Path, PathBuf};

pub const VERSION: &str = "0.4.0";
pub const SAFETY_BYTES: u64 = 1024 * 1024 * 1024;
pub const STORAGE_RETRY_SECONDS: u64 = 5;

#[derive(Debug, Clone)]
pub struct Paths {
    pub root: PathBuf,
    pub album: PathBuf,
    pub trash: PathBuf,
    pub tmp: PathBuf,
    pub thumbs: PathBuf,
    pub rejected: PathBuf,
    pub db: PathBuf,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub host: String,
    pub port: u16,
    pub paths: Paths,
}

/// Windows paths in the existing database use backslashes, so normalise separators the way Python's `resolve()` does.
fn normalise(path: &Path) -> PathBuf {
    let text = path.to_string_lossy().to_string();
    if cfg!(windows) {
        PathBuf::from(text.replace('/', "\\"))
    } else {
        path.to_path_buf()
    }
}

impl Paths {
    pub fn new(root: &Path) -> Self {
        let root = normalise(root);
        Paths {
            album: root.join("album"),
            trash: root.join("trash"),
            tmp: root.join(".uploads"),
            thumbs: root.join(".thumbnails"),
            rejected: root.join("rejected"),
            db: root.join("fotoshare.sqlite3"),
            root,
        }
    }
}

impl Config {
    pub fn from_env() -> Config {
        let root = std::env::var("FOTOSHARE_ROOT").unwrap_or_else(|_| "D:/360booth".to_string());
        let port = std::env::var("FOTOSHARE_PORT")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(8080);
        Config {
            host: std::env::var("FOTOSHARE_HOST").unwrap_or_else(|_| "0.0.0.0".to_string()),
            port,
            paths: Paths::new(Path::new(&root)),
        }
    }
}
