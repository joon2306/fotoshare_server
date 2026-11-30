"""Offline Fotoshare server. Run with: python server.py"""
from __future__ import annotations

import errno
import html
import io
import json
import os
import re
import secrets
import shutil
import socket
import sqlite3
import threading
import unicodedata
import uuid
from collections import defaultdict
from contextlib import closing
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, quote, unquote, urlsplit

import qrcode

import booth_network
import recorder_status
import storage as store

HOST = os.environ.get("FOTOSHARE_HOST", "0.0.0.0")
PORT = int(os.environ.get("FOTOSHARE_PORT", "8080"))
VERSION = store.VERSION
STORAGE_RETRY_SECONDS = 5
SINGLE_DRAIN_LIMIT = 16 * 1024 * 1024
VIDEO_TYPES = {".mp4": "video/mp4", ".mov": "video/quicktime", ".3gp": "video/3gpp", ".webm": "video/webm"}
ADMIN_NONCE = secrets.token_urlsafe(32)
OFFLINE_PAGE = """
<!doctype html><html lang="en"><meta charset="utf-8">{head}
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>{title}</title>
<style>
body{{font:16px system-ui;max-width:700px;margin:2rem auto;padding:0 1rem}}
video{{width:100%;background:#111}} img{{max-width:100%;height:auto}}
a.download{{display:block;padding:1rem;background:#1769aa;color:white;text-align:center;border-radius:8px;margin-top:1rem}}
li{{margin:0.5rem 0}} form{{display:inline}}
.recorder-warning{{color:#a62020;font-weight:bold}}
</style><main>{body}</main></html>
"""


def route(method):
    def run(self):
        try:
            path = urlsplit(self.path)
            parts = [unquote(segment) for segment in path.path.strip("/").split("/") if segment]
            if not self.server.storage_ready and parts != ["api", "health"]:
                raise store.Problem(503, "album_unavailable")
            method(self, parts, parse_qs(path.query, keep_blank_values=True))
        except store.Problem as exc:
            if not self.response_started:
                self.send_json(exc.status, exc.data)
        except (ConnectionError, TimeoutError):
            return
        except OSError as exc:
            self.log_error("%r", exc)
            if not self.response_started:
                if exc.errno == errno.ENOSPC:
                    self.send_json(507, {"error": "insufficient_storage"})
                else:
                    self.send_json(500, {"error": "internal_error"})
        except Exception as exc:
            self.log_error("%r", exc)
            if not self.response_started:
                self.send_json(500, {"error": "internal_error"})
    return run


def number(value, error, minimum=0, maximum=2**63 - 1):
    if not isinstance(value, str) or not re.fullmatch(r"[0-9]{1,19}", value):
        raise store.Problem(400, error)
    result = int(value)
    if not minimum <= result <= maximum:
        raise store.Problem(400, error)
    return result


def thumbnail_url(video):
    return f"/api/thumbnail/{video['id']}" if video["thumbnail"] else None


def media_url(video, kind):
    return f"/api/{kind}/{video['id']}"


class Handler(BaseHTTPRequestHandler):
    server_version = "Fotoshare/" + VERSION
    timeout = 60
    response_started = False

    def send_response(self, code, message=None):
        self.response_started = True
        super().send_response(code, message)

    def send_bytes(self, status, data, content_type, headers=None):
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(data)))
        for key, value in (headers or {}).items():
            self.send_header(key, value)
        self.end_headers()
        self.wfile.write(data)

    def send_json(self, status, data, headers=None):
        self.send_bytes(status, json.dumps(data, ensure_ascii=False).encode(), "application/json; charset=utf-8", headers)

    def no_content(self, headers=None):
        self.send_response(204)
        for key, value in (headers or {}).items():
            self.send_header(key, value)
        self.end_headers()

    def send_page(self, title, body, private=False, refresh=False):
        head = '<meta http-equiv="refresh" content="30">' if refresh else ""
        page = OFFLINE_PAGE.format(title=html.escape(title), body=body, head=head)
        headers = {"Cache-Control": "no-store", "X-Frame-Options": "DENY"} if private else None
        self.send_bytes(200, page.encode(), "text/html; charset=utf-8", headers)

    def content_length(self):
        return number(self.headers.get("Content-Length"), "invalid_content_length")

    def small_body(self, required_type, limit=16384, too_large=413):
        if self.headers.get_content_type() != required_type:
            raise store.Problem(415, "unsupported_content_type")
        length = self.content_length()
        if length > limit:
            raise store.Problem(too_large, "request_too_large")
        return self.rfile.read(length)

    def json_body(self):
        return self.parse_json(self.small_body("application/json"))

    @staticmethod
    def parse_json(data):
        try:
            result = json.loads(data)
        except (ValueError, UnicodeError, RecursionError) as exc:
            raise store.Problem(400, "invalid_json") from exc
        if not isinstance(result, dict):
            raise store.Problem(400, "invalid_json")
        return result

    def require_device(self):
        scheme, _, token = self.headers.get("Authorization", "").partition(" ")
        if scheme.lower() != "bearer" or not token.strip():
            raise store.Problem(401, "unauthorized")
        with store.connection() as db:
            row = db.execute("SELECT id FROM devices WHERE token=?", (token.strip(),)).fetchone()
        if not row:
            raise store.Problem(401, "unauthorized")
        return row["id"]

    def require_local(self):
        host = self.headers.get("Host", "")
        allowed_hosts = ("localhost", "127.0.0.1", "[::1]")
        if (self.client_address[0] not in ("127.0.0.1", "::1")
                or host not in (*allowed_hosts, *(f"{name}:{self.server.server_port}" for name in allowed_hosts))):
            raise store.Problem(403, "local_only")
        origin = self.headers.get("Origin")
        if (origin and origin != f"http://{host}") or self.headers.get("Sec-Fetch-Site") == "cross-site":
            raise store.Problem(403, "local_only")

    def pairing_details(self):
        address = booth_network.local_ip(HOST)
        if not address:
            raise store.Problem(503, "booth_address_unavailable")
        with store.connection() as db:
            settings = dict(db.execute("SELECT key,value FROM settings WHERE key IN ('pairing_token','server_id')"))
        return {"address": f"http://{address}:{self.server.server_port}",
                "pairingToken": settings["pairing_token"], "serverId": settings["server_id"]}

    @route
    def do_GET(self, parts, query):
        match parts:
            case ["api", "health"]:
                writable = self.server.storage_ready and store.ALBUM.is_dir() and os.access(store.ALBUM, os.W_OK)
                try:
                    free = shutil.disk_usage(store.ROOT).free
                except OSError:
                    free = 0
                self.send_json(200, {"version": VERSION, "freeBytes": free, "albumWritable": writable})
            case ["api", "pairing"]:
                self.require_local()
                self.send_json(200, self.pairing_details(), {"Cache-Control": "no-store"})
            case ["pair"]:
                self.require_local()
                self.pairing_page()
            case ["pair", "qr.png"]:
                self.require_local()
                qr = qrcode.make(json.dumps(self.pairing_details(), separators=(",", ":")))
                with io.BytesIO() as image:
                    qr.save(image, format="PNG")
                    self.send_bytes(200, image.getvalue(), "image/png", {"Cache-Control": "no-store"})
            case ["api", "uploads", uid]:
                device = self.require_device()
                with store.upload_lock(uid):
                    row = store.upload_row(uid, device)
                    self.send_json(200, {"received": store.received_bytes(row), "total": row["total"]})
            case ["api", "events"]:
                self.require_device()
                self.events()
            case ["api", "events", event]:
                self.require_device()
                self.videos(event, query)
            case ["api", "subscribe", event]:
                self.require_device()
                self.subscribe(event.casefold())
            case ["api", "devices", "status"]:
                self.require_device()
                self.send_json(200, {"recorders": recorder_status.recorders()}, {"Cache-Control": "no-store"})
            case ["api", "status", "subscribe"]:
                self.require_device()
                self.subscribe(recorder_status.STREAM)
            case ["api", "stream" | "download" as kind, uid]:
                self.serve_video(uid, kind == "download")
            case ["api", "thumbnail", uid]:
                self.serve_thumbnail(uid)
            case ["s" | "v", token]:
                self.share(token)
            case _:
                raise store.Problem(404, "not_found")

    @route
    def do_POST(self, parts, query):
        match parts:
            case ["api", "pair"]:
                self.pair_device()
            case ["api", "devices", "heartbeat"]:
                self.require_device()
                body = self.parse_json(self.small_body("application/json", recorder_status.MAX_BODY, 400))
                with store.LOCK:
                    recorder_status.save(self.require_device(), body)
                    self.server.recorder_evaluator.evaluate()
                self.no_content()
            case ["api", "pairing", "renew"]:
                self.require_local()
                self.send_json(200, {"pairingToken": self.renew()}, {"Cache-Control": "no-store"})
            case ["pair", "manage"]:
                self.require_local()
                self.manage_devices()
            case ["api", "uploads"]:
                self.begin_upload()
            case ["api", "uploads", "single"]:
                self.single_upload()
            case ["api", "uploads", uid, "complete"]:
                device = self.require_device()
                with store.upload_lock(uid):
                    status, result = store.complete_upload(uid, device)
                self.send_json(status, result)
            case _:
                raise store.Problem(404, "not_found")

    @route
    def do_PUT(self, parts, query):
        match parts:
            case ["api", "uploads", uid, "chunks"]:
                device = self.require_device()
                offset = number(self.headers.get("Upload-Offset"), "invalid_upload_offset")
                size = self.content_length()
                with store.upload_lock(uid):
                    row = store.upload_row(uid, device)
                    received = store.append_chunk(row, offset, size, self.rfile)
                self.no_content({"Upload-Offset": str(received)})
            case _:
                raise store.Problem(404, "not_found")

    @route
    def do_DELETE(self, parts, query):
        match parts:
            case ["api", "videos", uid]:
                self.require_device()
                store.delete_video(uid)
                self.no_content()
            case ["api", "devices", device]:
                self.require_local()
                self.remove_device(device)
                self.no_content()
            case _:
                raise store.Problem(404, "not_found")

    def pair_device(self):
        data = self.json_body()
        name, token = data.get("deviceName", "Device"), data.get("pairingToken", "")
        if not isinstance(name, str) or not name.strip() or len(name) > 128:
            raise store.Problem(400, "invalid_device_name")
        if not isinstance(token, str) or not token.isascii():
            raise store.Problem(401, "invalid_pairing_token")
        device, secret = uuid.uuid4().hex, secrets.token_urlsafe(32)
        with store.LOCK, store.connection() as db:
            expected = db.execute("SELECT value FROM settings WHERE key='pairing_token'").fetchone()["value"]
            if not secrets.compare_digest(token, expected):
                raise store.Problem(401, "invalid_pairing_token")
            db.execute("INSERT INTO devices VALUES (?,?,?,?)", (device, name, secret, store.now()))
            server_id = db.execute("SELECT value FROM settings WHERE key='server_id'").fetchone()["value"]
        self.send_json(201, {"deviceId": device, "deviceToken": secret, "serverId": server_id},
                       {"Cache-Control": "no-store"})

    def pairing_page(self):
        with store.connection() as db:
            devices = db.execute("SELECT id,name FROM devices ORDER BY paired_at").fetchall()
        form = f'<form action="/pair/manage" method="post"><input type="hidden" name="nonce" value="{ADMIN_NONCE}">'
        recorders = {r["deviceId"]: r for r in recorder_status.recorders()}
        items = "".join(f'<li>{html.escape(d["name"])}{self.recorder_label(recorders.get(d["id"]))} '
                        f'{form}<button name="remove" value="{html.escape(d["id"], quote=True)}">Remove</button></form></li>'
                        for d in devices)
        address = booth_network.local_ip(HOST)
        qr = ('<p>Scan this code in the Saver or Reader app.</p><img src="/pair/qr.png" alt="Pairing QR code">'
              if address else "<p>Join the booth Wi-Fi to generate a pairing code.</p>")
        self.send_page("Pair a device", f"<h1>Pair a device</h1>{qr}{form}<button>Renew pairing code</button></form>"
                       f"<h2>Paired devices</h2><ul>{items or '<li>No devices paired</li>'}</ul>",
                       private=True, refresh=True)

    @staticmethod
    def recorder_label(recorder):
        if recorder is None:
            return ""
        last_seen = recorder["lastSeen"]
        seen = store.timestamp(last_seen).astimezone().strftime("%H:%M") if last_seen else None
        status = recorder["status"]
        if status == "not_reporting":
            label = f"Not reporting since {seen}" if seen else "Not reporting"
            return f' <span class="recorder-warning">{label}</span>'
        return f" · {status.capitalize()} · Last seen {seen or 'never'}"

    def manage_devices(self):
        data = parse_qs(self.small_body("application/x-www-form-urlencoded").decode("ascii", errors="replace"))
        if data.get("nonce") != [ADMIN_NONCE]:
            raise store.Problem(403, "local_only")
        if "remove" in data:
            self.remove_device(data["remove"][0])
        else:
            self.renew()
        self.send_response(303)
        self.send_header("Location", "/pair")
        self.send_header("Cache-Control", "no-store")
        self.end_headers()

    @staticmethod
    def renew():
        token = secrets.token_urlsafe(32)
        with store.LOCK, store.connection() as db:
            db.execute("UPDATE settings SET value=? WHERE key='pairing_token'", (token,))
        return token

    @staticmethod
    def remove_device(device):
        with store.LOCK, store.connection() as db:
            db.execute("DELETE FROM devices WHERE id=?", (device,))

    def begin_upload(self):
        device = self.require_device()
        uid, video_id, created = store.start_upload(self.json_body(), device)
        if video_id:
            self.send_json(200, {"videoId": video_id, "alreadyUploaded": True})
            return
        with store.upload_lock(uid):
            try:
                received = store.received_bytes(store.upload_row(uid, device))
            except store.Problem as exc:
                # Completion may have committed between finding and locking the session.
                if exc.status != 404:
                    raise
                with store.connection() as db:
                    store.check_rejection(db, uid, device)
                    video = db.execute("SELECT video_id FROM idempotency WHERE video_id=?", (uid,)).fetchone()
                if not video:
                    raise
                self.send_json(200, {"videoId": uid, "alreadyUploaded": True})
                return
        self.send_json(201 if created else 200, {"uploadId": uid, "receivedBytes": received,
                                                  "chunkUrl": f"/api/uploads/{uid}/chunks"})

    def single_upload(self):
        device = self.require_device()
        if self.headers.get_content_type() != "application/octet-stream":
            raise store.Problem(415, "unsupported_content_type")
        size = self.content_length()
        metadata = self.parse_json(self.headers.get("Upload-Metadata", ""))
        if "size" in metadata and metadata["size"] != size:
            raise store.Problem(400, "invalid_upload_metadata")
        metadata["size"] = size
        reading = False
        try:
            uid, video_id, _ = store.start_upload(metadata, device)
            if video_id:
                status, result = 200, {"videoId": video_id, "alreadyUploaded": True}
            else:
                with store.upload_lock(uid):
                    try:
                        row = store.upload_row(uid, device)
                    except store.Problem as exc:
                        if exc.status != 404:
                            raise
                    else:
                        received = store.received_bytes(row)
                        if received < size:
                            # A single-request retry sends the entire file from byte zero.
                            store.part_path(uid).unlink(missing_ok=True)
                            reading = True
                            store.append_chunk(row, 0, size, self.rfile)
                    status, result = store.complete_upload(uid, device)
        except store.Problem:
            if not reading and size <= SINGLE_DRAIN_LIMIT:
                self.rfile.read(size)
            raise
        if not reading and size <= SINGLE_DRAIN_LIMIT:
            self.rfile.read(size)
        self.send_json(status, result)

    def events(self):
        with store.connection() as db:
            rows = db.execute("SELECT * FROM videos ORDER BY uploaded_at,id").fetchall()
        grouped = defaultdict(list)
        for row in rows:
            grouped[row["folder"].casefold()].append(row)
        events = []
        for event, videos in grouped.items():
            latest = max(videos, key=store.video_time)
            cover = max((v for v in videos if v["thumbnail"]), key=store.video_time, default=None)
            events.append((store.video_time(latest), {
                "id": event, "name": videos[0]["event_name"], "videoCount": len(videos),
                "latestVideoAt": store.video_time(latest).isoformat(),
                "coverThumbnailUrl": thumbnail_url(cover) if cover else None,
            }))
        events.sort(key=lambda event: event[0], reverse=True)
        self.send_json(200, {"events": [data for _, data in events]}, {"Cache-Control": "no-store"})

    def videos(self, event, query):
        offset = number(query.get("offset", query.get("pageToken", ["0"]))[0], "invalid_offset")
        limit = min(200, number(query.get("limit", ["50"])[0], "invalid_limit", minimum=1))
        after = None
        if "addedAfter" in query:
            try:
                after = store.timestamp(query["addedAfter"][0])
            except (ValueError, OverflowError) as exc:
                raise store.Problem(400, "invalid_added_after") from exc
        with store.connection() as db:
            # SQLite's built-in NOCASE covers ASCII only.
            db.create_function("casefold", 1, str.casefold, deterministic=True)
            rows = db.execute("SELECT * FROM videos WHERE casefold(folder)=?", (event.casefold(),)).fetchall()
        if not rows:
            if not any(p.is_dir() and p.name.casefold() == event.casefold() for p in store.ALBUM.iterdir()):
                raise store.Problem(404, "not_found")
        if after is not None:
            rows = [r for r in rows if store.timestamp(r["uploaded_at"]) > after]
        rows.sort(key=lambda r: (store.video_time(r), r["id"]), reverse=True)
        page = [{
            "id": r["id"], "eventName": r["event_name"], "recordedAt": r["recorded_at"], "duration": r["duration"],
            "size": r["size"], "thumbnailUrl": thumbnail_url(r), "streamUrl": media_url(r, "stream"),
            "downloadUrl": media_url(r, "download"), "shareUrl": f"/s/{r['share_token']}",
        } for r in rows[offset:offset + limit]]
        self.send_json(200, {"videos": page, "nextPageToken": str(offset + limit) if offset + limit < len(rows) else None},
                       {"Cache-Control": "no-store"})

    def get_video(self, uid):
        with store.connection() as db:
            row = db.execute("SELECT * FROM videos WHERE id=?", (uid,)).fetchone()
        if row is None:
            raise store.Problem(404, "not_found")
        return row

    def serve_video(self, uid, download):
        row = self.get_video(uid)
        path = Path(row["path"])
        try:
            stream = path.open("rb")
        except FileNotFoundError as exc:
            raise store.Problem(404, "not_found") from exc
        with stream:
            size = os.fstat(stream.fileno()).st_size
            start, end, status = 0, size - 1, 200
            if self.headers.get("Range") is not None:
                match = re.fullmatch(r"bytes=([0-9]{0,19})-([0-9]{0,19})", self.headers["Range"].strip())
                if match and (match[1] or match[2]):
                    start = int(match[1]) if match[1] else max(0, size - int(match[2]))
                    if match[1] and match[2]:
                        end = min(end, int(match[2]))
                if not match or not (match[1] or match[2]) or start > end:
                    self.send_json(416, {"error": "invalid_range"}, {"Content-Range": f"bytes */{size}"})
                    return
                status = 206
            length = end - start + 1
            self.send_response(status)
            self.send_header("Content-Type", VIDEO_TYPES.get(path.suffix.lower(), "application/octet-stream"))
            self.send_header("Content-Length", str(length))
            self.send_header("Accept-Ranges", "bytes")
            if status == 206:
                self.send_header("Content-Range", f"bytes {start}-{end}/{size}")
            if download:
                stamp = store.video_time(row).strftime("%Y-%m-%d %H-%M")
                event = store.clean_name(row["event_name"])
                filename = f"{event} {stamp}{path.suffix}"
                ascii_event = unicodedata.normalize("NFKD", event).encode("ascii", errors="ignore").decode()
                ascii_event = store.clean_name(ascii_event.replace("%", "_") or "Video")
                ascii_name = f"{ascii_event} {stamp}{path.suffix}"
                self.send_header("Content-Disposition", f'attachment; filename="{ascii_name}"; filename*=UTF-8\'\'{quote(filename, safe="")}')
            self.end_headers()
            stream.seek(start)
            while length:
                chunk = stream.read(min(store.BLOCK, length))
                if not chunk:
                    break
                self.wfile.write(chunk)
                length -= len(chunk)

    def serve_thumbnail(self, uid):
        row = self.get_video(uid)
        if not row["thumbnail"] or not Path(row["path"]).is_file():
            raise store.Problem(404, "thumbnail_unavailable")
        try:
            data = Path(row["thumbnail"]).read_bytes()
        except FileNotFoundError as exc:
            raise store.Problem(404, "thumbnail_unavailable") from exc
        self.send_bytes(200, data, "image/jpeg")

    def share(self, token):
        with store.connection() as db:
            row = db.execute("SELECT * FROM videos WHERE share_token=?", (token,)).fetchone()
        if not row or not Path(row["path"]).is_file():
            self.send_error(404, "This video is no longer available")
            return
        name = html.escape(row["event_name"])
        poster = f' poster="{thumbnail_url(row)}"' if row["thumbnail"] else ""
        self.send_page("Share video", f'<h1>{name}</h1><video controls playsinline preload="metadata"{poster} '
                       f'src="{media_url(row, "stream")}"></video>'
                       f'<a class="download" href="{media_url(row, "download")}">Download</a>'
                       '<p>On iPhone, open Files → Downloads, tap the video, then tap Share → Save Video to move it to Photos. '
                       'You can also ask staff to send it with AirDrop.</p>')

    def subscribe(self, key):
        signal, messages = threading.Event(), []
        subscriber = (signal, messages)
        with store.LOCK:
            store.SUBSCRIBERS.setdefault(key, []).append(subscriber)
        try:
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            self.wfile.write(b": connected\n\n")
            self.wfile.flush()
            while True:
                signal.wait(15)
                with store.LOCK:
                    batch = messages[:]
                    messages.clear()
                    signal.clear()
                for item in batch:
                    self.wfile.write(f"data: {item}\n\n".encode())
                if not batch:
                    self.wfile.write(b": keepalive\n\n")
                self.wfile.flush()
        finally:
            with store.LOCK:
                store.SUBSCRIBERS[key].remove(subscriber)
                if not store.SUBSCRIBERS[key]:
                    del store.SUBSCRIBERS[key]


def maintain(stop):
    while not stop.is_set():
        try:
            store.cleanup_uploads()
            store.reconcile_album()
        except Exception as exc:
            print(f"Album maintenance: {exc}", flush=True)
        stop.wait(15)


def read_metadata(stop):
    while not stop.is_set():
        try:
            store.enrich_video()
        except Exception as exc:
            print(f"Video metadata: {exc}", flush=True)
        stop.wait(1)


def monitor_recorders(http, stop):
    while not stop.is_set():
        try:
            http.recorder_evaluator.evaluate()
        except Exception as exc:
            print(f"Recorder status: {exc}", flush=True)
        stop.wait(30)


def run_storage(http, stop):
    last_error = None
    while not stop.is_set():
        try:
            store.init()
        except (OSError, sqlite3.Error) as exc:
            message = f"Album folder {store.ALBUM} is not writable: {exc}"
            if message != last_error:
                print(message, flush=True)
                last_error = message
            stop.wait(STORAGE_RETRY_SECONDS)
        else:
            break
    if stop.is_set():
        return
    http.storage_ready = True
    port = http.server_port
    print(f"Pair a device on this PC at http://127.0.0.1:{port}/pair", flush=True)
    metadata = threading.Thread(target=read_metadata, args=(stop,), daemon=True)
    with store.connection() as db:
        server_id = db.execute("SELECT value FROM settings WHERE key='server_id'").fetchone()["value"]
    discovery = threading.Thread(target=booth_network.advertise, args=(HOST, port, server_id, stop), daemon=True)
    recorders = threading.Thread(target=monitor_recorders, args=(http, stop), daemon=True)
    metadata.start()
    discovery.start()
    recorders.start()
    maintain(stop)
    metadata.join(timeout=2)
    discovery.join(timeout=2)
    recorders.join(timeout=2)


class HttpServer(ThreadingHTTPServer):
    storage_ready = True
    if os.name == "nt":
        allow_reuse_address = False

    def __init__(self, *args, **kwargs):
        self.recorder_evaluator = recorder_status.StatusEvaluator()
        super().__init__(*args, **kwargs)

    def server_bind(self):
        if os.name == "nt":
            self.socket.setsockopt(socket.SOL_SOCKET, socket.SO_EXCLUSIVEADDRUSE, 1)
        super().server_bind()


def main():
    try:
        http = HttpServer((HOST, PORT), Handler)
    except OSError as exc:
        raise SystemExit(f"Cannot listen on {HOST}:{PORT}. Check that the port is free. {exc}") from exc
    with closing(http):
        http.storage_ready = False
        port = http.server_port
        print(f"Fotoshare {VERSION} listening on {HOST}:{port} (album: {store.ALBUM})", flush=True)
        stop = threading.Event()
        checks = threading.Thread(target=booth_network.startup_checks, args=(HOST, port), daemon=True)
        storage = threading.Thread(target=run_storage, args=(http, stop), daemon=True)
        checks.start()
        storage.start()
        try:
            http.serve_forever()
        except KeyboardInterrupt:
            pass
        finally:
            stop.set()
            storage.join(timeout=5)


if __name__ == "__main__":
    main()

