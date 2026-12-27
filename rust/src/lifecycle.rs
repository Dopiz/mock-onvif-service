//! Camera lifecycle: create, batch-create, delete, restore, shutdown.
//!
//! Every multi-step flow registers an undo action per acquired resource on a
//! [`Rollback`], so a failure at any step leaves nothing behind. All three
//! startup paths (create, batch, restore) share [`start_runtime`].

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use uuid::Uuid;

use crate::app::App;
use crate::db::CameraRecord;
use crate::error::{Result, ServiceError};
use crate::registry::{RuntimeState, Stream};
use crate::rollback::Rollback;
use crate::schemas::{NetMode, UploadRequest};
use crate::supervisor::{start_ffmpeg, stop_many};
use crate::transcoder::{generate_snapshot, transcode};
use crate::util::{short, sub_path_for, unix_now};

async fn remove_file(path: PathBuf) {
    let _ = tokio::fs::remove_file(path).await;
}

fn io_err(what: &str, e: std::io::Error) -> ServiceError {
    ServiceError::VideoSave(format!("{what}: {e}"))
}

/// Allocate what a camera is reached on: `(onvif_port, camera_ip)`.
async fn allocate_endpoint(
    app: &Arc<App>,
    mode: NetMode,
    key: &str,
    rb: &mut Rollback,
) -> Result<(u16, Option<String>)> {
    let mut ip = None;
    if mode != NetMode::Port {
        let ips = app.ips.as_ref().ok_or_else(no_ip_source)?;
        let addr = ips.acquire(key).await?;
        let (a, k, i) = (app.clone(), key.to_string(), addr.clone());
        rb.push(async move {
            if let Some(ips) = &a.ips {
                ips.release(&k, &i).await;
            }
        });
        ip = Some(addr);
    }
    let port = if mode == NetMode::Ip {
        app.cfg.camera_ip.onvif_port
    } else {
        let port = app.ports.allocate()?;
        let a = app.clone();
        rb.push(async move { a.ports.release(port) });
        port
    };
    Ok((port, ip))
}

fn no_ip_source() -> ServiceError {
    ServiceError::Validation(
        "This network mode needs per-camera IPs, which are not enabled \
         (set CAMERA_IP_SOURCE=alias or macvlan)"
            .into(),
    )
}

/// Shared startup tail: persist the record, start FFmpeg (+sub), start the
/// ONVIF listener, register runtime state. The caller has already allocated
/// the endpoint in `rec` and registered its undo action.
async fn start_runtime(
    app: &Arc<App>,
    rec: CameraRecord,
    video: &Path,
    sub: Option<&Path>,
    rb: &mut Rollback,
    delete_record_on_failure: bool,
) -> Result<RuntimeState> {
    let camera_id = rec.camera_id.clone();
    let grace = app.cfg.process_kill_grace;

    app.repo.upsert(&rec)?;
    if delete_record_on_failure {
        let (a, id) = (app.clone(), camera_id.clone());
        rb.push(async move {
            let _ = a.repo.delete(&id);
        });
    }

    let ffmpeg = start_ffmpeg(&app.cfg, video, &camera_id)?;
    let p = ffmpeg.clone();
    rb.push(async move { p.stop(grace).await });

    let mut ffmpeg_sub = None;
    if let Some(sub) = sub {
        let proc = start_ffmpeg(&app.cfg, sub, &format!("{camera_id}_sub"))?;
        let p = proc.clone();
        rb.push(async move { p.stop(grace).await });
        ffmpeg_sub = Some(proc);
    }

    let ctx = app.onvif_context(&rec);
    let video_bitrate_kbps = ctx.video_bitrate_kbps;
    app.onvif.start(ctx, rec.camera_ip.as_deref()).await?;
    let (a, id) = (app.clone(), camera_id.clone());
    rb.push(async move { a.onvif.stop(&id).await });

    let state = RuntimeState { record: rec, ffmpeg, ffmpeg_sub, video_bitrate_kbps };
    app.registry.put(state.clone());
    Ok(state)
}

// ── Create ─────────────────────────────────────────────────────────────────
/// Create the camera(s) described by `req` from an uploaded file. The upload
/// is always deleted before returning.
pub async fn create_cameras(
    app: &Arc<App>,
    upload: &Path,
    req: &UploadRequest,
) -> Result<Vec<RuntimeState>> {
    let result = async {
        let mode = req.net_mode.unwrap_or_else(|| app.default_net_mode());
        if mode != NetMode::Port && app.ips.is_none() {
            return Err(no_ip_source());
        }
        app.cfg.ensure_dirs().map_err(|e| io_err("Failed to prepare data directories", e))?;
        if req.camera_count == 1 {
            create_single(app, upload, req, mode).await.map(|s| vec![s])
        } else {
            create_batch(app, upload, req, mode).await
        }
    }
    .await;
    remove_file(upload.to_path_buf()).await;
    result
}

async fn create_single(
    app: &Arc<App>,
    upload: &Path,
    req: &UploadRequest,
    mode: NetMode,
) -> Result<RuntimeState> {
    let camera_id = Uuid::new_v4().to_string();
    let video = app.cfg.videos_dir().join(format!("{camera_id}.mp4"));
    let mut rb = Rollback::new();
    let result = async {
        // Registered up front so partial FFmpeg output is removed too.
        rb.push(remove_file(video.clone()));
        rb.push(remove_file(sub_path_for(&video)));
        let sub =
            transcode(&app.cfg, upload, &video, &req.video_params, req.sub_profile, req.edit_params.as_ref())
                .await?;

        rb.push(remove_file(app.cfg.snapshots_dir().join(format!("{camera_id}.jpg"))));
        generate_snapshot(&app.cfg, &video, &camera_id).await?;

        let (onvif_port, camera_ip) = allocate_endpoint(app, mode, &camera_id, &mut rb).await?;
        let rec = CameraRecord {
            camera_id: camera_id.clone(),
            video_path: video.to_string_lossy().into_owned(),
            onvif_port,
            video_params: req.video_params.clone(),
            created_at: unix_now(),
            sub_profile: req.sub_profile,
            manufacturer: req.manufacturer.clone(),
            shared_video_id: None,
            camera_ip,
            net_mode: mode,
        };
        start_runtime(app, rec, &video, sub.as_deref(), &mut rb, true).await
    }
    .await;
    rb.settle(result).await
}

/// One camera of a batch, re-using the already transcoded shared video.
struct BatchMember {
    shared_id: String,
    video: PathBuf,
    sub: Option<PathBuf>,
    mode: NetMode,
    /// Port reserved up front (every mode except `Ip`).
    port: Option<u16>,
    /// IP shared by the whole batch (`GroupIp`).
    group_ip: Option<String>,
}

async fn spawn_one(app: &Arc<App>, req: &UploadRequest, m: BatchMember) -> Result<RuntimeState> {
    let camera_id = Uuid::new_v4().to_string();
    let mut rb = Rollback::new();
    let result = async {
        let (onvif_port, camera_ip) = match m.port {
            Some(port) => {
                let a = app.clone();
                rb.push(async move { a.ports.release(port) });
                (port, m.group_ip.clone())
            }
            None => allocate_endpoint(app, m.mode, &camera_id, &mut rb).await?,
        };
        let rec = CameraRecord {
            camera_id: camera_id.clone(),
            video_path: m.video.to_string_lossy().into_owned(),
            onvif_port,
            video_params: req.video_params.clone(),
            created_at: unix_now(),
            sub_profile: req.sub_profile,
            manufacturer: req.manufacturer.clone(),
            shared_video_id: Some(m.shared_id.clone()),
            camera_ip,
            net_mode: m.mode,
        };
        start_runtime(app, rec, &m.video, m.sub.as_deref(), &mut rb, true).await
    }
    .await;
    rb.settle(result).await
}

/// Transcode once, then start N cameras that share the file.
async fn create_batch(
    app: &Arc<App>,
    upload: &Path,
    req: &UploadRequest,
    mode: NetMode,
) -> Result<Vec<RuntimeState>> {
    let count = req.camera_count as usize;
    let shared_id = Uuid::new_v4().to_string();
    let video = app.cfg.videos_dir().join(format!("{shared_id}_shared.mp4"));

    // Everything the whole batch shares; undone only if no camera comes up.
    let mut rb = Rollback::new();
    let prepared = async {
        rb.push(remove_file(video.clone()));
        rb.push(remove_file(sub_path_for(&video)));
        let sub =
            transcode(&app.cfg, upload, &video, &req.video_params, req.sub_profile, req.edit_params.as_ref())
                .await?;

        rb.push(remove_file(app.cfg.snapshots_dir().join(format!("{shared_id}.jpg"))));
        if let Err(e) = generate_snapshot(&app.cfg, &video, &shared_id).await {
            tracing::warn!("Shared snapshot failed: {e}");
        }

        let mut group_ip = None;
        if mode == NetMode::GroupIp {
            let ips = app.ips.as_ref().ok_or_else(no_ip_source)?;
            let ip = ips.acquire(&shared_id).await?;
            let (a, k, i) = (app.clone(), shared_id.clone(), ip.clone());
            rb.push(async move {
                if let Some(ips) = &a.ips {
                    ips.release(&k, &i).await;
                }
            });
            group_ip = Some(ip);
        }
        // A contiguous block so batch cameras get consecutive ports. Cameras
        // with their own IP all use the same fixed port instead.
        let ports: Vec<Option<u16>> = if mode == NetMode::Ip {
            vec![None; count]
        } else {
            app.ports.allocate_block(count)?.into_iter().map(Some).collect()
        };
        Ok((sub, group_ip, ports))
    }
    .await;
    let (sub, group_ip, ports) = match prepared {
        Ok(v) => v,
        Err(e) => {
            rb.unwind().await;
            return Err(e);
        }
    };

    let limit = Arc::new(Semaphore::new(app.cfg.batch_max_workers));
    let mut tasks = JoinSet::new();
    for port in ports {
        let (app, req, limit) = (app.clone(), req.clone(), limit.clone());
        let member = BatchMember {
            shared_id: shared_id.clone(),
            video: video.clone(),
            sub: sub.clone(),
            mode,
            port,
            group_ip: group_ip.clone(),
        };
        tasks.spawn(async move {
            let _permit = limit.acquire().await;
            spawn_one(&app, &req, member).await
        });
    }

    let mut cameras = Vec::new();
    let mut first_error = None;
    while let Some(joined) = tasks.join_next().await {
        match joined {
            Ok(Ok(state)) => cameras.push(state),
            Ok(Err(e)) => {
                tracing::warn!("Batch camera failed: {e}");
                first_error.get_or_insert(e);
            }
            Err(e) => {
                tracing::warn!("Batch camera task failed: {e}");
                first_error.get_or_insert(ServiceError::FfmpegStart(format!("camera task failed: {e}")));
            }
        }
    }
    tracing::info!("Batch deployment complete: {}/{count} cameras", cameras.len());

    if cameras.is_empty() {
        rb.unwind().await;
        return Err(first_error
            .unwrap_or_else(|| ServiceError::FfmpegStart("no camera could be started".into())));
    }
    cameras.sort_by_key(|s| (s.record.onvif_port, s.record.camera_ip.clone()));
    Ok(cameras)
}

// ── Delete ─────────────────────────────────────────────────────────────────
pub async fn delete_camera(app: &Arc<App>, camera_id: &str) -> Result<()> {
    let state = app.registry.get(camera_id);
    // A row can exist without runtime state when its restore failed.
    let rec = match &state {
        Some(s) => s.record.clone(),
        None => app
            .repo
            .get(camera_id)?
            .ok_or_else(|| ServiceError::CameraNotFound(format!("Camera {camera_id} not found")))?,
    };
    tracing::info!("Deleting camera {}", short(camera_id));

    if let Some(state) = state {
        let mut procs = vec![state.ffmpeg];
        procs.extend(state.ffmpeg_sub);
        stop_many(procs, app.cfg.process_kill_grace).await;
        app.onvif.stop(camera_id).await;
    }

    // Drop the row first: the "is anything else still using this?" checks
    // below then stay correct when several cameras are deleted at once.
    app.repo.delete(camera_id)?;
    app.registry.remove(camera_id);

    if rec.net_mode != NetMode::Ip {
        app.ports.release(rec.onvif_port);
    }
    if let (Some(ip), Some(ips)) = (&rec.camera_ip, &app.ips) {
        if app.repo.count_using_ip(ip, camera_id).unwrap_or(0) == 0 {
            ips.release(rec.ip_key(), ip).await;
        }
    }
    delete_media_files(app, &rec).await;
    Ok(())
}

/// Delete the camera's video (+sub) and snapshot, unless another camera
/// still streams the same shared file.
async fn delete_media_files(app: &Arc<App>, rec: &CameraRecord) {
    if let Some(shared) = &rec.shared_video_id {
        match app.repo.count_using_shared_video(shared, &rec.camera_id) {
            Ok(0) => {}
            Ok(_) => return,
            Err(e) => {
                // Keep the files; the orphan scan removes them if unused.
                tracing::warn!("Could not check shared video usage: {e}");
                return;
            }
        }
    }
    let video = PathBuf::from(&rec.video_path);
    remove_file(sub_path_for(&video)).await;
    remove_file(video).await;
    remove_file(app.cfg.snapshots_dir().join(format!("{}.jpg", rec.snapshot_id()))).await;
}

// ── Restore ────────────────────────────────────────────────────────────────
/// Outcome of bringing a persisted IP back up: the IP now in use, or why not.
type RestoredIp = std::result::Result<String, String>;

async fn restore_one(
    app: &Arc<App>,
    mut rec: CameraRecord,
    restored_ip: Option<RestoredIp>,
) -> Result<Option<RuntimeState>> {
    let id8 = short(&rec.camera_id).to_string();
    let video = PathBuf::from(&rec.video_path);
    if !video.exists() {
        tracing::warn!("Skipping {id8}: video file missing ({})", video.display());
        return Ok(None);
    }

    let snapshot = app.cfg.snapshots_dir().join(format!("{}.jpg", rec.snapshot_id()));
    if !snapshot.exists() {
        if let Err(e) = generate_snapshot(&app.cfg, &video, rec.snapshot_id()).await {
            tracing::warn!("Snapshot regen failed for {id8}: {e}");
        }
    }

    let mut sub = None;
    if rec.sub_profile {
        let candidate = sub_path_for(&video);
        if candidate.exists() {
            sub = Some(candidate);
        } else {
            tracing::warn!("Sub-profile file missing for {id8}; disabling sub");
            rec.sub_profile = false; // persisted by the upsert in start_runtime
        }
    }

    match (rec.camera_ip.is_some(), restored_ip) {
        (true, Some(Ok(ip))) => rec.camera_ip = Some(ip),
        (true, Some(Err(e))) => {
            tracing::warn!("Skipping {id8}: could not restore its IP: {e}");
            return Ok(None);
        }
        (true, None) => {
            tracing::warn!(
                "Camera {id8} had its own IP but per-camera IPs are now disabled; \
                 serving it on the host IP instead"
            );
            rec.camera_ip = None;
            rec.net_mode = NetMode::Port;
            let range = app.cfg.onvif_port_min..app.cfg.onvif_port_max;
            if !range.contains(&rec.onvif_port) {
                rec.onvif_port = 0; // force a fresh allocation below
            }
        }
        (false, _) => {}
    }

    let mut rb = Rollback::new();
    let result = async {
        if rec.net_mode != NetMode::Ip {
            // Re-attach to the persisted port when it is still free.
            if rec.onvif_port == 0 || !app.ports.reserve(rec.onvif_port) {
                rec.onvif_port = app.ports.allocate()?;
            }
            let (a, port) = (app.clone(), rec.onvif_port);
            rb.push(async move { a.ports.release(port) });
        }
        // The record pre-exists: keep it on failure so the next start retries.
        start_runtime(app, rec, &video, sub.as_deref(), &mut rb, false).await
    }
    .await;
    rb.settle(result).await.map(Some)
}

/// Bring every persisted camera back up. Called once at startup.
pub async fn restore_cameras(app: &Arc<App>) {
    let legacy = app.cfg.data_dir.join("cameras");
    if legacy.is_dir() {
        tracing::warn!(
            "{} holds pre-SQLite YAML configs, which this version does not import. \
             Start the Python service once to migrate them.",
            legacy.display()
        );
    }
    let records = match app.repo.all() {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("Cannot read cameras from the database: {e}");
            return;
        }
    };
    if records.is_empty() {
        tracing::info!("No existing cameras to restore");
        return;
    }
    tracing::info!("Restoring {} cameras (workers={})", records.len(), app.cfg.batch_max_workers);
    let limit = Arc::new(Semaphore::new(app.cfg.batch_max_workers));

    // Phase 1: bring each distinct IP up once (a group IP is shared by many).
    let mut restored_ips: HashMap<String, RestoredIp> = HashMap::new();
    if app.ips.is_some() {
        let mut wanted: HashMap<String, String> = HashMap::new();
        for rec in &records {
            if let Some(ip) = &rec.camera_ip {
                wanted.entry(rec.ip_key().to_string()).or_insert_with(|| ip.clone());
            }
        }
        let mut tasks = JoinSet::new();
        for (key, ip) in wanted {
            let (app, limit) = (app.clone(), limit.clone());
            tasks.spawn(async move {
                let _permit = limit.acquire().await;
                let ips = app.ips.as_ref().expect("checked above");
                let outcome = ips.restore(&key, &ip).await.map_err(|e| e.to_string());
                (key, outcome)
            });
        }
        while let Some(Ok((key, outcome))) = tasks.join_next().await {
            restored_ips.insert(key, outcome);
        }
    }

    // Phase 2: start the cameras.
    let total = records.len();
    let mut tasks = JoinSet::new();
    for rec in records {
        let (app, limit) = (app.clone(), limit.clone());
        let restored_ip = restored_ips.get(rec.ip_key()).cloned().filter(|_| rec.camera_ip.is_some());
        tasks.spawn(async move {
            let _permit = limit.acquire().await;
            let id8 = short(&rec.camera_id).to_string();
            match restore_one(&app, rec, restored_ip).await {
                Ok(Some(_)) => true,
                Ok(None) => false,
                Err(e) => {
                    tracing::warn!("Restore failed for {id8}: {e}");
                    false
                }
            }
        });
    }
    let mut restored = 0;
    while let Some(joined) = tasks.join_next().await {
        if matches!(joined, Ok(true)) {
            restored += 1;
        }
    }

    // Phase 3: take down IPs that ended up with no live camera.
    if let Some(ips) = &app.ips {
        for (key, outcome) in restored_ips {
            if let Ok(ip) = outcome {
                if !app.registry.ip_in_use(&ip) {
                    ips.release(&key, &ip).await;
                }
            }
        }
    }
    tracing::info!("Restoration complete: {restored}/{total} active ({} failed)", total - restored);
}

// ── Watchdog helpers ───────────────────────────────────────────────────────
/// Re-spawn one FFmpeg stream of a live camera. Returns false on failure.
pub async fn restart_stream(app: &Arc<App>, rec: &CameraRecord, stream: Stream) -> bool {
    let id8 = short(&rec.camera_id);
    let (video, stream_id) = match stream {
        Stream::Main => (PathBuf::from(&rec.video_path), rec.camera_id.clone()),
        Stream::Sub => (sub_path_for(Path::new(&rec.video_path)), format!("{}_sub", rec.camera_id)),
    };
    if !video.exists() {
        tracing::error!("Watchdog: video file gone for {id8}; cannot restart");
        return false;
    }
    match start_ffmpeg(&app.cfg, &video, &stream_id) {
        Ok(proc) => {
            if !app.registry.replace_proc(&rec.camera_id, stream, proc.clone()) {
                // Deleted while we were restarting it.
                proc.stop(app.cfg.process_kill_grace).await;
            }
            true
        }
        Err(e) => {
            tracing::error!("Watchdog: failed to restart ffmpeg for {id8}: {e}");
            false
        }
    }
}

/// Re-open the ONVIF listener of a live camera. Returns false on failure.
pub async fn restart_onvif(app: &Arc<App>, rec: &CameraRecord) -> bool {
    match app.onvif.start(app.onvif_context(rec), rec.camera_ip.as_deref()).await {
        Ok(()) => {
            if !app.registry.contains(&rec.camera_id) {
                app.onvif.stop(&rec.camera_id).await;
            }
            true
        }
        Err(e) => {
            tracing::error!("Watchdog: failed to restart ONVIF for {}: {e}", short(&rec.camera_id));
            false
        }
    }
}

// ── Shutdown ───────────────────────────────────────────────────────────────
/// Tear everything down quickly. Database rows stay, so the cameras come
/// back on the next start.
pub async fn cleanup_all(app: &Arc<App>) {
    let states = app.registry.all();
    if !states.is_empty() {
        tracing::info!("Cleaning up {} camera(s)", states.len());
    }
    app.onvif.stop_all().await;
    let mut procs = Vec::new();
    for state in states {
        procs.push(state.ffmpeg);
        procs.extend(state.ffmpeg_sub);
    }
    stop_many(procs, app.cfg.process_kill_grace).await;
    if let Some(ips) = &app.ips {
        ips.cleanup_all().await;
    }
}
