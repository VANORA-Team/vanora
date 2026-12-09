//! Undo and redo prompts and the worktree restore confirmation.

use crate::protocol::{RpcCommand, UndoDirection, UndoOptions, UndoPrompt, UndoReply};
use crate::tui::{App, text_util::sanitize_terminal_text};
use unicode_segmentation::UnicodeSegmentation as _;

pub(crate) const PREVIEW_ROWS: usize = 8;

#[derive(Clone)]
pub(crate) struct UndoRequest {
    pub(crate) direction: UndoDirection,
    pub(crate) options: UndoOptions,
}

impl UndoRequest {
    pub(crate) fn new(direction: UndoDirection) -> Self {
        Self {
            direction,
            options: UndoOptions::default(),
        }
    }

    pub(crate) fn command(self, id: String) -> RpcCommand {
        match self.direction {
            UndoDirection::Undo => RpcCommand::Undo {
                id: Some(id),
                options: self.options,
            },
            UndoDirection::Redo => RpcCommand::Redo {
                id: Some(id),
                options: self.options,
            },
        }
    }

    pub(crate) fn is_fresh_undo(&self) -> bool {
        self.direction == UndoDirection::Undo && self.options == UndoOptions::default()
    }

    pub(crate) fn label(&self) -> &'static str {
        title(self.direction)
    }
}

pub(crate) struct UndoDialog {
    pub(crate) direction: UndoDirection,
    pub(crate) message: String,
    pub(crate) details: Vec<String>,
    pub(crate) confirmation: Option<String>,
    pub(crate) conversation_only: bool,
    pub(crate) offset: usize,
}

impl UndoDialog {
    pub(crate) fn title(&self) -> &'static str {
        title(self.direction)
    }

    pub(crate) fn scroll_by(&mut self, rows: isize) {
        self.offset = self
            .offset
            .saturating_add_signed(rows)
            .min(self.details.len().saturating_sub(PREVIEW_ROWS));
    }
}

impl App {
    pub(crate) fn undo_finished(
        &mut self,
        direction: UndoDirection,
        result: Result<UndoReply, String>,
    ) {
        self.undo_dialog = None;
        match result {
            Ok(UndoReply::Applied {
                rounds,
                files,
                prompt,
            }) => {
                self.status = match direction {
                    UndoDirection::Undo => {
                        format!("{rounds} request(s) staged for redo · {files} file(s) restored")
                    }
                    UndoDirection::Redo => {
                        format!("Restored {rounds} request(s) · {files} file(s) restored")
                    }
                };
                if let Some(prompt) = prompt {
                    self.restore_undo_prompt(prompt);
                }
                self.follow_stream_output();
            }
            Ok(UndoReply::QueuedPrompt { prompt }) => {
                self.status = "Withdrew queued request".to_owned();
                self.restore_undo_prompt(prompt);
            }
            Ok(UndoReply::Confirm {
                confirmation,
                message,
                conversation_only,
                files,
            }) => {
                let details = files
                    .into_iter()
                    .flat_map(|file| {
                        std::iter::once(format!("{}  {}", file.action, file.path))
                            .chain(file.patch.lines().map(str::to_owned).collect::<Vec<_>>())
                    })
                    .collect();
                self.undo_dialog = Some(UndoDialog {
                    direction,
                    message,
                    details,
                    confirmation: Some(confirmation),
                    conversation_only,
                    offset: 0,
                });
                self.status = format!("Review {}", title(direction).to_lowercase());
            }
            Ok(UndoReply::Conflict { message, paths }) => {
                self.undo_dialog = Some(UndoDialog {
                    direction,
                    message,
                    details: paths,
                    confirmation: None,
                    conversation_only: false,
                    offset: 0,
                });
                self.status = format!("{} stopped", title(direction));
            }
            Ok(UndoReply::Unavailable { message }) | Err(message) => {
                self.status = sanitize_terminal_text(&message);
            }
        }
    }

    fn restore_undo_prompt(&mut self, prompt: UndoPrompt) {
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
        let Ok(images) = crate::runtime::parse_image_contents(&prompt.images) else {
            self.status
                .push_str(" · some attachments could not be restored");
            return;
        };
        // A saved prompt and an existing draft can together exceed the next
        // submission limits. Keep the current attachments and report overflow.
        for image in images {
            let bytes = self
                .pending_image_source_bytes
                .saturating_add(image.as_bytes().len());
            if self.pending_images.len() >= crate::tui::MAX_PROMPT_IMAGES
                || bytes > crate::tui::MAX_PROMPT_IMAGE_SOURCE_BYTES
            {
                self.status.push_str(" · attachment limit reached");
                break;
            }
            self.pending_image_source_bytes = bytes;
            self.pending_images.push(image);
        }
    }
}

fn title(direction: UndoDirection) -> &'static str {
    match direction {
        UndoDirection::Undo => "Undo",
        UndoDirection::Redo => "Redo",
    }
}
