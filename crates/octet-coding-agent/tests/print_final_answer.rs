//! `--print` writes only the final assistant message, as Pi's print mode does
//! (pi-coding-agent 1.5.2 dist/modes/print-mode.js:117-137).

#![cfg(unix)]
#![allow(missing_docs)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::process::Command;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const INTERIM: &str = "INTERIM-TURN-TEXT";
const FINAL: &str = "FINAL-ANSWER-TEXT";

async fn scripted_provider(root: &std::path::Path) -> MockServer {
    let home = root.join("home");
    std::fs::create_dir_all(home.join(".octet/credentials")).unwrap();
    std::fs::create_dir_all(root.join("workspace/.git")).unwrap();
    std::fs::write(root.join("workspace/known.txt"), "known\n").unwrap();
    let server = MockServer::start().await;
    let turn = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(move |_: &Request| {
            let (delta, finish) = match turn.fetch_add(1, Ordering::Relaxed) {
                0 => (
                    json!({"content": INTERIM, "tool_calls":[{"index":0,"id":"call-read","type":"function",
                        "function":{"name":"read","arguments":json!({"path":"known.txt"}).to_string()}}]}),
                    "tool_calls",
                ),
                _ => (json!({"content": FINAL}), "stop"),
            };
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(format!(
                    "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                    json!({"id":"print", "choices":[{"delta":delta}]}),
                    json!({"id":"print", "choices":[{"delta":{},"finish_reason":finish}]})
                ))
        })
        .mount(&server)
        .await;
    let registry: Value = json!({"version":1, "providers":{"print":{
        "base_url":format!("{}/v1/", server.uri()), "auth":{"kind":"none"},
        "auto_discover":false, "models":[{"api_name":"probe", "context_window":32768,
        "max_output_tokens":4096, "tools":true, "parallel_tool_calls":false}]}}});
    let registry_path = home.join(".octet/credentials/custom.json");
    std::fs::write(&registry_path, serde_json::to_vec(&registry).unwrap()).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&registry_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    server
}

#[tokio::test]
async fn print_mode_writes_only_the_final_assistant_message() {
    let root = tempfile::tempdir().unwrap();
    let server = scripted_provider(root.path()).await;
    let output = tokio::time::timeout(
        Duration::from_secs(30),
        Command::new(env!("CARGO_BIN_EXE_octet"))
            .current_dir(root.path().join("workspace"))
            .env_clear()
            .env("HOME", root.path().join("home"))
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("OCTET_SESSION_DIR", root.path().join("sessions"))
            .env("TERM", "dumb")
            .args([
                "--offline",
                "--no-context-files",
                "--model",
                "custom/print/probe",
                "--print",
                "go",
            ])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("print run exceeded deadline")
    .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        server.received_requests().await.unwrap().len(),
        2,
        "one tool turn, one answer"
    );
    assert!(stdout.contains(FINAL), "final answer missing: {stdout:?}");
    assert!(
        !stdout.contains(INTERIM),
        "interim turn text reached stdout: {stdout:?}"
    );
}
