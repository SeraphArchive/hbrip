//! Asynchronous job registry, progress reporting, cancellation tokens, and
//! event hooks for CLI and JSON-RPC `asset-server`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use hbr_asset_types::{utc_now_iso, AssetError, AssetResult, JobId, JobProgress, JobRecord, JobStatus};
use serde_json::Value;

pub type JobEventSink = Arc<dyn Fn(&JobRecord) + Send + Sync>;

struct JobSlot {
    record: JobRecord,
    cancel: Arc<AtomicBool>,
}

pub struct JobManager {
    next_id: AtomicU64,
    jobs: Mutex<HashMap<String, JobSlot>>,
    event_sink: Mutex<Option<JobEventSink>>,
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
            jobs: Mutex::new(HashMap::new()),
            event_sink: Mutex::new(None),
        }
    }

    pub fn set_event_sink(&self, sink: JobEventSink) {
        if let Ok(mut g) = self.event_sink.lock() {
            *g = Some(sink);
        }
    }

    fn emit(&self, rec: &JobRecord) {
        if let Ok(g) = self.event_sink.lock() {
            if let Some(sink) = g.as_ref() {
                sink(rec);
            }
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
                    record: rec.clone(),
                    cancel: Arc::clone(&cancel),
                },
            );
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
            slot.record.clone()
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
        let updated = {
            let mut map = self
                .jobs
                .lock()
                .map_err(|_| AssetError::internal("job map lock poisoned"))?;
            let slot = map
                .get_mut(&id.0)
                .ok_or_else(|| AssetError::not_found(format!("job '{}' not found", id.0)))?;
            slot.cancel.store(true, Ordering::Relaxed);
            if !slot.record.status.is_terminal() {
                slot.record.status = JobStatus::Cancelled;
                slot.record.error = Some(AssetError::cancelled("cancelled by user"));
                slot.record.updated_at = utc_now_iso();
            }
            slot.record.clone()
        };
        self.emit(&updated);
        Ok(updated)
    }

    pub fn list(&self) -> Vec<JobRecord> {
        self.jobs
            .lock()
            .map(|m| m.values().map(|s| s.record.clone()).collect())
            .unwrap_or_default()
    }
}
