# Fotoshare Server (Tauri desktop app)

A Windows desktop version of the Python server in `../server.py`. It serves the same HTTP API to the Saver and Reader apps, stores videos in the same album folder and database, and adds a staff window for pairing and recorder status.

Existing installs carry over: the default root is still `D:/360booth`, the SQLite schema and migrations are the same, and paired devices keep their tokens.

## What the window shows

- **Pair a device**: the pairing QR code (same contents as the Python `/pair` page), the booth address, and a button to renew the pairing code.
- **Paired devices**: status (reporting, waiting, not reporting, idle), last heartbeat in local time, pending uploads, current event, and a Remove button.
- **Problems**: fatal errors (for example, the port is already in use), album not writable yet, and Windows network and firewall warnings, and missing or unusable FFmpeg tools.
- **Album**: folder and free space.

Closing the staff window hides it in the Windows notification area and keeps uploads running. Click the Fotoshare icon to reopen the window, or choose **Quit Fotoshare Server** from its menu to stop the server.
Opening Fotoshare Server again from the Start menu brings the running server's window forward.

The `/pair` page and `/pair/qr.png` also remain available in a browser on this PC, as in the Python server.

Setup requests administrator approval to allow inbound TCP for the installed Fotoshare executable from the local subnet on every network profile (Private, Public and Domain). Installation is per-user, and the rule covers custom booth ports as well as the default port. Uninstall requests approval to remove the rule for that installation. The Problems panel reports network and firewall issues if Windows declines or overrides the rule. The booth Wi-Fi can stay Public: devices still need the pairing QR code, and guest links use random tokens.

## Build

Prerequisites on the build PC:

- Rust (stable, MSVC toolchain) and the Visual Studio C++ Build Tools
- WebView2 runtime (included with Windows 11)
- `cargo install tauri-cli --version "^2" --locked`
- [Gyan FFmpeg 9.1 essentials for Windows x64](https://github.com/GyanD/codexffmpeg/releases/tag/9.1). Verify the `ffmpeg-9.1-essentials_build.7z` archive against [the publisher's SHA-256 checksum](https://www.gyan.dev/ffmpeg/builds/packages/ffmpeg-9.1-essentials_build.7z.sha256). Copy `bin/ffmpeg.exe` and `bin/ffprobe.exe` into `src-tauri/binaries/` as `ffmpeg-x86_64-pc-windows-msvc.exe` and `ffprobe-x86_64-pc-windows-msvc.exe`. Copy `LICENSE` and `README.txt` into that folder as `ffmpeg-LICENSE.txt` and `ffmpeg-README.txt`. The installer bundles these files. Build inputs are excluded from Git.

```powershell
cd D:\dev\fotoshare\server\desktop\src-tauri
cargo tauri build
```

The installer is written under the Cargo target folder. Build output can be kept out of the project with `CARGO_TARGET_DIR`, which is how this project is set up on the build PC (`D:\temp\...`).

## Run from source

```powershell
cd D:\dev\fotoshare\server\desktop\src-tauri
cargo tauri dev
```

## Configuration

Same environment variables as the Python server:

| Variable | Default | Purpose |
| --- | --- | --- |
| `FOTOSHARE_ROOT` | `D:/360booth` | Album root (album, trash, rejected, database) |
| `FOTOSHARE_PORT` | `8080` | HTTP port |
| `FOTOSHARE_HOST` | `0.0.0.0` | Bind address |
| `FOTOSHARE_INTERFACE` | (auto) | Adapter name to advertise when several are active |
| `FOTOSHARE_FFMPEG_DIR` | (app folder, then PATH) | Folder containing `ffprobe.exe` and `ffmpeg.exe` |
| `FOTOSHARE_LOG_DIR` | `%LOCALAPPDATA%\com.fotoshare.server\logs` | Directory for the rotating `fotoshare-server.log` diagnostic log |

Uploads and small API requests time out after 60 seconds without body data. A stalled chunk keeps its received bytes so the Saver can resume. Failed media checks on album files retry after five minutes while other videos continue processing. The staff window rechecks the network profile and media tools while the server is running.

## Tests

```powershell
cargo test
```

The HTTP tests run the real router against a temporary album, covering pairing, heartbeats, resumable and single-request uploads, rejection of unreadable files, streaming with ranges, thumbnails, share pages and deletion. Media checks run when `FOTOSHARE_FFMPEG_DIR` is set; without it they are skipped.

## Differences from the Python server

- **Media checks** use `ffprobe` and `ffmpeg` in place of PyAV. Container rules, duration and the 480x360 thumbnail are the same.
- **Staff window** is the main admin screen. Renew and Remove are handled by the window through the app itself; the browser `/pair` page keeps its own copies of those actions for this PC.
- **Warnings** from the Windows firewall and network check are shown in the window, not only in the console.
- **Exclusive port binding** (`SO_EXCLUSIVEADDRUSE`) prevents another process from binding the booth port at the same time on Windows. The Problems panel reports bind failures.
- **Startup**: Enable **Start Fotoshare Server when I sign in** in the staff window. Fotoshare starts in the notification area for the current Windows account.

## Layout

- `src-tauri/src/http.rs`: routes, status codes and JSON bodies (the README contract in `../README.md`)
- `src-tauri/src/store.rs`: uploads, album index, rejection handling, cleanup
- `src-tauri/src/recorder.rs`: heartbeats and recorder status
- `src-tauri/src/network.rs`: booth address, firewall check, DNS-SD
- `src-tauri/src/media.rs`: FFmpeg checks and thumbnails
- `src-tauri/src/tests.rs`: HTTP contract tests
- `ui/`: the staff window (plain HTML, CSS and JavaScript, no npm build)
