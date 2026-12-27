//! End-to-end tests of the service through its HTTP API.
//!
//! The flows that create cameras run the real FFmpeg and are skipped when it
//! is not installed. No mediamtx is needed: the streaming FFmpeg simply fails
//! to connect, which is also what the watchdog test relies on.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use mock_onvif::app::App;
use mock_onvif::config::{Config, IpSource};
use mock_onvif::db::CameraRepository;
use mock_onvif::ipnet::{IpProvider, Runner, Scripted};
use mock_onvif::watchdog::Watchdog;
use mock_onvif::{api, lifecycle};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tower::ServiceExt;

const BOUNDARY: &str = "----mockonvifboundary";

// ── Helpers ────────────────────────────────────────────────────────────────
fn ffmpeg_available() -> bool {
    Command::new("ffmpeg").arg("-version").output().map(|o| o.status.success()).unwrap_or(false)
}

/// A 4-second test clip with audio, generated once per test run.
fn sample_video() -> Option<&'static [u8]> {
    static VIDEO: OnceLock<Option<Vec<u8>>> = OnceLock::new();
    VIDEO
        .get_or_init(|| {
            if !ffmpeg_available() {
                return None;
            }
            let dir = tempfile::tempdir().ok()?;
            let out = dir.path().join("sample.mp4");
            let status = Command::new("ffmpeg")
                .args(["-v", "error", "-f", "lavfi", "-i", "testsrc=duration=4:size=320x240:rate=10"])
                .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=4"])
                .args(["-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac", "-shortest", "-y"])
                .arg(&out)
                .status()
                .ok()?;
            status.success().then(|| std::fs::read(&out).ok()).flatten()
        })
        .as_deref()
}

/// Camera-creating tests need FFmpeg; say so instead of passing silently.
fn skipped() {
    eprintln!("SKIPPED: ffmpeg with libx264 is not installed");
}

struct Service {
    app: Arc<App>,
    root: tempfile::TempDir,
    scripted: Option<Scripted>,
}

/// Service on a private data dir. `port_base` keeps parallel tests apart.
async fn service(port_base: u16, tweak: impl FnOnce(&mut Config)) -> Service {
    let root = tempfile::tempdir().unwrap();
    service_in(root, port_base, tweak).await
}

async fn service_in(root: tempfile::TempDir, port_base: u16, tweak: impl FnOnce(&mut Config)) -> Service {
    let mut cfg = Config::for_tests(root.path());
    cfg.onvif_port_min = port_base;
    cfg.onvif_port_max = port_base + 50;
    cfg.process_kill_grace = Duration::from_millis(200);
    tweak(&mut cfg);
    cfg.ensure_dirs().unwrap();
    let repo = CameraRepository::open(&cfg.db_path()).unwrap();
    let mut scripted = None;
    let ips = if cfg.camera_ip.source == IpSource::None {
        None
    } else {
        // Loopback addresses are bindable without touching any interface, so
        // the `ip` commands can be faked.
        let s = Scripted::default();
        scripted = Some(s.clone());
        Some(IpProvider::with_runner(&cfg.camera_ip, Runner::Scripted(s)).await.unwrap())
    };
    Service { app: App::assemble(cfg, repo, ips), root, scripted }
}

fn with_alias_ips(cfg: &mut Config, onvif_port: u16) {
    cfg.camera_ip.source = IpSource::Alias;
    cfg.camera_ip.iface = Some("lo".into());
    cfg.camera_ip.subnet = "127.0.0.0/8".into();
    cfg.camera_ip.ip_start = "127.0.0.11".into();
    cfg.camera_ip.ip_end = "127.0.0.14".into();
    cfg.camera_ip.onvif_port = onvif_port;
}

async fn call(app: &Arc<App>, req: Request<Body>) -> (StatusCode, Vec<u8>) {
    let resp = api::router(app.clone()).oneshot(req).await.unwrap();
    let status = resp.status();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap().to_vec();
    (status, body)
}

async fn get(app: &Arc<App>, path: &str) -> (StatusCode, Value) {
    let (status, body) = call(app, Request::get(path).body(Body::empty()).unwrap()).await;
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

async fn delete(app: &Arc<App>, path: &str) -> (StatusCode, Value) {
    let (status, body) = call(app, Request::delete(path).body(Body::empty()).unwrap()).await;
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

fn multipart(file: Option<&[u8]>, fields: &[(&str, &str)]) -> Vec<u8> {
    let mut body = Vec::new();
    if let Some(bytes) = file {
        body.extend(
            format!(
                "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"clip.mp4\"\r\n\
                 Content-Type: video/mp4\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend(bytes);
        body.extend(b"\r\n");
    }
    for (name, value) in fields {
        body.extend(
            format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n")
                .as_bytes(),
        );
    }
    body.extend(format!("--{BOUNDARY}--\r\n").as_bytes());
    body
}

async fn upload(app: &Arc<App>, file: Option<&[u8]>, fields: &[(&str, &str)]) -> (StatusCode, Value) {
    let req = Request::post("/upload")
        .header("content-type", format!("multipart/form-data; boundary={BOUNDARY}"))
        .body(Body::from(multipart(file, fields)))
        .unwrap();
    let (status, body) = call(app, req).await;
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

/// Small, fast encode settings.
const FAST: [(&str, &str); 4] =
    [("width", "320"), ("height", "240"), ("fps", "10"), ("video_bitrate", "0.5M")];

fn fields<'a>(extra: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    FAST.iter().copied().chain(extra.iter().copied()).collect()
}

fn files_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default();
    names.sort();
    names
}

fn videos(s: &Service) -> PathBuf {
    s.app.cfg.videos_dir()
}

/// POST a SOAP request to a camera's ONVIF endpoint; returns the response.
async fn soap(addr: &str, service: &str, action: &str, ns: &str) -> String {
    let body = format!(
        "<s:Envelope xmlns:s=\"http://www.w3.org/2003/05/soap-envelope\"><s:Body>\
         <a:{action} xmlns:a=\"{ns}\"/></s:Body></s:Envelope>"
    );
    let mut stream = tokio::net::TcpStream::connect(addr).await.expect("ONVIF endpoint reachable");
    let req = format!(
        "POST /onvif/{service} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut out = String::new();
    stream.read_to_string(&mut out).await.unwrap();
    out
}

const TDS: &str = "http://www.onvif.org/ver10/device/wsdl";
const TRT: &str = "http://www.onvif.org/ver10/media/wsdl";

// ── Routes that need no FFmpeg ─────────────────────────────────────────────
#[tokio::test]
async fn health_config_and_error_shapes() {
    let s = service(21000, |_| {}).await;

    assert_eq!(get(&s.app, "/health").await, (StatusCode::OK, serde_json::json!({"status": "ok", "cameras": 0})));
    assert_eq!(get(&s.app, "/cameras").await, (StatusCode::OK, serde_json::json!({"cameras": []})));

    let (status, cfg) = get(&s.app, "/config").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cfg["param_ranges"]["width"], serde_json::json!({"min": 320, "max": 7680}));
    assert_eq!(cfg["param_ranges"]["fps"], serde_json::json!({"min": 1.0, "max": 60.0}));
    assert_eq!(cfg["valid_audio_bitrates"], serde_json::json!(["64k", "128k", "192k", "256k"]));
    assert_eq!(cfg["edit_limits"]["max_duration"], 180);
    assert_eq!(cfg["extend_frame_duration"], 10);
    assert_eq!(cfg["network_modes"], serde_json::json!(["port"]));
    assert_eq!(cfg["default_network_mode"], "port");

    let (status, body) = get(&s.app, "/cameras/nope").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["type"], "CameraNotFoundError");
    assert_eq!(body["error"], "Camera nope not found");

    let (status, body) = delete(&s.app, "/cameras/nope").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["type"], "CameraNotFoundError");

    let (status, body) = get(&s.app, "/no/such/route").await;
    assert_eq!((status, body["type"].as_str()), (StatusCode::NOT_FOUND, Some("NotFound")));

    let (status, body) = delete(&s.app, "/health").await;
    assert_eq!((status, body["type"].as_str()), (StatusCode::METHOD_NOT_ALLOWED, Some("MethodNotAllowed")));
}

#[tokio::test]
async fn web_ui_is_embedded() {
    let s = service(21050, |_| {}).await;
    let (status, body) = call(&s.app, Request::get("/").body(Body::empty()).unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(String::from_utf8_lossy(&body).contains("<html"));
    let (status, _) = call(&s.app, Request::get("/app.js").body(Body::empty()).unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(&s.app, Request::get("/js/api.js").body(Body::empty()).unwrap()).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn snapshots_are_served_without_path_traversal() {
    let s = service(21100, |_| {}).await;
    std::fs::write(s.app.cfg.snapshots_dir().join("abc.jpg"), b"JPEG").unwrap();
    std::fs::write(s.root.path().join("data/secret.txt"), b"secret").unwrap();

    let (status, body) = call(&s.app, Request::get("/snapshots/abc.jpg").body(Body::empty()).unwrap()).await;
    assert_eq!((status, body.as_slice()), (StatusCode::OK, b"JPEG".as_slice()));
    for path in ["/snapshots/missing.jpg", "/snapshots/..%2Fsecret.txt", "/snapshots/%2E%2E%2Fservice.db"] {
        let (status, _) = call(&s.app, Request::get(path).body(Body::empty()).unwrap()).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn upload_validation_leaves_no_files_behind() {
    let s = service(21150, |_| {}).await;

    let (status, body) = upload(&s.app, None, &[("width", "640")]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "no file");
    assert_eq!(body["type"], "ValidationError");

    let (status, body) = upload(&s.app, Some(b"not a video"), &[("width", "100")]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "validation failed");
    assert_eq!(body["details"][0]["loc"][0], "width");

    let (status, body) = upload(&s.app, Some(b"not a video"), &[("camera_name", "<script>")]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["details"][0]["loc"][0], "manufacturer");

    // Per-camera IPs are not configured in this service.
    let (status, body) = upload(&s.app, Some(b"not a video"), &[("network_mode", "ip")]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"].as_str().unwrap().contains("CAMERA_IP_SOURCE"));

    // Not multipart at all.
    let req = Request::post("/upload").body(Body::from("plain")).unwrap();
    let (status, _) = call(&s.app, req).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    assert!(files_in(&videos(&s)).is_empty(), "{:?}", files_in(&videos(&s)));
}

#[tokio::test]
async fn oversized_upload_is_rejected_with_413() {
    let s = service(21200, |cfg| cfg.max_upload_mb = 1).await;
    let big = vec![0u8; 2 * 1024 * 1024];
    let (status, body) = upload(&s.app, Some(&big), &[]).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(body["error"], "upload exceeds limit (1 MB)");
    assert!(files_in(&videos(&s)).is_empty());
}

#[tokio::test]
async fn undecodable_video_fails_cleanly() {
    if !ffmpeg_available() {
        return skipped();
    }
    let s = service(21250, |_| {}).await;
    let (status, body) = upload(&s.app, Some(b"this is not a video file"), &fields(&[])).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["type"], "TranscodeError");
    assert!(files_in(&videos(&s)).is_empty());
    assert!(files_in(&s.app.cfg.snapshots_dir()).is_empty());
    assert!(s.app.repo.all().unwrap().is_empty());
    assert_eq!(s.app.registry.len(), 0);
}

// ── Full flows (real FFmpeg) ───────────────────────────────────────────────
#[tokio::test]
async fn create_serve_and_delete_a_camera() {
    let Some(video) = sample_video() else { return skipped() };
    let s = service(21300, |_| {}).await;

    let (status, body) =
        upload(&s.app, Some(video), &fields(&[("camera_name", "Test Cam"), ("sub_profile", "true")])).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["count"], 1);
    let cam = &body["cameras"][0];
    let id = cam["id"].as_str().unwrap().to_string();
    assert_eq!(cam["onvif_port"], 21300);
    assert_eq!(cam["onvif_url"], "127.0.0.1:21300");
    assert_eq!(cam["rtsp_url"], format!("rtsp://127.0.0.1:8554/{id}"));
    assert_eq!(cam["rtsp_url_sub"], format!("rtsp://127.0.0.1:8554/{id}_sub"));
    assert_eq!(cam["snapshot_url"], format!("/snapshots/{id}.jpg"));
    assert_eq!((cam["width"].as_u64(), cam["height"].as_u64(), cam["fps"].as_f64()), (Some(320), Some(240), Some(10.0)));
    assert_eq!(cam["video_bitrate_mbps"], 0.51);
    assert_eq!(cam["manufacturer"], "Test Cam");
    assert_eq!(cam["network_mode"], "port");
    assert_eq!(cam["username"], "test");
    assert!(cam["ffmpeg_pid"].as_u64().unwrap() > 0);
    assert!(cam["onvif_pid"].is_null());
    assert!(cam.get("camera_ip").is_none());

    // Files on disk: main + sub video, snapshot; the upload temp file is gone.
    assert_eq!(files_in(&videos(&s)), [format!("{id}.mp4"), format!("{id}_sub.mp4")]);
    assert_eq!(files_in(&s.app.cfg.snapshots_dir()), [format!("{id}.jpg")]);
    assert_eq!(s.app.repo.all().unwrap().len(), 1);

    // API views.
    assert_eq!(get(&s.app, "/health").await.1["cameras"], 1);
    assert_eq!(get(&s.app, "/cameras").await.1["cameras"][0]["id"], id);
    assert_eq!(get(&s.app, &format!("/cameras/{id}")).await.1["id"], id);
    let (status, _) = call(&s.app, Request::get(format!("/snapshots/{id}.jpg")).body(Body::empty()).unwrap()).await;
    assert_eq!(status, StatusCode::OK);

    // ONVIF over real TCP.
    let info = soap("127.0.0.1:21300", "device_service", "GetDeviceInformation", TDS).await;
    assert!(info.contains("<tds:Manufacturer>Test Cam</tds:Manufacturer>"));
    assert!(info.contains(&format!("<tds:SerialNumber>{id}</tds:SerialNumber>")));
    assert!(info.contains("<tds:Model>21300-"));
    let profiles = soap("127.0.0.1:21300", "media_service", "GetProfiles", TRT).await;
    assert!(profiles.contains("token=\"Profile_1\"") && profiles.contains("token=\"Profile_2\""));
    assert!(profiles.contains("<tt:Width>320</tt:Width>"));
    let uri = soap("127.0.0.1:21300", "media_service", "GetStreamUri", TRT).await;
    assert!(uri.contains(&format!("<tt:Uri>rtsp://127.0.0.1:8554/{id}</tt:Uri>")));

    // Delete: everything is released.
    let (status, body) = delete(&s.app, &format!("/cameras/{id}")).await;
    assert_eq!((status, body["status"].as_str()), (StatusCode::OK, Some("deleted")));
    assert!(files_in(&videos(&s)).is_empty());
    assert!(files_in(&s.app.cfg.snapshots_dir()).is_empty());
    assert!(s.app.repo.all().unwrap().is_empty());
    assert_eq!(s.app.registry.len(), 0);
    assert!(tokio::net::TcpStream::connect("127.0.0.1:21300").await.is_err(), "ONVIF port still open");
    // The port is handed out again.
    assert_eq!(s.app.ports.allocate().unwrap(), 21300);
}

#[tokio::test]
async fn batch_shares_one_video_and_gets_consecutive_ports() {
    let Some(video) = sample_video() else { return skipped() };
    let s = service(21350, |_| {}).await;

    let (status, body) = upload(&s.app, Some(video), &fields(&[("camera_count", "3")])).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["count"], 3);
    let cams = body["cameras"].as_array().unwrap();
    let ports: Vec<u64> = cams.iter().map(|c| c["onvif_port"].as_u64().unwrap()).collect();
    assert_eq!(ports, [21350, 21351, 21352]);
    let shared = cams[0]["shared_video_id"].as_str().unwrap().to_string();
    assert!(cams.iter().all(|c| c["shared_video_id"] == shared.as_str()));
    assert_eq!(files_in(&videos(&s)), [format!("{shared}_shared.mp4")]);
    assert_eq!(files_in(&s.app.cfg.snapshots_dir()), [format!("{shared}.jpg")]);

    // Each camera answers on its own port with its own identity.
    for cam in cams {
        let addr = format!("127.0.0.1:{}", cam["onvif_port"]);
        let info = soap(&addr, "device_service", "GetDeviceInformation", TDS).await;
        assert!(info.contains(cam["id"].as_str().unwrap()));
    }

    // The shared file survives until the last camera is deleted.
    for (i, cam) in cams.iter().enumerate() {
        let (status, _) = delete(&s.app, &format!("/cameras/{}", cam["id"].as_str().unwrap())).await;
        assert_eq!(status, StatusCode::OK);
        let expect_files = i < cams.len() - 1;
        assert_eq!(!files_in(&videos(&s)).is_empty(), expect_files, "after deleting camera {i}");
    }
    assert!(files_in(&s.app.cfg.snapshots_dir()).is_empty());
}

#[tokio::test]
async fn failed_start_rolls_everything_back() {
    let Some(video) = sample_video() else { return skipped() };
    let s = service(21400, |_| {}).await;
    // Another program holds the port the camera will be given, and the
    // allocator's probe does not notice: the ONVIF bind is what fails, after
    // the transcode, snapshot, DB row and FFmpeg processes already exist.
    let _blocker = std::net::TcpListener::bind("0.0.0.0:21400").unwrap();
    let app = {
        let mut cfg = s.app.cfg.clone();
        cfg.onvif_port_max = 21401;
        let repo = CameraRepository::open(&cfg.db_path()).unwrap();
        let mut app = Arc::try_unwrap(App::assemble(cfg, repo, None)).ok().unwrap();
        app.ports = mock_onvif::ports::PortAllocator::with_probe(21400, 21401, |_| false);
        Arc::new(app)
    };

    let (status, body) = upload(&app, Some(video), &fields(&[("sub_profile", "true")])).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["type"], "OnvifStartError");
    assert!(files_in(&app.cfg.videos_dir()).is_empty(), "{:?}", files_in(&app.cfg.videos_dir()));
    assert!(files_in(&app.cfg.snapshots_dir()).is_empty());
    assert!(app.repo.all().unwrap().is_empty());
    assert_eq!(app.registry.len(), 0);
    // The port went back to the allocator.
    assert_eq!(app.ports.allocate().unwrap(), 21400);
}

#[tokio::test]
async fn port_exhaustion_is_a_503_and_leaves_nothing() {
    let Some(video) = sample_video() else { return skipped() };
    let s = service(21450, |cfg| cfg.onvif_port_max = cfg.onvif_port_min + 1).await;
    let (status, _) = upload(&s.app, Some(video), &fields(&[])).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, body) = upload(&s.app, Some(video), &fields(&[])).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["type"], "PortAllocationError");
    assert_eq!(files_in(&videos(&s)).len(), 1);
    assert_eq!(s.app.repo.all().unwrap().len(), 1);
    lifecycle::cleanup_all(&s.app).await;
}

#[tokio::test]
async fn cameras_survive_a_restart() {
    let Some(video) = sample_video() else { return skipped() };
    let s = service(21500, |_| {}).await;
    let (_, body) = upload(&s.app, Some(video), &fields(&[("camera_count", "2"), ("sub_profile", "true")])).await;
    let before: Vec<(String, u64)> = body["cameras"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["id"].as_str().unwrap().to_string(), c["onvif_port"].as_u64().unwrap()))
        .collect();
    assert_eq!(before.len(), 2);

    // Shutdown stops the streams and listeners but keeps data.
    lifecycle::cleanup_all(&s.app).await;
    assert!(tokio::net::TcpStream::connect("127.0.0.1:21500").await.is_err());
    let Service { app, root, .. } = s;
    drop(app);

    let s = service_in(root, 21500, |_| {}).await;
    assert_eq!(s.app.registry.len(), 0);
    lifecycle::restore_cameras(&s.app).await;
    let mut after: Vec<(String, u64)> = get(&s.app, "/cameras").await.1["cameras"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["id"].as_str().unwrap().to_string(), c["onvif_port"].as_u64().unwrap()))
        .collect();
    let mut expected = before.clone();
    after.sort();
    expected.sort();
    assert_eq!(after, expected);
    let profiles = soap("127.0.0.1:21500", "media_service", "GetProfiles", TRT).await;
    assert!(profiles.contains("token=\"Profile_2\""));
    // New cameras do not collide with restored ports.
    assert_eq!(s.app.ports.allocate().unwrap(), 21502);
    lifecycle::cleanup_all(&s.app).await;
}

#[tokio::test]
async fn restore_skips_cameras_whose_video_is_gone() {
    let Some(video) = sample_video() else { return skipped() };
    let s = service(21550, |_| {}).await;
    let (_, body) = upload(&s.app, Some(video), &fields(&[])).await;
    let id = body["cameras"][0]["id"].as_str().unwrap().to_string();
    lifecycle::cleanup_all(&s.app).await;
    std::fs::remove_file(videos(&s).join(format!("{id}.mp4"))).unwrap();
    let Service { app, root, .. } = s;
    drop(app);

    let s = service_in(root, 21550, |_| {}).await;
    lifecycle::restore_cameras(&s.app).await;
    assert_eq!(s.app.registry.len(), 0);
    // The row is kept, and the camera can still be deleted through the API.
    assert_eq!(s.app.repo.all().unwrap().len(), 1);
    let (status, _) = delete(&s.app, &format!("/cameras/{id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(s.app.repo.all().unwrap().is_empty());
}

// ── Per-camera IPs ─────────────────────────────────────────────────────────
#[tokio::test]
async fn ip_mode_gives_each_camera_its_own_address() {
    let Some(video) = sample_video() else { return skipped() };
    let s = service(21600, |cfg| with_alias_ips(cfg, 21649)).await;
    let scripted = s.scripted.clone().unwrap();

    let cfg = get(&s.app, "/config").await.1;
    assert_eq!(cfg["network_modes"], serde_json::json!(["port", "ip", "group_ip"]));
    assert_eq!(cfg["default_network_mode"], "ip");

    // No network_mode given: with an IP source configured, "ip" is the default.
    let (status, body) = upload(&s.app, Some(video), &fields(&[("camera_count", "2")])).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let cams = body["cameras"].as_array().unwrap();
    let mut ips: Vec<&str> = cams.iter().map(|c| c["camera_ip"].as_str().unwrap()).collect();
    ips.sort();
    assert_eq!(ips, ["127.0.0.11", "127.0.0.12"]);
    for cam in cams {
        let ip = cam["camera_ip"].as_str().unwrap();
        assert_eq!(cam["onvif_port"], 21649);
        assert_eq!(cam["onvif_url"], format!("{ip}:21649"));
        assert_eq!(cam["network_mode"], "ip");
        // Reachable on its own IP only, with its own identity.
        let info = soap(&format!("{ip}:21649"), "device_service", "GetDeviceInformation", TDS).await;
        assert!(info.contains(cam["id"].as_str().unwrap()));
    }
    assert!(tokio::net::TcpStream::connect("127.0.0.13:21649").await.is_err());
    let adds: Vec<String> = scripted.calls().into_iter().filter(|c| c.starts_with("ip addr add")).collect();
    assert_eq!(adds.len(), 2);

    // Deleting a camera removes its address.
    let first = &cams[0];
    scripted.clear_calls();
    delete(&s.app, &format!("/cameras/{}", first["id"].as_str().unwrap())).await;
    assert_eq!(
        scripted.calls(),
        [format!("ip addr del {}/8 dev lo", first["camera_ip"].as_str().unwrap())]
    );
    lifecycle::cleanup_all(&s.app).await;
}

#[tokio::test]
async fn group_ip_mode_puts_a_batch_behind_one_address() {
    let Some(video) = sample_video() else { return skipped() };
    let s = service(21650, |cfg| with_alias_ips(cfg, 80)).await;
    let scripted = s.scripted.clone().unwrap();

    let (status, body) =
        upload(&s.app, Some(video), &fields(&[("camera_count", "3"), ("network_mode", "group_ip")])).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let cams = body["cameras"].as_array().unwrap();
    assert_eq!(cams.len(), 3);
    for (i, cam) in cams.iter().enumerate() {
        assert_eq!(cam["camera_ip"], "127.0.0.11");
        assert_eq!(cam["onvif_port"], 21650 + i as u64);
        assert_eq!(cam["network_mode"], "group_ip");
        let addr = format!("127.0.0.11:{}", 21650 + i);
        assert_eq!(cam["onvif_url"], addr.as_str());
        let info = soap(&addr, "device_service", "GetDeviceInformation", TDS).await;
        assert!(info.contains(cam["id"].as_str().unwrap()));
    }
    assert_eq!(scripted.calls().iter().filter(|c| c.starts_with("ip addr add")).count(), 1);

    // A port-mode camera can live next to them on the host IP.
    let (status, body) = upload(&s.app, Some(video), &fields(&[("network_mode", "port")])).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["cameras"][0]["onvif_port"], 21653);
    assert!(body["cameras"][0].get("camera_ip").is_none());

    // The shared address stays until the last group member is deleted.
    scripted.clear_calls();
    for (i, cam) in cams.iter().enumerate() {
        delete(&s.app, &format!("/cameras/{}", cam["id"].as_str().unwrap())).await;
        let removed = scripted.calls().iter().any(|c| c.starts_with("ip addr del 127.0.0.11"));
        assert_eq!(removed, i == cams.len() - 1, "after deleting member {i}");
    }
    lifecycle::cleanup_all(&s.app).await;
}

#[tokio::test]
async fn camera_ips_are_restored_and_cleaned_up() {
    let Some(video) = sample_video() else { return skipped() };
    let s = service(21700, |cfg| with_alias_ips(cfg, 21749)).await;
    upload(&s.app, Some(video), &fields(&[("camera_count", "2"), ("network_mode", "group_ip")])).await;
    upload(&s.app, Some(video), &fields(&[("network_mode", "ip")])).await;
    assert_eq!(s.app.registry.len(), 3);

    // Shutdown removes exactly the addresses the service added.
    let scripted = s.scripted.clone().unwrap();
    scripted.clear_calls();
    lifecycle::cleanup_all(&s.app).await;
    let mut removed = scripted.calls();
    removed.sort();
    assert_eq!(removed, ["ip addr del 127.0.0.11/8 dev lo", "ip addr del 127.0.0.12/8 dev lo"]);
    let Service { app, root, .. } = s;
    drop(app);

    // Restart: each distinct address is added back once, cameras keep theirs.
    let s = service_in(root, 21700, |cfg| with_alias_ips(cfg, 21749)).await;
    lifecycle::restore_cameras(&s.app).await;
    let mut added: Vec<String> =
        s.scripted.as_ref().unwrap().calls().into_iter().filter(|c| c.starts_with("ip addr add")).collect();
    added.sort();
    assert_eq!(added, ["ip addr add 127.0.0.11/8 dev lo", "ip addr add 127.0.0.12/8 dev lo"]);
    let cams = get(&s.app, "/cameras").await.1["cameras"].as_array().unwrap().clone();
    assert_eq!(cams.len(), 3);
    assert_eq!(cams.iter().filter(|c| c["camera_ip"] == "127.0.0.11").count(), 2);
    assert_eq!(cams.iter().filter(|c| c["camera_ip"] == "127.0.0.12").count(), 1);
    // The pool knows the restored addresses are taken.
    let (_, body) = upload(&s.app, Some(video), &fields(&[("network_mode", "ip")])).await;
    assert_eq!(body["cameras"][0]["camera_ip"], "127.0.0.13");
    lifecycle::cleanup_all(&s.app).await;
}

#[tokio::test]
async fn ip_cameras_fall_back_to_ports_when_ips_are_disabled() {
    let Some(video) = sample_video() else { return skipped() };
    let s = service(21750, |cfg| with_alias_ips(cfg, 80 + 21750)).await;
    upload(&s.app, Some(video), &fields(&[("network_mode", "ip")])).await;
    lifecycle::cleanup_all(&s.app).await;
    let Service { app, root, .. } = s;
    drop(app);

    let s = service_in(root, 21750, |_| {}).await;
    lifecycle::restore_cameras(&s.app).await;
    let cams = get(&s.app, "/cameras").await.1["cameras"].as_array().unwrap().clone();
    assert_eq!(cams.len(), 1);
    assert!(cams[0].get("camera_ip").is_none());
    assert_eq!(cams[0]["network_mode"], "port");
    assert_eq!(cams[0]["onvif_port"], 21750);
    lifecycle::cleanup_all(&s.app).await;
}

// ── Watchdog ───────────────────────────────────────────────────────────────
#[tokio::test]
async fn watchdog_restarts_dead_streams_then_parks() {
    let Some(video) = sample_video() else { return skipped() };
    // Nothing listens on this RTSP port, so the streaming FFmpeg exits at once.
    let s = service(21800, |cfg| {
        cfg.mediamtx_rtsp_port = 1;
        cfg.watchdog_max_restarts = 2;
    })
    .await;
    let (_, body) = upload(&s.app, Some(video), &fields(&[])).await;
    let id = body["cameras"][0]["id"].as_str().unwrap().to_string();

    async fn wait_dead(app: &Arc<App>, id: &str) -> u32 {
        for _ in 0..100 {
            let state = app.registry.get(id).unwrap();
            if !state.ffmpeg.is_alive().await {
                return state.ffmpeg.pid;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("ffmpeg did not exit");
    }

    let mut watchdog = Watchdog::default();
    let mut pids = vec![wait_dead(&s.app, &id).await];
    for _ in 0..2 {
        watchdog.check_once(&s.app).await;
        pids.push(wait_dead(&s.app, &id).await);
    }
    assert!(pids[0] != pids[1] && pids[1] != pids[2], "expected two restarts: {pids:?}");
    assert!(!watchdog.is_parked(&id));

    // Third pass: the restart budget is used up, the camera is parked.
    watchdog.check_once(&s.app).await;
    assert!(watchdog.is_parked(&id));
    watchdog.check_once(&s.app).await;
    assert_eq!(s.app.registry.get(&id).unwrap().ffmpeg.pid, pids[2]);

    // The FFmpeg log captured why it failed.
    let log = s.app.cfg.ffmpeg_logs_dir().join(format!("ffmpeg_{}.log", &id[..8]));
    assert!(std::fs::metadata(&log).map(|m| m.len() > 0).unwrap_or(false));

    // A parked camera is still served over ONVIF and can be deleted.
    let (status, _) = delete(&s.app, &format!("/cameras/{id}")).await;
    assert_eq!(status, StatusCode::OK);
    watchdog.check_once(&s.app).await;
    assert!(!watchdog.is_parked(&id));
}
