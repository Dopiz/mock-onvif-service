//! REST API + Web UI. Translates HTTP to service calls and back.

use std::collections::HashMap;
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;

use axum::extract::multipart::{Field, MultipartRejection};
use axum::extract::{DefaultBodyLimit, Multipart, Path, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rust_embed::RustEmbed;
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;
use tower_http::cors::CorsLayer;
use uuid::Uuid;

use crate::app::App;
use crate::error::{Result, ServiceError};
use crate::lifecycle;
use crate::registry::RuntimeState;
use crate::schemas::{self, UploadRequest};

/// Web UI files, compiled into the binary.
#[derive(RustEmbed)]
#[folder = "../static"]
#[exclude = "demo.gif"]
struct Assets;

type AppState = State<Arc<App>>;

pub fn router(app: Arc<App>) -> Router {
    let upload_limit = usize::try_from(app.cfg.max_upload_bytes()).unwrap_or(usize::MAX);
    Router::new()
        .route("/", get(index))
        .route("/upload", post(upload).layer(DefaultBodyLimit::max(upload_limit)))
        .route("/cameras", get(list_cameras))
        .route("/cameras/{camera_id}", get(get_camera).delete(remove_camera))
        .route("/snapshots/{filename}", get(serve_snapshot))
        .route("/config", get(get_config))
        .route("/health", get(health))
        .fallback(static_or_not_found)
        .method_not_allowed_fallback(method_not_allowed)
        .layer(CorsLayer::permissive())
        .with_state(app)
}

// ── Presentation ───────────────────────────────────────────────────────────
/// HTTP response shape for one camera.
fn camera_to_json(app: &App, state: &RuntimeState) -> Value {
    let rec = &state.record;
    let mut info = json!({
        "id": rec.camera_id,
        "video_path": rec.video_path,
        "rtsp_port": app.cfg.mediamtx_rtsp_port,
        "onvif_port": rec.onvif_port,
        "ffmpeg_pid": state.ffmpeg.pid,
        // ONVIF is served in-process: there is no separate process to report.
        "onvif_pid": null,
        "rtsp_url": app.rtsp_url(rec),
        "onvif_url": app.onvif_address(rec),
        "snapshot_url": format!("/snapshots/{}.jpg", rec.snapshot_id()),
        "username": app.cfg.onvif_username,
        "password": app.cfg.onvif_password,
        "width": rec.video_params.width,
        "height": rec.video_params.height,
        "fps": rec.video_params.fps,
        "video_bitrate_mbps": (state.video_bitrate_kbps as f64 / 10.0).round() / 100.0,
        "sub_profile": rec.sub_profile,
        "manufacturer": rec.manufacturer,
        "created_at": rec.created_at,
        "network_mode": rec.net_mode,
    });
    if let Some(shared) = &rec.shared_video_id {
        info["shared_video_id"] = json!(shared);
    }
    if let Some(ip) = &rec.camera_ip {
        info["camera_ip"] = json!(ip);
    }
    if let (true, Some(sub)) = (rec.sub_profile, &state.ffmpeg_sub) {
        info["ffmpeg_pid_sub"] = json!(sub.pid);
        info["rtsp_url_sub"] = json!(app.rtsp_url_sub(rec));
    }
    info
}

// ── Upload ─────────────────────────────────────────────────────────────────
fn multipart_error(app: &App, e: axum::extract::multipart::MultipartError) -> ServiceError {
    if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
        ServiceError::UploadTooLarge(app.cfg.max_upload_mb)
    } else {
        ServiceError::Validation(format!("Invalid upload: {}", e.body_text()))
    }
}

/// Stream one multipart file field to disk.
async fn save_field(app: &App, mut field: Field<'_>, dest: &FsPath) -> Result<()> {
    let save_err = |e: std::io::Error| ServiceError::VideoSave(format!("Failed to save video: {e}"));
    let mut file = tokio::fs::File::create(dest).await.map_err(save_err)?;
    while let Some(chunk) = field.chunk().await.map_err(|e| multipart_error(app, e))? {
        file.write_all(&chunk).await.map_err(save_err)?;
    }
    file.flush().await.map_err(save_err)
}

/// Read the multipart body: the video goes to `dest`, text fields to a map.
async fn read_upload(app: &App, mut multipart: Multipart, dest: &FsPath) -> Result<HashMap<String, String>> {
    let mut form = HashMap::new();
    let mut has_file = false;
    while let Some(field) = multipart.next_field().await.map_err(|e| multipart_error(app, e))? {
        let name = field.name().unwrap_or_default().to_string();
        if name == "file" {
            if has_file || field.file_name().unwrap_or_default().is_empty() {
                continue;
            }
            save_field(app, field, dest).await?;
            has_file = true;
        } else {
            let text = field.text().await.map_err(|e| multipart_error(app, e))?;
            form.insert(name, text);
        }
    }
    if has_file {
        Ok(form)
    } else {
        Err(ServiceError::Validation("no file".into()))
    }
}

async fn upload(
    State(app): AppState,
    multipart: std::result::Result<Multipart, MultipartRejection>,
) -> Result<Response> {
    let multipart = multipart.map_err(|_| ServiceError::Validation("no file".into()))?;
    app.cfg
        .ensure_dirs()
        .map_err(|e| ServiceError::VideoSave(format!("Failed to save video: {e}")))?;
    let temp: PathBuf = app.cfg.videos_dir().join(format!("{}_temp.mp4", Uuid::new_v4()));

    let parsed = match read_upload(&app, multipart, &temp).await {
        Ok(form) => UploadRequest::from_form(&form),
        Err(e) => Err(e),
    };
    let req = match parsed {
        Ok(req) => req,
        Err(e) => {
            let _ = tokio::fs::remove_file(&temp).await;
            return Err(e);
        }
    };

    // Run detached: a client that disconnects mid-transcode must not leave a
    // half-created camera behind.
    let task_app = app.clone();
    let states = tokio::spawn(async move { lifecycle::create_cameras(&task_app, &temp, &req).await })
        .await
        .map_err(|e| ServiceError::Transcode(format!("camera creation aborted: {e}")))??;

    let cameras: Vec<Value> = states.iter().map(|s| camera_to_json(&app, s)).collect();
    Ok((StatusCode::CREATED, Json(json!({ "count": cameras.len(), "cameras": cameras }))).into_response())
}

// ── Cameras ────────────────────────────────────────────────────────────────
async fn list_cameras(State(app): AppState) -> Json<Value> {
    let cameras: Vec<Value> = app.registry.all().iter().map(|s| camera_to_json(&app, s)).collect();
    Json(json!({ "cameras": cameras }))
}

async fn get_camera(State(app): AppState, Path(camera_id): Path<String>) -> Result<Json<Value>> {
    let state = app
        .registry
        .get(&camera_id)
        .ok_or_else(|| ServiceError::CameraNotFound(format!("Camera {camera_id} not found")))?;
    Ok(Json(camera_to_json(&app, &state)))
}

async fn remove_camera(State(app): AppState, Path(camera_id): Path<String>) -> Result<Json<Value>> {
    // Detached for the same reason as uploads: finish even if the client goes away.
    let (task_app, id) = (app.clone(), camera_id.clone());
    tokio::spawn(async move { lifecycle::delete_camera(&task_app, &id).await })
        .await
        .map_err(|e| ServiceError::Persistence(format!("camera deletion aborted: {e}")))??;
    Ok(Json(json!({ "status": "deleted", "id": camera_id })))
}

// ── Misc ───────────────────────────────────────────────────────────────────
async fn serve_snapshot(State(app): AppState, Path(filename): Path<String>) -> Response {
    // A single path segment that is a plain file name: no traversal possible.
    let plain = !filename.is_empty()
        && !filename.starts_with('.')
        && !filename.contains(['/', '\\'])
        && FsPath::new(&filename).file_name().is_some_and(|n| n == filename.as_str());
    if plain {
        if let Ok(bytes) = tokio::fs::read(app.cfg.snapshots_dir().join(&filename)).await {
            let mime = mime_guess::from_path(&filename).first_or_octet_stream();
            return ([(CONTENT_TYPE, mime.as_ref().to_string())], bytes).into_response();
        }
    }
    not_found()
}

/// Validation ranges and network options for the Web UI.
async fn get_config(State(app): AppState) -> Json<Value> {
    Json(json!({
        "param_ranges": {
            "width": { "min": schemas::WIDTH_RANGE.0, "max": schemas::WIDTH_RANGE.1 },
            "height": { "min": schemas::HEIGHT_RANGE.0, "max": schemas::HEIGHT_RANGE.1 },
            "fps": { "min": schemas::FPS_RANGE.0, "max": schemas::FPS_RANGE.1 },
            "video_bitrate_mbps": {
                "min": schemas::VIDEO_BITRATE_MBPS_RANGE.0,
                "max": schemas::VIDEO_BITRATE_MBPS_RANGE.1,
            },
        },
        "valid_audio_bitrates": schemas::VALID_AUDIO_BITRATES,
        "edit_limits": {
            "min_duration": schemas::MIN_DURATION as u32,
            "max_duration": schemas::MAX_DURATION as u32,
            "min_speed": schemas::MIN_SPEED,
            "max_speed": schemas::MAX_SPEED,
        },
        "extend_frame_duration": schemas::EXTEND_FRAME_DURATION,
        "network_modes": app.available_net_modes(),
        "default_network_mode": app.default_net_mode(),
    }))
}

async fn health(State(app): AppState) -> Json<Value> {
    Json(json!({ "status": "ok", "cameras": app.registry.len() }))
}

fn asset(path: &str) -> Option<Response> {
    let file = Assets::get(path)?;
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    Some(
        ([(CONTENT_TYPE, mime.as_ref().to_string()), (CACHE_CONTROL, "no-cache".to_string())], file.data)
            .into_response(),
    )
}

async fn index() -> Response {
    asset("index.html").unwrap_or_else(not_found)
}

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, Json(json!({ "error": "not found", "type": "NotFound" }))).into_response()
}

async fn static_or_not_found(uri: Uri) -> Response {
    asset(uri.path().trim_start_matches('/')).unwrap_or_else(not_found)
}

async fn method_not_allowed() -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        Json(json!({ "error": "method not allowed", "type": "MethodNotAllowed" })),
    )
        .into_response()
}
