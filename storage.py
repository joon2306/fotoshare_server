"""Persistent upload sessions and album index."""
from __future__ import annotations

import ctypes
import hashlib
import json
import math
import os
import re
import secrets
import shutil
import sqlite3
import threading
import time
import uuid
from contextlib import contextmanager
from datetime import datetime, timedelta, timezone
from pathlib import Path

import av

ROOT = Path(os.environ.get("FOTOSHARE_ROOT", "D:/360booth")).resolve()
ALBUM, TRASH, TMP, THUMBS, REJECTED = (ROOT / p for p in ("album", "trash", ".uploads", ".thumbnails", "rejected"))
DB = ROOT / "fotoshare.sqlite3"
VERSION = "0.4.0"
VIDEO_EXTS = {".mp4", ".mov", ".3gp", ".webm"}
SAFETY_BYTES = 1024**3
LOCK = threading.RLock()
# A bounded pool serializes writes, completion and cleanup for each upload ID.
UPLOAD_LOCKS = [threading.Lock() for _ in range(256)]
SUBSCRIBERS = {}
BLOCK = 1024 * 1024
INSERT_VIDEO = """INSERT INTO videos
    (id,event_name,folder,stored_name,original_name,path,size,checksum,recorded_at,
     uploaded_at,device_id,duration,share_token,thumbnail,media_checked)
    VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)"""


class Problem(Exception):
    def __init__(self, status, reason, **details):
        super().__init__(reason)
        self.status = status
        self.data = {"error": reason, **details}


def timestamp(value):
    parsed = datetime.fromisoformat(value)
    return parsed if parsed.tzinfo else parsed.astimezone()


def now():
    return datetime.now(timezone.utc).isoformat()


def video_time(row):
    try:
        return timestamp(row["recorded_at"] or row["uploaded_at"])
    except ValueError:
        return timestamp(row["uploaded_at"])


@contextmanager
def connection():
    db = sqlite3.connect(DB, timeout=30)
    db.row_factory = sqlite3.Row
    try:
        db.execute("PRAGMA synchronous=FULL")
        db.execute("PRAGMA foreign_keys=ON")
        with db:
            yield db
    finally:
        db.close()


def init():
    for folder in (ALBUM, TRASH, TMP, THUMBS, REJECTED):
        folder.mkdir(parents=True, exist_ok=True)
    # On Windows os.access does not account for all directory ACLs.
    check = ALBUM / f".write-check-{uuid.uuid4().hex}"
    check.touch(exist_ok=False)
    check.unlink()
    with connection() as db:
        db.execute("PRAGMA journal_mode=WAL")
        db.executescript("""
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
        """)
        columns = {row["name"] for row in db.execute("PRAGMA table_info(uploads)")}
        if "upload_key" not in columns:
            # Old installs published this token over the LAN. Device tokens remain valid.
            db.execute("UPDATE settings SET value=? WHERE key='pairing_token'", (secrets.token_urlsafe(32),))
        for name in ("upload_key", "pending"):
            if name not in columns:
                db.execute(f"ALTER TABLE uploads ADD COLUMN {name} TEXT")
        if "media_checked" not in {row["name"] for row in db.execute("PRAGMA table_info(videos)")}:
            db.execute("ALTER TABLE videos ADD COLUMN media_checked INTEGER NOT NULL DEFAULT 0")
        db.execute("CREATE UNIQUE INDEX IF NOT EXISTS upload_keys ON uploads(upload_key)")
        db.execute("CREATE INDEX IF NOT EXISTS video_paths ON videos(path)")
        db.execute("INSERT OR IGNORE INTO settings VALUES ('pairing_token', ?)", (secrets.token_urlsafe(32),))
        db.execute("INSERT OR IGNORE INTO settings VALUES ('server_id', ?)", (uuid.uuid4().hex,))
    cleanup_uploads()
    reconcile_album()


def clean_name(name, max_length=120):
    safe = re.sub(r'[<>:"/\\|?*\x00-\x1f\x7f]', "_", name).strip()[:max_length].rstrip(" .")
    if re.fullmatch(r"(?i)(CON|PRN|AUX|NUL|COM[1-9¹²³]|LPT[1-9¹²³])", safe.split(".")[0].rstrip()):
        safe = "_" + safe
    return safe or "_"


def publish(folder, kind, video_id):
    publish_message(folder.casefold(), {"type": kind, "videoId": video_id})


def publish_message(key, message):
    payload = json.dumps(message)
    with LOCK:
        for signal, messages in SUBSCRIBERS.get(key, []):
            messages.append(payload)
            signal.set()


def hash_file(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def inspect_video(path, ext, video_id):
    thumbnail = THUMBS / f"{video_id}.jpg"
    try:
        # Treat the input as a local file and limit FFmpeg protocols to file I/O.
        with path.open("rb") as stream, av.open(stream, options={"protocol_whitelist": "file"}) as media:
            formats = set(media.format.name.split(","))
            if not formats.intersection({"webm"} if ext == ".webm" else {"mov", "mp4", "3gp"}):
                raise Problem(415, "unsupported_media_type", detail=f"Detected container: {media.format.name}")
            video = next((s for s in media.streams.video if not (s.disposition & s.disposition.attached_pic)), None)
            if video is None:
                raise Problem(415, "no_video_stream", detail="The container has no video stream")
            duration = float(video.duration * video.time_base) if video.duration is not None and video.time_base else None
            if not duration and media.duration is not None:
                duration = media.duration / av.time_base
            try:
                frame = next(media.decode(video))
                image = frame.to_image()
                image.thumbnail((480, 360))
                image.save(thumbnail, "JPEG", quality=85)
            except (av.error.FFmpegError, OSError, ImportError, StopIteration, ValueError):
                thumbnail.unlink(missing_ok=True)
                thumbnail = None
            return duration if duration and math.isfinite(duration) else None, thumbnail
    except av.error.FFmpegError as exc:
        raise Problem(415, "unreadable_container", detail=str(exc)) from exc


def part_path(uid):
    return TMP / f"{uid}.part"


def validate_upload(data, device):
    event = data.get("eventName")
    filename = data.get("fileName", "video.mp4")
    checksum = data.get("sha256")
    total = data.get("size")
    if (not isinstance(event, str) or not event.strip() or len(event) > 512
            or not isinstance(filename, str) or not filename or not isinstance(checksum, str)
            or not re.fullmatch(r"[0-9a-fA-F]{64}", checksum) or type(total) is not int
            or total < 1 or total > 2**63 - 1):
        raise Problem(400, "invalid_upload_metadata")
    filename = filename.replace("\\", "/").rsplit("/", 1)[-1]
    if Path(filename).suffix.lower() not in VIDEO_EXTS:
        raise Problem(415, "unsupported_media_type")
    recorded = data.get("recordedAt")
    if recorded is not None:
        try:
            recorded = timestamp(recorded).isoformat()
        except (TypeError, ValueError, OverflowError) as exc:
            raise Problem(400, "invalid_recorded_at") from exc
    explicit, media = data.get("idempotencyKey"), data.get("mediaId")
    for identifier in (explicit, media):
        if identifier is not None and (type(identifier) not in (str, int) or len(str(identifier)) > 512):
            raise Problem(400, "invalid_upload_metadata")
    if explicit not in (None, ""):
        identity = ("key", str(explicit))
    elif media not in (None, ""):
        identity = ("media", str(media))
    else:
        identity = ("checksum", event.strip().casefold(), checksum.lower())
    key = json.dumps((device, *identity), separators=(",", ":"))
    return event.strip(), filename, total, checksum.lower(), recorded, key


def start_upload(data, device):
    event, filename, total, checksum, recorded, key = validate_upload(data, device)
    with LOCK, connection() as db:
        existing = db.execute("SELECT video_id FROM idempotency WHERE key=?", (key,)).fetchone()
        if existing:
            check_rejection(db, existing["video_id"], device)
            return None, existing["video_id"], False
        # The old server stored only device + original filename. Reuse a legacy
        # video only when the actual content and event match as well.
        legacy = db.execute("""
            SELECT v.id FROM videos v JOIN idempotency i ON i.video_id=v.id
            WHERE i.key=? AND v.checksum=? AND v.device_id=? AND v.size=? AND lower(v.event_name)=lower(?)
        """, (f"{device}:{filename}", checksum, device, total, event)).fetchone()
        if legacy:
            db.execute("INSERT INTO idempotency VALUES (?,?)", (key, legacy["id"]))
            return None, legacy["id"], False
        row = db.execute("SELECT * FROM uploads WHERE upload_key=?", (key,)).fetchone()
        if row:
            if (row["total"], row["checksum"]) != (total, checksum):
                raise Problem(409, "idempotency_conflict")
            return row["id"], None, False
        legacy_upload = db.execute("""
            SELECT id FROM uploads WHERE upload_key IS NULL AND device_id=? AND
            lower(event_name)=lower(?) AND original_name=? AND total=? AND checksum=?
            ORDER BY updated_at DESC LIMIT 1
        """, (device, event, filename, total, checksum)).fetchone()
        if legacy_upload:
            db.execute("UPDATE uploads SET upload_key=? WHERE id=?", (key, legacy_upload["id"]))
            return legacy_upload["id"], None, False
        if not ALBUM.is_dir():
            raise Problem(503, "album_unavailable")
        if shutil.disk_usage(ROOT).free < total + SAFETY_BYTES:
            raise Problem(507, "insufficient_storage")
        uid = uuid.uuid4().hex
        part_path(uid).touch(exist_ok=False)
        db.execute("""INSERT INTO uploads
            (id,device_id,event_name,original_name,total,checksum,recorded_at,updated_at,upload_key)
            VALUES (?,?,?,?,?,?,?,?,?)""", (uid, device, event, filename, total, checksum, recorded, now(), key))
        return uid, None, True


def upload_lock(uid):
    return UPLOAD_LOCKS[hash(uid) % len(UPLOAD_LOCKS)]


def upload_row(uid, device):
    with connection() as db:
        row = db.execute("""SELECT uploads.*, devices.name AS device_name FROM uploads
                            LEFT JOIN devices ON devices.id=uploads.device_id
                            WHERE uploads.id=? AND uploads.device_id=?""", (uid, device)).fetchone()
    if row is None:
        raise Problem(404, "upload_not_found")
    return row


def received_bytes(row):
    if row["pending"]:
        return row["total"]
    path = part_path(row["id"])
    return path.stat().st_size if path.exists() else 0


def append_chunk(row, offset, size, source):
    received = received_bytes(row)
    if offset != received or row["pending"]:
        raise Problem(409, "offset_mismatch", receivedBytes=received)
    if size > row["total"] - received:
        raise Problem(413, "upload_too_large")
    with part_path(row["id"]).open("ab") as target:
        try:
            remaining = size
            while remaining:
                block = source.read1(min(BLOCK, remaining))
                if not block:
                    raise Problem(400, "incomplete_request_body")
                target.write(block)
                remaining -= len(block)
        finally:
            target.flush()
            os.fsync(target.fileno())
            with connection() as db:
                db.execute("UPDATE uploads SET received=?,updated_at=? WHERE id=?",
                           (target.tell(), now(), row["id"]))
    return received + size


def pending_path(pending):
    return pending["path"] if isinstance(pending, dict) else pending[4]


def rejection_sidecar(dest):
    return dest.with_name(dest.name + ".json")


def choose_destination(row, root=None):
    root = ALBUM if root is None else root
    safe = clean_name(row["event_name"])
    if root == REJECTED:
        safe = next((p.name for p in ALBUM.iterdir() if p.is_dir() and p.name.casefold() == safe.casefold()), safe)
    folder = next((p for p in root.iterdir() if p.is_dir() and p.name.casefold() == safe.casefold()), root / safe)
    if folder.resolve().parent != root:
        raise Problem(409, "invalid_album_folder")
    folder.mkdir(exist_ok=True)
    original = Path(row["original_name"])
    stamp = video_time({"recorded_at": row["recorded_at"], "uploaded_at": now()}).strftime("%Y-%m-%d_%H-%M-%S")
    stem = f"{stamp}_{clean_name(original.stem, 80)}"
    ext = original.suffix.lower()
    dest = folder / f"{stem}{ext}"
    with connection() as db:
        reserved = {pending_path(json.loads(r["pending"])).casefold()
                    for r in db.execute("SELECT pending FROM uploads WHERE pending IS NOT NULL")}
    suffix = 2
    while dest.exists() or (root == REJECTED and rejection_sidecar(dest).exists()) or str(dest).casefold() in reserved:
        dest = folder / f"{stem}_{suffix}{ext}"
        suffix += 1
    return dest


def move_without_overwrite(source, dest):
    if os.name == "nt":
        # MOVEFILE_WRITE_THROUGH, with no replacement flag.
        move = ctypes.WinDLL("kernel32", use_last_error=True).MoveFileExW
        move.argtypes = (ctypes.c_wchar_p, ctypes.c_wchar_p, ctypes.c_ulong)
        if not move(str(source), str(dest), 8):
            raise ctypes.WinError(ctypes.get_last_error())
    else:
        os.link(source, dest)
        directory = os.open(dest.parent, os.O_RDONLY)
        try:
            os.fsync(directory)
        finally:
            os.close(directory)
        source.unlink()


def check_rejection(db, uid, device):
    row = db.execute("SELECT reason FROM rejections WHERE id=? AND device_id=?", (uid, device)).fetchone()
    if row:
        raise Problem(415, row["reason"], rejected=True)


def record_completion(db, row):
    key = row["upload_key"]
    if key is None:
        key = json.dumps((row["device_id"], "checksum", row["event_name"].strip().casefold(), row["checksum"]),
                         separators=(",", ":"))
    db.execute("INSERT OR IGNORE INTO idempotency VALUES (?,?)", (key, row["id"]))
    db.execute("DELETE FROM uploads WHERE id=?", (row["id"],))


def save_pending(uid, pending):
    with connection() as db:
        db.execute("UPDATE uploads SET pending=? WHERE id=?", (json.dumps(pending), uid))


def reset_pending(uid):
    with connection() as db:
        db.execute("UPDATE uploads SET pending=NULL,received=0 WHERE id=?", (uid,))
    raise Problem(409, "upload_incomplete")


def finish_rejection(row, pending):
    uid = row["id"]
    source, dest = part_path(uid), Path(pending["path"])
    metadata = pending["metadata"]
    staged = TMP / f"{uid}.rejected.json"
    if source.exists():
        if dest.exists() and source.samefile(dest):
            source.unlink()
        else:
            if dest.exists() or rejection_sidecar(dest).exists():
                dest = choose_destination(row, REJECTED)
                pending["path"] = str(dest)
                save_pending(uid, pending)
            move_without_overwrite(source, dest)
    elif not dest.is_file():
        staged.unlink(missing_ok=True)
        reset_pending(uid)
    sidecar = rejection_sidecar(dest)
    existing = None
    damaged = False
    if sidecar.exists():
        try:
            existing = json.loads(sidecar.read_text(encoding="utf-8"))
        except ValueError as exc:
            damaged = True
            print(f"Repairing damaged rejection metadata {sidecar}: {exc}", flush=True)
    if existing == metadata:
        staged.unlink(missing_ok=True)
    else:
        with staged.open("w", encoding="utf-8") as stream:
            json.dump(metadata, stream, ensure_ascii=False, indent=2)
            stream.write("\n")
            stream.flush()
            os.fsync(stream.fileno())
        if damaged:
            os.replace(staged, sidecar)
        else:
            move_without_overwrite(staged, sidecar)
    with connection() as db:
        db.execute("INSERT INTO rejections VALUES (?,?,?)", (uid, row["device_id"], metadata["reason"]))
        record_completion(db, row)
    return 415, {"error": metadata["reason"], "rejected": True}


def finish_pending(row):
    pending = json.loads(row["pending"])
    if isinstance(pending, dict):
        return finish_rejection(row, pending)
    video = pending
    source, dest = part_path(row["id"]), Path(video[4])
    if source.exists():
        if dest.exists():
            if not source.samefile(dest):
                # A manual copy took the reserved filename before publication.
                dest = choose_destination(row)
                video[1], video[2], video[4] = dest.parent.name, dest.name, str(dest)
                save_pending(row["id"], video)
                move_without_overwrite(source, dest)
            else:
                source.unlink()
        else:
            move_without_overwrite(source, dest)
    elif not dest.is_file():
        # Neither side of the move survived. Let the client resume from byte zero.
        reset_pending(row["id"])
    with connection() as db:
        db.execute(INSERT_VIDEO, (row["id"], *video, 1))
        if row["upload_key"] is None:
            db.execute("INSERT OR IGNORE INTO idempotency VALUES (?,?)", (f'{row["device_id"]}:{row["original_name"]}', row["id"]))
        record_completion(db, row)
    publish(video[1], "added", row["id"])
    return 201, {"videoId": row["id"], "storedFileName": dest.name, "shareUrl": f"/s/{video[11]}"}


def complete_upload(uid, device):
    with connection() as db:
        check_rejection(db, uid, device)
        video = db.execute("SELECT * FROM videos WHERE id=? AND device_id=?", (uid, device)).fetchone()
    if video:
        return 200, {"videoId": uid, "storedFileName": video["stored_name"], "shareUrl": f"/s/{video['share_token']}"}
    row = upload_row(uid, device)
    rejection = None
    if not row["pending"]:
        source = part_path(uid)
        if received_bytes(row) != row["total"]:
            raise Problem(409, "upload_incomplete")
        if hash_file(source) != row["checksum"]:
            source.unlink(missing_ok=True)
            with connection() as db:
                db.execute("DELETE FROM uploads WHERE id=?", (uid,))
            raise Problem(422, "checksum_mismatch")
        try:
            duration, thumbnail = inspect_video(source, Path(row["original_name"]).suffix.lower(), uid)
        except Problem as exc:
            if exc.status != 415:
                raise
            rejection = exc.data
    with LOCK:
        if rejection:
            dest = choose_destination(row, REJECTED)
            rejected_at = now()
            metadata = {
                "uploadId": uid, "reason": rejection["error"], "detail": rejection["detail"],
                "eventName": row["event_name"], "originalFileName": row["original_name"],
                "deviceId": device, "deviceName": row["device_name"], "size": row["total"],
                "sha256": row["checksum"], "recordedAt": row["recorded_at"],
                "uploadedAt": row["updated_at"], "rejectedAt": rejected_at, "serverVersion": VERSION,
            }
            save_pending(uid, {"path": str(dest), "metadata": metadata})
            row = upload_row(uid, device)
        elif not row["pending"]:
            dest = choose_destination(row)
            video = (row["event_name"], dest.parent.name, dest.name, row["original_name"], str(dest),
                     row["total"], row["checksum"], row["recorded_at"], now(), device, duration,
                     secrets.token_urlsafe(24), str(thumbnail) if thumbnail else None)
            save_pending(uid, video)
            row = upload_row(uid, device)
        return finish_pending(row)


def delete_video(uid):
    with LOCK, connection() as db:
        row = db.execute("SELECT * FROM videos WHERE id=?", (uid,)).fetchone()
        if not row:
            raise Problem(404, "not_found")
        target = TRASH / row["folder"]
        target.mkdir(exist_ok=True)
        dest = target / row["stored_name"]
        if dest.exists():
            dest = target / f"{uuid.uuid4().hex}_{dest.name}"
        for attempt in range(3):
            try:
                move_without_overwrite(Path(row["path"]), dest)
                break
            except FileNotFoundError:
                if not Path(row["path"]).exists():
                    break
                raise
            except PermissionError as exc:
                if attempt == 2:
                    raise Problem(409, "video_in_use") from exc
                time.sleep(0.1)
        remove_video(db, row)
    publish(row["folder"], "deleted", uid)


def remove_video(db, row):
    db.execute("DELETE FROM videos WHERE id=?", (row["id"],))
    # Keep the completed upload identity so a Saver retry cannot undo deletion.
    if row["thumbnail"]:
        try:
            Path(row["thumbnail"]).unlink(missing_ok=True)
        except OSError as exc:
            print(f"Could not remove thumbnail for {row['id']}: {exc}")


def reconcile_album():
    changes = []
    with LOCK, connection() as db:
        pending = {pending_path(json.loads(r["pending"]))
                   for r in db.execute("SELECT pending FROM uploads WHERE pending IS NOT NULL")}
        indexed = {r["path"]: r for r in db.execute("SELECT * FROM videos")}
        for row in indexed.values():
            if not Path(row["path"]).is_file():
                remove_video(db, row)
                changes.append((row["folder"], "deleted", row["id"]))
        for folder in ALBUM.iterdir():
            if not folder.is_dir() or folder.resolve().parent != ALBUM:
                continue
            display = next((r["event_name"] for r in indexed.values() if r["folder"].casefold() == folder.name.casefold()), folder.name)
            for path in folder.iterdir():
                if (not path.is_file() or path.is_symlink() or path.suffix.lower() not in VIDEO_EXTS
                        or str(path) in pending):
                    continue
                try:
                    stat = path.stat()
                except FileNotFoundError:
                    continue
                recorded = datetime.fromtimestamp(stat.st_mtime, timezone.utc).isoformat()
                old = indexed.get(str(path))
                if old:
                    if not old["device_id"] and (old["size"], old["recorded_at"]) != (stat.st_size, recorded):
                        db.execute("""UPDATE videos SET size=?,recorded_at=?,checksum='',
                                      thumbnail=NULL,duration=NULL,media_checked=0 WHERE id=?""",
                                   (stat.st_size, recorded, old["id"]))
                    continue
                uid = uuid.uuid4().hex
                db.execute(INSERT_VIDEO,
                           (uid, display, folder.name, path.name, path.name, str(path), stat.st_size, "",
                            recorded, now(), None, None, secrets.token_urlsafe(24), None, 0))
                changes.append((folder.name, "added", uid))
    for change in changes:
        publish(*change)


def enrich_video():
    with connection() as db:
        row = db.execute("SELECT * FROM videos WHERE media_checked=0 ORDER BY uploaded_at LIMIT 1").fetchone()
    if not row:
        return
    path = Path(row["path"])
    duration, thumbnail = None, None
    checksum = row["checksum"]
    try:
        if not checksum:
            checksum = hash_file(path)
    except OSError:
        pass
    try:
        duration, thumbnail = inspect_video(path, path.suffix.lower(), row["id"])
    except (Problem, OSError):
        pass
    with LOCK, connection() as db:
        result = db.execute("""UPDATE videos SET checksum=?,duration=?,thumbnail=?,media_checked=1
                               WHERE id=? AND size=? AND recorded_at IS ?""",
                            (checksum, duration, str(thumbnail) if thumbnail else None,
                             row["id"], row["size"], row["recorded_at"]))
        if thumbnail and not result.rowcount:
            thumbnail.unlink(missing_ok=True)


def cleanup_uploads():
    cutoff = datetime.now(timezone.utc) - timedelta(hours=24)
    with connection() as db:
        rows = db.execute("SELECT id,device_id FROM uploads").fetchall()
    for candidate in rows:
        uid, device = candidate
        lock = upload_lock(uid)
        if not lock.acquire(blocking=False):
            continue
        try:
            with LOCK:
                row = upload_row(uid, device)
                if row["pending"]:
                    finish_pending(row)
                    continue
                # Earlier versions could leave a verified file between two moves.
                verified = TMP / f"{uid}.verified"
                path = part_path(uid)
                if verified.is_file() and not path.exists():
                    verified.rename(path)
                activity = timestamp(row["updated_at"])
                if path.exists():
                    activity = max(activity, datetime.fromtimestamp(path.stat().st_mtime, timezone.utc))
                if activity < cutoff:
                    path.unlink(missing_ok=True)
                    (TMP / f"{uid}.rejected.json").unlink(missing_ok=True)
                    (THUMBS / f"{uid}.jpg").unlink(missing_ok=True)
                    with connection() as db:
                        db.execute("DELETE FROM uploads WHERE id=?", (uid,))
        except (OSError, Problem) as exc:
            print(f"Upload maintenance for {uid}: {exc}")
        finally:
            lock.release()
    with LOCK, connection() as db:
        active = {r["id"] for r in db.execute("SELECT id FROM uploads")}
        for path in TMP.iterdir():
            if path.name.endswith(".rejected.json"):
                uid = path.name.removesuffix(".rejected.json")
            elif path.suffix in {".part", ".verified"}:
                uid = path.stem
            else:
                continue
            if uid not in active:
                if datetime.fromtimestamp(path.stat().st_mtime, timezone.utc) < cutoff:
                    path.unlink(missing_ok=True)

