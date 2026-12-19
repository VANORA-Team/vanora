//! Native editing and selection state for a plugin view docked in Settings.

use super::{
    script::{Control, ListItem, MAX_TEXT_BYTES},
    *,
};

pub(crate) enum SettingsControl {
    Text(String),
    Input {
        id: String,
        label: String,
        editor: LineEditor,
    },
    List(SettingsList),
}

impl SettingsControl {
    pub(crate) fn id(&self) -> Option<&str> {
        match self {
            Self::Text(_) => None,
            Self::Input { id, .. } => Some(id),
            Self::List(list) => Some(&list.id),
        }
    }
}

pub(crate) struct SettingsList {
    id: String,
    pub(crate) items: Vec<SettingsItem>,
    pub(crate) query: LineEditor,
    pub(crate) filtered: Vec<usize>,
    pub(crate) selected: usize,
}

pub(crate) struct SettingsItem {
    id: String,
    pub(crate) label: String,
    pub(crate) value: Option<String>,
    pub(crate) description: Option<String>,
}

impl SettingsList {
    fn new(id: &str, items: &[ListItem], selected: Option<usize>, previous: Option<&Self>) -> Self {
        let items = items
            .iter()
            .map(|item| SettingsItem {
                id: item.id.clone(),
                label: sanitize_single_line(&item.label),
                value: item.value.as_deref().map(sanitize_single_line),
                description: item.description.as_deref().map(sanitize_single_line),
            })
            .collect::<Vec<_>>();
        let selected = selected.or_else(|| {
            let item = previous?.current()?.1;
            items.iter().position(|next| next.id == item.id)
        });
        let query = previous.map(|list| list.query.clone()).unwrap_or_default();
        let filtered = settings_matches(&query, items.iter().map(|item| item.label.as_str()));
        let selected = selected
            .and_then(|index| filtered.iter().position(|&item| item == index))
            .unwrap_or_default();
        Self {
            id: id.to_owned(),
            items,
            query,
            filtered,
            selected,
        }
    }

    fn current(&self) -> Option<(usize, &SettingsItem)> {
        let index = *self.filtered.get(self.selected)?;
        Some((index, &self.items[index]))
    }

    fn update_query(&mut self, edit: impl FnOnce(&mut LineEditor) -> bool) -> Option<PanelEvent> {
        let previous = self.current().map(|(index, _)| index);
        if !edit(&mut self.query) {
            return None;
        }
        self.filtered = settings_matches(
            &self.query,
            self.items.iter().map(|item| item.label.as_str()),
        );
        self.selected = 0;
        let (index, item) = self.current()?;
        (previous != Some(index)).then(|| PanelEvent::Selected {
            id: self.id.clone(),
            index,
            item: item.id.clone(),
        })
    }

    fn select(&mut self, selected: usize) -> Option<PanelEvent> {
        if self.selected == selected {
            return None;
        }
        self.selected = selected;
        let (index, item) = self.current()?;
        Some(PanelEvent::Selected {
            id: self.id.clone(),
            index,
            item: item.id.clone(),
        })
    }

    fn submit(&self) -> Option<PanelEvent> {
        let (_, item) = self.current()?;
        Some(PanelEvent::Submitted {
            id: self.id.clone(),
            value: item.id.clone(),
        })
    }
}

pub(super) struct SettingsPage {
    pub(super) controls: Vec<SettingsControl>,
}

impl SettingsPage {
    pub(super) fn new(controls: &[Control], previous: Option<&Self>) -> Self {
        let mut page = Self {
            controls: Vec::new(),
        };
        page.append(controls, previous);
        page
    }

    fn append(&mut self, controls: &[Control], previous: Option<&Self>) {
        let previous_control = |id: &str| {
            previous?
                .controls
                .iter()
                .find(|control| control.id() == Some(id))
        };
        for control in controls {
            match control {
                Control::Text { text } => self
                    .controls
                    .push(SettingsControl::Text(sanitize_terminal_text(text))),
                Control::Input { id, label, value } => {
                    let value = sanitize_single_line(value);
                    let editor = match previous_control(id) {
                        Some(SettingsControl::Input { editor, .. }) if editor.query == value => {
                            editor.clone()
                        }
                        _ => {
                            let mut editor = LineEditor::default();
                            editor.insert(&value);
                            editor
                        }
                    };
                    self.controls.push(SettingsControl::Input {
                        id: id.clone(),
                        label: sanitize_single_line(label),
                        editor,
                    });
                }
                Control::List {
                    id,
                    items,
                    selected,
                } => {
                    let previous = match previous_control(id) {
                        Some(SettingsControl::List(list)) => Some(list),
                        _ => None,
                    };
                    self.controls.push(SettingsControl::List(SettingsList::new(
                        id, items, *selected, previous,
                    )));
                }
                // The dock is a vertical surface. Its order matches the depth-first focus order.
                Control::Row { children } | Control::Column { children } => {
                    self.append(children, previous)
                }
            }
        }
    }

    pub(super) fn editor(&self, id: &str) -> Option<&str> {
        match self
            .controls
            .iter()
            .find(|control| control.id() == Some(id))?
        {
            SettingsControl::Input { editor, .. } => Some(editor),
            SettingsControl::List(list) => Some(&list.query),
            SettingsControl::Text(_) => None,
        }
    }

    pub(super) fn dispatch(
        &mut self,
        panel: &mut Panel,
        app: &mut App,
        event: &Event,
        hits: &PickerMouseHits,
    ) -> Option<PanelEvent> {
        let keymap = app.keymap.current();
        let key = match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                // Teahouse owns the control focus order and the request addresses in both presentations.
                if matches!(key.code, KeyCode::Tab | KeyCode::BackTab)
                    && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT)
                {
                    return panel.dispatch(event);
                }
                let remapped = remap_selection_key(&keymap, key);
                if remapped.code == KeyCode::Esc && remapped.modifiers.is_empty() {
                    return Some(PanelEvent::Cancel);
                }
                Some(remapped)
            }
            Event::Mouse(_) | Event::Paste(_) => None,
            _ => return None,
        };
        let id = panel.focused()?;
        let control = self
            .controls
            .iter_mut()
            .find(|control| control.id() == Some(id))?;
        match control {
            SettingsControl::List(list) => {
                if let Event::Mouse(mouse) = event {
                    let target = PickerMouseTarget::PluginSettings;
                    match mouse.kind {
                        MouseEventKind::Down(MouseButton::Left) => {
                            let (_, hit) = hits
                                .items
                                .iter()
                                .find(|(row, item)| *row == mouse.row && item.target == target)?;
                            let selected =
                                list.filtered.iter().position(|index| *index == hit.item)?;
                            return if selected == list.selected {
                                list.submit()
                            } else {
                                list.select(selected)
                            };
                        }
                        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                            if hits.panels.iter().any(|panel| {
                                panel.target == target
                                    && (panel.first..=panel.last).contains(&mouse.row)
                            }) =>
                        {
                            let code = if mouse.kind == MouseEventKind::ScrollUp {
                                KeyCode::Up
                            } else {
                                KeyCode::Down
                            };
                            let selected = settings_selection(
                                code,
                                list.selected,
                                list.filtered.len(),
                                list.query.is_empty(),
                            )?;
                            return list.select(selected);
                        }
                        _ => return None,
                    }
                }
                if let Some(key) = key
                    && key.modifiers.is_empty()
                {
                    if key.code == KeyCode::Enter
                        || (key.code == KeyCode::Char(' ') && list.query.is_empty())
                    {
                        return list.submit();
                    }
                    if let Some(selected) = settings_selection(
                        key.code,
                        list.selected,
                        list.filtered.len(),
                        list.query.is_empty(),
                    ) {
                        return list.select(selected);
                    }
                }
                list.update_query(|editor| edit_line(editor, app, &keymap, key.as_ref(), event))
            }
            SettingsControl::Input { id, editor, .. } => {
                if key.is_some_and(|key| key.code == KeyCode::Enter && key.modifiers.is_empty()) {
                    return Some(PanelEvent::Submitted {
                        id: id.clone(),
                        value: editor.query.clone(),
                    });
                }
                edit_line(editor, app, &keymap, key.as_ref(), event).then(|| PanelEvent::Changed {
                    id: id.clone(),
                    value: editor.query.clone(),
                })
            }
            SettingsControl::Text(_) => None,
        }
    }
}

fn edit_line(
    editor: &mut LineEditor,
    app: &mut App,
    keymap: &keymap::Keymap,
    key: Option<&KeyEvent>,
    event: &Event,
) -> bool {
    let previous = editor.clone();
    let changed = match (key, event) {
        (Some(key), _) => edit_query_line(editor, &mut app.prompt_kill_ring, keymap, key),
        (_, Event::Paste(text)) => {
            let text = sanitize_single_line(text);
            if text.is_empty() {
                return false;
            }
            editor.insert(&text);
            true
        }
        _ => false,
    };
    if changed && editor.len() > MAX_TEXT_BYTES {
        *editor = previous;
        return false;
    }
    changed
}
