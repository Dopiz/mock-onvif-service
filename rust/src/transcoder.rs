//! Transcode, sub-stream and snapshot generation (runs FFmpeg to completion).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;

use crate::config::Config;
use crate::error::{Result, ServiceError};
use crate::ffmpeg::{
    build_atempo_chain, build_edit_description, build_freeze_frame_cmd, build_snapshot_cmd,
    build_sub_profile_cmd, build_transcode_cmd, TranscodeArgs,
};
use crate::schemas::{EditParams, VideoParams, SUB_PROFILE_HEIGHT};
use crate::util::{pyfloat, sub_path_for};

/// Hard cap on one FFmpeg run: long enough for a 4K re-encode of a 3-minute
/// clip on slow hardware, short enough not to hang forever.
const FFMPEG_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(60);

fn tail(s: &str, max: usize) -> &str {
    let mut start = s.len().saturating_sub(max);
    while !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

fn head(s: &str, max: usize) -> &str {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Run a command to completion and return its stderr on failure.
async fn run(cmd: &[String], timeout: Duration) -> std::result::Result<(), String> {
    let child = Command::new(&cmd[0])
        .args(&cmd[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true) // a timeout drops the child, which kills it
        .spawn()
        .map_err(|e| format!("cannot run {}: {e}", cmd[0]))?;
    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Err(_) => Err(format!("timed out after {}s", timeout.as_secs())),
        Ok(Err(e)) => Err(e.to_string()),
        Ok(Ok(out)) if out.status.success() => Ok(()),
        Ok(Ok(out)) => Err(String::from_utf8_lossy(&out.stderr).trim().to_string()),
    }
}

async fn run_ffmpeg(cmd: &[String], op: &str) -> Result<()> {
    tracing::info!("[{op}] {}", cmd.join(" "));
    run(cmd, FFMPEG_TIMEOUT).await.map_err(|stderr| {
        tracing::error!("[{op}] failed: {}", tail(&stderr, 2000));
        ServiceError::Transcode(format!("{op} failed: {}", head(&stderr, 500)))
    })
}

/// Delete the file and fail when it exceeds the per-video size cap.
async fn enforce_size_limit(cfg: &Config, path: &Path) -> Result<()> {
    let size = tokio::fs::metadata(path)
        .await
        .map_err(|e| ServiceError::Transcode(format!("Could not stat transcoded file: {e}")))?
        .len();
    if size > cfg.max_video_size_bytes() {
        let _ = tokio::fs::remove_file(path).await;
        return Err(ServiceError::Transcode(format!(
            "Transcoded video exceeds {} MB limit (actual: {:.1} MB). Reduce bitrate or trim length.",
            cfg.max_video_size_mb,
            size as f64 / (1024.0 * 1024.0)
        )));
    }
    Ok(())
}

/// Append a freeze frame to the end of a video, replacing the file in place.
async fn apply_freeze_frame(video: &Path) -> Result<()> {
    let temp = video.with_extension("temp.mp4");
    let result = async {
        run_ffmpeg(&build_freeze_frame_cmd(video, &temp), "freeze_frame").await?;
        tokio::fs::rename(&temp, video)
            .await
            .map_err(|e| ServiceError::Transcode(format!("freeze_frame failed: {e}")))
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&temp).await;
    }
    result
}

/// Sub-stream width for a 360p stream with the source aspect ratio (even).
pub fn sub_profile_width(width: u32, height: u32) -> u32 {
    let aspect = width as f64 / height as f64;
    ((SUB_PROFILE_HEIGHT as f64 * aspect / 2.0).round() * 2.0) as u32
}

/// Transcode `input` to `output`. Returns the sub-stream path when one was
/// requested. Partial outputs are left for the caller's rollback to remove.
pub async fn transcode(
    cfg: &Config,
    input: &Path,
    output: &Path,
    params: &VideoParams,
    sub_profile: bool,
    edits: Option<&EditParams>,
) -> Result<Option<PathBuf>> {
    let default_edits = EditParams::default();
    let edits = edits.unwrap_or(&default_edits);
    let trim_duration = edits.trim_end.filter(|end| *end > edits.trim_start).map(|end| end - edits.trim_start);

    let mut video_filters = Vec::new();
    let mut audio_filters = Vec::new();
    if edits.speed != 1.0 {
        video_filters.push(format!("setpts={}*PTS", pyfloat(1.0 / edits.speed)));
        audio_filters = build_atempo_chain(edits.speed);
    }

    let cmd = build_transcode_cmd(&TranscodeArgs {
        input,
        output,
        width: params.width,
        height: params.height,
        fps: params.fps,
        video_bitrate: &params.video_bitrate,
        audio_bitrate: &params.audio_bitrate,
        trim_start: edits.trim_start,
        trim_duration,
        video_filters_extra: &video_filters,
        audio_filters: &audio_filters,
    });
    tracing::info!(
        "Transcoding {}x{}{}",
        params.width,
        params.height,
        build_edit_description(edits.trim_start, trim_duration, edits.speed, edits.extend_last_frame)
    );
    run_ffmpeg(&cmd, "transcode").await?;

    if edits.extend_last_frame {
        apply_freeze_frame(output).await?;
    }
    enforce_size_limit(cfg, output).await?;

    if !sub_profile {
        return Ok(None);
    }
    let sub_path = sub_path_for(output);
    let sub_width = sub_profile_width(params.width, params.height);
    run_ffmpeg(
        &build_sub_profile_cmd(output, &sub_path, sub_width, SUB_PROFILE_HEIGHT),
        "sub_profile",
    )
    .await?;
    enforce_size_limit(cfg, &sub_path).await?;
    Ok(Some(sub_path))
}

pub async fn generate_snapshot(cfg: &Config, video: &Path, snapshot_id: &str) -> Result<PathBuf> {
    let dir = cfg.snapshots_dir();
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| ServiceError::Snapshot(format!("Failed to generate snapshot: {e}")))?;
    let snapshot = dir.join(format!("{snapshot_id}.jpg"));
    run(&build_snapshot_cmd(video, &snapshot), SNAPSHOT_TIMEOUT).await.map_err(|stderr| {
        tracing::error!("snapshot failed: {}", tail(&stderr, 2000));
        ServiceError::Snapshot(format!("Failed to generate snapshot: {}", head(&stderr, 500)))
    })?;
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sub_width_follows_aspect_ratio_and_is_even() {
        assert_eq!(sub_profile_width(1920, 1080), 640);
        assert_eq!(sub_profile_width(1280, 960), 480);
        assert_eq!(sub_profile_width(1080, 1920), 202);
        assert_eq!(sub_profile_width(1000, 1000) % 2, 0);
    }

    #[test]
    fn head_and_tail_respect_char_boundaries() {
        let s = "錯誤訊息";
        assert_eq!(head(s, 4), "錯");
        assert_eq!(tail(s, 4), "息");
        assert_eq!(head("abc", 10), "abc");
    }
}
