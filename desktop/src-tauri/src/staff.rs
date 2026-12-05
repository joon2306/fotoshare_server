//! Live device presence and the staff window's event and video summaries.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::HeaderMap;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::problem::Result;
use crate::store::{Store, video_time};
use crate::util::casefold;

const CONNECTED_FOR: Duration = Duration::from_secs(120);
const VIDEO_PAGE_SIZE: i64 = 200;

pub fn app_header(headers: &HeaderMap) -> Option<&str> {
    headers.get("x-fotoshare-app").map(|value| {
        value.to_str().ok()
            .and_then(|value| value.split_once('/'))
            .filter(|(_, version)| !version.is_empty())
            .map_or("unknown", |(id, _)| id)
    })
}

pub fn app_id(value: &str) -> &'static str {
    match value {
        "fotoshare_saver" => "fotoshare_saver",
        "fotoshare_reader" => "fotoshare_reader",
        "360boothapp" => "360boothapp",
        _ => "unknown",
    }
}

fn app_label(app: Option<&str>) -> &'static str {
    match app {
        Some("fotoshare_saver") => "Fotoshare Saver",
        Some("fotoshare_reader") => "Fotoshare Reader",
        Some("360boothapp") => "360 Booth app",
        _ => "Unknown app",
    }
}

#[derive(Default)]
pub struct Activity(Mutex<HashMap<String, Connection>>);

struct Connection {
    last_request: Instant,
    since: DateTime<Utc>,
    streams: usize,
}

impl Connection {
    fn connected(&self, now: Instant) -> bool {
        self.streams > 0 || now.saturating_duration_since(self.last_request) < CONNECTED_FOR
    }
}

impl Activity {
    pub fn request(&self, id: &str) {
        let mut devices = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        if let Some(connection) = devices.get_mut(id).filter(|entry| entry.connected(now)) {
            connection.last_request = now;
        } else {
            devices.insert(id.to_owned(), Connection {
                last_request: now,
                since: Utc::now(),
                streams: 0,
            });
        }
    }

    pub fn open_stream(self: &Arc<Self>, id: String) -> LiveStream {
        let mut devices = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = devices.get_mut(&id) {
            entry.streams += 1;
        }
        LiveStream { activity: self.clone(), id }
    }

    pub fn remove(&self, id: &str) {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).remove(id);
    }

    fn connected(&self) -> HashMap<String, DateTime<Utc>> {
        let mut devices = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        devices.retain(|_, entry| entry.connected(now));
        devices.iter().map(|(id, entry)| (id.clone(), entry.since)).collect()
    }
}

pub struct LiveStream {
    activity: Arc<Activity>,
    id: String,
}

impl Drop for LiveStream {
    fn drop(&mut self) {
        let mut devices = self.activity.0.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = devices.get_mut(&self.id) {
            entry.streams = entry.streams.saturating_sub(1);
        }
    }
}

struct Device {
    id: String,
    name: String,
    paired_at: String,
    app: Option<String>,
    pending: Option<i64>,
    windows: Vec<Window>,
}

impl Device {
    fn is_recorder(&self) -> bool {
        // Heartbeats without an app ID predate client identification.
        match self.app.as_deref() {
            Some("fotoshare_saver" | "360boothapp") => true,
            None => self.pending.is_some(),
            _ => false,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Window {
    event_id: Option<String>,
    event_name: String,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    grace_end: DateTime<Utc>,
}

fn devices(store: &Store) -> Result<Vec<Device>> {
    let db = store.conn()?;
    let mut query = db.prepare(
        "SELECT id, name, paired_at, app, pending_uploads, windows
         FROM devices LEFT JOIN device_status ON device_id=id ORDER BY paired_at, id",
    )?;
    let rows = query.query_map([], |row| {
        let windows: Option<String> = row.get(5)?;
        Ok(Device {
            id: row.get(0)?,
            name: row.get(1)?,
            paired_at: row.get(2)?,
            app: row.get(3)?,
            pending: row.get(4)?,
            windows: windows.and_then(|value| serde_json::from_str(&value).ok()).unwrap_or_default(),
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn overview(store: &Store, now: DateTime<Utc>) -> Result<Value> {
    let devices = devices(store)?;
    let connected = store.activity.connected();
    let pairings: Vec<_> = devices.iter().map(|device| json!({
        "id": device.id, "name": device.name, "label": app_label(device.app.as_deref()),
        "pairedAt": device.paired_at,
    })).collect();
    let connected_apps: Vec<_> = devices.iter().filter_map(|device| {
        let since = connected.get(&device.id)?;
        Some(json!({
            "name": device.name, "label": app_label(device.app.as_deref()),
            "since": since, "pendingUploads": device.is_recorder().then_some(device.pending.unwrap_or_default()),
        }))
    }).collect();

    let windows: Vec<_> = devices.iter()
        .filter(|device| device.is_recorder())
        .flat_map(|device| device.windows.iter().map(move |window| (device, window)))
        .collect();
    let mut ids_by_name = HashMap::new();
    for (_, window) in &windows {
        if let Some(id) = &window.event_id {
            ids_by_name.entry(casefold(&window.event_name))
                .and_modify(|known| { if *known != Some(id) { *known = None; } })
                .or_insert(Some(id));
        }
    }
    let mut groups: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for (device, window) in windows {
        let name = casefold(&window.event_name);
        let id = window.event_id.as_ref().or_else(|| ids_by_name.get(&name).copied().flatten());
        let key = id.map_or((false, name), |id| (true, id.clone()));
        groups.entry(key).or_default().push((device, window));
    }

    let mut active = Vec::new();
    let mut next: Option<&Window> = None;
    for ((identified, key), entries) in groups {
        let current = entries.iter().map(|(_, window)| *window)
            .filter(|window| window.start <= now && now < window.grace_end)
            .min_by_key(|window| window.start);
        let Some(window) = current else {
            for (_, window) in entries {
                if window.start > now && next.is_none_or(|best| window.start < best.start) {
                    next = Some(window);
                }
            }
            continue;
        };
        let folder = store.album_folder(&window.event_name);
        let (captured, shared): (i64, i64) = store.conn()?.query_row(
            "SELECT COUNT(*), COUNT(shared_at) FROM videos WHERE casefold(folder)=?1",
            [casefold(&folder)], |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let mut seen = std::collections::HashSet::new();
        let recorders: Vec<_> = entries.iter().filter_map(|(device, _)| {
            seen.insert(&device.id).then(|| json!({
                "name": device.name, "connected": connected.contains_key(&device.id),
            }))
        }).collect();
        active.push((window.start, json!({
            "key": if identified { format!("id:{key}") } else { format!("name:{key}") },
            "name": window.event_name, "start": window.start, "end": window.end,
            "graceEnd": window.grace_end, "folder": folder,
            "captured": captured, "shared": shared, "recorders": recorders,
        })));
    }
    active.sort_by_key(|(start, _)| *start);
    Ok(json!({
        "pairings": pairings, "connectedApps": connected_apps,
        "activeEvents": active.into_iter().map(|(_, event)| event).collect::<Vec<_>>(),
        "nextEvent": next.map(|window| json!({"name": window.event_name, "start": window.start})),
    }))
}

pub fn event_videos(store: &Store, folder: &str, offset: u32) -> Result<Value> {
    let db = store.conn()?;
    let mut query = db.prepare(
        "SELECT videos.id, recorded_at, uploaded_at, videos.device_id, thumbnail,
                media_checked, shared_at, COALESCE(source_app, app), checksum
         FROM videos LEFT JOIN devices ON devices.id=videos.device_id
         WHERE casefold(folder)=?1
         ORDER BY video_time(recorded_at, uploaded_at) DESC, videos.id DESC LIMIT ?2 OFFSET ?3",
    )?;
    let rows = query.query_map((casefold(folder), VIDEO_PAGE_SIZE + 1, offset), |row| {
        let device: Option<String> = row.get(3)?;
        let app: Option<String> = row.get(7)?;
        Ok(json!({
            "id": row.get::<_, String>(0)?,
            "time": video_time(row.get::<_, Option<String>>(1)?.as_deref(), &row.get::<_, String>(2)?),
            "from": if device.is_some() { app_label(app.as_deref()) } else { "Added to folder" },
            "thumbnailKey": row.get::<_, Option<String>>(4)?.map(|_| row.get::<_, String>(8)).transpose()?,
            "ready": row.get::<_, i64>(5)? != 0,
            "shared": row.get::<_, Option<String>>(6)?.is_some(),
        }))
    })?;
    let mut videos = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    let has_more = videos.len() > VIDEO_PAGE_SIZE as usize;
    videos.truncate(VIDEO_PAGE_SIZE as usize);
    Ok(json!({"videos": videos, "hasMore": has_more}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_streams_keep_a_device_connected_after_request_expiry() {
        let activity = Arc::new(Activity::default());
        activity.request("booth");
        let first = activity.open_stream("booth".into());
        let second = activity.open_stream("booth".into());
        activity.0.lock().unwrap().get_mut("booth").unwrap().last_request -= CONNECTED_FOR;
        let started = activity.connected()["booth"];
        drop(first);
        assert_eq!(activity.connected()["booth"], started);
        drop(second);
        assert!(activity.connected().is_empty());
        activity.request("booth");
        assert!(activity.connected()["booth"] >= started);
    }
}
