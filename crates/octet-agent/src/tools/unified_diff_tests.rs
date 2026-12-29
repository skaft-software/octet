//! Unified-diff parsing and rendering regressions for the built-in tools.
//!
//! The parse/apply/round-trip cases for the diff format are kept out of
//! `mod.rs` so this module can stay a pure re-export surface: the file is read
//! as the inventory of what the tool layer publishes, and test-only
//! machinery in the middle of that inventory hides items from it.
use super::*;

#[test]
fn workspace_confinement_failures_have_a_policy_code() {
    for path in ["/private/secret", "../secret", "~/secret"] {
        let error = validate_effect_path(path, false).unwrap_err();
        assert_eq!(
            error.policy_denial_code(),
            Some(ToolPolicyDenialCode::WorkspaceConfinement),
            "{path}"
        );
    }
}

#[test]
fn small_unified_diff_output_is_unchanged() {
    let diff = format_unified_diff("file.txt", "old", "new", "before\nold\nafter\n");
    assert_eq!(
        diff,
        "--- a/file.txt\n+++ b/file.txt\n@@ -1,3 +1,3 @@\n before\n-old\n+new\n after\n"
    );
}

/// An edit may name any part of a line. The diff shows whole lines, as Pi's
/// does by comparing whole files (`dist/core/tools/edit-diff.js:274`).
#[test]
fn an_edit_inside_a_line_shows_the_whole_line() {
    let body = |path: &str, old: &str, new: &str, text: &str| {
        let diff = format_unified_diff(path, old, new, text);
        diff.split_once("+++ b/f\n").unwrap().1.to_owned()
    };
    let text = "fn main() {\n    let limit = 10;\n    run(limit);\n}\n";
    for (old, new, expected) in [
        // Part of one line, and the start of one line.
        (
            "10",
            "20",
            "@@ -1,4 +1,4 @@\n fn main() {\n-    let limit = 10;\n+    let limit = 20;\n     run(limit);\n }\n",
        ),
        // From the middle of one line to the middle of the next.
        (
            "10;\n    run",
            "20;\n    walk",
            "@@ -1,4 +1,4 @@\n fn main() {\n-    let limit = 10;\n-    run(limit);\n+    let limit = 20;\n+    walk(limit);\n }\n",
        ),
        // Taking the line break away joins the next line on.
        (
            "10;\n",
            "10; ",
            "@@ -1,4 +1,3 @@\n fn main() {\n-    let limit = 10;\n-    run(limit);\n+    let limit = 10;     run(limit);\n }\n",
        ),
        // With the break kept, the next line hasn't changed.
        (
            "10;\n",
            "20;\n",
            "@@ -1,4 +1,4 @@\n fn main() {\n-    let limit = 10;\n+    let limit = 20;\n     run(limit);\n }\n",
        ),
        // A whole line with its break leaves its neighbours alone.
        (
            "    run(limit);\n",
            "",
            "@@ -1,4 +1,3 @@\n fn main() {\n     let limit = 10;\n-    run(limit);\n }\n",
        ),
        // A whole line without its break leaves an empty line.
        (
            "    run(limit);",
            "",
            "@@ -1,4 +1,4 @@\n fn main() {\n     let limit = 10;\n-    run(limit);\n+\n }\n",
        ),
    ] {
        assert_eq!(body("f", old, new, text), expected, "{old:?} to {new:?}");
    }
    // Text that isn't in the file can't be placed, and mustn't cut a character.
    assert_eq!(body("f", "x", "y", "é\n"), "@@ -1,1 +1,1 @@\n-x\n+y\n");
    // The last line may have no break at all.
    assert_eq!(body("f", "b", "c", "a b"), "@@ -1,1 +1,1 @@\n-a b\n+a c\n");
}

#[test]
fn small_creation_diff_output_is_unchanged() {
    let content = (1..=11)
        .map(|line| format!("line-{line}"))
        .collect::<Vec<_>>()
        .join("\n");
    let diff = format_unified_creation_diff("file.txt", &content);
    assert_eq!(
        diff,
        "--- /dev/null\n+++ b/file.txt\n@@ -0,0 +1,11 @@\n+line-1\n+line-2\n+line-3\n+line-4\n+line-5\n+line-6\n+line-7\n+line-8\n+line-9\n+line-10\n… 1 more line\n"
    );
}

#[test]
fn multi_megabyte_single_line_diffs_are_bounded_and_utf8_safe() {
    let old = "🙂".repeat(600_000);
    let new = "界".repeat(800_000);

    let replacement = format_unified_diff("large.txt", &old, &new, &old);
    let creation = format_unified_creation_diff("large.txt", &new);
    assert!(replacement.contains("@@ -1,1 +1,1 @@"), "{replacement}");
    assert!(creation.contains("@@ -0,0 +1,1 @@"), "{creation}");

    for diff in [replacement, creation] {
        assert!(diff.len() <= MAX_UNIFIED_DIFF_BYTES, "{}", diff.len());
        assert!(std::str::from_utf8(diff.as_bytes()).is_ok());
        assert!(
            diff.contains(UNIFIED_DIFF_TRUNCATION_MARKER.trim()),
            "{diff}"
        );
    }
}
