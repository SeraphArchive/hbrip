//! SQLite resume ledger compatible 1:1 with `hbrip/ledger.py`.
//!
//! Tracks `(bundle, size, mtime, status, nfiles)` so interrupted batch runs resume
//! without re-extracting completed bundles, while failed or modified bundles retry
//! automatically. Separate ledger files keep distinct type selections isolated.

use std::fs;
use std::path::Path;
use std::time::UNIX_EPOCH;

use hbr_asset_types::{AssetError, AssetResult};
use rusqlite::{params, Connection, OptionalExtension};

pub struct ResumeLedger {
    conn: Connection,
}

impl ResumeLedger {
    pub fn open(path: &Path) -> AssetResult<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path).map_err(|e| AssetError::io(e.to_string()))?;
        conn.execute_batch(
            "PRAGMA busy_timeout=30000;
             CREATE TABLE IF NOT EXISTS done(
                 bundle TEXT PRIMARY KEY,
                 size   INT,
                 mtime  REAL,
                 status TEXT,
                 nfiles INT
             );
             CREATE TABLE IF NOT EXISTS export_context(
                 bundle TEXT PRIMARY KEY,
                 fingerprint TEXT NOT NULL,
                 outputs TEXT NOT NULL
             );",
        )
        .map_err(|e| AssetError::io(e.to_string()))?;
        Ok(Self { conn })
    }

    fn key_for(path: &Path) -> Option<(String, i64, f64)> {
        let meta = fs::metadata(path).ok()?;
        let size = meta.len() as i64;
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        Some((path.to_string_lossy().into_owned(), size, mtime))
    }

    /// Returns `true` iff `path` exists and matches a `"done"` row with identical size
    /// and mtime within 1 microsecond.
    pub fn is_done(&self, path: &Path) -> bool {
        let Some((key, size, mtime)) = Self::key_for(path) else {
            return false;
        };
        let row: Option<(i64, f64, String)> = self
            .conn
            .query_row(
                "SELECT size, mtime, status FROM done WHERE bundle = ?1",
                params![key],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .ok()
            .flatten();
        match row {
            Some((rsize, rmtime, status)) => {
                rsize == size && (rmtime - mtime).abs() < 1e-6 && status == "done"
            }
            None => false,
        }
    }

    pub fn has_entries(&self) -> AssetResult<bool> {
        self.conn.query_row("SELECT EXISTS(SELECT 1 FROM done)", [], |r| r.get(0))
            .map_err(|e| AssetError::io(e.to_string()))
    }

    pub fn export_done(&self, path: &Path, fingerprint: &str, out: &Path) -> bool {
        if !self.is_done(path) {
            return false;
        }
        let row = self.conn.query_row(
            "SELECT outputs FROM export_context WHERE bundle = ?1 AND fingerprint = ?2",
            params![path.to_string_lossy().as_ref(), fingerprint], |r| r.get::<_, String>(0),
        );
        row.ok().and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
            .is_some_and(|files| files.iter().all(|f| out.join(f).is_file()))
    }

    pub fn record_export(&mut self, path: &Path, fingerprint: &str, outputs: &[String]) -> AssetResult<()> {
        let files = serde_json::to_string(outputs).map_err(|e| AssetError::internal(e.to_string()))?;
        // A crash between updates leaves no matching context and forces a retry.
        self.conn.execute("DELETE FROM export_context WHERE bundle = ?1",
            params![path.to_string_lossy().as_ref()]).map_err(|e| AssetError::io(e.to_string()))?;
        self.record(path, "done", outputs.len())?;
        self.conn.execute("INSERT INTO export_context VALUES(?1, ?2, ?3)",
            params![path.to_string_lossy().as_ref(), fingerprint, files])
            .map_err(|e| AssetError::io(e.to_string()))?;
        Ok(())
    }

    /// Upsert one bundle's status (`"done"` or `"failed"`) and exported file count.
    pub fn record(&mut self, path: &Path, status: &str, nfiles: usize) -> AssetResult<()> {
        let (key, size, mtime) = Self::key_for(path)
            .unwrap_or_else(|| (path.to_string_lossy().into_owned(), 0, 0.0));
        self.conn
            .execute(
                "INSERT OR REPLACE INTO done(bundle, size, mtime, status, nfiles)
                 VALUES(?1, ?2, ?3, ?4, ?5)",
                params![key, size, mtime, status, nfiles as i64],
            )
            .map_err(|e| AssetError::io(e.to_string()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ledger_tracks_done_failed_and_file_mutations() {
        let dir = std::env::temp_dir().join(format!("hbr_ledger_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("extract.sqlite");
        let target = dir.join("sample.bundle");
        fs::write(&target, b"hello").unwrap();

        let mut led = ResumeLedger::open(&db).unwrap();
        assert!(!led.is_done(&target));

        led.record(&target, "failed", 0).unwrap();
        assert!(!led.is_done(&target), "failed entries must remain retriable");

        led.record(&target, "done", 3).unwrap();
        assert!(led.is_done(&target));

        // Modifying size invalidates done status
        fs::write(&target, b"hello world!").unwrap();
        assert!(!led.is_done(&target));

        led.record(&target, "done", 5).unwrap();
        assert!(led.is_done(&target));

        let output = dir.join("result.txt");
        fs::write(&output, b"ok").unwrap();
        led.record_export(&target, "cfg1", &["result.txt".to_string()]).unwrap();
        assert!(led.export_done(&target, "cfg1", &dir));
        assert!(!led.export_done(&target, "cfg2", &dir));
        fs::remove_file(output).unwrap();
        assert!(!led.export_done(&target, "cfg1", &dir));
        led.record(&target, "partial", 1).unwrap();
        assert!(!led.is_done(&target));
        drop(led);
        let _ = fs::remove_dir_all(&dir);
    }
}
