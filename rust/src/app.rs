//! Shared service state. Built once in `main` and passed around as `Arc<App>`.

use std::sync::Arc;

use crate::config::Config;
use crate::db::{CameraRecord, CameraRepository};
use crate::error::Result;
use crate::ipnet::IpProvider;
use crate::onvif::{OnvifContext, OnvifServers};
use crate::ports::PortAllocator;
use crate::registry::RuntimeRegistry;
use crate::schemas::NetMode;
use crate::util::detect_server_ip;

pub struct App {
    pub cfg: Config,
    /// IP advertised in RTSP/ONVIF URLs for cameras without their own IP.
    pub server_ip: String,
    pub repo: CameraRepository,
    pub registry: RuntimeRegistry,
    pub ports: PortAllocator,
    /// Source of per-camera LAN IPs; `None` when disabled.
    pub ips: Option<IpProvider>,
    pub onvif: OnvifServers,
}

impl App {
    pub async fn new(cfg: Config) -> Result<Arc<Self>> {
        let ips = IpProvider::from_config(&cfg.camera_ip).await?;
        let repo = CameraRepository::open(&cfg.db_path())?;
        Ok(Self::assemble(cfg, repo, ips))
    }

    /// Wire up an `App` from already-built parts (also used by tests).
    pub fn assemble(cfg: Config, repo: CameraRepository, ips: Option<IpProvider>) -> Arc<Self> {
        Arc::new(App {
            server_ip: detect_server_ip(cfg.external_ip.as_deref()),
            ports: PortAllocator::new(cfg.onvif_port_min, cfg.onvif_port_max),
            onvif: OnvifServers::new(cfg.snapshots_dir()),
            registry: RuntimeRegistry::default(),
            repo,
            ips,
            cfg,
        })
    }

    /// Network modes an upload may ask for.
    pub fn available_net_modes(&self) -> Vec<NetMode> {
        if self.ips.is_some() {
            vec![NetMode::Port, NetMode::Ip, NetMode::GroupIp]
        } else {
            vec![NetMode::Port]
        }
    }

    /// Mode used when an upload does not ask for one: a camera gets its own
    /// IP whenever an IP source is configured.
    pub fn default_net_mode(&self) -> NetMode {
        if self.ips.is_some() { NetMode::Ip } else { NetMode::Port }
    }

    /// Host part of the RTSP URL advertised for a camera.
    fn rtsp_host<'a>(&'a self, rec: &'a CameraRecord) -> &'a str {
        match &rec.camera_ip {
            Some(ip) if self.cfg.rtsp_use_camera_ip => ip,
            _ => &self.server_ip,
        }
    }

    pub fn rtsp_url(&self, rec: &CameraRecord) -> String {
        format!("rtsp://{}:{}/{}", self.rtsp_host(rec), self.cfg.mediamtx_rtsp_port, rec.camera_id)
    }

    pub fn rtsp_url_sub(&self, rec: &CameraRecord) -> String {
        format!("{}_sub", self.rtsp_url(rec))
    }

    /// `ip:port` an NVR uses to add the camera.
    pub fn onvif_address(&self, rec: &CameraRecord) -> String {
        format!("{}:{}", rec.camera_ip.as_deref().unwrap_or(&self.server_ip), rec.onvif_port)
    }

    pub fn onvif_context(&self, rec: &CameraRecord) -> OnvifContext {
        let (video_bitrate_kbps, audio_bitrate_kbps) = rec.video_params.onvif_bitrates();
        OnvifContext {
            camera_id: rec.camera_id.clone(),
            rtsp_url: self.rtsp_url(rec),
            width: rec.video_params.width,
            height: rec.video_params.height,
            fps: rec.video_params.fps,
            video_bitrate_kbps,
            audio_bitrate_kbps,
            sub_profile: rec.sub_profile,
            manufacturer: rec.manufacturer.clone(),
            shared_video_id: rec.shared_video_id.clone(),
            server_port: rec.onvif_port,
        }
    }
}
