# Fotoshare server

Run these commands from this directory using Python 3.11 or newer. Install the dependencies before going to the venue. The server runs offline after installation.

```powershell
python -m pip install -r requirements.txt
python server.py
```

The default album root is `D:/360booth` and the default TCP port is `8080`. Set `FOTOSHARE_ROOT` or `FOTOSHARE_PORT` to override them. On a PC with several active adapters, set `FOTOSHARE_INTERFACE` to the adapter name reported by `python -c "import ifaddr; print([(a.name, a.nice_name) for a in ifaddr.get_adapters()])"`.

Open [Pair a device](http://127.0.0.1:8080/pair) on the server PC. The QR encodes `address`, `pairingToken`, and the persistent `serverId`. Devices send the pairing token and their `deviceName` to `POST /api/pair`. The response includes `deviceId`, `deviceToken`, and the same `serverId`. The page shows recorder status and when each recorder last reported, using the PC’s local time. It refreshes every 30 seconds. Staff can renew the QR and remove paired devices there.

The server advertises `_fotoshare._tcp.local.` using mDNS with the persistent server ID in the `id` TXT field. The Windows network profile and firewall checks run in the background. The server reports a port binding failure at launch. If the album is unavailable, upload requests receive 503 and the server retries album initialization every five seconds. Discovery between devices requires a hotspot that forwards multicast and permits communication between connected clients.

## Saver and Reader API

- For resumable uploads, start with `POST /api/uploads` using JSON with `eventName`, `fileName`, `size` in bytes, `sha256`, and optional `recordedAt` in ISO 8601. Send a stable `mediaId` or `idempotencyKey` for each gallery video. If both are absent, the server uses the event and checksum as the identity for that device.
- Send file bytes to the returned `chunkUrl` via PUT with the current `Upload-Offset`. A successful chunk returns 204 and the next offset in that header. After **any** failed chunk, including a timeout, connection reset, or HTTP error, the Saver must call `GET /api/uploads/{id}` and resume from the returned `received` byte count. Finish with `POST /api/uploads/{id}/complete`. A retry can return 200 with the existing session or completed video.
- Use `POST /api/uploads/single` for files up to 16 MiB. On an early response, the server drains request bodies up to that size. Send larger files through the resumable API. For a single request, send `Content-Type: application/octet-stream` and `Content-Length`, and put the same metadata JSON in the `Upload-Metadata` header. Encode non-ASCII JSON characters as Unicode escapes for transport in the header. The server infers `size` if omitted.
- Send the paired device token as `Authorization: Bearer <token>` for uploads, video deletion, the event catalogue, event galleries, and live updates. Guest share, stream, download, and thumbnail links can be opened without a token. A deletion can return 409 with `video_in_use` if Windows is holding the file open.
- The event catalogue returns an `id` and a display `name`. URL-encode the `id` as one path segment in `/api/events/{id}` and `/api/subscribe/{id}`. Resolve relative share links against the current server address.
- A completed upload rejected by video validation returns 415 with `{"error":"<reason>","rejected":true}`. The Saver marks it “Rejected by server” and stops automatic retries. The server keeps the original bytes and a JSON sidecar in `rejected/<event folder>/` and returns the same rejection on subsequent attempts with the same key. The booth owner can move the video into the album to add it manually. With a 422 `checksum_mismatch`, the Saver starts the upload again from byte zero.

### Recorder status

- `POST /api/devices/heartbeat` accepts a paired Saver’s state, pending upload count, app version, platform and complete list of active and upcoming windows. Send an empty `windows` array to clear the schedule. Each window includes `eventId`, `eventName`, `start`, `end`, and `graceEnd`. All times need a timezone. The server accepts up to 100 windows and returns a bodyless 204.
- `GET /api/devices/status` returns a `recorders` array with no caching. A recorder reports as `not_reporting` once five minutes have elapsed both since its window opened and since its last heartbeat. When the only reported activity predates `windowStart`, the Reader can show that the recorder has yet to start for `currentEvent`.
- `GET /api/status/subscribe` is a separate authenticated Server-Sent Events stream. Each status transition sends a JSON message with `type: "recorderStatus"`, `deviceId`, and `status`. Fetch the status snapshot on connection, reconnect, and each transition, with a 30-second poll as fallback.

## Tests

Run `python -m unittest -v` from this directory. Tests put their databases and sample videos under `D:/temp`. Set `FOTOSHARE_TEST_TMP` to use a different existing directory.
