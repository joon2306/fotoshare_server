//! HTTP API used by the Saver and Reader phone apps, plus the pairing pages for the PC browser.
//! Routes, status codes and JSON bodies follow the Python server and the README contract.

use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, BodyDataStream, Bytes};
use axum::extract::{ConnectInfo, Path, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use futures::stream::{self, Stream, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio_util::io::ReaderStream;
use unicode_normalization::UnicodeNormalization;

use crate::app::Shared;
use crate::network;
use crate::pages;
use crate::problem::{Problem, Result as Outcome};
use crate::recorder;
use crate::store::{Store, UploadRow, VideoRow, RECORDER_KEY};
use crate::util::{casefold, clean_name, parse_query, parse_timestamp, percent_encode, first};

use crate::staff::app_header;

type Reply = std::result::Result<Response, Problem>;

const SINGLE_DRAIN_LIMIT: u64 = 16 * 1024 * 1024;
const BODY_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const NO_STORE: &str = "no-store";
const VIDEO_TYPES: [(&str, &str); 4] = [
    (".mp4", "video/mp4"),
    (".mov", "video/quicktime"),
    (".3gp", "video/3gpp"),
    (".webm", "video/webm"),
];

impl IntoResponse for Problem {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (status, Json(self.data)).into_response()
    }
}

fn json_reply(status: u16, value: Value, no_store: bool) -> Response {
    let mut response = (StatusCode::from_u16(status).unwrap_or(StatusCode::OK), Json(value)).into_response();
    if no_store {
        response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static(NO_STORE));
    }
    response
}

fn no_content(extra: Option<(&'static str, String)>) -> Response {
    let mut response = StatusCode::NO_CONTENT.into_response();
    if let Some((name, value)) = extra {
        if let Ok(value) = HeaderValue::from_str(&value) {
            response.headers_mut().insert(name, value);
        }
    }
    response
}

fn html_reply(status: u16, body: String, private: bool) -> Response {
    let mut response = (StatusCode::from_u16(status).unwrap_or(StatusCode::OK), body).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
    if private {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(NO_STORE));
        headers.insert("x-frame-options", HeaderValue::from_static("DENY"));
    }
    response
}

/// Runs blocking storage work on a worker thread so the async server keeps serving.
async fn run<T, F>(store: &Arc<Store>, work: F) -> Outcome<T>
where
    F: FnOnce(&Store) -> Outcome<T> + Send + 'static,
    T: Send + 'static,
{
    let store = store.clone();
    tokio::task::spawn_blocking(move || work(&store))
        .await
        .unwrap_or_else(|_| Err(Problem::internal()))
}

fn number(value: Option<&str>, error: &str, minimum: u64, maximum: u64) -> Outcome<u64> {
    let text = value.ok_or_else(|| Problem::new(400, error))?;
    if text.is_empty() || text.len() > 19 || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Problem::new(400, error));
    }
    let parsed: u64 = text.parse().map_err(|_| Problem::new(400, error))?;
    if parsed < minimum || parsed > maximum {
        return Err(Problem::new(400, error));
    }
    Ok(parsed)
}

fn header_text<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

fn content_length(headers: &HeaderMap) -> Outcome<u64> {
    number(header_text(headers, "content-length"), "invalid_content_length", 0, i64::MAX as u64)
}

fn mime_of(headers: &HeaderMap) -> String {
    header_text(headers, "content-type")
        .unwrap_or("text/plain")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_lowercase()
}

/// Reads exactly `length` bytes of a small request body after checking its type and size.
async fn small_body(headers: &HeaderMap, body: Body, expected: &str, limit: u64, too_large: u16) -> Outcome<Vec<u8>> {
    if mime_of(headers) != expected {
        return Err(Problem::new(415, "unsupported_content_type"));
    }
    let length = content_length(headers)?;
    if length > limit {
        return Err(Problem::new(too_large, "request_too_large"));
    }
    read_exact(body, length).await
}

async fn read_exact(body: Body, length: u64) -> Outcome<Vec<u8>> {
    let mut stream = body.into_data_stream();
    let mut bytes = Vec::with_capacity(length as usize);
    while let Some(chunk) = next_body_chunk(&mut stream).await? {
        if chunk.len() as u64 > length - bytes.len() as u64 {
            return Err(Problem::new(400, "incomplete_request_body"));
        }
        bytes.extend_from_slice(&chunk);
    }
    if bytes.len() as u64 != length {
        return Err(Problem::new(400, "incomplete_request_body"));
    }
    Ok(bytes)
}

async fn next_body_chunk(stream: &mut BodyDataStream) -> Outcome<Option<Bytes>> {
    let frame = tokio::time::timeout(BODY_IDLE_TIMEOUT, async {
        loop {
            match stream.next().await {
                Some(Ok(chunk)) if chunk.is_empty() => continue,
                frame => break frame,
            }
        }
    }).await.map_err(|_| {
        log::warn!("HTTP request body stalled for {BODY_IDLE_TIMEOUT:?}");
        Problem::new(400, "incomplete_request_body")
    })?;
    frame.transpose().map_err(|_| Problem::new(400, "incomplete_request_body"))
}

fn parse_object(bytes: &[u8]) -> Outcome<Value> {
    match serde_json::from_slice::<Value>(bytes) {
        Ok(value @ Value::Object(_)) => Ok(value),
        _ => Err(Problem::new(400, "invalid_json")),
    }
}

async fn json_body(headers: &HeaderMap, body: Body) -> Outcome<Value> {
    let bytes = small_body(headers, body, "application/json", 16 * 1024, 413).await?;
    parse_object(&bytes)
}

/// Checks the request came from this PC's browser. The Python server allowed only loopback and localhost hosts.
fn require_local(addr: SocketAddr, headers: &HeaderMap, port: u16) -> Outcome<()> {
    let forbidden = || Problem::new(403, "local_only");
    let loopback = addr.ip() == IpAddr::V4(Ipv4Addr::LOCALHOST) || addr.ip() == IpAddr::V6(std::net::Ipv6Addr::LOCALHOST);
    if !loopback {
        return Err(forbidden());
    }
    let host = header_text(headers, "host").unwrap_or("");
    let names = ["localhost", "127.0.0.1", "[::1]"];
    let allowed = names.contains(&host) || names.iter().any(|name| host == format!("{name}:{port}"));
    if !allowed {
        return Err(forbidden());
    }
    let origin = header_text(headers, "origin");
    if origin.is_some_and(|origin| origin != format!("http://{host}"))
        || header_text(headers, "sec-fetch-site") == Some("cross-site")
    {
        return Err(forbidden());
    }
    Ok(())
}

async fn device(shared: &Shared, headers: &HeaderMap) -> Outcome<String> {
    let value = header_text(headers, "authorization").unwrap_or("");
    let (scheme, token) = value.split_once(' ').unwrap_or((value, ""));
    let token = token.trim().to_string();
    if !scheme.eq_ignore_ascii_case("bearer") || token.is_empty() {
        return Err(Problem::new(401, "unauthorized"));
    }
    let app = app_header(headers).map(crate::staff::app_id);
    run(&shared.store, move |store| store.authenticate(&token, app))
        .await?
        .ok_or_else(|| Problem::new(401, "unauthorized"))
}

fn pairing_details(shared: &Shared) -> Outcome<Value> {
    let address = network::local_ip(&shared.host).ok_or_else(|| Problem::new(503, "booth_address_unavailable"))?;
    let (token, server_id) = shared.store.pairing_secrets()?;
    Ok(json!({
        "address": format!("http://{address}:{}", shared.port),
        "pairingToken": token,
        "serverId": server_id,
    }))
}

fn thumbnail_url(video: &VideoRow) -> Option<String> {
    video.thumbnail.as_ref().map(|_| format!("/api/thumbnail/{}", video.id))
}

fn media_url(video: &VideoRow, kind: &str) -> String {
    format!("/api/{kind}/{}", video.id)
}

// ----- readiness gate -------------------------------------------------------

async fn ready_gate(State(shared): State<Arc<Shared>>, request: Request, next: Next) -> Response {
    if request.uri().path() != "/api/health" && !shared.store.is_ready() {
        return Problem::new(503, "album_unavailable").into_response();
    }
    next.run(request).await
}

async fn not_found() -> Response {
    Problem::new(404, "not_found").into_response()
}

pub fn router(shared: Arc<Shared>) -> Router {
    Router::new()
        .route("/api/health", get(health))
        .route("/api/pairing", get(pairing_json))
        .route("/api/pairing/renew", post(renew_pairing))
        .route("/pair", get(pair_page))
        .route("/pair/qr.png", get(pair_qr))
        .route("/pair/manage", post(pair_manage))
        .route("/api/pair", post(pair_device))
        .route("/api/devices/heartbeat", post(heartbeat))
        .route("/api/devices/status", get(devices_status))
        .route("/api/devices/{device}", delete(remove_device_route))
        .route("/api/status/subscribe", get(status_subscribe))
        .route("/api/subscribe/{event}", get(subscribe_event))
        .route("/api/events", get(events))
        .route("/api/events/{event}", get(event_videos))
        .route("/api/uploads", post(begin_upload))
        .route("/api/uploads/single", post(single_upload))
        .route("/api/uploads/{uid}", get(upload_status))
        .route("/api/uploads/{uid}/complete", post(complete_upload))
        .route("/api/uploads/{uid}/chunks", put(upload_chunk))
        .route("/api/videos/{uid}", delete(delete_video))
        .route("/api/videos/{uid}/shared", post(mark_shared))
        .route("/api/stream/{uid}", get(stream_video))
        .route("/api/download/{uid}", get(download_video))
        .route("/api/thumbnail/{uid}", get(thumbnail))
        .route("/s/{token}", get(share_page))
        .route("/v/{token}", get(share_page))
        .fallback(not_found)
        .layer(middleware::from_fn_with_state(shared.clone(), ready_gate))
        .with_state(shared)
}

// ----- health and pairing ---------------------------------------------------

async fn health(State(shared): State<Arc<Shared>>) -> Reply {
    Ok(json_reply(200, shared.store.health(), false))
}

async fn pairing_json(State(shared): State<Arc<Shared>>, ConnectInfo(addr): ConnectInfo<SocketAddr>, headers: HeaderMap) -> Reply {
    require_local(addr, &headers, shared.port)?;
    Ok(json_reply(200, pairing_details(&shared)?, true))
}

async fn pair_page(State(shared): State<Arc<Shared>>, ConnectInfo(addr): ConnectInfo<SocketAddr>, headers: HeaderMap) -> Reply {
    require_local(addr, &headers, shared.port)?;
    let devices = run(&shared.store, |store| store.devices()).await?;
    let statuses = run(&shared.store, |store| recorder::recorders(store, Utc::now())).await?;
    let rows: Vec<(String, String, Option<String>)> = devices
        .into_iter()
        .map(|(id, name)| {
            let recorder = statuses.iter().find(|r| r["deviceId"] == id).map(|r| {
                let seen = r["lastSeen"].as_str().and_then(parse_timestamp).map(|ts| {
                    ts.with_timezone(&chrono::Local).format("%H:%M").to_string()
                });
                pages::recorder_label(r["status"].as_str().unwrap_or(""), seen.as_deref())
            });
            (id, name, recorder)
        })
        .collect();
    let qr_available = network::local_ip(&shared.host).is_some();
    Ok(html_reply(200, pages::pairing(qr_available, &shared.nonce, &rows), true))
}

async fn pair_qr(State(shared): State<Arc<Shared>>, ConnectInfo(addr): ConnectInfo<SocketAddr>, headers: HeaderMap) -> Reply {
    require_local(addr, &headers, shared.port)?;
    let details = pairing_details(&shared)?;
    let png = crate::qr::png(&details.to_string()).map_err(|_| Problem::internal())?;
    let mut response = (StatusCode::OK, png).into_response();
    response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("image/png"));
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static(NO_STORE));
    Ok(response)
}

async fn renew_pairing(State(shared): State<Arc<Shared>>, ConnectInfo(addr): ConnectInfo<SocketAddr>, headers: HeaderMap) -> Reply {
    require_local(addr, &headers, shared.port)?;
    let token = run(&shared.store, |store| store.renew_pairing()).await?;
    Ok(json_reply(200, json!({"pairingToken": token}), true))
}

async fn pair_manage(
    State(shared): State<Arc<Shared>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Body,
) -> Reply {
    require_local(addr, &headers, shared.port)?;
    let bytes = small_body(&headers, body, "application/x-www-form-urlencoded", 16 * 1024, 413).await?;
    let pairs = parse_query(&String::from_utf8_lossy(&bytes));
    if first(&pairs, "nonce") != Some(shared.nonce.as_str()) {
        return Err(Problem::new(403, "local_only"));
    }
    if let Some(device) = first(&pairs, "remove") {
        let device = device.to_string();
        run(&shared.store, move |store| store.remove_device(&device)).await?;
    } else {
        run(&shared.store, |store| store.renew_pairing()).await?;
    }
    let mut response = StatusCode::SEE_OTHER.into_response();
    response.headers_mut().insert(header::LOCATION, HeaderValue::from_static("/pair"));
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static(NO_STORE));
    Ok(response)
}

async fn pair_device(State(shared): State<Arc<Shared>>, headers: HeaderMap, body: Body) -> Reply {
    let data = json_body(&headers, body).await?;
    let name = match data.get("deviceName") {
        None => "Device".to_string(),
        Some(Value::String(value)) if !value.trim().is_empty() && value.chars().count() <= 128 => value.clone(),
        _ => return Err(Problem::new(400, "invalid_device_name")),
    };
    let token = match data.get("pairingToken") {
        None => String::new(),
        Some(Value::String(value)) if value.is_ascii() => value.clone(),
        _ => return Err(Problem::new(401, "invalid_pairing_token")),
    };
    let app = app_header(&headers).map(str::to_string)
        .or_else(|| data["app"].as_str().map(str::to_string));
    let (device_id, secret, server_id) =
        run(&shared.store, move |store| store.pair_device(&name, &token, app.as_deref())).await?;
    Ok(json_reply(
        201,
        json!({"deviceId": device_id, "deviceToken": secret, "serverId": server_id}),
        true,
    ))
}

async fn remove_device_route(
    State(shared): State<Arc<Shared>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(device_id): Path<String>,
) -> Reply {
    require_local(addr, &headers, shared.port)?;
    run(&shared.store, move |store| store.remove_device(&device_id)).await?;
    Ok(no_content(None))
}

// ----- recorders ------------------------------------------------------------

async fn heartbeat(State(shared): State<Arc<Shared>>, headers: HeaderMap, body: Body) -> Reply {
    let device_id = device(&shared, &headers).await?;
    let bytes = small_body(&headers, body, "application/json", recorder::MAX_BODY as u64, 400).await?;
    let data = parse_object(&bytes)?;
    run(&shared.store, move |store| recorder::save(store, &device_id, &data)).await?;
    Ok(no_content(None))
}

async fn devices_status(State(shared): State<Arc<Shared>>, headers: HeaderMap) -> Reply {
    device(&shared, &headers).await?;
    let recorders = run(&shared.store, |store| recorder::recorders(store, Utc::now())).await?;
    Ok(json_reply(200, json!({"recorders": recorders}), true))
}

// ----- live updates ---------------------------------------------------------

fn sse(store: &Store, key: &str, device_id: String) -> Response {
    let receiver = store.subscribe(key);
    let activity = store.activity.open_stream(device_id);
    // If a client falls behind, closing the stream makes the Reader reconnect and refresh.
    let messages = stream::unfold((receiver, activity), |(mut receiver, activity)| async move {
        let message = receiver.recv().await.ok()?;
        Some((Ok::<Event, Infallible>(Event::default().data(message)), (receiver, activity)))
    });
    let connected = stream::once(async { Ok::<Event, Infallible>(Event::default().comment("connected")) });
    let events: std::pin::Pin<Box<dyn Stream<Item = std::result::Result<Event, Infallible>> + Send>> =
        Box::pin(connected.chain(messages));
    let mut response = Sse::new(events)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)).text("keepalive"))
        .into_response();
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static(NO_STORE));
    response
}

async fn status_subscribe(State(shared): State<Arc<Shared>>, headers: HeaderMap) -> Reply {
    let id = device(&shared, &headers).await?;
    Ok(sse(&shared.store, RECORDER_KEY, id))
}

async fn subscribe_event(State(shared): State<Arc<Shared>>, headers: HeaderMap, Path(event): Path<String>) -> Reply {
    let id = device(&shared, &headers).await?;
    Ok(sse(&shared.store, &casefold(&event), id))
}

// ----- gallery --------------------------------------------------------------

async fn events(State(shared): State<Arc<Shared>>, headers: HeaderMap) -> Reply {
    device(&shared, &headers).await?;
    let rows = run(&shared.store, |store| store.all_videos()).await?;
    // Group by folder (case-insensitive), newest event first.
    let mut order: Vec<String> = Vec::new();
    let mut groups: std::collections::HashMap<String, Vec<VideoRow>> = std::collections::HashMap::new();
    for row in rows {
        let key = casefold(&row.folder);
        if !groups.contains_key(&key) {
            order.push(key.clone());
        }
        groups.entry(key).or_default().push(row);
    }
    let mut events: Vec<(DateTime<chrono::FixedOffset>, Value)> = order
        .into_iter()
        .map(|key| {
            let videos = &groups[&key];
            let latest = videos.iter().rev().max_by_key(|v| v.time()).expect("group is never empty");
            let cover = videos.iter().rev().filter(|v| v.thumbnail.is_some()).max_by_key(|v| v.time());
            let latest_time = latest.time();
            (
                latest_time,
                json!({
                    "id": key,
                    "name": videos[0].event_name,
                    "videoCount": videos.len(),
                    "latestVideoAt": latest_time.to_rfc3339(),
                    "coverThumbnailUrl": cover.and_then(thumbnail_url),
                }),
            )
        })
        .collect();
    events.sort_by(|a, b| b.0.cmp(&a.0));
    let data: Vec<Value> = events.into_iter().map(|(_, value)| value).collect();
    Ok(json_reply(200, json!({"events": data}), true))
}

async fn event_videos(
    State(shared): State<Arc<Shared>>,
    headers: HeaderMap,
    Path(event): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
) -> Reply {
    device(&shared, &headers).await?;
    let pairs = parse_query(raw.as_deref().unwrap_or(""));
    let offset_text = first(&pairs, "offset").or_else(|| first(&pairs, "pageToken")).unwrap_or("0");
    let offset = number(Some(offset_text), "invalid_offset", 0, i64::MAX as u64)? as usize;
    let limit = number(Some(first(&pairs, "limit").unwrap_or("50")), "invalid_limit", 1, u64::MAX)?.min(200) as usize;
    let after: Option<DateTime<chrono::FixedOffset>> = match first(&pairs, "addedAfter") {
        Some(value) => Some(parse_timestamp(value).ok_or_else(|| Problem::new(400, "invalid_added_after"))?),
        None => None,
    };

    let event_name = event.clone();
    let (mut rows, exists) = run(&shared.store, move |store| store.videos_for_folder(&event_name)).await?;
    if !exists {
        return Err(Problem::new(404, "not_found"));
    }
    if let Some(after) = after {
        rows.retain(|row| parse_timestamp(&row.uploaded_at).is_some_and(|uploaded| uploaded > after));
    }
    rows.sort_by(|a, b| (b.time(), &b.id).cmp(&(a.time(), &a.id)));

    let total = rows.len();
    let page: Vec<Value> = rows
        .iter()
        .skip(offset)
        .take(limit)
        .map(|row| {
            json!({
                "id": row.id,
                "eventName": row.event_name,
                "recordedAt": row.recorded_at,
                "duration": row.duration,
                "size": row.size,
                "thumbnailUrl": thumbnail_url(row),
                "shared": row.shared_at.is_some(),
                "streamUrl": media_url(row, "stream"),
                "downloadUrl": media_url(row, "download"),
                "shareUrl": format!("/s/{}", row.share_token),
            })
        })
        .collect();
    let next = (offset + limit < total).then(|| (offset + limit).to_string());
    Ok(json_reply(200, json!({"videos": page, "nextPageToken": next}), true))
}

async fn delete_video(State(shared): State<Arc<Shared>>, headers: HeaderMap, Path(uid): Path<String>) -> Reply {
    device(&shared, &headers).await?;
    run(&shared.store, move |store| store.delete_video(&uid)).await?;
    Ok(no_content(None))
}

// ----- uploads --------------------------------------------------------------

async fn upload_status(State(shared): State<Arc<Shared>>, headers: HeaderMap, Path(uid): Path<String>) -> Reply {
    let device_id = device(&shared, &headers).await?;
    let _guard = shared.store.lock_upload(&uid).await;
    let (received, total) = run(&shared.store, move |store| {
        let row = store.upload_row(&uid, &device_id)?;
        Ok((store.received_bytes(&row), row.total))
    })
    .await?;
    Ok(json_reply(200, json!({"received": received, "total": total}), true))
}

async fn begin_upload(State(shared): State<Arc<Shared>>, headers: HeaderMap, body: Body) -> Reply {
    let device_id = device(&shared, &headers).await?;
    let data = json_body(&headers, body).await?;
    let device_for_work = device_id.clone();
    let started = run(&shared.store, move |store| store.start_upload(&data, &device_for_work)).await?;
    if let Some(video_id) = started.video_id {
        return Ok(json_reply(200, json!({"videoId": video_id, "alreadyUploaded": true}), false));
    }
    let uid = started.upload_id.unwrap_or_default();
    let _guard = shared.store.lock_upload(&uid).await;
    let lookup_uid = uid.clone();
    let lookup_device = device_id.clone();
    let received = run(&shared.store, move |store| match store.upload_row(&lookup_uid, &lookup_device) {
        Ok(row) => Ok(Some(store.received_bytes(&row))),
        Err(problem) if problem.status == 404 => {
            // Completion may have committed between finding and locking the session.
            if store.completed_after_race(&lookup_uid, &lookup_device)? {
                Ok(None)
            } else {
                Err(problem)
            }
        }
        Err(problem) => Err(problem),
    })
    .await?;
    match received {
        None => Ok(json_reply(200, json!({"videoId": uid, "alreadyUploaded": true}), false)),
        Some(received) => {
            let status = if started.created { 201 } else { 200 };
            Ok(json_reply(
                status,
                json!({"uploadId": uid, "receivedBytes": received, "chunkUrl": format!("/api/uploads/{uid}/chunks")}),
                false,
            ))
        }
    }
}

/// Writes request frames directly to the part file while the caller holds the upload lock.
async fn receive_upload(
    store: &Arc<Store>,
    row: UploadRow,
    body: &mut Body,
    size: u64,
    restart: bool,
) -> Outcome<u64> {
    let mut options = tokio::fs::OpenOptions::new();
    options.create(true);
    if restart {
        options.write(true).truncate(true);
    } else {
        options.append(true);
    }
    let mut file = options.open(store.part_path(&row.id)).await?;
    let mut stream = std::mem::replace(body, Body::empty()).into_data_stream();
    let result: Outcome<()> = async {
        let mut remaining = size;
        while let Some(bytes) = next_body_chunk(&mut stream).await? {
            if bytes.len() as u64 > remaining {
                return Err(Problem::new(400, "incomplete_request_body"));
            }
            file.write_all(&bytes).await?;
            remaining -= bytes.len() as u64;
        }
        if remaining != 0 {
            return Err(Problem::new(400, "incomplete_request_body"));
        }
        Ok(())
    }.await;
    // Persist the received prefix even when the client disconnects mid-request.
    let synced = file.sync_all().await;
    drop(file);
    let received = run(store, move |store| store.record_received(&row)).await?;
    synced?;
    result?;
    Ok(received)
}

async fn upload_chunk(State(shared): State<Arc<Shared>>, headers: HeaderMap, Path(uid): Path<String>, mut body: Body) -> Reply {
    let device_id = device(&shared, &headers).await?;
    let offset = number(header_text(&headers, "upload-offset"), "invalid_upload_offset", 0, i64::MAX as u64)?;
    let size = content_length(&headers)?;
    let _guard = shared.store.lock_upload(&uid).await;
    let row = {
        let (uid, device_id) = (uid.clone(), device_id.clone());
        run(&shared.store, move |store| store.upload_row(&uid, &device_id)).await?
    };
    let row_for_check = row.clone();
    run(&shared.store, move |store| store.check_chunk(&row_for_check, offset, size)).await?;
    let received = receive_upload(&shared.store, row, &mut body, size, false).await?;
    Ok(no_content(Some(("upload-offset", received.to_string()))))
}

async fn single_upload(State(shared): State<Arc<Shared>>, headers: HeaderMap, mut body: Body) -> Reply {
    let result = finish_single_upload(&shared, &headers, &mut body).await;
    if let Ok(size) = content_length(&headers) {
        if size <= SINGLE_DRAIN_LIMIT {
            let _ = tokio::time::timeout(Duration::from_secs(2), async {
                let mut remaining = size;
                let mut stream = body.into_data_stream();
                while let Some(Ok(bytes)) = stream.next().await {
                    if bytes.len() as u64 > remaining {
                        break;
                    }
                    remaining -= bytes.len() as u64;
                }
            }).await;
        }
    }
    result
}

async fn finish_single_upload(shared: &Shared, headers: &HeaderMap, body: &mut Body) -> Reply {
    let device_id = device(shared, headers).await?;
    if mime_of(headers) != "application/octet-stream" {
        return Err(Problem::new(415, "unsupported_content_type"));
    }
    let size = content_length(headers)?;
    let metadata_text = header_text(headers, "upload-metadata").unwrap_or("").to_string();
    let mut metadata = parse_object(metadata_text.as_bytes())?;
    if let Some(declared) = metadata.get("size") {
        if declared.as_u64() != Some(size) {
            return Err(Problem::new(400, "invalid_upload_metadata"));
        }
    }
    metadata["size"] = json!(size);

    let started = {
        let device_for_work = device_id.clone();
        run(&shared.store, move |store| store.start_upload(&metadata, &device_for_work)).await?
    };
    if let Some(video_id) = started.video_id {
        return Ok(json_reply(200, json!({"videoId": video_id, "alreadyUploaded": true}), false));
    }
    let uid = started.upload_id.unwrap_or_default();
    let _guard = shared.store.lock_upload(&uid).await;

    let (lookup_uid, lookup_device) = (uid.clone(), device_id.clone());
    let row = run(&shared.store, move |store| match store.upload_row(&lookup_uid, &lookup_device) {
        Ok(row) => Ok(Some(row)),
        Err(problem) if problem.status == 404 => Ok(None),
        Err(problem) => Err(problem),
    })
    .await?;
    if let Some(row) = row {
        let received = {
            let row = row.clone();
            run(&shared.store, move |store| Ok(store.received_bytes(&row))).await?
        };
        if received < size {
            // A single-request retry sends the entire file from byte zero.
            receive_upload(&shared.store, row, body, size, true).await?;
        }
    }
    let (status, result) = {
        let (uid, device_for_work) = (uid.clone(), device_id.clone());
        run(&shared.store, move |store| store.complete_upload(&uid, &device_for_work)).await?
    };
    Ok(json_reply(status, result, false))
}

async fn complete_upload(State(shared): State<Arc<Shared>>, headers: HeaderMap, Path(uid): Path<String>) -> Reply {
    let device_id = device(&shared, &headers).await?;
    let _guard = shared.store.lock_upload(&uid).await;
    let (status, result) = run(&shared.store, move |store| store.complete_upload(&uid, &device_id)).await?;
    Ok(json_reply(status, result, false))
}

// ----- media ----------------------------------------------------------------

/// Parses a single byte range the way the Python server did. `Err(())` means the range is unsatisfiable.
fn parse_range(value: &str, size: u64) -> std::result::Result<(u64, u64), ()> {
    let spec = value.trim().strip_prefix("bytes=").ok_or(())?;
    let (left, right) = spec.split_once('-').ok_or(())?;
    let digits = |text: &str| text.is_empty() || (text.len() <= 19 && text.bytes().all(|b| b.is_ascii_digit()));
    if !digits(left) || !digits(right) || (left.is_empty() && right.is_empty()) {
        return Err(());
    }
    let last = size as i128 - 1;
    let start: i128 = if !left.is_empty() {
        left.parse::<i128>().map_err(|_| ())?
    } else {
        (size as i128 - right.parse::<i128>().map_err(|_| ())?).max(0)
    };
    let mut end = last;
    if !left.is_empty() && !right.is_empty() {
        end = end.min(right.parse::<i128>().map_err(|_| ())?);
    }
    if start > end {
        return Err(());
    }
    Ok((start as u64, end as u64))
}

fn content_type_for(path: &PathBuf) -> &'static str {
    let suffix = path
        .extension()
        .map(|ext| format!(".{}", ext.to_string_lossy().to_lowercase()))
        .unwrap_or_default();
    VIDEO_TYPES
        .iter()
        .find(|(ext, _)| *ext == suffix)
        .map(|(_, mime)| *mime)
        .unwrap_or("application/octet-stream")
}

fn download_name(video: &VideoRow, suffix: &str) -> String {
    let stamp = video.time().format("%Y-%m-%d %H-%M").to_string();
    format!("{} {stamp}{suffix}", clean_name(&video.event_name, 120))
}

fn download_ascii_name(video: &VideoRow, suffix: &str) -> String {
    let stamp = video.time().format("%Y-%m-%d %H-%M").to_string();
    let event = clean_name(&video.event_name, 120);
    let ascii: String = event.nfkd().filter(|c| c.is_ascii()).collect();
    let replaced = ascii.replace('%', "_");
    let base = if replaced.is_empty() { "Video".to_string() } else { replaced };
    format!("{} {stamp}{suffix}", clean_name(&base, 120))
}

async fn serve_media(shared: &Shared, headers: &HeaderMap, uid: String, download: bool) -> Reply {
    let video = {
        let uid = uid.clone();
        run(&shared.store, move |store| store.video(&uid)).await?
    };
    let path = PathBuf::from(&video.path);
    let mut file = match tokio::fs::File::open(&path).await {
        Ok(file) => file,
        Err(_) => return Err(Problem::new(404, "not_found")),
    };
    let size = file.metadata().await.map(|meta| meta.len()).unwrap_or(0);
    let (mut start, mut end, mut status) = (0u64, size as i128 - 1, 200u16);
    if let Some(range) = header_text(headers, "range") {
        match parse_range(range, size) {
            Ok((from, to)) => {
                start = from;
                end = to as i128;
                status = 206;
            }
            Err(()) => {
                let mut response = json_reply(416, json!({"error": "invalid_range"}), false);
                if let Ok(value) = HeaderValue::from_str(&format!("bytes */{size}")) {
                    response.headers_mut().insert(header::CONTENT_RANGE, value);
                }
                return Ok(response);
            }
        }
    }
    let length = (end - start as i128 + 1).max(0) as u64;
    let suffix = path.extension().map(|ext| format!(".{}", ext.to_string_lossy())).unwrap_or_default();

    file.seek(std::io::SeekFrom::Start(start)).await?;
    let stream = ReaderStream::new(file.take(length));
    let mut response = Response::new(Body::from_stream(stream));
    *response.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
    let headers_out = response.headers_mut();
    headers_out.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type_for(&path)));
    headers_out.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
    headers_out.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if status == 206 {
        let value = format!("bytes {start}-{end}/{size}");
        if let Ok(value) = HeaderValue::from_str(&value) {
            headers_out.insert(header::CONTENT_RANGE, value);
        }
    }
    if download {
        let disposition = format!(
            "attachment; filename=\"{}\"; filename*=UTF-8''{}",
            download_ascii_name(&video, &suffix),
            percent_encode(&download_name(&video, &suffix))
        );
        if let Ok(value) = HeaderValue::from_str(&disposition) {
            headers_out.insert(header::CONTENT_DISPOSITION, value);
        }
    }
    Ok(response)
}

async fn stream_video(State(shared): State<Arc<Shared>>, headers: HeaderMap, Path(uid): Path<String>) -> Reply {
    serve_media(&shared, &headers, uid, false).await
}

async fn download_video(State(shared): State<Arc<Shared>>, headers: HeaderMap, Path(uid): Path<String>) -> Reply {
    serve_media(&shared, &headers, uid, true).await
}

async fn thumbnail(State(shared): State<Arc<Shared>>, Path(uid): Path<String>) -> Reply {
    let video = {
        let uid = uid.clone();
        run(&shared.store, move |store| store.video(&uid)).await?
    };
    let Some(thumbnail) = video.thumbnail.clone() else {
        return Err(Problem::new(404, "thumbnail_unavailable"));
    };
    if !PathBuf::from(&video.path).is_file() {
        return Err(Problem::new(404, "thumbnail_unavailable"));
    }
    let bytes = tokio::fs::read(&thumbnail)
        .await
        .map_err(|_| Problem::new(404, "thumbnail_unavailable"))?;
    let mut response = (StatusCode::OK, bytes).into_response();
    response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg"));
    Ok(response)
}

async fn mark_shared(State(shared): State<Arc<Shared>>, headers: HeaderMap, Path(uid): Path<String>) -> Reply {
    device(&shared, &headers).await?;
    run(&shared.store, move |store| store.mark_shared(&uid)).await?;
    Ok(no_content(None))
}

async fn share_page(State(shared): State<Arc<Shared>>, method: Method, Path(token): Path<String>) -> Response {
    let found = run(&shared.store, move |store| {
        let video = store.video_by_share_token(&token)?
            .filter(|video| PathBuf::from(&video.path).is_file());
        if let Some(video) = &video {
            if method == Method::GET {
                if let Err(problem) = store.mark_shared(&video.id) {
                    log::warn!("Could not record share for {}: {problem}", video.id);
                }
            }
        }
        Ok(video)
    }).await;
    match found {
        Ok(Some(video)) => {
            let poster = thumbnail_url(&video);
            let html = pages::share(
                &video.event_name,
                poster.as_deref(),
                &media_url(&video, "stream"),
                &media_url(&video, "download"),
            );
            html_reply(200, html, false)
        }
        _ => (StatusCode::NOT_FOUND, "This video is no longer available").into_response(),
    }
}
