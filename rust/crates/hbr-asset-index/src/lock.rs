//! Cooperative single-writer lock for shared SQLite databases across CLI,
//! Dencho, and HbrStory Editor processes (03 §6).
//!
//! Read-only clients do NOT acquire this lock and open consistent SQLite WAL
//! snapshots directly.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use hbr_asset_types::{AssetError, AssetResult};

pub struct SingleWriterLock {
    lock_path: PathBuf,
}

impl SingleWriterLock {
    pub fn acquire(db_path: &Path, timeout: Duration) -> AssetResult<Self> {
        let lock_path = PathBuf::from(format!("{}.writer.lock", db_path.display()));
        if let Some(parent) = lock_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let start = Instant::now();
        let pid = std::process::id();

        loop {
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&lock_path)
            {
                Ok(mut f) => {
                    let _ = writeln!(f, "{pid}");
                    return Ok(Self { lock_path });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    // Check if lock file is stale (older than 12 hours or same PID after crash)
                    if let Ok(meta) = fs::metadata(&lock_path) {
                        if let Ok(modified) = meta.modified() {
                            if modified.elapsed().unwrap_or_default() > Duration::from_secs(43200) {
                                let _ = fs::remove_file(&lock_path);
                                continue;
                            }
                        }
                    }
                    if start.elapsed() >= timeout {
                        return Err(AssetError::conflict(format!(
                            "another hbrip writer holds lock {}",
                            lock_path.display()
                        ))
                        .with_hint("Use read-only mode or connect to the shared asset-server."));
                    }
                    thread::sleep(Duration::from_millis(25));
                }
                Err(e) => return Err(AssetError::io(e.to_string())),
            }
        }
    }
}

impl Drop for SingleWriterLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.lock_path);
    }
}
