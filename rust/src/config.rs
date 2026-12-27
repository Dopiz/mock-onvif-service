//! Env-driven configuration. Single source of truth for every env var.

use std::path::PathBuf;
use std::time::Duration;

/// Where per-camera LAN IPs come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpSource {
    /// No per-camera IPs: every camera shares the host IP (port mode only).
    None,
    /// Secondary addresses on an existing NIC (`ip addr add`). Shared MAC.
    Alias,
    /// One macvlan sub-interface per IP. Unique MAC, optional DHCP.
    Macvlan,
}

#[derive(Debug, Clone)]
pub struct CameraIpConfig {
    pub source: IpSource,
    /// Parent NIC. `None` = auto-detect.
    pub iface: Option<String>,
    pub dhcp: bool,
    pub subnet: String,
    pub ip_start: String,
    pub ip_end: String,
    /// ONVIF port used by cameras that own a whole IP.
    pub onvif_port: u16,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub server_host: String,
    pub server_port: u16,
    pub external_ip: Option<String>,

    pub max_upload_mb: u64,
    pub max_video_size_mb: u64,

    pub data_cleanup_enabled: bool,
    pub data_cleanup_interval_hours: f64,
    pub data_orphan_grace_seconds: u64,

    pub mediamtx_host: String,
    pub mediamtx_rtsp_port: u16,
    /// Advertise `rtsp://<camera ip>` for cameras that have their own IP.
    /// Only correct when mediamtx is reachable on those IPs (same host /
    /// host networking).
    pub rtsp_use_camera_ip: bool,

    pub onvif_port_min: u16,
    pub onvif_port_max: u16,
    pub onvif_username: String,
    pub onvif_password: String,

    pub camera_ip: CameraIpConfig,

    pub data_dir: PathBuf,
    pub logs_dir: PathBuf,

    pub batch_max_workers: usize,
    pub process_kill_grace: Duration,

    pub watchdog_enabled: bool,
    pub watchdog_interval_seconds: u64,
    pub watchdog_max_restarts: u32,
    pub watchdog_restart_cooldown_seconds: u64,

    pub log_cleanup_interval_hours: f64,
}

/// TCP connect probe timeout used when scanning for a free ONVIF port.
/// Do not raise: a scan of the full range must stay fast.
pub const PORT_PROBE_TIMEOUT: Duration = Duration::from_millis(100);

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn string(name: &str, default: &str) -> String {
    var(name).unwrap_or_else(|| default.to_string())
}

fn boolean(name: &str, default: bool) -> bool {
    match var(name) {
        Some(v) => matches!(v.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes"),
        None => default,
    }
}

fn number<T: std::str::FromStr>(name: &str, default: T) -> Result<T, String> {
    match var(name) {
        Some(v) => v
            .trim()
            .parse()
            .map_err(|_| format!("invalid value for {name}: {v:?}")),
        None => Ok(default),
    }
}

impl Config {
    /// Read configuration from the process environment.
    pub fn from_env() -> Result<Self, String> {
        // `CAMERA_IP_*` is the canonical naming; the `MACVLAN_*` names from the
        // Python service are still honoured as fallbacks.
        let source = match var("CAMERA_IP_SOURCE").map(|v| v.to_ascii_lowercase()) {
            Some(v) => match v.as_str() {
                "none" | "off" | "false" => IpSource::None,
                "alias" | "ipalias" => IpSource::Alias,
                "macvlan" => IpSource::Macvlan,
                other => return Err(format!("invalid CAMERA_IP_SOURCE: {other:?}")),
            },
            None if boolean("MACVLAN_ENABLED", false) => IpSource::Macvlan,
            None => IpSource::None,
        };
        let iface = var("CAMERA_IP_IFACE").or_else(|| var("MACVLAN_PARENT_IFACE"));
        let dhcp = boolean("CAMERA_IP_DHCP", boolean("MACVLAN_DHCP", false));
        if source == IpSource::Alias && dhcp {
            return Err("CAMERA_IP_DHCP is only supported with CAMERA_IP_SOURCE=macvlan".into());
        }
        let camera_ip = CameraIpConfig {
            source,
            iface,
            dhcp,
            subnet: var("CAMERA_IP_SUBNET")
                .unwrap_or_else(|| string("MACVLAN_SUBNET", "192.168.0.0/24")),
            ip_start: var("CAMERA_IP_START")
                .unwrap_or_else(|| string("MACVLAN_IP_START", "192.168.0.201")),
            ip_end: var("CAMERA_IP_END")
                .unwrap_or_else(|| string("MACVLAN_IP_END", "192.168.0.250")),
            onvif_port: number("CAMERA_IP_ONVIF_PORT", 80)?,
        };

        let cfg = Config {
            server_host: string("SERVER_HOST", "0.0.0.0"),
            server_port: number("SERVER_PORT", 9999)?,
            external_ip: var("EXTERNAL_IP"),
            max_upload_mb: number("MAX_UPLOAD_MB", 500)?,
            max_video_size_mb: number("MAX_VIDEO_SIZE_MB", 1024)?,
            data_cleanup_enabled: boolean("DATA_CLEANUP_ENABLED", true),
            data_cleanup_interval_hours: number("DATA_CLEANUP_INTERVAL_HOURS", 1.0)?,
            data_orphan_grace_seconds: number("DATA_ORPHAN_GRACE_SECONDS", 300)?,
            mediamtx_host: string("MEDIAMTX_HOST", "127.0.0.1"),
            mediamtx_rtsp_port: number("MEDIAMTX_PORT", 8554)?,
            rtsp_use_camera_ip: boolean("RTSP_USE_CAMERA_IP", false),
            onvif_port_min: number("ONVIF_PORT_MIN", 12000)?,
            onvif_port_max: number("ONVIF_PORT_MAX", 13000)?,
            onvif_username: string("ONVIF_USERNAME", "test"),
            onvif_password: string("ONVIF_PASSWORD", "pass"),
            camera_ip,
            data_dir: PathBuf::from(string("DATA_DIR", "./data")),
            logs_dir: PathBuf::from(string("LOGS_DIR", "./logs")),
            batch_max_workers: number("BATCH_MAX_WORKERS", 20usize)?.max(1),
            process_kill_grace: Duration::from_secs_f64(
                number("PROCESS_KILL_GRACE_SECONDS", 0.5f64)?.max(0.0),
            ),
            watchdog_enabled: boolean("WATCHDOG_ENABLED", true),
            watchdog_interval_seconds: number("WATCHDOG_INTERVAL_SECONDS", 15u64)?.max(1),
            watchdog_max_restarts: number("WATCHDOG_MAX_RESTARTS", 5)?,
            watchdog_restart_cooldown_seconds: number("WATCHDOG_RESTART_COOLDOWN_SECONDS", 300)?,
            log_cleanup_interval_hours: number("LOG_CLEANUP_INTERVAL_HOURS", 24.0)?,
        };
        if cfg.onvif_port_min >= cfg.onvif_port_max {
            return Err("ONVIF_PORT_MIN must be lower than ONVIF_PORT_MAX".into());
        }
        Ok(cfg)
    }

    pub fn max_upload_bytes(&self) -> u64 {
        self.max_upload_mb * 1024 * 1024
    }

    pub fn max_video_size_bytes(&self) -> u64 {
        self.max_video_size_mb * 1024 * 1024
    }

    pub fn videos_dir(&self) -> PathBuf {
        self.data_dir.join("videos")
    }

    pub fn snapshots_dir(&self) -> PathBuf {
        self.data_dir.join("snapshots")
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("service.db")
    }

    pub fn ffmpeg_logs_dir(&self) -> PathBuf {
        self.logs_dir.join("ffmpeg")
    }

    /// Create every directory the service writes to (idempotent).
    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        for dir in [self.videos_dir(), self.snapshots_dir(), self.ffmpeg_logs_dir()] {
            std::fs::create_dir_all(dir)?;
        }
        Ok(())
    }

    /// Defaults with data/log directories under `root`. For tests.
    pub fn for_tests(root: &std::path::Path) -> Self {
        Config {
            server_host: "127.0.0.1".into(),
            server_port: 0,
            external_ip: Some("127.0.0.1".into()),
            max_upload_mb: 500,
            max_video_size_mb: 1024,
            data_cleanup_enabled: false,
            data_cleanup_interval_hours: 1.0,
            data_orphan_grace_seconds: 300,
            mediamtx_host: "127.0.0.1".into(),
            mediamtx_rtsp_port: 8554,
            rtsp_use_camera_ip: false,
            onvif_port_min: 12000,
            onvif_port_max: 13000,
            onvif_username: "test".into(),
            onvif_password: "pass".into(),
            camera_ip: CameraIpConfig {
                source: IpSource::None,
                iface: None,
                dhcp: false,
                subnet: "192.168.0.0/24".into(),
                ip_start: "192.168.0.201".into(),
                ip_end: "192.168.0.250".into(),
                onvif_port: 80,
            },
            data_dir: root.join("data"),
            logs_dir: root.join("logs"),
            batch_max_workers: 20,
            process_kill_grace: Duration::from_millis(500),
            watchdog_enabled: false,
            watchdog_interval_seconds: 15,
            watchdog_max_restarts: 5,
            watchdog_restart_cooldown_seconds: 300,
            log_cleanup_interval_hours: 24.0,
        }
    }
}
