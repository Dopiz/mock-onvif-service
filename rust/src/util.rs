//! Small shared helpers.

use std::net::UdpSocket;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// IP advertised to NVRs and the Web UI in RTSP/ONVIF URLs.
pub fn detect_server_ip(external_ip: Option<&str>) -> String {
    if let Some(ip) = external_ip {
        return ip.to_string();
    }
    // No packet is sent: connecting a UDP socket only selects the route.
    UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| {
            s.connect("8.8.8.8:80")?;
            s.local_addr()
        })
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|_| "127.0.0.1".to_string())
}

pub fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Format a float the way Python's `str(float)` does (`30.0`, `29.97`).
/// FFmpeg arguments and SOAP responses keep that format for compatibility.
pub fn pyfloat(v: f64) -> String {
    format!("{v:?}")
}

/// First 8 characters of an id, used in log lines, log file names and
/// interface names.
pub fn short(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

/// `foo.mp4` -> `foo_sub.mp4` (sub-stream file that sits next to the main one).
pub fn sub_path_for(video: &Path) -> PathBuf {
    let name = video.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    video.with_file_name(name.replace(".mp4", "_sub.mp4"))
}

/// (year, month, day, hour, minute, second) in UTC for a unix timestamp.
pub fn utc_civil(unix: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = unix.div_euclid(86_400);
    let secs = unix.rem_euclid(86_400);
    // Howard Hinnant's civil-from-days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day, (secs / 3600) as u32, (secs % 3600 / 60) as u32, (secs % 60) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pyfloat_matches_python_str() {
        assert_eq!(pyfloat(30.0), "30.0");
        assert_eq!(pyfloat(29.97), "29.97");
        assert_eq!(pyfloat(4.0 * 1.2), "4.8");
        assert_eq!(pyfloat(0.5), "0.5");
    }

    #[test]
    fn utc_civil_known_dates() {
        assert_eq!(utc_civil(0), (1970, 1, 1, 0, 0, 0));
        assert_eq!(utc_civil(1_700_000_000), (2023, 11, 14, 22, 13, 20));
        assert_eq!(utc_civil(951_782_400), (2000, 2, 29, 0, 0, 0));
    }

    #[test]
    fn sub_path() {
        assert_eq!(sub_path_for(Path::new("data/videos/a.mp4")), Path::new("data/videos/a_sub.mp4"));
    }

    #[test]
    fn external_ip_wins() {
        assert_eq!(detect_server_ip(Some("10.1.2.3")), "10.1.2.3");
    }
}
