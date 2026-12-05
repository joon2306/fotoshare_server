//! SQLite connection and schema. The schema and migrations match the Python server, so an existing album database opens unchanged.

use std::path::Path;
use std::time::Duration;

use rusqlite::functions::FunctionFlags;
use rusqlite::{Connection, OptionalExtension};

use crate::util::{casefold, new_id, token_urlsafe};

pub fn open(path: &Path) -> rusqlite::Result<Connection> {
    let db = Connection::open(path)?;
    db.busy_timeout(Duration::from_secs(30))?;
    db.pragma_update(None, "synchronous", "FULL")?;
    db.pragma_update(None, "foreign_keys", "ON")?;
    // SQLite's built-in NOCASE only folds ASCII, so the Python casefold() is registered as a function.
    db.create_scalar_function(
        "casefold",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let value: String = ctx.get(0)?;
            Ok(casefold(&value))
        },
    )?;
    db.create_scalar_function(
        "video_time",
        2,
        FunctionFlags::SQLITE_UTF8,
        |ctx| {
            let recorded: Option<String> = ctx.get(0)?;
            let uploaded: String = ctx.get(1)?;
            Ok(crate::store::video_time(recorded.as_deref(), &uploaded).timestamp_micros())
        },
    )?;
    Ok(db)
}

fn columns(db: &Connection, table: &str) -> rusqlite::Result<Vec<String>> {
    let mut statement = db.prepare(&format!("PRAGMA table_info({table})"))?;
    let names = statement
        .query_map([], |row| row.get::<_, String>("name"))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(names)
}

pub fn migrate(db: &Connection) -> rusqlite::Result<()> {
    db.pragma_update(None, "journal_mode", "WAL")?;
    db.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY,value TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS devices (id TEXT PRIMARY KEY,name TEXT NOT NULL,token TEXT UNIQUE NOT NULL,paired_at TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS device_status (
            device_id TEXT PRIMARY KEY REFERENCES devices(id) ON DELETE CASCADE,
            last_seen TEXT NOT NULL, state TEXT NOT NULL, pending_uploads INTEGER NOT NULL,
            app_version TEXT NOT NULL, platform TEXT NOT NULL, windows TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS videos (id TEXT PRIMARY KEY,event_name TEXT NOT NULL,folder TEXT NOT NULL,stored_name TEXT NOT NULL,original_name TEXT NOT NULL,path TEXT NOT NULL,size INTEGER NOT NULL,checksum TEXT NOT NULL,recorded_at TEXT,uploaded_at TEXT NOT NULL,device_id TEXT,duration REAL,share_token TEXT UNIQUE NOT NULL,thumbnail TEXT);
        CREATE TABLE IF NOT EXISTS uploads (id TEXT PRIMARY KEY,device_id TEXT NOT NULL,event_name TEXT NOT NULL,original_name TEXT NOT NULL,total INTEGER NOT NULL,checksum TEXT NOT NULL,recorded_at TEXT,received INTEGER NOT NULL DEFAULT 0,updated_at TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS idempotency (key TEXT PRIMARY KEY,video_id TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS rejections (id TEXT PRIMARY KEY,device_id TEXT NOT NULL,reason TEXT NOT NULL);
        ",
    )?;

    let upload_columns = columns(db, "uploads")?;
    if !upload_columns.iter().any(|name| name == "upload_key") {
        // Old installs published this token over the LAN. Device tokens remain valid.
        db.execute("UPDATE settings SET value=?1 WHERE key='pairing_token'", [token_urlsafe(32)])?;
    }
    for name in ["upload_key", "pending"] {
        if !upload_columns.iter().any(|existing| existing == name) {
            db.execute(&format!("ALTER TABLE uploads ADD COLUMN {name} TEXT"), [])?;
        }
    }
    if !columns(db, "videos")?.iter().any(|name| name == "media_checked") {
        db.execute("ALTER TABLE videos ADD COLUMN media_checked INTEGER NOT NULL DEFAULT 0", [])?;
    }
    for (table, name) in [("devices", "app"), ("videos", "shared_at"), ("videos", "source_app")] {
        if !columns(db, table)?.iter().any(|column| column == name) {
            db.execute(&format!("ALTER TABLE {table} ADD COLUMN {name} TEXT"), [])?;
        }
    }
    db.execute_batch(
        "
        CREATE UNIQUE INDEX IF NOT EXISTS upload_keys ON uploads(upload_key);
        CREATE INDEX IF NOT EXISTS video_paths ON videos(path);
        ",
    )?;
    db.execute("INSERT OR IGNORE INTO settings VALUES ('pairing_token', ?1)", [token_urlsafe(32)])?;
    db.execute("INSERT OR IGNORE INTO settings VALUES ('server_id', ?1)", [new_id()])?;
    Ok(())
}

pub fn setting(db: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    db.query_row("SELECT value FROM settings WHERE key=?1", [key], |row| row.get(0))
        .optional()
}

pub fn set_setting(db: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    db.execute("UPDATE settings SET value=?2 WHERE key=?1", (key, value))?;
    Ok(())
}
