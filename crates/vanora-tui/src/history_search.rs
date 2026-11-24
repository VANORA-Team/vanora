//! Standalone project history search and read-only session reader.

use std::cell::Cell;
use std::sync::mpsc as sync_mpsc;

use vanora_core::{
    DEFAULT_SESSION_SEARCH_LIMIT, SessionSearchContext, SessionSearchHit, SessionSearchRole,
    read_session_history_for_search, search_session_history,
};

use super::*;

#[derive(Default)]
struct Page {
    query: LineEditor,
    kill_ring: KillRing,
    hits: Vec<SessionSearchHit>,
    selected: usize,
    request_id: u64,
    pending: Option<u64>,
    opening_entry: bool,
    status: String,
    reader: Option<Reader>,
}

struct Reader {
    context: SessionSearchContext,
    scroll: Cell<isize>,
    layout: RefCell<Option<ReaderLayout>>,
}

struct ReaderLayout {
    width: usize,
    rows: Vec<Line<'static>>,
    anchor: usize,
}

enum Request {
    Search(String),
    Read(SessionId, EntryId),
}

enum Response {
    Search(Vec<SessionSearchHit>),
    Read(SessionSearchContext),
}

enum Step {
    Continue,
    Request(Request),
    Exit(Option<SessionId>),
}

impl Page {
    fn query_changed(&mut self) {
        self.hits.clear();
        self.selected = 0;
        self.pending = None;
        self.opening_entry = false;
        self.status.clear();
    }

    fn scroll(&mut self, rows: isize) {
        if let Some(reader) = &self.reader {
            reader.scroll.set(reader.scroll.get().saturating_add(rows));
        } else {
            self.selected = self
                .selected
                .saturating_add_signed(rows)
                .min(self.hits.len().saturating_sub(1));
        }
    }

    fn handle_event(&mut self, event: Event, keymap: &keymap::Keymap) -> Step {
        match event {
            Event::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                return self.handle_key(key, keymap);
            }
            Event::Paste(text) if self.reader.is_none() => {
                self.query.insert(&sanitize_single_line(&text));
                self.query_changed();
            }
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::ScrollUp => self.scroll(-3),
                MouseEventKind::ScrollDown => self.scroll(3),
                _ => {}
            },
            _ => {}
        }
        Step::Continue
    }

    fn handle_key(&mut self, key: KeyEvent, keymap: &keymap::Keymap) -> Step {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return Step::Exit(None);
        }
        if key.code == KeyCode::Esc || keymap.matches(&key, keymap::SELECT_CANCEL) {
            if self.reader.take().is_some() || self.opening_entry {
                self.pending = None;
                self.opening_entry = false;
                self.status.clear();
                return Step::Continue;
            }
            return Step::Exit(None);
        }
        if let Some(reader) = &self.reader
            && key.code == KeyCode::Char('r')
            && key.modifiers.is_empty()
        {
            return Step::Exit(Some(reader.context.session_id));
        }
        if keymap.matches(&key, keymap::SELECT_UP) {
            self.scroll(-1);
        } else if keymap.matches(&key, keymap::SELECT_DOWN) {
            self.scroll(1);
        } else if keymap.matches(&key, keymap::SELECT_PAGE_UP) {
            self.scroll(-10);
        } else if keymap.matches(&key, keymap::SELECT_PAGE_DOWN) {
            self.scroll(10);
        } else if self.reader.is_none() {
            if keymap.matches(&key, keymap::SELECT_CONFIRM) {
                if self.pending.is_some() {
                    return Step::Continue;
                }
                if let Some(hit) = self.hits.get(self.selected) {
                    return Step::Request(Request::Read(hit.session_id, hit.entry_id));
                }
                let query = self.query.trim();
                if !query.is_empty() {
                    return Step::Request(Request::Search(query.to_owned()));
                }
            } else if edit_query_line(&mut self.query, &mut self.kill_ring, keymap, &key) {
                self.query_changed();
            }
        }
        Step::Continue
    }

    fn begin(&mut self, request: &Request) -> u64 {
        self.request_id = self.request_id.wrapping_add(1).max(1);
        self.pending = Some(self.request_id);
        self.opening_entry = matches!(request, Request::Read(..));
        self.status = if self.opening_entry {
            "Opening saved session…"
        } else {
            "Searching saved sessions…"
        }
        .to_owned();
        self.request_id
    }

    fn finish(&mut self, id: u64, response: Result<Response>) {
        if self.pending != Some(id) {
            return;
        }
        self.pending = None;
        self.opening_entry = false;
        match response {
            Ok(Response::Search(hits)) => {
                self.status = if hits.is_empty() {
                    "No matching entries in this project's saved sessions".to_owned()
                } else {
                    String::new()
                };
                self.hits = hits;
                self.selected = 0;
            }
            Ok(Response::Read(context)) => {
                self.status.clear();
                self.reader = Some(Reader {
                    context,
                    scroll: Cell::new(0),
                    layout: RefCell::new(None),
                });
            }
            Err(error) => self.status = sanitize_single_line(&format!("{error:#}")),
        }
    }
}

pub(crate) struct Browser {
    page: Page,
    requests: sync_mpsc::Sender<(u64, Request)>,
    responses: sync_mpsc::Receiver<(u64, Result<Response>)>,
}

pub(crate) enum BrowserAction {
    Continue,
    Close,
    Resume(SessionId),
}

impl Browser {
    fn new(
        store: SessionStore,
        working_directory: PathBuf,
        ready: impl Fn() + Send + 'static,
    ) -> Result<Self> {
        let (requests, request_rx) = sync_mpsc::channel::<(u64, Request)>();
        let (response_tx, responses) = sync_mpsc::channel();
        let _worker = std::thread::Builder::new()
            .name("vanora-history-search".to_owned())
            .spawn(move || {
                while let Ok(mut job) = request_rx.recv() {
                    // Edits can supersede a disk read before it starts.
                    for later_job in request_rx.try_iter() {
                        job = later_job;
                    }
                    let (id, request) = job;
                    let response = match request {
                        Request::Search(query) => search_session_history(
                            &store,
                            &working_directory,
                            &query,
                            DEFAULT_SESSION_SEARCH_LIMIT,
                            None,
                        )
                        .map(Response::Search),
                        Request::Read(session_id, entry_id) => read_session_history_for_search(
                            &store,
                            &working_directory,
                            session_id,
                            entry_id,
                        )
                        .map(Response::Read),
                    };
                    if response_tx.send((id, response)).is_err() {
                        break;
                    }
                    ready();
                }
            })
            .context("start history search worker")?;
        Ok(Self {
            page: Page::default(),
            requests,
            responses,
        })
    }

    pub(crate) fn handle_event(&mut self, event: Event, keymap: &keymap::Keymap) -> BrowserAction {
        match self.page.handle_event(event, keymap) {
            Step::Continue => BrowserAction::Continue,
            Step::Request(request) => {
                let id = self.page.begin(&request);
                if self.requests.send((id, request)).is_err() {
                    self.page
                        .finish(id, Err(anyhow::anyhow!("History search worker stopped")));
                }
                BrowserAction::Continue
            }
            Step::Exit(Some(session_id)) => BrowserAction::Resume(session_id),
            Step::Exit(None) => BrowserAction::Close,
        }
    }

    pub(crate) fn update(&mut self) -> bool {
        let mut updated = false;
        for (id, response) in self.responses.try_iter() {
            self.page.finish(id, response);
            updated = true;
        }
        updated
    }

    pub(crate) fn draw(&self, frame: &mut Frame) {
        draw(frame, &self.page);
    }
}

pub(crate) fn open(tab: &mut Tab, event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>) {
    let (Some(store), Some(directory)) = (&tab.session_store, &tab.app.workspace_root) else {
        return;
    };
    if tab.app.remote_access.is_some() {
        return;
    }
    let (tab_id, event_tx) = (tab.id, event_tx.clone());
    match Browser::new(store.clone(), directory.clone(), move || {
        let _ = event_tx.send((tab_id, UiEvent::HistorySearchReady));
    }) {
        Ok(browser) => {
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

/// Open the local history browser. The chosen session is returned only after an
/// explicit resume from the read-only viewer.
pub fn run_history_search(
    store: SessionStore,
    working_directory: PathBuf,
) -> Result<Option<SessionId>> {
    theme::initialize_for_terminal(None)?;
    let keybindings = user_config_dir()
        .ok()
        .map(|dir| dir.join("keybindings.json"));
    let keymap = keymap::KeymapCell::new(keybindings).current();
    let mut browser = Browser::new(store, working_directory, || {})?;
    let session = TerminalSession::enter(TerminalOptions::default(), ())?;
    let io = session.terminal_io();
    let mut terminal = TerminalRuntime::new(&io)?;
    let mut size = terminal::size()?;
    let mut dirty = true;
    loop {
        dirty |= browser.update();
        if dirty {
            terminal.draw(
                &io,
                size,
                |_| Vec::new(),
                |frame| browser.draw(frame),
                |_| Vec::new(),
            )?;
            dirty = false;
        }
        if !crossterm::event::poll(Duration::from_millis(50))? {
            continue;
        }
        let event = crossterm::event::read()?;
        if let Event::Resize(width, height) = event {
            size = (width, height);
        }
        match browser.handle_event(event, &keymap) {
            BrowserAction::Continue => {}
            BrowserAction::Close => return Ok(None),
            BrowserAction::Resume(session_id) => return Ok(Some(session_id)),
        }
        dirty = true;
    }
}

fn source_label(name: Option<&str>, id: SessionId) -> String {
    name.filter(|name| !name.trim().is_empty())
        .map_or_else(|| id.to_string()[..8].to_owned(), sanitize_single_line)
}

fn role_label(role: SessionSearchRole) -> &'static str {
    match role {
        SessionSearchRole::User => "User",
        SessionSearchRole::Assistant => "Assistant",
        SessionSearchRole::Compaction => "Context summary",
    }
}

fn query_line(query: &LineEditor, width: usize) -> Line<'static> {
    let cursor = query
        .grapheme_indices(true)
        .nth(query.cursor)
        .map_or(query.len(), |(byte, _)| byte);
    let (before, after) = query.split_at(cursor);
    let before = sanitize_single_line(before);
    let mut remaining = width.saturating_sub(3);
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
    Line::from(vec![
        Span::styled("› ", theme::fg("accent")),
        Span::raw(visible_before),
        Span::styled("▏", theme::fg("accent")),
        Span::raw(widgets::text::clip_text(
            &sanitize_single_line(after),
            remaining,
        )),
    ])
}

fn draw_results(frame: &mut Frame, page: &Page, width: usize, height: usize) {
    paint_line_at(
        frame,
        0,
        0,
        &Line::styled("Session History", theme::fg("accent")),
    );
    paint_line_at(frame, 1, 0, &query_line(&page.query, width));
    let visible = height.saturating_sub(4);
    let start = page
        .selected
        .saturating_sub(visible / 2)
        .min(page.hits.len().saturating_sub(visible));
    for (index, hit) in page.hits.iter().enumerate().skip(start).take(visible) {
        let source = source_label(hit.session_name.as_deref(), hit.session_id);
        let source = widgets::text::clip_text(&source, width / 4);
        let row = format!("  {source} · {}", sanitize_single_line(&hit.snippet));
        let style = if page.selected == index {
            theme::fg("accent").add_modifier(Modifier::REVERSED)
        } else {
            theme::fg("text")
        };
        paint_line_at(frame, 2 + index - start, 0, &Line::styled(row, style));
    }
    let hint = if !page.status.is_empty() {
        &page.status
    } else if page.hits.is_empty() {
        "Enter search · Esc close"
    } else {
        "↑/↓ select · Enter read · Esc close"
    };
    paint_line_at(
        frame,
        height.saturating_sub(1),
        0,
        &Line::styled(hint.to_owned(), theme::fg("muted")),
    );
}

fn layout_reader(context: &SessionSearchContext, width: usize) -> ReaderLayout {
    let mut rows = Vec::new();
    let mut anchor = 0;
    for (index, entry) in context.entries.iter().enumerate() {
        let current = index == context.selected;
        if current {
            anchor = rows.len();
        }
        let label = role_label(entry.role);
        let title = if current {
            format!("{label} · Match")
        } else {
            label.to_owned()
        };
        rows.push(Line::styled(
            title,
            theme::fg(if current { "accent" } else { "muted" }),
        ));
        let lines = sanitize_terminal_text(&entry.text)
            .lines()
            .map(|line| Line::raw(line.to_owned()))
            .collect::<Vec<_>>();
        rows.extend(widgets::text::wrap_lines(&lines, width));
        rows.push(Line::default());
    }
    ReaderLayout {
        width,
        rows,
        anchor,
    }
}

fn draw_reader(frame: &mut Frame, reader: &Reader, width: usize, height: usize) {
    let context = &reader.context;
    let label = source_label(context.session_name.as_deref(), context.session_id);
    paint_line_at(frame, 0, 0, &Line::styled(label, theme::fg("accent")));
    let mut layout = reader.layout.borrow_mut();
    if layout.as_ref().is_none_or(|layout| layout.width != width) {
        *layout = Some(layout_reader(context, width));
    }
    let layout = layout.as_ref().expect("reader layout was initialized");
    let visible = height.saturating_sub(2);
    let last = layout.rows.len().saturating_sub(visible);
    let base = layout.anchor.saturating_sub(1).min(last);
    let top = base.saturating_add_signed(reader.scroll.get()).min(last);
    reader.scroll.set(top as isize - base as isize);
    for (index, line) in layout.rows.iter().skip(top).take(visible).enumerate() {
        paint_line_at(frame, index + 1, 0, line);
    }
    paint_line_at(
        frame,
        height.saturating_sub(1),
        0,
        &Line::styled("↑/↓ scroll · r resume · Esc results", theme::fg("muted")),
    );
}

fn draw(frame: &mut Frame, page: &Page) {
    let area = frame.area();
    let (width, height) = (usize::from(area.width.max(1)), usize::from(area.height));
    if let Some(reader) = &page.reader {
        draw_reader(frame, reader, width, height);
    } else {
        draw_results(frame, page, width, height);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vanora_core::SessionSearchEntry;

    #[test]
    fn history_search_keeps_reading_separate_from_resuming() {
        let session_id = SessionId::new();
        let entry_id = EntryId::new();
        let keymap = keymap::Keymap::defaults();
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let escape = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        let mut page = Page::default();
        page.handle_event(Event::Paste("needle".to_owned()), &keymap);
        let Step::Request(request) = page.handle_key(enter, &keymap) else {
            panic!("a query submits a search");
        };
        assert!(matches!(&request, Request::Search(query) if query == "needle"));
        let id = page.begin(&request);
        page.finish(
            id,
            Ok(Response::Search(vec![SessionSearchHit {
                session_id,
                entry_id,
                session_name: None,
                created_at_ms: 0,
                role: SessionSearchRole::User,
                snippet: "needle".to_owned(),
            }])),
        );

        let Step::Request(request) = page.handle_key(enter, &keymap) else {
            panic!("a hit opens the reader");
        };
        assert!(matches!(&request, Request::Read(session, entry)
            if *session == session_id && *entry == entry_id));
        let context = SessionSearchContext {
            session_id,
            session_name: None,
            entries: vec![SessionSearchEntry {
                entry_id,
                role: SessionSearchRole::User,
                text: "needle".to_owned(),
                created_at_ms: 0,
            }],
            selected: 0,
        };

        let id = page.begin(&request);
        assert!(matches!(page.handle_key(escape, &keymap), Step::Continue));
        page.finish(id, Ok(Response::Read(context.clone())));
        assert!(page.reader.is_none(), "a cancelled request stays closed");
        assert_eq!(page.hits.len(), 1);

        let id = page.begin(&request);
        page.finish(id, Ok(Response::Read(context)));
        assert!(matches!(page.handle_key(enter, &keymap), Step::Continue));
        let resume = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE);
        assert!(
            matches!(page.handle_key(resume, &keymap), Step::Exit(Some(id))
            if id == session_id)
        );
    }
}
