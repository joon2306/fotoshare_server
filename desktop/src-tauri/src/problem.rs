//! Errors that map to the same HTTP status and JSON body as the Python server.

use serde_json::{json, Value};

#[derive(Debug, Clone)]
pub struct Problem {
    pub status: u16,
    pub data: Value,
}

impl Problem {
    pub fn new(status: u16, reason: &str) -> Self {
        Problem { status, data: json!({ "error": reason }) }
    }

    pub fn with(mut self, key: &str, value: Value) -> Self {
        if let Value::Object(map) = &mut self.data {
            map.insert(key.to_string(), value);
        }
        self
    }

    pub fn internal() -> Self {
        Problem::new(500, "internal_error")
    }
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.status, self.data)
    }
}

/// `ENOSPC` on Unix, `ERROR_DISK_FULL` on Windows.
fn is_disk_full(error: &std::io::Error) -> bool {
    matches!(error.raw_os_error(), Some(28) | Some(112))
}

impl From<std::io::Error> for Problem {
    fn from(error: std::io::Error) -> Self {
        log::error!("I/O error: {error}");
        if is_disk_full(&error) {
            Problem::new(507, "insufficient_storage")
        } else {
            Problem::internal()
        }
    }
}

impl From<rusqlite::Error> for Problem {
    fn from(error: rusqlite::Error) -> Self {
        log::error!("Database error: {error}");
        Problem::internal()
    }
}

pub type Result<T> = std::result::Result<T, Problem>;
