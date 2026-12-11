//! Real CLI regression: `--list-models` and `doctor` see models that an enabled
//! extension registers as a provider, as Pi lists models only after its runtime
//! binds extensions (pi packages/coding-agent/src/main.ts, `listModels`).
//! Requires the checked-in Pi adapter's Node dependencies; no inference runs.
#![cfg(unix)]

use std::process::{Output, Stdio};
use std::time::Duration;

use tokio::process::Command;

async fn octet(
    home: &std::path::Path,
    workspace: &std::path::Path,
    extensions: &std::path::Path,
    args: &[&str],
) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_octet"));
    command
        .current_dir(workspace)
        .env_clear()
        .env("HOME", home)
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("PWD", workspace)
        .env("TERM", "dumb")
        .env("LANG", "C.UTF-8")
        .env("PI_OFFLINE", "1")
        .args(["--offline", "--no-context-files", "--color", "never"])
        .arg("--workspace")
        .arg(workspace)
        .arg("--extension-dir")
        .arg(extensions)
        .args(["--enable-extension", "octet-pi-compat"])
        .args(["--trust-extension", "octet-pi-compat"])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    tokio::time::timeout(Duration::from_secs(30), command.output())
        .await
        .expect("bounded invocation")
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_models_and_doctor_include_extension_provider_models() {
    let root = tempfile::tempdir().unwrap();
    let root_path = root.path().canonicalize().unwrap();
    let home = root_path.join("home");
    let workspace = root_path.join("workspace");
    let extensions = root_path.join("extensions");
    std::fs::create_dir_all(home.join(".octet")).unwrap();
    std::fs::create_dir_all(workspace.join(".pi")).unwrap();
    std::fs::write(workspace.join(".pi/settings.json"), "{}").unwrap();
    let entry = root_path.join("provider.mjs");
    std::fs::write(
        &entry,
        r#"export default pi => {
  pi.registerProvider('probe-ext', {
    baseUrl: 'http://127.0.0.1:9/', api: 'openai-completions', apiKey: 'probe-listing-key',
    models: [{ id: 'probe-model', name: 'Probe model', reasoning: false,
      input: ['text'], cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0},
      contextWindow: 8192, maxTokens: 1024 }],
    streamSimple: async function* () { throw new Error('listing must not infer'); },
  });
};
"#,
    )
    .unwrap();
    let adapter = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../extensions/octet-pi-compat")
        .canonicalize()
        .unwrap();
    let configured = Command::new("node")
        .arg(adapter.join("configure.mjs"))
        .args(["--reviewed", "--output"])
        .arg(extensions.join("octet-pi-compat"))
        .arg(&entry)
        .current_dir(&workspace)
        .env("PI_OFFLINE", "1")
        .kill_on_drop(true)
        .output()
        .await
        .expect("Node and adapter dependencies are required");
    assert!(
        configured.status.success(),
        "{}",
        String::from_utf8_lossy(&configured.stderr)
    );

    let listed = octet(&home, &workspace, &extensions, &["--list-models", "probe"]).await;
    let stdout = String::from_utf8_lossy(&listed.stdout);
    let stderr = String::from_utf8_lossy(&listed.stderr);
    assert!(listed.status.success(), "stdout={stdout} stderr={stderr}");
    let row = stdout
        .lines()
        .find(|line| line.contains("probe-model"))
        .unwrap_or_else(|| panic!("extension model missing from --list-models: {stdout} {stderr}"));
    assert!(
        row.starts_with("probe-ext"),
        "the row names the extension's provider, not a generated endpoint: {row}"
    );
    assert!(
        !stdout.contains("probe-listing-key") && !stderr.contains("probe-listing-key"),
        "credentials never reach listing output"
    );

    let doctor = octet(
        &home,
        &workspace,
        &extensions,
        &["--model", "probe-ext/probe-model", "doctor"],
    )
    .await;
    let stdout = String::from_utf8_lossy(&doctor.stdout);
    let stderr = String::from_utf8_lossy(&doctor.stderr);
    assert!(doctor.status.success(), "stdout={stdout} stderr={stderr}");
    assert!(
        stdout.contains("selected model: probe-ext/probe-model"),
        "doctor names the extension model as the picker does: {stdout}"
    );
    assert!(stdout.contains("result: PASS"), "{stdout}");
}
