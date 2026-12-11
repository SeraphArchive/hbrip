//! JSON-RPC 2.0 server over stdio and OS-native local IPC (Windows Named Pipe /
//! Unix Domain Socket) sharing `hbr-asset-core` (03 §5).
//!
//! Supported methods:
//! * `system/hello`, `system/shutdown`
//! * `installation/discover`, `catalog/open`
//! * `assets/search`, `assets/metadata`, `assets/preview`, `assets/export`
//! * `masterdata/query`
//! * `index/status`, `index/build`
//! * `versions/list`, `versions/diff`
//! * `jobs/get`, `jobs/cancel`, `jobs/list`
//! * `cdn/fetch`

pub mod ipc;

use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use hbr_asset_core::{
    AssetCore, AssetJob, AssetRepository, CdnFetchBundlesRequest, IndexBuildRequest,
    MasterdataQueryRequest, OpenCatalogRequest,
};
use hbr_asset_types::{
    AssetError, AssetErrorCode, AssetQuery, AssetRef, AssetResult, ExportRequest, JobId,
    PreviewRequest,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug, Clone, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    #[serde(default)]
    pub id: Option<Value>,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcError {
    pub code: i32,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

impl JsonRpcResponse {
    pub fn ok(id: Option<Value>, result: Value) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn from_asset_err(id: Option<Value>, err: AssetError) -> Self {
        let data = json!({
            "code": err.code.as_str(),
            "missing": err.missing,
            "hint": err.hint,
        });
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            result: None,
            error: Some(JsonRpcError {
                code: err.code.rpc_code(),
                message: err.message,
                data: Some(data),
            }),
        }
    }

    pub fn method_not_found(id: Option<Value>, method: &str) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            result: None,
            error: Some(JsonRpcError {
                code: -32601,
                message: format!("method not found: {method}"),
                data: Some(json!({ "code": "method_not_found" })),
            }),
        }
    }

    pub fn parse_error(msg: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id: None,
            result: None,
            error: Some(JsonRpcError {
                code: -32700,
                message: msg.into(),
                data: Some(json!({ "code": "parse_error" })),
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FramingMode {
    Ndjson,
    ContentLength,
}

fn decode_params<T: for<'de> Deserialize<'de>>(params: Value) -> AssetResult<T> {
    let val = if params.is_null() {
        json!({})
    } else {
        params
    };
    serde_json::from_value(val)
        .map_err(|e| AssetError::invalid_argument(format!("invalid params: {e}")))
}

/// Dispatch one JSON-RPC 2.0 request against `AssetCore`.
/// Returns `(response, should_shutdown)`.
pub fn dispatch_request(core: &Arc<AssetCore>, req: JsonRpcRequest) -> (JsonRpcResponse, bool) {
    if req.jsonrpc != "2.0" {
        return (
            JsonRpcResponse::from_asset_err(
                req.id,
                AssetError::protocol_mismatch(format!(
                    "expected jsonrpc '2.0', got '{}'",
                    req.jsonrpc
                )),
            ),
            false,
        );
    }

    let id = req.id.clone();
    let mut shutdown = false;

    let res: AssetResult<Value> = match req.method.as_str() {
        "system/hello" => Ok(serde_json::to_value(core.system_hello()).unwrap()),
        "system/shutdown" => {
            shutdown = true;
            Ok(json!({ "shutting_down": true }))
        }
        "installation/discover" => {
            #[derive(Deserialize, Default)]
            struct P {
                #[serde(default)]
                hints: Vec<String>,
            }
            decode_params::<P>(req.params).map(|p| {
                let hints: Vec<PathBuf> = p.hints.into_iter().map(PathBuf::from).collect();
                serde_json::to_value(core.discover_installations(&hints)).unwrap()
            })
        }
        "catalog/open" => decode_params::<OpenCatalogRequest>(req.params)
            .and_then(|p| core.open_catalog(&p))
            .map(|r| serde_json::to_value(r).unwrap()),
        "assets/search" => decode_params::<AssetQuery>(req.params)
            .and_then(|q| core.query(q))
            .map(|p| serde_json::to_value(p).unwrap()),
        "assets/metadata" => {
            // Accept either `{ "asset": { ... } }` or flattened AssetRef
            let aref_res: AssetResult<AssetRef> = if req.params.get("asset").is_some() {
                decode_params::<AssetRef>(req.params.get("asset").cloned().unwrap_or(Value::Null))
            } else {
                decode_params::<AssetRef>(req.params)
            };
            aref_res
                .and_then(|a| core.metadata(a))
                .map(|m| serde_json::to_value(m).unwrap())
        }
        "assets/preview" => {
            let sync_flag = req
                .params
                .get("sync")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            decode_params::<PreviewRequest>(req.params).and_then(|p| {
                if sync_flag {
                    core.preview_sync(&p, None, None)
                        .map(|r| serde_json::to_value(r).unwrap())
                } else {
                    core.enqueue(AssetJob::Preview(p))
                        .map(|jid| json!({ "job_id": jid.0 }))
                }
            })
        }
        "assets/export" => decode_params::<ExportRequest>(req.params)
            .and_then(|p| core.enqueue(AssetJob::Export(p)))
            .map(|jid| json!({ "job_id": jid.0 })),
        "masterdata/query" => decode_params::<MasterdataQueryRequest>(req.params)
            .and_then(|p| core.masterdata_query(&p)),
        "index/status" => core
            .index_status()
            .map(|s| serde_json::to_value(s).unwrap()),
        "index/build" => decode_params::<IndexBuildRequest>(req.params)
            .and_then(|p| core.enqueue(AssetJob::IndexBuild(p)))
            .map(|jid| json!({ "job_id": jid.0 })),
        "versions/list" => core
            .versions_list()
            .map(|v| serde_json::to_value(v).unwrap()),
        "versions/diff" => {
            #[derive(Deserialize)]
            struct P {
                from_version: i64,
                to_version: i64,
                #[serde(default = "default_sample_limit")]
                sample_limit: usize,
            }
            fn default_sample_limit() -> usize {
                100
            }
            decode_params::<P>(req.params)
                .and_then(|p| core.versions_diff(p.from_version, p.to_version, p.sample_limit))
                .map(|d| serde_json::to_value(d).unwrap())
        }
        "jobs/get" => {
            #[derive(Deserialize)]
            struct P {
                job_id: String,
            }
            decode_params::<P>(req.params)
                .and_then(|p| core.job_get(&JobId(p.job_id)))
                .map(|j| serde_json::to_value(j).unwrap())
        }
        "jobs/cancel" => {
            #[derive(Deserialize)]
            struct P {
                job_id: String,
            }
            decode_params::<P>(req.params)
                .and_then(|p| core.job_cancel(&JobId(p.job_id)))
                .map(|j| serde_json::to_value(j).unwrap())
        }
        "jobs/list" => Ok(serde_json::to_value(core.job_list()).unwrap()),
        "cdn/fetch" => decode_params::<CdnFetchBundlesRequest>(req.params)
            .and_then(|p| core.enqueue(AssetJob::CdnFetch(p)))
            .map(|jid| json!({ "job_id": jid.0 })),
        other => return (JsonRpcResponse::method_not_found(id, other), false),
    };

    let resp = match res {
        Ok(val) => JsonRpcResponse::ok(id, val),
        Err(err) => JsonRpcResponse::from_asset_err(id, err),
    };
    (resp, shutdown)
}

pub fn read_rpc_frame<R: BufRead>(reader: &mut R) -> io::Result<Option<(String, FramingMode)>> {
    let mut first = String::new();
    loop {
        first.clear();
        let n = reader.read_line(&mut first)?;
        if n == 0 {
            return Ok(None);
        }
        if first.trim().is_empty() {
            continue;
        }
        break;
    }

    let trimmed = first.trim();
    if trimmed.starts_with('{') {
        return Ok(Some((trimmed.to_string(), FramingMode::Ndjson)));
    }

    // Content-Length header framing (LSP / Theia JSON-RPC standard)
    let mut content_length: Option<usize> = parse_content_length(trimmed);
    let mut hdr = String::new();
    loop {
        hdr.clear();
        let n = reader.read_line(&mut hdr)?;
        if n == 0 {
            return Ok(None);
        }
        let h = hdr.trim();
        if h.is_empty() {
            break;
        }
        if content_length.is_none() {
            content_length = parse_content_length(h);
        }
    }
    let Some(len) = content_length else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "missing Content-Length header",
        ));
    };
    if len > 64 * 1024 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "RPC frame exceeds 64 MiB limit",
        ));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    let body = String::from_utf8(buf)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    Ok(Some((body, FramingMode::ContentLength)))
}

fn parse_content_length(line: &str) -> Option<usize> {
    let (k, v) = line.split_once(':')?;
    if k.trim().eq_ignore_ascii_case("content-length") {
        v.trim().parse::<usize>().ok()
    } else {
        None
    }
}

pub fn write_rpc_frame<W: Write>(
    writer: &mut W,
    payload: &impl Serialize,
    mode: FramingMode,
) -> io::Result<()> {
    let body = serde_json::to_string(payload)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    match mode {
        FramingMode::Ndjson => {
            writer.write_all(body.as_bytes())?;
            writer.write_all(b"\n")?;
        }
        FramingMode::ContentLength => {
            write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
            writer.write_all(body.as_bytes())?;
        }
    }
    writer.flush()
}

/// Serve JSON-RPC 2.0 over any reader/writer pair (used by both stdio and IPC).
pub fn serve_stream<R: Read, W: Write + Send + 'static>(
    core: Arc<AssetCore>,
    reader: R,
    writer: W,
    emit_job_events: bool,
    stop_flag: Option<Arc<AtomicBool>>,
) -> AssetResult<()> {
    let mut buf_reader = BufReader::new(reader);
    let shared_writer = Arc::new(Mutex::new(writer));
    let framing_hint = Arc::new(Mutex::new(FramingMode::Ndjson));

    if emit_job_events {
        let w_clone = Arc::clone(&shared_writer);
        let f_clone = Arc::clone(&framing_hint);
        core.set_job_event_sink(Arc::new(move |rec| {
            let notif = json!({
                "jsonrpc": "2.0",
                "method": "jobs/event",
                "params": rec,
            });
            let mode = *f_clone.lock().unwrap();
            if let Ok(mut w) = w_clone.lock() {
                let _ = write_rpc_frame(&mut *w, &notif, mode);
            }
        }));
    }

    loop {
        if let Some(flag) = &stop_flag {
            if flag.load(Ordering::Relaxed) {
                break;
            }
        }
        let frame = match read_rpc_frame(&mut buf_reader) {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => {
                let resp = JsonRpcResponse::parse_error(e.to_string());
                let mode = *framing_hint.lock().unwrap();
                if let Ok(mut w) = shared_writer.lock() {
                    let _ = write_rpc_frame(&mut *w, &resp, mode);
                }
                break;
            }
        };

        let (body, mode) = frame;
        *framing_hint.lock().unwrap() = mode;

        let req: JsonRpcRequest = match serde_json::from_str(&body) {
            Ok(r) => r,
            Err(e) => {
                let resp = JsonRpcResponse::parse_error(format!("invalid JSON-RPC request: {e}"));
                if let Ok(mut w) = shared_writer.lock() {
                    let _ = write_rpc_frame(&mut *w, &resp, mode);
                }
                continue;
            }
        };

        let is_notification = req.id.is_none();
        let (resp, shutdown) = dispatch_request(&core, req);
        if !is_notification {
            if let Ok(mut w) = shared_writer.lock() {
                write_rpc_frame(&mut *w, &resp, mode)?;
            }
        }
        if shutdown {
            if let Some(flag) = &stop_flag {
                flag.store(true, Ordering::Relaxed);
            }
            break;
        }
    }

    let _ = AssetErrorCode::NotFound;
    Ok(())
}

/// Serve JSON-RPC 2.0 over process stdin/stdout (primary local child-process transport).
pub fn serve_stdio(core: Arc<AssetCore>) -> AssetResult<()> {
    serve_stream(core, io::stdin(), io::stdout(), true, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbr_asset_core::AssetCoreConfig;
    use hbr_asset_types::StoragePaths;

    #[test]
    fn stdio_ndjson_and_content_length_dispatch_hello() {
        let dir = std::env::temp_dir().join(format!("hbr_rpc_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg = AssetCoreConfig {
            storage: StoragePaths::from_root(&dir),
            worker_config: None,
            ..Default::default()
        };
        let core = AssetCore::new(cfg).unwrap();

        let req = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(json!(1)),
            method: "system/hello".to_string(),
            params: Value::Null,
        };
        let (resp, shutdown) = dispatch_request(&core, req);
        assert!(!shutdown);
        assert!(resp.error.is_none());
        let r = resp.result.unwrap();
        assert_eq!(r["protocol_version"], "1.0");
        assert_eq!(r["cdn_enabled_by_default"], false);

        // Content-Length framing roundtrip
        let body = r#"{"jsonrpc":"2.0","id":"cl-1","method":"system/hello"}"#;
        let framed = format!("Content-Length: {}\r\n\r\n{}", body.len(), body);
        let mut cursor = io::Cursor::new(framed.into_bytes());
        let (parsed, mode) = read_rpc_frame(&mut cursor).unwrap().unwrap();
        assert_eq!(mode, FramingMode::ContentLength);
        assert_eq!(parsed, body);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
