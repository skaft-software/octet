//! Platform-independent bash tool argument validation.
//!
//! The shell implementation is cfg-split, but the timeout aliases are parsed
//! and validated before any platform code runs, so their contract belongs in a
//! test module that both the Unix and Windows jobs execute.
use super::*;
use crate::sandbox::SandboxConfig;
use serde_json::json;
use std::path::PathBuf;

struct Fixture {
    _dir: tempfile::TempDir,
    workspace: PathBuf,
    sandbox: SandboxConfig,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().canonicalize().unwrap();
    let mut sandbox = SandboxConfig::new(&workspace);
    sandbox.allow_process = true;
    sandbox.allow_shell = true;
    Fixture {
        _dir: dir,
        workspace,
        sandbox,
    }
}

impl Fixture {
    fn ctx(&self) -> ToolContext<'_> {
        ToolContext {
            workspace: &self.workspace,
            sandbox: &self.sandbox,
            execution_scope: "bash-argument-test",
            resource_owner: "bash-argument-test",
            active_skills: &[],
            registered_tools: &[],
            progress: ToolProgressSink::null(),
            cancellation: Default::default(),
        }
    }
}

#[test]
fn matching_timeout_aliases_are_accepted_and_conflicts_are_rejected() {
    let f = fixture();
    assert_eq!(
        BashTool
            .effect(
                &json!({"command": "echo ok", "timeout": 10, "timeout_ms": 10_000}),
                &f.ctx(),
            )
            .unwrap(),
        ToolEffect::HostProcess
    );

    let error = BashTool
        .effect(
            &json!({"command": "echo ok", "timeout": 10, "timeout_ms": 1}),
            &f.ctx(),
        )
        .unwrap_err();
    assert!(
        error.message.contains("must describe the same duration"),
        "{}",
        error.message
    );
}
