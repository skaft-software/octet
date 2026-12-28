//! Audio a provider refused: kept in the session, left out of every replay.
//!
//! A refused clip would otherwise be sent, and refused, again on every later
//! turn. The marker is a non-model-visible entry on the branch, so it follows
//! forks, checkouts and resumes, and older readers ignore it.

use super::*;
use octet_ai::{Media, ToolResultPart};

const LEFT_OUT: &str = "(audio left out: the provider refused this clip, so you cannot hear it. Tell the user if it matters to the request.)";

/// The messages `entry` marks as holding refused audio.
pub(super) fn marker(entry: &Entry) -> Option<&BTreeSet<EntryId>> {
    entry.metadata.as_ref()?.rejected_audio.as_ref()
}

/// Every message marked on one branch.
#[derive(Default)]
pub(super) struct Rejected<'a>(BTreeSet<&'a EntryId>);

impl<'a> Rejected<'a> {
    pub(super) fn on(branch: &[&'a Entry]) -> Self {
        let mut rejected = Self::default();
        branch.iter().for_each(|entry| rejected.observe(entry));
        rejected
    }

    pub(super) fn observe(&mut self, entry: &'a Entry) {
        self.0.extend(marker(entry).into_iter().flatten());
    }

    pub(super) fn project(&self, id: &EntryId, message: &Message) -> Message {
        match message {
            Message::User(user) => Message::User(self.project_user(id, user)),
            Message::Assistant(_) => message.clone(),
        }
    }

    pub(super) fn project_user(&self, id: &EntryId, user: &UserMessage) -> UserMessage {
        if !self.0.contains(id) {
            return user.clone();
        }
        let content = user.content.iter().map(|part| match part {
            UserPart::Media(Media::Audio(_)) => UserPart::Text(LEFT_OUT.to_owned()),
            UserPart::ToolResult(result) => {
                let mut result = result.clone();
                for part in &mut result.content {
                    if matches!(part, ToolResultPart::Media(Media::Audio(_))) {
                        *part = ToolResultPart::Text(LEFT_OUT.to_owned());
                    }
                }
                UserPart::ToolResult(result)
            }
            _ => part.clone(),
        });
        UserMessage {
            content: content.collect(),
        }
    }
}

fn clip_count(user: &UserMessage) -> usize {
    let audio = |part: &&UserPart| matches!(part, UserPart::Media(Media::Audio(_)));
    let nested = user.content.iter().map(|part| match part {
        UserPart::ToolResult(result) => result
            .content
            .iter()
            .filter(|part| matches!(part, ToolResultPart::Media(Media::Audio(_))))
            .count(),
        _ => 0,
    });
    user.content.iter().filter(audio).count() + nested.sum::<usize>()
}

impl Session {
    /// Stop replaying the audio `model` just refused, and return how many clips
    /// that leaves out. Zero means there was nothing left to leave out.
    ///
    /// The provider does not say which clip it refused. Clips sent before a
    /// completed answer from the same model were accepted, so only newer ones
    /// are suspect, except for a combined limit, where older clips give way.
    pub(crate) fn leave_out_rejected_audio(
        &mut self,
        model: &ModelId,
        rejection: octet_ai::AudioRejection,
    ) -> Result<usize, SessionError> {
        let branch = self.active_branch_entries()?;
        let rejected = Rejected::on(&branch);
        let kept = branch.iter().rev().find_map(|entry| match &entry.value {
            EntryValue::Compaction { first_kept, .. } => Some(first_kept),
            _ => None,
        });
        let start = kept
            .and_then(|kept| branch.iter().position(|entry| &entry.id == kept))
            .unwrap_or(0);
        let answered = branch.iter().rposition(|entry| {
            matches!(&entry.value, EntryValue::Message(Message::Assistant(message)) if &message.model == model)
                && !entry
                    .metadata
                    .as_ref()
                    .is_some_and(|metadata| metadata.local_synthetic_assistant)
        });
        let (mut accepted, mut suspect) = (Vec::new(), Vec::new());
        for (index, entry) in branch.iter().enumerate().skip(start) {
            let EntryValue::Message(Message::User(user)) = &entry.value else {
                continue;
            };
            let clips = clip_count(user);
            if clips == 0 || rejected.0.contains(&entry.id) {
                continue;
            }
            if answered.is_some_and(|answered| index < answered) {
                accepted.push((entry.id.clone(), clips));
            } else {
                suspect.push((entry.id.clone(), clips));
            }
        }
        let older_first = rejection == octet_ai::AudioRejection::CombinedTooLarge;
        let chosen = if suspect.is_empty() || (older_first && !accepted.is_empty()) {
            accepted
        } else {
            suspect
        };
        if chosen.is_empty() {
            return Ok(0);
        }
        let clips = chosen.iter().map(|(_, clips)| clips).sum();
        self.append_with_metadata(
            EntryValue::Config {
                model: None,
                reasoning: None,
                reasoning_mode: None,
            },
            Some(EntryMetadata {
                rejected_audio: Some(chosen.into_iter().map(|(id, _)| id).collect()),
                ..EntryMetadata::default()
            }),
        )?;
        Ok(clips)
    }
}
