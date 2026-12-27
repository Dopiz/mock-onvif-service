//! FFmpeg streaming processes: spawn, log capture, liveness, terminate + reap.
//!
//! Every child runs in its own process group and is owned by a [`Proc`], so it
//! is always reaped (no zombies) and its log file closes when it exits.

use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nix::sys::signal::{killpg, Signal};
use nix::unistd::Pid;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};

use crate::config::Config;
use crate::error::{Result, ServiceError};
use crate::ffmpeg::build_streaming_cmd;
use crate::rotlog::RotatingLog;
use crate::util::short;

/// A running child process.
pub struct Proc {
    pub pid: u32,
    child: tokio::sync::Mutex<Child>,
}

impl Proc {
    pub async fn is_alive(&self) -> bool {
        matches!(self.child.lock().await.try_wait(), Ok(None))
    }

    /// SIGTERM, wait up to `grace`, then SIGKILL. Always reaps the child.
    pub async fn stop(&self, grace: Duration) {
        let mut child = self.child.lock().await;
        if !matches!(child.try_wait(), Ok(None)) {
            return; // already exited (and reaped)
        }
        // The child leads its own process group, so pgid == pid.
        let _ = killpg(Pid::from_raw(self.pid as i32), Signal::SIGTERM);
        if tokio::time::timeout(grace, child.wait()).await.is_err() {
            let _ = killpg(Pid::from_raw(self.pid as i32), Signal::SIGKILL);
            let _ = child.wait().await;
        }
    }
}

/// Stop many processes concurrently: total time is one grace period, not N.
pub async fn stop_many(procs: Vec<Arc<Proc>>, grace: Duration) {
    let mut set = tokio::task::JoinSet::new();
    for proc in procs {
        set.spawn(async move { proc.stop(grace).await });
    }
    while set.join_next().await.is_some() {}
}

/// Copy a child's output to the rotating log, one line per `\n` or `\r`
/// (FFmpeg redraws its progress line with `\r`).
async fn pipe_to_log(mut reader: impl AsyncRead + Unpin, log: Arc<Mutex<RotatingLog>>) {
    let mut buf = [0u8; 4096];
    let mut line: Vec<u8> = Vec::new();
    let flush = |line: &mut Vec<u8>| {
        if !line.is_empty() {
            let text = String::from_utf8_lossy(line);
            log.lock().unwrap_or_else(|e| e.into_inner()).write_line(text.trim_end());
            line.clear();
        }
    };
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                for &b in &buf[..n] {
                    if b == b'\n' || b == b'\r' {
                        flush(&mut line);
                    } else {
                        line.push(b);
                    }
                }
            }
        }
    }
    flush(&mut line);
}

/// Spawn `cmd` in its own process group with output captured to `log_path`.
pub fn spawn_logged(cmd: &[String], log_path: &Path) -> std::io::Result<Arc<Proc>> {
    if let Some(dir) = log_path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut child = Command::new(&cmd[0])
        .args(&cmd[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()?;
    let pid = child.id().unwrap_or(0);
    let log = Arc::new(Mutex::new(RotatingLog::open(log_path)));
    if let Some(out) = child.stdout.take() {
        tokio::spawn(pipe_to_log(out, log.clone()));
    }
    if let Some(err) = child.stderr.take() {
        tokio::spawn(pipe_to_log(err, log));
    }
    Ok(Arc::new(Proc { pid, child: tokio::sync::Mutex::new(child) }))
}

/// Start the FFmpeg loop that pushes `video` to mediamtx as `stream_id`.
pub fn start_ffmpeg(cfg: &Config, video: &Path, stream_id: &str) -> Result<Arc<Proc>> {
    let log_path = cfg.ffmpeg_logs_dir().join(format!("ffmpeg_{}.log", log_key(stream_id)));
    let cmd = build_streaming_cmd(video, stream_id, &cfg.mediamtx_host, cfg.mediamtx_rtsp_port);
    let proc = spawn_logged(&cmd, &log_path)
        .map_err(|e| ServiceError::FfmpegStart(format!("Failed to spawn FFmpeg: {e}")))?;
    tracing::info!("FFmpeg started for stream {} (PID {})", short(stream_id), proc.pid);
    Ok(proc)
}

/// Log file key: first 8 characters of the camera id, plus `_sub` for the
/// sub stream so the two streams do not interleave in one file.
fn log_key(stream_id: &str) -> String {
    match stream_id.strip_suffix("_sub") {
        Some(base) => format!("{}_sub", short(base)),
        None => short(stream_id).to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Vec<String> {
        vec!["sh".into(), "-c".into(), script.into()]
    }

    #[test]
    fn log_keys() {
        assert_eq!(log_key("8c058bc4-0000-4000-8000-000000000001"), "8c058bc4");
        assert_eq!(log_key("8c058bc4-0000-4000-8000-000000000001_sub"), "8c058bc4_sub");
    }

    #[tokio::test]
    async fn captures_output_and_detects_exit() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("logs/out.log");
        let proc = spawn_logged(&sh("echo out; printf 'a\\rb\\n' >&2"), &log).unwrap();
        for _ in 0..100 {
            if !proc.is_alive().await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!proc.is_alive().await);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut lines: Vec<String> =
            std::fs::read_to_string(&log).unwrap().lines().map(String::from).collect();
        lines.sort();
        assert_eq!(lines, ["a", "b", "out"]);
    }

    #[tokio::test]
    async fn stop_terminates_gracefully() {
        let dir = tempfile::tempdir().unwrap();
        let proc = spawn_logged(&sh("sleep 30"), &dir.path().join("x.log")).unwrap();
        assert!(proc.is_alive().await);
        let started = std::time::Instant::now();
        proc.stop(Duration::from_secs(5)).await;
        assert!(!proc.is_alive().await);
        assert!(started.elapsed() < Duration::from_secs(2));
        proc.stop(Duration::from_secs(5)).await; // idempotent
    }

    #[tokio::test]
    async fn stop_kills_the_whole_group_even_if_sigterm_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let beat = dir.path().join("beat");
        // A shell that ignores SIGTERM, with a child that keeps writing.
        let script = format!(
            "trap '' TERM; (while :; do date +%s%N > {}; sleep 0.05; done) & wait",
            beat.display()
        );
        let proc = spawn_logged(&sh(&script), &dir.path().join("x.log")).unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        proc.stop(Duration::from_millis(200)).await;
        assert!(!proc.is_alive().await);
        tokio::time::sleep(Duration::from_millis(150)).await;
        let before = std::fs::read_to_string(&beat).unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(before, std::fs::read_to_string(&beat).unwrap(), "child outlived its group");
    }

    #[tokio::test]
    async fn stop_many_shares_one_grace_period() {
        let dir = tempfile::tempdir().unwrap();
        let procs: Vec<_> = (0..5)
            .map(|i| {
                spawn_logged(
                    &sh("trap '' TERM; while :; do sleep 1; done"),
                    &dir.path().join(format!("{i}.log")),
                )
                .unwrap()
            })
            .collect();
        tokio::time::sleep(Duration::from_millis(200)).await;
        let started = std::time::Instant::now();
        stop_many(procs.clone(), Duration::from_millis(300)).await;
        assert!(started.elapsed() < Duration::from_millis(1200));
        for p in procs {
            assert!(!p.is_alive().await);
        }
    }
}
