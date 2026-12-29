//! Real CLI regression: octet waits for a prompt hook as long as Pi does, so a
//! run that is held up says which extension holds it, and Ctrl+C blames nobody.
//! Uses a Python SDK extension and never reaches a model.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt as _;
use std::process::Stdio;
use std::time::Duration;

use serde_json::json;
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::process::Command;

fn write_extension(extensions: &std::path::Path, name: &str, body: &str) {
    let directory = extensions.join(name);
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(
        directory.join("extension.toml"),
        format!(
            "name = {name:?}\nversion = \"0.1.0\"\napi_version = \"0.4\"\n[entrypoint]\ncommand = \"fixture.py\"\n[contributes]\nhooks = [\"before_prompt\"]\n"
        ),
    )
    .unwrap();
    let script = directory.join("fixture.py");
    let sdk = format!("{}/../../sdk/python", env!("CARGO_MANIFEST_DIR"));
    std::fs::write(
        &script,
        format!(
            r#"#!/usr/bin/env python3
import sys, time
sys.path.insert(0, {sdk:?})
from octet_extension import Extension
ext = Extension(api_version="0.4")
@ext.hook("before_prompt")
def before_prompt(payload, context):
    {body}
    return {{}}
ext.run()
"#
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_held_prompt_names_its_extension_and_ctrl_c_blames_no_other() {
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
            "base_url": "http://127.0.0.1:9/v1/",
            "api_key": "", "api_name": "probe", "headers": [],
            "auto_discover": false, "models": [{"api_name": "probe", "context_window": 32768}]
        })
        .to_string(),
    )
    .unwrap();
    std::fs::set_permissions(&credential, std::fs::Permissions::from_mode(0o600)).unwrap();
    // The held extension runs first, so the healthy one is still to come.
    write_extension(&extensions, "a-held", "time.sleep(600)");
    write_extension(&extensions, "b-healthy", "pass");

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
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for name in ["a-held", "b-healthy"] {
        command.args(["--enable-extension", name, "--trust-extension", name]);
    }
    command.args(["--print", "probe"]);
    let mut child = command.spawn().unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let mut stderr = Vec::new();
    let named = tokio::time::timeout(Duration::from_secs(25), async {
        while let Some(line) = lines.next_line().await.unwrap() {
            stderr.push(line);
            if stderr.last().unwrap().contains("a-held") {
                return true;
            }
        }
        false
    })
    .await;
    assert_eq!(named, Ok(true), "the wait was never explained: {stderr:?}");
    let notice = stderr.last().unwrap();
    assert!(notice.contains("still working on your prompt"), "{notice}");

    let interrupted = std::process::Command::new("kill")
        .args(["-INT", &child.id().unwrap().to_string()])
        .status()
        .unwrap();
    assert!(interrupted.success());
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(line) = lines.next_line().await.unwrap() {
            stderr.push(line);
        }
    })
    .await
    .expect("Ctrl+C must end the wait");
    let status = child.wait().await.unwrap();
    assert_eq!(status.code(), Some(130), "{stderr:?}");
    assert!(
        !stderr.iter().any(|line| line.contains("failed")),
        "stopping octet is nobody's failure: {stderr:?}"
    );
}
