//! Prompt selection, restore scope and confirmation for `/checkpoint`.

use crate::{App, events::CheckpointRequest, text_util::sanitize_terminal_text};
use unicode_segmentation::UnicodeSegmentation as _;
use vanora_core::protocol::{CheckpointPoint, CheckpointPrompt, CheckpointReply, CheckpointScope};

pub(crate) const LIST_TITLE: &str = "Checkpoint restore";
pub(crate) const LIST_EMPTY_ROW: &str = "No checkpoints to restore";
pub(crate) const PREVIEW_ROWS: usize = 10;
const SCOPES: [CheckpointScope; 3] = [
    CheckpointScope::Both,
    CheckpointScope::Conversation,
    CheckpointScope::Files,
];
pub(crate) fn scope_label(scope: CheckpointScope) -> &'static str {
    match scope {
        CheckpointScope::Both => "Conversation and files",
        CheckpointScope::Conversation => "Conversation only",
        CheckpointScope::Files => "Files only",
    }
}

pub(crate) struct CheckpointPicker {
    pub(crate) points: Vec<CheckpointPoint>,
    pub(crate) selected: usize,
    pub(crate) scope: Option<usize>,
}
impl CheckpointPicker {
    pub(crate) fn new(points: Vec<CheckpointPoint>) -> Self {
        Self {
            points,
            selected: 0,
            scope: None,
        }
    }
    pub(crate) fn point(&self) -> Option<&CheckpointPoint> {
        self.points.get(self.selected)
    }
    pub(crate) fn choices(&self) -> &'static [CheckpointScope] {
        if self.point().is_some_and(|p| p.files) {
            &SCOPES
        } else {
            &[CheckpointScope::Conversation]
        }
    }
    pub(crate) fn selection(&mut self) -> &mut usize {
        self.scope.as_mut().unwrap_or(&mut self.selected)
    }
    pub(crate) fn rows(&self) -> usize {
        if self.scope.is_some() {
            self.choices().len()
        } else {
            self.points.len()
        }
    }
}

pub(crate) struct CheckpointDialog {
    pub(crate) request: CheckpointRequest,
    pub(crate) confirmation: Option<String>,
    pub(crate) message: String,
    pub(crate) details: Vec<String>,
    pub(crate) offset: usize,
}
impl CheckpointDialog {
    pub(crate) fn title(&self) -> &'static str {
        if self.confirmation.is_some() {
            "Restore this checkpoint?"
        } else {
            "Checkpoint stopped"
        }
    }
    pub(crate) fn scroll_by(&mut self, rows: isize) {
        self.offset = self
            .offset
            .saturating_add_signed(rows)
            .min(self.details.len().saturating_sub(PREVIEW_ROWS));
    }
}

impl App {
    pub(crate) fn checkpoint_finished(
        &mut self,
        request: CheckpointRequest,
        result: Result<CheckpointReply, String>,
    ) {
        match result {
            Ok(CheckpointReply::List { points }) => {
                // Escape may have dismissed the picker while the list was in flight.
                if self.checkpoint_picker.is_none() {
                    return;
                }
                self.checkpoint_picker = Some(CheckpointPicker::new(points));
                self.status = if self
                    .checkpoint_picker
                    .as_ref()
                    .is_some_and(|picker| picker.points.is_empty())
                {
                    LIST_EMPTY_ROW.to_owned()
                } else {
                    "Choose a checkpoint · newest first".to_owned()
                };
            }
            Ok(CheckpointReply::Confirm {
                confirmation,
                message,
                files,
            }) => {
                let details = files
                    .into_iter()
                    .flat_map(|file| {
                        std::iter::once(format!("{}  {}", file.action, file.path))
                            .chain(file.patch.lines().map(str::to_owned))
                            .collect::<Vec<_>>()
                    })
                    .collect();

                self.checkpoint_dialog = Some(CheckpointDialog {
                    request,
                    confirmation: Some(confirmation),
                    message,
                    details,
                    offset: 0,
                });
                self.status = "Review the changes before restoring".to_owned();
            }
            Ok(CheckpointReply::Applied { files, prompt }) => {
                self.checkpoint_picker = None;
                self.checkpoint_dialog = None;
                self.status = if files == 0 {
                    "Restored the checkpoint".to_owned()
                } else {
                    format!("Restored the checkpoint · {files} file(s) restored")
                };
                if let Some(prompt) = prompt {
                    self.restore_checkpoint_prompt(prompt);
                }
            }
            Ok(CheckpointReply::Conflict { message, paths }) => {
                self.checkpoint_picker = None;
                self.checkpoint_dialog = Some(CheckpointDialog {
                    request,
                    confirmation: None,
                    message,
                    details: paths,
                    offset: 0,
                });
                self.status =
                    "Checkpoint stopped · the files changed since it was recorded".to_owned();
            }
            Ok(CheckpointReply::Unavailable { message }) | Err(message) => {
                self.checkpoint_picker = None;
                self.checkpoint_dialog = None;
                self.status = sanitize_terminal_text(&message);
            }
        }
    }

    /// Puts the prompt the checkpoint restored back into the editor, appended to any draft.
    fn restore_checkpoint_prompt(&mut self, prompt: CheckpointPrompt) {
        if !prompt.text.is_empty() {
            self.record_prompt_atomic_edit();
            self.cancel_prompt_autocomplete();
            if !self.prompt.trim().is_empty() {
                self.prompt.push_str("\n\n");
            }
            self.prompt.push_str(&prompt.text);
            self.cursor = self.prompt.graphemes(true).count();
            self.reset_prompt_action();
        }
        let Ok(images) = vanora_core::runtime::parse_image_contents(&prompt.images) else {
            self.status
                .push_str(" · some attachments could not be restored");
            return;
        };
        // A restored prompt and an existing draft can together exceed the next submission
        // limits. Keep the current attachments and report the overflow.
        for image in images {
            let bytes = self
                .pending_image_source_bytes
                .saturating_add(image.as_bytes().len());
            if self.pending_images.len() >= crate::MAX_PROMPT_IMAGES
                || bytes > crate::MAX_PROMPT_IMAGE_SOURCE_BYTES
            {
                self.status.push_str(" · attachment limit reached");
                break;
            }
            self.pending_image_source_bytes = bytes;
            self.pending_images.push(image);
        }
    }
}
