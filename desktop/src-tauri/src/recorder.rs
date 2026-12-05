//! Recorder heartbeats, status derivation, and live status transitions. Ported from `recorder_status.py`.

use chrono::{DateTime, Duration, FixedOffset, Utc};
use rusqlite::params;
use serde_json::{json, Value};

use crate::problem::{Problem, Result};
use crate::store::{Store, RECORDER_KEY};
use crate::util::{casefold, now_iso, parse_timestamp, utc_iso};

const STALE_AFTER_SECONDS: i64 = 5 * 60;
const START_TOLERANCE_SECONDS: i64 = 5 * 60;
const STATES: [&str; 4] = ["waiting", "monitoring", "finishing_uploads", "idle"];
pub const MAX_WINDOWS: usize = 100;
pub const MAX_BODY: usize = 128 * 1024;

fn invalid(field: Option<&str>) -> Problem {
    let problem = Problem::new(400, "invalid_heartbeat");
    match field {
        Some(name) => problem.with("field", json!(name)),
        None => problem,
    }
}

fn text(data: &Value, field: &str, limit: usize) -> Result<String> {
    match data.get(field) {
        Some(Value::String(value)) if !value.trim().is_empty() && value.chars().count() <= limit => Ok(value.clone()),
        _ => Err(invalid(Some(field))),
    }
}

fn window_time(window: &Value, field: &str) -> Result<DateTime<Utc>> {
    let value = text(window, field, 40)?;
    // Times need a timezone offset, as the Python server required.
    let parsed = DateTime::parse_from_rfc3339(&value).map_err(|_| invalid(Some(field)))?;
    Ok(parsed.with_timezone(&Utc))
}

/// Validates and stores one heartbeat, then re-evaluates recorder status.
pub fn save(store: &Store, device_id: &str, body: &Value) -> Result<()> {
    let state = text(body, "state", 24)?;
    let platform = text(body, "platform", 16)?;
    let app_version = text(body, "appVersion", 40)?;
    let pending = match body.get("pendingUploads") {
        Some(Value::Number(number)) if number.is_i64() => number.as_i64().unwrap_or(-1),
        _ => return Err(invalid(Some("pendingUploads"))),
    };
    let raw_windows = match body.get("windows") {
        Some(Value::Array(items)) if items.len() <= MAX_WINDOWS => items,
        _ => return Err(invalid(Some("windows"))),
    };
    if !STATES.contains(&state.as_str()) || !matches!(platform.as_str(), "ios" | "android") {
        return Err(invalid(None));
    }
    if !(0..=i32::MAX as i64).contains(&pending) {
        return Err(invalid(Some("pendingUploads")));
    }

    let mut windows = Vec::new();
    let mut event_ids = std::collections::HashSet::new();
    for raw in raw_windows {
        if !raw.is_object() {
            return Err(invalid(Some("windows")));
        }
        let event_id = match raw.get("eventId") {
            None | Some(Value::Null) => None,
            Some(Value::String(value)) if value.trim().is_empty() => None,
            Some(_) => Some(text(raw, "eventId", 128)?),
        };
        let name = text(raw, "eventName", 100)?;
        let start = window_time(raw, "start")?;
        let end = window_time(raw, "end")?;
        let grace = window_time(raw, "graceEnd")?;
        // Ending now can set the end right at the scheduled start.
        let key = match &event_id {
            Some(id) => (true, id.clone()),
            None => (false, casefold(&name)),
        };
        if !(start <= end && end <= grace) || start == grace || !event_ids.insert(key) {
            return Err(invalid(Some("windows")));
        }
        windows.push(json!({
            "eventId": event_id, "eventName": name,
            "start": utc_iso(start), "end": utc_iso(end), "graceEnd": utc_iso(grace),
        }));
    }

    let previous = store.recorder_previous.lock().unwrap_or_else(|p| p.into_inner());
    {
        let db = store.conn()?;
        db.execute(
            "INSERT INTO device_status VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(device_id) DO UPDATE SET last_seen=excluded.last_seen,
             state=excluded.state, pending_uploads=excluded.pending_uploads,
             app_version=excluded.app_version, platform=excluded.platform, windows=excluded.windows",
            params![
                device_id,
                now_iso(),
                state,
                pending,
                app_version,
                platform,
                Value::Array(windows).to_string()
            ],
        )?;
    }
    evaluate_locked(store, Utc::now(), previous)
}

/// Current status of every recorder that has sent a heartbeat.
pub fn recorders(store: &Store, now: DateTime<Utc>) -> Result<Vec<Value>> {
    let rows: Vec<(String, String, String, String, Option<String>, i64, String, String)> = {
        let db = store.conn()?;
        let mut statement = db.prepare(
            "SELECT devices.id, devices.name, device_status.platform, device_status.windows,
                    device_status.last_seen, device_status.pending_uploads, device_status.app_version,
                    device_status.state
             FROM device_status JOIN devices ON devices.id=device_status.device_id
             ORDER BY devices.paired_at, devices.id",
        )?;
        statement
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?, row.get(7)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut result = Vec::new();
    for (id, name, platform, windows_json, last_seen_text, pending, app_version, _state) in rows {
        let windows: Vec<Value> = serde_json::from_str(&windows_json).unwrap_or_default();
        let last_seen = last_seen_text.as_deref().and_then(parse_timestamp).map(|ts| ts.with_timezone(&Utc));
        let (status, window) = derive_status(&windows, last_seen, now);
        result.push(json!({
            "deviceId": id,
            "name": name,
            "platform": platform,
            "status": status,
            "lastSeen": last_seen_text,
            "currentEvent": window.as_ref().and_then(|w| w["eventName"].as_str().map(str::to_string)),
            "windowStart": window.as_ref().and_then(|w| w["start"].as_str().map(str::to_string)),
            "pendingUploads": pending,
            "appVersion": app_version,
        }));
    }
    Ok(result)
}

fn parse_window(value: &Value, field: &str) -> Option<DateTime<FixedOffset>> {
    value[field].as_str().and_then(|text| DateTime::parse_from_rfc3339(text).ok())
}

/// Returns the status and the active or next window at the supplied time.
pub fn derive_status(windows: &[Value], last_seen: Option<DateTime<Utc>>, now: DateTime<Utc>) -> (&'static str, Option<Value>) {
    let mut current: Option<(DateTime<FixedOffset>, &Value)> = None;
    let mut upcoming: Option<(DateTime<FixedOffset>, &Value)> = None;
    let now_fixed = now.fixed_offset();
    for window in windows {
        let (Some(start), Some(grace)) = (parse_window(window, "start"), parse_window(window, "graceEnd")) else {
            continue;
        };
        if start <= now_fixed && now_fixed < grace {
            if current.is_none_or(|(best, _)| start > best) {
                current = Some((start, window));
            }
        } else if start > now_fixed && upcoming.is_none_or(|(best, _)| start < best) {
            upcoming = Some((start, window));
        }
    }
    if let Some((start, window)) = current {
        let since_seen = last_seen.map(|seen| now - seen);
        if since_seen.is_some_and(|age| age < Duration::seconds(STALE_AFTER_SECONDS)) {
            return ("reporting", Some(window.clone()));
        }
        let since_start = now - start.with_timezone(&Utc);
        let status = if since_start >= Duration::seconds(START_TOLERANCE_SECONDS) { "not_reporting" } else { "waiting" };
        return (status, Some(window.clone()));
    }
    match upcoming {
        Some((_, window)) => ("waiting", Some(window.clone())),
        None => ("idle", None),
    }
}

/// Publishes a `recorderStatus` message for each device whose status changed since the last check.
pub fn evaluate(store: &Store, now: Option<DateTime<Utc>>) -> Result<()> {
    let previous = store.recorder_previous.lock().unwrap_or_else(|p| p.into_inner());
    evaluate_locked(store, now.unwrap_or_else(Utc::now), previous)
}

fn evaluate_locked(
    store: &Store,
    now: DateTime<Utc>,
    mut previous: std::sync::MutexGuard<'_, std::collections::HashMap<String, String>>,
) -> Result<()> {
    let statuses = recorders(store, now)?;
    let mut next = std::collections::HashMap::new();
    for recorder in statuses {
        let device_id = recorder["deviceId"].as_str().unwrap_or_default().to_string();
        let status = recorder["status"].as_str().unwrap_or_default().to_string();
        if previous.get(&device_id) != Some(&status) {
            store.publish(RECORDER_KEY, json!({"type": "recorderStatus", "deviceId": device_id, "status": status}));
        }
        next.insert(device_id, status);
    }
    *previous = next;
    Ok(())
}

#[cfg(test)]
#[test]
fn recorder_waits_through_start_tolerance_then_becomes_not_reporting() {
    let start = DateTime::parse_from_rfc3339("2026-12-05T12:00:00Z").unwrap().with_timezone(&Utc);
    let window = json!({
        "start": start.to_rfc3339(),
        "graceEnd": (start + Duration::hours(2)).to_rfc3339(),
    });
    let windows = [window];
    let tolerance = Duration::seconds(START_TOLERANCE_SECONDS);
    let stale = Duration::seconds(STALE_AFTER_SECONDS);
    assert_eq!(derive_status(&windows, None, start + tolerance - Duration::seconds(1)).0, "waiting");
    assert_eq!(derive_status(&windows, None, start + tolerance).0, "not_reporting");
    assert_eq!(derive_status(&windows, Some(start), start + stale - Duration::seconds(1)).0, "reporting");
    assert_eq!(derive_status(&windows, Some(start), start + stale).0, "not_reporting");
}
