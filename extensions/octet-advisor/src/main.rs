//! `octet-advisor`: an API 0.4 extension that pairs a session with a second
//! model which reviews each committed model turn and injects concise advice.
//!
//! The process owns only protocol and policy: the reviewer is an ordinary
//! host-owned child session (`agent_sessions`), the notes reach the primary
//! session through `session/send_user_message` / `session/send_message`, and
//! the primary's own context is never rewritten here.

mod config;
mod conn;
mod engine;
mod guard;
mod prompt;

use conn::Conn;
use engine::EngineMsg;
use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;

/// Features this extension can use, in negotiation order.
const SUPPORTED_FEATURES: &[&str] = &[
    "session_entries",
    "message_injection",
    "agent_sessions",
    "agent_model_selection_v1",
    "agent_session_lifetime_v1",
    "lifecycle_events",
    "lifecycle_events_v2",
];

/// Features that only make sense together with `agent_sessions`.
const CHILD_FEATURES: &[&str] = &["agent_model_selection_v1", "agent_session_lifetime_v1"];

/// Highest number of concurrently admitted host requests this process accepts.
const MAX_CONCURRENT_REQUESTS: usize = 4;

fn strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Answer `initialize`: select only offered features and echo exact limits.
fn initialize(conn: &Conn, id: &Value, params: &Value) {
    let offer = params.get("protocol");
    let required = strings(offer.and_then(|value| value.get("required_features")));
    let optional = strings(offer.and_then(|value| value.get("optional_features")));
    let offered =
        |name: &str| required.iter().any(|f| f == name) || optional.iter().any(|f| f == name);
    let mut features: Vec<String> = required.clone();
    let agent_sessions = offered("agent_sessions");
    for feature in SUPPORTED_FEATURES {
        if !offered(feature) {
            continue;
        }
        if CHILD_FEATURES.contains(feature) && !agent_sessions {
            continue;
        }
        if !features.iter().any(|selected| selected == feature) {
            features.push((*feature).to_owned());
        }
    }
    let offered_concurrency = offer
        .and_then(|value| value.get("limits"))
        .and_then(|limits| limits.get("max_concurrent_requests"))
        .and_then(Value::as_u64)
        .unwrap_or(MAX_CONCURRENT_REQUESTS as u64)
        .max(1) as usize;
    let result = json!({
        "api_version": "0.4",
        "tools": [],
        "commands": [{
            "name": "advisor",
            "description": "Pair this session with a reviewer model: /advisor [on|off|status|dump]",
            "usage": "/advisor [on|off|status|dump|configure]",
        }],
        "protocol": {
            "version": "0.4",
            "features": features,
            "limits": {"max_concurrent_requests": offered_concurrency.min(MAX_CONCURRENT_REQUESTS)},
        },
    });
    conn.respond(id, result);
}

fn send(engine: &Sender<EngineMsg>, message: EngineMsg) {
    let _ = engine.send(message);
}

/// Answer one `hook/run`. The hook is acknowledged before the delta is queued,
/// so an awaited `model_turn_end` never waits for a review.
fn hook_run(conn: &Conn, id: &Value, params: &Value, engine: &Sender<EngineMsg>) {
    let name = params
        .get("hook")
        .and_then(Value::as_str)
        .unwrap_or_default();
    conn.respond(id, json!({}));
    let Some(context) = params.get("context") else {
        return;
    };
    if let Some(owner) = context.get("resource_owner") {
        if owner.is_object() {
            send(engine, EngineMsg::Owner(owner.clone()));
        }
    }
    if name != "model_turn_end" {
        return;
    }
    let parent_id = id.as_u64().unwrap_or(0);
    let payload = params.get("payload").cloned().unwrap_or(Value::Null);
    send(engine, EngineMsg::TurnDelta { payload, parent_id });
}

fn main() {
    let conn = Conn::new(Box::new(std::io::stdout()));
    let (sender, receiver) = mpsc::channel::<EngineMsg>();
    let engine_conn = Arc::clone(&conn);
    let engine_sender = sender.clone();
    let engine = std::thread::Builder::new()
        .name("advisor-engine".into())
        .spawn(move || engine::run(engine_conn, engine_sender, receiver))
        .expect("advisor engine thread");

    let stdin = std::io::stdin();
    let mut reader = std::io::BufReader::new(stdin.lock());
    let mut line = String::new();
    'read: loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(error) => {
                let _ = writeln!(std::io::stderr(), "octet-advisor: read error: {error}");
                break;
            }
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let message: Value = match serde_json::from_str(trimmed) {
            Ok(message) => message,
            Err(error) => {
                let _ = writeln!(
                    std::io::stderr(),
                    "octet-advisor: invalid JSON frame: {error}"
                );
                continue;
            }
        };
        let method = message
            .get("method")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let id = message.get("id").cloned();
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        match (method, id) {
            // Host request.
            (Some(method), Some(id)) => match method.as_str() {
                "initialize" => initialize(&conn, &id, &params),
                "hook/run" => hook_run(&conn, &id, &params, &sender),
                "command/execute" => {
                    let arguments = strings(params.get("arguments"));
                    let context = params.get("context").cloned().unwrap_or(Value::Null);
                    if params.get("name").and_then(Value::as_str) != Some("advisor") {
                        conn.respond_error(&id, -32601, "unknown or unnegotiated command");
                        continue;
                    }
                    send(
                        &sender,
                        EngineMsg::Command {
                            id,
                            arguments,
                            context,
                        },
                    );
                }
                "shutdown" => {
                    conn.respond(&id, json!({}));
                    send(&sender, EngineMsg::Shutdown);
                    break 'read;
                }
                other => {
                    let _ = other;
                    conn.respond_error(&id, -32601, "unknown or unnegotiated method");
                }
            },
            // Host notification.
            (Some(method), None) => match method.as_str() {
                "turn/settled" => {
                    let outcome = params
                        .get("outcome")
                        .and_then(Value::as_str)
                        .unwrap_or("completed")
                        .to_owned();
                    send(&sender, EngineMsg::TurnSettled { outcome });
                }
                "session/started" | "session/settled" | "compaction/settled"
                | "compaction/failed" => {
                    send(&sender, EngineMsg::SessionReset);
                }
                _ => {}
            },
            // Response to one of this process's own reverse requests.
            (None, Some(id)) => {
                if let Some(key) = id.as_str() {
                    conn.deliver(key, message);
                }
            }
            (None, None) => {}
        }
    }
    send(&sender, EngineMsg::Shutdown);
    drop(sender);
    let _ = engine.join();
}
