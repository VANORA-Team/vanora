//! Project history search.
//!
//! The results page names what it searches (this project's saved conversations), frames the query
//! like the transcript search box, says how many matches it found in how many sessions, and groups
//! the matches under a rule per session, titled the way `/resume` titles it, with the phrase
//! highlighted. The page searches as the query is typed, once the typing pauses, and finds a
//! session by its name as well as by what was said in it.
//!
//! A picked match is a [`HistoryPick`]: the session opens in a tab of its own, as a resumed
//! session does, with the conversation search open on the query and moved to the picked match.
//! The page stays open in the tab it was opened from, so the session's tab returns to it.

use std::sync::mpsc as sync_mpsc;

use crate::runtime::{
    DEFAULT_SESSION_SEARCH_LIMIT, SessionSearchCache, SessionSearchHit, SessionSearchRole,
    search_session_history_cached,
};

use super::*;

/// How long the query has to rest before it is searched. Every search reads each saved session of
/// the project from disk, so a word typed in one burst is searched once, not once per key.
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(250);

/// A match picked on the page: the session to open, the entry the match was found in, and the
/// query, which the session's conversation search opens on.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HistoryPick {
    pub session_id: SessionId,
    pub entry_id: EntryId,
    pub query: String,
}

#[derive(Default)]
struct Page {
    query: LineEditor,
    kill_ring: KillRing,
    hits: Vec<SessionSearchHit>,
    selected: usize,
    request_id: u64,
    pending: Option<u64>,
    /// Why the last search failed, shown in place of the result count.
    status: String,
    /// The query `hits` answers, so an empty list says nothing matched it. The phrase is
    /// highlighted from it too: while a newer query waits for its results, the shown snippets
    /// still come from this one.
    searched: Option<String>,
    /// The query of the newest search sent to the worker; an edit that comes back to it needs no
    /// new search.
    requested: Option<String>,
    /// When the edited query is searched, once typing has rested for [`SEARCH_DEBOUNCE`].
    search_due: Option<Instant>,
    /// The project the search covers, as the header names it.
    scope: String,
    /// The screen row of every result the last frame painted, with its hit, for the mouse.
    hit_rows: RefCell<Vec<(u16, usize)>>,
}

enum Step {
    Continue,
    Search(String),
    Close,
    Open(HistoryPick),
}

impl Page {
    fn diagnostic(&self) -> Option<&str> {
        (!self.searching() && !self.status.is_empty()).then_some(&self.status)
    }

    /// An edit schedules a search of the new query once typing rests. The results on screen stay
    /// until the new ones arrive, so the list does not blank out on every key.
    fn query_changed(&mut self) {
        self.status.clear();
        let query = self.query.trim();
        if query.is_empty() {
            self.hits.clear();
            self.selected = 0;
            self.pending = None;
            self.searched = None;
            self.requested = None;
            self.search_due = None;
        } else if self.requested.as_deref() == Some(query) {
            // Back to the query already searched, or on its way: nothing new to ask.
            self.search_due = None;
        } else {
            self.search_due = Some(Instant::now() + SEARCH_DEBOUNCE);
        }
    }

    /// The query whose debounce ran out by `now`, if one did.
    fn due_search(&mut self, now: Instant) -> Option<String> {
        if self.search_due.is_some_and(|due| due <= now) {
            self.search_due = None;
            return Some(self.query.trim().to_owned());
        }
        None
    }

    /// Whether the results are about to change: a search is waiting out its debounce or running.
    fn searching(&self) -> bool {
        self.search_due.is_some() || self.pending.is_some()
    }

    /// The phrase the shown results matched, for highlighting.
    fn matched_phrase(&self) -> &str {
        self.searched.as_deref().unwrap_or_default()
    }

    /// The selected match as a pick, once the results have settled: while they are changing, a
    /// match from the old query is not what Enter means.
    fn pick(&self, index: usize) -> Option<HistoryPick> {
        if self.searching() {
            return None;
        }
        let hit = self.hits.get(index)?;
        Some(HistoryPick {
            session_id: hit.session_id,
            entry_id: hit.entry_id,
            query: self.matched_phrase().to_owned(),
        })
    }

    /// Enter: open the selected match. While the results are changing, Enter runs a waiting search
    /// at once instead.
    fn confirm(&mut self) -> Step {
        if self.search_due.take().is_some() {
            return Step::Search(self.query.trim().to_owned());
        }
        if self.pending.is_some() {
            return Step::Continue;
        }
        if let Some(pick) = self.pick(self.selected) {
            return Step::Open(pick);
        }
        // A query whose search failed is tried again.
        let query = self.query.trim();
        if !query.is_empty() && self.searched.as_deref() != Some(query) {
            return Step::Search(query.to_owned());
        }
        Step::Continue
    }

    fn scroll(&mut self, rows: isize) {
        self.selected = self
            .selected
            .saturating_add_signed(rows)
            .min(self.hits.len().saturating_sub(1));
    }

    fn paste(&mut self, text: &str) {
        self.query.insert(&sanitize_single_line(text));
        self.query_changed();
    }

    fn handle_event(&mut self, event: Event, keymap: &keymap::Keymap) -> Step {
        match event {
            Event::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                return self.handle_key(key, keymap);
            }
            Event::Paste(text) => self.paste(&text),
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::ScrollUp => self.scroll(-3),
                MouseEventKind::ScrollDown => self.scroll(3),
                // A press on a result selects it; a press on the selected one opens it, the way
                // Enter does, once the results have settled.
                MouseEventKind::Down(MouseButton::Left) => {
                    let pressed = self
                        .hit_rows
                        .borrow()
                        .iter()
                        .find(|(row, _)| *row == mouse.row)
                        .map(|(_, index)| *index);
                    if let Some(index) = pressed {
                        if index == self.selected
                            && let Some(pick) = self.pick(index)
                        {
                            return Step::Open(pick);
                        }
                        self.selected = index;
                    }
                }
                _ => {}
            },
            _ => {}
        }
        Step::Continue
    }

    fn handle_key(&mut self, key: KeyEvent, keymap: &keymap::Keymap) -> Step {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return Step::Close;
        }
        if key.code == KeyCode::Esc || keymap.matches(&key, keymap::SELECT_CANCEL) {
            return Step::Close;
        }
        if keymap.matches(&key, keymap::SELECT_UP) {
            self.scroll(-1);
        } else if keymap.matches(&key, keymap::SELECT_DOWN) {
            self.scroll(1);
        } else if keymap.matches(&key, keymap::SELECT_PAGE_UP) {
            self.scroll(-10);
        } else if keymap.matches(&key, keymap::SELECT_PAGE_DOWN) {
            self.scroll(10);
        } else if keymap.matches(&key, keymap::SELECT_CONFIRM) {
            return self.confirm();
        } else if edit_query_line(&mut self.query, &mut self.kill_ring, keymap, &key) {
            self.query_changed();
        }
        Step::Continue
    }

    fn begin(&mut self, query: &str) -> u64 {
        self.request_id = self.request_id.wrapping_add(1).max(1);
        self.pending = Some(self.request_id);
        self.requested = Some(query.to_owned());
        self.search_due = None;
        self.status.clear();
        self.request_id
    }

    fn finish(&mut self, id: u64, response: Result<Vec<SessionSearchHit>>) {
        if self.pending != Some(id) {
            return;
        }
        self.pending = None;
        match response {
            Ok(hits) => {
                // The page says how many matched, or that none did, from the query it searched:
                // the newest one sent, since an older answer no longer matches `pending`.
                self.searched = self.requested.clone();
                self.hits = hits;
                self.selected = 0;
            }
            Err(error) => {
                self.requested = None;
                self.status = sanitize_terminal_text(&format!("{error:#}"));
            }
        }
    }
}

pub(crate) struct Browser {
    page: Page,
    requests: sync_mpsc::Sender<(u64, String)>,
    responses: sync_mpsc::Receiver<(u64, Result<Vec<SessionSearchHit>>)>,
}

pub(crate) enum BrowserAction {
    Continue,
    Close,
    /// Open the picked match's session in a tab of its own, at the match.
    Open(HistoryPick),
}

impl Browser {
    pub(crate) fn diagnostic(&self) -> Option<&str> {
        self.page.diagnostic()
    }
    #[cfg(test)]
    pub(crate) fn query(&self) -> &str {
        &self.page.query
    }

    pub(crate) fn paste(&mut self, text: &str) {
        self.page.paste(text);
    }

    fn new(
        store: SessionStore,
        working_directory: PathBuf,
        ready: impl Fn() + Send + 'static,
    ) -> Result<Self> {
        let scope = widgets::status_line::display_path(Some(&working_directory));
        let mut cache = SessionSearchCache::default();
        Self::start(
            scope,
            move |query| {
                search_session_history_cached(
                    &store,
                    &working_directory,
                    query,
                    DEFAULT_SESSION_SEARCH_LIMIT,
                    None,
                    &mut cache,
                )
            },
            ready,
        )
    }

    fn remote(
        client: RemoteServerClient,
        session_id: String,
        scope: String,
        ready: impl Fn() + Send + 'static,
    ) -> Result<Self> {
        let runtime =
            tokio::runtime::Handle::try_current().context("start remote history search")?;
        Self::start(
            scope,
            move |query| {
                runtime.block_on(client.search_session_history(
                    &session_id,
                    query,
                    Some(DEFAULT_SESSION_SEARCH_LIMIT),
                ))
            },
            ready,
        )
    }

    fn start(
        scope: String,
        mut search: impl FnMut(&str) -> Result<Vec<SessionSearchHit>> + Send + 'static,
        ready: impl Fn() + Send + 'static,
    ) -> Result<Self> {
        let (requests, request_rx) = sync_mpsc::channel::<(u64, String)>();
        let (response_tx, responses) = sync_mpsc::channel();
        let _worker = std::thread::Builder::new()
            .name("vanora-history-search".to_owned())
            .spawn(move || {
                while let Ok(mut job) = request_rx.recv() {
                    // Edits can supersede a search before it starts.
                    for later_job in request_rx.try_iter() {
                        job = later_job;
                    }
                    let (id, query) = job;
                    let response = search(&query);
                    if response_tx.send((id, response)).is_err() {
                        break;
                    }
                    ready();
                }
            })
            .context("start history search worker")?;
        Ok(Self {
            page: Page {
                scope,
                ..Page::default()
            },
            requests,
            responses,
        })
    }

    pub(crate) fn handle_event(&mut self, event: Event, keymap: &keymap::Keymap) -> BrowserAction {
        match self.page.handle_event(event, keymap) {
            Step::Continue => BrowserAction::Continue,
            Step::Search(query) => {
                self.send(query);
                BrowserAction::Continue
            }
            Step::Close => BrowserAction::Close,
            Step::Open(pick) => BrowserAction::Open(pick),
        }
    }

    fn send(&mut self, query: String) {
        let id = self.page.begin(&query);
        if self.requests.send((id, query)).is_err() {
            self.page
                .finish(id, Err(anyhow::anyhow!("History search worker stopped")));
        }
    }

    /// When the edited query is due to be searched, so the event loop can wake for it.
    pub(crate) fn wake_at(&self) -> Option<Instant> {
        self.page.search_due
    }

    /// Searches the edited query once typing has rested until `now`. Returns whether a search
    /// started, which changes the page.
    pub(crate) fn tick(&mut self, now: Instant) -> bool {
        let Some(query) = self.page.due_search(now) else {
            return false;
        };
        self.send(query);
        true
    }

    pub(crate) fn update(&mut self) -> bool {
        let mut updated = false;
        for (id, response) in self.responses.try_iter() {
            self.page.finish(id, response);
            updated = true;
        }
        updated
    }

    /// Paints the page from screen row `top` down: a tab's page leaves row 0 to the tab strip.
    pub(crate) fn draw(&self, frame: &mut Frame, top: usize) {
        draw(frame, &self.page, top);
    }

    /// Shifts recorded result hit rows after an inset viewport is blitted onto the terminal.
    pub(crate) fn offset_hits(&self, dy: u16) {
        if dy == 0 {
            return;
        }
        for (row, _) in &mut *self.page.hit_rows.borrow_mut() {
            *row = row.saturating_add(dy);
        }
    }

    /// A browser that searched `query` in `scope` and found `hits`, with no worker behind it: for
    /// the preview gallery and the tests.
    #[cfg(test)]
    pub(crate) fn preview(scope: &str, query: &str, hits: Vec<SessionSearchHit>) -> Self {
        let (requests, _) = sync_mpsc::channel();
        let (_, responses) = sync_mpsc::channel();
        let mut page = Page {
            scope: scope.to_owned(),
            searched: Some(query.to_owned()),
            requested: Some(query.to_owned()),
            hits,
            ..Page::default()
        };
        page.query.insert(query);
        Self {
            page,
            requests,
            responses,
        }
    }
}

/// Whether the active tab can search saved sessions on its Core.
pub(crate) fn available(tab: &Tab) -> bool {
    match &tab.app.remote_access {
        Some(access) => access.session_id().is_none() && tab.remote_session_id.is_some(),
        None => tab.session_store.is_some() && tab.app.workspace_root.is_some(),
    }
}

/// History search stays on the session tab while a sibling agent tab is selected.
pub(crate) fn visible(app: &App) -> Option<&Browser> {
    app.history_search
        .as_ref()
        .filter(|_| app.agent_view.is_none())
}

/// Open the history search over the tab, searching a non-empty query immediately.
pub(crate) fn open(
    tab: &mut Tab,
    mode: Option<&SessionMode>,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    query: &str,
) {
    if tab.app.history_search.is_some() || !available(tab) {
        return;
    }
    let (tab_id, event_tx) = (tab.id, event_tx.clone());
    let ready = move || {
        let _ = event_tx.send((tab_id, UiEvent::HistorySearchReady));
    };
    let browser = if let (Some(SessionMode::Remote(remote)), Some(session_id)) =
        (mode, &tab.remote_session_id)
    {
        let scope = tab.host.as_deref().unwrap_or("Core host").to_owned();
        Browser::remote(remote.client.clone(), session_id.clone(), scope, ready)
    } else if let (Some(store), Some(directory)) = (&tab.session_store, &tab.app.workspace_root) {
        Browser::new(store.clone(), directory.clone(), ready)
    } else {
        return;
    };
    match browser {
        Ok(mut browser) => {
            tab.app.blur_agents();
            let query = sanitize_single_line(query.trim());
            if !query.is_empty() {
                browser.page.query.insert(&query);
                browser.send(query);
            }
            tab.app.cancel_prompt_autocomplete();
            tab.app.transcript_selection = None;
            tab.app.transcript_autoscroll = None;
            tab.app.card_selection = None;
            tab.app.card_autoscroll = None;
            tab.app.history_search = Some(browser);
        }
        Err(error) => {
            let message = sanitize_single_line(&format!("{error:#}"));
            tab.app.status = message.clone();
            tab.app.set_flash(message, Duration::from_secs(4));
        }
    }
}

/// `/search [query]` opens the history search, searching `query` when one is given.
pub(crate) fn handle_command(
    tab: &mut Tab,
    mode: &SessionMode,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    prompt: &str,
    query: &str,
) -> bool {
    clear_submitted_command(&mut tab.app, prompt);
    if available(tab) {
        open(tab, Some(mode), event_tx, query);
    } else {
        tab.app.status = "History search requires a saved-session store or host access".to_owned();
    }
    true
}

pub(super) fn drain_pending_startup_events(mut pending_input: VecDeque<u8>) -> VecDeque<Event> {
    let mut deferred = VecDeque::new();
    let (_tx, rx) = sync_mpsc::channel();
    let mut events = VecDeque::new();
    while !pending_input.is_empty() {
        let Ok(batch) = vanora_tui_sdk::terminal_io::drain_terminal_events(
            &mut deferred,
            &mut pending_input,
            &rx,
        ) else {
            break;
        };
        if batch.is_empty() {
            break;
        }
        events.extend(batch);
    }
    events
}

/// Open the local history browser in the terminal. A picked match is returned for the session to
/// open at, with its conversation search on the query.
pub fn run_history_search(
    store: SessionStore,
    working_directory: PathBuf,
) -> Result<Option<HistoryPick>> {
    let keyboard_support = theme::initialize_for_terminal(None)?;
    let keybindings = user_config_dir()
        .ok()
        .map(|dir| dir.join("keybindings.json"));
    let keymap = keymap::KeymapCell::new(keybindings).current();
    let mut browser = Browser::new(store, working_directory, || {})?;
    let session = TerminalSession::enter_with_keyboard_support(
        TerminalOptions::default(),
        (),
        keyboard_support,
    )?;
    let io = session.terminal_io();
    let mut terminal = TerminalRuntime::new(&io)?;
    let mut pending_events =
        drain_pending_startup_events(crate::tui::terminal_colors::take_pending_input().into());
    let mut size = terminal::size()?;
    let mut dirty = true;
    loop {
        dirty |= browser.update();
        dirty |= browser.tick(Instant::now());
        if dirty {
            terminal.draw(
                &io,
                size,
                |_| Vec::new(),
                |frame| browser.draw(frame, 0),
                |_| Vec::new(),
            )?;
            dirty = false;
        }
        let event = if let Some(event) = pending_events.pop_front() {
            event
        } else {
            // The poll ends early for a search whose debounce runs out first.
            let wait = browser.wake_at().map_or(Duration::from_millis(50), |due| {
                due.saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(50))
            });
            if !crossterm::event::poll(wait)? {
                continue;
            }
            crossterm::event::read()?
        };
        if let Event::Resize(width, height) = event {
            size = (width, height);
        }
        match browser.handle_event(event, &keymap) {
            BrowserAction::Continue => {}
            BrowserAction::Close => return Ok(None),
            BrowserAction::Open(pick) => return Ok(Some(pick)),
        }
        dirty = true;
    }
}

/// The session's title as `/resume` lists it, cut to `width` columns.
fn source_label(name: Option<&str>, preview: Option<&str>, width: usize) -> String {
    let title = session_title(name.map(str::to_owned), preview.map(str::to_owned));
    widgets::status_line::truncate_right(&sanitize_single_line(&title), width.max(1))
}

/// The rows above the results: the header, a blank row, the three rows of the query box, the
/// status row and a blank row.
const RESULTS_TOP: usize = 7;
/// The columns a result's role takes, so the snippets line up.
const ROLE_WIDTH: usize = 9;

/// A result's role, short enough for its column.
pub(super) fn role_label(role: SessionSearchRole) -> &'static str {
    match role {
        SessionSearchRole::User => "you",
        SessionSearchRole::Assistant => "agent",
        SessionSearchRole::Compaction => "summary",
        SessionSearchRole::Title => "title",
    }
}

/// How long ago `at_ms` was: `just now`, `5m ago`, `3d ago`.
fn age(at_ms: u64, now_ms: u64) -> String {
    match session_picker_age_label(Some(at_ms), now_ms).as_str() {
        "now" => "just now".to_owned(),
        age => format!("{age} ago"),
    }
}

/// The byte ranges of `text` that match `query` the way the search does: case-insensitively, as a
/// literal phrase.
fn match_ranges(text: &str, query: &str) -> Vec<(usize, usize)> {
    let needle = query
        .trim()
        .chars()
        .flat_map(char::to_lowercase)
        .collect::<Vec<_>>();
    if needle.is_empty() {
        return Vec::new();
    }
    let chars = text.char_indices().collect::<Vec<_>>();
    let mut ranges = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        let mut lowered = Vec::with_capacity(needle.len());
        let mut end = index;
        while lowered.len() < needle.len() && end < chars.len() {
            lowered.extend(chars[end].1.to_lowercase());
            end += 1;
        }
        if lowered == needle {
            let start = chars[index].0;
            let stop = chars.get(end).map_or(text.len(), |(byte, _)| *byte);
            ranges.push((start, stop));
            index = end;
        } else {
            index += 1;
        }
    }
    ranges
}

/// `text` in `base`, with every match of `query` highlighted the way the transcript search
/// highlights its matches.
fn highlighted(text: &str, query: &str, base: Style) -> Vec<Span<'static>> {
    let matched = base.patch(search_match_style(false));
    let mut spans = Vec::new();
    let mut at = 0;
    for (start, stop) in match_ranges(text, query) {
        if start > at {
            spans.push(Span::styled(text[at..start].to_owned(), base));
        }
        spans.push(Span::styled(text[start..stop].to_owned(), matched));
        at = stop;
    }
    if at < text.len() {
        spans.push(Span::styled(text[at..].to_owned(), base));
    }
    spans
}

/// A row with `left` at its start and `right` at its end; a row too narrow for both keeps `left`.
fn spread(left: Vec<Span<'static>>, right: Vec<Span<'static>>, width: usize) -> Line<'static> {
    let mut line = widgets::text::line(left);
    let used = widgets::text::line_width(&line);
    let right_width = widgets::text::line_width(&widgets::text::line(right.clone()));
    if used + right_width < width {
        line.spans
            .push(Span::raw(" ".repeat(width - used - right_width)));
        line.spans.extend(right);
    }
    widgets::text::clip(line, u16::try_from(width).unwrap_or(u16::MAX))
}

/// A rule across `width` with `left` and `right` set into it, the way the pinned plan's rule is.
fn rule(left: Vec<Span<'static>>, right: Vec<Span<'static>>, width: usize) -> Line<'static> {
    let border = theme::fg("borderMuted");
    let mut spans = vec![Span::styled("── ", border)];
    spans.extend(left);
    spans.push(Span::raw(" "));
    let used = widgets::text::line_width(&widgets::text::line(spans.clone()));
    let right_width = widgets::text::line_width(&widgets::text::line(right.clone()));
    // A space and ` ─` follow the fill when the rule carries a right part.
    let fill = width.saturating_sub(used + right_width + if right_width > 0 { 3 } else { 0 });
    spans.push(Span::styled("─".repeat(fill), border));
    if right_width > 0 {
        spans.push(Span::raw(" "));
        spans.extend(right);
        spans.push(Span::styled(" ─", border));
    }
    widgets::text::clip(
        widgets::text::line(spans),
        u16::try_from(width).unwrap_or(u16::MAX),
    )
}

/// Key hints: each key in the accent colour and what it does in dim text.
fn hints(pairs: &[(&str, &str)]) -> Line<'static> {
    let mut spans = vec![Span::raw(" ")];
    for (index, (key, action)) in pairs.iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled("  ", theme::fg("dim")));
        }
        spans.push(Span::styled((*key).to_owned(), theme::fg("accent")));
        spans.push(Span::styled(format!(" {action}"), theme::fg("dim")));
    }
    widgets::text::line(spans)
}

/// The framed query box: the search glyph, the query with its cursor, and a placeholder that says
/// what is searched while the query is empty.
fn query_box(query: &LineEditor, width: usize) -> [Line<'static>; 3] {
    let border = theme::fg("borderAccent");
    let inner = width.saturating_sub(2).max(1);
    // ` ⌕ ` before the query and a space after it.
    let slot = inner.saturating_sub(4);
    let cursor = query
        .grapheme_indices(true)
        .nth(query.cursor)
        .map_or(query.len(), |(byte, _)| byte);
    let (before, after) = query.split_at(cursor);
    let before = sanitize_single_line(before);
    let mut remaining = slot.saturating_sub(1);
    let visible_before = before
        .graphemes(true)
        .rev()
        .take_while(|part| {
            let columns = display_width(part);
            if columns > remaining {
                return false;
            }
            remaining -= columns;
            true
        })
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<String>();
    let mut content = vec![
        Span::styled("│", border),
        Span::styled(" ⌕ ", theme::fg("accent")),
        Span::styled(visible_before, theme::fg("text")),
        Span::styled("▏", theme::fg("accent")),
    ];
    let after = if query.is_empty() {
        Span::styled(
            widgets::text::clip_text("Search this project's saved conversations", remaining),
            theme::fg("dim").add_modifier(Modifier::ITALIC),
        )
    } else {
        Span::styled(
            widgets::text::clip_text(&sanitize_single_line(after), remaining),
            theme::fg("text"),
        )
    };
    content.push(after);
    let used = widgets::text::line_width(&widgets::text::line(content.clone()));
    content.push(Span::raw(" ".repeat((inner + 1).saturating_sub(used))));
    content.push(Span::styled("│", border));
    [
        widgets::text::line(vec![Span::styled(
            format!("╭{}╮", "─".repeat(inner)),
            border,
        )]),
        widgets::text::line(content),
        widgets::text::line(vec![Span::styled(
            format!("╰{}╯", "─".repeat(inner)),
            border,
        )]),
    ]
}

/// The row under the query box: what the page is doing, how many matched, or what it searches.
fn status_row(page: &Page) -> Line<'static> {
    let busy = theme::fg("dim").add_modifier(Modifier::ITALIC);
    let spans = if page.searching() {
        vec![Span::styled("Searching saved sessions…", busy)]
    } else if let Some(error) = page.diagnostic() {
        vec![Span::styled(
            sanitize_single_line(error),
            theme::fg("error"),
        )]
    } else if !page.hits.is_empty() {
        let sessions = page
            .hits
            .iter()
            .map(|hit| hit.session_id)
            .collect::<HashSet<_>>();
        let plural = |count: usize, word: &str| {
            format!("{count} {word}{}", if count == 1 { "" } else { "es" })
        };
        vec![
            Span::styled(plural(page.hits.len(), "match"), theme::fg("text")),
            Span::styled(
                format!(
                    " in {} session{} · newest first",
                    sessions.len(),
                    if sessions.len() == 1 { "" } else { "s" }
                ),
                theme::fg("muted"),
            ),
        ]
    } else if let Some(searched) = &page.searched {
        vec![Span::styled(
            format!(
                "No matches for “{}” in this project's saved sessions",
                sanitize_single_line(searched)
            ),
            theme::fg("muted"),
        )]
    } else {
        vec![Span::styled(
            "Finds a phrase in your messages, the agent's replies, context summaries and session names.",
            theme::fg("dim"),
        )]
    };
    let mut line = vec![Span::raw("  ")];
    line.extend(spans);
    widgets::text::line(line)
}

/// The results page at `width` × `height`, and the row of every result it shows, counted from the
/// page's first row.
fn results_lines(
    page: &Page,
    width: usize,
    height: usize,
    now_ms: u64,
) -> (Vec<Line<'static>>, Vec<(u16, usize)>) {
    let mut lines = vec![spread(
        vec![
            Span::raw(" "),
            Span::styled("⌕ ", theme::fg("accent")),
            Span::styled(
                "Search history",
                theme::fg("text").add_modifier(Modifier::BOLD),
            ),
            Span::styled(" · ", theme::fg("dim")),
            Span::styled(page.scope.clone(), theme::fg("muted")),
        ],
        vec![
            Span::styled("esc", theme::fg("accent")),
            Span::styled(" close ", theme::fg("dim")),
        ],
        width,
    )];
    lines.push(Line::default());
    lines.extend(query_box(&page.query, width));
    lines.push(status_row(page));
    lines.push(Line::default());

    // The matches, a rule naming each session above its matches, newest first.
    let mut rows: Vec<(Line<'static>, Option<usize>)> = Vec::new();
    let mut previous = None;
    for (index, hit) in page.hits.iter().enumerate() {
        if previous != Some(hit.session_id) {
            // A blank row sets each session's matches apart from the one before.
            if previous.is_some() {
                rows.push((Line::default(), None));
            }
            previous = Some(hit.session_id);
            let age = age(hit.created_at_ms, now_ms);
            // The title gives way to the age: `── `, a space and at least `──` before it, and
            // ` ` and ` ─` around it.
            let title = source_label(
                hit.session_name.as_deref(),
                hit.session_preview.as_deref(),
                width.saturating_sub(display_width(&age) + 9),
            );
            // A session found by its name shows the phrase in its title too.
            rows.push((
                rule(
                    highlighted(
                        &title,
                        page.matched_phrase(),
                        theme::fg("text").add_modifier(Modifier::BOLD),
                    ),
                    vec![Span::styled(age, theme::fg("dim"))],
                    width,
                ),
                None,
            ));
        }
        let selected = index == page.selected;
        let base = if selected {
            theme::style(Some("text"), Some("selectedBg"))
        } else {
            theme::fg("text")
        };
        let mut spans = vec![
            Span::styled(
                if selected { " → " } else { "   " },
                base.patch(theme::fg("accent")),
            ),
            Span::styled(
                format!("{:<ROLE_WIDTH$}", role_label(hit.role)),
                base.patch(theme::fg(if selected { "muted" } else { "dim" })),
            ),
        ];
        spans.extend(highlighted(
            &sanitize_single_line(&hit.snippet),
            page.matched_phrase(),
            base,
        ));
        let mut line = widgets::text::clip(
            widgets::text::line(spans),
            u16::try_from(width).unwrap_or(u16::MAX),
        );
        // The selection runs to the row's end in its own colour, even past a snippet that ends
        // in a match.
        let fill = width.saturating_sub(widgets::text::line_width(&line));
        if selected && fill > 0 {
            line.spans.push(Span::styled(" ".repeat(fill), base));
        }
        rows.push((line, Some(index)));
    }
    let visible = height.saturating_sub(RESULTS_TOP + 1);
    let selected_row = rows
        .iter()
        .position(|(_, hit)| *hit == Some(page.selected))
        .unwrap_or(0);
    let start = selected_row
        .saturating_sub(visible / 2)
        .min(rows.len().saturating_sub(visible));
    let mut hit_rows = Vec::new();
    for (offset, (line, hit)) in rows.into_iter().skip(start).take(visible).enumerate() {
        if let Some(hit) = hit {
            hit_rows.push((u16::try_from(RESULTS_TOP + offset).unwrap_or(u16::MAX), hit));
        }
        lines.push(line);
    }
    while lines.len() + 1 < height {
        lines.push(Line::default());
    }
    // The page searches as the query is typed, so Enter is only for opening a match.
    lines.push(if page.hits.is_empty() {
        hints(&[("type", "to search"), ("esc", "close")])
    } else {
        hints(&[
            ("↑↓", "select"),
            ("enter", "open in a new tab"),
            ("esc", "close"),
        ])
    });
    (lines, hit_rows)
}

/// Paints the results page from screen row `top` down, and records the screen row of every result
/// for the mouse.
fn draw(frame: &mut Frame, page: &Page, top: usize) {
    let area = frame.area();
    let width = usize::from(area.width.max(1));
    let height = usize::from(area.height).saturating_sub(top);
    let (lines, hit_rows) = results_lines(page, width, height, unix_now_ms());
    let top_row = u16::try_from(top).unwrap_or(u16::MAX);
    *page.hit_rows.borrow_mut() = hit_rows
        .into_iter()
        .map(|(row, hit)| (row.saturating_add(top_row), hit))
        .collect();
    for (row, line) in lines.iter().enumerate().take(height) {
        paint_line_at(frame, top + row, 0, line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 10 * 86_400_000;

    fn texts(lines: &[Line<'static>]) -> Vec<String> {
        lines.iter().map(crate::tui::line_text).collect()
    }

    fn hit(
        session_id: SessionId,
        name: Option<&str>,
        preview: Option<&str>,
        role: SessionSearchRole,
        snippet: &str,
    ) -> SessionSearchHit {
        SessionSearchHit {
            session_id,
            entry_id: EntryId::new(),
            session_name: name.map(str::to_owned),
            session_preview: preview.map(str::to_owned),
            created_at_ms: NOW - 2 * 3_600_000,
            role,
            snippet: snippet.to_owned(),
        }
    }

    /// A page that searched `query` and found `hits`.
    fn searched(query: &str, hits: Vec<SessionSearchHit>) -> Page {
        let mut page = Page {
            scope: "~/codes/vanora".to_owned(),
            ..Page::default()
        };
        page.query.insert(query);
        let id = page.begin(query);
        page.finish(id, Ok(hits));
        page
    }

    type BrowserHarness = (
        Browser,
        sync_mpsc::Receiver<(u64, String)>,
        sync_mpsc::Sender<(u64, Result<Vec<SessionSearchHit>>)>,
    );

    /// A browser showing `query`'s results, with the worker's channels in the test's hands.
    fn browser_over(query: &str, hits: Vec<SessionSearchHit>) -> BrowserHarness {
        let mut browser = Browser::preview("~/codes/vanora", query, hits);
        let (requests, request_rx) = sync_mpsc::channel();
        let (response_tx, responses) = sync_mpsc::channel();
        browser.requests = requests;
        browser.responses = responses;
        (browser, request_rx, response_tx)
    }

    /// The screen an 80 × 13 terminal shows with the browser's page under a tab strip.
    fn drawn_screen(browser: &Browser) -> ratatui::buffer::Buffer {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 13)).unwrap();
        terminal.draw(|frame| browser.draw(frame, 1)).unwrap();
        terminal.backend().buffer().clone()
    }

    /// The text of each row of `screen`.
    fn screen_rows(screen: &ratatui::buffer::Buffer) -> Vec<String> {
        screen
            .content()
            .chunks(80)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect())
            .collect()
    }

    #[test]
    fn enter_opens_the_picked_match_once_the_results_settle() {
        let keymap = keymap::Keymap::defaults();
        let enter = || Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let mut page = Page::default();
        page.handle_event(Event::Paste("needle".to_owned()), &keymap);
        let Step::Search(query) = page.handle_event(enter(), &keymap) else {
            panic!("Enter searches a waiting query at once");
        };
        assert_eq!(query, "needle");
        let id = page.begin(&query);
        assert!(
            matches!(page.handle_event(enter(), &keymap), Step::Continue),
            "a match from a search still running is not opened"
        );
        let found = hit(
            SessionId::new(),
            None,
            None,
            SessionSearchRole::User,
            "a needle",
        );
        page.finish(id, Ok(vec![found.clone()]));
        let Step::Open(pick) = page.handle_event(enter(), &keymap) else {
            panic!("Enter opens the selected match");
        };
        assert_eq!(
            pick,
            HistoryPick {
                session_id: found.session_id,
                entry_id: found.entry_id,
                query: "needle".to_owned(),
            }
        );
        let escape = Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(page.handle_event(escape, &keymap), Step::Close));
    }

    #[test]
    fn the_empty_page_names_its_scope_and_what_it_searches() {
        crate::tui::widgets::init_test_theme();
        let page = Page {
            scope: "~/codes/vanora".to_owned(),
            ..Page::default()
        };
        let (lines, hit_rows) = results_lines(&page, 80, 16, NOW);
        let rows = texts(&lines);
        assert_eq!(rows.len(), 16, "the page fills the height it is given");
        assert!(
            rows[2].starts_with("╭") && rows[2].ends_with("╮"),
            "the query box is framed: {rows:?}"
        );
        assert_eq!(
            crate::tui::display_width(&rows[3]),
            80,
            "the query box spans the width: {rows:?}"
        );
        assert!(hit_rows.is_empty(), "no result row is a mouse target");
    }

    #[test]
    fn matches_are_grouped_by_session_with_the_phrase_highlighted() {
        crate::tui::widgets::init_test_theme();
        let footer = SessionId::new();
        let other = SessionId::new();
        let page = searched(
            "footer gap",
            vec![
                hit(
                    footer,
                    Some("Fix the footer"),
                    Some("why is the footer uneven?"),
                    SessionSearchRole::User,
                    "make the Footer Gap one constant",
                ),
                hit(
                    footer,
                    Some("Fix the footer"),
                    Some("why is the footer uneven?"),
                    SessionSearchRole::Assistant,
                    "the footer gap was two columns",
                ),
                hit(
                    other,
                    None,
                    Some("tidy the status band"),
                    SessionSearchRole::Compaction,
                    "moved the footer gap work",
                ),
            ],
        );
        let (lines, hit_rows) = results_lines(&page, 80, 20, NOW);
        let rows = texts(&lines);
        assert!(rows[7].contains("Fix the footer"), "{rows:?}");
        assert!(
            rows[8]
                .trim_end()
                .ends_with("make the Footer Gap one constant"),
            "{rows:?}"
        );
        assert!(
            rows[9]
                .trim_end()
                .ends_with("the footer gap was two columns"),
            "{rows:?}"
        );
        assert!(
            rows[10].is_empty(),
            "a blank row parts the sessions: {rows:?}"
        );
        assert!(rows[11].contains("tidy the status band"), "{rows:?}");
        assert!(
            rows[12].trim_end().ends_with("moved the footer gap work"),
            "{rows:?}"
        );
        assert_eq!(hit_rows, [(8, 0), (9, 1), (12, 2)]);

        // The phrase is highlighted case-insensitively on the search's yellow.
        let matched = lines[8]
            .spans
            .iter()
            .find(|span| span.content == "Footer Gap")
            .expect("the match is its own span");
        assert_eq!(
            matched.style.bg,
            Some(crate::tui::selection::SEARCH_MATCH_BG)
        );
        // The selected row is drawn on the selection colour across the width, including the
        // fill past its last match.
        assert_eq!(crate::tui::display_width(&rows[8]), 80);
        assert_eq!(
            lines[8].spans[0].style.bg,
            theme::style(None, Some("selectedBg")).bg
        );
        let fill = lines[8].spans.last().unwrap();
        assert!(fill.content.trim().is_empty());
        assert_eq!(fill.style.bg, theme::style(None, Some("selectedBg")).bg);
    }

    #[test]
    fn session_titles_match_resume_and_give_way_to_the_age() {
        crate::tui::widgets::init_test_theme();
        let (named, previewed, bare) = (SessionId::new(), SessionId::new(), SessionId::new());
        let long = "a first message long enough that it would run into the age on the right side";
        let page = searched(
            "gap",
            vec![
                hit(
                    named,
                    Some("Footer"),
                    Some("ignored"),
                    SessionSearchRole::User,
                    "gap",
                ),
                hit(previewed, None, Some(long), SessionSearchRole::User, "gap"),
                hit(bare, None, None, SessionSearchRole::User, "gap"),
            ],
        );
        let (lines, _) = results_lines(&page, 60, 20, NOW);
        let rows = texts(&lines);
        let rules = rows
            .iter()
            .filter(|row| row.starts_with("── "))
            .collect::<Vec<_>>();
        assert_eq!(rules.len(), 3, "{rows:?}");
        assert!(rules[0].contains("Footer"), "{rules:?}");
        assert!(
            rules[1].contains("a first message"),
            "a session without a name is titled by its first message: {rules:?}"
        );
        assert!(
            !rules[1].contains(long),
            "a long title makes way for the age: {rules:?}"
        );
        assert!(rules[1].contains("2h ago"), "the age stays: {rules:?}");
        for rule in rules {
            assert_eq!(crate::tui::display_width(rule), 60, "{rule:?}");
        }
    }

    #[test]
    fn a_session_found_by_its_name_shows_the_phrase_in_its_title() {
        crate::tui::widgets::init_test_theme();
        let session = SessionId::new();
        let mut title = hit(
            session,
            Some("Even out the footer gap"),
            None,
            SessionSearchRole::Title,
            "Even out the footer gap",
        );
        title.created_at_ms = NOW - 3_600_000;
        let page = searched("footer gap", vec![title]);
        let (lines, hit_rows) = results_lines(&page, 80, 12, NOW);
        let rows = texts(&lines);
        assert!(
            rows[7].starts_with("── Even out the footer gap ─"),
            "{rows:?}"
        );
        assert!(
            lines[7]
                .spans
                .iter()
                .any(|span| span.content == "footer gap"
                    && span.style.bg == Some(crate::tui::selection::SEARCH_MATCH_BG)),
            "the phrase is highlighted in the title: {:?}",
            lines[7]
        );
        assert_eq!(hit_rows, [(8, 0)]);
        // The selection fills the row past the match in its own colour, not the match's.
        let fill = lines[8].spans.last().unwrap();
        assert!(fill.content.trim().is_empty());
        assert_eq!(fill.style.bg, theme::style(None, Some("selectedBg")).bg);
    }

    #[test]
    fn typing_searches_once_the_query_rests() {
        crate::tui::widgets::init_test_theme();
        let keymap = keymap::Keymap::defaults();
        let (mut browser, requests, responses) = browser_over(
            "gap",
            vec![hit(
                SessionId::new(),
                None,
                None,
                SessionSearchRole::User,
                "gap one",
            )],
        );
        for character in " two".chars() {
            browser.handle_event(
                Event::Key(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE)),
                &keymap,
            );
        }
        assert!(
            !browser.tick(Instant::now()),
            "nothing is searched while typing"
        );
        assert!(
            requests.try_recv().is_err(),
            "no search is sent while typing"
        );

        // The old results stay on screen, still highlighted from the query that found them.
        let screen = drawn_screen(&browser);
        let rows = screen_rows(&screen);
        let row = rows
            .iter()
            .position(|row| row.contains("gap one"))
            .expect("the old result stays on screen while the new search waits")
            as u16;
        let column = (0..80u16)
            .find(|column| screen[(*column, row)].symbol() == "g")
            .expect("the matched phrase is painted");
        assert_eq!(
            screen[(column, row)].bg,
            crate::tui::selection::SEARCH_MATCH_BG,
            "the old result keeps its highlight"
        );
        // A press on an old result only selects it while the search waits.
        assert!(matches!(
            browser.handle_event(
                Event::Mouse(crossterm::event::MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: 10,
                    row,
                    modifiers: KeyModifiers::NONE,
                }),
                &keymap,
            ),
            BrowserAction::Continue
        ));

        // Once typing rests, the edited query is sent exactly once.
        assert!(
            browser.tick(Instant::now() + SEARCH_DEBOUNCE),
            "the search runs once typing rests"
        );
        let (id, query) = requests.try_recv().expect("the edited query is sent");
        assert_eq!(query, "gap two");
        assert!(requests.try_recv().is_err(), "one search per rest");

        // A trailing space asks nothing new.
        browser.handle_event(
            Event::Key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE)),
            &keymap,
        );
        assert!(!browser.tick(Instant::now() + SEARCH_DEBOUNCE));
        assert!(
            requests.try_recv().is_err(),
            "a trailing space does not search again"
        );

        // An emptied query clears the page at once, and the abandoned answer changes nothing.
        for _ in 0.."gap two ".len() {
            browser.handle_event(
                Event::Key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)),
                &keymap,
            );
        }
        assert!(!browser.tick(Instant::now() + SEARCH_DEBOUNCE));
        assert!(
            requests.try_recv().is_err(),
            "an emptied query searches nothing"
        );
        responses.send((id, Ok(Vec::new()))).unwrap();
        browser.update();
        let screen = drawn_screen(&browser);
        assert!(
            !screen_rows(&screen)
                .iter()
                .any(|row| row.contains("gap one")),
            "an emptied query clears the page at once"
        );
    }

    #[test]
    fn an_answer_to_an_older_query_is_dropped() {
        let keymap = keymap::Keymap::defaults();
        let mut page = Page::default();
        page.query.insert("ga");
        let first_id = page.begin("ga");
        page.handle_key(
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE),
            &keymap,
        );
        let second = page
            .due_search(Instant::now() + SEARCH_DEBOUNCE)
            .expect("the edit is searched");
        let second_id = page.begin(&second);
        page.finish(
            first_id,
            Ok(vec![hit(
                SessionId::new(),
                None,
                None,
                SessionSearchRole::User,
                "ga",
            )]),
        );
        assert!(page.hits.is_empty() && page.searched.is_none());
        page.finish(second_id, Ok(Vec::new()));
        assert_eq!(page.searched.as_deref(), Some("gap"));
    }

    #[test]
    fn a_press_selects_a_result_and_a_second_press_opens_it() {
        crate::tui::widgets::init_test_theme();
        let session = SessionId::new();
        let browser = Browser::preview(
            "~/codes/vanora",
            "gap",
            vec![
                hit(session, None, None, SessionSearchRole::User, "gap one"),
                hit(session, None, None, SessionSearchRole::User, "gap two"),
            ],
        );
        // A tab's page sits under the tab strip, one row down.
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 13)).unwrap();
        terminal.draw(|frame| browser.draw(frame, 1)).unwrap();
        let mut page = browser.page;
        let keymap = keymap::Keymap::defaults();
        let press = |row| {
            Event::Mouse(crossterm::event::MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 10,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };
        assert!(matches!(
            page.handle_event(press(10), &keymap),
            Step::Continue
        ));
        assert_eq!(page.selected, 1);
        assert!(matches!(
            page.handle_event(press(10), &keymap),
            Step::Open(pick) if pick.query == "gap"
        ));
    }

    #[test]
    fn failed_search_clears_requested_and_startup_bytes_drain_into_events() {
        let keymap = keymap::Keymap::defaults();
        let mut page = Page::default();
        page.handle_key(
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE),
            &keymap,
        );
        let id = page.begin("a");
        page.finish(id, Err(anyhow::anyhow!("transient io failure")));
        assert!(page.status.contains("transient io failure"));

        // Editing away and back to the failed query must schedule a fresh search.
        page.handle_key(
            KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE),
            &keymap,
        );
        page.handle_key(
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
            &keymap,
        );
        assert_eq!(
            page.due_search(Instant::now() + SEARCH_DEBOUNCE).as_deref(),
            Some("a")
        );

        let drained =
            drain_pending_startup_events(b"\x1b]11;rgb:0/0/0\x07hi".iter().copied().collect());
        assert_eq!(
            drained.into_iter().collect::<Vec<_>>(),
            vec![
                Event::Key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE)),
                Event::Key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE)),
            ]
        );
    }
}
