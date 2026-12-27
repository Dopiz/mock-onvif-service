//! Disk retention: orphan scan of `data/` and age-based sweep of `logs/`.
//!
//! `data/service.db` is authoritative. A video or snapshot that no row
//! references is deleted once it is older than a grace period (which keeps
//! in-flight uploads and transcodes safe).

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use crate::app::App;
use crate::db::CameraRepository;
use crate::error::Result;
use crate::util::sub_path_for;

/// Rotated FFmpeg logs older than this are deleted.
pub const LOG_RETENTION_DAYS: u64 = 3;

#[derive(Debug, Default, PartialEq)]
pub struct CleanupStats {
    pub videos_deleted: u32,
    pub snapshots_deleted: u32,
    pub bytes_freed: u64,
    pub errors: u32,
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// File names that legitimately belong to a camera: (videos, snapshots).
fn expected_files(repo: &CameraRepository) -> Result<(HashSet<String>, HashSet<String>)> {
    let mut videos = HashSet::new();
    let mut snapshots = HashSet::new();
    for rec in repo.all()? {
        let video = Path::new(&rec.video_path);
        videos.insert(file_name(video));
        if rec.sub_profile {
            videos.insert(file_name(&sub_path_for(video)));
        }
        snapshots.insert(format!("{}.jpg", rec.snapshot_id()));
    }
    Ok((videos, snapshots))
}

fn age(modified: SystemTime) -> Duration {
    SystemTime::now().duration_since(modified).unwrap_or_default()
}

/// Delete files in `data/videos` and `data/snapshots` that no camera owns.
pub fn scan_orphans(
    repo: &CameraRepository,
    data_dir: &Path,
    grace: Duration,
    dry_run: bool,
) -> Result<CleanupStats> {
    let (videos, snapshots) = expected_files(repo)?;
    let mut stats = CleanupStats::default();

    let mut sweep = |dir: &Path, ext: &str, expected: &HashSet<String>, is_video: bool| {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = file_name(&path);
            if !name.ends_with(ext) || expected.contains(&name) {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                stats.errors += 1;
                continue;
            };
            let file_age = meta.modified().map(age).unwrap_or_default();
            if !meta.is_file() || file_age < grace {
                continue; // too new: possibly an upload or transcode in flight
            }
            tracing::info!(
                "Orphan {}: {name} ({:.1} KB, age {}s)",
                if is_video { "video" } else { "snapshot" },
                meta.len() as f64 / 1024.0,
                file_age.as_secs()
            );
            if dry_run {
                continue;
            }
            match std::fs::remove_file(&path) {
                Ok(()) => {
                    stats.bytes_freed += meta.len();
                    if is_video {
                        stats.videos_deleted += 1;
                    } else {
                        stats.snapshots_deleted += 1;
                    }
                }
                Err(e) => {
                    tracing::warn!("Failed to delete orphan {}: {e}", path.display());
                    stats.errors += 1;
                }
            }
        }
    };
    sweep(&data_dir.join("videos"), ".mp4", &videos, true);
    sweep(&data_dir.join("snapshots"), ".jpg", &snapshots, false);

    tracing::info!(
        "Orphan scan complete: videos={} snapshots={} freed={:.2}MB errors={}{}",
        stats.videos_deleted,
        stats.snapshots_deleted,
        stats.bytes_freed as f64 / (1024.0 * 1024.0),
        stats.errors,
        if dry_run { " (dry-run)" } else { "" }
    );
    Ok(stats)
}

/// Delete `*.log` / `*.log.N` files older than `max_age` in every direct
/// subdirectory of `logs_dir`. Returns the number of files deleted.
pub fn cleanup_old_logs(logs_dir: &Path, max_age: Duration) -> u32 {
    let mut deleted = 0;
    let Ok(dirs) = std::fs::read_dir(logs_dir) else { return 0 };
    for dir in dirs.flatten().filter(|d| d.path().is_dir()) {
        let Ok(files) = std::fs::read_dir(dir.path()) else { continue };
        for file in files.flatten() {
            let name = file.file_name().to_string_lossy().into_owned();
            if !(name.ends_with(".log") || name.contains(".log.")) {
                continue;
            }
            let old = file.metadata().and_then(|m| m.modified()).map(|m| age(m) > max_age).unwrap_or(false);
            if old && std::fs::remove_file(file.path()).is_ok() {
                tracing::info!("Deleted old log: {name}");
                deleted += 1;
            }
        }
    }
    deleted
}

fn interval(hours: f64, min_seconds: f64) -> Duration {
    Duration::from_secs_f64((hours * 3600.0).max(min_seconds))
}

/// Start the periodic cleanup tasks. Each runs once immediately, so the disk
/// is sane right after a crash. Abort the returned tasks to stop them.
pub fn spawn(app: Arc<App>) -> Vec<tokio::task::JoinHandle<()>> {
    let mut tasks = Vec::new();

    let a = app.clone();
    let every = interval(app.cfg.log_cleanup_interval_hours, 60.0);
    tasks.push(tokio::spawn(async move {
        loop {
            let dir = a.cfg.logs_dir.clone();
            let max_age = Duration::from_secs(LOG_RETENTION_DAYS * 86_400);
            let _ = tokio::task::spawn_blocking(move || cleanup_old_logs(&dir, max_age)).await;
            tokio::time::sleep(every).await;
        }
    }));

    if app.cfg.data_cleanup_enabled {
        let every = interval(app.cfg.data_cleanup_interval_hours, 60.0);
        let grace = Duration::from_secs(app.cfg.data_orphan_grace_seconds);
        tasks.push(tokio::spawn(async move {
            loop {
                let a = app.clone();
                let scan = tokio::task::spawn_blocking(move || {
                    scan_orphans(&a.repo, &a.cfg.data_dir, grace, false)
                });
                if let Ok(Err(e)) = scan.await {
                    tracing::warn!("Data cleanup failed: {e}");
                }
                tokio::time::sleep(every).await;
            }
        }));
    }
    tasks
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::tests::record;
    use std::fs;

    fn setup() -> (tempfile::TempDir, CameraRepository) {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("videos")).unwrap();
        fs::create_dir_all(dir.path().join("snapshots")).unwrap();
        (dir, CameraRepository::open_in_memory().unwrap())
    }

    fn touch(dir: &Path, rel: &str) {
        fs::write(dir.join(rel), b"0123456789").unwrap();
    }

    fn names(dir: &Path, sub: &str) -> Vec<String> {
        let mut v: Vec<_> =
            fs::read_dir(dir.join(sub)).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        v.sort();
        v
    }

    #[test]
    fn deletes_only_unreferenced_files() {
        let (dir, repo) = setup();
        let mut own = record("cam-a");
        own.video_path = dir.path().join("videos/cam-a.mp4").to_string_lossy().into_owned();
        own.sub_profile = true;
        repo.upsert(&own).unwrap();
        let mut shared = record("cam-b");
        shared.video_path = "data/videos/shared-1_shared.mp4".into();
        shared.shared_video_id = Some("shared-1".into());
        repo.upsert(&shared).unwrap();

        for f in ["cam-a.mp4", "cam-a_sub.mp4", "shared-1_shared.mp4", "orphan.mp4", "orphan_temp.mp4", "notes.txt"] {
            touch(dir.path(), &format!("videos/{f}"));
        }
        for f in ["cam-a.jpg", "shared-1.jpg", "cam-b.jpg", "orphan.jpg"] {
            touch(dir.path(), &format!("snapshots/{f}"));
        }

        let stats = scan_orphans(&repo, dir.path(), Duration::ZERO, false).unwrap();
        assert_eq!(stats.videos_deleted, 2);
        assert_eq!(stats.snapshots_deleted, 2); // cam-b uses the shared snapshot
        assert_eq!(stats.bytes_freed, 40);
        assert_eq!(names(dir.path(), "videos"), ["cam-a.mp4", "cam-a_sub.mp4", "notes.txt", "shared-1_shared.mp4"]);
        assert_eq!(names(dir.path(), "snapshots"), ["cam-a.jpg", "shared-1.jpg"]);
    }

    #[test]
    fn sub_file_is_orphan_when_sub_profile_is_off() {
        let (dir, repo) = setup();
        repo.upsert(&record("cam-a")).unwrap();
        touch(dir.path(), "videos/cam-a.mp4");
        touch(dir.path(), "videos/cam-a_sub.mp4");
        scan_orphans(&repo, dir.path(), Duration::ZERO, false).unwrap();
        assert_eq!(names(dir.path(), "videos"), ["cam-a.mp4"]);
    }

    #[test]
    fn grace_period_protects_new_files() {
        let (dir, repo) = setup();
        touch(dir.path(), "videos/in-flight_temp.mp4");
        let stats = scan_orphans(&repo, dir.path(), Duration::from_secs(300), false).unwrap();
        assert_eq!(stats, CleanupStats::default());
        assert_eq!(names(dir.path(), "videos"), ["in-flight_temp.mp4"]);
    }

    #[test]
    fn dry_run_deletes_nothing() {
        let (dir, repo) = setup();
        touch(dir.path(), "videos/orphan.mp4");
        let stats = scan_orphans(&repo, dir.path(), Duration::ZERO, true).unwrap();
        assert_eq!(stats, CleanupStats::default());
        assert_eq!(names(dir.path(), "videos"), ["orphan.mp4"]);
    }

    #[test]
    fn missing_directories_are_fine() {
        let dir = tempfile::tempdir().unwrap();
        let repo = CameraRepository::open_in_memory().unwrap();
        assert_eq!(scan_orphans(&repo, dir.path(), Duration::ZERO, false).unwrap(), CleanupStats::default());
        assert_eq!(cleanup_old_logs(&dir.path().join("nope"), Duration::ZERO), 0);
    }

    #[test]
    fn old_logs_are_deleted_by_age() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("ffmpeg")).unwrap();
        for f in ["ffmpeg_a.log", "ffmpeg_a.log.1", "keep.txt"] {
            touch(dir.path(), &format!("ffmpeg/{f}"));
        }
        assert_eq!(cleanup_old_logs(dir.path(), Duration::from_secs(3600)), 0);
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(cleanup_old_logs(dir.path(), Duration::ZERO), 2);
        assert_eq!(names(dir.path(), "ffmpeg"), ["keep.txt"]);
    }
}
