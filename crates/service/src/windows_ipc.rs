//! Asynchronous Overlapped Windows Named Pipe IPC server pool and process-bound
//! Authenticode verification cache (`#1019`).
//!
//! Mirrors the concurrency guarantees of macOS `UnixListener` (`#662`):
//! - Pre-creates [`WINDOWS_PIPE_LISTENERS`] concurrent Overlapped server pipe
//!   instances (claiming the initial instance with `FILE_FLAG_FIRST_PIPE_INSTANCE`)
//!   and replenishes each slot immediately upon connection before dispatching,
//!   so bursts of concurrent RPCs never hit `ERROR_PIPE_BUSY (231)` and the
//!   kernel pipe object never drops to zero instances.
//! - Bounds active short-lived connections via [`MAX_INFLIGHT_CONNECTIONS`]
//!   (releasing the permit once a `Watch` registers in `watch::HUB`).
//! - Offloads client identity and Authenticode verification off the accept path
//!   onto blocking workers, caching verified `(pid, creation_time, image, size,
//!   mtime)` entries briefly so steady-state 1 s polling does not repeatedly
//!   hash `ppvpn.exe` through `WinVerifyTrust`.
//! - Enforces explicit async timeouts on every frame read and write without
//!   calling synchronous `FlushFileBuffers`.

use std::collections::HashMap;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{anyhow, Context, Result};
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::NamedPipeServer;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::{
    admit, allow_unsigned_windows_client, core_running, handle, signed_error, signed_ok,
    verify_authenticode, windows_process_user, Admission, Caller, PipeHandle, CORE,
    MAX_FRAME_BYTES, MAX_INFLIGHT_CONNECTIONS, REQUEST_IO_TIMEOUT, STOPPING,
};
use crate::protocol::{
    Command, InstallUpdatePayload, Request, Response, SessionRef, IPC_PIPE_NAME,
};

/// Concurrent pre-created `LISTENING` named-pipe server instances maintained
/// at all times so simultaneous client RPC bursts never hit `ERROR_PIPE_BUSY`.
pub(crate) const WINDOWS_PIPE_LISTENERS: usize = 16;

/// Longest a single write to a `Watch` connection may stall before dropping a
/// frozen/unresponsive watcher.
const WATCH_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// Grace window after writing a response for the client to read the buffered
/// frame and close its handle before the server tears down its end.
const CLIENT_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// How long a verified `(pid, creation_time, image, len, modified)` entry may
/// bypass redundant full-file `WinVerifyTrust` disk scans.
const CLIENT_CACHE_TTL: Duration = Duration::from_secs(60);
const CLIENT_CACHE_MAX_ENTRIES: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct VerifiedClientKey {
    pid: u32,
    creation_time: u64,
    image: PathBuf,
    file_len: u64,
    modified: Option<SystemTime>,
}

#[derive(Clone)]
struct CachedCaller {
    caller: Caller,
    verified_at: Instant,
}

static VERIFIED_CLIENTS: Lazy<Mutex<HashMap<VerifiedClientKey, CachedCaller>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

static SERVICE_PARENT_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Wraps [`NamedPipeServer`] so dropping after a timeout cancels pending
/// overlapped I/O via `CancelIoEx` before closing the handle.
struct OwnedServerPipe(NamedPipeServer);

impl Drop for OwnedServerPipe {
    fn drop(&mut self) {
        unsafe {
            winapi::um::ioapiset::CancelIoEx(
                self.0.as_raw_handle() as winapi::shared::ntdef::HANDLE,
                std::ptr::null_mut(),
            );
        }
    }
}

fn pipe_handle_to_async_server(pipe: PipeHandle) -> std::result::Result<OwnedServerPipe, u32> {
    let raw = pipe.into_raw();
    // SAFETY: `raw` is a fresh `CreateNamedPipeW` handle opened with
    // `FILE_FLAG_OVERLAPPED` and owned exclusively here.
    match unsafe { NamedPipeServer::from_raw_handle(raw as _) } {
        Ok(server) => Ok(OwnedServerPipe(server)),
        Err(error) => {
            let code = error.raw_os_error().unwrap_or(1) as u32;
            Err(code)
        }
    }
}

fn create_overlapped_server(
    pipe_name: &str,
    first_instance: bool,
) -> std::result::Result<OwnedServerPipe, u32> {
    let handle = super::create_overlapped_pipe_instance(pipe_name, first_instance)?;
    pipe_handle_to_async_server(handle)
}

async fn acquire_first_overlapped_server(pipe_name: &str) -> OwnedServerPipe {
    loop {
        match create_overlapped_server(pipe_name, true) {
            Ok(server) => return server,
            Err(err) => {
                log::error!(
                    "CreateNamedPipeW (first overlapped instance) on {pipe_name} failed \
                     (win32 error {err}); refusing to share an existing pipe instance, retrying in 200ms"
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }
}

async fn acquire_relay_overlapped_server(pipe_name: &str) -> OwnedServerPipe {
    loop {
        match create_overlapped_server(pipe_name, false) {
            Ok(server) => return server,
            Err(err) => {
                log::error!(
                    "CreateNamedPipeW (relay overlapped instance) on {pipe_name} failed \
                     (win32 error {err}); retrying in 50ms"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

pub async fn run_ipc_server() -> Result<()> {
    let validator: Arc<
        dyn Fn(winapi::shared::ntdef::HANDLE) -> Result<Caller> + Send + Sync + 'static,
    > = Arc::new(validate_windows_client_cached);
    run_pipe_server_with(IPC_PIPE_NAME, WINDOWS_PIPE_LISTENERS, validator, None).await
}

pub(crate) async fn run_pipe_server_with(
    pipe_name: &str,
    listener_count: usize,
    validator: Arc<dyn Fn(winapi::shared::ntdef::HANDLE) -> Result<Caller> + Send + Sync + 'static>,
    mut shutdown: Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<()> {
    let count = listener_count.max(1);
    let first = acquire_first_overlapped_server(pipe_name).await;
    let mut initial = Vec::with_capacity(count);
    initial.push(first);
    for _ in 1..count {
        initial.push(acquire_relay_overlapped_server(pipe_name).await);
    }
    log::info!(
        "IPC server listening on {pipe_name} ({count} overlapped pipe instances, max {MAX_INFLIGHT_CONNECTIONS} inflight)"
    );

    let inflight = Arc::new(Semaphore::new(MAX_INFLIGHT_CONNECTIONS));
    let mut tasks = Vec::with_capacity(count);
    for server in initial {
        let name = pipe_name.to_string();
        let sem = inflight.clone();
        let val = validator.clone();
        let stop = shutdown.clone();
        tasks.push(tokio::spawn(async move {
            accept_slot_loop(name, server, sem, val, stop).await;
        }));
    }

    if let Some(stop) = &mut shutdown {
        while !*stop.borrow() {
            if stop.changed().await.is_err() {
                break;
            }
        }
        for task in tasks {
            task.abort();
        }
    } else {
        for task in tasks {
            let _ = task.await;
        }
    }
    Ok(())
}

async fn accept_slot_loop(
    pipe_name: String,
    mut server: OwnedServerPipe,
    inflight: Arc<Semaphore>,
    validator: Arc<dyn Fn(winapi::shared::ntdef::HANDLE) -> Result<Caller> + Send + Sync + 'static>,
    mut shutdown: Option<tokio::sync::watch::Receiver<bool>>,
) {
    loop {
        let connect_result = if let Some(stop) = &mut shutdown {
            if *stop.borrow() {
                return;
            }
            tokio::select! {
                res = server.0.connect() => res,
                _ = stop.changed() => return,
            }
        } else {
            server.0.connect().await
        };

        // Replenish this listener slot immediately while `server` is still open
        // so the kernel pipe object never drops to zero instances and concurrent
        // clients always find a free listening instance.
        let replacement = acquire_relay_overlapped_server(&pipe_name).await;
        let connected = std::mem::replace(&mut server, replacement);

        if let Err(error) = connect_result {
            log::error!("ConnectNamedPipe on {pipe_name} failed: {error}");
            drop(connected);
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        }

        let Ok(permit) = inflight.clone().try_acquire_owned() else {
            log::warn!("reject named-pipe client: IPC_TOO_MANY_CONNECTIONS");
            drop(connected);
            continue;
        };

        let val = validator.clone();
        tokio::spawn(async move {
            serve_windows_connection(connected, permit, val).await;
        });
    }
}

async fn serve_windows_connection(
    pipe: OwnedServerPipe,
    permit: OwnedSemaphorePermit,
    validator: Arc<dyn Fn(winapi::shared::ntdef::HANDLE) -> Result<Caller> + Send + Sync + 'static>,
) {
    // Move `pipe` into `spawn_blocking` so its handle is guaranteed live for
    // the entire duration of `validator`.
    let validated = tokio::task::spawn_blocking(move || {
        let raw = pipe.0.as_raw_handle() as winapi::shared::ntdef::HANDLE;
        let result = validator(raw);
        (pipe, result)
    })
    .await;

    let (mut pipe, caller) = match validated {
        Ok((pipe, Ok(caller))) => (pipe, caller),
        Ok((_pipe, Err(error))) => {
            log::error!("reject named-pipe client: {error}");
            return;
        }
        Err(error) => {
            log::error!("named-pipe client validation task failed: {error}");
            return;
        }
    };

    let req = match tokio::time::timeout(REQUEST_IO_TIMEOUT, read_async_request(&mut pipe.0)).await
    {
        Ok(Ok(req)) => req,
        Ok(Err(error)) => {
            log::error!(
                "IPC request from pid {} failed (protocol): {error:#}",
                caller.pid
            );
            return;
        }
        Err(_) => {
            log::warn!(
                "IPC request from pid {} timed out reading request frame",
                caller.pid
            );
            return;
        }
    };

    match req.command {
        Command::Watch => {
            if let Err(error) = serve_windows_watch(&mut pipe, req, &caller, permit).await {
                log::error!(
                    "IPC watch from pid {} failed (protocol): {error:#}",
                    caller.pid
                );
            }
        }
        Command::InstallUpdate => {
            if let Err(error) = serve_windows_install_update(&mut pipe, req, &caller).await {
                log::error!(
                    "IPC InstallUpdate from pid {} failed: {error:#}",
                    caller.pid
                );
            }
        }
        _ => {
            let pid = caller.pid;
            let caller_clone = caller.clone();
            let handled = tokio::task::spawn_blocking(move || handle(req, &caller_clone)).await;
            let resp = match handled {
                Ok(Ok(resp)) => resp,
                Ok(Err(error)) => {
                    log::error!("IPC request from pid {pid} failed: {error:#}");
                    return;
                }
                Err(error) => {
                    log::error!("IPC worker for pid {pid} panicked: {error}");
                    return;
                }
            };
            if write_timed_frame(&mut pipe.0, &resp, REQUEST_IO_TIMEOUT)
                .await
                .is_ok()
            {
                drain_until_client_closes(&mut pipe.0).await;
            }
        }
    }
}

async fn read_async_request(stream: &mut NamedPipeServer) -> Result<Request> {
    let mut len_buf = [0u8; 4];
    stream
        .read_exact(&mut len_buf)
        .await
        .context("read request length")?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_FRAME_BYTES {
        anyhow::bail!("request too large: {len}");
    }
    let mut buf = vec![0u8; len];
    stream
        .read_exact(&mut buf)
        .await
        .with_context(|| format!("read request body ({len} bytes)"))?;
    serde_json::from_slice(&buf).context("parse request")
}

async fn write_async_frame(stream: &mut NamedPipeServer, response: &Response) -> Result<()> {
    let body = serde_json::to_vec(response)?;
    stream
        .write_all(&(body.len() as u32).to_be_bytes())
        .await
        .context("write response length")?;
    stream
        .write_all(&body)
        .await
        .context("write response body")?;
    Ok(())
}

async fn write_timed_frame(
    stream: &mut NamedPipeServer,
    response: &Response,
    timeout: Duration,
) -> Result<()> {
    tokio::time::timeout(timeout, write_async_frame(stream, response))
        .await
        .map_err(|_| anyhow!("write response timed out after {timeout:?}"))?
}

/// Keeps the server end of the pipe alive briefly until the client consumes
/// the response bytes and closes its handle (`Ok(0)` / `BrokenPipe`), avoiding
/// unread-buffer discard on server teardown while bounding hung clients.
async fn drain_until_client_closes(stream: &mut NamedPipeServer) {
    let mut byte = [0u8; 1];
    let _ = tokio::time::timeout(CLIENT_DRAIN_TIMEOUT, stream.read(&mut byte)).await;
}

fn pipe_connected(handle: winapi::shared::ntdef::HANDLE) -> bool {
    let mut available = 0u32;
    unsafe {
        winapi::um::namedpipeapi::PeekNamedPipe(
            handle,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            &mut available,
            std::ptr::null_mut(),
        ) != 0
    }
}

async fn serve_windows_watch(
    pipe: &mut OwnedServerPipe,
    req: Request,
    caller: &Caller,
    permit: OwnedSemaphorePermit,
) -> Result<()> {
    use crate::watch::Event;

    let stopping = STOPPING.load(Ordering::SeqCst);
    let auth = match admit(&req, caller, stopping)? {
        Admission::Authorized(auth) => auth,
        Admission::Refused(response) => {
            let _ = write_timed_frame(&mut pipe.0, &response, REQUEST_IO_TIMEOUT).await;
            drain_until_client_closes(&mut pipe.0).await;
            return Ok(());
        }
        Admission::Handshake => unreachable!("a Watch request"),
    };
    let session: SessionRef = match serde_json::from_value(req.payload.clone()) {
        Ok(session) => session,
        Err(error) => {
            let response = signed_error(req.id, format!("bad payload: {error}"), &auth.key)?;
            let _ = write_timed_frame(&mut pipe.0, &response, REQUEST_IO_TIMEOUT).await;
            drain_until_client_closes(&mut pipe.0).await;
            return Ok(());
        }
    };

    let (close_tx, mut close_rx) = tokio::sync::watch::channel(false);
    let closer: crate::watch::Closer = Box::new(move || {
        let _ = close_tx.send(true);
    });
    let registered = {
        CORE.lock()
            .watch(&session, caller.user.as_deref(), Some(closer))
            .map_err(|error| error.to_string())
    };
    let registration = match registered {
        Ok(reg) => reg,
        Err(error) => {
            let response = signed_error(req.id, error, &auth.key)?;
            let _ = write_timed_frame(&mut pipe.0, &response, REQUEST_IO_TIMEOUT).await;
            drain_until_client_closes(&mut pipe.0).await;
            return Ok(());
        }
    };

    // Watchers are bounded separately by `watch::HUB` (`MAX_WATCHERS`);
    // release the short-lived RPC permit so watches never starve requests.
    drop(permit);

    let keepalive = crate::watch::KEEPALIVE;
    let watching = serde_json::json!({
        "event": "watching",
        "keepalive_ms": keepalive.as_millis() as u64,
    });
    if write_timed_frame(
        &mut pipe.0,
        &signed_ok(req.id.clone(), watching, &auth.key)?,
        WATCH_WRITE_TIMEOUT,
    )
    .await
    .is_err()
    {
        return Ok(());
    }
    log::debug!(
        "watch opened for generation {} by pid {}",
        session.generation,
        caller.pid
    );

    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<Event>(16);
    tokio::task::spawn_blocking(move || {
        let reg = registration;
        while let Ok(event) = reg.events.recv() {
            let terminal = matches!(event, Event::Stopping | Event::CoreStopped(_));
            if event_tx.blocking_send(event).is_err() || terminal {
                break;
            }
        }
    });

    let mut seq = 0u64;
    loop {
        if *close_rx.borrow() {
            return Ok(());
        }
        let next_event = tokio::select! {
            _ = close_rx.changed() => return Ok(()),
            received = tokio::time::timeout(keepalive, event_rx.recv()) => received,
        };
        let (mut event, last) = match next_event {
            Ok(Some(Event::Stopping)) => (serde_json::json!({ "event": "stopping" }), true),
            Ok(Some(Event::CoreStopped(reason))) => (
                serde_json::json!({ "event": "core_stopped", "reason": reason }),
                true,
            ),
            Ok(None) => return Ok(()),
            Err(_) => {
                if !pipe_connected(pipe.0.as_raw_handle() as _) {
                    return Ok(());
                }
                (serde_json::json!({ "event": "keepalive" }), false)
            }
        };
        seq += 1;
        event["seq"] = seq.into();
        let frame = signed_ok(req.id.clone(), event, &auth.key)?;
        if let Err(error) = write_timed_frame(&mut pipe.0, &frame, WATCH_WRITE_TIMEOUT).await {
            log::debug!("watch of pid {} ended: {error:#}", caller.pid);
            return Ok(());
        }
        if last {
            drain_until_client_closes(&mut pipe.0).await;
            return Ok(());
        }
    }
}

async fn serve_windows_install_update(
    pipe: &mut OwnedServerPipe,
    req: Request,
    caller: &Caller,
) -> Result<()> {
    let stopping = STOPPING.load(Ordering::SeqCst);
    let auth = match admit(&req, caller, stopping)? {
        Admission::Authorized(auth) => auth,
        Admission::Refused(response) => {
            let _ = write_timed_frame(&mut pipe.0, &response, REQUEST_IO_TIMEOUT).await;
            drain_until_client_closes(&mut pipe.0).await;
            return Ok(());
        }
        Admission::Handshake => unreachable!("an InstallUpdate request"),
    };
    let payload: InstallUpdatePayload = match serde_json::from_value(req.payload.clone()) {
        Ok(payload) => payload,
        Err(error) => {
            let response = signed_error(req.id, format!("bad payload: {error}"), &auth.key)?;
            let _ = write_timed_frame(&mut pipe.0, &response, REQUEST_IO_TIMEOUT).await;
            drain_until_client_closes(&mut pipe.0).await;
            return Ok(());
        }
    };
    log::info!(
        "InstallUpdate of {} ({}) from pid {}",
        payload.version,
        payload.build,
        caller.pid
    );
    let staged =
        match tokio::task::spawn_blocking(move || crate::update::check(payload, &core_running))
            .await
            .context("InstallUpdate check task")?
        {
            Ok(staged) => staged,
            Err(code) => {
                let response = signed_error(req.id, code, &auth.key)?;
                let _ = write_timed_frame(&mut pipe.0, &response, REQUEST_IO_TIMEOUT).await;
                drain_until_client_closes(&mut pipe.0).await;
                return Ok(());
            }
        };
    let (client, connected) = {
        let raw_handle = pipe.0.as_raw_handle() as winapi::shared::ntdef::HANDLE;
        (
            crate::update::client_of_pipe(raw_handle),
            pipe_connected(raw_handle),
        )
    };
    if !connected {
        staged.discard("the client went away");
        return Ok(());
    }
    let Some(client) = client else {
        staged.discard("the client process cannot be waited on");
        let response = signed_error(req.id, crate::update::INSTALL_FAILED, &auth.key)?;
        let _ = write_timed_frame(&mut pipe.0, &response, REQUEST_IO_TIMEOUT).await;
        drain_until_client_closes(&mut pipe.0).await;
        return Ok(());
    };
    let accepted = signed_ok(req.id, serde_json::json!({ "accepted": true }), &auth.key)?;
    if let Err(error) = write_timed_frame(&mut pipe.0, &accepted, REQUEST_IO_TIMEOUT).await {
        staged.discard(&format!("the answer did not reach the client: {error:#}"));
        return Ok(());
    }
    drain_until_client_closes(&mut pipe.0).await;
    staged.start(client, core_running);
    Ok(())
}

fn service_parent_directory() -> Result<&'static Path> {
    if let Some(dir) = SERVICE_PARENT_DIR.get() {
        return Ok(dir.as_path());
    }
    let resolved = std::env::current_exe()
        .context("resolve service image")?
        .parent()
        .ok_or_else(|| anyhow!("SERVICE_IMAGE_DIRECTORY_INVALID"))?
        .canonicalize()
        .context("resolve service image directory")?;
    let _ = SERVICE_PARENT_DIR.set(resolved);
    SERVICE_PARENT_DIR
        .get()
        .map(PathBuf::as_path)
        .ok_or_else(|| anyhow!("SERVICE_IMAGE_DIRECTORY_INVALID"))
}

fn process_creation_time(process: winapi::shared::ntdef::HANDLE) -> Option<u64> {
    use std::mem;
    use winapi::shared::minwindef::FILETIME;
    use winapi::um::processthreadsapi::GetProcessTimes;

    unsafe {
        let mut creation: FILETIME = mem::zeroed();
        let mut exit: FILETIME = mem::zeroed();
        let mut kernel: FILETIME = mem::zeroed();
        let mut user: FILETIME = mem::zeroed();
        if GetProcessTimes(process, &mut creation, &mut exit, &mut kernel, &mut user) == 0 {
            return None;
        }
        let ticks = ((creation.dwHighDateTime as u64) << 32) | (creation.dwLowDateTime as u64);
        (ticks != 0).then_some(ticks)
    }
}

pub(crate) fn validate_windows_client_cached(
    pipe_handle: winapi::shared::ntdef::HANDLE,
) -> Result<Caller> {
    use winapi::um::handleapi::CloseHandle;
    use winapi::um::processthreadsapi::{OpenProcess, ProcessIdToSessionId};
    use winapi::um::winbase::{GetNamedPipeClientProcessId, QueryFullProcessImageNameW};
    use winapi::um::winnt::PROCESS_QUERY_LIMITED_INFORMATION;

    let mut process_id = 0u32;
    if unsafe { GetNamedPipeClientProcessId(pipe_handle, &mut process_id) } == 0 || process_id == 0
    {
        return Err(anyhow!("CLIENT_PID_UNAVAILABLE"));
    }
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, process_id) };
    if process.is_null() {
        return Err(anyhow!("CLIENT_PROCESS_UNAVAILABLE"));
    }
    let mut session_id = 0u32;
    let session_ok = unsafe { ProcessIdToSessionId(process_id, &mut session_id) } != 0;
    let mut buffer = vec![0u16; 32_768];
    let mut length = buffer.len() as u32;
    let query_ok =
        unsafe { QueryFullProcessImageNameW(process, 0, buffer.as_mut_ptr(), &mut length) } != 0;
    let creation_time = process_creation_time(process);
    let user = windows_process_user(process);
    unsafe { CloseHandle(process) };
    if !session_ok || !query_ok || length == 0 {
        return Err(anyhow!("CLIENT_IDENTITY_UNAVAILABLE"));
    }

    let image = PathBuf::from(String::from_utf16(&buffer[..length as usize])?);
    let image_name = image
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !matches!(image_name.as_str(), "ppvpn.exe" | "ppvpn-desktop.exe") {
        return Err(anyhow!("CLIENT_IMAGE_NOT_ALLOWED"));
    }

    let cache_key = creation_time.and_then(|created| {
        let meta = std::fs::metadata(&image).ok()?;
        Some(VerifiedClientKey {
            pid: process_id,
            creation_time: created,
            image: image.clone(),
            file_len: meta.len(),
            modified: meta.modified().ok(),
        })
    });

    if let Some(key) = &cache_key {
        let now = Instant::now();
        let mut cache = VERIFIED_CLIENTS.lock();
        cache
            .retain(|_, entry| now.saturating_duration_since(entry.verified_at) < CLIENT_CACHE_TTL);
        if let Some(entry) = cache.get(key) {
            // Always re-bind the live token SID read from the current process handle.
            let mut caller = entry.caller.clone();
            caller.user = user;
            return Ok(caller);
        }
    }

    let image_parent = image
        .parent()
        .ok_or_else(|| anyhow!("CLIENT_IMAGE_DIRECTORY_INVALID"))?
        .canonicalize()
        .context("resolve client image directory")?;
    let service_parent = service_parent_directory()?;
    if image_parent != service_parent {
        return Err(anyhow!("CLIENT_IMAGE_OUTSIDE_INSTALL_DIRECTORY"));
    }
    if allow_unsigned_windows_client() {
        static UNSIGNED_MODE_WARNING: std::sync::Once = std::sync::Once::new();
        UNSIGNED_MODE_WARNING.call_once(|| {
            log::warn!(
                "Windows Authenticode enforcement is disabled at build time; \
                 accepting the expected client only from the protected install directory"
            );
        });
    } else {
        verify_authenticode(&image)?;
    }

    let caller = Caller {
        pid: process_id,
        user,
    };

    if let Some(key) = cache_key {
        let mut cache = VERIFIED_CLIENTS.lock();
        if cache.len() >= CLIENT_CACHE_MAX_ENTRIES {
            cache.clear();
        }
        cache.insert(
            key,
            CachedCaller {
                caller: caller.clone(),
                verified_at: Instant::now(),
            },
        );
    }

    log::debug!("accepted named-pipe client pid={process_id} session={session_id}");
    Ok(caller)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{FromRawHandle, IntoRawHandle, OwnedHandle};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::windows::named_pipe::NamedPipeClient;
    use winapi::shared::winerror::ERROR_PIPE_BUSY;
    use winapi::um::errhandlingapi::GetLastError;
    use winapi::um::fileapi::{CreateFileW, OPEN_EXISTING};
    use winapi::um::handleapi::INVALID_HANDLE_VALUE;
    use winapi::um::winbase::{
        FILE_FLAG_OVERLAPPED, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
    };
    use winapi::um::winnt::{
        FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_WRITE_DATA, READ_CONTROL, SYNCHRONIZE,
    };

    /// Simulates 16 simultaneous client RPCs arriving in a single instant while
    /// earlier connections spend 250 ms inside Authenticode validation, proving
    /// that 0 clients hit `ERROR_PIPE_BUSY (231)` and fast subsequent calls are
    /// never serialized behind a single accept thread (`#1019`).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn overlapped_pipe_pool_absorbs_concurrent_burst_under_slow_validation() {
        let pipe_name = format!(r"\\.\pipe\ppvpn-svc-pool-test-{}", uuid::Uuid::new_v4());
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let validations = Arc::new(AtomicUsize::new(0));
        let validations_seen = validations.clone();

        let validator: Arc<
            dyn Fn(winapi::shared::ntdef::HANDLE) -> Result<Caller> + Send + Sync + 'static,
        > = Arc::new(move |_handle| {
            let index = validations_seen.fetch_add(1, Ordering::SeqCst);
            if index < 4 {
                std::thread::sleep(Duration::from_millis(250));
            }
            Ok(Caller {
                pid: std::process::id(),
                user: Some("S-1-5-21-test".to_string()),
            })
        });

        let server_name = pipe_name.clone();
        let server_task = tokio::spawn(async move {
            run_pipe_server_with(
                &server_name,
                WINDOWS_PIPE_LISTENERS,
                validator,
                Some(stop_rx),
            )
            .await
            .unwrap();
        });

        // Wait until the initial instance is live.
        let wide: Vec<u16> = OsStr::new(&pipe_name)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let desired =
            FILE_READ_DATA | FILE_WRITE_DATA | FILE_READ_ATTRIBUTES | READ_CONTROL | SYNCHRONIZE;
        let flags = FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION;
        for _ in 0..50 {
            let probe = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    desired,
                    0,
                    std::ptr::null_mut(),
                    OPEN_EXISTING,
                    flags,
                    std::ptr::null_mut(),
                )
            };
            if probe != INVALID_HANDLE_VALUE {
                unsafe { winapi::um::handleapi::CloseHandle(probe) };
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;

        let pipe_busy_hits = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(tokio::sync::Barrier::new(WINDOWS_PIPE_LISTENERS));
        let mut clients = Vec::with_capacity(WINDOWS_PIPE_LISTENERS);

        for _ in 0..WINDOWS_PIPE_LISTENERS {
            let name = pipe_name.clone();
            let busy = pipe_busy_hits.clone();
            let gate = barrier.clone();
            clients.push(tokio::spawn(async move {
                let wide: Vec<u16> = OsStr::new(&name)
                    .encode_wide()
                    .chain(std::iter::once(0))
                    .collect();
                gate.wait().await;
                let raw = unsafe {
                    CreateFileW(
                        wide.as_ptr(),
                        desired,
                        0,
                        std::ptr::null_mut(),
                        OPEN_EXISTING,
                        flags,
                        std::ptr::null_mut(),
                    )
                };
                if raw == INVALID_HANDLE_VALUE {
                    let err = unsafe { GetLastError() };
                    if err == ERROR_PIPE_BUSY {
                        busy.fetch_add(1, Ordering::SeqCst);
                    }
                    panic!("CreateFileW failed under burst with win32 error {err}");
                }
                let owned = unsafe { OwnedHandle::from_raw_handle(raw as _) };
                let mut client =
                    unsafe { NamedPipeClient::from_raw_handle(owned.into_raw_handle()) }.unwrap();

                let req = Request {
                    id: uuid::Uuid::new_v4().to_string(),
                    timestamp: crate::protocol::now_epoch(),
                    command: Command::Handshake,
                    payload: serde_json::json!({
                        "client_nonce": uuid::Uuid::new_v4().simple().to_string(),
                    }),
                    auth_token: None,
                    signature: String::new(),
                };
                let body = serde_json::to_vec(&req).unwrap();
                client
                    .write_all(&(body.len() as u32).to_be_bytes())
                    .await
                    .unwrap();
                client.write_all(&body).await.unwrap();

                let mut len_buf = [0u8; 4];
                client.read_exact(&mut len_buf).await.unwrap();
                let mut resp_buf = vec![0u8; u32::from_be_bytes(len_buf) as usize];
                client.read_exact(&mut resp_buf).await.unwrap();
                let resp: Response = serde_json::from_slice(&resp_buf).unwrap();
                assert!(resp.success, "{resp:?}");
            }));
        }

        for client in clients {
            tokio::time::timeout(Duration::from_secs(5), client)
                .await
                .expect("client timed out")
                .unwrap();
        }
        assert_eq!(
            pipe_busy_hits.load(Ordering::SeqCst),
            0,
            "16-client burst must encounter zero ERROR_PIPE_BUSY"
        );
        assert!(validations.load(Ordering::SeqCst) >= WINDOWS_PIPE_LISTENERS);

        let _ = stop_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), server_task).await;
    }
}
