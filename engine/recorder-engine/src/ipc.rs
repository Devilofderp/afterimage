use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::os::windows::io::FromRawHandle;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use windows::Win32::Foundation::{CloseHandle, ERROR_PIPE_CONNECTED, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Storage::FileSystem::{FlushFileBuffers, PIPE_ACCESS_DUPLEX};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe,
    PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows_core::HSTRING;

pub const IPC_PIPE_NAME: &str = r"\\.\pipe\GameRecorderEngine_v1";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcRequest {
    #[serde(default)]
    pub id: u64,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcResponse {
    pub id: u64,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl IpcResponse {
    pub fn ok(id: u64, value: Value) -> Self {
        Self {
            id,
            ok: true,
            result: Some(value),
            error: None,
        }
    }

    pub fn err(id: u64, msg: impl Into<String>) -> Self {
        Self {
            id,
            ok: false,
            result: None,
            error: Some(msg.into()),
        }
    }
}

pub struct PendingIpcCall {
    pub req: IpcRequest,
    pub reply_tx: Sender<IpcResponse>,
}

/// Local-only Windows Named Pipe JSON-RPC server (`\\.\pipe\GameRecorderEngine_v1`).
/// Zero network sockets; safe for multi-client / UI reopen workflows.
pub struct IpcServer {
    rx: Receiver<PendingIpcCall>,
    stop: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
}

impl IpcServer {
    pub fn start(fast_status: Arc<parking_lot::Mutex<Option<Value>>>) -> Self {
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        let accept_thread = thread::Builder::new()
            .name("ipc-pipe-accept".to_string())
            .spawn(move || {
                let pipe_name = HSTRING::from(IPC_PIPE_NAME);
                while !stop_bg.load(Ordering::Acquire) {
                    let handle = unsafe {
                        CreateNamedPipeW(
                            &pipe_name,
                            PIPE_ACCESS_DUPLEX,
                            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                            PIPE_UNLIMITED_INSTANCES,
                            256 * 1024,
                            256 * 1024,
                            0,
                            None,
                        )
                    };
                    if handle == INVALID_HANDLE_VALUE || handle.0.is_null() {
                        thread::sleep(std::time::Duration::from_millis(100));
                        continue;
                    }

                    let connected = unsafe {
                        match ConnectNamedPipe(handle, None) {
                            Ok(()) => true,
                            Err(e) => e.code() == ERROR_PIPE_CONNECTED.to_hresult(),
                        }
                    };
                    if !connected || stop_bg.load(Ordering::Acquire) {
                        unsafe {
                            let _ = CloseHandle(handle);
                        }
                        continue;
                    }

                    let tx_client = tx.clone();
                    let status_ref = Arc::clone(&fast_status);
                    let raw_handle = handle.0 as usize;
                    let _ = thread::Builder::new()
                        .name("ipc-pipe-client".to_string())
                        .spawn(move || {
                            handle_pipe_client(
                                HANDLE(raw_handle as *mut _),
                                tx_client,
                                status_ref,
                            );
                        });
                }
            })
            .ok();

        Self {
            rx,
            stop,
            accept_thread,
        }
    }

    pub fn drain_calls(&self) -> Vec<PendingIpcCall> {
        let mut out = Vec::new();
        while let Ok(call) = self.rx.try_recv() {
            out.push(call);
        }
        out
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Unblock ConnectNamedPipe by briefly touching the pipe as a client.
        let _ = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(IPC_PIPE_NAME);
        if let Some(t) = self.accept_thread.take() {
            let _ = t.join();
        }
    }
}

fn handle_pipe_client(
    handle: HANDLE,
    tx: Sender<PendingIpcCall>,
    fast_status: Arc<parking_lot::Mutex<Option<Value>>>,
) {
    // Wrap the raw pipe handle into a File for buffered line I/O.
    let file = unsafe { std::fs::File::from_raw_handle(handle.0 as *mut _) };
    let Ok(mut writer) = file.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(file);
    let mut line = String::new();

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let resp = match serde_json::from_str::<IpcRequest>(trimmed) {
                    Ok(req) => dispatch_request(req, &tx, &fast_status),
                    Err(e) => IpcResponse::err(0, format!("Invalid JSON request: {}", e)),
                };
                if let Ok(mut json) = serde_json::to_string(&resp) {
                    json.push('\n');
                    if writer.write_all(json.as_bytes()).is_err() || writer.flush().is_err() {
                        break;
                    }
                }
            }
            Err(_) => break,
        }
    }

    unsafe {
        let _ = FlushFileBuffers(handle);
        let _ = DisconnectNamedPipe(handle);
    }
}

fn dispatch_request(
    req: IpcRequest,
    tx: &Sender<PendingIpcCall>,
    fast_status: &parking_lot::Mutex<Option<Value>>,
) -> IpcResponse {
    if req.method == "Ping" {
        return IpcResponse::ok(req.id, serde_json::json!({ "pong": true }));
    }
    if req.method == "GetStatus" {
        if let Some(cached) = fast_status.lock().clone() {
            return IpcResponse::ok(req.id, cached);
        }
    }

    let req_id = req.id;
    let (reply_tx, reply_rx) = mpsc::channel();
    if tx.send(PendingIpcCall { req, reply_tx }).is_err() {
        return IpcResponse::err(req_id, "Engine loop stopped");
    }
    match reply_rx.recv_timeout(std::time::Duration::from_secs(30)) {
        Ok(resp) => resp,
        Err(_) => IpcResponse::err(req_id, "Engine request timed out"),
    }
}

/// Simple synchronous IPC client helper (used by tests and CLI diagnostics).
pub fn send_ipc_request(method: &str, params: Value) -> Result<IpcResponse> {
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(IPC_PIPE_NAME)?;
    let req = IpcRequest {
        id: 1,
        method: method.to_string(),
        params,
    };
    let mut line = serde_json::to_string(&req)?;
    line.push('\n');
    file.write_all(line.as_bytes())?;
    file.flush()?;
    let mut reader = BufReader::new(file);
    let mut resp_line = String::new();
    reader.read_line(&mut resp_line)?;
    let resp: IpcResponse = serde_json::from_str(resp_line.trim())?;
    Ok(resp)
}
