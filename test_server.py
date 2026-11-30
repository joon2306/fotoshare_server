"""HTTP and storage regression tests. Run with python -m unittest -v."""
import hashlib
import http.client
import io
import json
import os
import tempfile
import threading
import unittest
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from datetime import datetime
from pathlib import Path
from unittest.mock import patch
from urllib.parse import quote

import av
from PIL import Image

import server
import recorder_status
import storage


def video_bytes(format="mp4", codec="mpeg4"):
    output = io.BytesIO()
    with av.open(output, "w", format=format) as container:
        stream = container.add_stream(codec, rate=10)
        stream.width, stream.height, stream.pix_fmt = 64, 64, "yuv420p"
        for _ in range(3):
            frame = av.VideoFrame.from_image(Image.new("RGB", (64, 64), "blue"))
            for packet in stream.encode(frame):
                container.mux(packet)
        for packet in stream.encode():
            container.mux(packet)
    return output.getvalue()


class ServerTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.video = video_bytes()

    def setUp(self):
        directory = tempfile.TemporaryDirectory(dir=os.environ.get("FOTOSHARE_TEST_TMP", "D:/temp"))
        self.addCleanup(directory.cleanup)
        root = Path(directory.name)
        paths = patch.multiple(storage, ROOT=root, ALBUM=root / "album", TRASH=root / "trash",
                               TMP=root / ".uploads", THUMBS=root / ".thumbnails", REJECTED=root / "rejected",
                               DB=root / "db.sqlite",
                               SAFETY_BYTES=0)
        paths.start()
        self.addCleanup(paths.stop)
        storage.init()
        http = server.HttpServer(("127.0.0.1", 0), server.Handler)
        self.http = http
        self.port = http.server_port
        thread = threading.Thread(target=http.serve_forever, daemon=True)
        thread.start()
        self.addCleanup(http.server_close)
        self.addCleanup(http.shutdown)
        with storage.connection() as db:
            pairing_token = db.execute("SELECT value FROM settings WHERE key='pairing_token'").fetchone()[0]
        self.token = self.pair(pairing_token)

    def request(self, method, path, body=None, headers=None, authenticated=True):
        headers = dict(headers or {})
        if authenticated:
            headers["Authorization"] = f"Bearer {self.token}"
        if isinstance(body, dict):
            headers["Content-Type"] = "application/json"
            body = json.dumps(body)
        with closing(http.client.HTTPConnection("127.0.0.1", self.port, timeout=8)) as conn:
            conn.request(method, path, body, headers)
            response = conn.getresponse()
            data = response.read()
            if response.getheader("Content-Type", "").startswith("application/json"):
                data = json.loads(data)
            return response.status, response.headers, data

    def pair(self, token):
        status, _, data = self.request("POST", "/api/pair", {"pairingToken": token}, authenticated=False)
        self.assertEqual(status, 201)
        return data["deviceToken"]

    def heartbeat(self, **changes):
        return {
            "state": "monitoring", "platform": "ios", "pendingUploads": 3, "appVersion": "1.1.0+5",
            "windows": [{"eventId": "wedding", "eventName": "Smith Wedding",
                         "start": "2026-12-05T18:00:00Z", "end": "2026-12-05T23:30:00Z",
                         "graceEnd": "2026-12-05T23:45:00Z"}],
            **changes,
        }

    def test_heartbeat_auth_storage_and_window_replacement(self):
        endpoint = "/api/devices/heartbeat"
        statuses = "/api/devices/status"
        self.assertEqual(self.request("POST", endpoint, self.heartbeat(), authenticated=False)[0], 401)
        self.assertEqual(self.request("GET", statuses, authenticated=False)[0], 401)
        self.assertEqual(self.request("GET", "/api/status/subscribe", authenticated=False)[0], 401)
        self.assertEqual(self.request("GET", statuses)[2], {"recorders": []})
        invalid = self.heartbeat()
        invalid["windows"][0]["end"] = "2026-12-05T23:30:00"
        self.assertEqual(self.request("POST", endpoint, invalid)[0], 400)
        self.assertEqual(self.request("POST", endpoint,
                                      self.heartbeat(windows=self.heartbeat()["windows"] * 101))[0], 400)
        self.assertEqual(self.request("POST", endpoint, self.heartbeat(appVersion="x" * 140000))[0], 400)

        with patch("storage.now", return_value="2026-12-05T19:54:00+00:00"):
            status, headers, body = self.request("POST", endpoint, self.heartbeat())
        self.assertEqual((status, headers.get("Content-Length"), body), (204, None, b""))
        status, headers, data = self.request("GET", statuses)
        self.assertEqual((status, headers.get("Cache-Control")), (200, "no-store"))
        recorder = data["recorders"][0]
        self.assertEqual((recorder["pendingUploads"], recorder["appVersion"], recorder["lastSeen"]),
                         (3, "1.1.0+5", "2026-12-05T19:54:00+00:00"))
        with storage.connection() as db:
            stored = db.execute("SELECT state, windows FROM device_status").fetchone()
            self.assertEqual((stored["state"], json.loads(stored["windows"])[0]["eventId"]),
                             ("monitoring", "wedding"))

        with patch("recorder_status.recorders", return_value=[dict(recorder, status="not_reporting")]):
            page = self.request("GET", "/pair")[2].decode()
        self.assertIn('http-equiv="refresh" content="30"', page)
        self.assertIn('class="recorder-warning">Not reporting since', page)
        self.assertEqual(self.request("POST", endpoint, self.heartbeat(state="idle", windows=[]))[0], 204)
        self.assertEqual(self.request("GET", statuses)[2]["recorders"][0]["currentEvent"], None)
        self.assertEqual(self.request("DELETE", f"/api/devices/{recorder['deviceId']}")[0], 204)
        with storage.connection() as db:
            self.assertEqual(db.execute("SELECT count(*) FROM device_status").fetchone()[0], 0)

    def test_recorder_status_boundaries(self):
        windows = self.heartbeat()["windows"]
        for seen, now, expected in (
            ("19:58", "20:00", "reporting"), ("19:54", "20:00", "not_reporting"),
            (None, "18:06", "not_reporting"), (None, "18:04", "waiting"),
            (None, "17:50", "waiting"), ("23:30", "23:50", "idle"),
            ("19:55", "20:00", "not_reporting"), ("23:40", "23:44", "reporting"),
            ("23:40", "23:45", "idle"),
        ):
            with self.subTest(seen=seen, now=now):
                at = datetime.fromisoformat(f"2026-12-05T{now}:00Z")
                last = datetime.fromisoformat(f"2026-12-05T{seen}:00Z") if seen else None
                self.assertEqual(recorder_status.derive_status(windows, last, at)[0], expected)

    def test_recorder_stream_publishes_exactly_once_per_transition(self):
        now = datetime.fromisoformat("2026-12-05T20:00:00Z")
        with storage.connection() as db:
            device_id = db.execute("SELECT id FROM devices WHERE token=?", (self.token,)).fetchone()[0]
        with patch("storage.now", return_value="2026-12-05T19:58:00Z"):
            recorder_status.save(device_id, self.heartbeat())
        self.http.recorder_evaluator.evaluate(now)
        with closing(http.client.HTTPConnection("127.0.0.1", self.port, timeout=5)) as conn:
            conn.request("GET", "/api/status/subscribe", headers={"Authorization": f"Bearer {self.token}"})
            with conn.getresponse() as stream:
                self.assertEqual(stream.status, 200)
                self.assertEqual(stream.readline(), b": connected\n")
                self.assertEqual(stream.readline(), b"\n")
                later = datetime.fromisoformat("2026-12-05T20:03:00Z")
                with patch("recorder_status.store.publish_message", wraps=storage.publish_message) as publish:
                    self.http.recorder_evaluator.evaluate(later)
                    self.http.recorder_evaluator.evaluate(later)
                    publish.assert_called_once()
                self.assertEqual(json.loads(stream.readline()[6:]), {
                    "type": "recorderStatus", "deviceId": device_id, "status": "not_reporting",
                })
                self.assertEqual(stream.readline(), b"\n")

    def test_server_id_is_stable_and_matches_pairing(self):
        with patch("booth_network.local_ip", return_value="192.168.43.20"):
            qr = self.request("GET", "/api/pairing")[2]
            status, _, pair = self.request("POST", "/api/pair", qr, authenticated=False)
            self.assertEqual((status, pair["serverId"]), (201, qr["serverId"]))
            storage.init()
            self.assertEqual(self.request("GET", "/api/pairing")[2]["serverId"], pair["serverId"])

    def metadata(self, video=None, **options):
        video = self.video if video is None else video
        return {"eventName": "Ana: Party?", "fileName": "video.mp4", "size": len(video),
                "sha256": hashlib.sha256(video).hexdigest(), "recordedAt": "2026-12-05T19:15:00+04:00", **options}

    def start(self, metadata):
        status, _, result = self.request("POST", "/api/uploads", metadata)
        self.assertIn(status, (200, 201))
        return result

    def write_chunk(self, uid, content, offset=0):
        status, headers, data = self.request("PUT", f"/api/uploads/{uid}/chunks", content, {"Upload-Offset": str(offset)})
        self.assertEqual((status, data, headers.get("Content-Length")), (204, b"", None))
        self.assertEqual(int(headers["Upload-Offset"]), offset + len(content))

    def complete(self, uid):
        return self.request("POST", f"/api/uploads/{uid}/complete")

    def upload(self, **options):
        uid = self.start(self.metadata(**options))["uploadId"]
        self.write_chunk(uid, self.video)
        status, _, result = self.complete(uid)
        self.assertEqual(status, 201)
        return result

    def test_concurrent_retries_share_one_session_and_video(self):
        with ThreadPoolExecutor(4) as pool:
            starts = list(pool.map(self.start, [self.metadata(mediaId="camera-7")] * 4))
            uid = starts[0]["uploadId"]
            self.assertEqual({s["uploadId"] for s in starts}, {uid})
            start = len(self.video) // 2
            self.write_chunk(uid, self.video[:start])
            with storage.connection() as db:
                db.execute("UPDATE uploads SET received=0")
            self.assertEqual(self.request("GET", f"/api/uploads/{uid}")[2]["received"], start)
            self.write_chunk(uid, self.video[start:], start)
            completions = list(pool.map(self.complete, [uid] * 4))
        self.assertEqual(sorted(c[0] for c in completions), [200, 200, 200, 201])
        self.assertEqual({c[2]["videoId"] for c in completions}, {uid})
        self.assertEqual(self.start(self.metadata(mediaId="camera-7")), {"videoId": uid, "alreadyUploaded": True})

    def test_gallery_download_share_and_delete(self):
        first = self.upload(mediaId=1)
        second = self.upload(eventName="ana: party?", mediaId=2)
        uid = first["videoId"]
        events = self.request("GET", "/api/events")[2]["events"]
        self.assertEqual(len(events), 1)
        event = events[0]
        self.assertEqual((event["name"], event["videoCount"]), ("Ana: Party?", 2))
        gallery = f"/api/events/{quote(event['id'], safe='')}"
        page = self.request("GET", gallery + "?limit=1")[2]
        self.assertEqual(len(page["videos"]), 1)
        self.assertGreater(page["videos"][0]["duration"], 0)
        self.assertIsNotNone(page["nextPageToken"])
        self.assertEqual(self.request("GET", gallery + "?limit=-1")[0], 400)
        self.assertEqual(self.request("GET", event["coverThumbnailUrl"])[1]["Content-Type"], "image/jpeg")
        status, headers, data = self.request("GET", f"/api/download/{uid}", headers={"Range": "bytes=4-12"})
        self.assertEqual((status, data), (206, self.video[4:13]))
        self.assertIn('filename="Ana_ Party_ 2026-12-05 19-15.mp4"', headers["Content-Disposition"])
        share = self.request("GET", first["shareUrl"], authenticated=False)[2]
        self.assertIn(b"AirDrop", share)
        self.assertIn(b"poster=", share)
        self.assertEqual(self.request("DELETE", f"/api/videos/{uid}", authenticated=False)[0], 401)
        if os.name == "nt":
            with next(storage.ALBUM.glob(f"*/{first['storedFileName']}")).open("rb"):
                self.assertEqual(self.request("DELETE", f"/api/videos/{uid}")[::2], (409, {"error": "video_in_use"}))
        self.assertEqual(self.request("DELETE", f"/api/videos/{uid}")[0], 204)
        self.assertEqual(self.request("GET", first["shareUrl"])[0], 404)
        original_path = next(storage.ALBUM.glob("*/*"))
        original_path.unlink()
        self.assertEqual(self.request("DELETE", f"/api/videos/{second['videoId']}")[0], 204)

    def test_pairing_admin_and_sse(self):
        with patch("booth_network.local_ip", return_value="192.168.43.20"):
            self.assertEqual(self.request("GET", "/api/pairing")[2]["address"], f"http://192.168.43.20:{self.port}")
            qr = self.request("GET", "/pair/qr.png")
            self.assertEqual(qr[0], 200)
            self.assertTrue(qr[2].startswith(b"\x89PNG"))
        for method, path in (("GET", "/api/pairing"), ("POST", "/api/pairing/renew"), ("DELETE", "/api/devices/id")):
            self.assertEqual(self.request(method, path, headers={"Origin": "http://other.example"})[0], 403)
        event = quote("ana_ party_")
        subscription = f"/api/subscribe/{event}"
        for path in ("/api/events", f"/api/events/{event}", subscription):
            self.assertEqual(self.request("GET", path, authenticated=False)[0], 401, path)
        with closing(http.client.HTTPConnection("127.0.0.1", self.port, timeout=5)) as conn:
            conn.request("GET", subscription, headers={"Authorization": f"Bearer {self.token}"})
            with conn.getresponse() as stream:
                self.assertEqual(stream.status, 200)
                self.assertEqual(stream.readline(), b": connected\n")
                self.assertEqual(stream.readline(), b"\n")
                result = self.upload()
                self.assertEqual(json.loads(stream.readline()[6:]), {"type": "added", "videoId": result["videoId"]})
        for path in ("/api/events", f"/api/events/{event}"):
            self.assertEqual(self.request("GET", path)[0], 200, path)
        with storage.connection() as db:
            device = db.execute("SELECT id FROM devices WHERE token=?", (self.token,)).fetchone()[0]
        self.assertEqual(self.request("DELETE", f"/api/devices/{device}", authenticated=False)[0], 204)
        self.assertEqual(self.request("POST", "/api/uploads", self.metadata())[0], 401)

    def test_single_request_validation_and_same_filename(self):
        for fmt, codec in (("mov", "mpeg4"), ("3gp", "mpeg4"), ("webm", "libvpx")):
            with self.subTest(format=fmt):
                data = video_bytes(fmt, codec)
                metadata = self.metadata(data, fileName=f"video.{fmt}")
                status, _, result = self.request("POST", "/api/uploads/single", data, {
                    "Content-Type": "application/octet-stream", "Upload-Metadata": json.dumps(metadata),
                })
                self.assertEqual(status, 201, result)
        first = self.upload()
        modified = self.video + b"\0"
        uid = self.start(self.metadata(modified))["uploadId"]
        self.write_chunk(uid, modified)
        self.assertEqual(self.complete(uid)[0], 201)
        self.assertNotEqual(first["videoId"], uid)
        metadata = self.metadata(mediaId="checksum_mismatch", sha256="0" * 64)
        uid = self.start(metadata)["uploadId"]
        self.write_chunk(uid, self.video)
        self.assertEqual(self.complete(uid)[::2], (422, {"error": "checksum_mismatch"}))
        self.assertFalse(storage.part_path(uid).exists())
        self.assertEqual(list(storage.REJECTED.iterdir()), [])
        self.assertEqual(self.request("POST", "/api/uploads", self.metadata(recordedAt="invalid"))[0], 400)
        self.assertEqual(self.request("POST", "/api/uploads", self.metadata(eventName=" "))[0], 400)

    def test_unreadable_upload_is_preserved_and_retry_returns_rejection(self):
        data = b"unreadable video bytes"
        metadata = self.metadata(data, mediaId="rejected")
        uid = self.start(metadata)["uploadId"]
        self.write_chunk(uid, data)
        rejected = (415, {"error": "unreadable_container", "rejected": True})
        self.assertEqual(self.complete(uid)[::2], rejected)
        folder = storage.REJECTED / "Ana_ Party_"
        video, = folder.glob("*.mp4")
        self.assertEqual(video.read_bytes(), data)
        sidecar = json.loads(video.with_suffix(".mp4.json").read_text(encoding="utf-8"))
        with storage.connection() as db:
            device = db.execute("SELECT id FROM devices WHERE token=?", (self.token,)).fetchone()[0]
        self.assertEqual(sidecar["deviceId"], device)
        self.assertEqual(sidecar["deviceName"], "Device")
        self.assertEqual(sidecar["reason"], "unreadable_container")
        self.assertTrue(sidecar["detail"])
        self.assertEqual(sidecar["originalFileName"], metadata["fileName"])
        for key in ("eventName", "size", "sha256", "recordedAt"):
            self.assertEqual(sidecar[key], metadata[key])
        self.assertEqual(sidecar["serverVersion"], server.VERSION)
        for key in ("uploadedAt", "rejectedAt"):
            storage.timestamp(sidecar[key])
        self.assertEqual(self.request("POST", "/api/uploads", metadata)[::2], rejected)
        self.assertEqual(self.complete(uid)[::2], rejected)
        self.assertEqual(list(storage.TMP.iterdir()), [])
        self.assertEqual(self.request("GET", "/api/events")[2], {"events": []})

    def test_rejected_upload_recovers_after_interrupted_move(self):
        data = b"unreadable video bytes"
        first = self.start(self.metadata(data, mediaId="first"))["uploadId"]
        self.write_chunk(first, data)
        self.assertEqual(self.complete(first)[0], 415)
        uid = self.start(self.metadata(data, mediaId="interrupted"))["uploadId"]
        self.write_chunk(uid, data)
        original = storage.move_without_overwrite

        def interrupted(source, dest):
            original(source, dest)
            if source == storage.part_path(uid):
                storage.rejection_sidecar(dest).write_text("{broken", encoding="utf-8")
                raise OSError("interrupted after rejected video move")

        with patch("storage.move_without_overwrite", side_effect=interrupted):
            self.assertEqual(self.complete(uid)[0], 500)
        storage.init()
        self.assertEqual(self.complete(uid)[0], 415)
        self.assertEqual(list(storage.TMP.iterdir()), [])
        self.assertEqual(len(list(storage.REJECTED.glob("*/*.mp4"))), 2)
        self.assertEqual(len(list(storage.REJECTED.glob("*/*.mp4.json"))), 2)
        for path in storage.REJECTED.glob("*/*.mp4.json"):
            self.assertEqual(json.loads(path.read_text(encoding="utf-8"))["serverVersion"], storage.VERSION)
        self.assertEqual(list(storage.ALBUM.iterdir()), [])

    def test_storage_recovers_when_album_becomes_available(self):
        blocked = storage.ROOT / "blocked"
        blocked.touch()
        self.http.storage_ready = False
        stop = threading.Event()
        discovery = threading.Event()

        def advertise(host, port, server_id, signal):
            discovery.set()

        with patch("storage.ALBUM", blocked), patch("server.STORAGE_RETRY_SECONDS", 0.05), patch(
                "booth_network.advertise", side_effect=advertise):
            worker = threading.Thread(target=server.run_storage, args=(self.http, stop), daemon=True)
            worker.start()
            try:
                self.assertFalse(self.request("GET", "/api/health")[2]["albumWritable"])
                self.assertEqual(self.request("POST", "/api/uploads", self.metadata())[0], 503)
                blocked.unlink()
                self.assertTrue(discovery.wait(3))
                self.assertTrue(self.request("GET", "/api/health")[2]["albumWritable"])
                self.assertEqual(self.request("POST", "/api/uploads", self.metadata())[0], 201)
            finally:
                stop.set()
                worker.join(4)

    def test_restart_after_move_and_manual_scan(self):
        uid = self.start(self.metadata(mediaId="restart"))["uploadId"]
        self.write_chunk(uid, self.video)
        original = storage.move_without_overwrite

        def interrupted(source, dest):
            original(source, dest)
            raise OSError("interrupted after move")

        with patch("storage.move_without_overwrite", side_effect=interrupted):
            self.assertEqual(self.complete(uid)[0], 500)
        storage.init()
        self.assertEqual(self.complete(uid)[0], 200)
        self.assertEqual(self.start(self.metadata(mediaId="restart"))["videoId"], uid)
        self.assertEqual(len(list(storage.ALBUM.glob("*/*"))), 1)
        manual = next(storage.ALBUM.iterdir()) / "manual.mp4"
        manual.write_bytes(self.video)
        storage.reconcile_album()
        storage.enrich_video()
        self.assertEqual(self.request("GET", "/api/events")[2]["events"][0]["videoCount"], 2)
        manual.unlink()
        storage.reconcile_album()
        self.assertEqual(self.request("GET", "/api/events")[2]["events"][0]["videoCount"], 1)

    def test_abandoned_upload_cleanup(self):
        uid = self.start(self.metadata())["uploadId"]
        os.utime(storage.part_path(uid), (1, 1))
        with storage.connection() as db:
            db.execute("UPDATE uploads SET updated_at='2000-01-01T00:00:00+00:00'")
        storage.cleanup_uploads()
        self.assertFalse(storage.part_path(uid).exists())
        self.assertEqual(self.request("GET", f"/api/uploads/{uid}")[0], 404)

    def test_legacy_database_migration(self):
        uid = self.start(self.metadata())["uploadId"]
        first_chunk = self.video[:10]
        self.write_chunk(uid, first_chunk)
        with storage.connection() as db:
            old_token = db.execute("SELECT value FROM settings WHERE key='pairing_token'").fetchone()[0]
            db.execute("DROP INDEX upload_keys")
            db.execute("ALTER TABLE uploads DROP COLUMN upload_key")
            db.execute("ALTER TABLE uploads DROP COLUMN pending")
            db.execute("ALTER TABLE videos DROP COLUMN media_checked")
        storage.init()
        with storage.connection() as db:
            self.assertNotEqual(db.execute("SELECT value FROM settings WHERE key='pairing_token'").fetchone()[0], old_token)
        result = self.start(self.metadata(mediaId="legacy"))
        self.assertEqual((result["uploadId"], result["receivedBytes"]), (uid, len(first_chunk)))
        self.write_chunk(uid, self.video[len(first_chunk):], len(first_chunk))
        self.assertEqual(self.complete(uid)[0], 201)
        self.assertEqual(self.start(self.metadata(mediaId="legacy"))["videoId"], uid)


if __name__ == "__main__":
    unittest.main()

