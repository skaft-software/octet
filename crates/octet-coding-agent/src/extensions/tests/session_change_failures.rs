//! A broken extension never stands between the user and another session.

use super::*;
use std::os::unix::fs::PermissionsExt as _;

const GUARD: &str = r#"#!/usr/bin/env python3
import json, os, sys, time

def send(value):
    print(json.dumps(value), flush=True)

for line in sys.stdin:
    m = json.loads(line)
    if m.get("method") == "initialize":
        send({"jsonrpc": "2.0", "id": m["id"], "result": {"api_version": "0.4", "tools": [], "commands": [],
            "protocol": {"version": "0.4", "features": m["params"]["protocol"]["required_features"],
            "limits": {"max_concurrent_requests": 1}}}})
    elif m.get("method") == "hook/run" and sys.argv[1] == "exit":
        os.close(1); time.sleep(0.1); os._exit(3)
    elif m.get("method") == "hook/run" and sys.argv[1] == "error":
        send({"jsonrpc": "2.0", "id": m["id"], "error": {"code": -32603, "message": "private detail"}})
    elif m.get("method") == "hook/run" and sys.argv[1] == "deny":
        send({"jsonrpc": "2.0", "id": m["id"], "result": {"disposition": {"action": "deny", "reason": "unsaved"}}})
    elif "id" in m:
        send({"jsonrpc": "2.0", "id": m["id"], "result": {}})
        if m["method"] == "shutdown": break
"#;

async fn guards(root: &tempfile::TempDir, behaviours: &[&str]) -> ExecutableExtensions {
    let mut extensions = ExecutableExtensions::default();
    for behaviour in behaviours {
        let directory = root.path().join(format!("guard-{behaviour}"));
        std::fs::create_dir(&directory).unwrap();
        let script = directory.join("guard.py");
        std::fs::write(&script, GUARD).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let manifest = format!(
            r#"name = "guard-{behaviour}"
version = "0.1.0"
api_version = "0.4"
[entrypoint]
command = "guard.py"
args = ["{behaviour}"]
[contributes]
hooks = ["session_before_switch"]
"#
        );
        let mut runtime = ExtensionRuntimeConfig::new(root.path());
        runtime.supervise = false;
        let process = ExtensionProcess::start(
            DiscoveredExtension {
                manifest: ExtensionManifest::parse(&manifest).unwrap(),
                manifest_path: directory.join(EXTENSION_MANIFEST_FILENAME),
                source: ExtensionSource::Explicit,
                activation: octet_agent::extension_process::ExtensionActivation {
                    enabled: true,
                    trust: ExtensionTrust::Trusted,
                },
            },
            runtime,
        )
        .await
        .unwrap();
        extensions.receivers.push(process.subscribe());
        extensions.processes.push(process);
    }
    extensions
}

async fn change_is_cancelled(extensions: &ExecutableExtensions) -> bool {
    extensions
        .lifecycle_snapshot()
        .before_session_change(
            "owner",
            ExtensionHook::SessionBeforeSwitch,
            serde_json::json!({"reason": "new"}),
        )
        .await
}

#[tokio::test]
async fn a_broken_session_hook_is_skipped_and_named() {
    for behaviour in ["exit", "error"] {
        let root = tempfile::tempdir().unwrap();
        let mut extensions = guards(&root, &[behaviour, "agree"]).await;
        assert!(!change_is_cancelled(&extensions).await, "{behaviour}");
        let notices = extensions.drain_events();
        extensions.shutdown().await;
        assert_eq!(notices.len(), 1, "{notices:?}");
        for part in [
            &format!("guard-{behaviour}"),
            "session_before_switch",
            "skipped",
        ] {
            assert!(notices[0].contains(part), "{part}: {notices:?}");
        }
    }
}

#[tokio::test]
async fn a_broken_session_hook_does_not_hide_a_later_veto() {
    let root = tempfile::tempdir().unwrap();
    let mut extensions = guards(&root, &["error", "deny"]).await;
    assert!(change_is_cancelled(&extensions).await);
    extensions.shutdown().await;
}
