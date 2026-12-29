//! A small private file that says why an extension process ended unexpectedly.
//!
//! The process and its stderr are gone by the time anyone looks, so the reason,
//! exit status and last stderr lines are written once per crash. Extension text
//! is untrusted: it is bounded, stripped of control characters and redacted.

use super::*;
use std::collections::VecDeque;

const MAX_LOG_BYTES: u64 = 256 * 1024;
const MAX_STDERR_LINES: usize = 20;
const MAX_LINE_CHARS: usize = 240;
/// The last stderr lines often arrive after the exit is noticed.
const STDERR_SETTLE: Duration = Duration::from_millis(300);
/// Longest a shutdown waits for an entry that is still being written.
pub(super) const WRITE_WAIT: Duration = Duration::from_secs(1);

/// The newest stderr lines of one process generation.
#[derive(Default)]
pub(super) struct StderrTail(StdMutex<VecDeque<String>>);

impl StderrTail {
    pub(super) fn push(&self, line: &str) {
        let mut lines = lock_std_mutex(&self.0);
        if lines.len() == MAX_STDERR_LINES {
            lines.pop_front();
        }
        lines.push_back(line.chars().take(MAX_LINE_CHARS * 4).collect());
    }
}

/// Writes one entry when its process generation first becomes `Crashed`.
pub(super) struct CrashRecorder {
    pub(super) path: PathBuf,
    pub(super) extension: String,
    pub(super) version: String,
    pub(super) generation: u64,
    pub(super) started: Instant,
    pub(super) stderr: Arc<StderrTail>,
    pub(super) child: Arc<Mutex<Child>>,
}

impl CrashRecorder {
    /// Starts writing the entry and returns the write, so that a shutdown right
    /// after the crash can wait for it.
    pub(super) fn record(self, reason: Option<String>) -> Option<tokio::task::JoinHandle<()>> {
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        let ran_for = self.started.elapsed();
        let time = crate::utc_time::now_rfc3339();
        Some(runtime.spawn(async move {
            tokio::time::sleep(STDERR_SETTLE).await;
            let status = tokio::time::timeout(DEFAULT_SHUTDOWN_TIMEOUT, async {
                self.child.lock().await.wait().await
            })
            .await;
            let exit = match status {
                Ok(Ok(status)) => status.to_string(),
                _ => "unknown".to_owned(),
            };
            let mut entry = format!(
                "{time} {} {} crashed\n  start number: {}\n  ran for: {}s\n  reason: {}\n  exit: {exit}\n",
                redact_line(&self.extension),
                redact_line(&self.version),
                self.generation,
                ran_for.as_secs(),
                redact_line(reason.as_deref().unwrap_or("unknown")),
            );
            let lines = std::mem::take(&mut *lock_std_mutex(&self.stderr.0));
            if !lines.is_empty() {
                entry.push_str("  last stderr lines:\n");
            }
            for line in lines {
                entry.push_str(&format!("    {}\n", redact_line(&line)));
            }
            // A full disk or read-only home must never affect the session.
            let _ = tokio::task::spawn_blocking(move || append(&self.path, &entry)).await;
        }))
    }
}

fn append(path: &Path, entry: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if std::fs::metadata(path).is_ok_and(|file| file.len() >= MAX_LOG_BYTES) {
        std::fs::rename(path, path.with_extension("log.old"))?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    // One write, so entries from several octet processes don't interleave.
    options.open(path)?.write_all(entry.as_bytes())
}

/// Keeps what identifies a crash (error names, messages, stack locations) and
/// drops what may be private: request bodies, credentials, URL details, home.
fn redact_line(line: &str) -> String {
    let line: String = line
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect();
    let body = [
        "\"messages\"",
        "\"content\"",
        "\"input\"",
        "\"prompt\"",
        "\"headers\"",
    ];
    const LEFT_OUT: &str = "[structured text left out]";
    if line.trim_start().starts_with('{') || body.iter().any(|key| line.contains(key)) {
        return LEFT_OUT.to_owned();
    }
    // A `[component] message` prefix is ordinary text; only JSON is left out.
    let json = ["{\"", "[{", "[\"", "[["];
    if let Some(start) = json.iter().filter_map(|open| line.find(open)).min() {
        let before = redact_line(&line[..start]);
        let space = if before.is_empty() { "" } else { " " };
        return format!("{before}{space}{LEFT_OUT}");
    }
    let home = home_directory();
    let line = match home.as_deref() {
        Some(home) if home.len() > 1 => line.replace(home, "~"),
        _ => line,
    };
    let indent = line.len() - line.trim_start().len();
    let mut output = " ".repeat(indent.min(8));
    let mut secret_follows = false;
    for (index, word) in line.split_whitespace().enumerate() {
        if index > 0 {
            output.push(' ');
        }
        let lower = word.to_ascii_lowercase();
        let names_secret = [
            "authorization",
            "bearer",
            "token",
            "secret",
            "password",
            "passwd",
            "api_key",
            "api-key",
            "apikey",
            "cookie",
            "credential",
        ]
        .iter()
        .any(|name| lower.contains(name));
        if secret_follows {
            output.push_str("[redacted]");
            // "Authorization: Bearer value" names the secret twice.
            secret_follows = names_secret;
            continue;
        }
        match word.find([':', '=']).filter(|_| names_secret) {
            Some(end) if end + 1 < word.len() => {
                output.push_str(&word[..=end]);
                output.push_str("[redacted]");
            }
            Some(_) => {
                output.push_str(word);
                secret_follows = true;
            }
            None => {
                secret_follows = lower == "bearer";
                output.push_str(&redact_word(word));
            }
        }
    }
    if output.chars().count() > MAX_LINE_CHARS {
        output = output.chars().take(MAX_LINE_CHARS).collect();
        output.push('…');
    }
    output
}

fn redact_word(word: &str) -> String {
    let word = match word.split_once("://") {
        // Keep the host; drop user info, path and query.
        Some((scheme, rest)) if !scheme.ends_with("file") => {
            let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
            let host = rest[..end].rsplit('@').next().unwrap_or_default();
            return format!("{scheme}://{host}");
        }
        _ => word,
    };
    let opaque = |part: &str| {
        part.len() >= 20
            && part.bytes().any(|byte| byte.is_ascii_digit())
            && part.bytes().any(|byte| byte.is_ascii_alphabetic())
            || part.starts_with("sk-")
    };
    let separator = |c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '+'));
    word.split_inclusive(separator)
        .map(|part| {
            let bare = part.trim_end_matches(separator);
            if opaque(bare) {
                format!("[redacted]{}", &part[bare.len()..])
            } else {
                part.to_owned()
            }
        })
        .collect()
}

fn home_directory() -> Option<String> {
    let name = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var(name).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redaction_keeps_the_error_and_drops_private_values() {
        for (line, expected) in [
            (
                "TypeError: Cannot read properties of undefined (reading 'id')",
                "TypeError: Cannot read properties of undefined (reading 'id')",
            ),
            (
                "    at run (file:///opt/pi/dist/runner.js:42:7)",
                "    at run (file:///opt/pi/dist/runner.js:42:7)",
            ),
            (
                "Authorization: Bearer abc.def",
                "Authorization: [redacted] [redacted]",
            ),
            ("api_key=hunter2 rejected", "api_key=[redacted] rejected"),
            ("used sk-ant-x for it", "used [redacted] for it"),
            (
                "GET https://user:pw@example.com/v1?x=1 failed",
                "GET https://example.com failed",
            ),
            ("id a1b2c3d4e5f6a7b8c9d0e1f2 gone", "id [redacted] gone"),
            ("{\"messages\":[\"hello\"]}", "[structured text left out]"),
            ("[{\"role\":\"user\"}]", "[structured text left out]"),
            (
                "[pi-compat transport] write EPIPE",
                "[pi-compat transport] write EPIPE",
            ),
            (
                "[pi-compat fallback] {\"text\":\"hello\"}",
                "[pi-compat fallback] [structured text left out]",
            ),
            (
                "bad request \"content\": hello",
                "[structured text left out]",
            ),
        ] {
            assert_eq!(redact_line(line), expected);
        }
        assert!(redact_line(&"word ".repeat(500)).chars().count() <= MAX_LINE_CHARS + 1);
        assert!(!redact_line("a\u{1b}[31mb").contains('\u{1b}'));
    }

    #[test]
    fn the_log_stays_small_and_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("logs/extension-crashes.log");
        let entry = "x".repeat(100 * 1024);
        for _ in 0..10 {
            append(&path, &entry).unwrap();
        }
        let files = std::fs::read_dir(path.parent().unwrap()).unwrap();
        let sizes = files
            .map(|file| file.unwrap().metadata().unwrap().len())
            .collect::<Vec<_>>();
        assert_eq!(sizes.len(), 2);
        assert!(sizes.iter().all(|size| *size < MAX_LOG_BYTES + 101 * 1024));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }
}
