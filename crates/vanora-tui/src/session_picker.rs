//! The session picker, the branch picker and the session tree.

use std::sync::atomic::{AtomicU64, Ordering};

use super::*;

pub(crate) struct SessionPicker {
    pub(crate) mount_id: u64,
    pub(crate) remote: bool,
    pub(crate) can_manage: bool,
    pub(crate) mutation_pending: bool,
    pub(crate) items: Vec<SessionPickerItem>,
    /// The position in `items` of every row the picker shows, in display order. Rebuilt on open
    /// and whenever the query, scope, filters, sort or items change, never per frame.
    pub(crate) filtered: Vec<usize>,
    pub(crate) selected: usize,
    pub(crate) mode: SessionPickerMode,
    pub(crate) query: LineEditor,
    pub(crate) scope: SessionScope,
    pub(crate) sort: SessionSort,
    /// The current tab's working directory; the `Current` scope filters on it and `None` behaves
    /// like `All`.
    pub(crate) current_dir: Option<PathBuf>,
    /// The session the tab has open; the picker marks that row as the current session.
    pub(crate) current_session: Option<SessionId>,
    /// Whether the rows show the session file instead of the last-message age; Ctrl+P toggles it.
    pub(crate) show_path: bool,
    /// Whether only sessions with a display name are listed; Ctrl+N toggles it.
    pub(crate) named_only: bool,
}

pub(crate) enum SessionPickerMode {
    Browse,
    Rename(SessionRenameEditor),
    ConfirmDelete(SessionId),
}

pub(crate) struct SessionRenameEditor {
    pub(crate) session_id: SessionId,
    pub(crate) name: LineEditor,
}

pub(crate) struct SessionPickerItem {
    pub(crate) id: SessionId,
    /// The row label: the display name, else the first-message preview, else `(unnamed)`.
    pub(crate) name: String,
    /// The name the user set; the `Named` filter keeps only sessions that have one.
    pub(crate) display_name: Option<String>,
    pub(crate) entries: usize,
    pub(crate) cwd: Option<PathBuf>,
    /// Newest user or assistant message on the selected branch; the row shows its age.
    pub(crate) last_message_at_ms: Option<u64>,
    /// The session file; Ctrl+P shows it in place of the age.
    pub(crate) path: Option<PathBuf>,
    /// The session this one was forked from; the `Threaded` sort nests it under that parent.
    pub(crate) parent_session: Option<String>,
    /// The team the session is in while it is open; the row names it, and a query finds it.
    pub(crate) team: Option<String>,
}

impl SessionPickerItem {
    /// Whether the user named the session; the named filter and its status count keep these.
    pub(crate) fn is_named(&self) -> bool {
        self.display_name
            .as_deref()
            .is_some_and(|name| !name.trim().is_empty())
    }
}

impl SessionPicker {
    /// Builds a picker whose rows are every listed session, newest first.
    pub(crate) fn new(
        items: Vec<SessionPickerItem>,
        current_dir: Option<PathBuf>,
        current_session: Option<SessionId>,
    ) -> Self {
        static NEXT_MOUNT: AtomicU64 = AtomicU64::new(0);
        let mut picker = Self {
            mount_id: NEXT_MOUNT.fetch_add(1, Ordering::Relaxed),
            remote: false,
            can_manage: true,
            mutation_pending: false,
            filtered: Vec::new(),
            items,
            selected: 0,
            mode: SessionPickerMode::Browse,
            query: LineEditor::default(),
            scope: SessionScope::All,
            sort: SessionSort::Threaded,
            current_dir,
            current_session,
            show_path: false,
            named_only: false,
        };
        picker.refilter();
        picker
    }

    pub(crate) fn new_remote(
        items: Vec<SessionPickerItem>,
        current_session: Option<SessionId>,
    ) -> Self {
        let mut picker = Self::new(items, None, current_session);
        picker.remote = true;
        picker.can_manage = false;
        if !picker.can_thread() {
            picker.sort = SessionSort::Recent;
            picker.refilter();
        }
        picker
    }

    pub(crate) fn can_thread(&self) -> bool {
        !self.remote || self.items.iter().any(|item| item.parent_session.is_some())
    }

    pub(crate) fn toggle_sort(&mut self) {
        self.sort = self.sort.toggle();
        if self.sort == SessionSort::Threaded && !self.can_thread() {
            self.sort = SessionSort::Recent;
        }
    }

    /// Rebuilds `filtered` after the query, scope, filters, sort or items changed.
    pub(crate) fn refilter(&mut self) {
        self.filtered = filtered_session_picker_indices(
            &self.items,
            &self.query,
            self.scope,
            self.current_dir.as_deref(),
            self.sort,
            self.named_only,
        );
    }

    pub(crate) fn edit_query(&mut self, edit: impl FnOnce(&mut LineEditor) -> bool) {
        if edit(&mut self.query) {
            self.refilter();
            self.selected = 0;
        }
    }

    pub(crate) fn finish_rename(&mut self, id: SessionId, name: &str) {
        if matches!(&self.mode, SessionPickerMode::Rename(rename) if rename.session_id == id) {
            self.mode = SessionPickerMode::Browse;
        }
        if let Some(item) = self.items.iter_mut().find(|item| item.id == id) {
            item.name = name.to_owned();
            item.display_name = Some(name.to_owned());
        }
        self.refilter();
        self.selected = self
            .filtered
            .iter()
            .position(|index| self.items[*index].id == id)
            .unwrap_or_else(|| self.selected.min(self.filtered.len().saturating_sub(1)));
    }

    pub(crate) fn pending_delete(&self) -> Option<SessionId> {
        match self.mode {
            SessionPickerMode::ConfirmDelete(id) => Some(id),
            _ => None,
        }
    }

    pub(crate) fn rename_editor(&self) -> Option<&SessionRenameEditor> {
        match &self.mode {
            SessionPickerMode::Rename(rename) => Some(rename),
            _ => None,
        }
    }

    pub(crate) fn finish_delete(&mut self, id: SessionId) {
        self.items.retain(|item| item.id != id);
        self.refilter();
        self.selected = self.selected.min(self.filtered.len().saturating_sub(1));
    }

    /// The item a `filtered` position shows.
    pub(crate) fn filtered_item(&self, position: usize) -> Option<&SessionPickerItem> {
        self.filtered
            .get(position)
            .and_then(|index| self.items.get(*index))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SessionScope {
    All,
    Current,
}

impl SessionScope {
    pub(crate) fn toggle(self) -> Self {
        match self {
            Self::All => Self::Current,
            Self::Current => Self::All,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SessionSort {
    Threaded,
    Recent,
    Name,
    Fuzzy,
}

impl SessionSort {
    pub(crate) fn toggle(self) -> Self {
        match self {
            Self::Threaded => Self::Recent,
            Self::Recent => Self::Name,
            Self::Name => Self::Fuzzy,
            Self::Fuzzy => Self::Threaded,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Threaded => "Threaded",
            Self::Recent => "Recent",
            Self::Name => "Name",
            Self::Fuzzy => "Fuzzy",
        }
    }
}

/// The sessions the picker shows: `Current` keeps the sessions created in the tab's working
/// directory, `named_only` keeps the sessions the user named, and a non-empty query keeps the
/// names, ids or teams that contain it, case-insensitively.
/// `Recent` keeps the store's newest-first order; `Name` sorts by lowercased name; `Threaded`
/// keeps that order at every tree level, after each parent.
pub(crate) fn filtered_session_picker_indices(
    items: &[SessionPickerItem],
    query: &str,
    scope: SessionScope,
    current_dir: Option<&Path>,
    sort: SessionSort,
    named_only: bool,
) -> Vec<usize> {
    // pi's `re:` prefix searches names and IDs as a regular expression; an invalid expression
    // matches nothing rather than silently falling back to a substring. A quoted query keeps its
    // words together as one phrase.
    let phrase = query
        .strip_prefix('"')
        .and_then(|query| query.strip_suffix('"'))
        .map(str::to_lowercase);
    let regex = query
        .strip_prefix("re:")
        .map(|pattern| regex::Regex::new(pattern).ok());
    let query = query.to_lowercase();
    let mut filtered = items
        .iter()
        .enumerate()
        .filter(|(_, item)| match scope {
            SessionScope::All => true,
            SessionScope::Current => current_dir.is_none_or(|dir| item.cwd.as_deref() == Some(dir)),
        })
        .filter(|(_, item)| !named_only || item.is_named())
        .filter(|(_, item)| {
            if query.is_empty() {
                return true;
            }
            let id = item.id.to_string();
            match &regex {
                Some(Some(regex)) => regex.is_match(&item.name) || regex.is_match(&id),
                Some(None) => false,
                None => {
                    let needle = phrase.as_deref().unwrap_or(&query);
                    item.name.to_lowercase().contains(needle)
                        || id.to_lowercase().contains(needle)
                        || item
                            .team
                            .as_deref()
                            .is_some_and(|team| team.to_lowercase().contains(needle))
                }
            }
        })
        .collect::<Vec<_>>();
    match sort {
        SessionSort::Recent => filtered
            .into_iter()
            .map(|(index, _)| index)
            .collect::<Vec<_>>(),
        SessionSort::Name => {
            filtered.sort_by_cached_key(|(_, item)| item.name.to_lowercase());
            filtered
                .into_iter()
                .map(|(index, _)| index)
                .collect::<Vec<_>>()
        }
        SessionSort::Fuzzy if !query.is_empty() => {
            let query = query.strip_prefix("re:").unwrap_or(&query);
            filtered.sort_by(|left, right| {
                let score = |item: &SessionPickerItem| {
                    autocomplete_fuzzy_score(&format!("{} {}", item.name, item.id), query)
                        .unwrap_or(usize::MIN)
                };
                score(right.1)
                    .cmp(&score(left.1))
                    .then_with(|| left.1.name.cmp(&right.1.name))
            });
            filtered
                .into_iter()
                .map(|(index, _)| index)
                .collect::<Vec<_>>()
        }
        SessionSort::Fuzzy => filtered
            .into_iter()
            .map(|(index, _)| index)
            .collect::<Vec<_>>(),
        SessionSort::Threaded => {
            let indices = filtered
                .into_iter()
                .map(|(index, _)| index)
                .collect::<Vec<_>>();
            session_picker_tree_rows(items, &indices)
                .into_iter()
                .map(|row| indices[row.position])
                .collect()
        }
    }
}

/// One row of the `Threaded` order: the item's position in the newest-first list, its depth, and
/// the lines its ancestors draw.
pub(crate) struct SessionPickerTreeRow {
    pub(crate) position: usize,
    pub(crate) depth: usize,
    pub(crate) is_last: bool,
    pub(crate) ancestor_continues: Vec<bool>,
}

/// The `Threaded` order: every root newest first, then its subtree depth first. A parent the
/// filter dropped leaves its children as roots, and a cycle keeps each session once.
fn session_picker_tree_rows(
    items: &[SessionPickerItem],
    filtered: &[usize],
) -> Vec<SessionPickerTreeRow> {
    let positions_by_id = filtered
        .iter()
        .enumerate()
        .map(|(position, index)| (items[*index].id.to_string(), position))
        .collect::<HashMap<_, _>>();
    let mut children = vec![Vec::new(); filtered.len()];
    let mut roots = Vec::new();
    for position in 0..filtered.len() {
        let parent = items[filtered[position]]
            .parent_session
            .as_deref()
            .and_then(|parent| positions_by_id.get(parent))
            .copied()
            .filter(|parent| *parent != position);
        match parent {
            Some(parent) => children[parent].push(position),
            None => roots.push(position),
        }
    }
    let mut rows = Vec::with_capacity(filtered.len());
    let mut visited = vec![false; filtered.len()];
    let mut pending = roots
        .into_iter()
        .rev()
        .map(|position| (position, 0, false, Vec::new()))
        .collect::<Vec<_>>();
    push_session_picker_tree_rows(&mut pending, &mut visited, &children, &mut rows);
    for position in 0..filtered.len() {
        if visited[position] {
            continue;
        }
        pending.push((position, 0, false, Vec::new()));
        push_session_picker_tree_rows(&mut pending, &mut visited, &children, &mut rows);
    }
    rows
}

/// Walks the pending subtree starts depth first, skipping sessions a cycle already emitted.
fn push_session_picker_tree_rows(
    pending: &mut Vec<(usize, usize, bool, Vec<bool>)>,
    visited: &mut [bool],
    children: &[Vec<usize>],
    rows: &mut Vec<SessionPickerTreeRow>,
) {
    while let Some((position, depth, is_last, ancestor_continues)) = pending.pop() {
        if visited[position] {
            continue;
        }
        visited[position] = true;
        rows.push(SessionPickerTreeRow {
            position,
            depth,
            is_last,
            ancestor_continues: ancestor_continues.clone(),
        });
        let continues = depth > 0 && !is_last;
        let child_count = children[position].len();
        for (child_slot, child) in children[position].iter().enumerate().rev() {
            let mut child_ancestor_continues = ancestor_continues.clone();
            child_ancestor_continues.push(continues);
            pending.push((
                *child,
                depth + 1,
                child_slot + 1 == child_count,
                child_ancestor_continues,
            ));
        }
    }
}

/// The `Threaded` row prefixes, aligned with `filtered`: a root has none, and a child gets one
/// `│  ` or three spaces per ancestor and a `├─ ` or `└─ ` branch. Other sorts stay flat.
pub(crate) fn session_picker_tree_prefixes(
    items: &[SessionPickerItem],
    filtered: &[usize],
    sort: SessionSort,
) -> Vec<String> {
    let mut prefixes = vec![String::new(); filtered.len()];
    if sort != SessionSort::Threaded {
        return prefixes;
    }
    for row in session_picker_tree_rows(items, filtered) {
        if row.depth == 0 {
            continue;
        }
        let mut prefix = row
            .ancestor_continues
            .iter()
            .map(|continues| if *continues { "│  " } else { "   " })
            .collect::<String>();
        prefix.push_str(if row.is_last { "└─ " } else { "├─ " });
        prefixes[row.position] = prefix;
    }
    prefixes
}

/// The session items the picker shows, in display order.
///
/// The picker itself reads its cached `filtered` indices; the tests that compare against the
/// frozen renderer still build the list here.
#[cfg(test)]
pub(crate) fn filtered_session_picker_items<'a>(
    items: &'a [SessionPickerItem],
    query: &str,
    scope: SessionScope,
    current_dir: Option<&Path>,
    sort: SessionSort,
    named_only: bool,
) -> Vec<&'a SessionPickerItem> {
    filtered_session_picker_indices(items, query, scope, current_dir, sort, named_only)
        .into_iter()
        .map(|index| &items[index])
        .collect()
}

pub(crate) fn unix_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// The picker's relative age for the last message, in pi's units: `now` under a minute, then
/// minutes under an hour, hours under a day, days under a week, weeks under a month, months
/// under a year, and years. A session without a message shows `-`.
pub(crate) fn session_picker_age_label(last_message_at_ms: Option<u64>, now_ms: u64) -> String {
    const MINUTE_MS: u64 = 60_000;
    const HOUR_MS: u64 = 3_600_000;
    const DAY_MS: u64 = 86_400_000;
    let Some(last_message_at_ms) = last_message_at_ms else {
        return "-".to_owned();
    };
    let age_ms = now_ms.saturating_sub(last_message_at_ms);
    let minutes = age_ms / MINUTE_MS;
    let hours = age_ms / HOUR_MS;
    let days = age_ms / DAY_MS;
    if minutes < 1 {
        "now".to_owned()
    } else if minutes < 60 {
        format!("{minutes}m")
    } else if hours < 24 {
        format!("{hours}h")
    } else if days < 7 {
        format!("{days}d")
    } else if days < 30 {
        format!("{}w", days / 7)
    } else if days < 365 {
        format!("{}mo", days / 30)
    } else {
        format!("{}y", days / 365)
    }
}

/// A session's title wherever sessions are listed: the name the user set, else a preview of its
/// first message, else `(unnamed)`.
pub(crate) fn session_title(
    display_name: Option<String>,
    first_message_preview: Option<String>,
) -> String {
    display_name
        .or(first_message_preview)
        .unwrap_or_else(|| "(unnamed)".to_owned())
}

/// The prefix before the entry count in a session row: the session file while paths are shown,
/// and the working directory while every folder is listed.
pub(crate) fn session_picker_item_prefix(
    item: &SessionPickerItem,
    show_path: bool,
    show_cwd: bool,
) -> String {
    let home = crate::home_dir();
    let shorten = |path: &Path| {
        let path = path.to_string_lossy();
        sanitize_single_line(&crate::shorten_display_path(&path, None, home.as_deref()))
    };
    let mut prefix = String::new();
    if show_path && let Some(path) = item.path.as_deref() {
        prefix.push_str(&shorten(path));
        prefix.push(' ');
    }
    if show_cwd && let Some(cwd) = item.cwd.as_deref() {
        prefix.push_str(&shorten(cwd));
        prefix.push(' ');
    }
    prefix
}

/// The picker row's name column. The row's state colour, not a character in the text, marks the
/// session the tab has open, so the column stays the plain name.
pub(crate) fn session_picker_item_label(item: &SessionPickerItem) -> String {
    sanitize_single_line(&item.name)
}

/// The picker row's right-aligned stats: the team of an open team session, the entry count and
/// the age of the last message.
pub(crate) fn session_picker_item_stats(item: &SessionPickerItem, now_ms: u64) -> String {
    let team = item
        .team
        .as_deref()
        .map(|team| format!("team {} · ", sanitize_single_line(team)))
        .unwrap_or_default();
    format!(
        "{team}{} {}",
        item.entries,
        session_picker_age_label(item.last_message_at_ms, now_ms)
    )
}

#[derive(Clone, Copy)]
pub(crate) enum BranchPoint {
    Current,
    Before(EntryId),
}

#[derive(Clone, Copy)]
pub(crate) enum BranchPickerKind {
    Fork,
    Tree,
}

pub(crate) struct BranchPicker {
    pub(crate) session_id: SessionId,
    pub(crate) kind: BranchPickerKind,
    pub(crate) items: Vec<BranchPickerItem>,
    pub(crate) selected: usize,
    /// The last entry the cursor sat on, kept across a filter or search that hides it so the
    /// cursor returns to it when the entry becomes visible again.
    pub(crate) last_selected: Option<EntryId>,
    pub(crate) tree: Option<SessionTreeState>,
}

pub(crate) struct BranchPickerItem {
    pub(crate) entry_id: Option<EntryId>,
    /// The row content: a fork entry prints one label, a tree entry prints its indented parts.
    pub(crate) row: BranchPickerRow,
}

/// The content of one branch picker row.
pub(crate) enum BranchPickerRow {
    /// The single label line of a fork entry.
    Fork(String),
    /// The indented, coloured parts of a tree entry.
    Tree(TreeRow),
}

/// One tree row split into the parts pi paints with a colour of their own.
pub(crate) struct TreeRow {
    /// The indentation in front of the entry text: three columns per level, ending with the
    /// connector `├`/`└` and the fold glyph `⊞`/`⊟`/`─` at the entry's own level.
    pub(crate) prefix: String,
    /// The `⊞ ` marker of a folded root, which has no connector to carry its fold state.
    pub(crate) fold_marker: &'static str,
    /// Whether this row is a branch segment start: it has visible children and its visible parent
    /// branches, so the fold key folds it.
    pub(crate) foldable: bool,
    /// Whether the entry is on the path to the current leaf.
    pub(crate) on_active_path: bool,
    /// The label pi prints in the warning colour.
    pub(crate) label: Option<String>,
    /// The label's timestamp, already formatted the way pi prints it.
    pub(crate) label_timestamp: Option<String>,
    /// The entry text in the colours of its kind.
    pub(crate) content: Vec<TreeTextRun>,
}

/// One run of a tree entry's text and the theme token pi paints it in.
pub(crate) struct TreeTextRun {
    pub(crate) text: String,
    pub(crate) foreground: Option<&'static str>,
}

#[derive(Clone)]
pub(crate) struct SessionTreeNode {
    pub(crate) parent_id: Option<EntryId>,
    pub(crate) children: Vec<EntryId>,
    pub(crate) text: String,
    /// Selecting a prompt returns its text to the editor and moves the leaf to its parent.
    pub(crate) user_prompt: bool,
    /// An assistant message that carries only tool calls. Pi hides these rows in every filter
    /// mode unless the entry is the current leaf.
    pub(crate) tool_call_only: bool,
    pub(crate) label: Option<String>,
    pub(crate) label_timestamp: Option<String>,
}

#[derive(Clone)]
pub(crate) struct SessionTreeState {
    pub(crate) nodes: HashMap<EntryId, SessionTreeNode>,
    pub(crate) roots: Vec<EntryId>,
    pub(crate) active_path: HashSet<EntryId>,
    pub(crate) folded: HashSet<EntryId>,
    pub(crate) leaf: Option<EntryId>,
    pub(crate) filter: SessionTreeFilter,
    pub(crate) search_query: LineEditor,
    pub(crate) show_label_timestamps: bool,
}

pub(crate) struct TreeLabelEditor {
    pub(crate) target: EntryId,
    pub(crate) text: String,
    pub(crate) cursor: usize,
}

/// The three answers pi's `Summarize branch?` selector offers before a tree jump.
pub(crate) struct BranchSummaryPicker {
    pub(crate) target: EntryId,
    pub(crate) selected: usize,
}

pub(crate) const BRANCH_SUMMARY_OPTIONS: [&str; 3] =
    ["No summary", "Summarize", "Summarize with custom prompt"];

/// The one-line custom summarization instructions opened by the third answer.
pub(crate) struct BranchSummaryEditor {
    pub(crate) target: EntryId,
    pub(crate) text: String,
    pub(crate) cursor: usize,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum SessionTreeFilter {
    #[default]
    Default,
    NoTools,
    UserOnly,
    LabeledOnly,
    All,
}

impl SessionTreeFilter {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "default" => Some(Self::Default),
            "no-tools" => Some(Self::NoTools),
            "user-only" => Some(Self::UserOnly),
            "labeled-only" => Some(Self::LabeledOnly),
            "all" => Some(Self::All),
            _ => None,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::NoTools => "no-tools",
            Self::UserOnly => "user-only",
            Self::LabeledOnly => "labeled-only",
            Self::All => "all",
        }
    }

    pub(crate) fn status_label(self) -> &'static str {
        match self {
            Self::Default => "",
            Self::NoTools => " [no-tools]",
            Self::UserOnly => " [user]",
            Self::LabeledOnly => " [labeled]",
            Self::All => " [all]",
        }
    }

    pub(crate) fn next(self) -> Self {
        match self {
            Self::Default => Self::NoTools,
            Self::NoTools => Self::UserOnly,
            Self::UserOnly => Self::LabeledOnly,
            Self::LabeledOnly => Self::All,
            Self::All => Self::Default,
        }
    }

    pub(crate) fn previous(self) -> Self {
        match self {
            Self::Default => Self::All,
            Self::NoTools => Self::Default,
            Self::UserOnly => Self::NoTools,
            Self::LabeledOnly => Self::UserOnly,
            Self::All => Self::LabeledOnly,
        }
    }
}
