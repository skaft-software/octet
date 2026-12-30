//! Activation-only preparation of the shipped Pi adapter. Discovery/install
//! remain inert. The generated catalog lives outside the integrity-checked bundle
//! and is retained for this fleet only; no Pi or saved Octet configuration changes.
use super::lifecycle::PI_BRIDGE_EXTENSION_NAME;
use super::*;
use octet_agent::extension_process::{sanitized_subprocess_environment, ProcessGroupGuard};
use std::process::Stdio;
use tokio::io::AsyncReadExt;

/// Share the product's native subagent ownership with the Pi adapter for
/// package-attributed warnings. The process runtime independently enforces the
/// same withheld names; this environment value grants no tool authority.
pub(super) fn bind_tool_ownership(
    descriptor: &mut DiscoveredExtension,
    withheld: &BTreeMap<String, BTreeSet<String>>,
) {
    if descriptor.manifest.name == PI_BRIDGE_EXTENSION_NAME {
        descriptor.manifest.entrypoint.env.insert(
            "OCTET_PI_NATIVE_SUBAGENT_TOOLS".into(),
            serde_json::to_string(
                &withheld
                    .get(PI_BRIDGE_EXTENSION_NAME)
                    .cloned()
                    .unwrap_or_default(),
            )
            .expect("tool names serialize"),
        );
    }
}

pub(super) fn settings_binding(
    descriptor: &DiscoveredExtension,
    workspace: &Path,
    project_trusted: bool,
) -> Option<octet_agent::extension_process::PiSettingsConfig> {
    if descriptor.manifest.name != PI_BRIDGE_EXTENSION_NAME || !workspace.is_absolute() {
        return None;
    }
    let selected = ["OCTET_PI_AGENT_DIR", "PI_CODING_AGENT_DIR"]
        .into_iter()
        .find_map(|name| {
            descriptor
                .manifest
                .entrypoint
                .env
                .get(name)
                .map(std::ffi::OsString::from)
                .or_else(|| std::env::var_os(name))
        });
    let selected = match selected {
        Some(value) if value.is_empty() => return None,
        Some(value) => PathBuf::from(value),
        None => dirs::home_dir()?.join(".pi/agent"),
    };
    let absolute = if selected.is_absolute() {
        selected
    } else {
        workspace.join(selected)
    };
    let mut agent_dir = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                agent_dir.pop();
            }
            component => agent_dir.push(component.as_os_str()),
        }
    }
    Some(octet_agent::extension_process::PiSettingsConfig {
        workspace: workspace.to_path_buf(),
        agent_dir,
        project_trusted,
    })
}

/// The captured setup, or why it could not be loaded. The caller reports that
/// as a failed start: the adapter's process never runs, so nothing else would.
pub(super) fn prepare(
    descriptors: &mut [DiscoveredExtension],
    config: &Config,
    diagnostics: &mut Vec<String>,
) -> (Option<tempfile::TempDir>, Option<String>) {
    let Some(descriptor) = descriptors
        .iter_mut()
        .find(|descriptor| needs_preparation(descriptor, config))
    else {
        return (None, None);
    };
    let result = block_on_runtime(prepare_admitted(descriptor, config)).and_then(|result| result);
    let failure = result.as_ref().err().map(ToString::to_string);
    (finish_preparation(descriptor, result, diagnostics), failure)
}

pub(super) fn needs_preparation(descriptor: &DiscoveredExtension, config: &Config) -> bool {
    descriptor.manifest.name == PI_BRIDGE_EXTENSION_NAME
        && descriptor
            .manifest
            .entrypoint
            .env
            .get("OCTET_PI_AUTO_MIRROR")
            .is_some_and(|value| value == "1")
        && config.start_extension_processes
        && config.sandbox.process_execution_allowed()
        && descriptor
            .activation
            .start_decision(descriptor.source, config.workspace_trusted)
            == ExtensionStartDecision::Allowed
}

pub(super) fn finish_preparation(
    descriptor: &mut DiscoveredExtension,
    result: anyhow::Result<(tempfile::TempDir, ExtensionManifest)>,
    diagnostics: &mut Vec<String>,
) -> Option<tempfile::TempDir> {
    match result {
        Ok((directory, manifest)) => {
            // Keep the selected source and trust identity. Only the session's
            // captured entrypoint/catalog changes, never the installed manifest.
            let mut entrypoint = manifest.entrypoint;
            for name in ["OCTET_PI_AGENT_DIR", "PI_CODING_AGENT_DIR"] {
                if let Some(value) = descriptor.manifest.entrypoint.env.get(name) {
                    entrypoint.env.insert(name.into(), value.clone());
                }
            }
            // Pi Claude Code's provider resolves only these local executable and
            // configuration selectors. Keep them in the reviewed adapter
            // process; neither the native provider runtime nor tools inherit them.
            for name in [
                "PI_CLAUDE_CODE_COMMAND",
                "PI_CLAUDE_CODE_CONFIG_DIR",
                "PI_CLAUDE_CODE_POWERSHELL",
                "CLAUDE_CONFIG_DIR",
            ] {
                if let Some(value) = descriptor
                    .manifest
                    .entrypoint
                    .env
                    .get(name)
                    .cloned()
                    .or_else(|| std::env::var(name).ok())
                    .filter(|value| !value.is_empty())
                {
                    entrypoint.env.insert(name.into(), value);
                }
            }
            descriptor.manifest.entrypoint = entrypoint;
            descriptor.manifest.contributes = manifest.contributes;
            descriptor.manifest.capabilities = manifest.capabilities;
            Some(directory)
        }
        Err(error) => {
            diagnostics.push(format!("error: Pi setup mirror could not start: {error}"));
            // Do not start an empty bridge and falsely report a working mirror.
            descriptor.activation.enabled = false;
            None
        }
    }
}

pub(super) async fn prepare_admitted(
    descriptor: &DiscoveredExtension,
    config: &Config,
) -> anyhow::Result<(tempfile::TempDir, ExtensionManifest)> {
    let source = descriptor
        .manifest_path
        .parent()
        .context("Pi bundle has no directory")?;
    let directory = tempfile::Builder::new()
        .prefix("octet-pi-mirror-")
        .tempdir()?;
    let output = directory.path().join(PI_BRIDGE_EXTENSION_NAME);
    let script = source.join("auto-configure.mjs");
    // Discovery canonicalizes extension roots. Node's main-script loader fails
    // on the resulting `\\?\` prefix with "EISDIR ... lstat 'C:'".
    // The script reads the workspace from its cwd, which needs the same treatment.
    #[cfg(windows)]
    let script = PathBuf::from(crate::presentation::tool_display::human_path(&script));
    #[cfg(windows)]
    let workspace = PathBuf::from(crate::presentation::tool_display::human_path(
        &config.workspace,
    ));
    #[cfg(not(windows))]
    let workspace = config.workspace.clone();
    let mut command = tokio::process::Command::new(&descriptor.manifest.entrypoint.command);
    command
        .arg(script)
        .arg(&output)
        .arg(config.workspace_trusted.to_string())
        .current_dir(&workspace)
        .env_clear()
        .envs(sanitized_subprocess_environment())
        .envs(&descriptor.manifest.entrypoint.env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // The Pi location is configuration, not credentials. Pass only these named
    // selectors; do not inherit API keys or the complete parent environment.
    for name in ["OCTET_PI_AGENT_DIR", "PI_CODING_AGENT_DIR"] {
        if !descriptor.manifest.entrypoint.env.contains_key(name) {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
    }
    #[cfg(unix)]
    octet_agent::extension_process::start_in_own_session(&mut command);
    #[cfg(windows)]
    let launch = octet_agent::extension_process::WindowsProcessLaunch::extension(&mut command)?;
    let mut child = command
        .spawn()
        .context("Pi compatibility requires Node 22.19+ on PATH")?;
    #[cfg(not(windows))]
    let _group = ProcessGroupGuard::bash(child.id());
    #[cfg(windows)]
    let _group: ProcessGroupGuard = launch.register(&child)?;
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    async fn capture(stream: impl tokio::io::AsyncRead + Unpin) -> anyhow::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        stream.take(65537).read_to_end(&mut bytes).await?;
        anyhow::ensure!(
            bytes.len() <= 65536,
            "Pi mirror preparation output exceeded 64 KiB"
        );
        Ok(bytes)
    }
    let (status, _, errors) = tokio::time::timeout(Duration::from_secs(180), async {
        tokio::try_join!(
            async { Ok::<_, anyhow::Error>(child.wait().await?) },
            capture(stdout),
            capture(stderr)
        )
    })
    .await
    .context("Pi mirror preparation exceeded 180 seconds")??;
    anyhow::ensure!(status.success(), "{}", String::from_utf8_lossy(&errors));
    let text =
        octet_agent::secure_fs::read_regular_file_bounded(&output.join("extension.toml"), 65536)?;
    let manifest = ExtensionManifest::parse(std::str::from_utf8(&text)?)?;
    anyhow::ensure!(
        manifest.name == PI_BRIDGE_EXTENSION_NAME,
        "Pi mirror returned a different extension"
    );
    // The shipped manifest declares the envelope accepted by enabling it. A
    // capture may narrow it, but cannot acquire provider secrets or new grants.
    anyhow::ensure!(
        manifest
            .capabilities
            .builtin_tool_overrides
            .iter()
            .all(|name| descriptor
                .manifest
                .capabilities
                .builtin_tool_overrides
                .contains(name))
            && !manifest.capabilities.provider_credentials,
        "Pi mirror exceeded its declared capability envelope"
    );
    Ok((directory, manifest))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn descriptor() -> DiscoveredExtension {
        DiscoveredExtension {
            manifest: ExtensionManifest::parse(
                "name = \"octet-pi-compat\"\nversion = \"0.1.0\"\napi_version = \"0.4\"\n[entrypoint]\ncommand = \"node\"\n",
            ).unwrap(),
            manifest_path: PathBuf::from("/reviewed/extension.toml"),
            source: ExtensionSource::Explicit,
            activation: octet_agent::extension_process::ExtensionActivation {
                enabled: true,
                trust: ExtensionTrust::Trusted,
            },
        }
    }

    /// Discovery canonicalizes extension roots, which on Windows spells them
    /// `\\?\C:\...`. Node cannot load a main script named that way.
    #[tokio::test]
    async fn mirror_preparation_runs_from_a_canonical_extension_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::write(
            root.join("auto-configure.mjs"),
            r#"import { mkdirSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
const [output] = process.argv.slice(2);
mkdirSync(output, { recursive: true });
writeFileSync(join(output, 'extension.toml'),
  'name = "octet-pi-compat"\nversion = "0.1.0"\napi_version = "0.4"\n[entrypoint]\ncommand = "node"\n');
"#,
        )
        .unwrap();
        let mut descriptor = descriptor();
        descriptor.manifest_path = root.join("extension.toml");
        // A booted app needs owner-only private storage, which Windows CI
        // temp directories do not satisfy; preparation reads only the config.
        let config = crate::compaction::tests::config_for_estimate(&root);
        let (_directory, manifest) = prepare_admitted(&descriptor, &config).await.unwrap();
        assert_eq!(manifest.name, PI_BRIDGE_EXTENSION_NAME);
    }

    #[test]
    fn pi_settings_binding_uses_native_named_selector_and_exact_workspace_trust() {
        let mut descriptor = descriptor();
        descriptor
            .manifest
            .entrypoint
            .env
            .insert("OCTET_PI_AGENT_DIR".into(), "../selected".into());
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        descriptor.manifest.entrypoint.env.insert(
            "PI_CODING_AGENT_DIR".into(),
            root.join("secondary").to_string_lossy().into_owned(),
        );
        let workspace = root.join("workspace");
        let binding = settings_binding(&descriptor, &workspace, false).unwrap();
        assert_eq!(binding.agent_dir, root.join("selected"));
        assert_eq!(binding.workspace, workspace);
        assert!(!binding.project_trusted);
        assert!(
            settings_binding(&descriptor, &workspace, true)
                .unwrap()
                .project_trusted
        );
        descriptor.manifest.name = "foreign-extension".into();
        assert!(settings_binding(&descriptor, &workspace, true).is_none());
    }

    #[test]
    fn pi_settings_binding_survives_native_mirror_preparation_without_extra_environment() {
        let mut descriptor = descriptor();
        let root = tempfile::tempdir().unwrap();
        let selected = root.path().canonicalize().unwrap().join("selected");
        descriptor.manifest.entrypoint.env.insert(
            "OCTET_PI_AGENT_DIR".into(),
            selected.to_string_lossy().into_owned(),
        );
        descriptor
            .manifest
            .entrypoint
            .env
            .insert("UNRELATED".into(), "not-forwarded".into());
        descriptor
            .manifest
            .entrypoint
            .env
            .insert("PI_CLAUDE_CODE_COMMAND".into(), "/reviewed/fixture".into());
        let mut prepared = descriptor.manifest.clone();
        prepared.entrypoint.env.clear();
        prepared
            .entrypoint
            .env
            .insert("OCTET_PI_COMPAT_CACHE".into(), "/cache".into());
        let mut diagnostics = Vec::new();
        let directory = finish_preparation(
            &mut descriptor,
            Ok((tempfile::tempdir().unwrap(), prepared)),
            &mut diagnostics,
        );
        assert!(directory.is_some());
        assert!(diagnostics.is_empty());
        assert_eq!(
            descriptor
                .manifest
                .entrypoint
                .env
                .get("OCTET_PI_AGENT_DIR")
                .unwrap(),
            &selected.to_string_lossy()
        );
        assert!(!descriptor.manifest.entrypoint.env.contains_key("UNRELATED"));
        assert_eq!(
            descriptor.manifest.entrypoint.env["PI_CLAUDE_CODE_COMMAND"],
            "/reviewed/fixture"
        );
        assert_eq!(
            settings_binding(&descriptor, selected.parent().unwrap(), false)
                .unwrap()
                .agent_dir,
            selected
        );
    }
}
