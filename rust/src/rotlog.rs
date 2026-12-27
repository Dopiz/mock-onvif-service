//! Size-based rotating log file (`name.log`, `name.log.1` ... `name.log.N`).

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

pub const MAX_LOG_SIZE: u64 = 3 * 1024 * 1024;
pub const BACKUP_COUNT: u32 = 3;

pub struct RotatingLog {
    path: PathBuf,
    file: Option<File>,
    size: u64,
    max_bytes: u64,
    backups: u32,
}

impl RotatingLog {
    pub fn open(path: &Path) -> Self {
        Self::with_limits(path, MAX_LOG_SIZE, BACKUP_COUNT)
    }

    pub fn with_limits(path: &Path, max_bytes: u64, backups: u32) -> Self {
        RotatingLog { path: path.to_path_buf(), file: None, size: 0, max_bytes, backups }
    }

    fn backup(&self, n: u32) -> PathBuf {
        PathBuf::from(format!("{}.{n}", self.path.display()))
    }

    fn rotate(&mut self) {
        self.file = None;
        if self.backups == 0 {
            let _ = std::fs::remove_file(&self.path);
        } else {
            for n in (1..self.backups).rev() {
                let _ = std::fs::rename(self.backup(n), self.backup(n + 1));
            }
            let _ = std::fs::rename(&self.path, self.backup(1));
        }
        self.size = 0;
    }

    /// Append one line. Errors are swallowed: logging must never take the
    /// service down.
    pub fn write_line(&mut self, line: &str) {
        let len = line.len() as u64 + 1;
        if self.file.is_some() && self.size + len > self.max_bytes {
            self.rotate();
        }
        if self.file.is_none() {
            match OpenOptions::new().create(true).append(true).open(&self.path) {
                Ok(f) => {
                    self.size = f.metadata().map(|m| m.len()).unwrap_or(0);
                    self.file = Some(f);
                    if self.size > 0 && self.size + len > self.max_bytes {
                        self.rotate();
                        return self.write_line(line);
                    }
                }
                Err(_) => return,
            }
        }
        if let Some(f) = self.file.as_mut() {
            if f.write_all(line.as_bytes()).and_then(|_| f.write_all(b"\n")).is_ok() {
                self.size += len;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_and_caps_backups() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.log");
        let mut log = RotatingLog::with_limits(&path, 25, 2);
        for i in 0..20 {
            log.write_line(&format!("line-{i:04}")); // 10 bytes each
        }
        assert!(path.exists());
        assert!(dir.path().join("x.log.1").exists());
        assert!(dir.path().join("x.log.2").exists());
        assert!(!dir.path().join("x.log.3").exists());
        for entry in std::fs::read_dir(dir.path()).unwrap() {
            assert!(entry.unwrap().metadata().unwrap().len() <= 25);
        }
        // Newest line is in the live file.
        assert!(std::fs::read_to_string(&path).unwrap().contains("line-0019"));
    }

    #[test]
    fn appends_to_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.log");
        RotatingLog::open(&path).write_line("first");
        RotatingLog::open(&path).write_line("second");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first\nsecond\n");
    }
}
