//! HTTP contract tests. They drive the real router against a temporary album, as the phone apps do.
//! Set `FOTOSHARE_FFMPEG_DIR` to a folder holding ffmpeg.exe and ffprobe.exe to include media checks.

use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

use crate::app::Shared;
use crate::config::Paths;
use crate::store::Store;
use crate::util::token_urlsafe;

struct Harness {
    app: Router,
    shared: Arc<Shared>,
    root: PathBuf,
}

pub(crate) fn scratch(name: &str) -> PathBuf {
    let base = std::env::var("FOTOSHARE_TEST_TMP").unwrap_or_else(|_| "D:/temp".to_string());
    let dir = PathBuf::from(base).join(format!("fotoshare-test-{name}-{}", crate::util::new_id()));
    std::fs::create_dir_all(&dir).expect("scratch directory");
    dir
}

fn harness(name: &str, ready: bool) -> Harness {
    let root = scratch(name);
    let shared = Arc::new(Shared {
        store: Arc::new(Store::new(Paths::new(&root))),
        host: "0.0.0.0".into(),
        port: 8080,
        nonce: token_urlsafe(32),
        media_warnings: Mutex::new(Vec::new()),
        network_warnings: Mutex::new(crate::network::NetworkWarnings::default()),
        log_warning: None,
        log_dir: None,
        error: Mutex::new(None),
        storage_message: Mutex::new(None),
    });
    if ready {
        shared.store.initialise().expect("album initialises");
    }
    let app = crate::http::router(shared.clone());
    Harness { app, shared, root }
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
}

async fn send(app: &Router, method: &str, uri: &str, headers: &[(&str, String)], body: Vec<u8>, from: Ipv4Addr) -> Reply {
    let mut builder = Request::builder().method(method).uri(uri).header("host", "localhost:8080");
    // Real clients always send Content-Length; the server requires it.
    let has_length = headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("content-length"));
    if !has_length {
        builder = builder.header("content-length", body.len().to_string());
    }
    for (name, value) in headers {
        builder = builder.header(*name, value.as_str());
    }
    let mut request = builder.body(Body::from(body)).expect("request");
    request.extensions_mut().insert(ConnectInfo(SocketAddr::from((from, 50_000))));
    let response = app.clone().oneshot(request).await.expect("response");
    let status = response.status();
    let headers = response.headers().clone();
    let body = response.into_body().collect().await.expect("body").to_bytes().to_vec();
    Reply { status, headers, body }
}

async fn call(app: &Router, method: &str, uri: &str, headers: &[(&str, String)], body: Vec<u8>) -> Reply {
    send(app, method, uri, headers, body, Ipv4Addr::new(192, 168, 1, 40)).await
}


async fn subscribe(app: &Router, uri: &str, token: &str) -> Body {
    let mut request = Request::builder().uri(uri)
        .header("authorization", bearer(token).1)
        .body(Body::empty()).unwrap();
    request.extensions_mut().insert(ConnectInfo(SocketAddr::from(([192, 168, 1, 40], 50_000))));
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    let mut body = response.into_body();
    assert!(sse_frame(&mut body).await.starts_with(": connected"));
    body
}

async fn sse_frame(body: &mut Body) -> String {
    let frame = tokio::time::timeout(std::time::Duration::from_secs(2), body.frame()).await
        .expect("SSE frame before keepalive").unwrap().unwrap();
    String::from_utf8(frame.into_data().unwrap().to_vec()).unwrap()
}

fn bearer(token: &str) -> (&'static str, String) {
    ("authorization", format!("Bearer {token}"))
}

fn json_headers() -> (&'static str, String) {
    ("content-type", "application/json".to_string())
}

async fn pair(h: &Harness, name: &str) -> String {
    let (token, _) = h.shared.store.pairing_secrets().expect("secrets");
    let reply = call(
        &h.app,
        "POST",
        "/api/pair",
        &[json_headers()],
        json!({"deviceName": name, "pairingToken": token}).to_string().into_bytes(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.json());
    reply.json()["deviceToken"].as_str().expect("token").to_string()
}

fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data).iter().map(|byte| format!("{byte:02x}")).collect()
}

fn stalled_body(prefix: &'static [u8]) -> (Body, tokio::sync::oneshot::Receiver<()>) {
    use axum::body::Bytes;
    use futures::stream::{self, StreamExt};

    let (waiting, reached) = tokio::sync::oneshot::channel();
    let chunks = stream::iter([Ok::<_, std::io::Error>(Bytes::from_static(prefix))])
        .chain(stream::once(async move {
            let _ = waiting.send(());
            std::future::pending().await
        }));
    (Body::from_stream(chunks), reached)
}

#[tokio::test(start_paused = true)]
async fn stalled_upload_saves_prefix_and_releases_lock() {
    use std::time::Duration;

    let h = harness("stalled-upload", true);
    let token = pair(&h, "Saver").await;
    let metadata = json!({
        "eventName": "Booth", "fileName": "clip.mp4", "size": 4, "sha256": sha256_hex(b"abcd"),
    });
    let started = call(&h.app, "POST", "/api/uploads",
        &[bearer(&token), json_headers()], metadata.to_string().into_bytes()).await;
    assert_eq!(started.status, StatusCode::CREATED);
    let started_json = started.json();
    let id = started_json["uploadId"].as_str().unwrap();
    let uri = format!("/api/uploads/{id}/chunks");
    let (body, reached) = stalled_body(b"ab");
    let mut request = Request::put(&uri)
        .header("authorization", bearer(&token).1)
        .header("upload-offset", "0")
        .header("content-length", "4")
        .body(body).unwrap();
    request.extensions_mut().insert(ConnectInfo(SocketAddr::from(([192, 168, 1, 40], 50000))));
    let in_flight = tokio::spawn(h.app.clone().oneshot(request));
    reached.await.unwrap();
    tokio::time::advance(Duration::from_secs(59)).await;
    assert!(!in_flight.is_finished());
    let response = tokio::time::timeout(Duration::from_secs(2), in_flight)
        .await.expect("body idle deadline").unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let response = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(serde_json::from_slice::<Value>(&response).unwrap()["error"], "incomplete_request_body");
    let resumed = call(&h.app, "GET", &format!("/api/uploads/{id}"), &[bearer(&token)], vec![]).await;
    assert_eq!(resumed.json()["received"], 2);
    let chunk = call(&h.app, "PUT", &uri,
        &[bearer(&token), ("upload-offset", "2".into())], b"cd".to_vec()).await;
    assert_eq!(chunk.status, StatusCode::NO_CONTENT);
    assert_eq!(std::fs::read(h.shared.store.part_path(id)).unwrap(), b"abcd");
}

#[tokio::test(start_paused = true)]
async fn stalled_json_body_returns_incomplete_request() {
    use std::time::Duration;

    let h = harness("stalled-json", true);
    let (body, reached) = stalled_body(b"{");
    let mut request = Request::post("/api/pair")
        .header("content-type", "application/json")
        .header("content-length", "2")
        .body(body).unwrap();
    request.extensions_mut().insert(ConnectInfo(SocketAddr::from(([192, 168, 1, 40], 50000))));
    let in_flight = tokio::spawn(h.app.clone().oneshot(request));
    reached.await.unwrap();
    let response = tokio::time::timeout(Duration::from_secs(61), in_flight)
        .await.expect("body idle deadline").unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let response = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(serde_json::from_slice::<Value>(&response).unwrap()["error"], "incomplete_request_body");
}

/// Makes a short real video with FFmpeg, or returns `None` when no FFmpeg folder is configured.
fn sample_video(dir: &Path) -> Option<Vec<u8>> {
    let ffmpeg = PathBuf::from(std::env::var("FOTOSHARE_FFMPEG_DIR").ok()?).join("ffmpeg.exe");
    let output = dir.join("sample.mp4");
    let status = std::process::Command::new(ffmpeg)
        .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=320x240:rate=10", "-t", "1", "-c:v", "mpeg4"])
        .arg(&output)
        .status()
        .expect("configured ffmpeg starts");
    assert!(status.success(), "configured ffmpeg generates the sample");
    Some(std::fs::read(output).expect("sample video"))
}

#[test]
fn metadata_retry_leaves_other_videos_eligible() {
    let h = harness("metadata-retry", true);
    let Some(sample) = sample_video(&h.root) else { return };
    let event_dir = h.shared.store.paths.album.join("Booth");
    std::fs::create_dir(&event_dir).unwrap();
    let first_path = event_dir.join("first.mp4");
    let second_path = event_dir.join("second.mp4");
    std::fs::write(&first_path, &sample).unwrap();
    std::fs::write(&second_path, &sample).unwrap();
    let store = &h.shared.store;
    store.reconcile_album();
    let rows = store.all_videos().unwrap();
    let first = &rows.iter().find(|row| row.original_name == "first.mp4").unwrap().id;
    let second = &rows.iter().find(|row| row.original_name == "second.mp4").unwrap().id;
    store.conn().unwrap().execute(
        "UPDATE videos SET uploaded_at='2000-01-01T00:00:00+00:00' WHERE id=?1", [first],
    ).unwrap();

    std::fs::remove_file(&first_path).unwrap();
    let mut queue = crate::store::MetadataQueue::default();
    store.enrich_one_video(&mut queue);
    assert!(store.video(first).unwrap().checksum.is_empty());
    std::fs::write(&first_path, &sample).unwrap();
    store.enrich_one_video(&mut queue);
    assert!(store.video(first).unwrap().thumbnail.is_none());
    let enriched = store.video(second).unwrap();
    assert_eq!(enriched.checksum, sha256_hex(&sample));
    assert!(enriched.thumbnail.is_some());

    store.enrich_one_video(&mut queue);
    assert!(store.video(first).unwrap().thumbnail.is_none());
    // A fresh worker can retry immediately, as it would after an app restart.
    store.enrich_one_video(&mut crate::store::MetadataQueue::default());
    assert!(store.video(first).unwrap().thumbnail.is_some());
}

#[tokio::test]
async fn album_is_unavailable_until_initialised() {
    let h = harness("not-ready", false);
    let reply = call(&h.app, "GET", "/api/events", &[], vec![]).await;
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply.json()["error"], "album_unavailable");
    let health = call(&h.app, "GET", "/api/health", &[], vec![]).await;
    assert_eq!(health.status, StatusCode::OK);
    assert_eq!(health.json()["albumWritable"], false);
}

#[tokio::test]
async fn pairing_requires_the_current_token_and_devices_need_a_bearer_token() {
    let h = harness("pairing", true);
    let bad = call(
        &h.app,
        "POST",
        "/api/pair",
        &[json_headers()],
        json!({"deviceName": "Saver", "pairingToken": "wrong"}).to_string().into_bytes(),
    )
    .await;
    assert_eq!(bad.status, StatusCode::UNAUTHORIZED);
    assert_eq!(bad.json()["error"], "invalid_pairing_token");

    let no_token = call(&h.app, "GET", "/api/events", &[], vec![]).await;
    assert_eq!(no_token.status, StatusCode::UNAUTHORIZED);

    let token = pair(&h, "Saver").await;
    let events = call(&h.app, "GET", "/api/events", &[bearer(&token)], vec![]).await;
    assert_eq!(events.status, StatusCode::OK);
    assert_eq!(events.json()["events"], json!([]));
}

#[tokio::test]
async fn pairing_pages_are_local_only() {
    let h = harness("local", true);
    let remote = send(&h.app, "GET", "/pair", &[], vec![], Ipv4Addr::new(192, 168, 1, 40)).await;
    assert_eq!(remote.status, StatusCode::FORBIDDEN);
    assert_eq!(remote.json()["error"], "local_only");
}

#[tokio::test]
async fn heartbeat_publishes_status_and_derives_reporting() {
    let h = harness("heartbeat", true);
    let token = pair(&h, "Recorder").await;
    assert_eq!(crate::staff::overview(&h.shared.store, chrono::Utc::now()).unwrap()["activeEvents"], json!([]));
    let mut updates = subscribe(&h.app, "/api/status/subscribe", &token).await;
    let now = chrono::Utc::now();
    let window = json!({
        "eventId": "evt-1", "eventName": "Wedding",
        "start": (now - chrono::Duration::minutes(10)).to_rfc3339(),
        "end": (now + chrono::Duration::hours(2)).to_rfc3339(),
        "graceEnd": (now + chrono::Duration::hours(3)).to_rfc3339(),
    });
    let body = json!({
        "state": "monitoring", "platform": "ios", "appVersion": "1.0", "pendingUploads": 0,
        "windows": [window],
    });
    let sent = call(&h.app, "POST", "/api/devices/heartbeat",
        &[bearer(&token), json_headers(), ("x-fotoshare-app", "360boothapp/1.0.0".into())],
        body.to_string().into_bytes()).await;
    assert_eq!(sent.status, StatusCode::NO_CONTENT, "{}", sent.json());
    let second_token = pair(&h, "Saver").await;
    let mut no_id = body.clone();
    no_id["windows"][0].as_object_mut().unwrap().remove("eventId");
    no_id["windows"][0]["eventName"] = json!("WEDDING");
    let sent = call(&h.app, "POST", "/api/devices/heartbeat",
        &[bearer(&second_token), json_headers(), ("x-fotoshare-app", "fotoshare_saver/1.0.0".into())],
        no_id.to_string().into_bytes()).await;
    assert_eq!(sent.status, StatusCode::NO_CONTENT, "{}", sent.json());
    let overview = crate::staff::overview(&h.shared.store, now).unwrap();
    assert_eq!(overview["activeEvents"].as_array().unwrap().len(), 1);
    assert_eq!(overview["activeEvents"][0]["name"], "Wedding");
    assert_eq!(overview["activeEvents"][0]["recorders"].as_array().unwrap().len(), 2);
    assert_eq!(overview["activeEvents"][0]["recorders"][0]["connected"], true);
    assert!(overview["connectedApps"].as_array().unwrap().iter().any(|app| app["label"] == "360 Booth app"));
    let later = crate::staff::overview(&h.shared.store, now + chrono::Duration::hours(3)).unwrap();
    assert_eq!(later["activeEvents"], json!([]));
    let frame = sse_frame(&mut updates).await;
    let update: Value = serde_json::from_str(frame.strip_prefix("data: ").unwrap().trim()).unwrap();
    assert_eq!(update["type"], "recorderStatus");
    assert_eq!(update["status"], "reporting");

    let status = call(&h.app, "GET", "/api/devices/status", &[bearer(&token)], vec![]).await;
    let recorder = &status.json()["recorders"][0];
    assert_eq!(recorder["status"], "reporting");
    assert_eq!(recorder["currentEvent"], "Wedding");

    let invalid = call(
        &h.app,
        "POST",
        "/api/devices/heartbeat",
        &[bearer(&token), json_headers()],
        json!({"state": "bogus", "platform": "ios", "appVersion": "1", "pendingUploads": 0, "windows": []}).to_string().into_bytes(),
    )
    .await;
    assert_eq!(invalid.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn resumable_upload_saves_partial_requests_and_rejects_unreadable_video() {
    let h = harness("gallery", true);
    let token = pair(&h, "Saver").await;
    let bytes = b"not really a video, but the container check runs on the file".repeat(40);
    let digest = sha256_hex(&bytes);
    let metadata = json!({
        "eventName": "Booth A", "fileName": "clip.mp4", "size": bytes.len(), "sha256": digest,
        "recordedAt": "2026-12-04T10:00:00+08:00", "idempotencyKey": "key-1",
    });

    let started = call(&h.app, "POST", "/api/uploads", &[bearer(&token), json_headers()], metadata.to_string().into_bytes()).await;
    assert_eq!(started.status, StatusCode::CREATED, "{}", started.json());
    let upload_id = started.json()["uploadId"].as_str().expect("upload id").to_string();

    let partial = call(
        &h.app, "PUT", &format!("/api/uploads/{upload_id}/chunks"),
        &[bearer(&token), ("upload-offset", "0".into()), ("content-length", bytes.len().to_string())],
        bytes[..10].to_vec(),
    ).await;
    assert_eq!(partial.status, StatusCode::BAD_REQUEST);

    let chunk = call(
        &h.app,
        "PUT",
        &format!("/api/uploads/{upload_id}/chunks"),
        &[bearer(&token), ("upload-offset", "10".into()), ("content-length", (bytes.len() - 10).to_string())],
        bytes[10..].to_vec(),
    )
    .await;
    assert_eq!(chunk.status, StatusCode::NO_CONTENT, "{:?}", chunk.json());
    assert_eq!(chunk.headers["upload-offset"], bytes.len().to_string().as_str());

    let wrong_offset = call(
        &h.app,
        "PUT",
        &format!("/api/uploads/{upload_id}/chunks"),
        &[bearer(&token), ("upload-offset", "0".into()), ("content-length", "1".into())],
        vec![0],
    )
    .await;
    assert_eq!(wrong_offset.status, StatusCode::CONFLICT);

    if std::env::var_os("FOTOSHARE_FFMPEG_DIR").is_none() {
        return;
    }
    let complete = call(&h.app, "POST", &format!("/api/uploads/{upload_id}/complete"), &[bearer(&token)], vec![]).await;
    // Random bytes are not a video, so the server keeps them as a rejection.
    assert_eq!(complete.status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{}", complete.json());
    assert_eq!(complete.json()["rejected"], true);
    let rejected_retry = call(&h.app, "POST", "/api/uploads", &[bearer(&token), json_headers()], metadata.to_string().into_bytes()).await;
    assert_eq!(rejected_retry.status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{}", rejected_retry.json());
    assert!(h.root.join("rejected").read_dir().expect("rejected dir").next().is_some());
}

#[tokio::test]
async fn single_request_upload_is_idempotent_and_media_routes_work() {
    let scratch_dir = scratch("media");
    let Some(video) = sample_video(&scratch_dir) else {
        eprintln!("skipped: set FOTOSHARE_FFMPEG_DIR to run media tests");
        return;
    };
    let h = harness("single", true);
    let token = pair(&h, "Saver").await;
    let metadata = json!({
        "eventName": "Booth A", "fileName": "clip.mp4", "sha256": sha256_hex(&video), "mediaId": "media-1",
    });
    let headers = |size: usize| {
        vec![
            bearer(&token),
            ("content-type", "application/octet-stream".into()),
            ("content-length", size.to_string()),
            ("upload-metadata", metadata.to_string()),
            ("x-fotoshare-app", "fotoshare_saver/1.0.0".into()),
        ]
    };
    let first = call(&h.app, "POST", "/api/uploads/single", &headers(video.len()), video.clone()).await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.json());
    let video_id = first.json()["videoId"].as_str().expect("video id").to_string();
    let second = call(&h.app, "POST", "/api/uploads/single", &headers(video.len()), video.clone()).await;
    assert_eq!(second.status, StatusCode::OK);
    assert_eq!(second.json()["alreadyUploaded"], true);

    let events = call(&h.app, "GET", "/api/events", &[bearer(&token)], vec![]).await;
    assert_eq!(events.json()["events"][0]["name"], "Booth A");

    let listing = call(&h.app, "GET", "/api/events/booth%20a?limit=10", &[bearer(&token)], vec![]).await;
    assert_eq!(listing.status, StatusCode::OK);
    let share_path = listing.json()["videos"][0]["shareUrl"].as_str().expect("share url").to_string();
    assert_eq!(listing.json()["videos"][0]["shared"], false);
    let staff_listing = crate::staff::event_videos(&h.shared.store, "BOOTH A", 0).unwrap();
    assert_eq!(staff_listing["videos"][0]["from"], "Fotoshare Saver");
    assert_eq!(staff_listing["videos"][0]["ready"], false);
    assert!(staff_listing["videos"][0]["thumbnailKey"].is_null());

    let range = call(
        &h.app,
        "GET",
        &format!("/api/stream/{video_id}"),
        &[("range", "bytes=0-9".into())],
        vec![],
    )
    .await;
    assert_eq!(range.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(range.body.len(), 10);
    assert_eq!(range.headers["content-range"], format!("bytes 0-9/{}", video.len()).as_str());

    let stream_path = format!("/api/stream/{video_id}");
    let suffix = call(&h.app, "GET", &stream_path, &[("range", "bytes=-10".into())], vec![]).await;
    assert_eq!(suffix.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(suffix.body, video[video.len() - 10..]);
    let invalid = call(&h.app, "GET", &stream_path, &[("range", format!("bytes={}-", video.len()))], vec![]).await;
    assert_eq!(invalid.status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(invalid.headers["content-range"], format!("bytes */{}", video.len()).as_str());

    let download = call(&h.app, "GET", &format!("/api/download/{video_id}"), &[], vec![]).await;
    assert_eq!(download.status, StatusCode::OK);
    assert!(download.headers["content-disposition"].to_str().unwrap_or("").contains("Booth A"));

    h.shared.store.enrich_one_video(&mut crate::store::MetadataQueue::default());
    let staff_listing = crate::staff::event_videos(&h.shared.store, "Booth A", 0).unwrap();
    assert_eq!(staff_listing["videos"][0]["ready"], true);
    assert!(staff_listing["videos"][0]["thumbnailKey"].is_string());
    let thumbnail = call(&h.app, "GET", &format!("/api/thumbnail/{video_id}"), &[], vec![]).await;
    assert_eq!(thumbnail.status, StatusCode::OK);
    assert_eq!(thumbnail.headers["content-type"], "image/jpeg");

    assert!(h.shared.store.video(&video_id).unwrap().shared_at.is_none());
    let share = call(&h.app, "GET", &share_path, &[], vec![]).await;
    assert_eq!(share.status, StatusCode::OK);
    let first_shared_at = h.shared.store.video(&video_id).unwrap().shared_at.unwrap();
    let shared_endpoint = format!("/api/videos/{video_id}/shared");
    assert_eq!(call(&h.app, "POST", &shared_endpoint, &[], vec![]).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(call(&h.app, "POST", &shared_endpoint, &[bearer(&token)], vec![]).await.status, StatusCode::NO_CONTENT);
    assert_eq!(h.shared.store.video(&video_id).unwrap().shared_at.unwrap(), first_shared_at);
    let listing = call(&h.app, "GET", "/api/events/booth%20a", &[bearer(&token)], vec![]).await;
    assert_eq!(listing.json()["videos"][0]["shared"], true);

    let deleted = call(&h.app, "DELETE", &format!("/api/videos/{video_id}"), &[bearer(&token)], vec![]).await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    let after = call(&h.app, "GET", "/api/events", &[bearer(&token)], vec![]).await;
    assert_eq!(after.json()["events"], json!([]));
    assert_eq!(call(&h.app, "POST", &shared_endpoint, &[bearer(&token)], vec![]).await.status, StatusCode::NOT_FOUND);
}

/// Run in a child so changing tool discovery cannot interfere with other media tests.
#[cfg(windows)]
#[tokio::test]
async fn unavailable_probe_preserves_a_valid_upload_for_retry() {
    const TEST_SAMPLE: &str = "FOTOSHARE_TEST_SAMPLE_VIDEO";
    let Some(tool_dir) = std::env::var_os("FOTOSHARE_FFMPEG_DIR") else { return };
    let probe = PathBuf::from(&tool_dir).join("ffprobe.exe");
    if let Some(sample) = std::env::var_os(TEST_SAMPLE) {
        let h = harness("probe-retry", true);
        let video = std::fs::read(sample).unwrap();
        let token = pair(&h, "Saver").await;
        let metadata = json!({"eventName": "Booth", "fileName": "clip.mp4", "sha256": sha256_hex(&video)});
        let headers = [
            bearer(&token),
            ("content-type", "application/octet-stream".into()),
            ("upload-metadata", metadata.to_string()),
        ];
        assert!(crate::media::availability_warnings().iter().any(|warning| warning.starts_with("ffprobe")));
        let first = call(&h.app, "POST", "/api/uploads/single", &headers, video.clone()).await;
        assert_eq!(first.status, StatusCode::SERVICE_UNAVAILABLE, "{}", first.json());
        assert_eq!(first.json()["error"], "media_unavailable");
        assert!(h.root.join("rejected").read_dir().unwrap().next().is_none());
        let id: String = h.shared.store.conn().unwrap()
            .query_row("SELECT id FROM uploads", [], |row| row.get(0)).unwrap();
        assert_eq!(std::fs::read(h.shared.store.part_path(&id)).unwrap(), video);
        // Discovery falls back to the real ffprobe on PATH as soon as the unusable override is gone.
        std::fs::remove_file(probe).unwrap();
        let complete = call(&h.app, "POST", &format!("/api/uploads/{id}/complete"), &[bearer(&token)], vec![]).await;
        assert_eq!(complete.status, StatusCode::CREATED, "{}", complete.json());
        return;
    }

    let overrides = scratch("bad-ffprobe");
    sample_video(&overrides).expect("generate real video");
    std::fs::write(overrides.join("ffprobe.exe"), b"not an executable").unwrap();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(std::iter::once(PathBuf::from(tool_dir)).chain(std::env::split_paths(&path))).unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "tests::unavailable_probe_preserves_a_valid_upload_for_retry", "--nocapture"])
        .env(TEST_SAMPLE, overrides.join("sample.mp4"))
        .env("FOTOSHARE_FFMPEG_DIR", &overrides)
        .env("PATH", path)
        .output()
        .expect("start isolated media test");
    assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
}

#[tokio::test]
async fn checksum_mismatch_discards_part_and_restarts_at_zero() {
    let h = harness("checksum", true);
    let token = pair(&h, "Saver").await;
    let metadata = json!({
        "eventName": "Booth", "fileName": "clip.mp4", "sha256": sha256_hex(b"good"), "size": 4,
    });
    let headers = [bearer(&token), json_headers()];
    let create = call(&h.app, "POST", "/api/uploads", &headers, metadata.to_string().into_bytes()).await;
    assert_eq!(create.status, StatusCode::CREATED, "{}", create.json());
    let id = create.json()["uploadId"].as_str().unwrap().to_string();
    let chunk = call(&h.app, "PUT", &format!("/api/uploads/{id}/chunks"),
        &[bearer(&token), ("upload-offset", "0".into())], b"bad!".to_vec()).await;
    assert_eq!(chunk.status, StatusCode::NO_CONTENT);
    let complete = call(&h.app, "POST", &format!("/api/uploads/{id}/complete"), &[bearer(&token)], vec![]).await;
    assert_eq!(complete.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(complete.json()["error"], "checksum_mismatch");
    assert!(!h.shared.store.part_path(&id).exists());
    let retry = call(&h.app, "POST", "/api/uploads", &headers, metadata.to_string().into_bytes()).await;
    assert_eq!(retry.status, StatusCode::CREATED, "{}", retry.json());
    assert_eq!(retry.json()["receivedBytes"], 0);
}

#[tokio::test]
async fn checksum_upload_reuses_a_python_unicode_key() {
    let h = harness("unicode-key", true);
    let token = pair(&h, "Saver").await;
    let checksum = sha256_hex(b"clip");
    {
        let db = h.shared.store.conn().unwrap();
        let device: String = db.query_row("SELECT id FROM devices WHERE token=?1", [&token], |row| row.get(0)).unwrap();
        // Python preserves the dotless i in str.casefold() and escapes it with ensure_ascii.
        let key = format!(r#"["{device}","checksum","\u0131 booth","{checksum}"]"#);
        db.execute("INSERT INTO idempotency VALUES (?1,'python-video')", [key]).unwrap();
    }
    let metadata = json!({"eventName": "\u{131} Booth", "fileName": "clip.mp4", "sha256": checksum, "size": 4});
    let reply = call(&h.app, "POST", "/api/uploads", &[bearer(&token), json_headers()], metadata.to_string().into_bytes()).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.json());
    assert_eq!(reply.json()["videoId"], "python-video");
}

#[tokio::test]
async fn album_reconciliation_paging_and_event_updates() {
    let h = harness("reconcile", true);
    let token = pair(&h, "Reader").await;
    let mut updates = subscribe(&h.app, "/api/subscribe/booth", &token).await;
    let folder = h.root.join("album").join("Booth");
    std::fs::create_dir(&folder).unwrap();
    for name in ["first.mp4", "second.mp4"] {
        std::fs::write(folder.join(name), b"manually copied clip").unwrap();
    }
    h.shared.store.reconcile_album();
    for _ in 0..2 {
        let frame = sse_frame(&mut updates).await;
        let update: Value = serde_json::from_str(frame.strip_prefix("data: ").unwrap().trim()).unwrap();
        assert_eq!(update["type"], "added");
    }

    let headers = [bearer(&token)];
    let first = call(&h.app, "GET", "/api/events/booth?limit=1", &headers, vec![]).await;
    assert_eq!(first.json()["videos"].as_array().unwrap().len(), 1);
    assert_eq!(first.json()["nextPageToken"], "1");
    let second = call(&h.app, "GET", "/api/events/booth?limit=1&pageToken=1", &headers, vec![]).await;
    let offset = call(&h.app, "GET", "/api/events/booth?limit=1&offset=1", &headers, vec![]).await;
    assert_eq!(second.json(), offset.json());
    assert_ne!(first.json()["videos"][0]["id"], second.json()["videos"][0]["id"]);
    assert!(second.json()["nextPageToken"].is_null());
    let after = call(&h.app, "GET", "/api/events/booth?addedAfter=9999-01-01T00:00:00Z", &headers, vec![]).await;
    assert_eq!(after.json()["videos"], json!([]));

    std::fs::remove_file(folder.join("first.mp4")).unwrap();
    h.shared.store.reconcile_album();
    let frame = sse_frame(&mut updates).await;
    let update: Value = serde_json::from_str(frame.strip_prefix("data: ").unwrap().trim()).unwrap();
    assert_eq!(update["type"], "deleted");
    let remaining = call(&h.app, "GET", "/api/events/booth", &headers, vec![]).await;
    assert_eq!(remaining.json()["videos"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn cleanup_expires_old_uploads_and_retains_recent_ones() {
    let h = harness("expiry", true);
    let token = pair(&h, "Saver").await;
    let mut ids = Vec::new();
    for key in ["old", "recent"] {
        let metadata = json!({
            "eventName": "Booth", "fileName": "clip.mp4", "sha256": sha256_hex(b"clip"), "size": 4,
            "idempotencyKey": key,
        });
        let reply = call(&h.app, "POST", "/api/uploads", &[bearer(&token), json_headers()], metadata.to_string().into_bytes()).await;
        assert_eq!(reply.status, StatusCode::CREATED);
        ids.push(reply.json()["uploadId"].as_str().unwrap().to_string());
    }
    let older = chrono::Utc::now() - chrono::Duration::hours(25);
    h.shared.store.conn().unwrap().execute(
        "UPDATE uploads SET updated_at=?1 WHERE id=?2",
        rusqlite::params![older.to_rfc3339(), ids[0]],
    ).unwrap();
    std::fs::OpenOptions::new().write(true).open(h.shared.store.part_path(&ids[0])).unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(older.into())).unwrap();
    h.shared.store.cleanup_uploads();
    assert!(!h.shared.store.part_path(&ids[0]).exists());
    assert!(h.shared.store.part_path(&ids[1]).exists());
    let reply = call(&h.app, "GET", &format!("/api/uploads/{}", ids[0]), &[bearer(&token)], vec![]).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn share_page_still_serves_when_recording_the_share_fails() {
    let h = harness("share-mark-fails", true);
    let folder = h.root.join("album").join("Booth");
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("clip.mp4"), b"manually copied clip").unwrap();
    h.shared.store.reconcile_album();
    let token: String = h.shared.store.conn().unwrap()
        .query_row("SELECT share_token FROM videos", [], |row| row.get(0)).unwrap();
    h.shared.store.conn().unwrap().execute_batch(
        "CREATE TRIGGER block_share BEFORE UPDATE OF shared_at ON videos BEGIN SELECT RAISE(ABORT, 'blocked'); END;",
    ).unwrap();

    let page = call(&h.app, "GET", &format!("/s/{token}"), &[], vec![]).await;
    assert_eq!(page.status, StatusCode::OK);
    let shared_at: Option<String> = h.shared.store.conn().unwrap()
        .query_row("SELECT shared_at FROM videos", [], |row| row.get(0)).unwrap();
    assert!(shared_at.is_none());
}
