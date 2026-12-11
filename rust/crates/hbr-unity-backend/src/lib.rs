//! Persistent Python UnityPy Worker supervisor & versioned NDJSON client (03 §3).
//!
//! Guarantees:
//! * Never spawns Python until an actual Unity-decoding operation is invoked.
//! * Enforces protocol version (`1.0`), path allowlist, bounded LRU cache,
//!   stderr isolation, crash auto-restart, and cooperative/kill cancellation.
//! * Reports `AssetErrorCode::ComponentMissing` cleanly when no Python/Worker
//!   runtime is installed so L0/Catalog/Index commands continue working.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use hbr_asset_types::{AssetError, AssetErrorCode, AssetResult, ComponentStatus, PROTOCOL_VERSION};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone)]
pub struct WorkerLaunchConfig {
    /// Executable to run (either a standalone worker binary or a Python interpreter).
    pub program: PathBuf,
    /// Leading arguments (e.g. `["path/to/worker.py"]` when using Python).
    pub args: Vec<String>,
    /// Allowed filesystem roots the worker may read/write.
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
    #[allow(dead_code)]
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

struct RunningWorker {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    hello: WorkerHelloInfo,
    synced_roots_count: usize,
}

/// Thread-safe, lazily started, auto-restarting persistent UnityPy worker client.
pub struct UnityWorkerClient {
    config: Mutex<Option<WorkerLaunchConfig>>,
    running: Mutex<Option<RunningWorker>>,
    next_id: AtomicU64,
}

impl UnityWorkerClient {
    pub fn new(config: Option<WorkerLaunchConfig>) -> Self {
        Self {
            config: Mutex::new(config),
            running: Mutex::new(None),
            next_id: AtomicU64::new(1),
        }
    }

    /// Discover a worker installation without starting Python.
    pub fn discover(components_dir: &Path, extra_roots: &[PathBuf]) -> Option<WorkerLaunchConfig> {
        let mut allowed_roots = Vec::new();
        for r in extra_roots {
            allowed_roots.push(r.clone());
        }

        // 1. Explicit env override
        if let Ok(exe) = std::env::var("HBRIP_UNITY_WORKER") {
            let p = PathBuf::from(exe.trim());
            if p.is_file() {
                if p.extension().and_then(|e| e.to_str()) == Some("py") {
                    if let Some(py) = discover_python(extra_roots) {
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
            if let Some(py) = discover_python(&[comp_dir.clone()]) {
                return Some(WorkerLaunchConfig {
                    program: py,
                    args: vec![comp_script.to_string_lossy().into_owned()],
                    allowed_roots,
                    max_cache_entries: 8,
                    request_timeout: Duration::from_secs(120),
                });
            }
        }

        // 3. Development / source tree layout (`backends/unitypy/worker.py`)
        let mut search = Vec::new();
        if let Ok(exe) = std::env::current_exe() {
            let mut cur = exe.parent().map(Path::to_path_buf);
            for _ in 0..6 {
                if let Some(d) = cur {
                    search.push(d.clone());
                    cur = d.parent().map(Path::to_path_buf);
                }
            }
        }
        if let Ok(cwd) = std::env::current_dir() {
            search.push(cwd.clone());
            if let Some(p) = cwd.parent() {
                search.push(p.to_path_buf());
            }
        }
        for root in &search {
            let worker_py = root.join("backends").join("unitypy").join("worker.py");
            if worker_py.is_file() {
                if let Some(py) = discover_python(&[root.clone()]) {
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
        if let Ok(mut guard) = self.config.lock() {
            if let Some(cfg) = guard.as_mut() {
                if !cfg.allowed_roots.contains(&root) {
                    cfg.allowed_roots.push(root);
                }
            }
        }
    }

    pub fn is_configured(&self) -> bool {
        self.config.lock().map(|g| g.is_some()).unwrap_or(false)
    }

    /// Report component status WITHOUT spawning Python.
    pub fn component_status(&self) -> ComponentStatus {
        let cfg = self.config.lock().ok().and_then(|g| g.clone());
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
                note: Some("Install optional UnityPy worker component for Unity preview/export".to_string()),
            },
        }
    }

    fn spawn_worker(cfg: &WorkerLaunchConfig) -> AssetResult<RunningWorker> {
        let mut cmd = Command::new(&cfg.program);
        cmd.args(&cfg.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("PYTHONUNBUFFERED", "1")
            .env("HBRIP_WORKER_CACHE_SIZE", cfg.max_cache_entries.to_string());

        let mut child = cmd.spawn().map_err(|e| {
            AssetError::component_missing(
                "unitypy-worker",
                format!("failed to start UnityPy worker ({}): {e}", cfg.program.display()),
            )
        })?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| AssetError::internal("worker stdin unavailable"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| AssetError::internal("worker stdout unavailable"))?;
        if let Some(stderr) = child.stderr.take() {
            thread::spawn(move || {
                let reader = BufReader::new(stderr);
                for line in reader.lines().map_while(Result::ok) {
                    if std::env::var("HBRIP_WORKER_DEBUG").is_ok() {
                        eprintln!("[unitypy-worker stderr] {line}");
                    }
                }
            });
        }

        let mut rw = RunningWorker {
            child,
            stdin,
            stdout: BufReader::new(stdout),
            hello: WorkerHelloInfo {
                worker_version: String::new(),
                protocol: PROTOCOL_VERSION.to_string(),
                python_version: None,
                unitypy_version: None,
                capabilities: Vec::new(),
            },
            synced_roots_count: 0,
        };

        let roots: Vec<String> = cfg
            .allowed_roots
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let val = Self::send_raw(
            &mut rw,
            "hello-0",
            None,
            "hello",
            serde_json::json!({
                "allowed_roots": roots,
                "max_cache_entries": cfg.max_cache_entries,
            }),
        )?;
        let hello: WorkerHelloInfo = serde_json::from_value(val)
            .map_err(|e| AssetError::protocol_mismatch(format!("invalid worker hello: {e}")))?;
        if hello.protocol != PROTOCOL_VERSION {
            let _ = rw.child.kill();
            return Err(AssetError::protocol_mismatch(format!(
                "worker protocol mismatch: got {}, expected {PROTOCOL_VERSION}",
                hello.protocol
            )));
        }
        rw.hello = hello;
        rw.synced_roots_count = cfg.allowed_roots.len();
        Ok(rw)
    }

    fn send_raw(
        rw: &mut RunningWorker,
        id: &str,
        task_id: Option<&str>,
        method: &str,
        params: Value,
    ) -> AssetResult<Value> {
        let req = WorkerRequest {
            protocol: PROTOCOL_VERSION,
            id: id.to_string(),
            task_id,
            method,
            params,
        };
        let line = serde_json::to_string(&req)
            .map_err(|e| AssetError::internal(format!("serialize worker request: {e}")))?;
        rw.stdin.write_all(line.as_bytes())?;
        rw.stdin.write_all(b"\n")?;
        rw.stdin.flush()?;

        let mut resp_line = String::new();
        let n = rw.stdout.read_line(&mut resp_line)?;
        if n == 0 {
            return Err(AssetError::io("UnityPy worker closed stdout unexpectedly"));
        }
        let resp: WorkerResponse = serde_json::from_str(resp_line.trim()).map_err(|e| {
            AssetError::protocol_mismatch(format!(
                "invalid worker response JSON: {e} (raw={})",
                resp_line.trim()
            ))
        })?;
        if resp.protocol != PROTOCOL_VERSION {
            return Err(AssetError::protocol_mismatch(format!(
                "worker response protocol {}, expected {PROTOCOL_VERSION}",
                resp.protocol
            )));
        }
        if resp.ok {
            Ok(resp.result.unwrap_or(Value::Null))
        } else {
            let err = resp.error.unwrap_or(WorkerErrPayload {
                code: "internal".to_string(),
                message: "unknown worker error".to_string(),
            });
            Err(AssetError::new(parse_worker_code(&err.code), err.message))
        }
    }

    /// Invoke a method on the persistent worker with automatic crash restart (1 retry)
    /// and cancellation check.
    pub fn call(
        &self,
        method: &str,
        params: Value,
        task_id: Option<&str>,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> AssetResult<Value> {
        if let Some(c) = cancel {
            if c.load(Ordering::Relaxed) {
                return Err(AssetError::cancelled("task cancelled before worker call"));
            }
        }
        let cfg = self
            .config
            .lock()
            .map_err(|_| AssetError::internal("worker config lock poisoned"))?
            .clone()
            .ok_or_else(|| {
                AssetError::component_missing(
                    "unitypy-worker",
                    "UnityPy worker component is not installed or configured",
                )
            })?;

        let mut guard = self
            .running
            .lock()
            .map_err(|_| AssetError::internal("worker lock poisoned"))?;

        for attempt in 0..2 {
            // Check if existing worker crashed
            if let Some(rw) = guard.as_mut() {
                if let Ok(Some(_)) = rw.child.try_wait() {
                    *guard = None;
                }
            }
            if guard.is_none() {
                *guard = Some(Self::spawn_worker(&cfg)?);
            }
            let rw = guard.as_mut().unwrap();
            if rw.synced_roots_count < cfg.allowed_roots.len() {
                let new_roots: Vec<String> = cfg.allowed_roots[rw.synced_roots_count..]
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect();
                let sync_id = format!("roots-{}", self.next_id.fetch_add(1, Ordering::Relaxed));
                match Self::send_raw(
                    rw,
                    &sync_id,
                    None,
                    "allow_roots",
                    serde_json::json!({ "allowed_roots": new_roots }),
                ) {
                    Ok(_) => {
                        rw.synced_roots_count = cfg.allowed_roots.len();
                    }
                    Err(e) if e.code == AssetErrorCode::IoError && attempt == 0 => {
                        let _ = rw.child.kill();
                        let _ = rw.child.wait();
                        *guard = None;
                        continue;
                    }
                    Err(e) => return Err(e),
                }
            }
            let req_id = format!("req-{}", self.next_id.fetch_add(1, Ordering::Relaxed));
            let started = Instant::now();
            let res = Self::send_raw(rw, &req_id, task_id, method, params.clone());

            if let Some(c) = cancel {
                if c.load(Ordering::Relaxed) {
                    let _ = rw.child.kill();
                    let _ = rw.child.wait();
                    *guard = None;
                    return Err(AssetError::cancelled("task cancelled"));
                }
            }
            if started.elapsed() > cfg.request_timeout {
                let _ = rw.child.kill();
                let _ = rw.child.wait();
                *guard = None;
                return Err(AssetError::cancelled("worker request timed out"));
            }

            match res {
                Ok(v) => return Ok(v),
                Err(e) if e.code == AssetErrorCode::IoError && attempt == 0 => {
                    // Worker died unexpectedly -> restart cleanly once
                    let _ = rw.child.kill();
                    let _ = rw.child.wait();
                    *guard = None;
                    continue;
                }
                Err(e) => return Err(e),
            }
        }
        Err(AssetError::internal("worker retry exhausted"))
    }

    pub fn shutdown(&self) {
        if let Ok(mut guard) = self.running.lock() {
            if let Some(mut rw) = guard.take() {
                let _ = Self::send_raw(&mut rw, "bye", None, "shutdown", Value::Null);
                let _ = rw.child.kill();
                let _ = rw.child.wait();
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
        _ => AssetErrorCode::Internal,
    }
}

pub fn discover_python(roots: &[PathBuf]) -> Option<PathBuf> {
    if let Ok(py) = std::env::var("HBRIP_PYTHON") {
        let p = PathBuf::from(py.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    for root in roots {
        let candidates = if cfg!(windows) {
            vec![
                root.join(".venv").join("Scripts").join("python.exe"),
                root.join("python").join("python.exe"),
            ]
        } else {
            vec![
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
