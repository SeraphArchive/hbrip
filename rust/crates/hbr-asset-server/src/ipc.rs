//! Shared local daemon IPC transport (03 §5):
//! * Windows: local Named Pipe (`hbrip-asset-server-<user>`) with
//!   `PIPE_REJECT_REMOTE_CLIENTS` so only local processes can connect.
//! * Unix/macOS: User-scoped Unix Domain Socket (`hbrip-asset-server.sock`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use hbr_asset_core::AssetCore;
use hbr_asset_types::{AssetError, AssetResult};
use serde_json::Value;

use crate::{read_rpc_frame, serve_stream, write_rpc_frame, FramingMode, JsonRpcResponse};

pub fn default_ipc_endpoint() -> String {
    let user = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "user".to_string());
    let clean: String = user
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    let tag = if clean.is_empty() { "user" } else { &clean };

    #[cfg(windows)]
    {
        const PIPE_PREFIX: &str = concat!("\\", "\\", ".", "\\", "pipe", "\\");
        format!("{PIPE_PREFIX}hbrip-asset-server-{tag}")
    }
    #[cfg(not(windows))]
    {
        if let Ok(rt) = std::env::var("XDG_RUNTIME_DIR") {
            return format!("{}/hbrip-asset-server-{tag}.sock", rt.trim_end_matches('/'));
        }
        let mut p = std::env::temp_dir();
        p.push(format!("hbrip-asset-server-{tag}.sock"));
        p.to_string_lossy().into_owned()
    }
}

#[cfg(windows)]
pub fn serve_ipc(core: Arc<AssetCore>, endpoint: &str) -> AssetResult<()> {
    use std::fs::File;
    use std::os::windows::io::{FromRawHandle, RawHandle};
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_PIPE_CONNECTED, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
        PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
    };

    let pipe_w: Vec<u16> = endpoint.encode_utf16().chain(std::iter::once(0)).collect();
    let stop = Arc::new(AtomicBool::new(false));

    while !stop.load(Ordering::Relaxed) {
        let handle = unsafe {
            CreateNamedPipeW(
                pipe_w.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                64 * 1024,
                64 * 1024,
                0,
                std::ptr::null(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(AssetError::io(format!(
                "CreateNamedPipeW('{endpoint}') failed with error {}",
                unsafe { GetLastError() }
            )));
        }

        let connected = unsafe { ConnectNamedPipe(handle, std::ptr::null_mut()) };
        if connected == 0 {
            let err = unsafe { GetLastError() };
            if err != ERROR_PIPE_CONNECTED {
                let _ = unsafe { File::from_raw_handle(handle as RawHandle) };
                continue;
            }
        }

        let file = unsafe { File::from_raw_handle(handle as RawHandle) };
        let reader = file.try_clone()?;
        let writer = file;
        let core_clone = Arc::clone(&core);
        let stop_clone = Arc::clone(&stop);

        // Handle each client on its own thread so multiple clients (Dencho + Theia + CLI)
        // can query the shared daemon concurrently.
        std::thread::spawn(move || {
            let _ = serve_stream(core_clone, reader, writer, false, Some(stop_clone));
        });
    }
    Ok(())
}

#[cfg(windows)]
pub fn call_ipc(endpoint: &str, method: &str, params: Value) -> AssetResult<JsonRpcResponse> {
    use std::fs::OpenOptions;
    use std::io::BufReader;

    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(endpoint)
        .map_err(|e| AssetError::io(format!("failed to connect to pipe '{endpoint}': {e}")))?;

    let req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
    });
    write_rpc_frame(&mut file, &req, FramingMode::Ndjson)?;
    let mut reader = BufReader::new(file);
    let Some((body, _)) = read_rpc_frame(&mut reader)? else {
        return Err(AssetError::io("pipe closed before response"));
    };
    serde_json::from_str(&body)
        .map_err(|e| AssetError::protocol_mismatch(format!("invalid RPC response: {e}")))
}

#[cfg(not(windows))]
pub fn serve_ipc(core: Arc<AssetCore>, endpoint: &str) -> AssetResult<()> {
    use std::os::unix::net::UnixListener;
    use std::path::Path;

    let path = Path::new(endpoint);
    if path.exists() {
        let _ = std::fs::remove_file(path);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let listener = UnixListener::bind(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }

    let stop = Arc::new(AtomicBool::new(false));
    for stream in listener.incoming() {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let Ok(s) = stream else { continue };
        let reader = s.try_clone()?;
        let core_clone = Arc::clone(&core);
        let stop_clone = Arc::clone(&stop);
        std::thread::spawn(move || {
            let _ = serve_stream(core_clone, reader, s, false, Some(stop_clone));
        });
    }
    let _ = std::fs::remove_file(path);
    Ok(())
}

#[cfg(not(windows))]
pub fn call_ipc(endpoint: &str, method: &str, params: Value) -> AssetResult<JsonRpcResponse> {
    use std::io::BufReader;
    use std::os::unix::net::UnixStream;

    let mut stream = UnixStream::connect(endpoint)
        .map_err(|e| AssetError::io(format!("failed to connect to socket '{endpoint}': {e}")))?;
    let req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
    });
    write_rpc_frame(&mut stream, &req, FramingMode::Ndjson)?;
    let mut reader = BufReader::new(stream);
    let Some((body, _)) = read_rpc_frame(&mut reader)? else {
        return Err(AssetError::io("socket closed before response"));
    };
    serde_json::from_str(&body)
        .map_err(|e| AssetError::protocol_mismatch(format!("invalid RPC response: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbr_asset_core::AssetCoreConfig;
    use hbr_asset_types::StoragePaths;
    use std::time::Duration;

    #[test]
    fn ipc_roundtrip_hello() {
        let dir = std::env::temp_dir().join(format!("hbr_ipc_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg = AssetCoreConfig {
            storage: StoragePaths::from_root(&dir),
            worker_config: None,
            ..Default::default()
        };
        let core = AssetCore::new(cfg).unwrap();

        let endpoint = if cfg!(windows) {
            const PIPE_PREFIX: &str = concat!("\\", "\\", ".", "\\", "pipe", "\\");
            format!("{PIPE_PREFIX}hbrip-test-pipe-{}", std::process::id())
        } else {
            dir.join("test.sock").to_string_lossy().into_owned()
        };

        let ep_srv = endpoint.clone();
        let core_srv = Arc::clone(&core);
        std::thread::spawn(move || {
            let _ = serve_ipc(core_srv, &ep_srv);
        });

        // Wait briefly for server bind/listen
        let mut resp = None;
        for _ in 0..30 {
            if let Ok(r) = call_ipc(&endpoint, "system/hello", Value::Null) {
                resp = Some(r);
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let r = resp.expect("IPC server should respond to system/hello");
        assert!(r.error.is_none());
        assert_eq!(r.result.unwrap()["protocol_version"], "1.0");
        let _ = call_ipc(&endpoint, "system/shutdown", Value::Null);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
