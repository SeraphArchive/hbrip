//! Cooperative single-writer lock for shared SQLite databases across CLI,
//! Dencho, and HbrStory Editor processes (03 §6).
//!
//! Read-only clients do NOT acquire this lock and open consistent SQLite WAL
//! snapshots directly. Stale locks left behind by crashed processes are
//! recovered immediately via OS PID-liveness checks rather than blocking for
//! hours.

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
                    let _ = f.flush();
                    return Ok(Self { lock_path });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    if is_stale_lock(&lock_path) {
                        let _ = fs::remove_file(&lock_path);
                        continue;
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

fn is_stale_lock(lock_path: &Path) -> bool {
    if let Ok(content) = fs::read_to_string(lock_path) {
        if let Some(first_line) = content.lines().next() {
            if let Ok(owner_pid) = first_line.trim().parse::<u32>() {
                if owner_pid != 0 && owner_pid != std::process::id() {
                    return !is_pid_alive(owner_pid);
                }
            }
        }
    }
    // Fallback safety valve if lock file has unreadable/empty contents:
    // recover 0-byte crashed lockfiles after 5s (matching Python), otherwise 12h.
    if let Ok(meta) = fs::metadata(lock_path) {
        if let Ok(modified) = meta.modified() {
            let threshold = if meta.len() == 0 {
                Duration::from_secs(5)
            } else {
                Duration::from_secs(43200)
            };
            if modified.elapsed().unwrap_or_default() > threshold {
                return true;
            }
        }
    }
    false
}

#[cfg(windows)]
fn is_pid_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ACCESS_DENIED};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    const STILL_ACTIVE: u32 = 259;
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        // Access denied means the process exists under another user/elevation
        return unsafe { GetLastError() } == ERROR_ACCESS_DENIED;
    }
    let mut exit_code: u32 = 0;
    let ok = unsafe { GetExitCodeProcess(handle, &mut exit_code) };
    unsafe { CloseHandle(handle) };
    ok != 0 && exit_code == STILL_ACTIVE
}

#[cfg(unix)]
fn is_pid_alive(pid: u32) -> bool {
    // Guard against negative pid_t wraparound: kill(-1, 0) probes every process
    // and kill(-pgid, 0) probes a process group instead of a single PID!
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    let rc = unsafe { kill(pid as i32, 0) };
    if rc == 0 {
        return true;
    }
    // EPERM (1) means process exists but belongs to another user
    std::io::Error::last_os_error().raw_os_error() == Some(1)
}

#[cfg(not(any(windows, unix)))]
fn is_pid_alive(_pid: u32) -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovers_stale_lock_from_dead_pid() {
        let dir = std::env::temp_dir().join(format!("hbr_lock_stale_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("test.sqlite");
        let lock_file = PathBuf::from(format!("{}.writer.lock", db.display()));
        // Write a guaranteed non-existent positive PID (<= i32::MAX so Unix kill() never wraps negative)
        fs::write(&lock_file, "2000000000\n").unwrap();
        assert!(!is_pid_alive(u32::MAX));

        let guard = SingleWriterLock::acquire(&db, Duration::from_millis(200)).unwrap();
        drop(guard);
        assert!(!lock_file.exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
