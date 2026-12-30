//! Process-boundary coverage for the additive invocation options (parity rows
//! 5.1, 5.2, 5.3, 5.4, 5.5, 5.6, 5.7, 5.8 and roadmap #180).
//!
//! Every test owns an isolated HOME/workspace/session directory and talks only
//! to a loopback fixture on 127.0.0.1. No credentials, no ambient provider
//! state, and no network discovery are involved.

use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

#[test]
fn no_skills_suppresses_discovery_but_keeps_explicit_roots() {
    let api = LoopbackApi::start();
    let fixture = Fixture::new(Some(&api.url));
    let project = fixture.workspace.join(".octet/skills/implicit-probe");
    let explicit = fixture.workspace.join("explicit-probe");
    for (dir, id) in [(&project, "implicit-probe"), (&explicit, "explicit-probe")] {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {id}\ndescription: Test skill.\n---\nFixture skill.\n"),
        )
        .unwrap();
    }
    for (no_skills, implicit_visible) in [(false, true), (true, false)] {
        let mut args = vec![
            "--workspace-trusted",
            "--mode",
            "rpc",
            "--model",
            "custom/probe",
            "--skill-dir",
            explicit.to_str().unwrap(),
        ];
        if no_skills {
            args.push("--no-skills");
        }
        let output = fixture.run_with_stdin(&args, "{\"type\":\"get_commands\"}\n");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(
            output.status.success(),
            "{:?}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(stdout.contains("skill:explicit-probe"), "{stdout}");
        assert_eq!(
            stdout.contains("skill:implicit-probe"),
            implicit_visible,
            "{stdout}"
        );
    }
}

#[test]
fn rpc_session_commands_export_and_branch_without_spending_tokens() {
    let api = LoopbackApi::start();
    let fixture = Fixture::new(Some(&api.url));
    let source = fixture.workspace.join("pi.jsonl");
    std::fs::write(
        &source,
        include_bytes!("../src/session_commands/import/fixtures/pi-1.5.2-chat.jsonl"),
    )
    .unwrap();
    let output_path = fixture.workspace.join("export.html");
    let commands = [
        serde_json::json!({"id":"before","type":"get_state"}),
        serde_json::json!({"id":"messages","type":"get_fork_messages"}),
        serde_json::json!({"id":"export","type":"export_html","outputPath":output_path}),
        serde_json::json!({"id":"clone","type":"clone"}),
        serde_json::json!({"id":"after","type":"get_state"}),
        serde_json::json!({"id":"bad","type":"fork","entryId":"missing"}),
        serde_json::json!({"id":"fork","type":"fork","entryId":"aa126e86"}),
        serde_json::json!({"id":"forked","type":"get_messages"}),
    ];
    let input = commands
        .iter()
        .map(|value| format!("{value}\n"))
        .collect::<String>();
    let output = fixture.run_with_stdin(
        &[
            "--mode",
            "rpc",
            "--session",
            source.to_str().unwrap(),
            "--model",
            "custom/probe",
        ],
        &input,
    );
    let records: Vec<serde_json::Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let response = |id: &str| records.iter().find(|record| record["id"] == id).unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    for id in ["messages", "export", "clone", "after", "fork", "forked"] {
        assert_eq!(response(id)["success"], true, "{}", response(id));
    }
    assert_eq!(
        response("messages")["data"]["messages"][0]["entryId"],
        "aa126e86"
    );
    assert!(std::fs::read_to_string(output_path)
        .unwrap()
        .contains("Loopback fixture answer."));
    assert_ne!(
        response("before")["data"]["sessionId"],
        response("after")["data"]["sessionId"]
    );
    assert_eq!(response("bad")["success"], false);
    assert_eq!(
        response("fork")["data"]["text"],
        "Loopback migration fixture."
    );
    assert_eq!(
        response("forked")["data"]["messages"],
        serde_json::json!([])
    );
    assert!(api.requests.lock().unwrap().is_empty());
}

#[test]
fn rpc_clear_queue_reports_only_removed_input() {
    let api = LoopbackApi::start();
    let fixture = Fixture::new(Some(&api.url));
    let output = fixture.run_with_stdin(&["--mode","rpc","--model","custom/probe"],
        "{\"type\":\"steer\",\"message\":\"old steering\"}\n{\"type\":\"follow_up\",\"message\":\"old follow-up\"}\n{\"type\":\"clear_queue\",\"id\":\"clear\"}\n{\"type\":\"get_state\",\"id\":\"state\"}\n");
    let records: Vec<serde_json::Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let clear = records
        .iter()
        .find(|record| record["id"] == "clear")
        .unwrap();
    assert_eq!(clear["success"], true, "{clear}");
    assert_eq!(
        clear["data"],
        serde_json::json!({"steering":["old steering"],"followUp":["old follow-up"]})
    );
    assert_eq!(
        records
            .iter()
            .find(|record| record["id"] == "state")
            .unwrap()["data"]["pendingMessageCount"],
        0
    );
    assert!(api.requests.lock().unwrap().is_empty());
}

#[test]
fn pi_transcript_only_import_archives_responses_without_replay_state() {
    let fixture = Fixture::new(None);
    let source = fixture.workspace.join("pi.jsonl");
    let html = fixture.workspace.join("transcript.html");
    let original = include_str!("../src/session_commands/import/fixtures/pi-1.5.2-chat.jsonl")
        .replace("openai-completions", "openai-responses")
        .replace("\"text\":\"Loopback fixture answer.\"", "\"text\":\"Loopback fixture answer. sk-syntheticsecret123456 <script>fake()</script>\",\"textSignature\":\"OPAQUE_ONLY\"");
    std::fs::write(&source, &original).unwrap();
    let strict = fixture.run(&["sessions", "import", source.to_str().unwrap()]);
    assert!(
        !strict.status.success(),
        "strict import must not claim Responses replay"
    );
    let args = [
        "sessions",
        "import",
        source.to_str().unwrap(),
        "--transcript-only",
        html.to_str().unwrap(),
    ];
    let archived = fixture.run(&args);
    assert!(
        archived.status.success(),
        "{}",
        String::from_utf8_lossy(&archived.stderr)
    );
    let text = std::fs::read_to_string(&html).unwrap();
    assert!(
        text.contains("Loopback fixture answer.") && text.contains("Loopback migration fixture.")
    );
    assert!(text.contains("not resumable") && !text.contains("<script>"));
    assert!(!text.contains("sk-syntheticsecret123456") && !text.contains("OPAQUE_ONLY"));
    assert!(
        !text.contains("toolsAdded"),
        "omit foreign tool declarations"
    );
    assert_eq!(std::fs::read_to_string(&source).unwrap(), original);
    assert!(
        !fixture.run(&args).status.success(),
        "never overwrite the archive"
    );
    let sessions = fixture.run(&["sessions", "list"]);
    assert!(!String::from_utf8_lossy(&sessions.stdout).contains("import-"));
}

const ASSISTANT_TEXT: &str = "fixture response done";

const SSE_BODY: &str = concat!(
    "data: {\"id\":\"fixture\",\"model\":\"probe\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"fixture response done\"},\"finish_reason\":null}]}\n\n",
    "data: {\"id\":\"fixture\",\"model\":\"probe\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1,\"total_tokens\":2}}\n\n",
    "data: [DONE]\n\n",
);

/// One loopback OpenAI-compatible endpoint. It answers `/v1/models` with exactly
/// the declared inventory and every chat completion with one streaming turn, and
/// it records each request body for assertion.
struct LoopbackApi {
    url: String,
    requests: Arc<Mutex<Vec<serde_json::Value>>>,
    /// Inventory served for any `*/models` discovery request.
    discovery_body: Arc<Mutex<serde_json::Value>>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl LoopbackApi {
    fn start() -> Self {
        Self::with_base_path("/v1/")
    }

    /// A provider whose discovery is sparse: the inventory returns identifiers
    /// only, exactly like DeepSeek's `GET /models`, and the request paths are
    /// rooted at the base URL rather than `/v1/`.
    fn start_sparse_inventory(provider_body: serde_json::Value) -> Self {
        let server = Self::with_base_path("/");
        *server.discovery_body.lock().unwrap() = provider_body;
        server
    }

    fn with_base_path(base_path: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("loopback listener");
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let url = format!("http://{}{base_path}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let discovery_body = Arc::new(Mutex::new(serde_json::json!({
            "data": [{"id": "probe"}, {"id": "alpha-model"}]
        })));
        let served_discovery = discovery_body.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let worker = thread::spawn(move || {
            while !stopped.load(Ordering::SeqCst) {
                let mut socket = match listener.accept() {
                    Ok((socket, _)) => socket,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(error) => panic!("loopback accept: {error}"),
                };
                socket.set_nonblocking(false).expect("blocking socket");
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .expect("read timeout");
                let mut request = Vec::new();
                let header_end = loop {
                    let mut bytes = [0; 1024];
                    let read = match socket.read(&mut bytes) {
                        Ok(0) => break 0,
                        Ok(read) => read,
                        Err(_) => break 0,
                    };
                    request.extend_from_slice(&bytes[..read]);
                    assert!(request.len() <= 256 * 1024, "bounded loopback request");
                    if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        break end + 4;
                    }
                };
                if header_end == 0 {
                    continue;
                }
                let headers = String::from_utf8_lossy(&request[..header_end]).to_string();
                let length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                while request.len() < header_end + length {
                    let mut bytes = [0; 1024];
                    let read = socket.read(&mut bytes).expect("request body");
                    assert!(read > 0, "request body ended early");
                    request.extend_from_slice(&bytes[..read]);
                }
                if length > 0 {
                    if let Ok(body) = serde_json::from_slice::<serde_json::Value>(
                        &request[header_end..header_end + length],
                    ) {
                        recorded.lock().unwrap().push(body);
                    }
                }
                let (content_type, body): (&str, String) =
                    if headers.starts_with("GET ") && headers.contains("/models ") {
                        (
                            "application/json",
                            served_discovery.lock().unwrap().to_string(),
                        )
                    } else {
                        ("text/event-stream", SSE_BODY.to_owned())
                    };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                if socket.write_all(response.as_bytes()).is_err() {
                    continue;
                }
                let _ = socket.flush();
            }
        });
        Self {
            url,
            requests,
            discovery_body,
            stop,
            worker: Some(worker),
        }
    }

    fn chat_requests(&self) -> Vec<serde_json::Value> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request["messages"].is_array())
            .cloned()
            .collect()
    }
}

impl Drop for LoopbackApi {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn last_user_text(request: &serde_json::Value) -> String {
    request["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .rev()
        .find(|message| message["role"] == "user")
        .map(|message| match &message["content"] {
            serde_json::Value::String(text) => text.clone(),
            other => other.to_string(),
        })
        .unwrap_or_default()
}

struct Fixture {
    _root: tempfile::TempDir,
    home: PathBuf,
    workspace: PathBuf,
    sessions: PathBuf,
    // Only read on Windows, where TMP/TEMP are redirected into the fixture.
    #[cfg_attr(not(windows), allow(dead_code))]
    tmp: PathBuf,
}

impl Fixture {
    fn new(api: Option<&str>) -> Self {
        let root = tempfile::tempdir().expect("fixture tempdir");
        let canonical = root.path().canonicalize().expect("canonical fixture root");
        let home = canonical.join("home");
        let workspace = canonical.join("workspace");
        let sessions = canonical.join("sessions");
        let tmp = canonical.join("tmp");
        std::fs::create_dir_all(home.join(".octet/credentials")).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&tmp).unwrap();
        if let Some(url) = api {
            let record = serde_json::json!({
                "base_url": url,
                "api_key": "",
                "api_name": "probe",
                "headers": [],
                "auto_discover": false,
                "models": [
                    {"api_name": "probe", "context_window": 32768},
                    {"api_name": "alpha-model", "context_window": 32768},
                    {"api_name": "vision-probe", "context_window": 32768, "vision": true},
                ],
            });
            let credential = home.join(".octet/credentials/custom.json");
            std::fs::write(&credential, record.to_string()).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mut permissions = std::fs::metadata(&credential).unwrap().permissions();
                permissions.set_mode(0o600);
                std::fs::set_permissions(&credential, permissions).unwrap();
            }
        }
        Self {
            _root: root,
            home,
            workspace,
            sessions,
            tmp,
        }
    }

    /// Write a synthetic, non-localhost OpenAI Codex subscription credential
    /// into the isolated HOME so the catalog really carries Codex models. No
    /// network access is involved: the credential only unlocks the checked-in
    /// fallback inventory while `--offline` is in force.
    fn write_codex_credential(&self, plan: &str) {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine as _;

        let payload = serde_json::json!({
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acct_fixture",
                "chatgpt_plan_type": plan,
                "localhost": false
            }
        });
        let access = format!(
            "h.{}.s",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap())
        );
        let bytes = serde_json::to_vec(&serde_json::json!({
            "tokens": {
                "access_token": access,
                "refresh_token": "refresh",
                "account_id": "acct_fixture"
            },
            "expires_at": u64::MAX
        }))
        .unwrap();
        let path = self.home.join(".octet/credentials/codex.json");
        std::fs::write(&path, bytes).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mut permissions = std::fs::metadata(&path).unwrap().permissions();
            permissions.set_mode(0o600);
            std::fs::set_permissions(&path, permissions).unwrap();
        }
    }

    fn command(&self) -> Command {
        self.command_inner(true)
    }

    /// The same isolated environment without `--offline`, for the cases that
    /// must exercise a provider's live discovery against a loopback endpoint.
    fn command_online(&self) -> Command {
        self.command_inner(false)
    }

    fn command_inner(&self, offline: bool) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_octet"));
        command
            .current_dir(&self.workspace)
            .env_clear()
            .env("HOME", &self.home)
            .env("PATH", "/usr/bin:/bin")
            .env("PWD", &self.workspace)
            .env("TERM", "dumb")
            .env("LANG", "C.UTF-8");
        // `env_clear` removes what Windows children need to function:
        // Winsock/DNS requires `SYSTEMROOT`, and temp files require
        // `TEMP`/`TMP` (without them `tempfile` falls back to an
        // unwritable system directory). Home redirection itself is a
        // separate product gap: `dirs` resolves through the shell on
        // Windows, so no environment variable isolates the profile.
        #[cfg(windows)]
        {
            command.env("TMP", &self.tmp).env("TEMP", &self.tmp);
            for key in ["SYSTEMROOT", "WINDIR"] {
                if let Some(value) = std::env::var_os(key) {
                    command.env(key, value);
                }
            }
        }
        if offline {
            command.arg("--offline");
        }
        command
            .args(["--no-context-files", "--no-tools"])
            .arg("--workspace")
            .arg(&self.workspace)
            .arg("--session-dir")
            .arg(&self.sessions)
            .args(["--color", "never"]);
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command()
            .args(args)
            .stdin(Stdio::null())
            .output()
            .expect("run isolated octet")
    }

    fn run_with_stdin(&self, args: &[&str], stdin: &str) -> Output {
        let mut command = self.command();
        command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("spawn isolated octet");
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        child.wait_with_output().expect("collect isolated octet")
    }
}

fn stdout_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// The workspace-scoped session directory is a hash of the workspace path, so
/// locate the transcript by name instead of assuming a flat layout.
fn session_transcript(fixture: &Fixture, id: &str) -> Option<PathBuf> {
    fn walk(directory: &std::path::Path, id: &str) -> Option<PathBuf> {
        for entry in std::fs::read_dir(directory).ok()?.filter_map(Result::ok) {
            let path = entry.path();
            if path.is_dir() {
                if let Some(found) = walk(&path, id) {
                    return Some(found);
                }
            } else if path.file_name().and_then(|name| name.to_str())
                == Some(&format!("{id}.jsonl"))
            {
                return Some(path);
            }
        }
        None
    }
    walk(&fixture.sessions, id)
}

fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "octet failed: status={:?} stdout={} stderr={}",
        output.status,
        stdout_of(output),
        stderr_of(output)
    );
}

/// 5.1 — `--mode json` writes a session-header-first, delta-only JSONL stream and
/// runs every positional prompt sequentially.
#[test]
fn json_mode_streams_a_session_header_first_delta_only_event_sequence() {
    let api = LoopbackApi::start();
    let fixture = Fixture::new(Some(&api.url));
    let output = fixture.run(&[
        "--model",
        "custom/probe",
        "--mode",
        "json",
        "first prompt",
        "second prompt",
    ]);
    assert_success(&output);
    let stdout = stdout_of(&output);
    let events = stdout
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("JSONL event"))
        .collect::<Vec<_>>();

    assert_eq!(
        events[0]["type"], "session",
        "the session header must be the first JSONL record"
    );
    assert_eq!(events[0]["format"], "octet-json-events");
    let types = events
        .iter()
        .map(|event| event["type"].as_str().unwrap_or_default().to_owned())
        .collect::<Vec<_>>();
    for expected in [
        "agent_start",
        "turn_start",
        "message_start",
        "message_end",
        "provider_inference",
        "agent_end",
    ] {
        assert!(
            types.contains(&expected.to_owned()),
            "missing {expected} in {types:?}"
        );
    }
    for event in &events {
        if event["type"] == "provider_inference" {
            assert_eq!(event["metrics"]["client"]["scope"], "request");
            assert!(event["metrics"]["client"]["elapsed_ns"].is_u64());
            assert_eq!(event["metrics"]["server_unavailable"], "not_reported");
        }
        if event["type"] == "message_update" {
            assert!(
                event.get("message").is_none(),
                "JSON mode must not repeat cumulative snapshots: {event}"
            );
            assert!(
                event["assistantMessageEvent"].get("partial").is_none(),
                "delta records must not embed the partial message: {event}"
            );
        }
    }
    assert!(
        stdout.contains(ASSISTANT_TEXT),
        "assistant text must be streamed"
    );
    assert_eq!(
        api.chat_requests().len(),
        2,
        "both sequential prompts must be submitted"
    );
}

/// 5.5 and 5.6 — piped stdin, `@file` expansion and the remaining positional
/// prompts share the first request, and later prompts run in order.
#[test]
fn piped_stdin_and_files_join_the_first_prompt_before_the_remaining_prompts() {
    let api = LoopbackApi::start();
    let fixture = Fixture::new(Some(&api.url));
    std::fs::write(fixture.workspace.join("context.txt"), "file context body\n").unwrap();
    let output = fixture.run_with_stdin(
        &[
            "--model",
            "custom/probe",
            "--print",
            "@context.txt",
            "first prompt",
            "second prompt",
        ],
        "piped stdin body\n",
    );
    assert_success(&output);
    assert!(
        stdout_of(&output).contains(ASSISTANT_TEXT),
        "print mode still streams the assistant turn: {}",
        stdout_of(&output)
    );
    let requests = api.chat_requests();
    assert_eq!(requests.len(), 2, "one request per sequential prompt");
    let first = last_user_text(&requests[0]);
    assert!(
        first.contains("piped stdin body"),
        "piped stdin reached the model: {first}"
    );
    assert!(
        first.contains("file context body"),
        "@file content reached the model: {first}"
    );
    assert!(
        first.contains("<file name="),
        "@file is wrapped as an explicit file part: {first}"
    );
    assert!(
        first.ends_with("first prompt"),
        "the first positional prompt joins it: {first}"
    );
    assert_eq!(last_user_text(&requests[1]), "second prompt");
}

/// 5.2 — `--list-models` is credential-filtered, sorted, and accepts an optional
/// fuzzy search.
#[test]
fn list_models_lists_the_credential_scoped_catalog_and_filters_by_search() {
    let api = LoopbackApi::start();
    let fixture = Fixture::new(Some(&api.url));
    let all = fixture.run(&["--list-models"]);
    assert_success(&all);
    let listing = stdout_of(&all);
    assert!(
        listing
            .lines()
            .next()
            .unwrap_or_default()
            .contains("PROVIDER"),
        "listing header: {listing}"
    );
    assert!(
        listing.contains("probe") && listing.contains("alpha-model"),
        "listing: {listing}"
    );
    let probe_index = listing.find("custom/probe").unwrap();
    let alpha_index = listing.find("custom/alpha-model").unwrap();
    assert!(
        alpha_index < probe_index,
        "listing must be sorted ascending: {listing}"
    );

    let filtered = fixture.run(&["--list-models", "alphamod"]);
    assert_success(&filtered);
    let filtered = stdout_of(&filtered);
    assert!(filtered.contains("alpha-model"), "fuzzy search: {filtered}");
    assert!(
        !filtered.contains("custom/probe"),
        "search must filter: {filtered}"
    );

    let empty = fixture.run(&["--list-models", "no-such-model"]);
    assert_success(&empty);
    assert_eq!(stdout_of(&empty).trim(), "No matching available models.");
}

/// `doctor` never starts an extension, so it can't call its model missing.
#[test]
fn doctor_does_not_fail_a_model_that_an_extension_may_add() {
    let api = LoopbackApi::start();
    let fixture = Fixture::new(Some(&api.url));
    let unknown = ["--model", "claude-code/some-model", "doctor"];
    let without = fixture.run(&unknown);
    assert!(!without.status.success(), "{}", stdout_of(&without));

    let extension = fixture.workspace.join("extensions/adds-models");
    std::fs::create_dir_all(&extension).unwrap();
    std::fs::write(
        extension.join("extension.toml"),
        "name = \"adds-models\"\nversion = \"0.1.0\"\napi_version = \"0.4\"\n\
         [entrypoint]\ncommand = \"must-not-run\"\n[contributes]\nproviders = true\n",
    )
    .unwrap();
    let mut args = vec![
        "--extension-dir",
        "extensions",
        "--enable-extension",
        "adds-models",
        "--trust-extension",
        "adds-models",
    ];
    args.extend(unknown);
    let with = fixture.run(&args);
    let report = stdout_of(&with);
    assert!(with.status.success(), "{report}\n{}", stderr_of(&with));
    assert!(
        report.contains("extensions that can add models: adds-models"),
        "{report}"
    );
    assert!(
        report.contains("claude-code/some-model is not built in"),
        "{report}"
    );
    // A mistyped model looks the same from here, so this is not a clean pass.
    assert!(
        report.contains("result: PASS, but models from extensions were not checked"),
        "{report}"
    );
}

/// 5.3 — `--session-id` is exact project identity and creates a missing session;
/// `--name` trims and rejects an empty name.
#[test]
fn session_id_creates_the_exact_session_and_name_trims_or_rejects_empty() {
    let api = LoopbackApi::start();
    let fixture = Fixture::new(Some(&api.url));
    let run = fixture.run(&[
        "--model",
        "custom/probe",
        "--print",
        "--session-id",
        "review-1",
        "--name",
        "  Release review  ",
        "hello",
    ]);
    assert_success(&run);
    assert!(
        session_transcript(&fixture, "review-1").is_some(),
        "the exact session id must create its transcript"
    );

    let inspect = fixture.run(&["sessions", "inspect", "review-1"]);
    assert_success(&inspect);
    assert!(
        stdout_of(&inspect).contains("Name: Release review"),
        "the trimmed name must be persisted: {}",
        stdout_of(&inspect)
    );

    let empty = fixture.run(&[
        "--model",
        "custom/probe",
        "--print",
        "--name",
        "   ",
        "hello",
    ]);
    assert!(!empty.status.success(), "an empty name must fail");
    assert!(
        stderr_of(&empty).contains("--name requires a non-empty name"),
        "empty name diagnostic: {}",
        stderr_of(&empty)
    );
}

#[test]
fn standalone_name_uses_the_allocated_session_id_without_orphaning_a_transcript() {
    let api = LoopbackApi::start();
    let fixture = Fixture::new(Some(&api.url));
    let run = fixture.run(&[
        "--model",
        "custom/probe",
        "--print",
        "--name",
        "Standalone name",
        "hello",
    ]);
    assert_success(&run);
    let list = fixture.run(&["sessions", "list"]);
    assert_success(&list);
    assert!(
        stdout_of(&list).contains("Standalone name"),
        "{}",
        stdout_of(&list)
    );
    assert_eq!(session_transcripts(&fixture).len(), 1);
}

/// Every file named `name` under the isolated session root.
fn files_named(fixture: &Fixture, name: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![fixture.sessions.clone()];
    while let Some(directory) = stack.pop() {
        for entry in std::fs::read_dir(&directory)
            .into_iter()
            .flatten()
            .flatten()
        {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.file_name().and_then(|value| value.to_str()) == Some(name) {
                found.push(path);
            }
        }
    }
    found.sort();
    found
}

/// Every JSONL transcript under the isolated session root, excluding the
/// conversation-free ephemeral accounting ledger.
fn session_transcripts(fixture: &Fixture) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![fixture.sessions.clone()];
    while let Some(directory) = stack.pop() {
        for entry in std::fs::read_dir(&directory)
            .into_iter()
            .flatten()
            .flatten()
        {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().and_then(|ext| ext.to_str()) == Some("jsonl")
                && path.file_name().and_then(|value| value.to_str())
                    != Some("ephemeral-sessions.jsonl")
            {
                found.push(path);
            }
        }
    }
    found.sort();
    found
}

/// 5.4 — `--no-session` keeps the workspace free of transcripts while durable
/// usage, cost and uncertainty accounting survive the run.
#[test]
fn no_session_discards_the_transcript_but_keeps_durable_accounting() {
    let api = LoopbackApi::start();
    let fixture = Fixture::new(Some(&api.url));
    let run = fixture.run(&[
        "--model",
        "custom/probe",
        "--no-session",
        "--print",
        "hello",
    ]);
    assert_success(&run);
    assert!(
        stdout_of(&run).contains(ASSISTANT_TEXT),
        "the ephemeral run still answered: {}",
        stdout_of(&run)
    );

    // The conversation is gone: no transcript anywhere in the session root.
    let transcripts = session_transcripts(&fixture);
    assert!(
        transcripts.is_empty(),
        "an ephemeral run must not persist a transcript: {transcripts:?}"
    );

    // ... but the accounting ledger kept the provider usage.
    let ledger = files_named(&fixture, "ephemeral-sessions.jsonl");
    assert_eq!(
        ledger.len(),
        1,
        "one workspace accounting ledger: {ledger:?}"
    );
    let lines = std::fs::read_to_string(&ledger[0]).unwrap();
    assert_eq!(lines.lines().count(), 1, "{lines}");
    let record: serde_json::Value = serde_json::from_str(lines.trim()).unwrap();
    assert_eq!(
        record["usage_records"].as_array().map(Vec::len),
        Some(1),
        "provider usage survives the discarded transcript: {record}"
    );
    assert_eq!(record["has_uncertain_usage"], serde_json::json!(false));

    // The same accounting is readable through the CLI, and it reports no
    // transcripts for the workspace.
    let listed = fixture.run(&["sessions", "accounting"]);
    assert_success(&listed);
    let report = stdout_of(&listed);
    assert!(report.contains("Runs: 1"), "{report}");
    assert!(report.contains("Usage: 1 record(s)"), "{report}");
    assert!(report.contains("Uncertainty: none recorded"), "{report}");

    let sessions = fixture.run(&["sessions", "list"]);
    assert_success(&sessions);
    assert!(
        stdout_of(&sessions).contains("No matching sessions"),
        "the ephemeral session is not listed: {}",
        stdout_of(&sessions)
    );
}

/// 5.4 — `--no-session` cannot name a session, and a run that never started
/// records no accounting.
#[test]
fn no_session_cannot_name_a_session_and_records_nothing() {
    let fixture = Fixture::new(None);
    let named = fixture.run(&["--no-session", "--print", "--name", "ephemeral", "hello"]);
    assert!(
        !named.status.success(),
        "an ephemeral run cannot name a session"
    );
    assert!(
        stderr_of(&named).contains("--no-session cannot name a session"),
        "diagnostic: {}",
        stderr_of(&named)
    );

    let accounting = fixture.run(&["sessions", "accounting"]);
    assert_success(&accounting);
    assert!(
        stdout_of(&accounting).contains("No ephemeral runs recorded"),
        "nothing was recorded: {}",
        stdout_of(&accounting)
    );
}

/// A terminal frontend accepts `--no-session` and keeps its transcript out of
/// the session list, as Pi does (pi-coding-agent 1.5.2 dist/main.js:331-332).
#[test]
fn no_session_is_accepted_by_the_terminal_frontend_and_lists_no_session() {
    let api = LoopbackApi::start();
    let fixture = Fixture::new(Some(&api.url));
    let run = fixture.run(&["--no-session", "--model", "custom/probe"]);
    let stderr = stderr_of(&run);
    assert!(
        !stderr.contains("requires a headless frontend"),
        "the terminal frontend refused --no-session: {stderr}"
    );
    let sessions = fixture.run(&["sessions", "list"]);
    assert_success(&sessions);
    assert!(
        stdout_of(&sessions).contains("No matching sessions"),
        "an ephemeral terminal run is not listed: {}",
        stdout_of(&sessions)
    );
}

/// Errors before a frontend builds its App must still release --no-session's
/// private store; they cannot rely on the frontend's normal run finalizer.
#[test]
fn no_session_early_print_error_removes_private_store() {
    let api = LoopbackApi::start();
    let fixture = Fixture::new(Some(&api.url));
    let temporary = fixture._root.path().join("temporary");
    std::fs::create_dir(&temporary).unwrap();
    let result = fixture
        .command()
        .env("TMPDIR", &temporary)
        .args([
            "--model",
            "custom/probe",
            "--no-session",
            "--print",
            "/changelog",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(
        stderr_of(&result).contains("/changelog"),
        "{}",
        stderr_of(&result)
    );
    assert!(
        std::fs::read_dir(&temporary).unwrap().next().is_none(),
        "early errors must remove their temporary transcript root"
    );
    assert!(session_transcripts(&fixture).is_empty());
}

/// The Codex context note never fires for a non-Codex session, even when the
/// catalog is full of Codex models, and it is not re-emitted per turn.
#[test]
fn codex_context_notes_are_not_emitted_for_a_non_codex_session_or_per_turn() {
    let api = LoopbackApi::start();
    let fixture = Fixture::new(Some(&api.url));
    fixture.write_codex_credential("plus");

    // Precondition: the catalog really does carry Codex models.
    let listed = fixture.run(&["--list-models", "gpt-5.6"]);
    assert_success(&listed);
    assert!(
        stdout_of(&listed).contains("gpt-5.6-sol"),
        "the fixture HOME must register the Codex inventory: {}",
        stdout_of(&listed)
    );

    // Two turns in one session on a non-Codex effective model.
    let run = fixture.run(&[
        "--model",
        "custom/probe",
        "--print",
        "first turn",
        "second turn",
    ]);
    assert_success(&run);
    let stderr = stderr_of(&run);
    assert!(
        !stderr.contains("Codex model"),
        "a non-Codex session must print no Codex note: {stderr}"
    );
    assert!(!stderr.contains("context window — advertised"), "{stderr}");
    assert!(!stderr.contains("is budgeted at"), "{stderr}");
    let events = api.chat_requests().len();
    assert_eq!(events, 2, "both turns really ran: {events}");
}

/// 5.9 — `sessions search` uses the disposable entry index incrementally (a
/// repeat search does not re-index) and reports the change when the index
/// advances.
#[test]
fn sessions_search_is_incremental_and_reports_the_index_change() {
    let api = LoopbackApi::start();
    let fixture = Fixture::new(Some(&api.url));
    for (id, prompt) in [
        ("search-a", "alpha needle one"),
        ("search-b", "beta needle two"),
    ] {
        let run = fixture.run(&[
            "--model",
            "custom/probe",
            "--print",
            "--session-id",
            id,
            prompt,
        ]);
        assert_success(&run);
    }

    let cold = fixture.run(&["sessions", "search", "needle"]);
    assert_success(&cold);
    let listing = stdout_of(&cold);
    assert!(
        listing.contains("search-a") && listing.contains("search-b"),
        "both sessions match: {listing}"
    );
    assert!(
        stderr_of(&cold).contains("Indexed 2 session(s)"),
        "the cold search indexes both sessions: {}",
        stderr_of(&cold)
    );

    let warm = fixture.run(&["sessions", "search", "needle"]);
    assert_success(&warm);
    assert!(
        !stderr_of(&warm).contains("Indexed"),
        "a repeat search must not re-index: {}",
        stderr_of(&warm)
    );

    let changed = fixture.run(&[
        "--model",
        "custom/probe",
        "--print",
        "--session-id",
        "search-a",
        "gamma needle three",
    ]);
    assert_success(&changed);
    let delta = fixture.run(&["sessions", "search", "needle"]);
    assert_success(&delta);
    assert!(
        stderr_of(&delta).contains("Indexed 1 session(s)"),
        "only the changed session is re-read: {}",
        stderr_of(&delta)
    );

    let miss = fixture.run(&["sessions", "search", "zzz-no-match"]);
    assert_success(&miss);
    assert!(
        stdout_of(&miss).contains("No session entries match"),
        "a miss is explicit: {}",
        stdout_of(&miss)
    );
}

/// The numeric option needs no obsolete surcharge flag. Provider maxima are
/// checked at registration, not against a universal CLI ceiling.
#[test]
fn codex_context_window_override_checks_minimum_and_removes_obsolete_consent() {
    let fixture = Fixture::new(None);
    for tokens in ["0", "16383"] {
        let refused = fixture.run(&["--codex-context-window", tokens, "--print", "hello"]);
        assert!(!refused.status.success());
        assert!(stderr_of(&refused).contains("at least 16384"));
    }
    let obsolete = fixture.run(&[
        "--codex-context-window",
        "500000",
        "--codex-context-window-acknowledge-cost-cliff",
        "--print",
        "hello",
    ]);
    assert!(!obsolete.status.success());
    assert!(stderr_of(&obsolete).contains("unexpected argument"));
}

#[test]
fn codex_context_window_override_needs_no_ack_and_does_not_change_other_providers() {
    let api = LoopbackApi::start();
    let fixture = Fixture::new(Some(&api.url));
    for tokens in ["500000", "2000000"] {
        let accepted = fixture.run(&[
            "--model",
            "custom/probe",
            "--codex-context-window",
            tokens,
            "--print",
            "hello",
        ]);
        assert_success(&accepted);
        assert!(stdout_of(&accepted).contains(ASSISTANT_TEXT));
        assert!(!stderr_of(&accepted).contains("double-priced"));
    }
}

/// A documented vision model from a provider whose live inventory is sparse must
/// accept an image in the real CLI, and a snapshot entry that declares text-only
/// input must still refuse it. This is the process-level counterpart of
/// `sparse_inventory_inherits_pinned_image_input_without_overriding_endpoint_assertions`.
#[test]
fn sparse_provider_inventory_inherits_documented_image_input_for_the_real_cli() {
    let api = LoopbackApi::start_sparse_inventory(serde_json::json!({
        "object": "list",
        "data": [
            {"id": "deepseek-flash", "object": "model"},
            {"id": "deepseek-v4-pro", "object": "model"}
        ]
    }));
    let fixture = Fixture::new(None);
    std::fs::write(
        fixture.workspace.join("pixel.png"),
        include_bytes!("fixtures/export_html/one-pixel.png"),
    )
    .unwrap();
    let mut command = fixture.command_online();
    command
        .env("DEEPSEEK_API_KEY", "fixture-deepseek-key")
        .env("OCTET_DEEPSEEK_BASE_URL", api.url.trim_end_matches('/'));
    let output = command
        .args([
            "--model",
            "deepseek/deepseek-flash",
            "--print",
            "@pixel.png",
            "describe the image",
        ])
        .output()
        .expect("run isolated octet against the sparse-inventory provider");
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        stdout_of(&output),
        stderr_of(&output)
    );
    assert!(
        !stderr_of(&output).contains("Image input is unsupported"),
        "the documented vision model must admit the image: {}",
        stderr_of(&output)
    );
    let requests = api.chat_requests();
    assert_eq!(requests.len(), 1, "one bounded inference request");
    let submitted = requests[0].to_string();
    assert!(
        submitted.contains("data:image/png;base64,"),
        "the image must be submitted as bounded base64 media: {submitted}"
    );
    assert_eq!(requests[0]["model"], "deepseek-flash");

    // The model list must report the documented window and image input, not the
    // generic 128K/64K placeholder and no-images default.
    let mut command = fixture.command_online();
    command
        .env("DEEPSEEK_API_KEY", "fixture-deepseek-key")
        .env("OCTET_DEEPSEEK_BASE_URL", api.url.trim_end_matches('/'));
    let listed = command
        .args(["--list-models", "deepseek"])
        .output()
        .expect("list discovered models");
    let listing = stdout_of(&listed);
    assert!(listed.status.success(), "{listing}");
    let flash_row = listing
        .lines()
        .find(|line| line.contains("deepseek/deepseek-flash"))
        .unwrap_or_else(|| panic!("missing discovered model row: {listing}"));
    // Columns are provider, model, context, max-out, thinking, images.
    let fields: Vec<&str> = flash_row.split_whitespace().collect();
    assert!(
        fields.contains(&"1048576"),
        "the documented 1,048,576-token context must be reported, not 128K: {flash_row}"
    );
    assert!(
        fields.contains(&"393216"),
        "the refreshed documented 393,216-token output cap must be reported: {flash_row}"
    );
    assert_eq!(
        fields.last(),
        Some(&"true"),
        "the documented image input must be reported: {flash_row}"
    );
    let pro_row = listing
        .lines()
        .find(|line| {
            let mut columns = line.split_whitespace();
            columns.next() == Some("deepseek")
                && matches!(
                    columns.next(),
                    Some("deepseek-v4-pro" | "deepseek/deepseek-v4-pro")
                )
        })
        .unwrap_or_else(|| panic!("missing text-only row: {listing}"));
    assert_eq!(
        pro_row.split_whitespace().last(),
        Some("false"),
        "the text-only snapshot entry must not report image input: {pro_row}"
    );

    // The same sparse inventory is text-only for V4 Pro in the pinned snapshot,
    // so the fix must not have granted the capability by provider or family.
    let mut command = fixture.command_online();
    command
        .env("DEEPSEEK_API_KEY", "fixture-deepseek-key")
        .env("OCTET_DEEPSEEK_BASE_URL", api.url.trim_end_matches('/'));
    let text_only = command
        .args([
            "--model",
            "deepseek/deepseek-v4-pro",
            "--print",
            "@pixel.png",
            "describe the image",
        ])
        .output()
        .expect("run isolated octet against the text-only snapshot entry");
    assert!(
        !text_only.status.success(),
        "a snapshot text-only model must refuse the media: {}",
        stdout_of(&text_only)
    );
    assert!(
        stderr_of(&text_only).contains("Image input is unsupported"),
        "diagnostic: {}",
        stderr_of(&text_only)
    );
    assert_eq!(
        api.chat_requests().len(),
        1,
        "the refusal happens before any provider request"
    );
}

/// 5.10 — `catalog publish` fails closed on a checksum mismatch, publishes the
/// exact bytes once every gate agrees, and refuses to replace the immutable
/// destination afterwards.
#[test]
fn catalog_publish_gates_are_fail_closed_and_the_path_is_immutable() {
    let fixture = Fixture::new(None);
    let document = r#"{"schema":"octet-catalog-1","min_client_version":"0.1.0","required_providers":["openai"],"entries":[{"provider":"openai","model":"gpt-5"}]}"#;
    let source = fixture.workspace.join("catalog.json");
    std::fs::write(&source, document).unwrap();
    let destination = fixture.workspace.join("published.catalog.json");
    let source = source.to_str().unwrap().to_owned();
    let destination = destination.to_str().unwrap().to_owned();

    let wrong_checksum = "00".repeat(32);
    let publish = |checksum: &str| {
        fixture.run(&[
            "catalog",
            "publish",
            &source,
            "--destination",
            &destination,
            "--min-client-version",
            "0.1.0",
            "--require-provider",
            "openai",
            "--expected-count",
            "1",
            "--expected-checksum",
            checksum,
        ])
    };

    let refused = publish(&wrong_checksum);
    assert!(
        !refused.status.success(),
        "a bad checksum must refuse to publish"
    );
    let stderr = stderr_of(&refused);
    assert!(stderr.contains("checksum"), "diagnostic: {stderr}");
    assert!(
        !std::path::Path::new(&destination).exists(),
        "a refusal leaves no catalog"
    );

    // The refusal reports the computed digest; a matching checksum now publishes.
    let computed = stderr
        .split("computed ")
        .nth(1)
        .and_then(|tail| tail.split_whitespace().next())
        .expect("the refusal reports the computed checksum")
        .to_owned();
    assert_eq!(computed.len(), 64, "sha256 hex: {computed}");
    let published = publish(&computed);
    assert_success(&published);
    assert!(stdout_of(&published).contains("Published catalog"));
    assert_eq!(std::fs::read_to_string(&destination).unwrap(), document);

    let immutable = publish(&computed);
    assert!(
        !immutable.status.success(),
        "an existing catalog must never be replaced"
    );
    assert!(
        stderr_of(&immutable).contains("immutable-path"),
        "{}",
        stderr_of(&immutable)
    );
    assert_eq!(std::fs::read_to_string(&destination).unwrap(), document);
}

/// 5.7 — `--models` matches `provider/model` or the bare model id with globs,
/// selects the first scoped model as the default, and warns (without discarding
/// the rest of the scope) for a pattern that matches nothing.
#[test]
fn models_patterns_scope_the_catalog_and_warn_on_a_miss() {
    let api = LoopbackApi::start();
    let fixture = Fixture::new(Some(&api.url));
    let scoped = fixture.run(&["--models", "custom/alpha-*", "--print", "hello"]);
    assert_success(&scoped);
    assert!(
        stderr_of(&scoped).contains("Model scope selected custom/alpha-model"),
        "the first scoped model becomes the default: {}",
        stderr_of(&scoped)
    );
    let request = &api.chat_requests()[0];
    assert_eq!(
        request["model"], "alpha-model",
        "the scoped model is submitted to the provider: {request}"
    );

    // The provider-qualified form and a bare id glob resolve the same scope.
    for pattern in ["custom-openai/custom/alpha-*", "*alpha-model"] {
        let qualified = fixture.run(&["--models", pattern, "--print", "hello"]);
        assert_success(&qualified);
        assert_eq!(api.chat_requests()[1]["model"], "alpha-model");
    }

    // A miss is a warning; the remaining scope still applies.
    let miss = fixture.run(&[
        "--models",
        "no-such-provider/*,custom/probe",
        "--print",
        "hello",
    ]);
    assert_success(&miss);
    assert!(
        stderr_of(&miss).contains("no credential-configured models match --models pattern"),
        "diagnostic: {}",
        stderr_of(&miss)
    );

    let empty = fixture.run(&["--models", " , ", "--print", "hello"]);
    assert!(!empty.status.success(), "empty patterns must fail closed");
    assert!(
        stderr_of(&empty).contains("at least one non-empty comma-separated pattern"),
        "diagnostic: {}",
        stderr_of(&empty)
    );
}

/// 5.7 — the scope is ordered: the first requested pattern becomes the default
/// even when a later pattern sorts earlier, a literal reference resolves
/// exactly, and a `:level` suffix is accepted without changing the selection.
#[test]
fn models_scope_preserves_the_requested_order_and_literal_references() {
    let api = LoopbackApi::start();
    let fixture = Fixture::new(Some(&api.url));

    // Custom-endpoint catalog ids are provider-qualified (`custom/probe`),
    // while the wire model is the endpoint's api name (`probe`). The first
    // requested pattern must win the default in both cases.
    let probe_first = fixture.run(&[
        "--models",
        "custom/probe,custom/alpha-model",
        "--print",
        "hello",
    ]);
    assert_success(&probe_first);
    assert!(
        stderr_of(&probe_first).contains("Model scope selected custom/probe"),
        "the first requested pattern selects the default: {}",
        stderr_of(&probe_first)
    );
    assert_eq!(api.chat_requests()[0]["model"], "probe");

    // Reversing the request reverses the default, so the order — not catalog
    // order or alphabetical order — decides the selection; the suffix rides
    // along in the reported pattern.
    let alpha_first = fixture.run(&[
        "--models",
        "custom/alpha-model:low,custom/probe",
        "--print",
        "hello",
    ]);
    assert_success(&alpha_first);
    assert!(
        stderr_of(&alpha_first).contains("Model scope selected custom/alpha-model"),
        "literal reference report: {}",
        stderr_of(&alpha_first)
    );
    assert!(
        stderr_of(&alpha_first).contains("custom/alpha-model:low"),
        "the requested `:level` suffix must survive into the selected pattern: {}",
        stderr_of(&alpha_first)
    );
    assert_eq!(api.chat_requests()[1]["model"], "alpha-model");
}

/// 2d.2 / 5.7 — the persisted `/scoped-models` list is an interactive cycling
/// scope. A headless launch must never consume it (it does not configure a
/// model and cannot become the default), while an explicit `--models` list
/// keeps its documented headless default-selection behavior.
#[test]
fn persisted_model_scope_is_never_consumed_by_headless_modes() {
    let api = LoopbackApi::start();
    let fixture = Fixture::new(Some(&api.url));
    std::fs::write(
        fixture.home.join(".octet/config.toml"),
        "models = \"custom/vision-probe\"\n",
    )
    .unwrap();

    // No `--model`/`--models`: the persisted interactive key must not turn
    // into a headless default, so the standard missing-model diagnostic is
    // the only acceptable outcome and no request may be submitted.
    let unscoped = fixture.run(&["--print", "hello"]);
    assert!(
        !unscoped.status.success(),
        "a persisted interactive scope must not configure a headless launch: {}",
        stderr_of(&unscoped)
    );
    assert!(
        stderr_of(&unscoped).contains("no model configured"),
        "{}",
        stderr_of(&unscoped)
    );
    assert!(
        api.chat_requests().is_empty(),
        "the persisted scope must not submit a request"
    );

    // The explicit CLI contract is unchanged: `--models` still selects exactly
    // the requested default for a new headless session.
    let explicit = fixture.run(&["--models", "custom/vision-probe", "--print", "hello"]);
    assert_success(&explicit);
    assert!(
        stderr_of(&explicit).contains("Model scope selected custom/vision-probe"),
        "{}",
        stderr_of(&explicit)
    );
    assert_eq!(api.chat_requests()[0]["model"], "vision-probe");
}

/// 4.6 — the coding product owns an additive, explicit PowerShell opt-in. It is
/// never a `bash` replacement, it cannot be combined with an exclusive
/// allowlist, and off Windows it says plainly that the entry is inert.
#[test]
fn powershell_opt_in_is_additive_and_reports_an_inert_host() {
    let api = LoopbackApi::start();
    let fixture = Fixture::new(Some(&api.url));
    // The shared fixture always passes `--no-tools`, which deliberately
    // conflicts with an additive opt-in; exercise the real default allowlist.
    let run = |args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_octet"));
        command
            .current_dir(&fixture.workspace)
            .env_clear()
            .env("HOME", &fixture.home)
            .env("PATH", "/usr/bin:/bin")
            .env("PWD", &fixture.workspace)
            .env("TERM", "dumb")
            .env("LANG", "C.UTF-8");
        // See `Fixture::command_inner`: Windows children need their system
        // and temp variables restored after `env_clear`.
        #[cfg(windows)]
        {
            command.env("TMP", &fixture.tmp).env("TEMP", &fixture.tmp);
            for key in ["SYSTEMROOT", "WINDIR"] {
                if let Some(value) = std::env::var_os(key) {
                    command.env(key, value);
                }
            }
        }
        command
            .args(["--offline", "--no-context-files", "--color", "never"])
            .arg("--workspace")
            .arg(&fixture.workspace)
            .arg("--session-dir")
            .arg(&fixture.sessions)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .expect("run octet")
    };
    let enabled = run(&["--powershell", "--list-models"]);
    assert_success(&enabled);
    if !cfg!(windows) {
        assert!(
            stderr_of(&enabled).contains("--powershell is inert on this host"),
            "an unavailable opt-in must be named: {}",
            stderr_of(&enabled)
        );
    }
    // The opt-in adds one tool; it never replaces the default allowlist.
    let excluded = run(&[
        "--powershell",
        "--exclude-tools",
        "powershell",
        "--list-models",
    ]);
    assert_success(&excluded);
    // An exclusive `--tools` list already fixes the whole allowlist.
    let conflict = run(&["--powershell", "--tools", "bash", "--list-models"]);
    assert!(
        !conflict.status.success(),
        "--powershell must not combine with an exclusive --tools list"
    );
    // And it cannot tunnel through `--no-tools` either.
    let no_tools = run(&["--powershell", "--no-tools", "--list-models"]);
    assert!(!no_tools.status.success());
}

/// 5.1 — RPC keeps exclusive ownership of stdin: positional prompts are refused
/// rather than silently mixed with the JSONL command stream.
#[test]
fn rpc_mode_rejects_positional_prompts_instead_of_sharing_stdin() {
    let fixture = Fixture::new(None);
    let output = fixture.run(&["--mode", "rpc", "hello"]);
    assert!(
        !output.status.success(),
        "positional RPC prompts must fail closed"
    );
    assert!(
        stderr_of(&output).contains("RPC input must be sent as JSONL prompt commands on stdin"),
        "diagnostic: {}",
        stderr_of(&output)
    );
}

/// 5.5 — an admitted inline image becomes a bounded media part for a
/// vision-capable model, octet's explicit admission policy still refuses that
/// media for a model without image input, and a payload that is neither UTF-8
/// text nor a supported image fails before submission.
#[test]
fn file_media_is_admitted_only_for_recognized_images_and_vision_models() {
    let api = LoopbackApi::start();
    let fixture = Fixture::new(Some(&api.url));
    std::fs::write(
        fixture.workspace.join("pixel.png"),
        include_bytes!("fixtures/export_html/one-pixel.png"),
    )
    .unwrap();
    let output = fixture.run(&[
        "--model",
        "custom/vision-probe",
        "--print",
        "@pixel.png",
        "describe the image",
    ]);
    assert_success(&output);
    let request = api.chat_requests()[0].to_string();
    assert!(
        request.contains("data:image/png;base64,"),
        "the image must be submitted as bounded base64 media: {request}"
    );
    assert_eq!(api.chat_requests().len(), 1);

    let unsupported = fixture.run(&["--model", "custom/probe", "--print", "@pixel.png", "hello"]);
    assert!(
        !unsupported.status.success(),
        "a model without image input must refuse the media"
    );
    assert!(
        stderr_of(&unsupported).contains("Image input is unsupported"),
        "diagnostic: {}",
        stderr_of(&unsupported)
    );

    std::fs::write(
        fixture.workspace.join("binary.dat"),
        b"\xff\xfe\x00\x01\x02",
    )
    .unwrap();
    let rejected = fixture.run(&["--model", "custom/probe", "--print", "@binary.dat", "hello"]);
    assert!(
        !rejected.status.success(),
        "unknown binary input must fail closed"
    );
    assert!(
        stderr_of(&rejected).contains("neither UTF-8 text nor a supported image"),
        "diagnostic: {}",
        stderr_of(&rejected)
    );
}

/// 5.8 — the HTML session export is one script-free file with an inert CSP.
#[test]
fn sessions_export_html_is_a_single_script_free_self_contained_file() {
    let api = LoopbackApi::start();
    let fixture = Fixture::new(Some(&api.url));
    let run = fixture.run(&[
        "--model",
        "custom/probe",
        "--print",
        "--session-id",
        "html-export",
        "hello",
    ]);
    assert_success(&run);

    let output_path = fixture.workspace.join("exported.html");
    let export = fixture.run(&[
        "sessions",
        "export",
        "html-export",
        "--format",
        "html",
        "--output",
        output_path.to_str().unwrap(),
    ]);
    assert_success(&export);
    let html = std::fs::read_to_string(&output_path).expect("HTML export");
    assert!(
        html.starts_with("<!doctype html>"),
        "single self-contained document"
    );
    assert!(
        html.contains("default-src 'none'; img-src data:"),
        "inert CSP: {html}"
    );
    assert!(!html.contains("<script"), "no scripts may be emitted");
    assert!(
        !html.contains("onerror"),
        "no inline handlers may be emitted"
    );
    assert_eq!(
        std::fs::read_dir(&fixture.workspace)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".html"))
            .count(),
        1,
        "the export is exactly one file"
    );
}

/// Export redaction runs before both the rich rendering and raw-record fallback.
#[test]
fn sessions_export_preserves_metadata_visibility_and_requires_explicit_secrets_opt_in() {
    use octet_agent::{
        EntryMetadata, EntryValue, ExtensionEntryMetadata, ExtensionMetadataProvenance, Session,
    };
    use octet_ai::{
        AssistantMessage, AssistantPart, Message, ModelId, Protocol, ToolCall, ToolCallId,
        ToolResult, ToolResultPart, UserMessage, UserPart,
    };

    let api = LoopbackApi::start();
    let fixture = Fixture::new(Some(&api.url));
    let id = "html-redaction";
    let secrets = [
        "ghp_titlevalue12345678",
        "xoxb-namevalue123456",
        "hf_tagvalue123456",
        "argument-secret-value",
        "result-secret-value",
        "extension-secret-value",
    ];
    assert_success(&fixture.run(&[
        "--model",
        "custom/probe",
        "--print",
        "--session-id",
        id,
        "--name",
        secrets[1],
        secrets[0],
    ]));
    assert_success(&fixture.run(&["sessions", "tag", id, secrets[2]]));
    let transcript = session_transcript(&fixture, id).expect("created transcript");
    let mut session = Session::open(&transcript).unwrap();
    let call_id = ToolCallId("export-call".into());
    session
        .append(EntryValue::Message(Message::Assistant(AssistantMessage {
            content: vec![AssistantPart::ToolCall(ToolCall {
                async_execution: false,
                id: call_id.clone(),
                name: "fixture-export".into(),
                arguments_json: serde_json::json!({"client_secret": secrets[3]}).to_string(),
                argument_error: None,
            })],
            model: ModelId("fixture".into()),
            protocol: Protocol::OpenAiChat,
        })))
        .unwrap();
    session.append_with_metadata(EntryValue::Message(Message::User(UserMessage {
        content: vec![UserPart::ToolResult(ToolResult {
            tool_call_id: call_id,
            content: vec![ToolResultPart::Text(format!("Authorization: Bearer {}", secrets[4]))],
            is_error: false, added_tool_names: None, tool_name: None,
        })],
    })), Some(EntryMetadata {
        extension_metadata: std::collections::BTreeMap::from([("fixture.export".into(), ExtensionEntryMetadata {
            public: true,
            value: serde_json::json!({"api_key": secrets[5], "Image": "asset classification", "Audio": "description"}),
            provenance: ExtensionMetadataProvenance { extension: "fixture.export".into(), process_generation: Some(1) },
        })]),
        ..EntryMetadata::default()
    })).unwrap();
    let selected_head = session.head().unwrap();
    let private_values = [
        ("fixture.private", "ORCHID-ONLY-OWNER-ANNOTATION"),
        ("fixture.default", "VIOLET-ONLY-OWNER-ANNOTATION"),
    ];
    session
        .append_with_metadata(
            EntryValue::Message(Message::User(UserMessage {
                content: vec![UserPart::Text("Abandoned branch".into())],
            })),
            Some(EntryMetadata {
                extension_metadata: private_values
                    .iter()
                    .map(|(namespace, text)| {
                        (
                            (*namespace).into(),
                            ExtensionEntryMetadata {
                                public: false,
                                value: serde_json::json!({"note": text}),
                                provenance: ExtensionMetadataProvenance {
                                    extension: (*namespace).into(),
                                    process_generation: Some(1),
                                },
                            },
                        )
                    })
                    .collect(),
                ..EntryMetadata::default()
            }),
        )
        .unwrap();
    session.checkout(selected_head).unwrap();
    drop(session);
    // Exercise the legacy/default-private encoding as well as explicit false.
    let records: Vec<serde_json::Value> = std::fs::read_to_string(&transcript)
        .unwrap()
        .lines()
        .map(|line| {
            let mut record: serde_json::Value = serde_json::from_str(line).unwrap();
            if let Some(value) = record
                .get_mut("metadata")
                .and_then(|value| value.get_mut("extension_metadata"))
                .and_then(|value| value.get_mut("fixture.default"))
                .and_then(serde_json::Value::as_object_mut)
            {
                value.remove("public");
            }
            record
        })
        .collect();
    std::fs::write(
        &transcript,
        records
            .iter()
            .map(|record| format!("{record}\n"))
            .collect::<String>(),
    )
    .unwrap();
    let original = std::fs::read(&transcript).unwrap();
    for format in ["json", "html"] {
        for include_secrets in [false, true] {
            let destination = fixture
                .workspace
                .join(format!("export-{include_secrets}.{format}"));
            let mut args = vec![
                "sessions",
                "export",
                id,
                "--format",
                format,
                "--output",
                destination.to_str().unwrap(),
            ];
            if include_secrets {
                args.push("--include-secrets");
            }
            assert_success(&fixture.run(&args));
            let exported = std::fs::read_to_string(&destination).unwrap();
            for secret in secrets {
                assert_eq!(
                    exported.contains(secret),
                    include_secrets,
                    "wrong redaction for {format}/{include_secrets}: {secret}"
                );
            }
            for (namespace, text) in private_values {
                assert!(
                    !exported.contains(namespace),
                    "private namespace in {format}/{include_secrets}"
                );
                assert!(
                    !exported.contains(text),
                    "private value in {format}/{include_secrets}"
                );
            }
            assert!(
                exported.contains("Abandoned branch"),
                "only metadata visibility changes, not branch coverage"
            );
            assert!(exported.contains("asset classification"));
            assert!(exported.contains("description"));
            assert!(!exported.contains("<script"));
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                assert_eq!(
                    std::fs::metadata(&destination)
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777,
                    0o600
                );
            }
        }
    }
    assert_eq!(std::fs::read(&transcript).unwrap(), original);
    let reopened = Session::open_read_only(&transcript).unwrap();
    for (namespace, text) in private_values {
        let value = reopened
            .entries()
            .iter()
            .filter_map(|entry| entry.metadata.as_ref())
            .find_map(|metadata| metadata.extension_metadata.get(namespace))
            .expect("private recovery metadata remains durable");
        assert!(!value.public);
        assert_eq!(value.value["note"], text);
    }
    assert_eq!(
        api.chat_requests().len(),
        1,
        "export never invokes the provider"
    );
}
