//! The emission guard between the reviewer's answer and the primary session.
//!
//! It enforces the prompt's own contract mechanically: content-free answers are
//! suppressed, a repeated note is dropped at equal or lower severity, and one
//! review can surface at most `max_notes_per_update` non-blocker notes.

use crate::config::Severity;
use crate::prompt::Note;
use std::collections::VecDeque;

/// Longest dedupe history kept for one session.
const HISTORY: usize = 4096;

/// Answers that carry no reviewable content.
const NOISE: &[&str] = &[
    "stop",
    "done",
    "complete",
    "completed",
    "ok",
    "okay",
    "fine",
    "lgtm",
    "looks good",
    "nothing to add",
    "no issue continue",
    "no issues continue",
    "no concern",
    "no concerns",
    "continue",
    "all good",
];

/// Lowercase, collapse every run of non-alphanumeric characters to one space.
pub fn normalize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for character in text.chars() {
        if character.is_alphanumeric() {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            for lower in character.to_lowercase() {
                out.push(lower);
            }
        } else {
            pending_space = true;
        }
    }
    out
}

/// The guard's verdict for one review.
#[derive(Debug, Default)]
pub struct Verdict {
    pub accepted: Vec<Note>,
    pub noise: usize,
    pub duplicates: usize,
    pub over_budget: usize,
}

/// Per-session dedupe history; cleared on a session reset.
#[derive(Debug, Default)]
pub struct Guard {
    history: VecDeque<(String, Severity)>,
}

impl Guard {
    pub fn reset(&mut self) {
        self.history.clear();
    }

    fn remember(&mut self, key: String, severity: Severity) {
        if self.history.len() >= HISTORY {
            self.history.pop_front();
        }
        self.history.push_back((key, severity));
    }

    /// The highest severity this note text was already delivered at.
    fn previous(&self, key: &str) -> Option<Severity> {
        self.history
            .iter()
            .filter(|(seen, _)| seen == key)
            .map(|(_, severity)| *severity)
            .max()
    }

    /// Accept, dedupe and budget one review's notes.
    pub fn review(&mut self, notes: &[Note], max_notes: usize) -> Verdict {
        let mut verdict = Verdict::default();
        let mut candidates: Vec<Note> = Vec::new();
        // Highest severity first, so the budget keeps the loudest findings.
        let mut ordered: Vec<&Note> = notes.iter().collect();
        ordered.sort_by_key(|note| std::cmp::Reverse(note.severity));
        for note in ordered {
            let key = normalize(&note.text);
            if key.is_empty() || NOISE.contains(&key.as_str()) {
                verdict.noise += 1;
                continue;
            }
            if let Some(previous) = self.previous(&key) {
                if note.severity <= previous {
                    verdict.duplicates += 1;
                    continue;
                }
            }
            candidates.push(note.clone());
        }
        let mut non_blockers = 0usize;
        for note in candidates {
            if note.severity != Severity::Blocker {
                if non_blockers >= max_notes {
                    verdict.over_budget += 1;
                    continue;
                }
                non_blockers += 1;
            }
            self.remember(normalize(&note.text), note.severity);
            verdict.accepted.push(note);
        }
        verdict
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(severity: Severity, text: &str) -> Note {
        Note {
            severity,
            text: text.into(),
        }
    }

    #[test]
    fn normalization_collapses_punctuation_and_case() {
        assert_eq!(normalize("Stop."), "stop");
        assert_eq!(normalize("*Stop*"), "stop");
        assert_eq!(normalize("  stop  "), "stop");
        assert_eq!(
            normalize("The queue is NOT durable!"),
            "the queue is not durable"
        );
    }

    #[test]
    fn noise_is_suppressed_and_consumes_no_budget() {
        let mut guard = Guard::default();
        let verdict = guard.review(&[note(Severity::Concern, "lgtm!")], 4);
        assert_eq!(verdict.noise, 1);
        assert!(verdict.accepted.is_empty());
    }

    #[test]
    fn repeated_note_is_dropped_at_equal_or_lower_severity() {
        let mut guard = Guard::default();
        let first = guard.review(&[note(Severity::Concern, "the queue is not durable")], 4);
        assert_eq!(first.accepted.len(), 1);
        let second = guard.review(&[note(Severity::Concern, "The queue is not durable.")], 4);
        assert_eq!(second.duplicates, 1);
        assert!(second.accepted.is_empty());
        let third = guard.review(&[note(Severity::Blocker, "the queue is not durable")], 4);
        assert_eq!(third.accepted.len(), 1);
    }

    #[test]
    fn budget_caps_non_blockers_but_never_blockers() {
        let mut guard = Guard::default();
        let notes = vec![
            note(Severity::Concern, "first concern"),
            note(Severity::Concern, "second concern"),
            note(Severity::Concern, "third concern"),
            note(Severity::Blocker, "a blocker"),
        ];
        let verdict = guard.review(&notes, 2);
        assert_eq!(verdict.over_budget, 1);
        assert_eq!(verdict.accepted.len(), 3);
        assert!(verdict
            .accepted
            .iter()
            .any(|note| note.severity == Severity::Blocker));
    }

    #[test]
    fn reset_forgets_history() {
        let mut guard = Guard::default();
        guard.review(&[note(Severity::Concern, "same note")], 4);
        guard.reset();
        let verdict = guard.review(&[note(Severity::Concern, "same note")], 4);
        assert_eq!(verdict.accepted.len(), 1);
    }
}
