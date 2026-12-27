//! FFmpeg command construction. Pure functions that return argv lists.

use std::path::Path;

use crate::schemas::{EXTEND_FRAME_DURATION, SUB_PROFILE_BITRATE_KBPS, SUB_PROFILE_FPS};
use crate::util::pyfloat;

fn s(v: impl AsRef<str>) -> String {
    v.as_ref().to_string()
}

fn path(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// `atempo` only supports 0.5-2.0 per filter, so chain it for wider ranges.
pub fn build_atempo_chain(speed: f64) -> Vec<String> {
    if speed == 1.0 {
        return Vec::new();
    }
    let mut filters = Vec::new();
    let mut remaining = speed;
    while remaining > 2.0 {
        filters.push(s("atempo=2.0"));
        remaining /= 2.0;
    }
    while remaining < 0.5 {
        filters.push(s("atempo=0.5"));
        remaining /= 0.5;
    }
    if (remaining - 1.0).abs() > 0.001 {
        filters.push(format!("atempo={remaining:.4}"));
    }
    filters
}

/// Human-readable summary of edits for log messages.
pub fn build_edit_description(
    trim_start: f64,
    trim_duration: Option<f64>,
    speed: f64,
    extend_last_frame: bool,
) -> String {
    let mut parts = Vec::new();
    if let Some(d) = trim_duration {
        parts.push(format!("trim:{}-{}s", pyfloat(trim_start), pyfloat(trim_start + d)));
    }
    if speed != 1.0 {
        parts.push(format!("speed:{}x", pyfloat(speed)));
    }
    if extend_last_frame {
        parts.push(format!("extend:+{EXTEND_FRAME_DURATION}s"));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" ({})", parts.join(", "))
    }
}

fn h264_encoder_args(video_bitrate: &str, maxrate: &str, bufsize: &str, gop: u32, fps: f64) -> Vec<String> {
    vec![
        s("-c:v"), s("libx264"),
        s("-preset"), s("medium"),
        s("-profile:v"), s("baseline"),
        s("-level"), s("3.1"),
        s("-pix_fmt"), s("yuv420p"),
        s("-b:v"), s(video_bitrate),
        s("-maxrate"), s(maxrate),
        s("-bufsize"), s(bufsize),
        s("-g"), gop.to_string(),
        s("-keyint_min"), gop.to_string(),
        s("-sc_threshold"), s("0"),
        s("-r"), pyfloat(fps),
    ]
}

fn aac_encoder_args(audio_bitrate: &str) -> Vec<String> {
    vec![
        s("-c:a"), s("aac"),
        s("-b:a"), s(audio_bitrate),
        s("-ar"), s("16000"),
        s("-ac"), s("1"),
        s("-profile:a"), s("aac_low"),
    ]
}

pub struct TranscodeArgs<'a> {
    pub input: &'a Path,
    pub output: &'a Path,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub video_bitrate: &'a str,
    pub audio_bitrate: &'a str,
    pub trim_start: f64,
    pub trim_duration: Option<f64>,
    pub video_filters_extra: &'a [String],
    pub audio_filters: &'a [String],
}

pub fn build_transcode_cmd(a: &TranscodeArgs<'_>) -> Vec<String> {
    let bitrate: f64 = a.video_bitrate.trim_end_matches('M').parse().unwrap_or(4.0);
    let maxrate = format!("{}M", pyfloat(bitrate * 1.2));
    let bufsize = format!("{}M", pyfloat(bitrate * 2.0));
    let gop = a.fps.round() as u32;

    let mut cmd = vec![s("ffmpeg")];
    if a.trim_start > 0.0 {
        cmd.extend([s("-ss"), pyfloat(a.trim_start)]);
    }
    if let Some(d) = a.trim_duration {
        cmd.extend([s("-t"), pyfloat(d)]);
    }
    cmd.extend([s("-i"), path(a.input)]);

    let mut vfilters = vec![format!("scale={}x{}", a.width, a.height)];
    vfilters.extend(a.video_filters_extra.iter().cloned());
    cmd.extend([s("-vf"), vfilters.join(",")]);

    cmd.extend(h264_encoder_args(a.video_bitrate, &maxrate, &bufsize, gop, a.fps));

    if !a.audio_filters.is_empty() {
        cmd.extend([s("-af"), a.audio_filters.join(",")]);
    }
    cmd.extend(aac_encoder_args(a.audio_bitrate));
    cmd.extend([s("-y"), path(a.output)]);
    cmd
}

/// Downscale an already-transcoded main stream into the 360p sub stream.
pub fn build_sub_profile_cmd(input: &Path, output: &Path, width: u32, height: u32) -> Vec<String> {
    let bitrate = format!("{SUB_PROFILE_BITRATE_KBPS}k");
    let mut cmd = vec![s("ffmpeg"), s("-i"), path(input), s("-vf"), format!("scale={width}x{height}")];
    cmd.extend(h264_encoder_args(&bitrate, "1M", "1.5M", SUB_PROFILE_FPS, SUB_PROFILE_FPS as f64));
    cmd.extend(aac_encoder_args("64k"));
    cmd.extend([s("-y"), path(output)]);
    cmd
}

pub fn build_freeze_frame_cmd(input: &Path, output: &Path) -> Vec<String> {
    let d = EXTEND_FRAME_DURATION;
    vec![
        s("ffmpeg"),
        s("-i"), path(input),
        s("-vf"), format!("tpad=stop_mode=clone:stop_duration={d}"),
        s("-af"), format!("apad=pad_dur={d}"),
        s("-c:v"), s("libx264"),
        s("-profile:v"), s("baseline"),
        s("-c:a"), s("aac"),
        s("-y"), path(output),
    ]
}

pub fn build_snapshot_cmd(input: &Path, output: &Path) -> Vec<String> {
    vec![
        s("ffmpeg"),
        s("-ss"), s("00:00:02"),
        s("-i"), path(input),
        s("-vf"),
        s("thumbnail=100,scale='min(iw,1280)':'min(ih,720)':force_original_aspect_ratio=decrease"),
        s("-frames:v"), s("1"),
        s("-q:v"), s("2"),
        s("-y"), path(output),
    ]
}

/// Loop a file to mediamtx over RTSP in stream-copy mode (no re-encode).
pub fn build_streaming_cmd(video: &Path, stream_id: &str, host: &str, port: u16) -> Vec<String> {
    vec![
        s("ffmpeg"),
        s("-nostdin"),
        s("-re"),
        s("-stream_loop"), s("-1"),
        s("-i"), path(video),
        s("-c:v"), s("copy"),
        s("-c:a"), s("copy"),
        s("-f"), s("rtsp"),
        s("-rtsp_transport"), s("tcp"),
        format!("rtsp://{host}:{port}/{stream_id}"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value_after<'a>(cmd: &'a [String], flag: &str) -> &'a str {
        let i = cmd.iter().position(|a| a == flag).unwrap_or_else(|| panic!("{flag} missing"));
        &cmd[i + 1]
    }

    fn args<'a>(input: &'a Path, output: &'a Path) -> TranscodeArgs<'a> {
        TranscodeArgs {
            input,
            output,
            width: 1920,
            height: 1080,
            fps: 30.0,
            video_bitrate: "4M",
            audio_bitrate: "128k",
            trim_start: 0.0,
            trim_duration: None,
            video_filters_extra: &[],
            audio_filters: &[],
        }
    }

    #[test]
    fn atempo_chain() {
        assert!(build_atempo_chain(1.0).is_empty());
        assert_eq!(build_atempo_chain(2.0), ["atempo=2.0000"]);
        assert_eq!(build_atempo_chain(1.5), ["atempo=1.5000"]);
        assert_eq!(build_atempo_chain(4.0), ["atempo=2.0", "atempo=2.0000"]);
        assert_eq!(build_atempo_chain(3.0), ["atempo=2.0", "atempo=1.5000"]);
        assert_eq!(build_atempo_chain(0.5), ["atempo=0.5000"]);
        assert_eq!(build_atempo_chain(0.25), ["atempo=0.5", "atempo=0.5000"]);
    }

    #[test]
    fn edit_description() {
        assert_eq!(build_edit_description(0.0, None, 1.0, false), "");
        assert_eq!(
            build_edit_description(5.0, Some(10.0), 2.0, true),
            " (trim:5.0-15.0s, speed:2.0x, extend:+10s)"
        );
    }

    #[test]
    fn transcode_basic() {
        let (i, o) = (Path::new("in.mp4"), Path::new("out.mp4"));
        let cmd = build_transcode_cmd(&args(i, o));
        assert_eq!(cmd[0], "ffmpeg");
        assert!(!cmd.contains(&"-ss".to_string()));
        assert!(!cmd.contains(&"-t".to_string()));
        assert!(!cmd.contains(&"-af".to_string()));
        assert_eq!(value_after(&cmd, "-i"), "in.mp4");
        assert_eq!(value_after(&cmd, "-vf"), "scale=1920x1080");
        assert_eq!(value_after(&cmd, "-b:v"), "4M");
        assert_eq!(value_after(&cmd, "-maxrate"), "4.8M");
        assert_eq!(value_after(&cmd, "-bufsize"), "8.0M");
        assert_eq!(value_after(&cmd, "-g"), "30");
        assert_eq!(value_after(&cmd, "-keyint_min"), "30");
        assert_eq!(value_after(&cmd, "-r"), "30.0");
        assert_eq!(value_after(&cmd, "-b:a"), "128k");
        assert_eq!(value_after(&cmd, "-profile:v"), "baseline");
        assert_eq!(&cmd[cmd.len() - 2..], ["-y", "out.mp4"]);
    }

    #[test]
    fn transcode_trim_goes_before_input() {
        let (i, o) = (Path::new("in.mp4"), Path::new("out.mp4"));
        let mut a = args(i, o);
        a.trim_start = 5.0;
        a.trim_duration = Some(10.0);
        let cmd = build_transcode_cmd(&a);
        assert_eq!(&cmd[1..5], ["-ss", "5.0", "-t", "10.0"]);
        let pos = |f: &str| cmd.iter().position(|x| x == f).unwrap();
        assert!(pos("-t") < pos("-i"));
    }

    #[test]
    fn transcode_filters_are_joined() {
        let (i, o) = (Path::new("in.mp4"), Path::new("out.mp4"));
        let vf = vec!["setpts=0.5*PTS".to_string()];
        let af = build_atempo_chain(4.0);
        let mut a = args(i, o);
        a.video_filters_extra = &vf;
        a.audio_filters = &af;
        let cmd = build_transcode_cmd(&a);
        assert_eq!(value_after(&cmd, "-vf"), "scale=1920x1080,setpts=0.5*PTS");
        assert_eq!(value_after(&cmd, "-af"), "atempo=2.0,atempo=2.0000");
    }

    #[test]
    fn transcode_gop_rounds_fractional_fps() {
        let (i, o) = (Path::new("in.mp4"), Path::new("out.mp4"));
        let mut a = args(i, o);
        a.fps = 29.97;
        a.video_bitrate = "2.5M";
        let cmd = build_transcode_cmd(&a);
        assert_eq!(value_after(&cmd, "-g"), "30");
        assert_eq!(value_after(&cmd, "-r"), "29.97");
        assert_eq!(value_after(&cmd, "-maxrate"), "3.0M");
        assert_eq!(value_after(&cmd, "-bufsize"), "5.0M");
    }

    #[test]
    fn sub_profile_uses_constants() {
        let cmd = build_sub_profile_cmd(Path::new("main.mp4"), Path::new("main_sub.mp4"), 640, 360);
        assert_eq!(value_after(&cmd, "-vf"), "scale=640x360");
        assert_eq!(value_after(&cmd, "-b:v"), "750k");
        assert_eq!(value_after(&cmd, "-maxrate"), "1M");
        assert_eq!(value_after(&cmd, "-bufsize"), "1.5M");
        assert_eq!(value_after(&cmd, "-g"), "24");
        assert_eq!(value_after(&cmd, "-r"), "24.0");
        assert_eq!(value_after(&cmd, "-b:a"), "64k");
    }

    #[test]
    fn freeze_frame_and_snapshot() {
        let cmd = build_freeze_frame_cmd(Path::new("a.mp4"), Path::new("a.temp.mp4"));
        assert_eq!(value_after(&cmd, "-vf"), "tpad=stop_mode=clone:stop_duration=10");
        assert_eq!(value_after(&cmd, "-af"), "apad=pad_dur=10");
        let cmd = build_snapshot_cmd(Path::new("a.mp4"), Path::new("a.jpg"));
        assert_eq!(value_after(&cmd, "-ss"), "00:00:02");
        assert_eq!(value_after(&cmd, "-frames:v"), "1");
        assert_eq!(cmd.last().unwrap(), "a.jpg");
    }

    #[test]
    fn streaming_is_copy_mode_loop() {
        let cmd = build_streaming_cmd(Path::new("v.mp4"), "cam-1_sub", "mediamtx", 8554);
        assert_eq!(value_after(&cmd, "-stream_loop"), "-1");
        assert_eq!(value_after(&cmd, "-c:v"), "copy");
        assert_eq!(value_after(&cmd, "-c:a"), "copy");
        assert_eq!(value_after(&cmd, "-rtsp_transport"), "tcp");
        assert!(cmd.contains(&"-re".to_string()));
        assert_eq!(cmd.last().unwrap(), "rtsp://mediamtx:8554/cam-1_sub");
    }
}
