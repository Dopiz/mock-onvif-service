//! In-process ONVIF HTTP endpoints: one listener per camera.
//!
//! Each camera gets its own `(ip, port)` listener backed by a small axum
//! router that carries the camera's context. Starting a camera fails
//! immediately when the address cannot be bound.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::header::{CONTENT_TYPE, HOST};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::soap::{dispatch_device, dispatch_media, OnvifContext};
use crate::error::{Result, ServiceError};
use crate::util::short;

struct CameraState {
    ctx: OnvifContext,
    snapshots_dir: PathBuf,
}

struct Handle {
    addr: SocketAddr,
    shutdown: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

/// All running ONVIF listeners, keyed by camera id.
pub struct OnvifServers {
    snapshots_dir: PathBuf,
    servers: Mutex<HashMap<String, Handle>>,
}

/// Split a `Host` header into (host, port). The port defaults to 80.
fn split_host(host: &str) -> (String, u16) {
    match host.rsplit_once(':') {
        Some((ip, port)) => (ip.to_string(), port.parse().unwrap_or(80)),
        None => (host.to_string(), 80),
    }
}

fn soap_response(body: String) -> Response {
    ([(CONTENT_TYPE, "application/soap+xml; charset=utf-8")], body).into_response()
}

/// Host and port the client used to reach us; echoed back in service URLs so
/// they stay reachable through NAT / port mappings.
fn request_host(headers: &HeaderMap) -> (String, u16) {
    split_host(headers.get(HOST).and_then(|h| h.to_str().ok()).unwrap_or("localhost"))
}

async fn device_service(State(st): State<Arc<CameraState>>, headers: HeaderMap, body: Bytes) -> Response {
    let (ip, port) = request_host(&headers);
    let xml = String::from_utf8_lossy(&body);
    tracing::debug!("[{}] device request", short(&st.ctx.camera_id));
    soap_response(dispatch_device(&st.ctx, &xml, &ip, port))
}

async fn media_service(State(st): State<Arc<CameraState>>, headers: HeaderMap, body: Bytes) -> Response {
    let (ip, port) = request_host(&headers);
    let xml = String::from_utf8_lossy(&body);
    tracing::debug!("[{}] media request", short(&st.ctx.camera_id));
    soap_response(dispatch_media(&st.ctx, &xml, &ip, port))
}

async fn snapshot(State(st): State<Arc<CameraState>>) -> Response {
    let path = st.snapshots_dir.join(format!("{}.jpg", st.ctx.snapshot_id()));
    match tokio::fs::read(&path).await {
        Ok(bytes) => ([(CONTENT_TYPE, "image/jpeg")], bytes).into_response(),
        Err(_) => (StatusCode::NOT_FOUND, "Snapshot not available").into_response(),
    }
}

async fn wsdl() -> Response {
    ([(CONTENT_TYPE, "text/xml; charset=utf-8")], "<?xml version=\"1.0\"?><definitions/>").into_response()
}

async fn health(State(st): State<Arc<CameraState>>) -> Response {
    Json(json!({ "status": "ok", "camera_id": st.ctx.camera_id })).into_response()
}

/// Router serving one camera's ONVIF endpoints.
pub fn camera_router(ctx: OnvifContext, snapshots_dir: PathBuf) -> Router {
    Router::new()
        .route("/onvif/device_service", post(device_service))
        .route("/onvif/media_service", post(media_service))
        .route("/snapshot.jpg", get(snapshot))
        .route("/onvif/device_service.wsdl", get(wsdl))
        .route("/onvif/media_service.wsdl", get(wsdl))
        .route("/health", get(health))
        .with_state(Arc::new(CameraState { ctx, snapshots_dir }))
}

impl OnvifServers {
    pub fn new(snapshots_dir: PathBuf) -> Self {
        OnvifServers { snapshots_dir, servers: Mutex::new(HashMap::new()) }
    }

    fn servers(&self) -> std::sync::MutexGuard<'_, HashMap<String, Handle>> {
        self.servers.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Start serving a camera on `bind_ip:ctx.server_port` (all interfaces
    /// when `bind_ip` is `None`). Replaces a previous listener for the camera.
    pub async fn start(&self, ctx: OnvifContext, bind_ip: Option<&str>) -> Result<()> {
        self.stop(&ctx.camera_id).await;
        let host = bind_ip.unwrap_or("0.0.0.0");
        let port = ctx.server_port;
        let listener = TcpListener::bind((host, port)).await.map_err(|e| {
            ServiceError::OnvifStart(format!("Cannot listen for ONVIF on {host}:{port}: {e}"))
        })?;
        let addr = listener
            .local_addr()
            .map_err(|e| ServiceError::OnvifStart(format!("ONVIF listener on {host}:{port}: {e}")))?;
        let camera_id = ctx.camera_id.clone();
        let router = camera_router(ctx, self.snapshots_dir.clone());
        let (shutdown, stopped) = oneshot::channel::<()>();
        let id = camera_id.clone();
        let task = tokio::spawn(async move {
            let served = axum::serve(listener, router)
                .with_graceful_shutdown(async {
                    let _ = stopped.await;
                })
                .await;
            if let Err(e) = served {
                tracing::error!("ONVIF listener for {} failed: {e}", short(&id));
            }
        });
        tracing::info!("ONVIF serving camera {} on {addr}", short(&camera_id));
        self.servers().insert(camera_id, Handle { addr, shutdown, task });
        Ok(())
    }

    /// Stop a camera's listener. The port is free again when this returns.
    pub async fn stop(&self, camera_id: &str) {
        let handle = self.servers().remove(camera_id);
        if let Some(handle) = handle {
            Self::shut_down(handle).await;
        }
    }

    async fn shut_down(handle: Handle) {
        let Handle { shutdown, mut task, .. } = handle;
        let _ = shutdown.send(());
        // Graceful shutdown waits for open keep-alive connections; NVRs hold
        // those for a long time, so cut them off after a short wait.
        if tokio::time::timeout(Duration::from_millis(500), &mut task).await.is_err() {
            task.abort();
            let _ = task.await;
        }
    }

    pub async fn stop_all(&self) {
        let handles: Vec<Handle> = self.servers().drain().map(|(_, h)| h).collect();
        let mut set = tokio::task::JoinSet::new();
        for handle in handles {
            set.spawn(Self::shut_down(handle));
        }
        while set.join_next().await.is_some() {}
    }

    /// False when the camera has no listener or its task died.
    pub fn is_alive(&self, camera_id: &str) -> bool {
        self.servers().get(camera_id).is_some_and(|h| !h.task.is_finished())
    }

    /// Address a camera is listening on.
    pub fn addr(&self, camera_id: &str) -> Option<SocketAddr> {
        self.servers().get(camera_id).map(|h| h.addr)
    }

    pub fn len(&self) -> usize {
        self.servers().len()
    }

    pub fn is_empty(&self) -> bool {
        self.servers().is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::onvif::soap::tests::{ctx, request};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    /// Minimal HTTP/1.1 client: returns (status line, headers + body).
    async fn http(addr: SocketAddr, method: &str, path: &str, body: &str) -> (String, String) {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "{method} {path} HTTP/1.1\r\nHost: 192.168.1.50:{}\r\nConnection: close\r\n\
             Content-Length: {}\r\n\r\n{body}",
            addr.port(),
            body.len()
        );
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut out = Vec::new();
        stream.read_to_end(&mut out).await.unwrap();
        let text = String::from_utf8_lossy(&out).into_owned();
        let status = text.lines().next().unwrap_or("").to_string();
        (status, text)
    }

    fn free_port_ctx() -> OnvifContext {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mut c = ctx();
        c.server_port = port;
        c
    }

    #[test]
    fn host_header_parsing() {
        assert_eq!(split_host("192.168.1.5:12001"), ("192.168.1.5".into(), 12001));
        assert_eq!(split_host("192.168.1.5"), ("192.168.1.5".into(), 80));
        assert_eq!(split_host("cam.local:abc"), ("cam.local".into(), 80));
    }

    #[tokio::test]
    async fn serves_soap_snapshot_and_health() {
        let dir = tempfile::tempdir().unwrap();
        let servers = OnvifServers::new(dir.path().to_path_buf());
        let c = free_port_ctx();
        std::fs::write(dir.path().join(format!("{}.jpg", c.camera_id)), b"JPEGDATA").unwrap();
        servers.start(c.clone(), Some("127.0.0.1")).await.unwrap();
        let addr = servers.addr(&c.camera_id).unwrap();
        assert!(servers.is_alive(&c.camera_id));

        let body = request("GetCapabilities", "http://www.onvif.org/ver10/device/wsdl", "");
        let (status, text) = http(addr, "POST", "/onvif/device_service", &body).await;
        assert!(status.contains("200"), "{status}");
        assert!(text.contains("content-type: application/soap+xml; charset=utf-8"));
        // Service URLs echo the Host header the client used.
        assert!(text.contains(&format!("http://192.168.1.50:{}/onvif/media_service", addr.port())));

        let body = request("GetProfiles", "http://www.onvif.org/ver10/media/wsdl", "");
        let (status, text) = http(addr, "POST", "/onvif/media_service", &body).await;
        assert!(status.contains("200"));
        assert!(text.contains("<trt:GetProfilesResponse>"));

        let (status, text) = http(addr, "GET", "/snapshot.jpg", "").await;
        assert!(status.contains("200"));
        assert!(text.ends_with("JPEGDATA"));

        let (_, text) = http(addr, "GET", "/health", "").await;
        assert!(text.contains(&c.camera_id));
        let (status, _) = http(addr, "GET", "/onvif/device_service.wsdl", "").await;
        assert!(status.contains("200"));
        servers.stop_all().await;
    }

    #[tokio::test]
    async fn missing_snapshot_is_404() {
        let dir = tempfile::tempdir().unwrap();
        let servers = OnvifServers::new(dir.path().to_path_buf());
        let c = free_port_ctx();
        servers.start(c.clone(), Some("127.0.0.1")).await.unwrap();
        let (status, _) = http(servers.addr(&c.camera_id).unwrap(), "GET", "/snapshot.jpg", "").await;
        assert!(status.contains("404"));
        servers.stop_all().await;
    }

    #[tokio::test]
    async fn stop_frees_the_port_even_with_open_connections() {
        let dir = tempfile::tempdir().unwrap();
        let servers = OnvifServers::new(dir.path().to_path_buf());
        let c = free_port_ctx();
        servers.start(c.clone(), Some("127.0.0.1")).await.unwrap();
        let addr = servers.addr(&c.camera_id).unwrap();
        // An idle keep-alive connection, like an NVR would hold.
        let _idle = TcpStream::connect(addr).await.unwrap();
        servers.stop(&c.camera_id).await;
        assert!(!servers.is_alive(&c.camera_id));
        assert!(servers.is_empty());
        // Same port can be served again right away.
        servers.start(c.clone(), Some("127.0.0.1")).await.unwrap();
        servers.stop_all().await;
    }

    #[tokio::test]
    async fn bind_conflict_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let servers = OnvifServers::new(dir.path().to_path_buf());
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut c = ctx();
        c.server_port = taken.local_addr().unwrap().port();
        let err = servers.start(c, Some("127.0.0.1")).await.unwrap_err();
        assert!(matches!(err, ServiceError::OnvifStart(_)));
        assert!(servers.is_empty());
    }
}
