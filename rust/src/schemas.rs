//! Request validation for `POST /upload`.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::error::{FieldError, Result, ServiceError};

// ── Validation ranges (also served to the Web UI by `GET /config`) ─────────
pub const WIDTH_RANGE: (u32, u32) = (320, 7680);
pub const HEIGHT_RANGE: (u32, u32) = (240, 4320);
pub const FPS_RANGE: (f64, f64) = (1.0, 60.0);
pub const VIDEO_BITRATE_MBPS_RANGE: (f64, f64) = (0.5, 50.0);
pub const VALID_AUDIO_BITRATES: [&str; 4] = ["64k", "128k", "192k", "256k"];

pub const MIN_DURATION: f64 = 5.0;
pub const MAX_DURATION: f64 = 180.0;
pub const MIN_SPEED: f64 = 0.5;
pub const MAX_SPEED: f64 = 4.0;
/// Seconds added when the last frame is extended.
pub const EXTEND_FRAME_DURATION: u32 = 10;

// Sub-profile (secondary stream). Shared by the encoder and the SOAP
// responses: these MUST match the actual encoder output.
pub const SUB_PROFILE_WIDTH: u32 = 640;
pub const SUB_PROFILE_HEIGHT: u32 = 360;
pub const SUB_PROFILE_FPS: u32 = 24;
pub const SUB_PROFILE_BITRATE_KBPS: u32 = 750;

pub const MAX_CAMERA_COUNT: u32 = 100;
pub const DEFAULT_MANUFACTURER: &str = "MockONVIF";

fn default_width() -> u32 {
    1920
}
fn default_height() -> u32 {
    1080
}
fn default_fps() -> f64 {
    30.0
}
fn default_video_bitrate() -> String {
    "4M".into()
}
fn default_audio_bitrate() -> String {
    "128k".into()
}

/// Encoder settings. Stored as a JSON blob in the `video_params` column.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VideoParams {
    #[serde(default = "default_width")]
    pub width: u32,
    #[serde(default = "default_height")]
    pub height: u32,
    #[serde(default = "default_fps")]
    pub fps: f64,
    #[serde(default = "default_video_bitrate")]
    pub video_bitrate: String,
    #[serde(default = "default_audio_bitrate")]
    pub audio_bitrate: String,
}

impl Default for VideoParams {
    fn default() -> Self {
        VideoParams {
            width: default_width(),
            height: default_height(),
            fps: default_fps(),
            video_bitrate: default_video_bitrate(),
            audio_bitrate: default_audio_bitrate(),
        }
    }
}

impl VideoParams {
    /// Video bitrate in Mbit/s (`"2.5M"` -> `2.5`).
    pub fn video_bitrate_mbps(&self) -> Option<f64> {
        self.video_bitrate.trim_end_matches('M').parse::<f64>().ok().filter(|v| v.is_finite())
    }

    pub fn validate(mut self) -> Result<Self> {
        let mut errors = Vec::new();
        if !(WIDTH_RANGE.0..=WIDTH_RANGE.1).contains(&self.width) {
            errors.push(FieldError::new(
                "width",
                format!("Width must be between {} and {}", WIDTH_RANGE.0, WIDTH_RANGE.1),
            ));
        }
        if !(HEIGHT_RANGE.0..=HEIGHT_RANGE.1).contains(&self.height) {
            errors.push(FieldError::new(
                "height",
                format!("Height must be between {} and {}", HEIGHT_RANGE.0, HEIGHT_RANGE.1),
            ));
        }
        if !(self.fps >= FPS_RANGE.0 && self.fps <= FPS_RANGE.1) {
            errors.push(FieldError::new(
                "fps",
                format!("FPS must be between {} and {}", FPS_RANGE.0, FPS_RANGE.1),
            ));
        } else {
            self.fps = (self.fps * 10.0).round() / 10.0;
        }
        match self.video_bitrate_mbps() {
            None => errors.push(FieldError::new(
                "video_bitrate",
                "Invalid video bitrate format. Use format like '2.5M'",
            )),
            Some(v) if !(VIDEO_BITRATE_MBPS_RANGE.0..=VIDEO_BITRATE_MBPS_RANGE.1).contains(&v) => {
                errors.push(FieldError::new(
                    "video_bitrate",
                    format!(
                        "Video bitrate must be between {}M and {}M",
                        VIDEO_BITRATE_MBPS_RANGE.0, VIDEO_BITRATE_MBPS_RANGE.1
                    ),
                ))
            }
            Some(_) => {}
        }
        if !VALID_AUDIO_BITRATES.contains(&self.audio_bitrate.as_str()) {
            errors.push(FieldError::new(
                "audio_bitrate",
                format!("Audio bitrate must be one of: {}", VALID_AUDIO_BITRATES.join(", ")),
            ));
        }
        if errors.is_empty() {
            Ok(self)
        } else {
            Err(ServiceError::InvalidFields(errors))
        }
    }

    /// `(video_kbps, audio_kbps)` as advertised over ONVIF.
    pub fn onvif_bitrates(&self) -> (u32, u32) {
        let video = (self.video_bitrate_mbps().unwrap_or(4.0) * 1024.0) as u32;
        let audio = self.audio_bitrate.trim_end_matches('k').parse().unwrap_or(128);
        (video, audio)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct EditParams {
    pub trim_start: f64,
    pub trim_end: Option<f64>,
    pub speed: f64,
    pub extend_last_frame: bool,
}

impl Default for EditParams {
    fn default() -> Self {
        EditParams { trim_start: 0.0, trim_end: None, speed: 1.0, extend_last_frame: false }
    }
}

impl EditParams {
    pub fn validate(mut self) -> Result<Self> {
        let mut errors = Vec::new();
        if !self.trim_start.is_finite() {
            errors.push(FieldError::new("trim_start", "Start time must be a number"));
        }
        if !(self.speed >= MIN_SPEED && self.speed <= MAX_SPEED) {
            errors.push(FieldError::new(
                "speed",
                format!("Speed must be between {MIN_SPEED} and {MAX_SPEED}"),
            ));
        }
        // Zero / negative end time means "until the end of the file".
        self.trim_end = self.trim_end.filter(|v| *v > 0.0);
        if let Some(end) = self.trim_end {
            if !end.is_finite() || end <= self.trim_start {
                errors.push(FieldError::new("trim_end", "End time must be greater than start time"));
            } else if errors.is_empty() {
                let extend = if self.extend_last_frame { EXTEND_FRAME_DURATION as f64 } else { 0.0 };
                let output = (end - self.trim_start) / self.speed + extend;
                if output < MIN_DURATION {
                    errors.push(FieldError::new(
                        "trim_end",
                        format!("Output duration must be at least {MIN_DURATION} seconds"),
                    ));
                } else if output > MAX_DURATION {
                    errors.push(FieldError::new(
                        "trim_end",
                        format!("Output duration cannot exceed {MAX_DURATION} seconds"),
                    ));
                }
            }
        }
        if errors.is_empty() {
            Ok(self)
        } else {
            Err(ServiceError::InvalidFields(errors))
        }
    }

    pub fn has_edits(&self) -> bool {
        self.trim_start > 0.0
            || self.trim_end.is_some()
            || self.speed != 1.0
            || self.extend_last_frame
    }
}

/// How a camera is reached on the network.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NetMode {
    /// Host IP, one ONVIF port per camera.
    Port,
    /// One LAN IP per camera, fixed ONVIF port.
    Ip,
    /// One LAN IP shared by every camera of an upload, one port each.
    GroupIp,
}

impl NetMode {
    pub fn as_str(self) -> &'static str {
        match self {
            NetMode::Port => "port",
            NetMode::Ip => "ip",
            NetMode::GroupIp => "group_ip",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "port" => Some(NetMode::Port),
            "ip" => Some(NetMode::Ip),
            "group_ip" => Some(NetMode::GroupIp),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct UploadRequest {
    pub camera_count: u32,
    pub sub_profile: bool,
    pub manufacturer: String,
    pub video_params: VideoParams,
    pub edit_params: Option<EditParams>,
    /// `None` = use the service default.
    pub net_mode: Option<NetMode>,
}

/// The camera name ends up in SOAP XML and in the Web UI, so keep it to
/// letters, digits, whitespace, `_`, `-` and `.` (1-50 characters).
pub fn validate_manufacturer(name: &str) -> Result<()> {
    let count = name.chars().count();
    let ok = (1..=50).contains(&count)
        && name.chars().all(|c| c.is_alphanumeric() || c.is_whitespace() || "_-.".contains(c));
    if ok {
        Ok(())
    } else {
        Err(ServiceError::InvalidFields(vec![FieldError::new(
            "manufacturer",
            "Camera name may only contain letters, digits, spaces, underscores, hyphens and \
             dots (1-50 characters)",
        )]))
    }
}

fn is_true(v: Option<&str>) -> bool {
    v.map(|s| s.eq_ignore_ascii_case("true")).unwrap_or(false)
}

impl UploadRequest {
    /// Build a request from the multipart text fields. Empty fields count as
    /// absent, so the defaults above stay the single source of truth.
    pub fn from_form(form: &HashMap<String, String>) -> Result<Self> {
        let opt = |name: &str| form.get(name).map(|s| s.as_str()).filter(|s| !s.is_empty());

        fn parse<T: std::str::FromStr>(field: &str, raw: &str, what: &str) -> Result<T> {
            raw.trim().parse().map_err(|_| {
                ServiceError::Validation(format!("Invalid {what} parameters: bad {field} {raw:?}"))
            })
        }

        let mut video = VideoParams::default();
        if let Some(v) = opt("width") {
            video.width = parse("width", v, "video")?;
        }
        if let Some(v) = opt("height") {
            video.height = parse("height", v, "video")?;
        }
        if let Some(v) = opt("fps") {
            video.fps = parse("fps", v, "video")?;
        }
        if let Some(v) = opt("video_bitrate") {
            video.video_bitrate = v.to_string();
        }
        if let Some(v) = opt("audio_bitrate") {
            video.audio_bitrate = v.to_string();
        }
        let video_params = video.validate()?;

        let mut edit = EditParams::default();
        if let Some(v) = opt("trim_start") {
            edit.trim_start = parse("trim_start", v, "edit")?;
        }
        if let Some(v) = opt("trim_end") {
            edit.trim_end = Some(parse("trim_end", v, "edit")?);
        }
        if let Some(v) = opt("speed") {
            edit.speed = parse("speed", v, "edit")?;
        }
        edit.extend_last_frame = is_true(opt("extend_last_frame"));
        let edit = edit.validate()?;
        let edit_params = edit.has_edits().then_some(edit);

        // The web form posts "camera_name"; internally it is the manufacturer
        // reported by ONVIF GetDeviceInformation.
        let manufacturer = opt("camera_name")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_MANUFACTURER)
            .to_string();
        validate_manufacturer(&manufacturer)?;

        let camera_count: u32 = match opt("camera_count") {
            Some(v) => v.trim().parse().map_err(|_| {
                ServiceError::InvalidFields(vec![FieldError::new(
                    "camera_count",
                    "Camera count must be a whole number",
                )])
            })?,
            None => 1,
        };
        if !(1..=MAX_CAMERA_COUNT).contains(&camera_count) {
            return Err(ServiceError::InvalidFields(vec![FieldError::new(
                "camera_count",
                format!("Camera count must be between 1 and {MAX_CAMERA_COUNT}"),
            )]));
        }

        let net_mode = match opt("network_mode") {
            Some(v) => Some(NetMode::parse(v).ok_or_else(|| {
                ServiceError::InvalidFields(vec![FieldError::new(
                    "network_mode",
                    "Network mode must be one of: port, ip, group_ip",
                )])
            })?),
            None => None,
        };

        Ok(UploadRequest {
            camera_count,
            sub_profile: is_true(opt("sub_profile")),
            manufacturer,
            video_params,
            edit_params,
            net_mode,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn fields(err: ServiceError) -> Vec<String> {
        match err {
            ServiceError::InvalidFields(d) => d.into_iter().map(|f| f.loc[0].clone()).collect(),
            other => panic!("expected InvalidFields, got {other:?}"),
        }
    }

    #[test]
    fn defaults() {
        let req = UploadRequest::from_form(&form(&[])).unwrap();
        assert_eq!(req.camera_count, 1);
        assert!(!req.sub_profile);
        assert_eq!(req.manufacturer, "MockONVIF");
        assert_eq!(req.video_params, VideoParams::default());
        assert_eq!(req.edit_params, None);
        assert_eq!(req.net_mode, None);
    }

    #[test]
    fn empty_fields_count_as_absent() {
        let req = UploadRequest::from_form(&form(&[("width", ""), ("camera_name", "  ")])).unwrap();
        assert_eq!(req.video_params.width, 1920);
        assert_eq!(req.manufacturer, "MockONVIF");
    }

    #[test]
    fn video_param_bounds() {
        for (field, value) in [
            ("width", "319"),
            ("width", "7681"),
            ("height", "239"),
            ("height", "4321"),
            ("fps", "0.5"),
            ("fps", "61"),
            ("fps", "nan"),
            ("video_bitrate", "0.4M"),
            ("video_bitrate", "51M"),
            ("video_bitrate", "fast"),
            ("audio_bitrate", "96k"),
        ] {
            let err = UploadRequest::from_form(&form(&[(field, value)])).unwrap_err();
            assert_eq!(fields(err), vec![field.to_string()], "{field}={value}");
        }
        for (field, value) in [("width", "320"), ("height", "4320"), ("fps", "60"), ("video_bitrate", "50M")] {
            assert!(UploadRequest::from_form(&form(&[(field, value)])).is_ok(), "{field}={value}");
        }
    }

    #[test]
    fn non_numeric_video_param_is_a_validation_error() {
        let err = UploadRequest::from_form(&form(&[("width", "wide")])).unwrap_err();
        assert!(matches!(err, ServiceError::Validation(_)));
        assert_eq!(err.http_status(), 400);
    }

    #[test]
    fn fps_is_rounded_to_one_decimal() {
        let req = UploadRequest::from_form(&form(&[("fps", "29.97")])).unwrap();
        assert_eq!(req.video_params.fps, 30.0);
        let req = UploadRequest::from_form(&form(&[("fps", "23.976")])).unwrap();
        assert_eq!(req.video_params.fps, 24.0);
    }

    #[test]
    fn edit_params_trim_and_duration() {
        let req = UploadRequest::from_form(&form(&[("trim_start", "5"), ("trim_end", "20")])).unwrap();
        let edit = req.edit_params.unwrap();
        assert_eq!((edit.trim_start, edit.trim_end), (5.0, Some(20.0)));

        // end <= start
        let err = UploadRequest::from_form(&form(&[("trim_start", "10"), ("trim_end", "10")]));
        assert_eq!(fields(err.unwrap_err()), vec!["trim_end"]);
        // too short: 4 s
        let err = UploadRequest::from_form(&form(&[("trim_end", "4")]));
        assert_eq!(fields(err.unwrap_err()), vec!["trim_end"]);
        // too long: 200 s
        let err = UploadRequest::from_form(&form(&[("trim_end", "200")]));
        assert_eq!(fields(err.unwrap_err()), vec!["trim_end"]);
        // 200 s at 2x = 100 s is fine
        assert!(UploadRequest::from_form(&form(&[("trim_end", "200"), ("speed", "2")])).is_ok());
        // 4 s + 10 s extension is fine
        assert!(UploadRequest::from_form(&form(&[("trim_end", "4"), ("extend_last_frame", "true")])).is_ok());
    }

    #[test]
    fn zero_trim_end_means_no_trim() {
        let req = UploadRequest::from_form(&form(&[("trim_end", "0")])).unwrap();
        assert_eq!(req.edit_params, None);
    }

    #[test]
    fn speed_bounds() {
        for v in ["0.4", "4.1"] {
            let err = UploadRequest::from_form(&form(&[("speed", v)])).unwrap_err();
            assert_eq!(fields(err), vec!["speed"]);
        }
        let req = UploadRequest::from_form(&form(&[("speed", "2")])).unwrap();
        assert_eq!(req.edit_params.unwrap().speed, 2.0);
    }

    #[test]
    fn manufacturer_whitelist() {
        for good in ["Axis Communications", "cam_01-b.v2", "攝影機 1", &"x".repeat(50)] {
            assert!(validate_manufacturer(good).is_ok(), "{good}");
        }
        for bad in ["", "<script>", "a&b", "a/b", "quote\"", &"x".repeat(51)] {
            assert!(validate_manufacturer(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn camera_count_bounds() {
        for v in ["0", "101", "-1", "many"] {
            let err = UploadRequest::from_form(&form(&[("camera_count", v)])).unwrap_err();
            assert_eq!(fields(err), vec!["camera_count"], "{v}");
        }
        assert_eq!(UploadRequest::from_form(&form(&[("camera_count", "100")])).unwrap().camera_count, 100);
    }

    #[test]
    fn network_mode() {
        let req = UploadRequest::from_form(&form(&[("network_mode", "group_ip")])).unwrap();
        assert_eq!(req.net_mode, Some(NetMode::GroupIp));
        assert!(UploadRequest::from_form(&form(&[("network_mode", "bridge")])).is_err());
    }

    #[test]
    fn onvif_bitrates() {
        let p = VideoParams { video_bitrate: "2.5M".into(), audio_bitrate: "64k".into(), ..Default::default() };
        assert_eq!(p.onvif_bitrates(), (2560, 64));
    }

    #[test]
    fn video_params_json_round_trip_matches_python_shape() {
        let json = r#"{"width": 1280, "height": 720, "fps": 25.0, "video_bitrate": "2M", "audio_bitrate": "64k"}"#;
        let p: VideoParams = serde_json::from_str(json).unwrap();
        assert_eq!(p.width, 1280);
        let back: serde_json::Value = serde_json::to_value(&p).unwrap();
        assert_eq!(back, serde_json::from_str::<serde_json::Value>(json).unwrap());
    }
}
