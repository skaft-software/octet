//! Official extensions left behind by an octet update: one message at startup
//! and one command that brings them all up to date.

#![cfg(unix)]
#![allow(missing_docs)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::json;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

struct Fixture(tempfile::TempDir);

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        for directory in ["home/.octet/credentials", "workspace/.git"] {
            fs::create_dir_all(root.path().join(directory)).unwrap();
        }
        Self(root)
    }

    fn bundle(&self, id: &str) -> PathBuf {
        self.0.path().join("home/.octet/extensions").join(id)
    }

    fn install(&self, id: &str, octet: &str) {
        self.install_for(id, octet, &format!("={octet}"));
    }

    /// Installs the bundle of octet `octet`, which runs on `requires`.
    fn install_for(&self, id: &str, octet: &str, requires: &str) {
        let bundle = self.bundle(id);
        fs::create_dir_all(&bundle).unwrap();
        fs::write(
            bundle.join("extension.toml"),
            format!(
                "name = {id:?}\nversion = {octet:?}\napi_version = \"0.4\"\n\
                 requires_octet = {requires:?}\n\n[entrypoint]\ncommand = {id:?}\n\n\
                 [capabilities]\nfilesystem = \"none\"\nprocess = false\nnetwork = false\n"
            ),
        )
        .unwrap();
        fs::write(bundle.join(id), "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(bundle.join(id), fs::Permissions::from_mode(0o700)).unwrap();
        let record = json!({
            "schema_version": 1, "id": id, "version": octet, "api_version": "0.4",
            "requires_octet": requires, "source_kind": "official",
            "source": "fixture", "archive_sha256": "a".repeat(64),
            "installed_by_octet": octet,
        });
        fs::write(bundle.join("install.json"), record.to_string()).unwrap();
    }

    /// Makes an installed bundle one that came from the user's own archive.
    fn mark_local(&self, id: &str) {
        let path = self.bundle(id).join("install.json");
        let record = fs::read_to_string(&path).unwrap();
        fs::write(path, record.replace("\"official\"", "\"local\"")).unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        let root: &Path = self.0.path();
        Command::new(env!("CARGO_BIN_EXE_octet"))
            .current_dir(root.join("workspace"))
            .env_clear()
            .env("HOME", root.join("home"))
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("TERM", "dumb")
            // Nothing listens here, so no test reaches a release server.
            .env("HTTPS_PROXY", "http://127.0.0.1:9")
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn startup_names_outdated_extensions_once_with_the_command_that_updates_them() {
    let server = MockServer::start().await;
    let answer = json!({"id":"a", "choices":[{"delta":{"content":"ok"}, "finish_reason":"stop"}]});
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(format!("data: {answer}\n\ndata: [DONE]\n\n")),
        )
        .mount(&server)
        .await;
    let fixture = Fixture::new();
    let registry = fixture.0.path().join("home/.octet/credentials/custom.json");
    let providers = json!({"version":1, "providers":{"local":{
        "base_url": format!("{}/v1/", server.uri()), "auth":{"kind":"none"},
        "auto_discover":false, "models":[{"api_name":"probe", "context_window":32768,
        "max_output_tokens":4096, "tools":true, "parallel_tool_calls":false}]}}});
    fs::write(&registry, providers.to_string()).unwrap();
    fs::set_permissions(&registry, fs::Permissions::from_mode(0o600)).unwrap();
    fixture.install("octet-mcp", "0.10.1");
    fixture.install("octet-web-search", "0.10.1");

    let output = fixture.run(&["--model", "custom/local/probe", "--print", "go"]);
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    let lines: Vec<_> = stderr.lines().filter(|l| l.contains("octet-")).collect();
    assert_eq!(lines.len(), 1, "one message for all of them: {stderr}");
    assert!(
        lines[0].contains("octet-mcp, octet-web-search")
            && lines[0].contains("octet extension update --all"),
        "{stderr}"
    );
    assert!(!stderr.contains("invalid extension manifest"), "{stderr}");

    // An older bundle that still runs on this octet needs no attention.
    fixture.install_for("octet-mcp", "0.10.1", ">=0.10.1, <99.0.0");
    fixture.install_for("octet-web-search", "0.10.1", ">=0.10.1, <99.0.0");
    let output = fixture.run(&["--model", "custom/local/probe", "--print", "go"]);
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success() && stderr.is_empty(), "{stderr}");

    // `update --all` skips a bundle from a local archive, so it is no advice here.
    fixture.install("octet-mcp", "0.10.1");
    fixture.mark_local("octet-mcp");
    let output = fixture.run(&["--model", "custom/local/probe", "--print", "go"]);
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains("octet-mcp") && stderr.contains("0.10.1"),
        "{stderr}"
    );
    assert!(!stderr.contains("update --all"), "{stderr}");
}

#[test]
fn update_all_leaves_current_bundles_alone_and_keeps_old_ones_when_it_fails() {
    let fixture = Fixture::new();
    let none = fixture.run(&["extension", "update", "--all"]);
    assert!(
        none.status.success(),
        "{}",
        String::from_utf8_lossy(&none.stderr)
    );

    fixture.install("octet-codemode", env!("CARGO_PKG_VERSION"));
    let current = fixture.run(&["extension", "update", "--all"]);
    assert!(current.status.success());
    assert!(String::from_utf8_lossy(&current.stdout).contains("octet-codemode is up to date"));

    fixture.install("octet-mcp", "0.10.1");
    let failed = fixture.run(&["extension", "update", "--all"]);
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(!failed.status.success());
    assert!(stderr.contains("Could not update octet-mcp"), "{stderr}");
    assert!(!stderr.contains("octet-codemode"), "{stderr}");
    let kept = fs::read_to_string(fixture.bundle("octet-mcp").join("extension.toml")).unwrap();
    assert!(kept.contains("=0.10.1"), "the old bundle stays in place");

    // Still running on this octet isn't the same as being up to date.
    fixture.install_for("octet-mcp", "0.10.1", ">=0.10.1, <99.0.0");
    let failed = fixture.run(&["extension", "update", "--all"]);
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(stderr.contains("Could not update octet-mcp"), "{stderr}");
}

#[test]
fn update_all_leaves_a_bundle_from_a_local_archive_alone() {
    let fixture = Fixture::new();
    fixture.install("octet-mcp", "0.10.1");
    fixture.mark_local("octet-mcp");
    let output = fixture.run(&["extension", "update", "--all"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    // Nothing was tried, so the unreachable release server is no failure.
    assert!(output.status.success(), "{stderr}");
    assert!(
        stdout.contains("octet-mcp was installed from a local archive")
            && stdout.contains("octet extension update octet-mcp"),
        "{stdout}"
    );
}

#[test]
fn an_unreadable_install_record_is_named_and_does_not_hold_up_the_others() {
    let fixture = Fixture::new();
    fixture.install("octet-codemode", env!("CARGO_PKG_VERSION"));
    fixture.install("octet-mcp", "0.10.1");
    fs::write(fixture.bundle("octet-mcp").join("install.json"), "{").unwrap();
    let output = fixture.run(&["extension", "update", "--all"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stdout}");
    assert!(stdout.contains("octet-codemode is up to date"), "{stdout}");
    assert!(
        stderr.contains("Could not update octet-mcp")
            && stderr.contains("octet extension install octet-mcp"),
        "{stderr}"
    );
}
