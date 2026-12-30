//! A failed headless turn still shows what extensions said during it.
//!
//! `-p`, plain, RPC and host mode end every turn through `turn_end_notices`.
//! A Pi provider that fails a turn sends a warning naming where it logged the
//! reason; dropping that warning with the failed turn leaves the user with only
//! a generic error.

use super::*;
use std::os::unix::fs::PermissionsExt as _;

const PROBE: &str = r#"#!/usr/bin/env python3
import json, sys

log_path = sys.argv[1]

def send(value):
    print(json.dumps(value, separators=(",", ":")), flush=True)

for line in sys.stdin:
    request = json.loads(line)
    method = request.get("method")
    params = request.get("params", {})
    if method == "initialize":
        protocol = params["protocol"]
        send({"jsonrpc":"2.0", "id":request["id"], "result":{"api_version":"0.4", "tools":[],
            "commands":[], "protocol":{"version":"0.4", "features":protocol["required_features"],
            "limits":{"max_concurrent_requests":2}}}})
        send({"jsonrpc":"2.0", "method":"notification",
            "params":{"level":"warning", "message":"probe ended a turn with an error; reason in /tmp/x.log"}})
    elif method == "hook/run":
        with open(log_path, "a") as log:
            log.write(params["hook"] + "\n")
        send({"jsonrpc":"2.0", "id":request["id"], "result":{}})
    elif method == "shutdown":
        send({"jsonrpc":"2.0", "id":request["id"], "result":{}})
        break
"#;

#[tokio::test]
async fn a_failed_turn_shows_extension_warnings_without_running_after_response() {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("failed-turn-probe");
    std::fs::create_dir(&directory).unwrap();
    let script = directory.join("probe.py");
    std::fs::write(&script, PROBE).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    let hooks = root.path().join("hooks.log");
    let manifest_text = format!(
        r#"name = "failed-turn-probe"
version = "0.1.0"
api_version = "0.4"
[entrypoint]
command = "probe.py"
args = [{hooks}]
[contributes]
hooks = ["after_response"]
notifications = true
"#,
        hooks = serde_json::to_string(&hooks).unwrap(),
    );
    let process = ExtensionProcess::start(
        DiscoveredExtension {
            manifest: ExtensionManifest::parse(&manifest_text).unwrap(),
            manifest_path: directory.join(EXTENSION_MANIFEST_FILENAME),
            source: ExtensionSource::Explicit,
            activation: octet_agent::extension_process::ExtensionActivation {
                enabled: true,
                trust: ExtensionTrust::Trusted,
            },
        },
        ExtensionRuntimeConfig::new(root.path()),
    )
    .await
    .unwrap();
    let mut extensions = ExecutableExtensions::default();
    extensions.receivers.push(process.subscribe());
    extensions.processes.push(process.clone());

    // The warning is in flight when the turn fails; it must reach the user.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let notices = loop {
        let notices = extensions.turn_end_notices(None).await;
        if !notices.is_empty() || std::time::Instant::now() > deadline {
            break notices;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    extensions.shutdown().await;

    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(notices[0].contains("reason in /tmp/x.log"), "{notices:?}");
    assert!(
        std::fs::read_to_string(&hooks)
            .unwrap_or_default()
            .is_empty(),
        "a failed turn has no response for after_response hooks"
    );
}

#[tokio::test]
async fn a_stuck_after_response_hook_is_skipped_and_named() {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("stuck-observer");
    std::fs::create_dir(&directory).unwrap();
    let script = directory.join("probe.py");
    std::fs::write(
        &script,
        r#"#!/usr/bin/env python3
import json, sys
for line in sys.stdin:
    m = json.loads(line)
    if m.get("method") == "hook/run": continue
    r = {"api_version": "0.1", "tools": [], "commands": []} if m.get("method") == "initialize" else {}
    if "id" in m: print(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": r}), flush=True)
    if m.get("method") == "shutdown": break
"#,
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    let process = ExtensionProcess::start(
        DiscoveredExtension {
            manifest: ExtensionManifest::parse(
                "name = \"stuck-observer\"\nversion = \"0.1.0\"\napi_version = \"0.1\"\n[entrypoint]\ncommand = \"probe.py\"\n[contributes]\nhooks = [\"after_response\"]\n",
            )
            .unwrap(),
            manifest_path: directory.join(EXTENSION_MANIFEST_FILENAME),
            source: ExtensionSource::Explicit,
            activation: octet_agent::extension_process::ExtensionActivation {
                enabled: true,
                trust: ExtensionTrust::Trusted,
            },
        },
        ExtensionRuntimeConfig::new(root.path()),
    )
    .await
    .unwrap();
    let mut extensions = ExecutableExtensions::default();
    extensions.receivers.push(process.subscribe());
    extensions.processes.push(process);

    let started = std::time::Instant::now();
    let notices = extensions.after_response("the answer").await;
    assert!(started.elapsed() < AFTER_RESPONSE_RPC_DEADLINE + Duration::from_secs(1));
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(notices[0].contains("stuck-observer"), "{notices:?}");
    assert!(notices[0].contains("after_response"), "{notices:?}");
    extensions.shutdown().await;
}
