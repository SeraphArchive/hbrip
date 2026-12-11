//! Asynchronous job registry, progress reporting, cancellation tokens, and
//! multi-subscriber event hooks for CLI and JSON-RPC `asset-server`.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use hbr_asset_types::{
    utc_now_iso, AssetError, AssetResult, JobId, JobProgress, JobRecord, JobStatus,
};
use serde_json::Value;

pub type JobEventSink = Arc<dyn Fn(&JobRecord) + Send + Sync>;

const MAX_RETAINED_TERMINAL_JOBS: usize = 1000;

struct JobSlot {
    seq: u64,
    record: JobRecord,
    cancel: Arc<AtomicBool>,
}

pub struct JobManager {
    next_id: AtomicU64,
    next_sub_id: AtomicU64,
    jobs: Mutex<HashMap<String, JobSlot>>,
    subscribers: Mutex<BTreeMap<u64, JobEventSink>>,
}

impl Default for JobManager {
    fn default() -> Self {
        Self::new()
    }
}

impl JobManager {
    pub fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            next_sub_id: AtomicU64::new(1),
            jobs: Mutex::new(HashMap::new()),
            subscribers: Mutex::new(BTreeMap::new()),
        }
    }

    /// Backwards-compatible single sink registration (replaces subscriber slot 0).
    pub fn set_event_sink(&self, sink: JobEventSink) {
        if let Ok(mut g) = self.subscribers.lock() {
            g.insert(0, sink);
        }
    }

    /// Register a new job event subscriber and return its subscription handle ID.
    pub fn subscribe(&self, sink: JobEventSink) -> u64 {
        let sid = self.next_sub_id.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut g) = self.subscribers.lock() {
            g.insert(sid, sink);
        }
        sid
    }

    /// Remove a previously registered job event subscriber.
    pub fn unsubscribe(&self, subscription_id: u64) {
        if let Ok(mut g) = self.subscribers.lock() {
            g.remove(&subscription_id);
        }
    }

    fn emit(&self, rec: &JobRecord) {
        let sinks: Vec<JobEventSink> = self
            .subscribers
            .lock()
            .map(|g| g.values().cloned().collect())
            .unwrap_or_default();
        for sink in sinks {
            sink(rec);
        }
    }

    fn prune_terminal_locked(map: &mut HashMap<String, JobSlot>) {
        let mut terminal: Vec<(u64, String)> = map
            .iter()
            .filter(|(_, s)| s.record.status.is_terminal())
            .map(|(k, s)| (s.seq, k.clone()))
            .collect();
        if terminal.len() <= MAX_RETAINED_TERMINAL_JOBS {
            return;
        }
        terminal.sort_by_key(|(seq, _)| *seq);
        let to_remove = terminal.len() - MAX_RETAINED_TERMINAL_JOBS;
        for (_, key) in terminal.into_iter().take(to_remove) {
            map.remove(&key);
        }
    }

    pub fn create(&self, kind: &str) -> (JobId, Arc<AtomicBool>) {
        let num = self.next_id.fetch_add(1, Ordering::Relaxed);
        let id = JobId(format!("job-{num}"));
        let now = utc_now_iso();
        let rec = JobRecord {
            id: id.clone(),
            kind: kind.to_string(),
            status: JobStatus::Queued,
            progress: JobProgress {
                stage: "queued".to_string(),
                completed: 0,
                total: None,
                bytes_processed: 0,
                message: None,
            },
            result: None,
            error: None,
            created_at: now.clone(),
            updated_at: now,
        };
        let cancel = Arc::new(AtomicBool::new(false));
        if let Ok(mut map) = self.jobs.lock() {
            map.insert(
                id.0.clone(),
                JobSlot {
                    seq: num,
                    record: rec.clone(),
                    cancel: Arc::clone(&cancel),
                },
            );
            Self::prune_terminal_locked(&mut map);
        }
        self.emit(&rec);
        (id, cancel)
    }

    pub fn update_progress(&self, id: &JobId, progress: JobProgress) {
        let updated = {
            let Ok(mut map) = self.jobs.lock() else { return };
            let Some(slot) = map.get_mut(&id.0) else { return };
            if slot.record.status.is_terminal() {
                return;
            }
            slot.record.status = JobStatus::Running;
            slot.record.progress = progress;
            slot.record.updated_at = utc_now_iso();
            slot.record.clone()
        };
        self.emit(&updated);
    }

    pub fn complete(&self, id: &JobId, res: AssetResult<Value>) {
        let updated = {
            let Ok(mut map) = self.jobs.lock() else { return };
            let Some(slot) = map.get_mut(&id.0) else { return };
            // Never overwrite an already-terminal job (e.g. cancelled before worker returned)
            if slot.record.status.is_terminal() {
                Self::prune_terminal_locked(&mut map);
                return;
            }
            slot.record.updated_at = utc_now_iso();
            match res {
                Ok(val) => {
                    if slot.cancel.load(Ordering::Relaxed) {
                        slot.record.status = JobStatus::Cancelled;
                        slot.record.error = Some(AssetError::cancelled("job cancelled"));
                    } else {
                        slot.record.status = JobStatus::Succeeded;
                        slot.record.progress.stage = "done".to_string();
                        slot.record.result = Some(val);
                    }
                }
                Err(err) => {
                    if err.code == hbr_asset_types::AssetErrorCode::Cancelled
                        || slot.cancel.load(Ordering::Relaxed)
                    {
                        slot.record.status = JobStatus::Cancelled;
                    } else {
                        slot.record.status = JobStatus::Failed;
                    }
                    slot.record.error = Some(err);
                }
            }
            let cloned = slot.record.clone();
            Self::prune_terminal_locked(&mut map);
            cloned
        };
        self.emit(&updated);
    }

    pub fn get(&self, id: &JobId) -> AssetResult<JobRecord> {
        let map = self
            .jobs
            .lock()
            .map_err(|_| AssetError::internal("job map lock poisoned"))?;
        map.get(&id.0)
            .map(|s| s.record.clone())
            .ok_or_else(|| AssetError::not_found(format!("job '{}' not found", id.0)))
    }

    pub fn cancel(&self, id: &JobId) -> AssetResult<JobRecord> {
        let (updated, transitioned) = {
            let mut map = self
                .jobs
                .lock()
                .map_err(|_| AssetError::internal("job map lock poisoned"))?;
            let slot = map
                .get_mut(&id.0)
                .ok_or_else(|| AssetError::not_found(format!("job '{}' not found", id.0)))?;
            slot.cancel.store(true, Ordering::Relaxed);
            let transitioned = if !slot.record.status.is_terminal() {
                slot.record.status = JobStatus::Cancelled;
                slot.record.error = Some(AssetError::cancelled("cancelled by user"));
                slot.record.updated_at = utc_now_iso();
                true
            } else {
                false
            };
            (slot.record.clone(), transitioned)
        };
        if transitioned {
            self.emit(&updated);
        }
        Ok(updated)
    }

    pub fn list(&self) -> Vec<JobRecord> {
        self.jobs
            .lock()
            .map(|m| {
                let mut rows: Vec<(u64, JobRecord)> =
                    m.values().map(|s| (s.seq, s.record.clone())).collect();
                rows.sort_by_key(|(seq, _)| *seq);
                rows.into_iter().map(|(_, r)| r).collect()
            })
            .unwrap_or_default()
    }
}
