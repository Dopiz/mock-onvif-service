//! Watchdog: periodically check that each camera's FFmpeg stream(s) and ONVIF
//! listener are alive, and restart what died.
//!
//! Backoff: every restart attempt (successful or not) counts. The counter
//! resets once a camera has gone `WATCHDOG_RESTART_COOLDOWN_SECONDS` without
//! another attempt. After `WATCHDOG_MAX_RESTARTS` consecutive attempts the
//! camera is parked: it stays registered but is no longer restarted.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::app::App;
use crate::lifecycle::{restart_onvif, restart_stream};
use crate::registry::Stream;
use crate::util::short;

#[derive(Default)]
struct Tracker {
    count: u32,
    last_attempt: Option<Instant>,
    parked: bool,
}

#[derive(Default)]
pub struct Watchdog {
    trackers: HashMap<String, Tracker>,
}

impl Watchdog {
    pub fn is_parked(&self, camera_id: &str) -> bool {
        self.trackers.get(camera_id).is_some_and(|t| t.parked)
    }

    /// One pass over every live camera.
    pub async fn check_once(&mut self, app: &Arc<App>) {
        let states = app.registry.all();
        // Forget cameras that no longer exist.
        self.trackers.retain(|id, _| states.iter().any(|s| &s.record.camera_id == id));
        let cooldown = Duration::from_secs(app.cfg.watchdog_restart_cooldown_seconds);

        for state in states {
            let rec = &state.record;
            let id8 = short(&rec.camera_id);
            let tracker = self.trackers.entry(rec.camera_id.clone()).or_default();
            if tracker.parked {
                continue;
            }
            if tracker.count > 0 && tracker.last_attempt.is_some_and(|t| t.elapsed() > cooldown) {
                tracker.count = 0;
            }
            if tracker.count >= app.cfg.watchdog_max_restarts {
                tracker.parked = true;
                tracing::error!("Watchdog: camera {id8} parked after {} restart attempts", tracker.count);
                continue;
            }

            let mut attempted = false;
            if !state.ffmpeg.is_alive().await {
                tracing::warn!("Watchdog: ffmpeg dead for {id8}, restarting");
                restart_stream(app, rec, Stream::Main).await;
                attempted = true;
            }
            if let Some(sub) = &state.ffmpeg_sub {
                if !sub.is_alive().await {
                    tracing::warn!("Watchdog: sub-ffmpeg dead for {id8}, restarting");
                    restart_stream(app, rec, Stream::Sub).await;
                    attempted = true;
                }
            }
            if !app.onvif.is_alive(&rec.camera_id) {
                tracing::warn!("Watchdog: ONVIF listener down for {id8}, restarting");
                restart_onvif(app, rec).await;
                attempted = true;
            }
            if attempted {
                tracker.count += 1;
                tracker.last_attempt = Some(Instant::now());
            }
        }
    }
}

/// Run the watchdog forever. Abort the returned task to stop it.
pub fn spawn(app: Arc<App>) -> tokio::task::JoinHandle<()> {
    let interval = Duration::from_secs(app.cfg.watchdog_interval_seconds);
    tracing::info!(
        "Watchdog started (interval={}s, max_restarts={})",
        interval.as_secs(),
        app.cfg.watchdog_max_restarts
    );
    tokio::spawn(async move {
        let mut watchdog = Watchdog::default();
        loop {
            tokio::time::sleep(interval).await;
            watchdog.check_once(&app).await;
        }
    })
}
