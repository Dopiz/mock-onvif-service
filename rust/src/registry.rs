//! In-memory registry of live cameras. Nothing here is persisted: on startup
//! `restore_cameras` re-spawns the streams and registers fresh state.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::db::CameraRecord;
use crate::supervisor::Proc;

#[derive(Clone)]
pub struct RuntimeState {
    pub record: CameraRecord,
    pub ffmpeg: Arc<Proc>,
    pub ffmpeg_sub: Option<Arc<Proc>>,
    pub video_bitrate_kbps: u32,
}

/// Which FFmpeg stream of a camera.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Main,
    Sub,
}

#[derive(Default)]
pub struct RuntimeRegistry {
    state: Mutex<HashMap<String, RuntimeState>>,
}

impl RuntimeRegistry {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, RuntimeState>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn get(&self, camera_id: &str) -> Option<RuntimeState> {
        self.lock().get(camera_id).cloned()
    }

    pub fn put(&self, state: RuntimeState) {
        self.lock().insert(state.record.camera_id.clone(), state);
    }

    pub fn remove(&self, camera_id: &str) -> Option<RuntimeState> {
        self.lock().remove(camera_id)
    }

    /// All cameras, oldest first.
    pub fn all(&self) -> Vec<RuntimeState> {
        let mut all: Vec<_> = self.lock().values().cloned().collect();
        all.sort_by(|a, b| {
            (a.record.created_at, a.record.onvif_port, &a.record.camera_id).cmp(&(
                b.record.created_at,
                b.record.onvif_port,
                &b.record.camera_id,
            ))
        });
        all
    }

    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    pub fn contains(&self, camera_id: &str) -> bool {
        self.lock().contains_key(camera_id)
    }

    /// Is any live camera using this IP?
    pub fn ip_in_use(&self, ip: &str) -> bool {
        self.lock().values().any(|s| s.record.camera_ip.as_deref() == Some(ip))
    }

    /// Swap in a restarted FFmpeg process. Returns false (and changes
    /// nothing) when the camera was deleted in the meantime.
    pub fn replace_proc(&self, camera_id: &str, stream: Stream, proc: Arc<Proc>) -> bool {
        match self.lock().get_mut(camera_id) {
            Some(state) => {
                match stream {
                    Stream::Main => state.ffmpeg = proc,
                    Stream::Sub => state.ffmpeg_sub = Some(proc),
                }
                true
            }
            None => false,
        }
    }
}
