//! JSON-RPC 2.0 line framing over stdin/stdout: one compact object per line,
//! stdout reserved for protocol, reverse requests correlated by string id.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A host refusal or a lost answer for one reverse request.
#[derive(Debug, Clone)]
pub struct HostError {
    pub code: i64,
    pub message: String,
}

impl std::fmt::Display for HostError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{} ({})", self.message, self.code)
    }
}

pub type HostResult<T> = Result<T, HostError>;

pub struct Conn {
    writer: Mutex<Box<dyn Write + Send>>,
    pending: Mutex<HashMap<String, Sender<Value>>>,
    next_id: AtomicU64,
}

impl Conn {
    pub fn new(writer: Box<dyn Write + Send>) -> Arc<Self> {
        Arc::new(Self {
            writer: Mutex::new(writer),
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
        })
    }

    fn send_raw(&self, value: &Value) {
        let line = match serde_json::to_string(value) {
            Ok(line) => line,
            Err(_) => return,
        };
        let mut writer = match self.writer.lock() {
            Ok(writer) => writer,
            Err(poisoned) => poisoned.into_inner(),
        };
        let _ = writer.write_all(line.as_bytes());
        let _ = writer.write_all(b"\n");
        let _ = writer.flush();
    }

    /// Answer one host request.
    pub fn respond(&self, id: &Value, result: Value) {
        self.send_raw(&json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }

    /// Refuse one host request with a JSON-RPC error object.
    pub fn respond_error(&self, id: &Value, code: i64, message: &str) {
        self.send_raw(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": code, "message": message},
        }));
    }

    /// Send one reverse request and block for its response.
    pub fn call(&self, method: &str, params: Value, timeout: Duration) -> HostResult<Value> {
        let id = format!("advisor-{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        let (sender, receiver) = mpsc::channel();
        match self.pending.lock() {
            Ok(mut pending) => {
                pending.insert(id.clone(), sender);
            }
            Err(poisoned) => {
                poisoned.into_inner().insert(id.clone(), sender);
            }
        };
        self.send_raw(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let response = match receiver.recv_timeout(timeout) {
            Ok(response) => response,
            Err(_) => {
                if let Ok(mut pending) = self.pending.lock() {
                    pending.remove(&id);
                }
                return Err(HostError {
                    code: -32000,
                    message: format!("{method}: no response from the host"),
                });
            }
        };
        if let Some(error) = response.get("error") {
            return Err(HostError {
                code: error.get("code").and_then(Value::as_i64).unwrap_or(-32000),
                message: error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("host error")
                    .to_owned(),
            });
        }
        Ok(response.get("result").cloned().unwrap_or(Value::Null))
    }

    /// Route one host response to its waiting caller.
    pub fn deliver(&self, id: &str, response: Value) {
        let sender = match self.pending.lock() {
            Ok(mut pending) => pending.remove(id),
            Err(poisoned) => poisoned.into_inner().remove(id),
        };
        if let Some(sender) = sender {
            let _ = sender.send(response);
        }
    }
}
