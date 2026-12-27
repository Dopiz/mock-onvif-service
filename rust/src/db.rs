//! SQLite persistence for camera metadata (`data/service.db`).
//!
//! Only durable metadata lives here. PIDs and other runtime state stay in
//! memory (see `registry`). The schema is shared with the Python service, so
//! an existing database opens as-is.

use std::path::Path;
use std::sync::Mutex;

use rusqlite::{params, Connection, OptionalExtension, Row};

use crate::error::{Result, ServiceError};
use crate::schemas::{NetMode, VideoParams};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS cameras (
    camera_id        TEXT PRIMARY KEY,
    video_path       TEXT NOT NULL,
    onvif_port       INTEGER NOT NULL,
    camera_ip        TEXT,
    shared_video_id  TEXT,
    sub_profile      INTEGER NOT NULL DEFAULT 0,
    manufacturer     TEXT NOT NULL DEFAULT 'MockONVIF',
    created_at       INTEGER NOT NULL,
    video_params     TEXT NOT NULL              -- JSON blob
);

CREATE INDEX IF NOT EXISTS idx_cameras_shared_video_id
    ON cameras(shared_video_id);
";

/// Durable camera metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct CameraRecord {
    pub camera_id: String,
    pub video_path: String,
    pub onvif_port: u16,
    pub video_params: VideoParams,
    pub created_at: i64,
    pub sub_profile: bool,
    pub manufacturer: String,
    pub shared_video_id: Option<String>,
    pub camera_ip: Option<String>,
    pub net_mode: NetMode,
}

impl CameraRecord {
    /// Name under which this camera's IP is held by the IP provider: the
    /// upload's shared id for a group IP, the camera itself otherwise.
    pub fn ip_key(&self) -> &str {
        match (self.net_mode, &self.shared_video_id) {
            (NetMode::GroupIp, Some(shared)) => shared,
            _ => &self.camera_id,
        }
    }

    /// Id of the snapshot file (shared by all cameras of a batch upload).
    pub fn snapshot_id(&self) -> &str {
        self.shared_video_id.as_deref().unwrap_or(&self.camera_id)
    }

    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        let params_json: String = row.get("video_params")?;
        let video_params = serde_json::from_str(&params_json).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
        })?;
        let camera_ip: Option<String> = row.get("camera_ip")?;
        let stored_mode: Option<String> = row.get("net_mode")?;
        // Rows written by the Python service have no net_mode.
        let net_mode = stored_mode.as_deref().and_then(NetMode::parse).unwrap_or(
            if camera_ip.is_some() { NetMode::Ip } else { NetMode::Port },
        );
        Ok(CameraRecord {
            camera_id: row.get("camera_id")?,
            video_path: row.get("video_path")?,
            onvif_port: row.get("onvif_port")?,
            video_params,
            created_at: row.get("created_at")?,
            sub_profile: row.get::<_, i64>("sub_profile")? != 0,
            manufacturer: row.get("manufacturer")?,
            shared_video_id: row.get("shared_video_id")?,
            camera_ip,
            net_mode,
        })
    }
}

fn db_err(op: &str) -> impl Fn(rusqlite::Error) -> ServiceError + '_ {
    move |e| ServiceError::Persistence(format!("DB {op} failed: {e}"))
}

/// Thread-safe repository. Holds the only connection.
pub struct CameraRepository {
    conn: Mutex<Connection>,
}

impl CameraRepository {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| ServiceError::Persistence(format!("cannot create {parent:?}: {e}")))?;
        }
        Self::init(Connection::open(path).map_err(db_err("open"))?)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory().map_err(db_err("open"))?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "journal_mode", "WAL").map_err(db_err("pragma"))?;
        conn.pragma_update(None, "foreign_keys", "ON").map_err(db_err("pragma"))?;
        conn.execute_batch(SCHEMA).map_err(db_err("schema"))?;
        // Columns added after the first release. CREATE TABLE IF NOT EXISTS
        // does not add columns, so add them when missing.
        let has_net_mode = conn
            .prepare("SELECT 1 FROM pragma_table_info('cameras') WHERE name = 'net_mode'")
            .and_then(|mut s| s.exists([]))
            .map_err(db_err("schema"))?;
        if !has_net_mode {
            conn.execute_batch("ALTER TABLE cameras ADD COLUMN net_mode TEXT")
                .map_err(db_err("schema"))?;
        }
        Ok(CameraRepository { conn: Mutex::new(conn) })
    }

    fn conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn upsert(&self, rec: &CameraRecord) -> Result<()> {
        let params_json = serde_json::to_string(&rec.video_params)
            .map_err(|e| ServiceError::Persistence(format!("DB upsert failed: {e}")))?;
        self.conn()
            .execute(
                "INSERT INTO cameras (camera_id, video_path, onvif_port, camera_ip,
                                      shared_video_id, sub_profile, manufacturer,
                                      created_at, video_params, net_mode)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(camera_id) DO UPDATE SET
                     video_path      = excluded.video_path,
                     onvif_port      = excluded.onvif_port,
                     camera_ip       = excluded.camera_ip,
                     shared_video_id = excluded.shared_video_id,
                     sub_profile     = excluded.sub_profile,
                     manufacturer    = excluded.manufacturer,
                     created_at      = excluded.created_at,
                     video_params    = excluded.video_params,
                     net_mode        = excluded.net_mode",
                params![
                    rec.camera_id,
                    rec.video_path,
                    rec.onvif_port,
                    rec.camera_ip,
                    rec.shared_video_id,
                    rec.sub_profile as i64,
                    rec.manufacturer,
                    rec.created_at,
                    params_json,
                    rec.net_mode.as_str(),
                ],
            )
            .map(|_| ())
            .map_err(db_err("upsert"))
    }

    pub fn delete(&self, camera_id: &str) -> Result<()> {
        self.conn()
            .execute("DELETE FROM cameras WHERE camera_id = ?1", [camera_id])
            .map(|_| ())
            .map_err(db_err("delete"))
    }

    pub fn get(&self, camera_id: &str) -> Result<Option<CameraRecord>> {
        self.conn()
            .query_row("SELECT * FROM cameras WHERE camera_id = ?1", [camera_id], CameraRecord::from_row)
            .optional()
            .map_err(db_err("get"))
    }

    pub fn all(&self) -> Result<Vec<CameraRecord>> {
        let conn = self.conn();
        let mut stmt = conn
            .prepare("SELECT * FROM cameras ORDER BY created_at ASC, rowid ASC")
            .map_err(db_err("all"))?;
        let rows = stmt.query_map([], CameraRecord::from_row).map_err(db_err("all"))?;
        let mut out = Vec::new();
        for row in rows {
            match row {
                Ok(rec) => out.push(rec),
                // One unreadable row must not hide every other camera.
                Err(e) => tracing::warn!("Skipping unreadable camera row: {e}"),
            }
        }
        Ok(out)
    }

    /// Cameras (other than `exclude_id`) that still use a shared video.
    pub fn count_using_shared_video(&self, shared_video_id: &str, exclude_id: &str) -> Result<u64> {
        self.conn()
            .query_row(
                "SELECT COUNT(*) FROM cameras WHERE shared_video_id = ?1 AND camera_id != ?2",
                [shared_video_id, exclude_id],
                |r| r.get(0),
            )
            .map_err(db_err("count_using_shared_video"))
    }

    /// Cameras (other than `exclude_id`) that still use an IP.
    pub fn count_using_ip(&self, ip: &str, exclude_id: &str) -> Result<u64> {
        self.conn()
            .query_row(
                "SELECT COUNT(*) FROM cameras WHERE camera_ip = ?1 AND camera_id != ?2",
                [ip, exclude_id],
                |r| r.get(0),
            )
            .map_err(db_err("count_using_ip"))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn record(camera_id: &str) -> CameraRecord {
        CameraRecord {
            camera_id: camera_id.to_string(),
            video_path: format!("data/videos/{camera_id}.mp4"),
            onvif_port: 12001,
            video_params: VideoParams::default(),
            created_at: 1_700_000_000,
            sub_profile: false,
            manufacturer: "TestCam".into(),
            shared_video_id: None,
            camera_ip: None,
            net_mode: NetMode::Port,
        }
    }

    #[test]
    fn upsert_get_round_trip() {
        let repo = CameraRepository::open_in_memory().unwrap();
        let mut rec = record("cam-1");
        rec.sub_profile = true;
        rec.shared_video_id = Some("shared-1".into());
        rec.camera_ip = Some("192.168.1.201".into());
        rec.net_mode = NetMode::GroupIp;
        repo.upsert(&rec).unwrap();
        assert_eq!(repo.get("cam-1").unwrap(), Some(rec));
        assert_eq!(repo.get("missing").unwrap(), None);
    }

    #[test]
    fn upsert_updates_existing_row() {
        let repo = CameraRepository::open_in_memory().unwrap();
        let mut rec = record("cam-1");
        repo.upsert(&rec).unwrap();
        rec.onvif_port = 12050;
        rec.manufacturer = "Renamed".into();
        repo.upsert(&rec).unwrap();
        assert_eq!(repo.all().unwrap(), vec![rec]);
    }

    #[test]
    fn all_is_ordered_by_creation_time() {
        let repo = CameraRepository::open_in_memory().unwrap();
        for (id, ts) in [("c", 30), ("a", 10), ("b", 20)] {
            let mut rec = record(id);
            rec.created_at = ts;
            repo.upsert(&rec).unwrap();
        }
        let ids: Vec<_> = repo.all().unwrap().into_iter().map(|r| r.camera_id).collect();
        assert_eq!(ids, ["a", "b", "c"]);
    }

    #[test]
    fn delete_removes_row() {
        let repo = CameraRepository::open_in_memory().unwrap();
        repo.upsert(&record("cam-1")).unwrap();
        repo.delete("cam-1").unwrap();
        repo.delete("cam-1").unwrap(); // idempotent
        assert!(repo.all().unwrap().is_empty());
    }

    #[test]
    fn shared_video_and_ip_counts() {
        let repo = CameraRepository::open_in_memory().unwrap();
        for id in ["a", "b", "c"] {
            let mut rec = record(id);
            rec.shared_video_id = Some("shared".into());
            rec.camera_ip = Some("10.0.0.5".into());
            repo.upsert(&rec).unwrap();
        }
        assert_eq!(repo.count_using_shared_video("shared", "a").unwrap(), 2);
        assert_eq!(repo.count_using_shared_video("other", "a").unwrap(), 0);
        assert_eq!(repo.count_using_ip("10.0.0.5", "a").unwrap(), 2);
        assert_eq!(repo.count_using_ip("10.0.0.6", "a").unwrap(), 0);
    }

    #[test]
    fn opens_database_created_by_python_service() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("service.db");
        {
            // Schema and row exactly as the Python service writes them.
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(SCHEMA).unwrap();
            conn.execute(
                "INSERT INTO cameras VALUES ('legacy-port', 'data/videos/x.mp4', 12003, NULL, NULL,
                 1, 'Old', 1600000000,
                 '{\"width\": 1280, \"height\": 720, \"fps\": 25.0, \"video_bitrate\": \"2M\", \"audio_bitrate\": \"64k\"}')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cameras VALUES ('legacy-macvlan', 'data/videos/y.mp4', 80,
                 '192.168.0.201', NULL, 0, 'Old', 1600000001, '{}')",
                [],
            )
            .unwrap();
        }
        let repo = CameraRepository::open(&path).unwrap();
        let all = repo.all().unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].net_mode, NetMode::Port);
        assert_eq!(all[0].video_params.width, 1280);
        assert!(all[0].sub_profile);
        assert_eq!(all[1].net_mode, NetMode::Ip);
        assert_eq!(all[1].video_params, VideoParams::default());
        // Reopening must not try to add the column twice.
        drop(repo);
        CameraRepository::open(&path).unwrap();
    }
}
