#![allow(missing_docs)]

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Arc;

use octet_agent::{Entry, EntryMetadata, EntryValue, Session};
use octet_ai::{
    AssistantMessage, AssistantPart, ImageSource, Media, Message, ToolCallId, ToolResultPart,
    UserPart,
};
use sexy_tui_rs::{ImageId, ImageLimits, TerminalImage};

use crate::tui::theme::ModelLab;

/// Maximum owned image bytes accepted from one tool-result image. This sits
/// below the terminal foundation's hard cap so the product projection remains
/// bounded even when a session contains larger provider payloads.
pub(crate) const MAX_TOOL_RESULT_IMAGE_BYTES: usize = 5 * 1024 * 1024;
/// Maximum inline image payload bytes retained for one tool result.
pub(crate) const MAX_TOOL_RESULT_IMAGE_BYTES_PER_ITEM: usize = 8 * 1024 * 1024;
/// Maximum validated images retained for one tool result.
pub(crate) const MAX_TOOL_RESULT_IMAGES_PER_ITEM: usize = 4;
/// Maximum validated tool-result images retained at once in one interactive
/// session. Older images are released to make room for newer ones, so a
/// long-running computer-use session always shows its most recent screenshots.
pub(crate) const MAX_SESSION_TOOL_RESULT_IMAGES: usize = 32;
/// Maximum inline image payload bytes retained at once in one interactive
/// session; the oldest retained images are released first.
pub(crate) const MAX_SESSION_TOOL_RESULT_IMAGE_BYTES: usize = 32 * 1024 * 1024;

/// A bounded, opaque image projection for one tool result.
///
/// Raw bytes remain private inside [`TerminalImage`]. The only public
/// projection methods expose display-safe format, dimensions, and byte-count
/// summaries, never base64, source locations, or payload slices.
#[derive(Clone)]
pub(crate) enum ToolResultImage {
    Ready {
        image: Arc<TerminalImage>,
        id: Option<ImageId>,
    },
    Placeholder(ToolImagePlaceholder),
}

impl fmt::Debug for ToolResultImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ready { image, id } => f
                .debug_struct("ToolResultImage")
                .field("format", &image.format())
                .field("dimensions", &image.dimensions())
                .field("byte_len", &image.byte_len())
                .field("id", id)
                .finish(),
            Self::Placeholder(reason) => f
                .debug_tuple("ToolResultImage::Placeholder")
                .field(reason)
                .finish(),
        }
    }
}

impl PartialEq for ToolResultImage {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Ready { image: left, .. }, Self::Ready { image: right, .. }) => {
                left.format() == right.format()
                    && left.dimensions() == right.dimensions()
                    && left.byte_len() == right.byte_len()
            }
            (Self::Placeholder(left), Self::Placeholder(right)) => left == right,
            _ => false,
        }
    }
}

impl ToolResultImage {
    fn ready(image: TerminalImage) -> Self {
        Self::Ready {
            image: Arc::new(image),
            id: None,
        }
    }

    /// Clone the validated opaque image for the terminal-owned store.
    pub(crate) fn terminal_image(&self) -> Option<Arc<TerminalImage>> {
        match self {
            Self::Ready { image, .. } => Some(image.clone()),
            Self::Placeholder(_) => None,
        }
    }

    /// Stable logical image ID assigned by the interactive shell.
    pub(crate) fn id(&self) -> Option<ImageId> {
        match self {
            Self::Ready { id, .. } => *id,
            Self::Placeholder(_) => None,
        }
    }

    /// Assign a newly allocated stable terminal image ID.
    pub(crate) fn set_id(&mut self, id: ImageId) {
        if let Self::Ready { id: current, .. } = self {
            *current = Some(id);
        }
    }

    /// Clear a previous terminal placement before rebuilding a transcript.
    pub(crate) fn clear_id(&mut self) {
        if let Self::Ready { id, .. } = self {
            *id = None;
        }
    }

    /// Replace a ready payload with a bounded non-payload fallback.
    pub(crate) fn replace_with_placeholder(&mut self, reason: ToolImagePlaceholder) {
        *self = Self::Placeholder(reason);
    }

    /// Owned payload bytes, used only for bounded internal accounting.
    pub(crate) fn byte_len(&self) -> Option<usize> {
        match self {
            Self::Ready { image, .. } => Some(image.byte_len()),
            Self::Placeholder(_) => None,
        }
    }

    /// Deterministic text fallback that never includes payload data.
    pub(crate) fn fallback_text(&self, hidden: bool) -> String {
        match self {
            Self::Ready { image, .. } => {
                let dimensions = image.dimensions();
                let state = if hidden {
                    "hidden; enable terminal images"
                } else {
                    "unavailable"
                };
                format!(
                    "[image: {} {}x{} ({state})]",
                    image.format().name(),
                    dimensions.width(),
                    dimensions.height(),
                )
            }
            Self::Placeholder(reason) => reason.text().to_owned(),
        }
    }
}

/// Why an image has a text placeholder instead of an owned payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ToolImagePlaceholder {
    NotInline,
    Invalid,
    ImageByteLimit,
    PerItemByteLimit,
    PerItemImageLimit,
    SessionImageLimit,
    SessionByteLimit,
    TerminalRegistryLimit,
    /// Released to keep the newest images within the session retention bound.
    OlderImageReleased,
    /// Coarse live-owner omission, not exact parity with durable-image reasons.
    OwnerPresentationBoundary,
}

impl ToolImagePlaceholder {
    fn text(self) -> &'static str {
        match self {
            Self::OwnerPresentationBoundary => "[image unavailable: owner presentation boundary]",
            Self::NotInline => "[image unavailable: inline payload required]",
            Self::Invalid => "[image unavailable: invalid inline payload]",
            Self::ImageByteLimit => "[image unavailable: image byte limit]",
            Self::PerItemByteLimit => "[image unavailable: tool-result byte limit]",
            Self::PerItemImageLimit => "[image unavailable: tool-result image limit]",
            Self::SessionImageLimit => "[image unavailable: session image limit]",
            Self::SessionByteLimit => "[image unavailable: session byte limit]",
            Self::TerminalRegistryLimit => "[image unavailable: terminal image limit]",
            Self::OlderImageReleased => "[older image released: newer images are kept in view]",
        }
    }
}

/// Accounting for validated images retained by one interactive session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ToolImageBudget {
    image_count: usize,
    image_bytes: usize,
}

impl ToolImageBudget {
    fn can_retain(&self, bytes: usize) -> Result<(), ToolImagePlaceholder> {
        if self.image_count >= MAX_SESSION_TOOL_RESULT_IMAGES {
            return Err(ToolImagePlaceholder::SessionImageLimit);
        }
        if self.image_bytes.saturating_add(bytes) > MAX_SESSION_TOOL_RESULT_IMAGE_BYTES {
            return Err(ToolImagePlaceholder::SessionByteLimit);
        }
        Ok(())
    }

    fn fits(&self, bytes: usize) -> bool {
        self.can_retain(bytes).is_ok()
    }

    fn release(&mut self, bytes: usize) {
        self.image_count = self.image_count.saturating_sub(1);
        self.image_bytes = self.image_bytes.saturating_sub(bytes);
    }

    /// Release the oldest retained images, in the given order, until an image
    /// of `bytes` fits. Returns the terminal IDs of released placements so the
    /// caller can retire them; the session journal is never touched.
    pub(crate) fn release_oldest<'a>(
        &mut self,
        bytes: usize,
        oldest_first: impl IntoIterator<Item = &'a mut ToolResultImage>,
    ) -> Vec<ImageId> {
        let mut released = Vec::new();
        for image in oldest_first {
            if self.fits(bytes) {
                break;
            }
            let Some(len) = image.byte_len() else {
                continue;
            };
            if let Some(id) = image.id() {
                released.push(id);
            }
            image.replace_with_placeholder(ToolImagePlaceholder::OlderImageReleased);
            self.release(len);
        }
        released
    }

    fn retain(&mut self, bytes: usize) {
        self.image_count = self.image_count.saturating_add(1);
        self.image_bytes = self.image_bytes.saturating_add(bytes);
    }

    /// Re-account one already validated payload while rebuilding the visible
    /// transcript, preserving the precise bounded fallback when it no longer
    /// fits the session budget.
    pub(crate) fn retain_existing(&mut self, bytes: usize) -> Result<(), ToolImagePlaceholder> {
        self.can_retain(bytes)?;
        self.retain(bytes);
        Ok(())
    }
}

/// Product-level limits used for every parse and placement revalidation.
pub(crate) fn tool_image_limits() -> ImageLimits {
    ImageLimits::default()
        .with_max_payload_bytes(MAX_TOOL_RESULT_IMAGE_BYTES)
        .expect("fixed tool image payload limit is valid")
}

/// Project ordered tool-result image media into bounded opaque storage.
///
/// Non-inline image sources are never resolved. Invalid and over-budget image
/// parts become small deterministic placeholders, preserving result ordering
/// without retaining a path, URL, provider reference, or raw payload.
pub(crate) fn project_tool_images<'a>(
    media: impl IntoIterator<Item = &'a Media>,
    session_budget: &mut ToolImageBudget,
    make_room: &mut dyn FnMut(&mut ToolImageBudget, usize),
) -> Vec<ToolResultImage> {
    let mut images = Vec::new();
    let mut item_count = 0usize;
    let mut item_bytes = 0usize;
    for media in media {
        let Media::Image(image) = media else {
            continue;
        };
        if item_count >= MAX_TOOL_RESULT_IMAGES_PER_ITEM {
            images.push(ToolResultImage::Placeholder(
                ToolImagePlaceholder::PerItemImageLimit,
            ));
            break;
        }
        item_count = item_count.saturating_add(1);
        let ImageSource::Inline(data) = &image.source else {
            images.push(ToolResultImage::Placeholder(
                ToolImagePlaceholder::NotInline,
            ));
            continue;
        };
        let bytes = data.len();
        let placeholder = if bytes > MAX_TOOL_RESULT_IMAGE_BYTES {
            Some(ToolImagePlaceholder::ImageByteLimit)
        } else if item_bytes.saturating_add(bytes) > MAX_TOOL_RESULT_IMAGE_BYTES_PER_ITEM {
            Some(ToolImagePlaceholder::PerItemByteLimit)
        } else {
            if !session_budget.fits(bytes) {
                make_room(session_budget, bytes);
            }
            session_budget.can_retain(bytes).err()
        };
        if let Some(placeholder) = placeholder {
            images.push(ToolResultImage::Placeholder(placeholder));
            continue;
        }
        let Ok(image) =
            TerminalImage::from_slice_with_metadata(data, Default::default(), &tool_image_limits())
        else {
            images.push(ToolResultImage::Placeholder(ToolImagePlaceholder::Invalid));
            continue;
        };
        item_bytes = item_bytes.saturating_add(bytes);
        session_budget.retain(bytes);
        images.push(ToolResultImage::ready(image));
    }
    images
}

/// Project the explicitly opted-in owner's ToolFinished image copy. A bounded
/// metadata flag supplies overflow feedback without manufacturing Media bytes.
pub(crate) fn project_tool_output_images(
    output: &octet_agent::ToolOutput,
    session_budget: &mut ToolImageBudget,
    make_room: &mut dyn FnMut(&mut ToolImageBudget, usize),
) -> Vec<ToolResultImage> {
    let mut images = project_tool_images(output.media(), session_budget, make_room);
    if output.presentation_images_omitted() {
        images.push(ToolResultImage::Placeholder(
            ToolImagePlaceholder::OwnerPresentationBoundary,
        ));
    }
    images
}

/// Read the durable presentation diff a tool attached to its result metadata.
/// Edit and write keep their diffs out of the model-visible text; the card
/// renders whatever this returns.
pub(crate) fn presentation_diff_metadata(output: &octet_agent::ToolOutput) -> Option<String> {
    output
        .metadata()
        .and_then(|value| value.get("diff"))
        .and_then(serde_json::Value::as_str)
        .filter(|diff| !diff.trim().is_empty())
        .map(str::to_owned)
}

/// Activity families presented as one quiet row in Still. Exploration, edits,
/// web activity, MCP, and computer-use stay separate; delegation remains on its
/// existing subagent presentation. A change of family closes the preceding
/// group even when a model response contains no prose.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ToolActivityKind {
    Explore,
    Edit,
    WebSearch,
    WebFetch,
    Mcp,
    ComputerUse,
}

impl ToolActivityKind {
    pub(crate) fn for_name(name: &str) -> Option<Self> {
        match name {
            "read" | "bash" | "exec" => Some(Self::Explore),
            "edit" | "write" => Some(Self::Edit),
            "web_search" => Some(Self::WebSearch),
            "web_fetch" => Some(Self::WebFetch),
            name if name.starts_with("mcp_") => Some(Self::Mcp),
            name if name.starts_with("computer_use_") => Some(Self::ComputerUse),
            _ => None,
        }
    }
}

/// Contiguous calls, with unique file paths counted rather than read/edit
/// chunks. Child tool cards retain the paths and commands for disclosure.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ToolActivityGroup {
    pub(crate) member_ids: Vec<ToolCallId>,
    pub(crate) read_files: usize,
    pub(crate) commands: usize,
    pub(crate) edited_files: usize,
    pub(crate) web_searches: usize,
    pub(crate) web_fetches: usize,
    pub(crate) mcp_calls: usize,
    pub(crate) computer_use_actions: usize,
    pub(crate) file_paths: Vec<String>,
}

impl ToolActivityGroup {
    pub(crate) fn kind(&self) -> ToolActivityKind {
        if self.edited_files > 0 {
            ToolActivityKind::Edit
        } else if self.web_searches > 0 {
            ToolActivityKind::WebSearch
        } else if self.web_fetches > 0 {
            ToolActivityKind::WebFetch
        } else if self.mcp_calls > 0 {
            ToolActivityKind::Mcp
        } else if self.computer_use_actions > 0 {
            ToolActivityKind::ComputerUse
        } else {
            ToolActivityKind::Explore
        }
    }

    pub(crate) fn add(&mut self, id: ToolCallId, name: &str, args: &serde_json::Value) {
        match name {
            "read" | "edit" | "write" => {
                let path = args
                    .get("path")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("<{}>", id.0));
                if !self.file_paths.contains(&path) {
                    self.file_paths.push(path);
                    if name == "read" {
                        self.read_files += 1;
                    } else {
                        self.edited_files += 1;
                    }
                }
            }
            "bash" | "exec" => self.commands += 1,
            "web_search" => self.web_searches += 1,
            "web_fetch" => self.web_fetches += 1,
            name if name.starts_with("mcp_") => self.mcp_calls += 1,
            name if name.starts_with("computer_use_") => self.computer_use_actions += 1,
            _ => unreachable!("only activity tools are grouped"),
        }
        self.member_ids.push(id);
    }

    pub(crate) fn merge(&mut self, other: Self) {
        let kind = other.kind();
        for path in other.file_paths {
            if !self.file_paths.contains(&path) {
                self.file_paths.push(path);
                match kind {
                    ToolActivityKind::Explore => self.read_files += 1,
                    ToolActivityKind::Edit => self.edited_files += 1,
                    ToolActivityKind::WebSearch
                    | ToolActivityKind::WebFetch
                    | ToolActivityKind::Mcp
                    | ToolActivityKind::ComputerUse => {}
                }
            }
        }
        self.commands += other.commands;
        self.web_searches += other.web_searches;
        self.web_fetches += other.web_fetches;
        self.mcp_calls += other.mcp_calls;
        self.computer_use_actions += other.computer_use_actions;
        self.member_ids.extend(other.member_ids);
    }
}

/// Contiguous same-family calls from one assistant message. The live and
/// replay projections may extend these groups across tool-only responses.
pub(crate) fn tool_activity_groups(message: &AssistantMessage) -> Vec<ToolActivityGroup> {
    let mut groups = Vec::new();
    let mut current = ToolActivityGroup::default();
    let mut current_kind = None;
    let finish = |current: &mut ToolActivityGroup, groups: &mut Vec<ToolActivityGroup>| {
        if current.member_ids.len() >= 2 {
            groups.push(std::mem::take(current));
        } else {
            *current = ToolActivityGroup::default();
        }
    };

    for part in &message.content {
        let AssistantPart::ToolCall(call) = part else {
            finish(&mut current, &mut groups);
            current_kind = None;
            continue;
        };
        let kind = ToolActivityKind::for_name(&call.name);
        if kind != current_kind {
            finish(&mut current, &mut groups);
            current_kind = kind;
        }
        if kind.is_some() {
            current.add(
                call.id.clone(),
                &call.name,
                &call.arguments_value().unwrap_or_default(),
            );
        }
    }
    finish(&mut current, &mut groups);
    groups
}

/// One displayable item reconstructed from a session's active branch.
#[derive(Clone, Debug, PartialEq)]
pub enum TranscriptItem {
    User {
        text: String,
        /// Model that was active when this prompt was submitted, so the
        /// prompt card can be rendered in that model's accent colour.
        model_lab: Option<ModelLab>,
        /// Exact immutable sRGB gutter colour recorded with the prompt.
        prompt_color: Option<String>,
    },
    /// Visible extension message, distinct from user-authored prompts.
    CustomMessage {
        id: octet_agent::EntryId,
        timestamp_unix_ms: Option<u64>,
        content: octet_agent::session::CustomMessageContent,
        custom_type: String,
        text: String,
        details: Option<serde_json::Value>,
    },
    /// Inert private record, visible only through its namespace's renderer.
    PrivateEntry {
        namespace: String,
        entry: serde_json::Value,
    },
    /// Exact non-model tool details retained independently of the display text.
    ToolPresentation {
        id: ToolCallId,
        result: Option<serde_json::Value>,
        codemode: Option<std::sync::Arc<crate::tui::view::codemode_render::CodemodeDetails>>,
    },
    Assistant(String),
    /// The turn ended in an error. octet's own note to the model is not shown.
    TurnFailed,
    Reasoning(String),
    ToolCall {
        id: ToolCallId,
        name: String,
        args: serde_json::Value,
    },
    ToolActivityGroup(ToolActivityGroup),
    ToolResult {
        id: ToolCallId,
        text: String,
        is_error: bool,
        /// Recorded monotonic elapsed time, or a legacy wall-clock estimate.
        duration: Option<std::time::Duration>,
        /// Opaque bounded image projection. Text/copy/plain surfaces ignore
        /// this field and retain their existing payload-free semantics.
        images: Vec<ToolResultImage>,
        /// Durable presentation diff from the tool's result metadata. This is
        /// the model-invisible `ToolOutputDetails` channel, not replay text.
        diff: Option<String>,
    },
    CompactionMarker {
        summary: String,
    },
    NativeCompactionMarker,
}

fn tool_result_text(parts: &[ToolResultPart]) -> String {
    parts
        .iter()
        .filter_map(|part| match part {
            ToolResultPart::Text(text) => Some(text.as_str()),
            ToolResultPart::Media(_) => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn human_bytes(len: u64) -> String {
    if len >= 1024 * 1024 {
        format!("{:.1} MB", len as f64 / (1024.0 * 1024.0))
    } else if len >= 1024 {
        format!("{:.1} KB", len as f64 / 1024.0)
    } else {
        format!("{len} B")
    }
}

fn media_marker(media: &octet_ai::Media) -> String {
    match media {
        octet_ai::Media::Image(image) => {
            let mime = image
                .media_type
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_else(|| "image".into());
            match &image.source {
                octet_ai::ImageSource::Inline(data) => {
                    format!("[image {mime} · {}]", human_bytes(data.len() as u64))
                }
                _ => format!("[image {mime}]"),
            }
        }
        octet_ai::Media::Audio(audio) => {
            let format = format!("{:?}", audio.format).to_lowercase();
            match &audio.payload {
                octet_ai::AudioPayload::Inline(data) => {
                    format!("[audio {format} · {}]", human_bytes(data.len() as u64))
                }
                _ => format!("[audio {format}]"),
            }
        }
        octet_ai::Media::Video(video) => {
            format!("[video · {}]", human_bytes(video.data.len() as u64))
        }
        octet_ai::Media::Document(document) => format!(
            "[PDF {} · {}]",
            document.file_name(),
            human_bytes(document.data.len() as u64)
        ),
    }
}

/// Prefer the original monotonic measurement; old sessions may only have a
/// wall-clock window, which is an approximation with different boundaries.
fn tool_result_duration(metadata: Option<&EntryMetadata>) -> Option<std::time::Duration> {
    let metadata = metadata?;
    metadata
        .tool_duration_us
        .map(std::time::Duration::from_micros)
        .or_else(|| {
            Some(std::time::Duration::from_millis(
                metadata
                    .tool_finished_unix_ms?
                    .saturating_sub(metadata.tool_started_unix_ms?),
            ))
        })
}

/// Presentation diff recorded in the tool result's durable metadata.
fn tool_result_diff(metadata: Option<&EntryMetadata>) -> Option<String> {
    metadata
        .and_then(|metadata| metadata.tool_output.as_ref())
        .and_then(|details| details.metadata())
        .and_then(|value| value.get("diff"))
        .and_then(serde_json::Value::as_str)
        .filter(|diff| !diff.is_empty())
        .map(str::to_owned)
}

fn push_message(
    items: &mut Vec<TranscriptItem>,
    image_budget: &mut ToolImageBudget,
    message: &Message,
    model_lab: Option<ModelLab>,
    prompt_color: Option<String>,
    display_text: Option<&str>,
    metadata: Option<&EntryMetadata>,
) {
    match message {
        Message::User(user) => {
            if let Some(text) = display_text.filter(|_| {
                !user
                    .content
                    .iter()
                    .any(|part| matches!(part, UserPart::ToolResult(_)))
            }) {
                items.push(TranscriptItem::User {
                    text: text.to_owned(),
                    model_lab,
                    prompt_color,
                });
                return;
            }
            let contains_tool_result = user
                .content
                .iter()
                .any(|part| matches!(part, UserPart::ToolResult(_)));
            let prompt_color = (!contains_tool_result).then_some(prompt_color).flatten();
            // Chat lowering alone emits [one ToolResult, Media...], with
            // text-only result content. Do not capture ordinary user attachments
            // or arbitrary mixed user/tool messages as tool presentation images.
            let adjacent_tool_media = match user.content.as_slice() {
                [UserPart::ToolResult(result), rest @ ..]
                    if result
                        .content
                        .iter()
                        .all(|part| matches!(part, ToolResultPart::Text(_)))
                        && rest.iter().all(|part| matches!(part, UserPart::Media(_))) =>
                {
                    rest
                }
                _ => &[],
            };
            let mut text = String::new();
            for part in &user.content {
                match part {
                    UserPart::Text(value) => text.push_str(value),
                    UserPart::ToolResult(result) => {
                        // Flush the accumulated text run first so interleaved
                        // text and tool results keep their original order.
                        if !text.is_empty() {
                            items.push(TranscriptItem::User {
                                text: std::mem::take(&mut text),
                                model_lab,
                                prompt_color: prompt_color.clone(),
                            });
                        }
                        let details = metadata.and_then(|metadata| metadata.tool_output.as_ref());
                        let presentation = if details.is_some()
                            || !adjacent_tool_media.is_empty()
                            || !matches!(result.content.as_slice(), [ToolResultPart::Text(_)])
                        {
                            let output = octet_agent::ToolOutput::from_content_parts(
                                result
                                    .content
                                    .iter()
                                    .map(|part| match part {
                                        ToolResultPart::Text(text) => {
                                            octet_agent::ToolOutputContentPart::Text(text.clone())
                                        }
                                        ToolResultPart::Media(media) => {
                                            octet_agent::ToolOutputContentPart::Media(media.clone())
                                        }
                                    })
                                    .chain(adjacent_tool_media.iter().filter_map(
                                        |part| match part {
                                            UserPart::Media(media) => {
                                                Some(octet_agent::ToolOutputContentPart::Media(
                                                    media.clone(),
                                                ))
                                            }
                                            _ => None,
                                        },
                                    )),
                            )
                            .with_is_error(result.is_error)
                            .try_with_details(
                                details
                                    .and_then(|details| details.structured_content())
                                    .cloned(),
                                details.and_then(|details| details.metadata()).cloned(),
                            )
                            .expect("validated durable tool details");
                            Some(crate::tui::view::transcript_extensions::tool_result(
                                &output,
                            ))
                        } else {
                            None
                        };
                        // Hydration keeps the newest images: older retained
                        // ones are released as later results need room.
                        let images = project_tool_images(
                            result
                                .content
                                .iter()
                                .filter_map(|part| match part {
                                    ToolResultPart::Media(media) => Some(media),
                                    ToolResultPart::Text(_) => None,
                                })
                                .chain(adjacent_tool_media.iter().filter_map(|part| match part {
                                    UserPart::Media(media) => Some(media),
                                    _ => None,
                                })),
                            image_budget,
                            &mut |budget, bytes| {
                                budget.release_oldest(
                                    bytes,
                                    items.iter_mut().flat_map(|item| match item {
                                        TranscriptItem::ToolResult { images, .. } => {
                                            images.as_mut_slice()
                                        }
                                        _ => &mut [],
                                    }),
                                );
                            },
                        );
                        items.push(TranscriptItem::ToolResult {
                            id: result.tool_call_id.clone(),
                            text: tool_result_text(&result.content),
                            is_error: result.is_error,
                            duration: tool_result_duration(metadata),
                            diff: tool_result_diff(metadata),
                            images,
                        });
                        if let Some(presentation) = presentation {
                            items.push(TranscriptItem::ToolPresentation {
                                id: result.tool_call_id.clone(),
                                result: presentation,
                                codemode: details
                                    .and_then(|details| details.metadata())
                                    .and_then(crate::tui::view::codemode_render::details),
                            });
                        }
                    }
                    UserPart::Media(Media::Image(_)) if !adjacent_tool_media.is_empty() => {}
                    UserPart::Media(media) => text.push_str(&media_marker(media)),
                }
            }
            if !text.is_empty() {
                items.push(TranscriptItem::User {
                    text,
                    model_lab,
                    prompt_color,
                });
            }
        }
        Message::Assistant(assistant) => {
            let mut groups = tool_activity_groups(assistant).into_iter().peekable();
            for part in &assistant.content {
                match part {
                    AssistantPart::Text(text) => {
                        items.push(TranscriptItem::Assistant(text.clone()))
                    }
                    AssistantPart::Reasoning(reasoning) => {
                        if let Some(text) = &reasoning.text {
                            items.push(TranscriptItem::Reasoning(text.clone()));
                        }
                    }
                    AssistantPart::ToolCall(call) => {
                        if groups
                            .peek()
                            .is_some_and(|group| group.member_ids.first() == Some(&call.id))
                        {
                            items.push(TranscriptItem::ToolActivityGroup(
                                groups.next().expect("peeked activity group"),
                            ));
                        }
                        let args = call.arguments_value().unwrap_or(serde_json::Value::Null);
                        items.push(TranscriptItem::ToolCall {
                            id: call.id.clone(),
                            name: call.name.clone(),
                            args,
                        });
                    }
                    AssistantPart::Media(_) | AssistantPart::ProviderMetadata(_) => {}
                }
            }
        }
    }
}

fn active_branch_tail_from<'a>(
    session: &'a Session,
    head: Option<&'a octet_agent::EntryId>,
    max_entries: Option<usize>,
) -> anyhow::Result<(Vec<&'a Entry>, bool)> {
    let mut entries = Vec::new();
    let mut displayable_entries = 0usize;
    let mut cursor = head;
    let mut truncated = false;
    while let Some(id) = cursor {
        if max_entries.is_some_and(|limit| displayable_entries >= limit) {
            truncated = true;
            break;
        }
        let entry = session
            .entry(id)
            .ok_or_else(|| anyhow::anyhow!("dangling session entry {}", id.0))?;
        if matches!(
            &entry.value,
            EntryValue::Message(_)
                | EntryValue::Compaction { .. }
                | EntryValue::BranchSummary { .. }
                | EntryValue::ResponsesCompaction { .. }
        ) {
            displayable_entries = displayable_entries.saturating_add(1);
        }
        entries.push(entry);
        cursor = entry.parent.as_ref();
    }
    // A user tool-result entry normally follows the assistant tool call it
    // completes. ResponsesTurn and other display-invisible records can sit
    // between that pair, so walk through them and include the next displayable
    // parent whenever the bounded cut would otherwise show an orphan result.
    if truncated
        && entries.last().is_some_and(|entry| {
            matches!(
                &entry.value,
                EntryValue::Message(Message::User(user))
                    if user
                        .content
                        .iter()
                        .any(|part| matches!(part, UserPart::ToolResult(_)))
            )
        })
    {
        while let Some(id) = cursor {
            let entry = session
                .entry(id)
                .ok_or_else(|| anyhow::anyhow!("dangling session entry {}", id.0))?;
            entries.push(entry);
            cursor = entry.parent.as_ref();
            if matches!(
                &entry.value,
                EntryValue::Message(_)
                    | EntryValue::Compaction { .. }
                    | EntryValue::BranchSummary { .. }
                    | EntryValue::ResponsesCompaction { .. }
            ) {
                break;
            }
        }
    }
    entries.reverse();
    Ok((entries, truncated))
}

fn hydrate_entries_with_image_budget(
    entries: Vec<&Entry>,
) -> (Vec<TranscriptItem>, ToolImageBudget) {
    // Pair results only with the assistant turn they follow. Provider call IDs
    // are not guaranteed globally unique across a long session, so one later
    // turn reusing an ID must not make an older interrupted call look durable.
    // This reverse pass is linear in entries and message parts.
    let mut following_results = HashMap::<ToolCallId, usize>::new();
    let mut interrupted_calls = HashSet::new();
    for entry in entries.iter().rev() {
        match &entry.value {
            EntryValue::Message(Message::User(user)) => {
                for result in user.content.iter().filter_map(|part| match part {
                    UserPart::ToolResult(result) => Some(result),
                    _ => None,
                }) {
                    *following_results
                        .entry(result.tool_call_id.clone())
                        .or_default() += 1;
                }
            }
            EntryValue::Message(Message::Assistant(assistant)) => {
                for (part_index, call) in
                    assistant
                        .content
                        .iter()
                        .enumerate()
                        .filter_map(|(index, part)| match part {
                            AssistantPart::ToolCall(call) => Some((index, call)),
                            _ => None,
                        })
                {
                    let paired = following_results.get_mut(&call.id).is_some_and(|count| {
                        if *count == 0 {
                            false
                        } else {
                            *count -= 1;
                            true
                        }
                    });
                    if !paired {
                        interrupted_calls.insert((entry.id.clone(), part_index));
                    }
                }
                following_results.clear();
            }
            _ => {}
        }
    }
    // Track the active model through the session so user prompts can be
    // rendered in the accent of the model they were sent to.
    let mut active_lab: Option<ModelLab> = None;
    let mut active_model: Option<String> = None;
    let mut items = Vec::new();
    let mut image_budget = ToolImageBudget::default();
    for entry in entries {
        if let Some(metadata) = &entry.metadata {
            for namespace in metadata.extension_metadata.keys() {
                if let Some(value) =
                    octet_agent::extension_process::transcript_private_entry(entry, namespace)
                {
                    items.push(TranscriptItem::PrivateEntry {
                        namespace: namespace.clone(),
                        entry: value,
                    });
                }
            }
        }
        if let Some(custom) = entry
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.custom_message.as_ref())
        {
            if custom.display {
                items.push(TranscriptItem::CustomMessage {
                    id: entry.id.clone(),
                    timestamp_unix_ms: entry.timestamp_unix_ms,
                    content: custom.content.clone(),
                    custom_type: custom.custom_type.clone(),
                    text: custom.text(),
                    details: custom.details.clone(),
                });
            }
            continue;
        }
        match &entry.value {
            EntryValue::Message(message) => {
                // New sessions attach the exact prompt model/source to the
                // message entry. Legacy sessions fall back only to historical
                // config markers on this branch; the currently selected model
                // is never consulted during replay.
                let prompt_lab = entry
                    .metadata
                    .as_ref()
                    .and_then(|metadata| metadata.prompt_model_source.as_deref())
                    .and_then(ModelLab::from_key)
                    .or_else(|| {
                        entry
                            .metadata
                            .as_ref()
                            .and_then(|metadata| metadata.prompt_model.as_ref())
                            .and_then(|model| crate::tui::theme::classify_model_text(&model.0))
                    })
                    .or(active_lab);
                // The stored colour is authoritative forever. Older sessions
                // derive a deterministic fallback only from durable identity
                // on this branch, never from the model selected at resume.
                let prompt_color = entry
                    .metadata
                    .as_ref()
                    .and_then(|metadata| metadata.prompt_color.clone())
                    .or_else(|| {
                        entry
                            .metadata
                            .as_ref()
                            .and_then(|metadata| metadata.prompt_model.as_ref())
                            .map(|model| crate::tui::theme::prompt_color_for_model_id(&model.0))
                    })
                    .or_else(|| {
                        active_model
                            .as_deref()
                            .map(crate::tui::theme::prompt_color_for_model_id)
                    });
                // octet closes a failed turn with a note written for the model.
                // Show that the turn failed, never the note as a reply.
                if entry
                    .metadata
                    .as_ref()
                    .is_some_and(|metadata| metadata.local_synthetic_assistant)
                {
                    items.push(TranscriptItem::TurnFailed);
                    continue;
                }
                let display_text = entry
                    .metadata
                    .as_ref()
                    .and_then(|metadata| metadata.display_text.as_deref());
                push_message(
                    &mut items,
                    &mut image_budget,
                    message,
                    prompt_lab,
                    prompt_color,
                    display_text,
                    entry.metadata.as_ref(),
                );
                // No process from a previous UI instance can still be running.
                // Close an unpaired persisted call visibly instead of reviving
                // it as an active spinner. Agent recovery will durably pair the
                // call before the next provider prompt (safe calls may replay;
                // mutating calls receive an indeterminate error).
                if let Message::Assistant(assistant) = message {
                    for (part_index, call) in assistant.content.iter().enumerate().filter_map(
                        |(index, part)| match part {
                            AssistantPart::ToolCall(call) => Some((index, call)),
                            _ => None,
                        },
                    ) {
                        if interrupted_calls.contains(&(entry.id.clone(), part_index)) {
                            items.push(TranscriptItem::ToolResult {
                                id: call.id.clone(),
                                text: "interrupted before a durable tool result was recorded; this call is not running and will be reconciled before the next prompt".into(),
                                is_error: true,
                                duration: None,
                                diff: None,
                                images: Vec::new(),
                            });
                        }
                    }
                }
            }
            EntryValue::Config { model, .. } => {
                // Update the active model lab whenever a config entry
                // records a model change.
                if let Some(model_name) = model {
                    let lab =
                        crate::tui::theme::classify_model_text(&model_name.to_ascii_lowercase());
                    active_lab = lab;
                    active_model = Some(model_name.clone());
                }
            }
            EntryValue::BranchSummary {
                summary,
                from_entry,
                details,
            } => {
                // A branch handoff is not compaction or a user-authored prompt.
                // Reuse the ordinary custom-message surface without inventing
                // extension ownership or reviving abandoned conversation.
                items.push(TranscriptItem::CustomMessage {
                    id: entry.id.clone(),
                    timestamp_unix_ms: entry.timestamp_unix_ms,
                    content: octet_agent::session::CustomMessageContent::Text(summary.clone()),
                    custom_type: "octet:branch-summary".into(),
                    text: summary.clone(),
                    details: Some(serde_json::json!({"fromId": from_entry.0, "details": details})),
                });
            }
            EntryValue::Compaction { summary, .. } => {
                items.push(TranscriptItem::CompactionMarker {
                    summary: summary.clone(),
                });
            }
            EntryValue::ResponsesCompaction { .. } => {
                items.push(TranscriptItem::NativeCompactionMarker);
            }
            EntryValue::ResponsesTurn { .. }
            | EntryValue::SkillActivated { .. }
            | EntryValue::PromptTemplateSelected { .. }
            | EntryValue::SkillResourceRead { .. }
            | EntryValue::ResponsesSteering { .. }
            | EntryValue::ResponsesReasoning { .. }
            | EntryValue::SkillDeactivated { .. } => {}
        }
    }
    (items, image_budget)
}

/// Rebuild the display transcript by walking head-to-root on the active branch
/// and reversing it into chronological order. Abandoned branches never appear.
#[cfg(test)]
pub fn hydrate_transcript(session: &Session) -> anyhow::Result<Vec<TranscriptItem>> {
    let (entries, _) = active_branch_tail_from(session, session.head_ref(), None)?;
    Ok(hydrate_entries_with_image_budget(entries).0)
}

/// Rebuild an immutable session head and return the exact image budget consumed
/// by the retained opaque projection.
pub(crate) fn hydrate_transcript_at_with_image_budget(
    session: &Session,
    head: &octet_agent::EntryId,
) -> anyhow::Result<(Vec<TranscriptItem>, ToolImageBudget)> {
    let (entries, _) = active_branch_tail_from(session, Some(head), None)?;
    Ok(hydrate_entries_with_image_budget(entries))
}

/// Rebuild only the newest active-branch entries for latency-sensitive first
/// paint. The caller can materialize the full history on the first attempt to
/// scroll past this window.
pub fn hydrate_transcript_tail(
    session: &Session,
    max_entries: usize,
) -> anyhow::Result<(Vec<TranscriptItem>, bool)> {
    let (items, truncated, _) = hydrate_transcript_tail_with_image_budget(session, max_entries)?;
    Ok((items, truncated))
}

/// Tail hydration plus the retained image budget used by the interactive
/// shell's subsequent live tool-result projection.
pub(crate) fn hydrate_transcript_tail_with_image_budget(
    session: &Session,
    max_entries: usize,
) -> anyhow::Result<(Vec<TranscriptItem>, bool, ToolImageBudget)> {
    let (entries, truncated) =
        active_branch_tail_from(session, session.head_ref(), Some(max_entries.max(1)))?;
    let (items, budget) = hydrate_entries_with_image_budget(entries);
    Ok((items, truncated, budget))
}

#[cfg(test)]
mod tests {
    use super::*;
    use octet_agent::{EntryMetadata, EntryValue, Session};
    use octet_ai::{
        AssistantMessage, AssistantPart, ModelId, Protocol, ToolCall, ToolResult, UserMessage,
    };

    #[test]
    fn tool_duration_prefers_monotonic_and_falls_back_for_legacy_sessions() {
        use std::time::Duration;
        let mut metadata = EntryMetadata {
            tool_duration_us: Some(812),
            tool_started_unix_ms: Some(1000),
            tool_finished_unix_ms: Some(1002),
            ..EntryMetadata::default()
        };
        assert_eq!(
            tool_result_duration(Some(&metadata)),
            Some(Duration::from_micros(812))
        );
        metadata.tool_duration_us = None;
        assert_eq!(
            tool_result_duration(Some(&metadata)),
            Some(Duration::from_millis(2))
        );
        metadata.tool_started_unix_ms = None;
        assert_eq!(tool_result_duration(Some(&metadata)), None);
    }

    #[test]
    fn persisted_tool_duration_replays_with_the_live_display() {
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("timing.jsonl");
        let mut session = Session::create(&path).unwrap();
        let mut metadata = EntryMetadata::default();
        let live = metadata.set_tool_duration(Duration::from_nanos(812_999));
        assert_eq!(live, Duration::from_micros(812));
        session
            .append_with_metadata(
                EntryValue::Message(Message::User(UserMessage {
                    content: vec![UserPart::ToolResult(ToolResult {
                        tool_call_id: ToolCallId("timed".into()),
                        content: vec![ToolResultPart::Text("ok".into())],
                        is_error: false,
                        added_tool_names: None,
                        tool_name: None,
                    })],
                })),
                Some(metadata),
            )
            .unwrap();
        drop(session);
        let session = Session::open(&path).unwrap();
        let items = hydrate_transcript(&session).unwrap();
        let resumed = items
            .iter()
            .find_map(|item| match item {
                TranscriptItem::ToolResult { duration, .. } => *duration,
                _ => None,
            })
            .unwrap();
        assert_eq!(crate::presentation::format_duration(live), "812µs");
        assert_eq!(
            crate::presentation::format_duration(live),
            crate::presentation::format_duration(resumed)
        );
    }

    fn user(text: &str) -> EntryValue {
        EntryValue::Message(Message::User(UserMessage {
            content: vec![UserPart::Text(text.into())],
        }))
    }

    fn assistant(text: &str) -> EntryValue {
        EntryValue::Message(Message::Assistant(AssistantMessage {
            content: vec![AssistantPart::Text(text.into())],
            model: ModelId("test".into()),
            protocol: Protocol::OpenAiChat,
        }))
    }

    #[test]
    fn exploration_groups_respect_text_and_non_exploration_boundaries() {
        let call = |id: &str, name: &str| {
            AssistantPart::ToolCall(ToolCall {
                async_execution: false,
                id: ToolCallId(id.into()),
                name: name.into(),
                arguments_json: "{}".into(),
                argument_error: None,
            })
        };
        let message = AssistantMessage {
            content: vec![
                call("r1", "read"),
                call("r2", "read"),
                call("b1", "bash"),
                AssistantPart::Text("analysis".into()),
                call("s1", "bash"),
                call("e1", "edit"),
                call("s2", "bash"),
                call("b2", "exec"),
                call("r3", "read"),
            ],
            model: ModelId("test".into()),
            protocol: Protocol::OpenAiChat,
        };
        let groups = tool_activity_groups(&message);
        assert_eq!(groups.len(), 2);
        assert_eq!(
            groups[0].member_ids,
            ["r1", "r2", "b1"].map(|id| ToolCallId(id.into()))
        );
        assert_eq!((groups[0].read_files, groups[0].commands), (2, 1));
        assert_eq!(
            groups[1].member_ids,
            ["s2", "b2", "r3"].map(|id| ToolCallId(id.into()))
        );
        assert_eq!((groups[1].read_files, groups[1].commands), (1, 2));
    }

    #[test]
    fn activity_groups_keep_web_mcp_and_computer_use_distinct_from_delegation() {
        let call = |id: &str, name: &str| {
            AssistantPart::ToolCall(ToolCall {
                async_execution: false,
                id: ToolCallId(id.into()),
                name: name.into(),
                arguments_json: "{}".into(),
                argument_error: None,
            })
        };
        let message = AssistantMessage {
            content: vec![
                call("ws1", "web_search"),
                call("ws2", "web_search"),
                call("wf1", "web_fetch"),
                call("wf2", "web_fetch"),
                call("mcp1", "mcp_fixture_echo"),
                call("mcp2", "mcp_fixture_write"),
                call("cu1", "computer_use_click"),
                call("cu2", "computer_use_window_state"),
                call("delegate", "delegate"),
            ],
            model: ModelId("test".into()),
            protocol: Protocol::OpenAiChat,
        };
        let groups = tool_activity_groups(&message);
        assert_eq!(groups.len(), 4);
        assert_eq!(groups[0].kind(), ToolActivityKind::WebSearch);
        assert_eq!(groups[0].web_searches, 2);
        assert_eq!(groups[1].kind(), ToolActivityKind::WebFetch);
        assert_eq!(groups[1].web_fetches, 2);
        assert_eq!(groups[2].kind(), ToolActivityKind::Mcp);
        assert_eq!(groups[2].mcp_calls, 2);
        assert_eq!(groups[3].kind(), ToolActivityKind::ComputerUse);
        assert_eq!(groups[3].computer_use_actions, 2);
    }

    #[test]
    fn activity_groups_count_distinct_paths_and_split_exploration_from_edits() {
        let call = |id: &str, name: &str, path: &str| {
            AssistantPart::ToolCall(ToolCall {
                async_execution: false,
                id: ToolCallId(id.into()),
                name: name.into(),
                arguments_json: serde_json::json!({"path": path}).to_string(),
                argument_error: None,
            })
        };
        let message = AssistantMessage {
            content: vec![
                call("r1", "read", "src/a.rs"),
                call("r2", "read", "src/a.rs"),
                call("b1", "bash", ""),
                call("e1", "edit", "src/b.rs"),
                call("w1", "write", "src/b.rs"),
                call("e2", "edit", "src/c.rs"),
                AssistantPart::Text("done".into()),
                call("w2", "write", "src/d.rs"),
            ],
            model: ModelId("test".into()),
            protocol: Protocol::OpenAiChat,
        };
        let groups = tool_activity_groups(&message);
        assert_eq!(groups.len(), 2);
        assert_eq!((groups[0].read_files, groups[0].commands), (1, 1));
        assert_eq!(groups[0].file_paths, ["src/a.rs"]);
        assert_eq!(groups[1].edited_files, 2);
        assert_eq!(groups[1].file_paths, ["src/b.rs", "src/c.rs"]);
        assert_eq!(groups[1].member_ids.len(), 3);
    }

    #[test]
    fn exploration_marker_is_rebuilt_before_its_calls_on_replay() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = Session::create(directory.path().join("session.jsonl")).unwrap();
        let call = |id: &str| ToolCall {
            async_execution: false,
            id: ToolCallId(id.into()),
            name: "read".into(),
            arguments_json: "{\"path\":\"file.rs\"}".into(),
            argument_error: None,
        };
        session
            .append(EntryValue::Message(Message::Assistant(AssistantMessage {
                content: vec![
                    AssistantPart::ToolCall(call("a")),
                    AssistantPart::ToolCall(call("b")),
                ],
                model: ModelId("test".into()),
                protocol: Protocol::OpenAiChat,
            })))
            .unwrap();
        session
            .append(EntryValue::Message(Message::User(UserMessage {
                content: vec![UserPart::ToolResult(ToolResult {
                    tool_call_id: ToolCallId("a".into()),
                    content: vec![ToolResultPart::Text("ok".into())],
                    is_error: false,
                    added_tool_names: None,
                    tool_name: None,
                })],
            })))
            .unwrap();
        let items = hydrate_transcript(&session).unwrap();
        assert!(
            matches!(&items[0], TranscriptItem::ToolActivityGroup(group) if group.member_ids.len() == 2)
        );
        assert!(matches!(&items[1], TranscriptItem::ToolCall { id, .. } if id.0 == "a"));
        assert!(matches!(&items[2], TranscriptItem::ToolCall { id, .. } if id.0 == "b"));
        assert!(
            items
                .iter()
                .skip(3)
                .any(|item| matches!(item, TranscriptItem::ToolResult { id, .. } if id.0 == "a")),
            "{items:?}"
        );
    }

    fn synthetic_png() -> Media {
        Media::image_bytes(
            bytes::Bytes::from_static(&[
                137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0,
                1, 8, 4, 0, 0, 0, 181, 28, 12, 2, 0, 0, 0, 11, 73, 68, 65, 84, 120, 218, 99, 100,
                248, 15, 0, 1, 5, 1, 1, 39, 24, 227, 102, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96,
                130,
            ]),
            "image/png".parse().unwrap(),
        )
    }

    #[test]
    fn a_failed_turn_resumes_as_a_failure_not_as_an_assistant_reply() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = Session::create(directory.path().join("session.jsonl")).unwrap();
        session
            .append(EntryValue::Message(Message::User(UserMessage {
                content: vec![UserPart::Text("question".into())],
            })))
            .unwrap();
        session
            .append_with_metadata(
                assistant("host-only instruction"),
                Some(octet_agent::EntryMetadata {
                    local_synthetic_assistant: true,
                    ..Default::default()
                }),
            )
            .unwrap();
        session.append(assistant("real reply")).unwrap();
        let items = hydrate_transcript(&session).unwrap();
        assert!(
            matches!(
                items.as_slice(),
                [
                    TranscriptItem::User { .. },
                    TranscriptItem::TurnFailed,
                    TranscriptItem::Assistant(reply),
                ] if reply == "real reply"
            ),
            "{items:?}"
        );
    }

    #[test]
    fn tool_images_hydrate_for_nested_and_chat_adjacent_protocol_shapes() {
        for protocol in [
            Protocol::OpenAiChat,
            Protocol::OpenAiResponses,
            Protocol::AnthropicMessages,
        ] {
            let directory = tempfile::tempdir().unwrap();
            let mut session = Session::create(directory.path().join("session.jsonl")).unwrap();
            let mut result = ToolResult {
                tool_call_id: ToolCallId("image-call".into()),
                content: vec![ToolResultPart::Text("read=image".into())],
                is_error: false,
                added_tool_names: None,
                tool_name: None,
            };
            let content = if protocol == Protocol::OpenAiChat {
                vec![
                    UserPart::ToolResult(result),
                    UserPart::Media(synthetic_png()),
                ]
            } else {
                result.content.push(ToolResultPart::Media(synthetic_png()));
                vec![UserPart::ToolResult(result)]
            };
            session
                .append(EntryValue::Message(Message::User(UserMessage { content })))
                .unwrap();
            let items = hydrate_transcript(&session).unwrap();
            assert_eq!(items.len(), 2, "{protocol:?}");
            assert!(
                matches!(&items[1], TranscriptItem::ToolPresentation { result: Some(result), .. } if result["content"].as_array().is_some_and(|parts| parts.iter().any(|part| part["type"] == "image")))
            );
            let TranscriptItem::ToolResult { images, .. } = &items[0] else {
                panic!("tool result")
            };
            assert_eq!(images.len(), 1);
            assert!(
                matches!(&images[0], ToolResultImage::Ready { .. }),
                "{images:?}"
            );
        }
    }

    #[test]
    fn user_attachments_and_mixed_tool_messages_do_not_become_tool_images() {
        let result = ToolResult {
            tool_call_id: ToolCallId("call".into()),
            content: vec![ToolResultPart::Text("done".into())],
            is_error: false,
            added_tool_names: None,
            tool_name: None,
        };
        for content in [
            vec![
                UserPart::Text("look ".into()),
                UserPart::Media(synthetic_png()),
            ],
            vec![
                UserPart::ToolResult(result),
                UserPart::Text("my attachment ".into()),
                UserPart::Media(synthetic_png()),
            ],
        ] {
            let mut items = Vec::new();
            let mut budget = ToolImageBudget::default();
            push_message(
                &mut items,
                &mut budget,
                &Message::User(UserMessage { content }),
                None,
                None,
                None,
                None,
            );
            assert_eq!(budget.image_count, 0);
            assert!(items.iter().any(|item| matches!(item, TranscriptItem::User { text, .. } if text.contains("[image image/png"))));
            assert!(!items.iter().any(|item| matches!(item, TranscriptItem::ToolResult { images, .. } if !images.is_empty())));
        }
    }

    #[test]
    fn tool_image_budget_releases_oldest_images_to_keep_the_newest() {
        let mut budget = ToolImageBudget::default();
        let mut retained: Vec<ToolResultImage> = Vec::new();
        for _ in 0..(MAX_SESSION_TOOL_RESULT_IMAGES * 3) {
            let media = synthetic_png();
            let images = project_tool_images([&media], &mut budget, &mut |budget, bytes| {
                budget.release_oldest(bytes, retained.iter_mut());
            });
            assert!(
                matches!(images.as_slice(), [ToolResultImage::Ready { .. }]),
                "every new screenshot stays displayable: {images:?}"
            );
            retained.extend(images);
        }
        let ready = retained
            .iter()
            .filter(|image| image.byte_len().is_some())
            .count();
        assert_eq!(ready, MAX_SESSION_TOOL_RESULT_IMAGES);
        assert!(retained[retained.len() - MAX_SESSION_TOOL_RESULT_IMAGES..]
            .iter()
            .all(|image| image.byte_len().is_some()));
        assert!(retained[..retained.len() - MAX_SESSION_TOOL_RESULT_IMAGES]
            .iter()
            .all(|image| *image
                == ToolResultImage::Placeholder(ToolImagePlaceholder::OlderImageReleased)));
    }

    #[test]
    fn tool_image_budget_rejects_the_next_session_image() {
        let mut budget = ToolImageBudget::default();
        for _ in 0..MAX_SESSION_TOOL_RESULT_IMAGES {
            assert!(budget.retain_existing(1).is_ok());
        }
        assert_eq!(
            budget.retain_existing(1),
            Err(ToolImagePlaceholder::SessionImageLimit)
        );
    }

    #[test]
    fn walks_the_active_branch_chronologically_and_excludes_abandoned_branch() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = Session::create(directory.path().join("session.jsonl")).unwrap();
        let root = session.append(user("active question")).unwrap();
        let abandoned = session.append(assistant("abandoned answer")).unwrap();
        session.checkout(root).unwrap();
        session.append(assistant("active answer")).unwrap();
        assert_ne!(session.head(), Some(abandoned));

        assert_eq!(
            hydrate_transcript(&session).unwrap(),
            vec![
                TranscriptItem::User {
                    text: "active question".into(),
                    model_lab: None,
                    prompt_color: None,
                },
                TranscriptItem::Assistant("active answer".into()),
            ]
        );
    }

    #[test]
    fn tail_hydration_bounds_resume_work_and_reports_deferred_history() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = Session::create(directory.path().join("session.jsonl")).unwrap();
        for index in 0..100 {
            session.append(user(&format!("prompt {index}"))).unwrap();
        }

        let (items, truncated) = hydrate_transcript_tail(&session, 4).unwrap();
        assert!(truncated);
        assert_eq!(items.len(), 4);
        assert_eq!(
            items,
            (96..100)
                .map(|index| TranscriptItem::User {
                    text: format!("prompt {index}"),
                    model_lab: None,
                    prompt_color: None,
                })
                .collect::<Vec<_>>()
        );

        let (items, truncated) = hydrate_transcript_tail(&session, 100).unwrap();
        assert!(!truncated);
        assert_eq!(items.len(), 100);
    }

    #[test]
    fn resumed_branch_summary_is_visible_and_counts_toward_the_transcript_tail() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let mut session = Session::create(&path).unwrap();
        let kept = session.append(user("kept prompt")).unwrap();
        let abandoned = session.append(user("abandoned work")).unwrap();
        let summary = "# Branch handoff\n\nKeep the exact sentinel.";
        let head = session
            .branch_with_summary(Some(kept), summary.into(), Default::default())
            .unwrap();
        drop(session);

        let resumed = Session::open(path).unwrap();
        let (items, truncated) = hydrate_transcript_tail(&resumed, 1).unwrap();
        assert!(truncated);
        assert_eq!(items.len(), 1);
        assert!(matches!(
            &items[0],
            TranscriptItem::CustomMessage { id, custom_type, text, .. }
                if id == &head && custom_type == "octet:branch-summary" && text == summary
        ));
        assert!(!format!("{:?}", hydrate_transcript(&resumed).unwrap()).contains("abandoned work"));
        assert!(resumed.entry(&abandoned).is_some());
    }

    #[test]
    fn resumed_compaction_retains_the_complete_expandable_summary() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let mut session = Session::create(&path).unwrap();
        let first_kept = session.append(user("kept prompt")).unwrap();
        let summary = "# Earlier work\n\n- retained detail\n- final sentinel";
        session
            .append(EntryValue::Compaction {
                summary: summary.into(),
                first_kept,
                active_skills: Vec::new(),
                skill_resources: Vec::new(),
                details: Default::default(),
                snapcompact: None,
            })
            .unwrap();
        drop(session);

        let resumed = Session::open(path).unwrap();
        assert!(matches!(
            hydrate_transcript(&resumed).unwrap().last(),
            Some(TranscriptItem::CompactionMarker { summary: hydrated }) if hydrated == summary
        ));
    }

    #[test]
    fn resumed_native_compaction_renders_only_a_payload_free_marker() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let mut session = Session::create(&path).unwrap();
        let covered_through = session.append(user("kept prompt")).unwrap();
        session
            .append(EntryValue::ResponsesCompaction {
                endpoint: octet_ai::EndpointId("responses".into()),
                model: ModelId("gpt-test".into()),
                covered_through,
                output: octet_ai::ResponsesOutput::new(vec![octet_ai::ResponsesItem::new(
                    serde_json::json!({
                        "type": "compaction",
                        "encrypted_content": "must-never-render"
                    }),
                )
                .unwrap()]),
            })
            .unwrap();
        drop(session);

        let resumed = Session::open(path).unwrap();
        let items = hydrate_transcript(&resumed).unwrap();
        assert!(matches!(
            items.last(),
            Some(TranscriptItem::NativeCompactionMarker)
        ));
        assert!(!format!("{items:?}").contains("must-never-render"));
    }

    #[test]
    fn user_media_parts_render_as_markers() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = Session::create(directory.path().join("session.jsonl")).unwrap();
        session
            .append(EntryValue::Message(Message::User(UserMessage {
                content: vec![
                    UserPart::Text("look: ".into()),
                    UserPart::Media(octet_ai::Media::image_bytes(
                        bytes::Bytes::from(vec![0u8; 1024]),
                        "image/png".parse().unwrap(),
                    )),
                ],
            })))
            .unwrap();

        let items = hydrate_transcript(&session).unwrap();
        assert!(
            matches!(&items[0], TranscriptItem::User { text, .. } if text == "look: [image image/png · 1.0 KB]")
        );
    }

    #[test]
    fn mixed_text_and_tool_result_parts_keep_their_order() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = Session::create(directory.path().join("session.jsonl")).unwrap();
        session
            .append_with_metadata(
                EntryValue::Message(Message::User(UserMessage {
                    content: vec![
                        UserPart::Text("before".into()),
                        UserPart::ToolResult(ToolResult {
                            tool_call_id: ToolCallId("call-1".into()),
                            content: vec![ToolResultPart::Text("ok".into())],
                            is_error: false,
                            added_tool_names: None,
                            tool_name: None,
                        }),
                        UserPart::Text("after".into()),
                    ],
                })),
                Some(EntryMetadata {
                    prompt_color: Some("#123456".into()),
                    ..EntryMetadata::default()
                }),
            )
            .unwrap();

        assert_eq!(
            hydrate_transcript(&session).unwrap(),
            vec![
                TranscriptItem::User {
                    text: "before".into(),
                    model_lab: None,
                    prompt_color: None,
                },
                TranscriptItem::ToolResult {
                    id: ToolCallId("call-1".into()),
                    text: "ok".into(),
                    is_error: false,
                    duration: None,
                    diff: None,
                    images: Vec::new(),
                },
                TranscriptItem::User {
                    text: "after".into(),
                    model_lab: None,
                    prompt_color: None,
                },
            ]
        );
    }

    #[test]
    fn exact_prompt_colors_survive_model_switch_save_and_resume() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let mut session = Session::create(&path).unwrap();
        session
            .append_with_metadata(
                user("prompt for model A"),
                Some(EntryMetadata {
                    custom_message: None,
                    prompt_model: Some(ModelId("local-alias-a".into())),
                    prompt_model_source: Some("deepseek".into()),
                    prompt_color: Some("#123456".into()),
                    replay_safe_tool_calls: None,
                    tool_composition: None,
                    display_text: None,
                    run_outcome: None,
                    local_synthetic_assistant: false,
                    rejected_audio: None,
                    native_steering: None,
                    tool_output: None,
                    tool_started_unix_ms: None,
                    tool_finished_unix_ms: None,
                    tool_duration_us: None,
                    extension_metadata: Default::default(),
                }),
            )
            .unwrap();
        session
            .append(EntryValue::Config {
                model: Some("local-alias-b".into()),
                reasoning: Some("high".into()),
                reasoning_mode: None,
            })
            .unwrap();
        session
            .append_with_metadata(
                user("prompt for model B"),
                Some(EntryMetadata {
                    custom_message: None,
                    prompt_model: Some(ModelId("local-alias-b".into())),
                    prompt_model_source: Some("anthropic".into()),
                    prompt_color: Some("#abcdef".into()),
                    replay_safe_tool_calls: None,
                    tool_composition: None,
                    display_text: None,
                    run_outcome: None,
                    local_synthetic_assistant: false,
                    rejected_audio: None,
                    native_steering: None,
                    tool_output: None,
                    tool_started_unix_ms: None,
                    tool_finished_unix_ms: None,
                    tool_duration_us: None,
                    extension_metadata: Default::default(),
                }),
            )
            .unwrap();
        drop(session);

        let resumed = Session::open(path).unwrap();
        let prompts = hydrate_transcript(&resumed)
            .unwrap()
            .into_iter()
            .filter_map(|item| match item {
                TranscriptItem::User {
                    text,
                    model_lab,
                    prompt_color,
                } => Some((text, model_lab, prompt_color)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            prompts,
            vec![
                (
                    "prompt for model A".into(),
                    Some(ModelLab::DeepSeek),
                    Some("#123456".into()),
                ),
                (
                    "prompt for model B".into(),
                    Some(ModelLab::Anthropic),
                    Some("#abcdef".into()),
                ),
            ]
        );
    }

    #[test]
    fn legacy_prompts_use_only_historical_config_markers() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = Session::create(directory.path().join("session.jsonl")).unwrap();
        session
            .append(EntryValue::Config {
                model: Some("gpt-5.6".into()),
                reasoning: None,
                reasoning_mode: None,
            })
            .unwrap();
        session.append(user("old A")).unwrap();
        session
            .append(EntryValue::Config {
                model: Some("deepseek-v4".into()),
                reasoning: None,
                reasoning_mode: None,
            })
            .unwrap();
        session.append(user("old B")).unwrap();

        let prompts = hydrate_transcript(&session)
            .unwrap()
            .into_iter()
            .filter_map(|item| match item {
                TranscriptItem::User {
                    model_lab,
                    prompt_color,
                    ..
                } => Some((model_lab, prompt_color)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            prompts,
            vec![
                (
                    Some(ModelLab::OpenAi),
                    Some(crate::tui::theme::prompt_color_for_model_id("gpt-5.6")),
                ),
                (
                    Some(ModelLab::DeepSeek),
                    Some(crate::tui::theme::prompt_color_for_model_id("deepseek-v4")),
                ),
            ]
        );
    }

    #[test]
    fn responses_steering_metadata_does_not_duplicate_the_applied_prompt() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("steering.jsonl");
        let mut session = Session::create(&path).unwrap();
        let input = UserMessage {
            content: vec![UserPart::Text("steered instruction".into())],
        };
        session
            .append(EntryValue::ResponsesSteering {
                endpoint: octet_ai::EndpointId("fixture".into()),
                model: ModelId("fixture".into()),
                operation: "fixture-operation".into(),
                local_id: 1,
                input: Some(input.clone()),
                state: None,
                completed: None,
            })
            .unwrap();
        assert!(hydrate_transcript(&session).unwrap().is_empty());
        session
            .append_with_metadata(
                EntryValue::Message(Message::User(input)),
                Some(EntryMetadata {
                    native_steering: Some(("fixture-operation".into(), 1)),
                    ..EntryMetadata::default()
                }),
            )
            .unwrap();
        drop(session);
        let resumed = Session::open_read_only(&path).unwrap();
        let items = hydrate_transcript(&resumed).unwrap();
        assert_eq!(items.len(), 1);
        assert!(matches!(&items[0], TranscriptItem::User { .. }));
    }

    #[test]
    fn maps_tool_call_and_result_parts() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = Session::create(directory.path().join("session.jsonl")).unwrap();
        session.append(user("read it")).unwrap();
        session
            .append(EntryValue::Message(Message::Assistant(AssistantMessage {
                content: vec![AssistantPart::ToolCall(ToolCall {
                    async_execution: false,
                    id: ToolCallId("call-1".into()),
                    name: "read".into(),
                    arguments_json: r#"{"path":"x"}"#.into(),
                    argument_error: None,
                })],
                model: ModelId("test".into()),
                protocol: Protocol::OpenAiChat,
            })))
            .unwrap();
        session
            .append(EntryValue::Message(Message::User(UserMessage {
                content: vec![UserPart::ToolResult(ToolResult {
                    tool_call_id: ToolCallId("call-1".into()),
                    content: vec![ToolResultPart::Text("contents".into())],
                    is_error: false,
                    added_tool_names: None,
                    tool_name: None,
                })],
            })))
            .unwrap();

        let path = session.path().to_owned();
        drop(session);
        let session = Session::open(path).unwrap();

        let items = hydrate_transcript(&session).unwrap();
        assert_eq!(
            items.len(),
            3,
            "a durable result must not gain a synthetic interruption"
        );
        assert!(matches!(items[1], TranscriptItem::ToolCall { ref name, .. } if name == "read"));
        assert!(
            matches!(items[2], TranscriptItem::ToolResult { ref text, .. } if text == "contents")
        );

        let (tail, truncated) = hydrate_transcript_tail(&session, 1).unwrap();
        assert!(truncated);
        assert!(matches!(tail[0], TranscriptItem::ToolCall { .. }));
        assert!(matches!(tail[1], TranscriptItem::ToolResult { .. }));
    }

    #[test]
    fn responses_sidecar_is_transparent_to_tool_pair_tail_hydration() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = Session::create(directory.path().join("session.jsonl")).unwrap();
        session.append(user("read it")).unwrap();
        let assistant = session
            .append(EntryValue::Message(Message::Assistant(AssistantMessage {
                content: vec![AssistantPart::ToolCall(ToolCall {
                    async_execution: false,
                    id: ToolCallId("call-responses".into()),
                    name: "read".into(),
                    arguments_json: r#"{"path":"x"}"#.into(),
                    argument_error: None,
                })],
                model: ModelId("responses-model".into()),
                protocol: Protocol::OpenAiResponses,
            })))
            .unwrap();
        session
            .append_responses_turn(
                assistant,
                octet_ai::EndpointId("responses-endpoint".into()),
                ModelId("responses-model".into()),
                octet_ai::ResponsesOutput::new(vec![octet_ai::ResponsesItem::new(
                    serde_json::json!({
                        "type": "function_call",
                        "id": "fc_responses",
                        "call_id": "call-responses",
                        "name": "read",
                        "arguments": "{\"path\":\"x\"}"
                    }),
                )
                .unwrap()]),
            )
            .unwrap();
        session
            .append(EntryValue::Message(Message::User(UserMessage {
                content: vec![UserPart::ToolResult(ToolResult {
                    tool_call_id: ToolCallId("call-responses".into()),
                    content: vec![ToolResultPart::Text("contents".into())],
                    is_error: false,
                    added_tool_names: None,
                    tool_name: None,
                })],
            })))
            .unwrap();

        for limit in [1, 2] {
            let (tail, truncated) = hydrate_transcript_tail(&session, limit).unwrap();
            assert!(truncated);
            assert_eq!(tail.len(), 2, "limit {limit}: {tail:?}");
            assert!(matches!(
                &tail[0],
                TranscriptItem::ToolCall { id, .. } if id.0 == "call-responses"
            ));
            assert!(matches!(
                &tail[1],
                TranscriptItem::ToolResult { id, text, .. }
                    if id.0 == "call-responses" && text == "contents"
            ));
        }
    }

    #[test]
    fn restart_closes_an_unpaired_tool_call_instead_of_reviving_a_spinner() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.jsonl");
        let mut session = Session::create(&path).unwrap();
        session.append(user("read it")).unwrap();
        session
            .append(EntryValue::Message(Message::Assistant(AssistantMessage {
                content: vec![AssistantPart::ToolCall(ToolCall {
                    async_execution: false,
                    id: ToolCallId("interrupted-call".into()),
                    name: "read".into(),
                    arguments_json: r#"{"path":"x"}"#.into(),
                    argument_error: None,
                })],
                model: ModelId("test".into()),
                protocol: Protocol::OpenAiChat,
            })))
            .unwrap();
        drop(session);

        let resumed = Session::open(path).unwrap();
        let (tail, truncated) = hydrate_transcript_tail(&resumed, 1).unwrap();
        assert!(truncated);
        assert!(matches!(tail[0], TranscriptItem::ToolCall { .. }));
        assert!(matches!(
            &tail[1],
            TranscriptItem::ToolResult {
                id,
                text,
                is_error: true,
                ..
            }
                if id.0 == "interrupted-call"
                    && text.contains("not running")
                    && text.contains("reconciled")
        ));
    }

    #[test]
    fn reused_call_ids_are_paired_with_only_their_own_assistant_turn() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = Session::create(directory.path().join("session.jsonl")).unwrap();
        for name in ["interrupted", "completed"] {
            session
                .append(EntryValue::Message(Message::Assistant(AssistantMessage {
                    content: vec![AssistantPart::ToolCall(ToolCall {
                        async_execution: false,
                        id: ToolCallId("reused".into()),
                        name: name.into(),
                        arguments_json: "{}".into(),
                        argument_error: None,
                    })],
                    model: ModelId("test".into()),
                    protocol: Protocol::OpenAiChat,
                })))
                .unwrap();
        }
        session
            .append(EntryValue::Message(Message::User(UserMessage {
                content: vec![UserPart::ToolResult(ToolResult {
                    tool_call_id: ToolCallId("reused".into()),
                    content: vec![ToolResultPart::Text("durable".into())],
                    is_error: false,
                    added_tool_names: None,
                    tool_name: None,
                })],
            })))
            .unwrap();

        let items = hydrate_transcript(&session).unwrap();
        assert!(matches!(
            &items[1],
            TranscriptItem::ToolResult { is_error: true, text, .. }
                if text.contains("not running")
        ));
        assert!(matches!(
            &items[3],
            TranscriptItem::ToolResult { is_error: false, text, .. } if text == "durable"
        ));
    }

    #[test]
    fn duplicate_call_ids_in_one_turn_consume_results_only_once() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = Session::create(directory.path().join("session.jsonl")).unwrap();
        session
            .append(EntryValue::Message(Message::Assistant(AssistantMessage {
                content: vec![
                    AssistantPart::ToolCall(ToolCall {
                        async_execution: false,
                        id: ToolCallId("duplicate".into()),
                        name: "first".into(),
                        arguments_json: "{}".into(),
                        argument_error: None,
                    }),
                    AssistantPart::ToolCall(ToolCall {
                        async_execution: false,
                        id: ToolCallId("duplicate".into()),
                        name: "second".into(),
                        arguments_json: "{}".into(),
                        argument_error: None,
                    }),
                ],
                model: ModelId("test".into()),
                protocol: Protocol::OpenAiChat,
            })))
            .unwrap();
        session
            .append(EntryValue::Message(Message::User(UserMessage {
                content: vec![UserPart::ToolResult(ToolResult {
                    tool_call_id: ToolCallId("duplicate".into()),
                    content: vec![ToolResultPart::Text("one durable result".into())],
                    is_error: false,
                    added_tool_names: None,
                    tool_name: None,
                })],
            })))
            .unwrap();

        let items = hydrate_transcript(&session).unwrap();
        assert_eq!(
            items
                .iter()
                .filter(|item| matches!(item, TranscriptItem::ToolCall { .. }))
                .count(),
            2
        );
        assert_eq!(
            items
                .iter()
                .filter(|item| matches!(item, TranscriptItem::ToolResult { is_error: true, .. }))
                .count(),
            1,
            "one durable result must not complete two duplicate call occurrences"
        );
        assert_eq!(
            items
                .iter()
                .filter(|item| matches!(
                    item,
                    TranscriptItem::ToolResult {
                        is_error: false,
                        text,
                        ..
                    } if text == "one durable result"
                ))
                .count(),
            1
        );
    }
}
