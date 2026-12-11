//! Shared local daemon IPC transport (03 §5):
//! * Windows: local Named Pipe (`hbrip-asset-server-<user>`) with
//!   `PIPE_REJECT_REMOTE_CLIENTS`, explicit current-user SID DACL,
//!   `FILE_FLAG_FIRST_PIPE_INSTANCE` on initial bind, and `FILE_FLAG_OVERLAPPED`
//!   so `system/shutdown` unblocks promptly and `jobs/event` pushes never deadlock reads.
//! * Unix/macOS: User-private `0o700` directory + `0o600` Unix Domain Socket.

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
            return format!(
                "{}/hbrip-ipc-{tag}/asset-server.sock",
                rt.trim_end_matches('/')
            );
        }
        let mut p = std::env::temp_dir();
        p.push(format!("hbrip-ipc-{tag}"));
        p.push("asset-server.sock");
        p.to_string_lossy().into_owned()
    }
}

#[cfg(windows)]
mod win_pipe {
    use std::io::{self, Read, Write};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use hbr_asset_types::{AssetError, AssetResult};
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, LocalFree, ERROR_BROKEN_PIPE, ERROR_IO_PENDING,
        ERROR_PIPE_CONNECTED, HANDLE, HLOCAL, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{
        GetTokenInformation, TokenUser, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY,
        TOKEN_USER,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        ReadFile, WriteFile, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED,
        PIPE_ACCESS_DUPLEX,
    };
    use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
        PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, GetCurrentProcess, OpenProcessToken, ResetEvent, WaitForSingleObject,
    };

    pub struct OwnedSecurityDescriptor {
        sd: PSECURITY_DESCRIPTOR,
    }

    impl OwnedSecurityDescriptor {
        /// Build a fail-closed DACL granting Generic All strictly to the current user SID + SYSTEM.
        pub fn current_user_only() -> AssetResult<Self> {
            let sddl = match current_user_sid_string() {
                Some(sid) => format!("D:P(A;;GA;;;{sid})(A;;GA;;;SY)"),
                None => "D:P(A;;GA;;;OW)(A;;GA;;;SY)".to_string(),
            };
            let sddl_w: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
            let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
            let ok = unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl_w.as_ptr(),
                    SDDL_REVISION_1,
                    &mut sd,
                    std::ptr::null_mut(),
                )
            };
            if ok != 0 && !sd.is_null() {
                Ok(Self { sd })
            } else {
                Err(AssetError::io(format!(
                    "failed to construct Windows Named Pipe current-user DACL (err={})",
                    unsafe { GetLastError() }
                )))
            }
        }

        pub fn as_security_attributes(&self) -> SECURITY_ATTRIBUTES {
            SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: self.sd,
                bInheritHandle: 0,
            }
        }
    }

    impl Drop for OwnedSecurityDescriptor {
        fn drop(&mut self) {
            if !self.sd.is_null() {
                unsafe {
                    LocalFree(self.sd as HLOCAL);
                }
            }
        }
    }

    fn current_user_sid_string() -> Option<String> {
        unsafe {
            let mut token: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return None;
            }
            struct TokenGuard(HANDLE);
            impl Drop for TokenGuard {
                fn drop(&mut self) {
                    unsafe {
                        CloseHandle(self.0);
                    }
                }
            }
            let _tg = TokenGuard(token);

            let mut needed: u32 = 0;
            GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
            let min_size = std::mem::size_of::<TOKEN_USER>();
            if (needed as usize) < min_size || needed > 64 * 1024 {
                return None;
            }
            // Use usize-aligned backing storage so casting to `*const TOKEN_USER` is always aligned
            let word_size = std::mem::size_of::<usize>();
            let words = (needed as usize).div_ceil(word_size);
            let mut buf = vec![0usize; words];
            let byte_cap = (words * word_size) as u32;
            if GetTokenInformation(
                token,
                TokenUser,
                buf.as_mut_ptr().cast(),
                byte_cap,
                &mut needed,
            ) == 0
                || (needed as usize) < min_size
            {
                return None;
            }
            let tu = &*(buf.as_ptr().cast::<TOKEN_USER>());
            let mut sid_w: *mut u16 = std::ptr::null_mut();
            if ConvertSidToStringSidW(tu.User.Sid, &mut sid_w) == 0 || sid_w.is_null() {
                return None;
            }
            let mut len = 0usize;
            while *sid_w.add(len) != 0 {
                len += 1;
            }
            let s = String::from_utf16_lossy(std::slice::from_raw_parts(sid_w, len));
            LocalFree(sid_w as HLOCAL);
            if s.starts_with("S-") {
                Some(s)
            } else {
                None
            }
        }
    }

    pub struct PipeHandle(pub HANDLE);
    unsafe impl Send for PipeHandle {}
    unsafe impl Sync for PipeHandle {}

    impl Drop for PipeHandle {
        fn drop(&mut self) {
            // Do NOT call DisconnectNamedPipe before CloseHandle: handles are never reused,
            // and CloseHandle allows connected clients to finish draining buffered final responses
            // (such as `system/shutdown`) before seeing EOF/ERROR_BROKEN_PIPE.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    pub struct OverlappedPipeReader {
        handle: Arc<PipeHandle>,
        event: HANDLE,
        stop: Arc<AtomicBool>,
    }
    unsafe impl Send for OverlappedPipeReader {}

    impl OverlappedPipeReader {
        pub fn new(handle: Arc<PipeHandle>, stop: Arc<AtomicBool>) -> io::Result<Self> {
            let ev = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
            if ev.is_null() {
                return Err(io::Error::last_os_error());
            }
            Ok(Self {
                handle,
                event: ev,
                stop,
            })
        }
    }

    impl Drop for OverlappedPipeReader {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.event);
            }
        }
    }

    impl Read for OverlappedPipeReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            unsafe {
                ResetEvent(self.event);
            }
            let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
            ov.hEvent = self.event;
            let mut read: u32 = 0;
            let to_read = buf.len().min(u32::MAX as usize) as u32;
            let ok = unsafe {
                ReadFile(
                    self.handle.0,
                    buf.as_mut_ptr(),
                    to_read,
                    std::ptr::null_mut(),
                    &mut ov,
                )
            };
            if ok != 0 {
                let done = unsafe { GetOverlappedResult(self.handle.0, &ov, &mut read, 1) };
                return if done != 0 {
                    Ok(read as usize)
                } else {
                    let e2 = unsafe { GetLastError() };
                    if e2 == ERROR_BROKEN_PIPE {
                        Ok(0)
                    } else {
                        Err(io::Error::from_raw_os_error(e2 as i32))
                    }
                };
            }
            let err = unsafe { GetLastError() };
            if err == ERROR_BROKEN_PIPE {
                return Ok(0);
            }
            if err != ERROR_IO_PENDING {
                return Err(io::Error::from_raw_os_error(err as i32));
            }
            loop {
                let wait = unsafe { WaitForSingleObject(self.event, 100) };
                if wait == WAIT_OBJECT_0 {
                    // Use bWait=1 so kernel completion is strictly finalized before returning & popping `ov`/`buf`
                    let done =
                        unsafe { GetOverlappedResult(self.handle.0, &ov, &mut read, 1) };
                    if done != 0 {
                        return Ok(read as usize);
                    }
                    let e2 = unsafe { GetLastError() };
                    if e2 == ERROR_BROKEN_PIPE {
                        return Ok(0);
                    }
                    return Err(io::Error::from_raw_os_error(e2 as i32));
                }
                if wait == WAIT_TIMEOUT {
                    if self.stop.load(Ordering::Relaxed) {
                        unsafe {
                            CancelIoEx(self.handle.0, &ov);
                            let _ = GetOverlappedResult(self.handle.0, &ov, &mut read, 1);
                        }
                        return Ok(0);
                    }
                    continue;
                }
                unsafe {
                    CancelIoEx(self.handle.0, &ov);
                    let _ = GetOverlappedResult(self.handle.0, &ov, &mut read, 1);
                }
                return Err(io::Error::last_os_error());
            }
        }
    }

    pub struct OverlappedPipeWriter {
        handle: Arc<PipeHandle>,
        event: HANDLE,
        stop: Arc<AtomicBool>,
    }
    unsafe impl Send for OverlappedPipeWriter {}

    impl OverlappedPipeWriter {
        pub fn new(handle: Arc<PipeHandle>, stop: Arc<AtomicBool>) -> io::Result<Self> {
            let ev = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
            if ev.is_null() {
                return Err(io::Error::last_os_error());
            }
            Ok(Self {
                handle,
                event: ev,
                stop,
            })
        }
    }

    impl Drop for OverlappedPipeWriter {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.event);
            }
        }
    }

    impl Write for OverlappedPipeWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            unsafe {
                ResetEvent(self.event);
            }
            let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
            ov.hEvent = self.event;
            let mut written: u32 = 0;
            let to_write = buf.len().min(u32::MAX as usize) as u32;
            let ok = unsafe {
                WriteFile(
                    self.handle.0,
                    buf.as_ptr(),
                    to_write,
                    std::ptr::null_mut(),
                    &mut ov,
                )
            };
            if ok != 0 {
                let done = unsafe { GetOverlappedResult(self.handle.0, &ov, &mut written, 1) };
                return if done != 0 {
                    Ok(written as usize)
                } else {
                    Err(io::Error::last_os_error())
                };
            }
            let err = unsafe { GetLastError() };
            if err != ERROR_IO_PENDING {
                return Err(io::Error::from_raw_os_error(err as i32));
            }
            // Bounded wait (5s) + stop-flag check so a stalled `jobs/subscribe` client never blocks
            // `JobManager::emit` or `system/shutdown` indefinitely.
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let wait = unsafe { WaitForSingleObject(self.event, 100) };
                if wait == WAIT_OBJECT_0 {
                    let done =
                        unsafe { GetOverlappedResult(self.handle.0, &ov, &mut written, 1) };
                    return if done != 0 {
                        Ok(written as usize)
                    } else {
                        Err(io::Error::last_os_error())
                    };
                }
                if wait == WAIT_TIMEOUT {
                    if self.stop.load(Ordering::Relaxed) || Instant::now() >= deadline {
                        unsafe {
                            CancelIoEx(self.handle.0, &ov);
                            let _ = GetOverlappedResult(self.handle.0, &ov, &mut written, 1);
                        }
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "named pipe write timed out or server stopped",
                        ));
                    }
                    continue;
                }
                unsafe {
                    CancelIoEx(self.handle.0, &ov);
                    let _ = GetOverlappedResult(self.handle.0, &ov, &mut written, 1);
                }
                return Err(io::Error::last_os_error());
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    pub fn create_pipe_instance(
        pipe_w: &[u16],
        first_instance: bool,
        sd: &OwnedSecurityDescriptor,
    ) -> Result<HANDLE, u32> {
        let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
        if first_instance {
            open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
        }
        let sa = sd.as_security_attributes();
        let handle = unsafe {
            CreateNamedPipeW(
                pipe_w.as_ptr(),
                open_mode,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                64 * 1024,
                64 * 1024,
                0,
                &sa as *const SECURITY_ATTRIBUTES,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            Err(unsafe { GetLastError() })
        } else {
            Ok(handle)
        }
    }

    pub enum AcceptResult {
        Connected,
        Stopped,
        Failed,
    }

    pub fn wait_for_client(handle: HANDLE, stop: &AtomicBool) -> AcceptResult {
        let ev = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if ev.is_null() {
            return AcceptResult::Failed;
        }
        struct EvGuard(HANDLE);
        impl Drop for EvGuard {
            fn drop(&mut self) {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
        let _eg = EvGuard(ev);

        let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
        ov.hEvent = ev;
        let ok = unsafe { ConnectNamedPipe(handle, &mut ov) };
        if ok != 0 {
            return AcceptResult::Connected;
        }
        let err = unsafe { GetLastError() };
        if err == ERROR_PIPE_CONNECTED {
            return AcceptResult::Connected;
        }
        if err != ERROR_IO_PENDING {
            return AcceptResult::Failed;
        }
        loop {
            let wait = unsafe { WaitForSingleObject(ev, 100) };
            if wait == WAIT_OBJECT_0 {
                let mut dummy: u32 = 0;
                let done = unsafe { GetOverlappedResult(handle, &ov, &mut dummy, 1) };
                return if done != 0 {
                    AcceptResult::Connected
                } else {
                    AcceptResult::Failed
                };
            }
            if wait == WAIT_TIMEOUT {
                if stop.load(Ordering::Relaxed) {
                    let mut dummy: u32 = 0;
                    unsafe {
                        CancelIoEx(handle, &ov);
                        let _ = GetOverlappedResult(handle, &ov, &mut dummy, 1);
                    }
                    return AcceptResult::Stopped;
                }
                continue;
            }
            let mut dummy: u32 = 0;
            unsafe {
                CancelIoEx(handle, &ov);
                let _ = GetOverlappedResult(handle, &ov, &mut dummy, 1);
            }
            return AcceptResult::Failed;
        }
    }
}

#[cfg(windows)]
pub fn serve_ipc(core: Arc<AssetCore>, endpoint: &str) -> AssetResult<()> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use win_pipe::{
        create_pipe_instance, wait_for_client, AcceptResult, OverlappedPipeReader,
        OverlappedPipeWriter, OwnedSecurityDescriptor, PipeHandle,
    };

    let pipe_w: Vec<u16> = endpoint.encode_utf16().chain(std::iter::once(0)).collect();
    let sd = OwnedSecurityDescriptor::current_user_only()?;
    let stop = Arc::new(AtomicBool::new(false));
    let mut first_instance = true;

    while !stop.load(Ordering::Relaxed) {
        let handle = match create_pipe_instance(&pipe_w, first_instance, &sd) {
            Ok(h) => h,
            Err(code) => {
                return Err(AssetError::io(format!(
                    "CreateNamedPipeW('{endpoint}') failed with error {code}"
                )));
            }
        };
        first_instance = false;

        match wait_for_client(handle, &stop) {
            AcceptResult::Connected => {}
            AcceptResult::Stopped => {
                unsafe {
                    CloseHandle(handle);
                }
                break;
            }
            AcceptResult::Failed => {
                unsafe {
                    CloseHandle(handle);
                }
                continue;
            }
        }

        let shared = Arc::new(PipeHandle(handle));
        let Ok(reader) = OverlappedPipeReader::new(Arc::clone(&shared), Arc::clone(&stop)) else {
            continue;
        };
        let Ok(writer) = OverlappedPipeWriter::new(shared, Arc::clone(&stop)) else {
            continue;
        };
        let core_clone = Arc::clone(&core);
        let stop_clone = Arc::clone(&stop);

        // Handle each client on its own thread so multiple clients (Dencho + Theia + CLI)
        // can query the shared daemon concurrently and subscribe to jobs/event without deadlock.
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
    use std::time::{Duration, Instant};

    const ERROR_PIPE_BUSY: i32 = 231;
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut file = loop {
        match OpenOptions::new().read(true).write(true).open(endpoint) {
            Ok(f) => break f,
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(e) => {
                return Err(AssetError::io(format!(
                    "failed to connect to pipe '{endpoint}': {e}"
                )));
            }
        }
    };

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
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::Path;
    use std::time::Duration;

    let path = Path::new(endpoint);
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            let existed = parent.exists();
            if !existed {
                std::fs::create_dir_all(parent)?;
            }
            // Only tighten permissions on directories we created or private `hbrip-*` dirs
            // (never chmod arbitrary user directories such as `$HOME`).
            let is_hbrip_dir = parent
                .file_name()
                .and_then(|n| n.to_str())
                .map(|s| s.starts_with("hbrip-"))
                .unwrap_or(false);
            if !existed || is_hbrip_dir {
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }
    }
    if path.exists() {
        // Refuse to steal a live daemon's socket; only remove stale dead socket files.
        if UnixStream::connect(path).is_ok() {
            return Err(AssetError::io(format!(
                "IPC socket '{endpoint}' is already active in another process"
            )));
        }
        let _ = std::fs::remove_file(path);
    }
    let listener = UnixListener::bind(path)?;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    listener.set_nonblocking(true)?;

    let stop = Arc::new(AtomicBool::new(false));
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((s, _)) => {
                let _ = s.set_nonblocking(false);
                let reader = s.try_clone()?;
                let core_clone = Arc::clone(&core);
                let stop_clone = Arc::clone(&stop);
                std::thread::spawn(move || {
                    let _ = serve_stream(core_clone, reader, s, false, Some(stop_clone));
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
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
    fn ipc_roundtrip_hello_and_clean_shutdown() {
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
            dir.join("priv").join("test.sock").to_string_lossy().into_owned()
        };

        let ep_srv = endpoint.clone();
        let core_srv = Arc::clone(&core);
        let srv_thread = std::thread::spawn(move || serve_ipc(core_srv, &ep_srv));

        // Wait briefly for server bind/listen
        let mut resp = None;
        for _ in 0..40 {
            if let Ok(r) = call_ipc(&endpoint, "system/hello", Value::Null) {
                resp = Some(r);
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let r = resp.expect("IPC server should respond to system/hello");
        assert!(r.error.is_none());
        assert_eq!(r.result.unwrap()["protocol_version"], "1.0");

        // Verify jobs/subscribe works over IPC
        let sub = call_ipc(&endpoint, "jobs/subscribe", Value::Null).unwrap();
        assert!(sub.error.is_none());
        assert_eq!(sub.result.unwrap()["subscribed"], true);

        // Verify system/shutdown exits the IPC accept loop cleanly without hanging
        let sd = call_ipc(&endpoint, "system/shutdown", Value::Null).unwrap();
        assert!(sd.error.is_none());
        assert_eq!(sd.result.unwrap()["shutting_down"], true);

        let srv_res = srv_thread.join().expect("serve_ipc thread must exit cleanly");
        assert!(srv_res.is_ok(), "serve_ipc returned error: {srv_res:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
