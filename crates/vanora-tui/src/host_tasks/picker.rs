//! Browse on the destination Host and return advisory evidence without submitting a task.

use vanora_core::protocol::{
    host_task::{HOST_TASK_CODE_PROBE_SCOPE, HostTaskCodePresence},
    workspace::{HostWorkspace, HostWorkspaceDirectory},
};

use super::*;

const SELECTION_LIFETIME: Duration = Duration::from_secs(15 * 60);

pub(super) struct Picker {
    origin: Origin,
    targets: Vec<Target>,
    host_index: usize,
    destination: Option<Destination>,
    manual_task: Option<String>,
    stage: Stage,
}

enum Stage {
    Host,
    Location(usize),
    Directories {
        view: DirectoryView,
        selected: usize,
    },
    Loading(Box<Stage>),
    Probing,
}

enum DirectoryView {
    Roots(Vec<HostWorkspaceDirectory>),
    Folder {
        root: String,
        workspace: HostWorkspace,
        pages: PageNavigation,
    },
}

struct PageNavigation {
    after: Option<String>,
    previous: Vec<Option<String>>,
    next: Option<String>,
}

enum DirectoryEntry<'a> {
    Current(&'a str),
    Parent(&'a str),
    PreviousPage,
    NextPage,
    Child(&'a HostWorkspaceDirectory),
}

impl DirectoryEntry<'_> {
    fn label(&self) -> &str {
        match self {
            Self::Current(_) => "Select this directory",
            Self::Parent(_) => "..",
            Self::PreviousPage => "Previous page",
            Self::NextPage => "Next page",
            Self::Child(directory) => &directory.name,
        }
    }
}

impl DirectoryView {
    fn entries(&self) -> impl Iterator<Item = DirectoryEntry<'_>> {
        let (current, parent, previous, next, directories) = match self {
            Self::Roots(roots) => (None, None, None, None, roots),
            Self::Folder {
                root,
                workspace,
                pages,
            } => (
                // A filesystem root is a starting point, not an execution directory.
                workspace.parent.as_ref().map(|_| workspace.path.as_str()),
                workspace
                    .parent
                    .as_deref()
                    .filter(|_| workspace.path != *root),
                (!pages.previous.is_empty()).then_some(DirectoryEntry::PreviousPage),
                pages.next.as_ref().map(|_| DirectoryEntry::NextPage),
                &workspace.directories,
            ),
        };
        current
            .into_iter()
            .map(DirectoryEntry::Current)
            .chain(parent.into_iter().map(DirectoryEntry::Parent))
            .chain(previous)
            .chain(next)
            .chain(
                directories
                    .iter()
                    .filter(|directory| {
                        ![".git", ".vanora", ".env"]
                            .iter()
                            .any(|name| directory.name.eq_ignore_ascii_case(name))
                            && !matches!(directory.path.as_str(), "/dev" | "/proc" | "/sys")
                    })
                    .map(DirectoryEntry::Child),
            )
    }

    fn browse(&self, index: usize) -> Option<Choice> {
        let item = self.entries().nth(index)?;
        let (path, parent) = match item {
            DirectoryEntry::Current(path) => {
                return Some(Choice::Use(HostTaskExecution::Directory {
                    path: path.to_owned(),
                }));
            }
            DirectoryEntry::PreviousPage => return self.page(false).map(Choice::Browse),
            DirectoryEntry::NextPage => return self.page(true).map(Choice::Browse),
            DirectoryEntry::Parent(path) => (path, None),
            DirectoryEntry::Child(directory) => (
                directory.path.as_str(),
                match self {
                    Self::Roots(_) => None,
                    Self::Folder { workspace, .. } => Some(workspace.path.clone()),
                },
            ),
        };
        let root = match self {
            Self::Roots(_) => path.to_owned(),
            Self::Folder { root, .. } => root.clone(),
        };
        Some(Choice::Browse(Browse::folder(
            root,
            path.to_owned(),
            parent,
        )))
    }

    fn page(&self, next: bool) -> Option<Browse> {
        let Self::Folder {
            root,
            workspace,
            pages,
        } = self
        else {
            return None;
        };
        let mut previous = pages.previous.clone();
        let after = if next {
            previous.push(pages.after.clone());
            Some(pages.next.clone()?)
        } else {
            previous.pop()?
        };
        Some(Browse::Folder {
            root: root.clone(),
            path: workspace.path.clone(),
            parent: None,
            after,
            previous,
        })
    }

    fn back(&self) -> Option<Browse> {
        match self {
            Self::Roots(_) => None,
            // The Host supplies paths in its own syntax; never navigate above an offered root.
            Self::Folder {
                root, workspace, ..
            } => Some(match &workspace.parent {
                Some(path) if workspace.path != *root => {
                    Browse::folder(root.clone(), path.clone(), None)
                }
                _ => Browse::Roots,
            }),
        }
    }
}

enum Choice {
    Browse(Browse),
    Use(HostTaskExecution),
}

enum Browse {
    Roots,
    Folder {
        root: String,
        path: String,
        parent: Option<String>,
        after: Option<String>,
        previous: Vec<Option<String>>,
    },
}

impl Browse {
    fn folder(root: String, path: String, parent: Option<String>) -> Self {
        Self::Folder {
            root,
            path,
            parent,
            after: None,
            previous: Vec::new(),
        }
    }

    async fn load(self, peer: RemotePeer) -> Result<DirectoryView> {
        match self {
            Self::Roots => Ok(DirectoryView::Roots(
                peer.host_task_directory_roots().await?,
            )),
            Self::Folder {
                root,
                path,
                parent,
                after,
                previous,
            } => {
                let page = peer.host_task_directory(&path, after.as_deref()).await?;
                let workspace = page.workspace;
                // The general workspace browser also resolves aliases. Dispatch only descends
                // to real children of the offered roots, not links that can escape them.
                ensure!(
                    workspace.path == path
                        && parent
                            .as_ref()
                            .is_none_or(|parent| workspace.parent.as_ref() == Some(parent)),
                    "the Host directory moved or resolves outside the selected folder"
                );
                Ok(DirectoryView::Folder {
                    root,
                    workspace,
                    pages: PageNavigation {
                        after,
                        previous,
                        next: page.next,
                    },
                })
            }
        }
    }
}

pub(crate) struct Event {
    generation: u64,
    outcome: Outcome,
}

enum Outcome {
    Directories(Result<DirectoryView>),
    Evidence {
        execution: HostTaskExecution,
        evidence: serde_json::Value,
    },
}

pub(super) fn open(
    tab: &mut Tab,
    origin: Origin,
    targets: Vec<Target>,
    preferred: Option<&str>,
    manual_task: Option<String>,
    requester: Option<UiInteractionRequest>,
) {
    let ui = &mut tab.app.host_tasks;
    ui.selection = None;
    if let Some(requester) = requester.as_ref() {
        ui.last_select = Some(proposal_id(requester));
    }
    if targets.is_empty() {
        let error = anyhow::anyhow!("no destination Vanora Hosts are configured");
        if let Some(requester) = requester {
            reply(tab, requester, Err(error));
        } else {
            report(&mut tab.app, &error.to_string());
        }
        return;
    }
    let host_index = preferred
        .and_then(|preferred| targets.iter().position(|target| target.host == preferred))
        .unwrap_or(0);
    ui.next_request();
    ui.proposal = requester;
    ui.panel = Some(Panel::Picker(Box::new(Picker {
        origin,
        targets,
        host_index,
        destination: None,
        manual_task,
        stage: Stage::Host,
    })));
    tab.app.cancel_prompt_autocomplete();
}

pub(super) fn perform(tab: &mut Tab, hosts: &hosts::Hosts, event_tx: &EventTx, back: bool) {
    let ui = &mut tab.app.host_tasks;
    let Some(Panel::Picker(picker)) = ui.panel.as_mut() else {
        return;
    };
    let choice = if back {
        Ok(picker.back())
    } else {
        picker.choose(hosts)
    };
    let choice = match choice {
        Ok(Some(choice)) => choice,
        Ok(None) => return,
        Err(error) => {
            report(&mut tab.app, &format!("{error:#}"));
            return;
        }
    };
    let Some(destination) = picker.destination.clone() else {
        return;
    };
    let source = picker.origin.source.clone();
    match &choice {
        Choice::Browse(_) => {
            let previous = std::mem::replace(&mut picker.stage, Stage::Probing);
            picker.stage = Stage::Loading(Box::new(previous));
        }
        Choice::Use(_) => picker.stage = Stage::Probing,
    }
    let generation = ui.next_request();
    event(event_tx.clone(), tab.id, async move {
        let outcome = match choice {
            Choice::Browse(browse) => Outcome::Directories(browse.load(destination.peer).await),
            Choice::Use(execution) => {
                let (source, target) = tokio::join!(source.code(), async {
                    match &execution {
                        HostTaskExecution::Directory { path } => destination
                            .peer
                            .host_task_destination_code(path)
                            .await
                            .unwrap_or_else(|error| {
                                HostTaskCodeProbe::unknown(format!("{error:#}"))
                            }),
                        HostTaskExecution::Temporary => HostTaskCodeProbe::empty(),
                    }
                });
                Outcome::Evidence {
                    execution,
                    evidence: evidence(source, target),
                }
            }
        };
        super::Event::Picker(Box::new(Event {
            generation,
            outcome,
        }))
    });
}

pub(super) fn receive(tab: &mut Tab, hosts: &hosts::Hosts, event: Event) {
    let ui = &mut tab.app.host_tasks;
    if ui.request_id != event.generation {
        return;
    }
    match event.outcome {
        Outcome::Directories(result) => {
            let Some(Panel::Picker(picker)) = ui.panel.as_mut() else {
                return;
            };
            let Stage::Loading(previous) = &mut picker.stage else {
                return;
            };
            match result {
                Ok(view) => picker.stage = Stage::Directories { view, selected: 0 },
                Err(error) => {
                    picker.stage = *std::mem::replace(previous, Box::new(Stage::Probing));
                    report(&mut tab.app, &format!("{error:#}"));
                }
            }
        }
        Outcome::Evidence {
            execution,
            evidence,
        } => {
            if !matches!(ui.panel.as_ref(), Some(Panel::Picker(picker)) if matches!(picker.stage, Stage::Probing))
            {
                return;
            }
            let Some(Panel::Picker(picker)) = ui.panel.take() else {
                unreachable!()
            };
            let Picker {
                origin: selected_origin,
                destination,
                manual_task,
                ..
            } = *picker;
            let requester = ui.proposal.take();
            if !origin(tab, hosts).is_ok_and(|current| current.id == selected_origin.id) {
                if let Some(requester) = requester {
                    reply(tab, requester, Err(selection_required()));
                }
                return;
            }
            let selection = Selection {
                id: uuid::Uuid::new_v4().to_string(),
                origin: selected_origin.id,
                destination: destination.expect("the user selected a Host"),
                execution,
                evidence,
                expires_at: Instant::now() + SELECTION_LIFETIME,
                requester: requester.as_ref().map(proposal_id),
            };
            let sent = match requester {
                Some(requester) => reply(tab, requester, Ok(selection.response())),
                None => handoff(
                    tab,
                    manual_task.expect("a manual selection has a task"),
                    &selection,
                ),
            };
            if sent {
                tab.app.host_tasks.selection = Some(selection);
            }
        }
    }
}

pub(super) fn manual_prompt_available(tab: &Tab) -> bool {
    tab.app.state == RunState::Editing
        && !tab.app.needs_login
        && !tab.app.has_pending_session_operation()
}

fn handoff(tab: &mut Tab, task: String, selection: &Selection) -> bool {
    if !manual_prompt_available(tab) {
        report(
            &mut tab.app,
            "Source session is busy; start /host-task new again when it is ready",
        );
        return false;
    }
    let prompt = format!(
        "I want to delegate the following task to the Vanora Host I selected:\n\n{task}\n\n\
         Here is the frontend's selection and read-only code evidence:\n{}\n\n\
         Use this selection with host_tasks instead of asking me to select a directory again. \
         First tell me what the evidence shows and what you recommend, then propose the task for my approval if appropriate. \
         Do not transfer or sync files as part of dispatch.",
        selection.response(),
    );
    if let Some(error) = remote_prompt_size_error(&prompt, &[]) {
        report(&mut tab.app, &error);
        return false;
    }
    crate::run::start_prompt(tab, &prompt, Vec::new())
}

fn evidence(source: HostTaskCodeProbe, destination: HostTaskCodeProbe) -> serde_json::Value {
    use HostTaskCodePresence::{Absent, Present};
    let (equality, basis) = match (source.presence, destination.presence) {
        (Present, Present) => match source.same_code_as(&destination) {
            Some(true) => ("same", "The completed, comparable fingerprints match."),
            Some(false) => (
                "different",
                "The completed, comparable fingerprints differ.",
            ),
            None => (
                "unknown",
                "Complete fingerprints from the same probe profile are unavailable.",
            ),
        },
        (Present, Absent) | (Absent, Present) => (
            "different",
            "Recognized code markers were found on only one side of the probe.",
        ),
        (Absent, Absent) => (
            "unknown",
            "Neither probe found recognized code markers to compare.",
        ),
        _ => (
            "unknown",
            "Code presence is uncertain on at least one side.",
        ),
    };
    serde_json::json!({
        "source": { "presence": source.presence, "detail": source.detail },
        "destination": { "presence": destination.presence, "detail": destination.detail },
        "equality": equality,
        "basis": basis,
        "scope": HOST_TASK_CODE_PROBE_SCOPE,
    })
}

impl Picker {
    fn choose(&mut self, hosts: &hosts::Hosts) -> Result<Option<Choice>> {
        Ok(match &self.stage {
            Stage::Host => {
                let Some(target) = self.targets.get(self.host_index) else {
                    return Ok(None);
                };
                self.destination = Some(Destination {
                    host: target.host.clone(),
                    peer: hosts.peer_for(&target.host)?,
                });
                self.stage = Stage::Location(0);
                None
            }
            Stage::Location(0) => Some(Choice::Browse(Browse::Roots)),
            Stage::Location(_) => Some(Choice::Use(HostTaskExecution::Temporary)),
            Stage::Directories { view, selected } => view.browse(*selected),
            Stage::Loading(_) | Stage::Probing => None,
        })
    }

    fn back(&mut self) -> Option<Choice> {
        match &self.stage {
            Stage::Location(_) => {
                self.destination = None;
                self.stage = Stage::Host;
                None
            }
            Stage::Directories { view, .. } => match view.back() {
                Some(browse) => Some(Choice::Browse(browse)),
                None => {
                    self.stage = Stage::Location(0);
                    None
                }
            },
            _ => None,
        }
    }

    pub(super) fn handle_key(&mut self, key: KeyCode) -> Option<TaskAction> {
        match key {
            KeyCode::Enter => return Some(TaskAction::Pick),
            KeyCode::Backspace | KeyCode::Left => return Some(TaskAction::Back),
            _ => {}
        }
        match &mut self.stage {
            Stage::Host => move_selection(&mut self.host_index, self.targets.len(), key),
            Stage::Location(selected) => move_selection(selected, 2, key),
            Stage::Directories { view, selected } => {
                move_selection(selected, view.entries().count(), key)
            }
            Stage::Loading(_) | Stage::Probing => {}
        }
        None
    }

    pub(super) fn render(&self, width: usize, max_rows: usize) -> Vec<Line<'static>> {
        use crate::widgets::text;
        let row = |style: &'static str, value: &str| {
            Line::from(text::span(
                theme::fg(style),
                text::clip_text(&sanitize_single_line(value), width),
            ))
        };
        let choose = |selected, value: &str| {
            row(
                if selected { "accent" } else { "text" },
                &format!("{} {value}", if selected { "›" } else { " " }),
            )
        };
        let mut lines = vec![Line::default(), row("accent", "── Host dispatch ──")];
        if let Some(destination) = &self.destination {
            lines.push(row("text", &format!("Host  {}", destination.host)));
        }
        let footer = match &self.stage {
            Stage::Host => {
                let visible = max_rows.saturating_sub(lines.len() + 1).clamp(1, 7);
                for (index, target) in self
                    .targets
                    .iter()
                    .enumerate()
                    .skip(self.host_index.saturating_sub(visible - 1))
                    .take(visible)
                {
                    let label = target.purpose.as_ref().map_or_else(
                        || target.host.clone(),
                        |purpose| format!("{} · {purpose}", target.host),
                    );
                    lines.push(choose(index == self.host_index, &label));
                }
                "↑/↓ select Host · Enter continue · Esc cancel"
            }
            Stage::Location(selected) => {
                lines.push(choose(*selected == 0, "Select directory"));
                lines.push(choose(*selected == 1, "Use temporary directory"));
                "↑/↓ choose · Enter continue · Backspace back · Esc cancel"
            }
            Stage::Directories { view, selected } => {
                match view {
                    DirectoryView::Roots(roots) => lines.push(row(
                        "text",
                        if roots.is_empty() {
                            "No directories are available on this Host"
                        } else {
                            "Available directories"
                        },
                    )),
                    DirectoryView::Folder { workspace, .. } => {
                        lines.push(row("text", &workspace.path))
                    }
                }
                let visible = max_rows.saturating_sub(lines.len() + 1).clamp(1, 7);
                for (index, entry) in view
                    .entries()
                    .enumerate()
                    .skip(selected.saturating_sub(visible - 1))
                    .take(visible)
                {
                    lines.push(choose(index == *selected, entry.label()));
                }
                "↑/↓ choose · Enter continue · Backspace back · Esc cancel"
            }
            Stage::Loading(_) => {
                lines.push(row("text", "Reading Host directories…"));
                "Esc cancel"
            }
            Stage::Probing => {
                lines.push(row(
                    "text",
                    "Checking for code at the source and destination…",
                ));
                "Esc cancel"
            }
        };
        lines.push(row("dim", footer));
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::super::OriginId;
    use super::*;

    #[test]
    fn a_short_host_picker_keeps_the_selected_destination_visible() {
        crate::widgets::init_test_theme();
        let picker = Picker {
            origin: Origin {
                id: OriginId {
                    host: "local".to_owned(),
                    session: "session".to_owned(),
                },
                source: Source::Remote {
                    peer: RemotePeer::new("http://127.0.0.1:1", "token").unwrap(),
                    session: "session".to_owned(),
                    workspace: Some("/source".to_owned()),
                },
            },
            targets: (0..10)
                .map(|index| Target {
                    host: format!("host-{index}"),
                    purpose: None,
                })
                .collect(),
            host_index: 9,
            destination: None,
            manual_task: None,
            stage: Stage::Host,
        };

        let rows = picker.render(64, 4);
        assert_eq!(rows.len(), 4);
        assert_eq!(crate::line_text(&rows[2]), "› host-9");
    }

    #[test]
    fn host_task_directory_can_page_forward_and_back_without_a_path_input() {
        let folder = |pages| DirectoryView::Folder {
            root: r"D:\".into(),
            workspace: HostWorkspace {
                path: r"D:\Code".into(),
                parent: Some(r"D:\".into()),
                directories: Vec::new(),
                trusted: None,
            },
            pages,
        };
        let first = folder(PageNavigation {
            after: None,
            previous: vec![],
            next: Some("cursor".into()),
        });
        let Some(Choice::Browse(Browse::Folder {
            after, previous, ..
        })) = first.browse(2)
        else {
            panic!("next page")
        };
        assert_eq!(after.as_deref(), Some("cursor"));
        let last = folder(PageNavigation {
            after,
            previous,
            next: None,
        });
        let Some(Choice::Browse(Browse::Folder {
            after, previous, ..
        })) = last.browse(2)
        else {
            panic!("previous page")
        };
        assert!(after.is_none() && previous.is_empty());
    }
}
