//! Persistent Python UnityPy Worker supervisor & versioned NDJSON client (03 §3).
//!
//! Guarantees:
//! * Never spawns Python until an actual Unity-decoding operation is invoked.
//! * Enforces protocol version (`1.0`), path allowlist (read + optional write split),
//!   bounded LRU cache, stderr isolation, crash auto-restart, and preemptive
//!   timeout/kill cancellation via a dedicated stdout reader thread.
//! * Reports `AssetErrorCode::ComponentMissing` cleanly when no Python/Worker
//!   runtime or `UnityPy` package is installed so L0/Catalog/Index commands continue working.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use hbr_asset_types::{AssetError, AssetErrorCode, AssetResult, ComponentStatus, PROTOCOL_VERSION};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const HELLO_TIMEOUT: Duration = Duration::from_secs(15);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(500);
const SHUTDOWN_WAIT_GRACE: Duration = Duration::from_millis(200);
const RECV_POLL_TICK: Duration = Duration::from_millis(50);

#[derive(Debug, Clone)]
pub struct WorkerLaunchConfig {
    /// Executable to run (either a standalone worker binary or a Python interpreter).
    pub program: PathBuf,
    /// Leading arguments (e.g. `["path/to/worker.py"]` when using Python).
    pub args: Vec<String>,
    /// Allowed filesystem roots the worker may read (and write unless `writable_roots` is configured).
    pub allowed_roots: Vec<PathBuf>,
    /// Maximum cached UnityPy environments in the worker.
    pub max_cache_entries: usize,
    /// Per-request timeout.
    pub request_timeout: Duration,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerHelloInfo {
    pub worker_version: String,
    pub protocol: String,
    #[serde(default)]
    pub python_version: Option<String>,
    #[serde(default)]
    pub unitypy_version: Option<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

#[derive(Serialize)]
struct WorkerRequest<'a> {
    protocol: &'static str,
    id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    task_id: Option<&'a str>,
    method: &'a str,
    params: Value,
}

#[derive(Deserialize)]
struct WorkerResponse {
    protocol: String,
    id: Option<String>,
    ok: bool,
    result: Option<Value>,
    error: Option<WorkerErrPayload>,
}

#[derive(Deserialize)]
struct WorkerErrPayload {
    code: String,
    message: String,
}

type StdoutLineMsg = Result<Option<String>, std::io::Error>;

enum SendError {
    /// Caller cancelled via `AtomicBool` -> kill worker immediately, never retry.
    Cancelled(AssetError),
    /// Request exceeded deadline -> kill worker immediately, never retry.
    TimedOut(AssetError),
    /// Pipe/EOF/reader disconnect -> kill worker; eligible for 1 auto-restart retry.
    IoCrash(AssetError),
    /// Malformed JSON, protocol mismatch, or mismatched response ID -> kill worker, never retry.
    Protocol(AssetError),
    /// Worker returned structured `ok: false` -> worker remains healthy, return error directly.
    Application(AssetError),
}

impl SendError {
    fn into_asset_error(self) -> AssetError {
        match self {
            Self::Cancelled(e)
            | Self::TimedOut(e)
            | Self::IoCrash(e)
            | Self::Protocol(e)
            | Self::Application(e) => e,
        }
    }
}

struct RunningWorker {
    child: Child,
    stdin: ChildStdin,
    stdout_rx: mpsc::Receiver<StdoutLineMsg>,
    hello: WorkerHelloInfo,
    synced_roots_version: u64,
}

impl RunningWorker {
    fn terminate_and_reap(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct WorkerState {
    config: Option<WorkerLaunchConfig>,
    /// When `Some`, restricts worker writes strictly to these roots.
    /// When `None`, omitted from `hello`/`set_roots` so the worker defaults writes to `allowed_roots`.
    writable_roots: Option<Vec<PathBuf>>,
    roots_version: u64,
}

/// Thread-safe, lazily started, auto-restarting persistent UnityPy worker client.
pub struct UnityWorkerClient {
    state: Mutex<WorkerState>,
    running: Mutex<Option<RunningWorker>>,
    next_id: AtomicU64,
}

impl UnityWorkerClient {
    pub fn new(config: Option<WorkerLaunchConfig>) -> Self {
        let config = config.map(|mut cfg| {
            cfg.allowed_roots = dedup_roots(cfg.allowed_roots);
            cfg
        });
        Self {
            state: Mutex::new(WorkerState {
                config,
                writable_roots: None,
                roots_version: 1,
            }),
            running: Mutex::new(None),
            next_id: AtomicU64::new(1),
        }
    }

    /// Discover a worker installation without starting Python.
    pub fn discover(components_dir: &Path, extra_roots: &[PathBuf]) -> Option<WorkerLaunchConfig> {
        let allowed_roots = dedup_roots(extra_roots.to_vec());

        // 1. Explicit env override
        if let Ok(exe) = std::env::var("HBRIP_UNITY_WORKER") {
            let p = PathBuf::from(exe.trim());
            if p.is_file() {
                if p.extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.eq_ignore_ascii_case("py"))
                    .unwrap_or(false)
                {
                    let mut py_roots = extra_roots.to_vec();
                    // Include ancestors of the script itself, CWD, and current_exe so `.venv`
                    // is located even when `extra_roots` is empty.
                    push_ancestors(&mut py_roots, &p, 4);
                    py_roots.extend(default_venv_search_roots());
                    let py_roots = dedup_roots(py_roots);
                    if let Some(py) = discover_python(&py_roots) {
                        return Some(WorkerLaunchConfig {
                            program: py,
                            args: vec![p.to_string_lossy().into_owned()],
                            allowed_roots,
                            max_cache_entries: 8,
                            request_timeout: Duration::from_secs(120),
                        });
                    }
                } else {
                    return Some(WorkerLaunchConfig {
                        program: p,
                        args: Vec::new(),
                        allowed_roots,
                        max_cache_entries: 8,
                        request_timeout: Duration::from_secs(120),
                    });
                }
            }
        }

        // 2. Installed standalone component directory (<components>/unitypy/...)
        let comp_dir = components_dir.join("unitypy");
        let exe_name = if cfg!(windows) {
            "hbrip-unitypy-worker.exe"
        } else {
            "hbrip-unitypy-worker"
        };
        let comp_exe = comp_dir.join(exe_name);
        if comp_exe.is_file() {
            return Some(WorkerLaunchConfig {
                program: comp_exe,
                args: Vec::new(),
                allowed_roots,
                max_cache_entries: 8,
                request_timeout: Duration::from_secs(120),
            });
        }
        let comp_script = comp_dir.join("worker.py");
        if comp_script.is_file() {
            if let Some(py) = discover_python(std::slice::from_ref(&comp_dir)) {
                return Some(WorkerLaunchConfig {
                    program: py,
                    args: vec![comp_script.to_string_lossy().into_owned()],
                    allowed_roots,
                    max_cache_entries: 8,
                    request_timeout: Duration::from_secs(120),
                });
            }
        }

        // 3. Development / source tree layout (`worker/hbrip_worker/worker.py`)
        let search = default_venv_search_roots();
        for root in &search {
            let worker_py = root.join("worker").join("hbrip_worker").join("worker.py");
            if worker_py.is_file() {
                let worker_dir = root.join("worker");
                if let Some(py) = discover_python(&[worker_dir, root.clone()]) {
                    return Some(WorkerLaunchConfig {
                        program: py,
                        args: vec![worker_py.to_string_lossy().into_owned()],
                        allowed_roots,
                        max_cache_entries: 8,
                        request_timeout: Duration::from_secs(120),
                    });
                }
            }
        }
        None
    }

    pub fn add_allowed_root(&self, root: PathBuf) {
        if let Ok(mut guard) = self.state.lock() {
            let added = if let Some(cfg) = guard.config.as_mut() {
                if !contains_root(&cfg.allowed_roots, &root) {
                    cfg.allowed_roots.push(root);
                    true
                } else {
                    false
                }
            } else {
                false
            };
            if added {
                guard.roots_version = guard.roots_version.wrapping_add(1);
            }
        }
    }

    pub fn set_allowed_roots(&self, roots: Vec<PathBuf>) {
        if let Ok(mut guard) = self.state.lock() {
            if let Some(cfg) = guard.config.as_mut() {
                cfg.allowed_roots = dedup_roots(roots);
                guard.roots_version = guard.roots_version.wrapping_add(1);
            }
        }
    }

    /// Add a root directory that the worker is explicitly permitted to write into.
    ///
    /// Once called (or after `set_writable_roots`), writes in `worker.py` are strictly
    /// restricted to configured writable roots (preventing accidental writes into read-only
    /// game directories).
    pub fn add_writable_root(&self, root: PathBuf) {
        if let Ok(mut guard) = self.state.lock() {
            let wr = guard.writable_roots.get_or_insert_with(Vec::new);
            if !contains_root(wr, &root) {
                wr.push(root);
                guard.roots_version = guard.roots_version.wrapping_add(1);
            }
        }
    }

    /// Replace the explicit list of writable roots for the worker.
    pub fn set_writable_roots(&self, roots: Vec<PathBuf>) {
        if let Ok(mut guard) = self.state.lock() {
            guard.writable_roots = Some(dedup_roots(roots));
            guard.roots_version = guard.roots_version.wrapping_add(1);
        }
    }

    pub fn is_configured(&self) -> bool {
        self.state
            .lock()
            .map(|g| g.config.is_some())
            .unwrap_or(false)
    }

    /// Alias for `component_status` (reports status WITHOUT spawning Python).
    pub fn status(&self) -> ComponentStatus {
        self.component_status()
    }

    /// Report component status WITHOUT spawning Python.
    pub fn component_status(&self) -> ComponentStatus {
        let cfg = self.state.lock().ok().and_then(|g| g.config.clone());
        match cfg {
            Some(c) => {
                let path = if c.args.is_empty() {
                    c.program.to_string_lossy().into_owned()
                } else {
                    format!("{} {}", c.program.display(), c.args.join(" "))
                };
                ComponentStatus {
                    name: "unitypy-worker".to_string(),
                    available: true,
                    version: Some(PROTOCOL_VERSION.to_string()),
                    path: Some(path),
                    license: Some("MIT (UnityPy + Python runtime)".to_string()),
                    note: Some("Lazy persistent worker (not spawned until needed)".to_string()),
                }
            }
            None => ComponentStatus {
                name: "unitypy-worker".to_string(),
                available: false,
                version: None,
                path: None,
                license: Some("MIT (UnityPy + Python runtime)".to_string()),
                note: Some(
                    "Install optional UnityPy worker component for Unity preview/export"
                        .to_string(),
                ),
            },
        }
    }

    fn spawn_worker(
        cfg: &WorkerLaunchConfig,
        writable_roots: Option<&[PathBuf]>,
        roots_version: u64,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> AssetResult<RunningWorker> {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(AssetError::cancelled(
                "task cancelled before starting worker",
            ));
        }

        let mut cmd = Command::new(&cfg.program);
        cmd.args(&cfg.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("PYTHONUNBUFFERED", "1")
            .env("PYTHONUTF8", "1")
            .env("PYTHONIOENCODING", "utf-8")
            .env("HBRIP_WORKER_CACHE_SIZE", cfg.max_cache_entries.to_string());

        let mut child = cmd.spawn().map_err(|e| {
            AssetError::component_missing(
                "unitypy-worker",
                format!(
                    "failed to start UnityPy worker ({}): {e}",
                    cfg.program.display()
                ),
            )
        })?;

        let stdin = match child.stdin.take() {
            Some(s) => s,
            None => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(AssetError::internal("worker stdin unavailable"));
            }
        };
        let stdout = match child.stdout.take() {
            Some(s) => s,
            None => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(AssetError::internal("worker stdout unavailable"));
            }
        };
        if let Some(stderr) = child.stderr.take() {
            thread::spawn(move || {
                let mut reader = BufReader::new(stderr);
                let mut buf = Vec::new();
                loop {
                    buf.clear();
                    match reader.read_until(b'\n', &mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            if std::env::var("HBRIP_WORKER_DEBUG").is_ok() {
                                let line = String::from_utf8_lossy(&buf);
                                eprint!("[unitypy-worker stderr] {line}");
                            }
                        }
                    }
                }
            });
        }

        let (stdout_tx, stdout_rx) = mpsc::channel::<StdoutLineMsg>();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) => {
                        let _ = stdout_tx.send(Ok(None));
                        break;
                    }
                    Ok(_) => {
                        if stdout_tx.send(Ok(Some(line))).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = stdout_tx.send(Err(e));
                        break;
                    }
                }
            }
        });

        let mut rw = RunningWorker {
            child,
            stdin,
            stdout_rx,
            hello: WorkerHelloInfo {
                worker_version: String::new(),
                protocol: PROTOCOL_VERSION.to_string(),
                python_version: None,
                unitypy_version: None,
                capabilities: Vec::new(),
            },
            synced_roots_version: 0,
        };

        let mut hello_params = serde_json::json!({
            "allowed_roots": paths_to_strings(&cfg.allowed_roots),
            "max_cache_entries": cfg.max_cache_entries,
        });
        if let Some(wr) = writable_roots {
            hello_params["writable_roots"] = serde_json::json!(paths_to_strings(wr));
        }

        let val = match Self::send_raw(
            &mut rw,
            "hello-0",
            None,
            "hello",
            hello_params,
            HELLO_TIMEOUT,
            cancel,
        ) {
            Ok(v) => v,
            Err(err) => {
                rw.terminate_and_reap();
                return Err(err.into_asset_error());
            }
        };

        let hello: WorkerHelloInfo = match serde_json::from_value(val) {
            Ok(h) => h,
            Err(e) => {
                rw.terminate_and_reap();
                return Err(AssetError::protocol_mismatch(format!(
                    "invalid worker hello: {e}"
                )));
            }
        };
        if hello.protocol != PROTOCOL_VERSION {
            rw.terminate_and_reap();
            return Err(AssetError::protocol_mismatch(format!(
                "worker protocol mismatch: got {}, expected {PROTOCOL_VERSION}",
                hello.protocol
            )));
        }
        if hello
            .unitypy_version
            .as_deref()
            .map(|s| s.trim().is_empty())
            .unwrap_or(true)
        {
            rw.terminate_and_reap();
            return Err(AssetError::component_missing(
                "unitypy-worker",
                "Python runtime found but UnityPy package is not installed",
            ));
        }

        rw.hello = hello;
        rw.synced_roots_version = roots_version;
        Ok(rw)
    }

    fn send_raw(
        rw: &mut RunningWorker,
        id: &str,
        task_id: Option<&str>,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> Result<Value, SendError> {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(SendError::Cancelled(AssetError::cancelled(
                "task cancelled",
            )));
        }

        let req = WorkerRequest {
            protocol: PROTOCOL_VERSION,
            id: id.to_string(),
            task_id,
            method,
            params,
        };
        let line = serde_json::to_string(&req).map_err(|e| {
            SendError::Application(AssetError::internal(format!(
                "serialize worker request: {e}"
            )))
        })?;
        rw.stdin
            .write_all(line.as_bytes())
            .and_then(|()| rw.stdin.write_all(b"\n"))
            .and_then(|()| rw.stdin.flush())
            .map_err(|e| SendError::IoCrash(AssetError::io(e.to_string())))?;

        let started = Instant::now();
        loop {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(SendError::Cancelled(AssetError::cancelled(
                    "task cancelled",
                )));
            }
            let elapsed = started.elapsed();
            if elapsed >= timeout {
                return Err(SendError::TimedOut(AssetError::io(
                    "UnityPy worker request timed out",
                )));
            }
            let wait_for = (timeout - elapsed).min(RECV_POLL_TICK);
            match rw.stdout_rx.recv_timeout(wait_for) {
                Ok(Ok(Some(resp_line))) => {
                    let trimmed = resp_line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let resp: WorkerResponse = serde_json::from_str(trimmed).map_err(|e| {
                        SendError::Protocol(AssetError::protocol_mismatch(format!(
                            "invalid worker response JSON: {e} (raw={trimmed})"
                        )))
                    })?;
                    if resp.protocol != PROTOCOL_VERSION {
                        return Err(SendError::Protocol(AssetError::protocol_mismatch(
                            format!(
                                "worker response protocol {}, expected {PROTOCOL_VERSION}",
                                resp.protocol
                            ),
                        )));
                    }
                    if resp.id.as_deref() != Some(id) {
                        return Err(SendError::Protocol(AssetError::protocol_mismatch(
                            format!(
                                "worker response id mismatch: got {:?}, expected {:?}",
                                resp.id, id
                            ),
                        )));
                    }
                    if resp.ok {
                        return Ok(resp.result.unwrap_or(Value::Null));
                    }
                    let err = resp.error.unwrap_or(WorkerErrPayload {
                        code: "internal".to_string(),
                        message: "unknown worker error".to_string(),
                    });
                    return Err(SendError::Application(AssetError::new(
                        parse_worker_code(&err.code),
                        err.message,
                    )));
                }
                Ok(Ok(None)) => {
                    return Err(SendError::IoCrash(AssetError::io(
                        "UnityPy worker closed stdout unexpectedly",
                    )));
                }
                Ok(Err(e)) => {
                    return Err(SendError::IoCrash(AssetError::io(format!(
                        "reading worker stdout failed: {e}"
                    ))));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    // Loop back to re-check cancellation and total timeout.
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(SendError::IoCrash(AssetError::io(
                        "UnityPy worker stdout reader disconnected",
                    )));
                }
            }
        }
    }

    fn snapshot_state(&self) -> AssetResult<(WorkerLaunchConfig, Option<Vec<PathBuf>>, u64)> {
        let guard = self
            .state
            .lock()
            .map_err(|_| AssetError::internal("worker config lock poisoned"))?;
        let cfg = guard.config.clone().ok_or_else(|| {
            AssetError::component_missing(
                "unitypy-worker",
                "UnityPy worker component is not installed or configured",
            )
        })?;
        Ok((cfg, guard.writable_roots.clone(), guard.roots_version))
    }

    /// Invoke a method on the persistent worker with automatic crash restart (1 retry),
    /// preemptive timeout, and preemptive cancellation.
    pub fn call(
        &self,
        method: &str,
        params: Value,
        task_id: Option<&str>,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> AssetResult<Value> {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(AssetError::cancelled("task cancelled before worker call"));
        }

        let mut guard = self
            .running
            .lock()
            .map_err(|_| AssetError::internal("worker lock poisoned"))?;

        for attempt in 0..2 {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(AssetError::cancelled("task cancelled"));
            }

            let (cfg, writable_roots, roots_version) = self.snapshot_state()?;

            // Check if existing worker already exited/crashed.
            if let Some(rw) = guard.as_mut() {
                if let Ok(Some(_)) = rw.child.try_wait() {
                    *guard = None;
                }
            }
            if guard.is_none() {
                *guard = Some(Self::spawn_worker(
                    &cfg,
                    writable_roots.as_deref(),
                    roots_version,
                    cancel,
                )?);
            }

            let rw = guard.as_mut().unwrap();
            if rw.synced_roots_version != roots_version {
                let mut sync_params = serde_json::json!({
                    "allowed_roots": paths_to_strings(&cfg.allowed_roots),
                });
                if let Some(wr) = &writable_roots {
                    sync_params["writable_roots"] = serde_json::json!(paths_to_strings(wr));
                }
                let sync_method = if rw.hello.capabilities.iter().any(|c| c == "set_roots") {
                    "set_roots"
                } else {
                    "allow_roots"
                };
                let sync_id = format!("roots-{}", self.next_id.fetch_add(1, Ordering::Relaxed));
                match Self::send_raw(
                    rw,
                    &sync_id,
                    None,
                    sync_method,
                    sync_params,
                    cfg.request_timeout,
                    cancel,
                ) {
                    Ok(_) => {
                        rw.synced_roots_version = roots_version;
                    }
                    Err(SendError::Cancelled(e))
                    | Err(SendError::TimedOut(e))
                    | Err(SendError::Protocol(e)) => {
                        rw.terminate_and_reap();
                        *guard = None;
                        return Err(e);
                    }
                    Err(SendError::IoCrash(e)) => {
                        rw.terminate_and_reap();
                        *guard = None;
                        if attempt == 0 && !cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                            continue;
                        }
                        return Err(e);
                    }
                    Err(SendError::Application(e)) => return Err(e),
                }
            }

            let req_id = format!("req-{}", self.next_id.fetch_add(1, Ordering::Relaxed));
            match Self::send_raw(
                rw,
                &req_id,
                task_id,
                method,
                params.clone(),
                cfg.request_timeout,
                cancel,
            ) {
                Ok(v) => return Ok(v),
                Err(SendError::Cancelled(e))
                | Err(SendError::TimedOut(e))
                | Err(SendError::Protocol(e)) => {
                    rw.terminate_and_reap();
                    *guard = None;
                    return Err(e);
                }
                Err(SendError::IoCrash(e)) => {
                    // Worker died unexpectedly -> kill/reap and restart cleanly once.
                    rw.terminate_and_reap();
                    *guard = None;
                    if attempt == 0 && !cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                        continue;
                    }
                    return Err(e);
                }
                Err(SendError::Application(e)) => return Err(e),
            }
        }
        Err(AssetError::internal("worker retry exhausted"))
    }

    pub fn shutdown(&self) {
        if let Ok(mut guard) = self.running.lock() {
            if let Some(mut rw) = guard.take() {
                let graceful = Self::send_raw(
                    &mut rw,
                    "bye",
                    None,
                    "shutdown",
                    Value::Null,
                    SHUTDOWN_TIMEOUT,
                    None,
                )
                .is_ok();
                if graceful {
                    let deadline = Instant::now() + SHUTDOWN_WAIT_GRACE;
                    let mut exited = false;
                    while Instant::now() < deadline {
                        match rw.child.try_wait() {
                            Ok(Some(_)) => {
                                exited = true;
                                break;
                            }
                            Ok(None) => thread::sleep(Duration::from_millis(10)),
                            Err(_) => break,
                        }
                    }
                    if !exited {
                        rw.terminate_and_reap();
                    }
                } else {
                    rw.terminate_and_reap();
                }
            }
        }
    }
}

impl Drop for UnityWorkerClient {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn parse_worker_code(code: &str) -> AssetErrorCode {
    match code {
        "not_found" => AssetErrorCode::NotFound,
        "unavailable" => AssetErrorCode::Unavailable,
        "index_incomplete" => AssetErrorCode::IndexIncomplete,
        "unsupported_format" => AssetErrorCode::UnsupportedFormat,
        "component_missing" => AssetErrorCode::ComponentMissing,
        "cancelled" => AssetErrorCode::Cancelled,
        "version_changed" => AssetErrorCode::VersionChanged,
        "protocol_mismatch" => AssetErrorCode::ProtocolMismatch,
        "invalid_argument" => AssetErrorCode::InvalidArgument,
        "conflict" => AssetErrorCode::Conflict,
        "integrity_error" => AssetErrorCode::IntegrityError,
        "io_error" => AssetErrorCode::IoError,
        _ => AssetErrorCode::Internal,
    }
}

fn paths_to_strings(paths: &[PathBuf]) -> Vec<String> {
    paths
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect()
}

fn strip_windows_verbatim(s: &str) -> String {
    if let Some(rest) = s
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| s.strip_prefix(r"\\?\unc\"))
    {
        format!(r"\\{rest}")
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        s.to_string()
    }
}

fn root_dedup_key(p: &Path) -> String {
    let resolved = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let raw = resolved.to_string_lossy();
    let cleaned = if cfg!(windows) {
        strip_windows_verbatim(&raw).replace('/', "\\")
    } else {
        raw.into_owned()
    };
    let trimmed = if cfg!(windows) {
        let t = cleaned.trim_end_matches('\\');
        if t.len() == 2 && t.ends_with(':') {
            format!("{t}\\")
        } else if t.is_empty() {
            cleaned
        } else {
            t.to_string()
        }
    } else {
        let t = cleaned.trim_end_matches('/');
        if t.is_empty() {
            "/".to_string()
        } else {
            t.to_string()
        }
    };
    if cfg!(windows) {
        trimmed.to_ascii_lowercase()
    } else {
        trimmed
    }
}

fn contains_root(list: &[PathBuf], candidate: &Path) -> bool {
    let cand_key = root_dedup_key(candidate);
    list.iter().any(|existing| root_dedup_key(existing) == cand_key)
}

fn dedup_roots(roots: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut out = Vec::with_capacity(roots.len());
    let mut seen = Vec::with_capacity(roots.len());
    for r in roots {
        let key = root_dedup_key(&r);
        if !seen.contains(&key) {
            seen.push(key);
            out.push(r);
        }
    }
    out
}

fn push_ancestors(out: &mut Vec<PathBuf>, start: &Path, max_depth: usize) {
    let resolved = std::fs::canonicalize(start)
        .map(|p| {
            if cfg!(windows) {
                PathBuf::from(strip_windows_verbatim(&p.to_string_lossy()))
            } else {
                p
            }
        })
        .unwrap_or_else(|_| start.to_path_buf());
    let mut cur = if resolved.is_file() {
        resolved.parent().map(Path::to_path_buf)
    } else {
        Some(resolved)
    };
    for _ in 0..max_depth {
        let Some(d) = cur else { break };
        out.push(d.clone());
        cur = d.parent().map(Path::to_path_buf);
    }
}

fn default_venv_search_roots() -> Vec<PathBuf> {
    let mut search = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        push_ancestors(&mut search, &exe, 6);
    }
    if let Ok(cwd) = std::env::current_dir() {
        push_ancestors(&mut search, &cwd, 4);
    }
    dedup_roots(search)
}

pub fn discover_python(roots: &[PathBuf]) -> Option<PathBuf> {
    if let Ok(py) = std::env::var("HBRIP_PYTHON") {
        let p = PathBuf::from(py.trim());
        if p.is_file() {
            return Some(p);
        }
    }

    let search_roots: Vec<PathBuf> = if roots.is_empty() {
        default_venv_search_roots()
    } else {
        roots.to_vec()
    };

    for root in &search_roots {
        let candidates = if cfg!(windows) {
            vec![
                root.join("worker").join(".venv").join("Scripts").join("python.exe"),
                root.join(".venv").join("Scripts").join("python.exe"),
                root.join("python").join("python.exe"),
            ]
        } else {
            vec![
                root.join("worker").join(".venv").join("bin").join("python"),
                root.join(".venv").join("bin").join("python"),
                root.join("python").join("bin").join("python3"),
            ]
        };
        for c in candidates {
            if c.is_file() {
                return Some(c);
            }
        }
    }
    if let Ok(path_env) = std::env::var("PATH") {
        let names = if cfg!(windows) {
            vec!["python.exe", "python3.exe"]
        } else {
            vec!["python3", "python"]
        };
        for dir in std::env::split_paths(&path_env) {
            for n in &names {
                let cand = dir.join(n);
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

    struct TempTestDir(PathBuf);

    impl TempTestDir {
        fn new(label: &str) -> Self {
            let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "hbr-unity-backend-test-{}-{}-{label}",
                std::process::id(),
                n
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create temp test dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempTestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn test_python() -> PathBuf {
        discover_python(&[]).expect("Python runtime must be available for unit tests")
    }

    fn write_mock_worker(dir: &Path, body: &str) -> PathBuf {
        let script = dir.join("mock_worker.py");
        fs::write(&script, body).expect("write mock worker");
        script
    }

    fn make_client(script: &Path, allowed_roots: Vec<PathBuf>, timeout: Duration) -> UnityWorkerClient {
        UnityWorkerClient::new(Some(WorkerLaunchConfig {
            program: test_python(),
            args: vec![script.to_string_lossy().into_owned()],
            allowed_roots,
            max_cache_entries: 4,
            request_timeout: timeout,
        }))
    }

    const MOCK_WORKER_SCRIPT: &str = r#"
import json
import os
import sys
import time

if hasattr(sys.stdin, "reconfigure"):
    sys.stdin.reconfigure(encoding="utf-8", errors="strict")
proto_fd = os.dup(1)
os.dup2(2, 1)
proto_out = os.fdopen(proto_fd, "w", encoding="utf-8", buffering=1, newline="\n")
sys.stdout = sys.stderr

state = {"allowed_roots": [], "writable_roots": None}

def send(obj):
    proto_out.write(json.dumps(obj, ensure_ascii=True, separators=(",", ":")) + "\n")
    proto_out.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    req_id = req.get("id")
    method = req.get("method")
    params = req.get("params") or {}
    if method == "hello":
        state["allowed_roots"] = params.get("allowed_roots", [])
        state["writable_roots"] = params.get("writable_roots")
        send({
            "protocol": "1.0",
            "id": req_id,
            "ok": True,
            "result": {
                "worker_version": "mock-0.1",
                "protocol": "1.0",
                "python_version": "3.11",
                "unitypy_version": "mock-1.25",
                "capabilities": ["echo", "sleep", "crash_once", "set_roots", "allow_roots"],
            },
        })
    elif method == "set_roots":
        state["allowed_roots"] = params.get("allowed_roots", [])
        state["writable_roots"] = params.get("writable_roots")
        send({
            "protocol": "1.0",
            "id": req_id,
            "ok": True,
            "result": {
                "allowed_roots_count": len(state["allowed_roots"]),
                "writable_roots_count": None if state["writable_roots"] is None else len(state["writable_roots"]),
            },
        })
    elif method == "echo":
        # Also emit noise to fd=1 (redirected to stderr) to prove fd isolation
        os.write(1, b"native-extension-noise\n")
        send({
            "protocol": "1.0",
            "id": req_id,
            "ok": True,
            "result": {
                "echo": params,
                "pid": os.getpid(),
                "allowed_roots": state["allowed_roots"],
                "writable_roots": state["writable_roots"],
            },
        })
    elif method == "sleep":
        time.sleep(float(params.get("seconds", 30.0)))
        send({"protocol": "1.0", "id": req_id, "ok": True, "result": {"slept": True}})
    elif method == "crash_once":
        marker = params["marker"]
        if not os.path.exists(marker):
            with open(marker, "w", encoding="utf-8") as fh:
                fh.write("crashed")
            os._exit(2)
        send({"protocol": "1.0", "id": req_id, "ok": True, "result": {"recovered": True, "pid": os.getpid()}})
    elif method == "bad_id":
        send({"protocol": "1.0", "id": "wrong-id-999", "ok": True, "result": {}})
    elif method == "ignore_shutdown":
        send({"protocol": "1.0", "id": req_id, "ok": True, "result": {"armed": True}})
        # Block forever on subsequent stdin (including shutdown)
        time.sleep(30.0)
    elif method == "shutdown":
        send({"protocol": "1.0", "id": req_id, "ok": True, "result": {"bye": True}})
        sys.exit(0)
    else:
        send({
            "protocol": "1.0",
            "id": req_id,
            "ok": False,
            "error": {"code": "invalid_argument", "message": f"unknown {method}"},
        })
"#;

    #[test]
    fn preemptive_cancellation_kills_sleeping_worker_fast() {
        let tmp = TempTestDir::new("cancel");
        let script = write_mock_worker(tmp.path(), MOCK_WORKER_SCRIPT);
        let client = make_client(&script, vec![tmp.path().to_path_buf()], Duration::from_secs(30));

        // Warm up worker so startup time isn't part of cancel latency.
        let warm = client
            .call("echo", serde_json::json!({"ok": 1}), None, None)
            .expect("warmup echo");
        let pid1 = warm["pid"].as_u64().expect("pid1");

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_trigger = Arc::clone(&cancel);
        let cancel_armed = Instant::now();
        let trigger_thread = thread::spawn(move || {
            thread::sleep(Duration::from_millis(120));
            cancel_trigger.store(true, Ordering::Relaxed);
        });

        let err = client
            .call(
                "sleep",
                serde_json::json!({"seconds": 30.0}),
                Some("t-cancel"),
                Some(&cancel),
            )
            .expect_err("sleeping call must be cancelled");
        let elapsed = cancel_armed.elapsed();
        trigger_thread.join().expect("join trigger");

        assert_eq!(err.code, AssetErrorCode::Cancelled);
        // Must preempt well under 500ms after cancel (total < 620ms, far less than 30s sleep).
        assert!(
            elapsed < Duration::from_millis(600),
            "cancellation took too long: {elapsed:?}"
        );

        // Worker should respawn cleanly with a new PID on next call.
        let after = client
            .call("echo", serde_json::json!({"ok": 2}), None, None)
            .expect("respawn after cancel");
        let pid2 = after["pid"].as_u64().expect("pid2");
        assert_ne!(pid1, pid2, "cancelled worker should have been killed and respawned");
    }

    #[test]
    fn preemptive_timeout_kills_hung_worker() {
        let tmp = TempTestDir::new("timeout");
        let script = write_mock_worker(tmp.path(), MOCK_WORKER_SCRIPT);
        let client = make_client(
            &script,
            vec![tmp.path().to_path_buf()],
            Duration::from_millis(300),
        );

        // Warm up worker
        client
            .call("echo", serde_json::json!({"init": true}), None, None)
            .expect("warmup");

        let started = Instant::now();
        let err = client
            .call("sleep", serde_json::json!({"seconds": 30.0}), None, None)
            .expect_err("hung call must time out");
        let elapsed = started.elapsed();

        assert_eq!(err.code, AssetErrorCode::IoError);
        assert!(
            err.message.to_ascii_lowercase().contains("timed out"),
            "unexpected timeout message: {}",
            err.message
        );
        assert!(
            elapsed < Duration::from_millis(1500),
            "timeout took too long (should not retry or block 30s): {elapsed:?}"
        );

        // Next call recovers cleanly on a freshly spawned worker.
        let ok = client
            .call("echo", serde_json::json!({"after_timeout": true}), None, None)
            .expect("recover after timeout");
        assert_eq!(ok["echo"]["after_timeout"], serde_json::json!(true));
    }

    #[test]
    fn crash_auto_restarts_once_and_recovers() {
        let tmp = TempTestDir::new("crash");
        let script = write_mock_worker(tmp.path(), MOCK_WORKER_SCRIPT);
        let client = make_client(&script, vec![tmp.path().to_path_buf()], Duration::from_secs(10));

        let marker = tmp.path().join("crashed.flag");
        let res = client
            .call(
                "crash_once",
                serde_json::json!({"marker": marker.to_string_lossy()}),
                None,
                None,
            )
            .expect("worker should auto-restart once after crash");
        assert_eq!(res["recovered"], serde_json::json!(true));
        assert!(marker.is_file());
    }

    #[test]
    fn cjk_utf8_round_trip_and_fd_isolation() {
        let tmp = TempTestDir::new("utf8");
        let script = write_mock_worker(tmp.path(), MOCK_WORKER_SCRIPT);
        let client = make_client(&script, vec![tmp.path().to_path_buf()], Duration::from_secs(10));

        let cjk_text = "ヘブンバーンズレッド_测试_日本語_茅森月歌/图标_①.png";
        let res = client
            .call(
                "echo",
                serde_json::json!({"text": cjk_text, "nested": ["漢字", "カナ", "中文"]}),
                None,
                None,
            )
            .expect("CJK UTF-8 round-trip must succeed");
        assert_eq!(res["echo"]["text"].as_str(), Some(cjk_text));
        assert_eq!(
            res["echo"]["nested"],
            serde_json::json!(["漢字", "カナ", "中文"])
        );
    }

    #[test]
    fn missing_unitypy_version_in_hello_returns_component_missing() {
        let tmp = TempTestDir::new("no-unitypy");
        let script = write_mock_worker(
            tmp.path(),
            r#"
import json, sys
for line in sys.stdin:
    req = json.loads(line)
    sys.stdout.write(json.dumps({
        "protocol": "1.0",
        "id": req["id"],
        "ok": True,
        "result": {
            "worker_version": "0.1.0",
            "protocol": "1.0",
            "python_version": "3.11",
            "unitypy_version": None,
            "capabilities": [],
        },
    }) + "\n")
    sys.stdout.flush()
"#,
        );
        let client = make_client(&script, vec![tmp.path().to_path_buf()], Duration::from_secs(10));
        let err = client
            .call("ping", Value::Null, None, None)
            .expect_err("missing UnityPy must fail with ComponentMissing");
        assert_eq!(err.code, AssetErrorCode::ComponentMissing);
        assert!(err.message.contains("UnityPy"));
    }

    #[test]
    fn response_id_mismatch_is_rejected_and_resets_worker() {
        let tmp = TempTestDir::new("bad-id");
        let script = write_mock_worker(tmp.path(), MOCK_WORKER_SCRIPT);
        let client = make_client(&script, vec![tmp.path().to_path_buf()], Duration::from_secs(10));

        let err = client
            .call("bad_id", Value::Null, None, None)
            .expect_err("mismatched response id must fail");
        assert_eq!(err.code, AssetErrorCode::ProtocolMismatch);
        assert!(err.message.contains("id mismatch"));

        // Subsequent call spawns a clean worker.
        let ok = client
            .call("echo", serde_json::json!({"clean": true}), None, None)
            .expect("clean worker after protocol error");
        assert_eq!(ok["echo"]["clean"], serde_json::json!(true));
    }

    #[test]
    fn roots_dedup_and_writable_roots_sync() {
        let tmp = TempTestDir::new("roots");
        let script = write_mock_worker(tmp.path(), MOCK_WORKER_SCRIPT);
        let read_dir = tmp.path().join("read_dir");
        let write_dir = tmp.path().join("write_dir");
        fs::create_dir_all(&read_dir).unwrap();
        fs::create_dir_all(&write_dir).unwrap();

        let client = make_client(&script, vec![read_dir.clone()], Duration::from_secs(10));
        // Duplicate additions should be deduplicated.
        client.add_allowed_root(read_dir.clone());
        client.add_allowed_root(PathBuf::from(format!("{}/", read_dir.display())));

        let r1 = client
            .call("echo", Value::Null, None, None)
            .expect("initial echo");
        assert_eq!(r1["allowed_roots"].as_array().unwrap().len(), 1);
        assert!(r1["writable_roots"].is_null());

        // Adding writable root syncs via `set_roots` on next call.
        client.add_writable_root(write_dir.clone());
        client.add_writable_root(write_dir.clone());
        let r2 = client
            .call("echo", Value::Null, None, None)
            .expect("echo after add_writable_root");
        assert_eq!(r2["writable_roots"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn shutdown_on_hung_worker_completes_promptly() {
        let tmp = TempTestDir::new("shutdown-hang");
        let script = write_mock_worker(tmp.path(), MOCK_WORKER_SCRIPT);
        let client = make_client(&script, vec![tmp.path().to_path_buf()], Duration::from_secs(10));

        // Put worker into a state where it will ignore shutdown and sleep 30s.
        client
            .call("ignore_shutdown", Value::Null, None, None)
            .expect("arm ignore_shutdown");

        let started = Instant::now();
        client.shutdown();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(1500),
            "shutdown hung on unresponsive worker: {elapsed:?}"
        );
    }

    #[test]
    fn startup_hello_cancellation_kills_hanging_worker_cleanly() {
        let tmp = TempTestDir::new("hello-cancel");
        let script = write_mock_worker(
            tmp.path(),
            r#"
import time
time.sleep(30.0)
"#,
        );
        let client = make_client(&script, vec![tmp.path().to_path_buf()], Duration::from_secs(30));

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_trigger = Arc::clone(&cancel);
        let started = Instant::now();
        let trigger = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            cancel_trigger.store(true, Ordering::Relaxed);
        });

        let err = client
            .call("ping", Value::Null, None, Some(&cancel))
            .expect_err("hanging startup hello must be cancelled");
        let elapsed = started.elapsed();
        trigger.join().expect("join trigger");

        assert_eq!(err.code, AssetErrorCode::Cancelled);
        assert!(
            elapsed < Duration::from_millis(700),
            "startup cancellation took too long: {elapsed:?}"
        );
    }
}
