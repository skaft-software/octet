//! Real CLI regression: print and JSON modes keep extension presentation
//! (status, activities, collections) out of their output, as Pi's print mode
//! binds extensions with a no-op UI context. Uses a Python SDK extension and
//! only loopback AI.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt as _;
use std::process::Stdio;
use std::time::Duration;

use serde_json::json;
use tokio::process::Command;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn print_and_json_modes_do_not_render_extension_presentation() {
    let server = MockServer::start().await;
    let sse = concat!(
        "data: {\"id\":\"probe\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"final answer\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"probe\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1,\"total_tokens\":2}}\n\n",
        "data: [DONE]\n\n",
    );
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse),
        )
        .mount(&server)
        .await;

    let root = tempfile::tempdir().unwrap();
    let root_path = root.path().canonicalize().unwrap();
    let home = root_path.join("home");
    let workspace = root_path.join("workspace");
    let extensions = root_path.join("extensions");
    std::fs::create_dir_all(home.join(".octet/credentials")).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    let credential = home.join(".octet/credentials/custom.json");
    std::fs::write(
        &credential,
        json!({
            "base_url": format!("{}/v1/", server.uri()),
            "api_key": "", "api_name": "probe", "headers": [],
            "auto_discover": false, "models": [{"api_name": "probe", "context_window": 32768}]
        })
        .to_string(),
    )
    .unwrap();
    std::fs::set_permissions(&credential, std::fs::Permissions::from_mode(0o600)).unwrap();

    let directory = extensions.join("presentation-fixture");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(
        directory.join("extension.toml"),
        r#"name = "presentation-fixture"
version = "0.1.0"
api_version = "0.4"
[entrypoint]
command = "fixture.py"
[contributes]
hooks = ["before_prompt"]
presentation = true
"#,
    )
    .unwrap();
    let marker = workspace.join("presentation-published");
    let script = directory.join("fixture.py");
    let sdk = format!("{}/../../sdk/python", env!("CARGO_MANIFEST_DIR"));
    std::fs::write(
        &script,
        format!(
            r#"#!/usr/bin/env python3
import sys
sys.path.insert(0, {sdk:?})
from octet_extension import Extension
ext = Extension(api_version="0.4")
@ext.hook("before_prompt")
def before_prompt(payload, context):
    ext.publish_presentation({{
        "revision": 0,
        "status": {{"state": "active", "label": "presentation-only-in-a-ui"}},
        "activities": [{{"id": "a:1", "kind": "delegation", "state": "running", "summary": "activity-only-in-a-ui"}}],
    }})
    open({marker:?}, "w").write("published")
    return {{}}
ext.run()
"#,
            marker = marker.to_str().unwrap(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();

    for mode in ["text", "json"] {
        let _ = std::fs::remove_file(&marker);
        let mut command = Command::new(env!("CARGO_BIN_EXE_octet"));
        command
            .current_dir(&workspace)
            .env_clear()
            .env("HOME", &home)
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("PWD", &workspace)
            .env("TERM", "dumb")
            .env("LANG", "C.UTF-8")
            .args(["--offline", "--no-context-files", "--color", "never"])
            .args(["--model", "custom/probe", "--tools", "read"])
            .arg("--workspace")
            .arg(&workspace)
            .arg("--extension-dir")
            .arg(&extensions)
            .args(["--enable-extension", "presentation-fixture"])
            .args(["--trust-extension", "presentation-fixture"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if mode == "json" {
            command.args(["--mode", "json", "--workspace-trusted"]);
        } else {
            command.arg("--print");
        }
        command.arg("probe");
        let output = tokio::time::timeout(Duration::from_secs(30), command.output())
            .await
            .expect("bounded headless invocation")
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "{mode}: stdout={stdout} stderr={stderr}"
        );
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap_or_default(),
            "published",
            "{mode}: the fixture must have published its presentation; stderr={stderr}"
        );
        for ui_only in [
            "extension state",
            "presentation-only-in-a-ui",
            "activity-only-in-a-ui",
        ] {
            assert!(
                !stderr.contains(ui_only) && !stdout.contains(ui_only),
                "{mode}: UI-only extension presentation leaked: stdout={stdout} stderr={stderr}"
            );
        }
        if mode == "text" {
            assert_eq!(stdout.trim(), "final answer");
        }
    }
}
