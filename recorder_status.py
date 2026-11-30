"""Recorder heartbeat validation, storage and live status transitions."""

import json
from datetime import datetime, timedelta, timezone

import storage as store


STREAM = ("recorder_status",)
STALE_AFTER = timedelta(minutes=5)
START_TOLERANCE = timedelta(minutes=5)
STATES = {"waiting", "monitoring", "finishing_uploads", "idle"}
MAX_WINDOWS = 100
MAX_BODY = 128 * 1024


def text(data, field, limit):
    value = data.get(field)
    if (not isinstance(value, str) or not value.strip() or len(value) > limit
            or any(0xD800 <= ord(ch) <= 0xDFFF for ch in value)):
        raise store.Problem(400, "invalid_heartbeat", field=field)
    return value


def window_time(window, field):
    try:
        parsed = datetime.fromisoformat(text(window, field, 40))
        if parsed.utcoffset() is None:
            raise ValueError("missing timezone")
        return parsed.astimezone(timezone.utc)
    except (ValueError, OverflowError) as exc:
        raise store.Problem(400, "invalid_heartbeat", field=field) from exc


def save(device_id, body):
    state = text(body, "state", 24)
    platform = text(body, "platform", 16)
    app_version = text(body, "appVersion", 40)
    pending = body.get("pendingUploads")
    raw_windows = body.get("windows")
    if state not in STATES or platform not in {"ios", "android"}:
        raise store.Problem(400, "invalid_heartbeat")
    if type(pending) is not int or not 0 <= pending <= 2**31 - 1:
        raise store.Problem(400, "invalid_heartbeat", field="pendingUploads")
    if not isinstance(raw_windows, list) or len(raw_windows) > MAX_WINDOWS:
        raise store.Problem(400, "invalid_heartbeat", field="windows")
    windows = []
    event_ids = set()
    for raw in raw_windows:
        if not isinstance(raw, dict):
            raise store.Problem(400, "invalid_heartbeat", field="windows")
        event_id = text(raw, "eventId", 128)
        name = text(raw, "eventName", 100)
        start, end, grace = (window_time(raw, field) for field in ("start", "end", "graceEnd"))
        # End now can set end right at the scheduled start.
        if not start <= end <= grace or start == grace or event_id in event_ids:
            raise store.Problem(400, "invalid_heartbeat", field="windows")
        event_ids.add(event_id)
        windows.append({"eventId": event_id, "eventName": name, "start": start.isoformat(),
                        "end": end.isoformat(), "graceEnd": grace.isoformat()})
    with store.connection() as db:
        db.execute("""INSERT INTO device_status VALUES (?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(device_id) DO UPDATE SET last_seen=excluded.last_seen,
            state=excluded.state, pending_uploads=excluded.pending_uploads,
            app_version=excluded.app_version, platform=excluded.platform, windows=excluded.windows""",
                   (device_id, store.now(), state, pending, app_version, platform, json.dumps(windows)))


def derive_status(windows, last_seen, now):
    """Return the status and the active or next window at the supplied time."""
    current = None
    upcoming = None
    for window in windows:
        start, grace = (datetime.fromisoformat(window[field]) for field in ("start", "graceEnd"))
        if start <= now < grace and (current is None or start > current[0]):
            current = start, window
        elif start > now and (upcoming is None or start < upcoming[0]):
            upcoming = start, window
    if current:
        start, window = current
        if last_seen is not None and now - last_seen < STALE_AFTER:
            return "reporting", window
        return ("not_reporting" if now - start >= START_TOLERANCE else "waiting"), window
    return ("waiting", upcoming[1]) if upcoming else ("idle", None)


def recorders(now=None):
    now = datetime.now(timezone.utc) if now is None else now
    with store.connection() as db:
        rows = db.execute("""SELECT devices.id, devices.name, device_status.*
            FROM device_status JOIN devices ON devices.id=device_status.device_id
            ORDER BY devices.paired_at, devices.id""").fetchall()
    result = []
    for row in rows:
        last_seen = datetime.fromisoformat(row["last_seen"]) if row["last_seen"] else None
        status, window = derive_status(json.loads(row["windows"]), last_seen, now)
        result.append({
            "deviceId": row["id"], "name": row["name"], "platform": row["platform"],
            "status": status, "lastSeen": row["last_seen"],
            "currentEvent": window["eventName"] if window else None,
            "windowStart": window["start"] if window else None,
            "pendingUploads": row["pending_uploads"], "appVersion": row["app_version"],
        })
    return result


class StatusEvaluator:
    def __init__(self):
        self._previous = {}

    def evaluate(self, now=None):
        with store.LOCK:
            next_status = {r["deviceId"]: r["status"] for r in recorders(now)}
            for device_id, status in next_status.items():
                if self._previous.get(device_id) != status:
                    store.publish_message(STREAM, {"type": "recorderStatus",
                                                   "deviceId": device_id, "status": status})
            self._previous = next_status
