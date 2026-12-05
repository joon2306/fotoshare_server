//! Upload sessions, the album index, and album maintenance. Ported from the Python `storage.py`.
//!
//! Locking: every database access goes through `Store::conn()`, one guarded connection that plays the role of the
//! Python global `LOCK`. Methods that already hold the guard pass `&Connection` down instead of locking again.
//! Per-upload async locks are taken before the database lock, as in the Python server.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{broadcast, Mutex as AsyncMutex, MutexGuard as AsyncGuard};

use crate::config::{Paths, SAFETY_BYTES, VERSION};
use crate::db;
use crate::media;
use crate::problem::{Problem, Result};
use crate::util::{casefold, clean_name, new_id, now_iso, parse_timestamp, python_json_list, token_urlsafe, Ts};

pub const VIDEO_EXTS: [&str; 4] = [".mp4", ".mov", ".3gp", ".webm"];
const UPLOAD_LOCK_COUNT: usize = 256;
const CHANNEL_CAPACITY: usize = 64;
const METADATA_RETRY_DELAY: Duration = Duration::from_secs(5 * 60);
use crate::staff::{Activity, app_id};

pub const RECORDER_KEY: &str = "\u{1}recorder_status";
const INSERT_VIDEO: &str = "INSERT INTO videos
    (id,event_name,folder,stored_name,original_name,path,size,checksum,recorded_at,
     uploaded_at,device_id,duration,share_token,thumbnail,media_checked)
    VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)";

/// One indexed video. Some columns are kept for compatibility with the Python schema.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct VideoRow {
    pub id: String,
    pub event_name: String,
    pub folder: String,
    pub stored_name: String,
    pub original_name: String,
    pub path: String,
    pub size: i64,
    pub checksum: String,
    pub recorded_at: Option<String>,
    pub uploaded_at: String,
    pub device_id: Option<String>,
    pub duration: Option<f64>,
    pub share_token: String,
    pub thumbnail: Option<String>,
    pub media_checked: i64,
    pub shared_at: Option<String>,
}

impl VideoRow {
    fn from_row(row: &rusqlite::Row) -> rusqlite::Result<Self> {
        Ok(VideoRow {
            id: row.get("id")?,
            event_name: row.get("event_name")?,
            folder: row.get("folder")?,
            stored_name: row.get("stored_name")?,
            original_name: row.get("original_name")?,
            path: row.get("path")?,
            size: row.get("size")?,
            checksum: row.get("checksum")?,
            recorded_at: row.get("recorded_at")?,
            uploaded_at: row.get("uploaded_at")?,
            device_id: row.get("device_id")?,
            duration: row.get("duration")?,
            share_token: row.get("share_token")?,
            thumbnail: row.get("thumbnail")?,
            media_checked: row.get("media_checked")?,
            shared_at: row.get("shared_at")?,
        })
    }

    /// Recorded time when known, otherwise upload time. Same rule as the Python `video_time`.
    pub fn time(&self) -> Ts {
        video_time(self.recorded_at.as_deref(), &self.uploaded_at)
    }
}

#[derive(Debug, Clone)]
pub struct UploadRow {
    pub id: String,
    pub device_id: String,
    pub event_name: String,
    pub original_name: String,
    pub total: i64,
    pub checksum: String,
    pub recorded_at: Option<String>,
    pub updated_at: String,
    pub upload_key: Option<String>,
    pub pending: Option<String>,
    pub device_name: Option<String>,
}

impl UploadRow {
    fn from_row(row: &rusqlite::Row) -> rusqlite::Result<Self> {
        Ok(UploadRow {
            id: row.get("id")?,
            device_id: row.get("device_id")?,
            event_name: row.get("event_name")?,
            original_name: row.get("original_name")?,
            total: row.get("total")?,
            checksum: row.get("checksum")?,
            recorded_at: row.get("recorded_at")?,
            updated_at: row.get("updated_at")?,
            upload_key: row.get("upload_key")?,
            pending: row.get("pending")?,
            device_name: row.get("device_name")?,
        })
    }

    fn has_pending(&self) -> bool {
        self.pending.as_deref().is_some_and(|value| !value.is_empty())
    }
}

/// Outcome of starting an upload: an upload to send bytes to, or an existing video.
pub struct Started {
    pub upload_id: Option<String>,
    pub video_id: Option<String>,
    pub created: bool,
}

#[derive(Default)]
pub(crate) struct MetadataQueue {
    last: (String, String),
    retry_after: HashMap<String, Instant>,
}

pub struct Store {
    pub paths: Paths,
    conn: OnceLock<Mutex<Connection>>,
    subscribers: Mutex<HashMap<String, broadcast::Sender<String>>>,
    upload_locks: Vec<AsyncMutex<()>>,
    pub ready: AtomicBool,
    pub activity: Arc<Activity>,
    pub media_recheck: tokio::sync::Notify,
    pub recorder_previous: Mutex<HashMap<String, String>>,
}

pub fn video_time(recorded_at: Option<&str>, uploaded_at: &str) -> Ts {
    recorded_at
        .filter(|value| !value.is_empty())
        .and_then(parse_timestamp)
        .or_else(|| parse_timestamp(uploaded_at))
        .unwrap_or_else(|| Utc::now().fixed_offset())
}

fn pending_path(pending: &Value) -> Option<String> {
    match pending {
        Value::Object(map) => map.get("path").and_then(Value::as_str).map(str::to_string),
        Value::Array(items) => items.get(4).and_then(Value::as_str).map(str::to_string),
        _ => None,
    }
}

fn rejection_sidecar(dest: &Path) -> PathBuf {
    let mut name = dest.file_name().unwrap_or_default().to_os_string();
    name.push(".json");
    dest.with_file_name(name)
}

fn hash_file(path: &Path) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Atomically refuses to replace an existing destination.
#[cfg(windows)]
fn move_without_overwrite(source: &Path, dest: &Path) -> std::io::Result<()> {
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS};
    use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW};

    let wide_path = |path: &Path| -> io::Result<Vec<u16>> {
        let mut wide: Vec<_> = path.as_os_str().encode_wide().collect();
        if wide.contains(&0) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "path contains a NUL"));
        }
        wide.push(0);
        Ok(wide)
    };
    let source = wide_path(source)?;
    let dest = wide_path(dest)?;
    // Both pointers refer to NUL-terminated paths that live through the call.
    if unsafe { MoveFileExW(source.as_ptr(), dest.as_ptr(), MOVEFILE_WRITE_THROUGH) } != 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error().map(|code| code as u32) {
        Some(ERROR_ALREADY_EXISTS | ERROR_FILE_EXISTS) => Err(io::Error::new(io::ErrorKind::AlreadyExists, error)),
        _ => Err(error),
    }
}

#[cfg(not(windows))]
fn move_without_overwrite(source: &Path, dest: &Path) -> std::io::Result<()> {
    fs::hard_link(source, dest)?;
    fs::remove_file(source)
}

fn same_file(a: &Path, b: &Path) -> bool {
    same_file::is_same_file(a, b).unwrap_or(false)
}

fn ext_lower(path: &Path) -> String {
    path.extension()
        .map(|ext| format!(".{}", ext.to_string_lossy().to_lowercase()))
        .unwrap_or_default()
}

fn file_name_of(path: &Path) -> String {
    path.file_name().map(|name| name.to_string_lossy().to_string()).unwrap_or_default()
}

fn folder_name_of(path: &Path) -> String {
    path.parent().map(file_name_of).unwrap_or_default()
}

fn thumbnail_text(path: &Option<PathBuf>) -> Option<String> {
    path.as_ref().map(|value| value.to_string_lossy().to_string())
}

struct Validated {
    event: String,
    filename: String,
    total: i64,
    checksum: String,
    recorded: Option<String>,
    key: String,
    previous_checksum_key: Option<String>,
}

fn validate_upload(data: &Value, device: &str) -> Result<Validated> {
    let invalid = || Problem::new(400, "invalid_upload_metadata");
    let event = match data.get("eventName") {
        Some(Value::String(value)) if !value.trim().is_empty() && value.chars().count() <= 512 => value.trim().to_string(),
        _ => return Err(invalid()),
    };
    let filename = match data.get("fileName") {
        None => "video.mp4".to_string(),
        Some(Value::String(value)) if !value.is_empty() => value.clone(),
        _ => return Err(invalid()),
    };
    let checksum = match data.get("sha256") {
        Some(Value::String(value))
            if value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
        {
            value.to_lowercase()
        }
        _ => return Err(invalid()),
    };
    let total = match data.get("size") {
        Some(Value::Number(number)) if number.is_i64() => number.as_i64().unwrap_or(0),
        _ => return Err(invalid()),
    };
    if total < 1 {
        return Err(invalid());
    }

    let name = filename.replace('\\', "/");
    let name = name.rsplit('/').next().unwrap_or_default().to_string();
    if !VIDEO_EXTS.contains(&ext_lower(Path::new(&name)).as_str()) {
        return Err(Problem::new(415, "unsupported_media_type"));
    }

    let recorded = match data.get("recordedAt") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => Some(
            parse_timestamp(value)
                .map(|parsed| parsed.to_rfc3339_opts(chrono::SecondsFormat::Micros, false))
                .ok_or_else(|| Problem::new(400, "invalid_recorded_at"))?,
        ),
        Some(_) => return Err(Problem::new(400, "invalid_recorded_at")),
    };

    let identifier = |key: &str| -> Result<Option<String>> {
        match data.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(value)) if value.chars().count() <= 512 => Ok(Some(value.clone())),
            Some(Value::Number(number)) if number.is_i64() => {
                let text = number.to_string();
                if text.len() <= 512 { Ok(Some(text)) } else { Err(invalid()) }
            }
            _ => Err(invalid()),
        }
    };
    let explicit = identifier("idempotencyKey")?;
    let media = identifier("mediaId")?;

    let mut previous_checksum_key = None;
    let key = match (explicit.filter(|value| !value.is_empty()), media.filter(|value| !value.is_empty())) {
        (Some(value), _) => python_json_list(&[device, "key", &value]),
        (None, Some(value)) => python_json_list(&[device, "media", &value]),
        (None, None) => {
            let folded = casefold(&event);
            let previous_fold = event.to_uppercase().to_lowercase();
            if previous_fold != folded {
                previous_checksum_key = Some(python_json_list(&[device, "checksum", &previous_fold, &checksum]));
            }
            python_json_list(&[device, "checksum", &folded, &checksum])
        }
    };
    Ok(Validated { event, filename, total, checksum, recorded, key, previous_checksum_key })
}

impl Store {
    pub fn new(paths: Paths) -> Store {
        Store {
            paths,
            conn: OnceLock::new(),
            subscribers: Mutex::new(HashMap::new()),
            upload_locks: (0..UPLOAD_LOCK_COUNT).map(|_| AsyncMutex::new(())).collect(),
            ready: AtomicBool::new(false),
            activity: Arc::new(Activity::default()),
            media_recheck: tokio::sync::Notify::new(),
            recorder_previous: Mutex::new(HashMap::new()),
        }
    }

    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::SeqCst)
    }

    /// The guarded connection. Fails with 503 until the album has been initialised.
    pub fn conn(&self) -> Result<MutexGuard<'_, Connection>> {
        let mutex = self.conn.get().ok_or_else(|| Problem::new(503, "album_unavailable"))?;
        Ok(mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner()))
    }

    pub async fn lock_upload(&self, uid: &str) -> AsyncGuard<'_, ()> {
        self.upload_locks[self.upload_slot(uid)].lock().await
    }

    pub fn try_lock_upload(&self, uid: &str) -> Option<AsyncGuard<'_, ()>> {
        self.upload_locks[self.upload_slot(uid)].try_lock().ok()
    }

    fn upload_slot(&self, uid: &str) -> usize {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        uid.hash(&mut hasher);
        (hasher.finish() as usize) % UPLOAD_LOCK_COUNT
    }

    pub fn subscribe(&self, key: &str) -> broadcast::Receiver<String> {
        let mut subscribers = self.subscribers.lock().unwrap_or_else(|p| p.into_inner());
        subscribers.retain(|_, sender| sender.receiver_count() != 0);
        subscribers
            .entry(key.to_string())
            .or_insert_with(|| broadcast::channel(CHANNEL_CAPACITY).0)
            .subscribe()
    }

    pub fn publish(&self, key: &str, message: Value) {
        let subscribers = self.subscribers.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(sender) = subscribers.get(key) {
            let _ = sender.send(message.to_string());
        }
    }

    fn publish_video(&self, folder: &str, kind: &str, video_id: &str) {
        self.publish(&casefold(folder), json!({"type": kind, "videoId": video_id}));
    }

    pub fn part_path(&self, uid: &str) -> PathBuf {
        self.paths.tmp.join(format!("{uid}.part"))
    }

    // ----- initialisation -------------------------------------------------

    /// Creates folders, checks the album is writable, opens and migrates the database, then cleans up.
    pub fn initialise(&self) -> std::result::Result<(), String> {
        let paths = &self.paths;
        for folder in [&paths.album, &paths.trash, &paths.tmp, &paths.thumbs, &paths.rejected] {
            fs::create_dir_all(folder).map_err(|error| format!("Album folder {} is not writable: {error}", folder.display()))?;
        }
        // On Windows, permission checks alone do not show every ACL problem, so create and remove a probe file.
        let probe = paths.album.join(format!(".write-check-{}", new_id()));
        File::create_new(&probe)
            .and_then(|_| fs::remove_file(&probe))
            .map_err(|error| format!("Album folder {} is not writable: {error}", paths.album.display()))?;

        if self.conn.get().is_none() {
            let connection = db::open(&paths.db).map_err(|error| format!("Database unavailable: {error}"))?;
            let _ = self.conn.set(Mutex::new(connection));
        }
        {
            let connection = self.conn().map_err(|problem| problem.to_string())?;
            db::migrate(&connection).map_err(|error| format!("Database migration failed: {error}"))?;
        }
        self.cleanup_uploads();
        self.reconcile_album();
        self.ready.store(true, Ordering::SeqCst);
        Ok(())
    }

    pub fn health(&self) -> Value {
        let writable = self.is_ready()
            && self.paths.album.is_dir()
            && fs::metadata(&self.paths.album).map(|meta| !meta.permissions().readonly()).unwrap_or(false);
        let free = fs4::available_space(&self.paths.root).unwrap_or(0);
        json!({"version": VERSION, "freeBytes": free, "albumWritable": writable})
    }

    pub fn free_bytes(&self) -> u64 {
        fs4::available_space(&self.paths.root).unwrap_or(0)
    }

    // ----- pairing and devices -------------------------------------------

    pub fn pairing_secrets(&self) -> Result<(String, String)> {
        let db = self.conn()?;
        let token = db::setting(&db, "pairing_token")?.unwrap_or_default();
        let server_id = db::setting(&db, "server_id")?.unwrap_or_default();
        Ok((token, server_id))
    }

    pub fn authenticate(&self, token: &str, app: Option<&str>) -> Result<Option<String>> {
        let db = self.conn()?;
        let row: Option<(String, Option<String>)> = db
            .query_row("SELECT id, app FROM devices WHERE token=?1", [token], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()?;
        let Some((id, previous)) = row else { return Ok(None) };
        if let Some(app) = app.map(app_id).filter(|app| Some(*app) != previous.as_deref()) {
            db.execute("UPDATE devices SET app=?1 WHERE id=?2", (app, &id))?;
        }
        self.activity.request(&id);
        Ok(Some(id))
    }

    pub fn pair_device(&self, name: &str, token: &str, app: Option<&str>) -> Result<(String, String, String)> {
        let device = new_id();
        let secret = token_urlsafe(32);
        let db = self.conn()?;
        let expected = db::setting(&db, "pairing_token")?.unwrap_or_default();
        if !constant_time_eq(token.as_bytes(), expected.as_bytes()) {
            return Err(Problem::new(401, "invalid_pairing_token"));
        }
        db.execute(
            "INSERT INTO devices (id,name,token,paired_at,app) VALUES (?1,?2,?3,?4,?5)",
            params![device, name, secret, now_iso(), app.map(app_id)],
        )?;
        let server_id = db::setting(&db, "server_id")?.unwrap_or_default();
        Ok((device, secret, server_id))
    }

    pub fn renew_pairing(&self) -> Result<String> {
        let token = token_urlsafe(32);
        let db = self.conn()?;
        db::set_setting(&db, "pairing_token", &token)?;
        Ok(token)
    }

    pub fn remove_device(&self, device: &str) -> Result<()> {
        let mut db = self.conn()?;
        let tx = db.transaction()?;
        tx.execute(
            "UPDATE videos SET source_app=(SELECT app FROM devices WHERE id=?1)
             WHERE device_id=?1 AND source_app IS NULL",
            [device],
        )?;
        tx.execute("DELETE FROM devices WHERE id=?1", [device])?;
        tx.commit()?;
        self.activity.remove(device);
        Ok(())
    }

    /// Paired devices in pairing order, with their last heartbeat if they have sent one.
    pub fn devices(&self) -> Result<Vec<(String, String)>> {
        let db = self.conn()?;
        let mut statement = db.prepare("SELECT id,name FROM devices ORDER BY paired_at")?;
        let rows = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    // ----- uploads ---------------------------------------------------------

    pub fn start_upload(&self, data: &Value, device: &str) -> Result<Started> {
        let v = validate_upload(data, device)?;
        let db = self.conn()?;

        let existing: Option<String> = db
            .query_row(
                "SELECT i.video_id FROM idempotency i
                 WHERE i.key=?1 OR (i.key=?2 AND EXISTS (
                     SELECT 1 FROM videos v WHERE v.id=i.video_id AND casefold(v.event_name)=casefold(?3)
                 ))
                 ORDER BY (i.key=?1) DESC LIMIT 1",
                params![v.key, v.previous_checksum_key, v.event],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(video_id) = existing {
            check_rejection(&db, &video_id, device)?;
            return Ok(Started { upload_id: None, video_id: Some(video_id), created: false });
        }

        // The old server stored only device and filename. Reuse a legacy video only when content and event match too.
        let legacy_key = format!("{device}:{}", v.filename);
        let legacy: Option<String> = db
            .query_row(
                "SELECT v.id FROM videos v JOIN idempotency i ON i.video_id=v.id
                 WHERE i.key=?1 AND v.checksum=?2 AND v.device_id=?3 AND v.size=?4 AND casefold(v.event_name)=casefold(?5)",
                params![legacy_key, v.checksum, device, v.total, v.event],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(video_id) = legacy {
            db.execute("INSERT INTO idempotency VALUES (?1,?2)", params![v.key, video_id])?;
            return Ok(Started { upload_id: None, video_id: Some(video_id), created: false });
        }

        let row: Option<(String, i64, String)> = db
            .query_row(
                "SELECT id,total,checksum FROM uploads
                 WHERE upload_key=?1 OR (upload_key=?2 AND casefold(event_name)=casefold(?3))
                 ORDER BY (upload_key=?1) DESC LIMIT 1",
                params![v.key, v.previous_checksum_key, v.event],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        if let Some((id, total, checksum)) = row {
            if total != v.total || checksum != v.checksum {
                return Err(Problem::new(409, "idempotency_conflict"));
            }
            return Ok(Started { upload_id: Some(id), video_id: None, created: false });
        }

        let legacy_upload: Option<String> = db
            .query_row(
                "SELECT id FROM uploads WHERE upload_key IS NULL AND device_id=?1 AND
                 casefold(event_name)=casefold(?2) AND original_name=?3 AND total=?4 AND checksum=?5
                 ORDER BY updated_at DESC LIMIT 1",
                params![device, v.event, v.filename, v.total, v.checksum],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(id) = legacy_upload {
            db.execute("UPDATE uploads SET upload_key=?1 WHERE id=?2", params![v.key, id])?;
            return Ok(Started { upload_id: Some(id), video_id: None, created: false });
        }

        if !self.paths.album.is_dir() {
            return Err(Problem::new(503, "album_unavailable"));
        }
        if self.free_bytes() < v.total as u64 + SAFETY_BYTES {
            return Err(Problem::new(507, "insufficient_storage"));
        }
        let uid = new_id();
        File::create_new(self.part_path(&uid))?;
        db.execute(
            "INSERT INTO uploads (id,device_id,event_name,original_name,total,checksum,recorded_at,updated_at,upload_key)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![uid, device, v.event, v.filename, v.total, v.checksum, v.recorded, now_iso(), v.key],
        )?;
        Ok(Started { upload_id: Some(uid), video_id: None, created: true })
    }

    pub fn upload_row(&self, uid: &str, device: &str) -> Result<UploadRow> {
        let db = self.conn()?;
        upload_row_in(&db, uid, device)
    }

    pub fn received_bytes(&self, row: &UploadRow) -> u64 {
        if row.has_pending() {
            return row.total as u64;
        }
        fs::metadata(self.part_path(&row.id)).map(|meta| meta.len()).unwrap_or(0)
    }

    /// Checks an incoming chunk against the stored offset. Returns the bytes already received.
    pub fn check_chunk(&self, row: &UploadRow, offset: u64, size: u64) -> Result<u64> {
        let received = self.received_bytes(row);
        if offset != received || row.has_pending() {
            return Err(Problem::new(409, "offset_mismatch").with("receivedBytes", json!(received)));
        }
        if size > (row.total as u64).saturating_sub(received) {
            return Err(Problem::new(413, "upload_too_large"));
        }
        Ok(received)
    }

    pub fn record_received(&self, row: &UploadRow) -> Result<u64> {
        let received = fs::metadata(self.part_path(&row.id))?.len();
        let db = self.conn()?;
        db.execute(
            "UPDATE uploads SET received=?1,updated_at=?2 WHERE id=?3",
            params![received as i64, now_iso(), row.id],
        )?;
        Ok(received)
    }

    /// Completes an upload. Returns the HTTP status and body, including the 415 rejection reply.
    pub fn complete_upload(&self, uid: &str, device: &str) -> Result<(u16, Value)> {
        {
            let db = self.conn()?;
            check_rejection(&db, uid, device)?;
            if let Some(video) = find_video_for_device(&db, uid, device)? {
                return Ok((200, completed_json(&video)));
            }
        }
        let row = self.upload_row(uid, device)?;
        let mut rejection: Option<Value> = None;
        let mut duration = None;
        if !row.has_pending() {
            let source = self.part_path(uid);
            if self.received_bytes(&row) != row.total as u64 {
                return Err(Problem::new(409, "upload_incomplete"));
            }
            if hash_file(&source)? != row.checksum {
                let _ = fs::remove_file(&source);
                let db = self.conn()?;
                db.execute("DELETE FROM uploads WHERE id=?1", [uid])?;
                return Err(Problem::new(422, "checksum_mismatch"));
            }
            match media::probe(&source, &ext_lower(Path::new(&row.original_name))) {
                Ok(result) => duration = result,
                Err(problem) if problem.status == 415 => rejection = Some(problem.data),
                Err(problem) => {
                    self.media_recheck.notify_one();
                    return Err(problem);
                }
            }
        }

        let mut db = self.conn()?;
        let row = if let Some(reason) = rejection {
            let dest = self.choose_destination(&db, &row, &self.paths.rejected)?;
            let metadata = json!({
                "uploadId": uid, "reason": reason["error"], "detail": reason.get("detail").cloned().unwrap_or(Value::Null),
                "eventName": row.event_name, "originalFileName": row.original_name,
                "deviceId": device, "deviceName": row.device_name, "size": row.total,
                "sha256": row.checksum, "recordedAt": row.recorded_at,
                "uploadedAt": row.updated_at, "rejectedAt": now_iso(), "serverVersion": VERSION,
            });
            save_pending(&db, uid, &json!({"path": dest.to_string_lossy(), "metadata": metadata}))?;
            upload_row_in(&db, uid, device)?
        } else if !row.has_pending() {
            let dest = self.choose_destination(&db, &row, &self.paths.album)?;
            let video = json!([
                row.event_name,
                folder_name_of(&dest),
                file_name_of(&dest),
                row.original_name,
                dest.to_string_lossy(),
                row.total,
                row.checksum,
                row.recorded_at,
                now_iso(),
                device,
                duration,
                token_urlsafe(24),
                Value::Null,
            ]);
            save_pending(&db, uid, &video)?;
            upload_row_in(&db, uid, device)?
        } else {
            row
        };
        self.finish_pending(&mut db, &row)
    }

    pub fn album_folder(&self, event: &str) -> String {
        matching_folder(&self.paths.album, &clean_name(event, 120))
    }

    fn choose_destination(&self, db: &Connection, row: &UploadRow, root: &Path) -> Result<PathBuf> {
        let album_folder = self.album_folder(&row.event_name);
        let folder = if root == self.paths.rejected {
            root.join(matching_folder(root, &album_folder))
        } else {
            root.join(album_folder)
        };
        if folder.parent() != Some(root) {
            return Err(Problem::new(409, "invalid_album_folder"));
        }
        fs::create_dir_all(&folder)?;

        let original = Path::new(&row.original_name);
        let stamp = video_time(row.recorded_at.as_deref(), &now_iso()).format("%Y-%m-%d_%H-%M-%S");
        let stem_original = original.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        let stem = format!("{stamp}_{}", clean_name(&stem_original, 80));
        let ext = ext_lower(original);
        let mut dest = folder.join(format!("{stem}{ext}"));

        let mut reserved = std::collections::HashSet::new();
        let mut statement = db.prepare("SELECT pending FROM uploads WHERE pending IS NOT NULL")?;
        let pending_values: Vec<String> = statement
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for text in pending_values {
            if let Some(path) = serde_json::from_str::<Value>(&text).ok().and_then(|value| pending_path(&value)) {
                reserved.insert(casefold(&path));
            }
        }

        let mut suffix = 2;
        while dest.exists()
            || (root == self.paths.rejected && rejection_sidecar(&dest).exists())
            || reserved.contains(&casefold(&dest.to_string_lossy()))
        {
            dest = folder.join(format!("{stem}_{suffix}{ext}"));
            suffix += 1;
        }
        Ok(dest)
    }

    fn finish_pending(&self, db: &mut Connection, row: &UploadRow) -> Result<(u16, Value)> {
        let pending: Value = serde_json::from_str(row.pending.as_deref().unwrap_or("null"))
            .map_err(|_| Problem::internal())?;
        match pending {
            Value::Object(_) => self.finish_rejection(db, row, pending),
            Value::Array(_) => self.finish_video(db, row, pending),
            _ => Err(Problem::internal()),
        }
    }

    fn finish_video(&self, db: &mut Connection, row: &UploadRow, mut video: Value) -> Result<(u16, Value)> {
        let source = self.part_path(&row.id);
        let mut dest = PathBuf::from(video[4].as_str().unwrap_or_default());
        if source.exists() {
            if dest.exists() {
                if !same_file(&source, &dest) {
                    // A manual copy took the reserved filename before publication.
                    dest = self.choose_destination(db, row, &self.paths.album)?;
                    video[1] = json!(folder_name_of(&dest));
                    video[2] = json!(file_name_of(&dest));
                    video[4] = json!(dest.to_string_lossy());
                    save_pending(db, &row.id, &video)?;
                    move_without_overwrite(&source, &dest)?;
                } else {
                    fs::remove_file(&source)?;
                }
            } else {
                move_without_overwrite(&source, &dest)?;
            }
        } else if !dest.is_file() {
            // Neither side of the move survived. Let the client resume from byte zero.
            db.execute("UPDATE uploads SET pending=NULL,received=0 WHERE id=?1", [&row.id])?;
            return Err(Problem::new(409, "upload_incomplete"));
        }

        let text = |index: usize| video[index].as_str().map(str::to_string);
        let number = |index: usize| video[index].as_i64().unwrap_or(0);
        let share_token = text(11).unwrap_or_default();
        let tx = db.transaction()?;
        tx.execute(
            INSERT_VIDEO,
            params![
                row.id,
                text(0),
                text(1),
                text(2),
                text(3),
                text(4),
                number(5),
                text(6),
                text(7),
                text(8),
                text(9),
                video[10].as_f64(),
                share_token,
                text(12),
                i64::from(text(12).is_some())
            ],
        )?;
        tx.execute(
            "UPDATE videos SET source_app=(SELECT app FROM devices WHERE id=?1) WHERE id=?2",
            (&row.device_id, &row.id),
        )?;
        if row.upload_key.is_none() {
            tx.execute(
                "INSERT OR IGNORE INTO idempotency VALUES (?1,?2)",
                params![format!("{}:{}", row.device_id, row.original_name), row.id],
            )?;
        }
        record_completion(&tx, row)?;
        tx.commit()?;

        self.publish_video(&text(1).unwrap_or_default(), "added", &row.id);
        let stored = file_name_of(&dest).to_string();
        Ok((201, json!({"videoId": row.id, "storedFileName": stored, "shareUrl": format!("/s/{share_token}")})))
    }

    fn finish_rejection(&self, db: &mut Connection, row: &UploadRow, pending: Value) -> Result<(u16, Value)> {
        let uid = row.id.clone();
        let source = self.part_path(&uid);
        let mut dest = PathBuf::from(pending_path(&pending).unwrap_or_default());
        let metadata = pending.get("metadata").cloned().unwrap_or(Value::Null);
        let staged = self.paths.tmp.join(format!("{uid}.rejected.json"));
        if source.exists() {
            if dest.exists() && same_file(&source, &dest) {
                fs::remove_file(&source)?;
            } else {
                if dest.exists() || rejection_sidecar(&dest).exists() {
                    dest = self.choose_destination(db, row, &self.paths.rejected)?;
                    let mut updated = pending.clone();
                    updated["path"] = json!(dest.to_string_lossy());
                    save_pending(db, &uid, &updated)?;
                }
                move_without_overwrite(&source, &dest)?;
            }
        } else if !dest.is_file() {
            let _ = fs::remove_file(&staged);
            db.execute("UPDATE uploads SET pending=NULL,received=0 WHERE id=?1", [&uid])?;
            return Err(Problem::new(409, "upload_incomplete"));
        }

        let sidecar = rejection_sidecar(&dest);
        let mut existing: Option<Value> = None;
        let mut damaged = false;
        if sidecar.exists() {
            match fs::read_to_string(&sidecar).ok().and_then(|text| serde_json::from_str::<Value>(&text).ok()) {
                Some(value) => existing = Some(value),
                None => {
                    damaged = true;
                    log::warn!("Repairing damaged rejection metadata {}", sidecar.display());
                }
            }
        }
        if existing.as_ref() == Some(&metadata) {
            let _ = fs::remove_file(&staged);
        } else {
            let mut text = serde_json::to_string_pretty(&metadata).map_err(|_| Problem::internal())?;
            text.push('\n');
            {
                let mut stream = File::create(&staged)?;
                stream.write_all(text.as_bytes())?;
                stream.sync_all()?;
            }
            if damaged {
                fs::rename(&staged, &sidecar)?;
            } else {
                move_without_overwrite(&staged, &sidecar)?;
            }
        }

        let reason = metadata["reason"].as_str().unwrap_or_default().to_string();
        let tx = db.transaction()?;
        tx.execute("INSERT INTO rejections VALUES (?1,?2,?3)", params![uid, row.device_id, reason])?;
        record_completion(&tx, row)?;
        tx.commit()?;
        Ok((415, json!({"error": reason, "rejected": true})))
    }

    /// After a session disappears, checks whether completion already committed (or was rejected) for this ID.
    pub fn completed_after_race(&self, uid: &str, device: &str) -> Result<bool> {
        let db = self.conn()?;
        check_rejection(&db, uid, device)?;
        let found: Option<String> = db
            .query_row("SELECT video_id FROM idempotency WHERE video_id=?1", [uid], |row| row.get(0))
            .optional()?;
        Ok(found.is_some())
    }

    pub fn delete_video(&self, uid: &str) -> Result<()> {
        let folder;
        {
            let mut db = self.conn()?;
            let row = find_video(&db, uid)?.ok_or_else(|| Problem::new(404, "not_found"))?;
            folder = row.folder.clone();
            let target = self.paths.trash.join(&row.folder);
            fs::create_dir_all(&target)?;
            let mut dest = target.join(&row.stored_name);
            if dest.exists() {
                dest = target.join(format!("{}_{}", new_id(), row.stored_name));
            }
            let source = PathBuf::from(&row.path);
            let mut moved = false;
            for attempt in 0..3 {
                match move_without_overwrite(&source, &dest) {
                    Ok(()) => {
                        moved = true;
                        break;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound && !source.exists() => {
                        moved = true;
                        break;
                    }
                    Err(error) => {
                        if attempt == 2 {
                            if error.kind() == std::io::ErrorKind::AlreadyExists {
                                return Err(Problem::internal());
                            }
                            return Err(Problem::new(409, "video_in_use"));
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            }
            debug_assert!(moved);
            remove_video(&mut db, &row)?;
        }
        self.publish_video(&folder, "deleted", uid);
        Ok(())
    }

    /// Lists all videos in pages of the album (the Python `videos()` query is done in the HTTP layer).
    pub fn videos_for_folder(&self, event: &str) -> Result<(Vec<VideoRow>, bool)> {
        let db = self.conn()?;
        let mut statement = db.prepare("SELECT * FROM videos WHERE casefold(folder)=?1")?;
        let rows = statement
            .query_map([casefold(event)], VideoRow::from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let exists_on_disk = !rows.is_empty() || child_dirs(&self.paths.album).iter().any(|name| casefold(name) == casefold(event));
        Ok((rows, exists_on_disk))
    }

    pub fn all_videos(&self) -> Result<Vec<VideoRow>> {
        let db = self.conn()?;
        let mut statement = db.prepare("SELECT * FROM videos ORDER BY uploaded_at,id")?;
        let rows = statement
            .query_map([], VideoRow::from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn video(&self, uid: &str) -> Result<VideoRow> {
        let db = self.conn()?;
        find_video(&db, uid)?.ok_or_else(|| Problem::new(404, "not_found"))
    }

    pub fn mark_shared(&self, uid: &str) -> Result<()> {
        let db = self.conn()?;
        let count = db.execute(
            "UPDATE videos SET shared_at=COALESCE(shared_at, ?1) WHERE id=?2",
            (now_iso(), uid),
        )?;
        if count == 0 {
            return Err(Problem::new(404, "not_found"));
        }
        Ok(())
    }

    pub fn video_by_share_token(&self, token: &str) -> Result<Option<VideoRow>> {
        let db = self.conn()?;
        Ok(db
            .query_row("SELECT * FROM videos WHERE share_token=?1", [token], VideoRow::from_row)
            .optional()?)
    }

    // ----- album maintenance ----------------------------------------------

    pub fn reconcile_album(&self) {
        let mut changes: Vec<(String, &str, String)> = Vec::new();
        let result = self.reconcile_into(&mut changes);
        if let Err(problem) = result {
            log::warn!("Album reconciliation: {problem}");
        }
        for (folder, kind, id) in changes {
            self.publish_video(&folder, kind, &id);
        }
    }

    fn reconcile_into(&self, changes: &mut Vec<(String, &str, String)>) -> Result<()> {
        {
            let mut db = self.conn()?;
            let mut statement = db.prepare("SELECT pending FROM uploads WHERE pending IS NOT NULL")?;
            let pending_values: Vec<String> = statement
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(statement);
            let pending: std::collections::HashSet<String> = pending_values
                .iter()
                .filter_map(|text| serde_json::from_str::<Value>(text).ok().and_then(|v| pending_path(&v)))
                .collect();

            let indexed: Vec<VideoRow> = {
                let mut statement = db.prepare("SELECT * FROM videos ORDER BY rowid")?;
                statement
                    .query_map([], VideoRow::from_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            let mut by_path: HashMap<String, VideoRow> = HashMap::new();
            for row in indexed {
                if !Path::new(&row.path).is_file() {
                    remove_video(&mut db, &row)?;
                    changes.push((row.folder.clone(), "deleted", row.id.clone()));
                } else {
                    by_path.insert(row.path.clone(), row);
                }
            }

            let Ok(folders) = fs::read_dir(&self.paths.album) else {
                return Ok(());
            };
            for entry in folders.flatten() {
                let folder = entry.path();
                if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    continue;
                }
                let folder_name = entry.file_name().to_string_lossy().to_string();
                let display = by_path
                    .values()
                    .find(|row| casefold(&row.folder) == casefold(&folder_name))
                    .map(|row| row.event_name.clone())
                    .unwrap_or_else(|| folder_name.clone());
                let Ok(files) = fs::read_dir(&folder) else { continue };
                for file in files.flatten() {
                    let path = file.path();
                    let Ok(file_type) = file.file_type() else { continue };
                    if !file_type.is_file() || file_type.is_symlink() {
                        continue;
                    }
                    if !VIDEO_EXTS.contains(&ext_lower(&path).as_str()) || pending.contains(&path.to_string_lossy().to_string()) {
                        continue;
                    }
                    let Ok(meta) = file.metadata() else { continue };
                    let recorded = modified_iso(&meta);
                    let key = path.to_string_lossy().to_string();
                    if let Some(old) = by_path.get(&key) {
                        if old.device_id.is_none() && (old.size, old.recorded_at.clone()) != (meta.len() as i64, Some(recorded.clone())) {
                            db.execute(
                                "UPDATE videos SET size=?1,recorded_at=?2,checksum='',thumbnail=NULL,duration=NULL,media_checked=0 WHERE id=?3",
                                params![meta.len() as i64, recorded, old.id],
                            )?;
                        }
                        continue;
                    }
                    let uid = new_id();
                    let name = file.file_name().to_string_lossy().to_string();
                    db.execute(
                        INSERT_VIDEO,
                        params![
                            uid, display, folder_name, name, name, key, meta.len() as i64, "", recorded,
                            now_iso(), Option::<String>::None, Option::<f64>::None, token_urlsafe(24),
                            Option::<String>::None, 0
                        ],
                    )?;
                    changes.push((folder_name.clone(), "added", uid));
                }
            }
            Ok(())
        }
    }

    /// Fills in checksum, duration and thumbnail for one video at a time. Slow work runs without the database lock.
    pub fn enrich_one_video(&self, queue: &mut MetadataQueue) {
        let now = Instant::now();
        queue.retry_after.retain(|_, deadline| *deadline > now);
        let row = {
            let Ok(db) = self.conn() else { return };
            let Ok(mut statement) = db.prepare(
                "SELECT * FROM videos WHERE media_checked=0
                 ORDER BY (uploaded_at, id) <= (?1, ?2), uploaded_at, id",
            ) else { return };
            let Ok(rows) = statement.query_map(params![queue.last.0, queue.last.1], VideoRow::from_row) else { return };
            rows.filter_map(std::result::Result::ok)
                .find(|row| !queue.retry_after.contains_key(&row.id))
        };
        let Some(row) = row else { return };
        // Continue after this row on the next pass, even if other retry windows expired.
        queue.last = (row.uploaded_at.clone(), row.id.clone());
        let path = PathBuf::from(&row.path);
        let thumbnail_target = self.paths.thumbs.join(format!("{}.jpg", row.id));
        let inspected = if row.device_id.is_some() && !row.checksum.is_empty() {
            media::make_thumbnail(&path, &thumbnail_target).map(|thumbnail| (row.duration, thumbnail))
        } else {
            media::probe(&path, &ext_lower(&path)).and_then(|duration| {
                media::make_thumbnail(&path, &thumbnail_target).map(|thumbnail| (duration, thumbnail))
            })
        };
        let (duration, thumbnail) = match inspected {
            Ok(result) => result,
            Err(problem) if problem.status == 503 => {
                self.media_recheck.notify_one();
                queue.retry_after.insert(row.id, Instant::now() + METADATA_RETRY_DELAY);
                return;
            }
            Err(_) => (None, None),
        };
        // Keep the checksum for terminal results while avoiding a full read on every retry.
        let checksum = if row.checksum.is_empty() {
            hash_file(&path).unwrap_or_default()
        } else {
            row.checksum
        };
        let Ok(db) = self.conn() else { return };
        let changed = db
            .execute(
                "UPDATE videos SET checksum=?1,duration=?2,thumbnail=?3,media_checked=1
                 WHERE id=?4 AND size=?5 AND recorded_at IS ?6",
                params![checksum, duration, thumbnail_text(&thumbnail), row.id, row.size, row.recorded_at],
            )
            .unwrap_or(0);
        drop(db);
        if changed > 0 {
            self.publish_video(&row.folder, "updated", &row.id);
        }
        if thumbnail.is_some() && changed == 0 {
            if let Some(path) = thumbnail {
                let _ = fs::remove_file(path);
            }
        }
    }

    pub fn cleanup_uploads(&self) {
        let cutoff = Utc::now() - chrono::Duration::hours(24);
        let candidates: Vec<(String, String)> = match self.conn() {
            Ok(db) => db
                .prepare("SELECT id,device_id FROM uploads")
                .and_then(|mut statement| {
                    statement
                        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                        .collect::<rusqlite::Result<Vec<_>>>()
                })
                .unwrap_or_default(),
            Err(_) => return,
        };
        for (uid, device) in candidates {
            let Some(_guard) = self.try_lock_upload(&uid) else { continue };
            if let Err(problem) = self.cleanup_one(&uid, &device, cutoff) {
                log::warn!("Upload maintenance for {uid}: {problem}");
            }
        }

        let Ok(db) = self.conn() else { return };
        let active: std::collections::HashSet<String> = db
            .prepare("SELECT id FROM uploads")
            .and_then(|mut statement| {
                statement.query_map([], |row| row.get::<_, String>(0))?.collect::<rusqlite::Result<_>>()
            })
            .unwrap_or_default();
        let Ok(entries) = fs::read_dir(&self.paths.tmp) else { return };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let uid = if let Some(stripped) = name.strip_suffix(".rejected.json") {
                stripped.to_string()
            } else if let Some(stripped) = name.strip_suffix(".part").or_else(|| name.strip_suffix(".verified")) {
                stripped.to_string()
            } else {
                continue;
            };
            if active.contains(&uid) {
                continue;
            }
            let old = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .map(|time| DateTime::<Utc>::from(time) < cutoff)
                .unwrap_or(false);
            if old {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    fn cleanup_one(&self, uid: &str, device: &str, cutoff: DateTime<Utc>) -> Result<()> {
        let mut db = self.conn()?;
        let row = upload_row_in(&db, uid, device)?;
        if row.has_pending() {
            self.finish_pending(&mut db, &row)?;
            return Ok(());
        }
        // Earlier versions could leave a verified file between two moves.
        let verified = self.paths.tmp.join(format!("{uid}.verified"));
        let path = self.part_path(uid);
        if verified.is_file() && !path.exists() {
            fs::rename(&verified, &path)?;
        }
        let mut activity = parse_timestamp(&row.updated_at)
            .map(|ts| ts.with_timezone(&Utc))
            .unwrap_or(cutoff);
        if let Ok(meta) = fs::metadata(&path) {
            if let Ok(modified) = meta.modified() {
                activity = activity.max(DateTime::<Utc>::from(modified));
            }
        }
        if activity < cutoff {
            let _ = fs::remove_file(&path);
            let _ = fs::remove_file(self.paths.tmp.join(format!("{uid}.rejected.json")));
            let _ = fs::remove_file(self.paths.thumbs.join(format!("{uid}.jpg")));
            db.execute("DELETE FROM uploads WHERE id=?1", [uid])?;
        }
        Ok(())
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn matching_folder(root: &Path, name: &str) -> String {
    let key = casefold(name);
    child_dirs(root)
        .into_iter()
        .find(|folder| casefold(folder) == key)
        .unwrap_or_else(|| name.to_string())
}

fn child_dirs(root: &Path) -> Vec<String> {
    fs::read_dir(root)
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| entry.file_type().map(|t| t.is_dir()).unwrap_or(false))
                .map(|entry| entry.file_name().to_string_lossy().to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn modified_iso(meta: &fs::Metadata) -> String {
    let time = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    DateTime::<Utc>::from(time).to_rfc3339_opts(chrono::SecondsFormat::Micros, false)
}

fn upload_row_in(db: &Connection, uid: &str, device: &str) -> Result<UploadRow> {
    db.query_row(
        "SELECT uploads.*, devices.name AS device_name FROM uploads
         LEFT JOIN devices ON devices.id=uploads.device_id
         WHERE uploads.id=?1 AND uploads.device_id=?2",
        params![uid, device],
        UploadRow::from_row,
    )
    .optional()?
    .ok_or_else(|| Problem::new(404, "upload_not_found"))
}

fn find_video(db: &Connection, uid: &str) -> Result<Option<VideoRow>> {
    Ok(db
        .query_row("SELECT * FROM videos WHERE id=?1", [uid], VideoRow::from_row)
        .optional()?)
}

fn find_video_for_device(db: &Connection, uid: &str, device: &str) -> Result<Option<VideoRow>> {
    Ok(db
        .query_row(
            "SELECT * FROM videos WHERE id=?1 AND device_id=?2",
            [uid, device],
            VideoRow::from_row,
        )
        .optional()?)
}

fn completed_json(video: &VideoRow) -> Value {
    json!({"videoId": video.id, "storedFileName": video.stored_name, "shareUrl": format!("/s/{}", video.share_token)})
}

fn check_rejection(db: &Connection, uid: &str, device: &str) -> Result<()> {
    let reason: Option<String> = db
        .query_row(
            "SELECT reason FROM rejections WHERE id=?1 AND device_id=?2",
            [uid, device],
            |row| row.get(0),
        )
        .optional()?;
    match reason {
        Some(reason) => Err(Problem::new(415, &reason).with("rejected", json!(true))),
        None => Ok(()),
    }
}

fn save_pending(db: &Connection, uid: &str, pending: &Value) -> Result<()> {
    db.execute(
        "UPDATE uploads SET pending=?1 WHERE id=?2",
        params![pending.to_string(), uid],
    )?;
    Ok(())
}

fn record_completion(db: &Connection, row: &UploadRow) -> Result<()> {
    let key = match &row.upload_key {
        Some(key) => key.clone(),
        None => python_json_list(&[&row.device_id, "checksum", &casefold(row.event_name.trim()), &row.checksum]),
    };
    db.execute("INSERT OR IGNORE INTO idempotency VALUES (?1,?2)", params![key, row.id])?;
    db.execute("DELETE FROM uploads WHERE id=?1", [&row.id])?;
    Ok(())
}

fn remove_video(db: &mut Connection, row: &VideoRow) -> Result<()> {
    db.execute("DELETE FROM videos WHERE id=?1", [&row.id])?;
    // Keep the completed upload identity so a Saver retry cannot undo a deletion.
    if let Some(thumbnail) = &row.thumbnail {
        if let Err(error) = fs::remove_file(thumbnail) {
            if error.kind() != std::io::ErrorKind::NotFound {
                log::warn!("Could not remove thumbnail for {}: {error}", row.id);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn move_preserves_an_existing_destination() {
    let dir = crate::tests::scratch("move");
    let source = dir.join("source.mp4");
    let dest = dir.join("dest.mp4");
    fs::write(&source, b"new video").unwrap();
    fs::write(&dest, b"existing video").unwrap();
    let error = move_without_overwrite(&source, &dest).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(&dest).unwrap(), b"existing video");
    assert_eq!(fs::read(&source).unwrap(), b"new video");
    fs::remove_file(&dest).unwrap();
    move_without_overwrite(&source, &dest).unwrap();
    assert!(!source.exists());
    assert_eq!(fs::read(&dest).unwrap(), b"new video");
}
