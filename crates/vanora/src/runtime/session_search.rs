//! Read-only search over the visible text of saved session branches.
//!
//! A search reads the project's session files newest first. Most files cannot hold the phrase, so
//! each is first checked as raw bytes for text, escapes, or adjacent blocks that could contain
//! the phrase. A [`SessionSearchCache`] keeps the visible text of the sessions a search parsed,
//! so a search that runs again on every pause in typing parses each file once.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use crate::runtime::storage::transcript::{
    COMPACTION_ENTRY_KIND, EntryId, SessionEntry, SessionId, SessionSnapshot, SessionStore,
};
use anyhow::{Context, Result, ensure};
use regex::{Regex, RegexBuilder};
use serde_json::Value;

use crate::runtime::model::user_entry_content;

pub const DEFAULT_SESSION_SEARCH_LIMIT: usize = 30;
const MAX_SEARCH_RESULTS: usize = 100;
const MAX_QUERY_CHARS: usize = 200;
const SNIPPET_CHARS: usize = 240;
const SNIPPET_CONTEXT_CHARS: usize = 16;

pub use vanora_protocol::session_search::SessionSearchRole;
pub type SessionSearchHit = vanora_protocol::session_search::SessionSearchHit<SessionId, EntryId>;
pub type SessionSearchContext =
    vanora_protocol::session_search::SessionSearchContext<SessionId, EntryId>;
pub type SessionSearchEntry = vanora_protocol::session_search::SessionSearchEntry<EntryId>;

/// Find a case-insensitive literal phrase in saved sessions whose recorded
/// working directory matches the requested directory. Results are newest
/// first and come from each session's current branch, including turns before
/// context compaction.
pub fn search_session_history(
    store: &SessionStore,
    working_directory: &Path,
    query: &str,
    limit: usize,
    exclude_session: Option<SessionId>,
) -> Result<Vec<SessionSearchHit>> {
    search_session_history_cached(
        store,
        working_directory,
        query,
        limit,
        exclude_session,
        &mut SessionSearchCache::default(),
    )
}

/// Validate the query and result limit at the boundary before scanning session files.
pub fn validate_session_search_query(query: &str, limit: usize) -> Result<&str> {
    let query = query.trim();
    ensure!(!query.is_empty(), "session search query is empty");
    ensure!(
        query.chars().count() <= MAX_QUERY_CHARS,
        "session search query exceeds {MAX_QUERY_CHARS} characters"
    );
    ensure!(
        (1..=MAX_SEARCH_RESULTS).contains(&limit),
        "session search limit must be between 1 and {MAX_SEARCH_RESULTS}"
    );
    Ok(query)
}

/// Search the same saved history while excluding sessions filtered by the caller.
pub fn search_session_history_filtered(
    store: &SessionStore,
    working_directory: &Path,
    query: &str,
    limit: usize,
    include_session: impl Fn(SessionId) -> bool,
) -> Result<Vec<SessionSearchHit>> {
    search_session_history_with_filter(
        store,
        working_directory,
        query,
        limit,
        include_session,
        &mut SessionSearchCache::default(),
    )
}

/// Search saved history while reusing previously indexed sessions.
pub fn search_session_history_cached(
    store: &SessionStore,
    working_directory: &Path,
    query: &str,
    limit: usize,
    exclude_session: Option<SessionId>,
    cache: &mut SessionSearchCache,
) -> Result<Vec<SessionSearchHit>> {
    search_session_history_with_filter(
        store,
        working_directory,
        query,
        limit,
        |id| Some(id) != exclude_session,
        cache,
    )
}

fn search_session_history_with_filter(
    store: &SessionStore,
    working_directory: &Path,
    query: &str,
    limit: usize,
    include_session: impl Fn(SessionId) -> bool,
    cache: &mut SessionSearchCache,
) -> Result<Vec<SessionSearchHit>> {
    let query = validate_session_search_query(query, limit)?;
    let matcher = RegexBuilder::new(&regex::escape(query))
        .case_insensitive(true)
        .build()?;
    let raw = RawFilter::new(query)?;
    let working_directory = resolve_working_directory(working_directory)?;
    if cache.working_directory.as_deref() != Some(working_directory.as_path()) {
        cache.sessions.clear();
        cache.working_directory = Some(working_directory.clone());
    }
    // Visit likely recent sessions first. A file's mtime can precede its entries after
    // import or a clock change, so only entry timestamps may rule a session out.
    let mut files = store
        .list_session_ids()?
        .into_iter()
        .filter(|id| include_session(*id))
        .filter_map(|id| Some((id, FileStamp::read(&store.session_path(id))?)))
        .collect::<Vec<_>>();
    files.sort_by_key(|(_, stamp)| std::cmp::Reverse(stamp.modified));
    let listed = files.iter().map(|(id, _)| *id).collect::<HashSet<_>>();
    cache.sessions.retain(|id, _| listed.contains(id));

    let mut hits: Vec<SessionSearchHit> = Vec::with_capacity(limit);
    for (session_id, stamp) in files {
        // The oldest result while the list is full: nothing older can join it.
        let floor = (hits.len() == limit).then(|| hits[limit - 1].created_at_ms);
        let session = match cache.sessions.get(&session_id) {
            Some(CachedSession::Elsewhere(cached)) if *cached == stamp => continue,
            Some(CachedSession::Indexed(cached, session)) if *cached == stamp => {
                Arc::clone(session)
            }
            _ => {
                let Some(session) =
                    read_session(store, session_id, stamp, &working_directory, &raw, cache)
                else {
                    continue;
                };
                session
            }
        };
        if floor.is_some_and(|floor| session.newest_ms().is_none_or(|newest| newest < floor)) {
            continue;
        }
        collect_hits(session_id, &session, &matcher, limit, &mut hits);
    }
    Ok(hits)
}

/// The visible text of saved sessions, kept between searches.
///
/// Each session is keyed by its file's length and modification time, so a session that changed
/// is read again and the rest are searched from memory. A session recorded in another directory
/// is remembered as such, so its file is not opened again either. A session whose file could not
/// hold the phrase is not kept: telling that took no parse.
#[derive(Default)]
pub struct SessionSearchCache {
    working_directory: Option<PathBuf>,
    sessions: HashMap<SessionId, CachedSession>,
}

/// What a session file looked like when it was read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
}

impl FileStamp {
    fn read(path: &Path) -> Option<Self> {
        let metadata = std::fs::metadata(path).ok()?;
        Some(Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
        })
    }
}

enum CachedSession {
    Elsewhere(FileStamp),
    Indexed(FileStamp, Arc<IndexedSession>),
}

/// The searchable text of one session's active branch.
struct IndexedSession {
    name: Option<String>,
    preview: Option<String>,
    /// The entries with visible text, newest first.
    entries: Vec<IndexedEntry>,
}

struct IndexedEntry {
    entry_id: EntryId,
    created_at_ms: u64,
    role: SessionSearchRole,
    text: String,
}

impl IndexedSession {
    fn new(snapshot: &SessionSnapshot) -> Result<Self> {
        let mut entries = snapshot
            .active_branch()?
            .into_iter()
            .rev()
            .filter_map(|entry| {
                let (role, text) = visible_text(entry)?;
                (!text.trim().is_empty()).then(|| IndexedEntry {
                    entry_id: entry.id,
                    created_at_ms: entry.created_at_ms,
                    role,
                    text: text.into_owned(),
                })
            })
            .collect::<Vec<_>>();
        // A branch is written oldest first, so this sort only settles entries whose clocks
        // disagree; a search can then stop at the first entry too old to join the results.
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.created_at_ms));
        Ok(Self {
            name: snapshot.display_name().map(str::to_owned),
            preview: snapshot.first_message_preview(),
            entries,
        })
    }

    fn newest_ms(&self) -> Option<u64> {
        self.entries.first().map(|entry| entry.created_at_ms)
    }
}

/// A check on a session file's bytes that rules a phrase out before the file is parsed.
///
/// Most visible texts are a single JSON string. Other writers can escape individual
/// characters, and replay-only replies join their text blocks within one JSONL record.
struct RawFilter {
    phrase: regex::bytes::Regex,
    possible_split_or_escape: regex::bytes::Regex,
}

impl RawFilter {
    fn new(query: &str) -> Result<Self> {
        let encoded = serde_json::to_string(query)?;
        let encoded = &encoded[1..encoded.len() - 1];
        let phrase = regex::bytes::RegexBuilder::new(&regex::escape(encoded))
            .case_insensitive(true)
            .build()?;
        let unicode_escape = if query.chars().any(char::is_control) {
            r"\\u"
        } else {
            // Escaped ASCII controls cannot contribute to a phrase without a control.
            r"\\u(?:00[2-9a-fA-F]|0[1-9a-fA-F]|[1-9a-fA-F])"
        };
        let escaped_slash = if query.contains('/') { r"|\\/" } else { "" };
        let possible_split_or_escape = regex::bytes::Regex::new(&format!(
            r#"{unicode_escape}{escaped_slash}|"type"[ \t]*:[ \t]*"text"[^\n]*"type"[ \t]*:[ \t]*"text""#
        ))?;
        Ok(Self {
            phrase,
            possible_split_or_escape,
        })
    }

    fn may_match(&self, bytes: &[u8]) -> bool {
        self.phrase.is_match(bytes) || self.possible_split_or_escape.is_match(bytes)
    }
}

/// Reads a session the cache does not hold as its file is now: the header for its directory, then
/// the bytes against `raw`, and only then the whole session, which the cache keeps.
fn read_session(
    store: &SessionStore,
    session_id: SessionId,
    stamp: FileStamp,
    working_directory: &Path,
    raw: &RawFilter,
    cache: &mut SessionSearchCache,
) -> Option<Arc<IndexedSession>> {
    if store
        .scan_session_metadata(session_id)
        .is_some_and(|metadata| !matches_working_directory(metadata.cwd(), working_directory))
    {
        cache
            .sessions
            .insert(session_id, CachedSession::Elsewhere(stamp));
        return None;
    }
    let bytes = std::fs::read(store.session_path(session_id)).ok()?;
    if !raw.may_match(&bytes) {
        return None;
    }
    drop(bytes);
    let snapshot = store.load_for_scan(session_id).ok()?;
    // The file can be replaced between scanning its header and taking the snapshot.
    if !matches_working_directory(snapshot.cwd(), working_directory) {
        cache
            .sessions
            .insert(session_id, CachedSession::Elsewhere(stamp));
        return None;
    }
    let session = Arc::new(IndexedSession::new(&snapshot).ok()?);
    cache.sessions.insert(
        session_id,
        CachedSession::Indexed(stamp, Arc::clone(&session)),
    );
    Some(session)
}

/// Adds the session's matches to `hits`: its name, then its entries newest first until they are
/// too old to join the results.
fn collect_hits(
    session_id: SessionId,
    session: &IndexedSession,
    matcher: &Regex,
    limit: usize,
    hits: &mut Vec<SessionSearchHit>,
) {
    let hit = |entry: &IndexedEntry, role, snippet| SessionSearchHit {
        session_id,
        entry_id: entry.entry_id,
        session_name: session.name.clone(),
        session_preview: session.preview.clone(),
        created_at_ms: entry.created_at_ms,
        role,
        snippet,
    };
    // A name that holds the phrase finds the session itself, which opens where it left off.
    if let (Some(name), Some(newest)) = (&session.name, session.entries.first())
        && let Some(found) = matcher.find(name)
    {
        insert_hit(
            hits,
            limit,
            hit(
                newest,
                SessionSearchRole::Title,
                snippet(name, found.start()),
            ),
        );
    }
    for entry in &session.entries {
        if hits.len() == limit && entry.created_at_ms < hits[limit - 1].created_at_ms {
            break;
        }
        if let Some(found) = matcher.find(&entry.text) {
            insert_hit(
                hits,
                limit,
                hit(entry, entry.role, snippet(&entry.text, found.start())),
            );
        }
    }
}

/// Puts `hit` in its place among `hits`, newest first, keeping at most `limit` of them.
fn insert_hit(hits: &mut Vec<SessionSearchHit>, limit: usize, hit: SessionSearchHit) {
    let index = hits.partition_point(|kept| hit_order(kept, &hit) == Ordering::Less);
    if index == limit {
        return;
    }
    if hits.len() == limit {
        hits.pop();
    }
    hits.insert(index, hit);
}

/// Newest first; within one moment by session, a session's name before its entries, then by
/// entry.
fn hit_order(left: &SessionSearchHit, right: &SessionSearchHit) -> Ordering {
    right
        .created_at_ms
        .cmp(&left.created_at_ms)
        .then_with(|| {
            left.session_id
                .to_string()
                .cmp(&right.session_id.to_string())
        })
        .then_with(|| {
            (left.role != SessionSearchRole::Title).cmp(&(right.role != SessionSearchRole::Title))
        })
        .then_with(|| left.entry_id.to_string().cmp(&right.entry_id.to_string()))
}

/// Loads the saved session a match came from, refused when it was recorded outside the search
/// directory. A loaded session is not kept in the store's cache of parsed sessions.
pub fn load_session_for_search(
    store: &SessionStore,
    working_directory: &Path,
    session_id: SessionId,
) -> Result<Arc<SessionSnapshot>> {
    let working_directory = resolve_working_directory(working_directory)?;
    let snapshot = store.load_for_scan(session_id)?;
    ensure!(
        matches_working_directory(snapshot.cwd(), &working_directory),
        "session is outside the search working directory"
    );
    Ok(snapshot)
}

/// The branch of `snapshot` that holds `anchor`: the active branch, or the anchor's saved
/// ancestry when the active branch moved away from it since the search.
pub fn search_branch(snapshot: &SessionSnapshot, anchor: EntryId) -> Result<Vec<&SessionEntry>> {
    let branch = snapshot.active_branch()?;
    if branch.iter().any(|entry| entry.id == anchor) {
        return Ok(branch);
    }
    Ok(snapshot.branch_to(anchor)?)
}

/// Read the saved conversation around a match without changing its branch.
/// If the active branch moved, use the saved ancestry of the original match.
pub fn read_session_history_for_search(
    store: &SessionStore,
    working_directory: &Path,
    session_id: SessionId,
    anchor: EntryId,
) -> Result<SessionSearchContext> {
    let snapshot = load_session_for_search(store, working_directory, session_id)?;
    history_search_context(&snapshot, anchor)
}

/// Project an already-authorized snapshot into the read-only search view.
pub fn read_history_search_snapshot(
    snapshot: &SessionSnapshot,
    working_directory: &Path,
    anchor: EntryId,
) -> Result<SessionSearchContext> {
    let working_directory = resolve_working_directory(working_directory)?;
    ensure!(
        matches_working_directory(snapshot.cwd(), &working_directory),
        "session is outside the search working directory"
    );
    history_search_context(snapshot, anchor)
}

fn history_search_context(
    snapshot: &SessionSnapshot,
    anchor: EntryId,
) -> Result<SessionSearchContext> {
    let branch = search_branch(snapshot, anchor)?;
    let mut entries = Vec::new();
    let mut selected = None;
    for entry in branch {
        let Some((role, text)) = visible_text(entry) else {
            continue;
        };
        if text.trim().is_empty() {
            continue;
        }
        if entry.id == anchor {
            selected = Some(entries.len());
        }
        entries.push(SessionSearchEntry {
            entry_id: entry.id,
            role,
            text: text.into_owned(),
            created_at_ms: entry.created_at_ms,
        });
    }
    Ok(SessionSearchContext {
        session_id: snapshot.id,
        session_name: snapshot.display_name().map(str::to_owned),
        session_preview: snapshot.first_message_preview(),
        entries,
        selected: selected.context("the selected entry has no readable text")?,
    })
}

fn resolve_working_directory(working_directory: &Path) -> Result<std::path::PathBuf> {
    dunce::canonicalize(working_directory)
        .with_context(|| format!("resolve search directory {}", working_directory.display()))
}

fn matches_working_directory(cwd: Option<&Path>, working_directory: &Path) -> bool {
    cwd.is_some_and(|path| {
        path.is_absolute()
            && (path == working_directory
                || dunce::canonicalize(path).is_ok_and(|path| path == working_directory))
    })
}

fn visible_text(entry: &SessionEntry) -> Option<(SessionSearchRole, Cow<'_, str>)> {
    let data = &entry.data;
    match entry.kind.as_str() {
        COMPACTION_ENTRY_KIND => {
            let text = data.get("summary")?.as_str()?;
            return Some((SessionSearchRole::Compaction, Cow::Borrowed(text)));
        }
        "message" => {}
        _ => return None,
    }
    if let Some(user) = user_entry_content(data) {
        let text = user.text.filter(|_| !user.rpc_bash)?;
        return Some((SessionSearchRole::User, Cow::Borrowed(text)));
    }
    if data.get("type")?.as_str()? != "assistant" {
        return None;
    }
    let payload = data.get("payload").unwrap_or(data);
    let text = payload
        .get("text")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .map(Cow::Borrowed)
        .or_else(|| {
            let blocks = payload.get("replay")?.get("content")?.as_array()?;
            let text = blocks
                .iter()
                .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect::<String>();
            Some(Cow::Owned(text))
        })?;
    Some((SessionSearchRole::Assistant, text))
}

fn snippet(text: &str, match_start: usize) -> String {
    let start = text[..match_start]
        .char_indices()
        .rev()
        .nth(SNIPPET_CONTEXT_CHARS - 1)
        .map_or(0, |(index, _)| index);
    let tail = &text[start..];
    let end = tail
        .char_indices()
        .nth(SNIPPET_CHARS)
        .map_or(tail.len(), |(index, _)| index);
    let cleaned = tail[..end]
        .chars()
        .filter(|character| !character.is_control() || character.is_whitespace())
        .collect::<String>();
    let mut snippet = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if start > 0 {
        snippet.insert(0, '…');
    }
    if end < tail.len() {
        snippet.push('…');
    }
    snippet
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::storage::transcript::SessionMetadata;
    use serde_json::json;

    #[test]
    fn searches_before_compaction_and_ignores_other_branches_and_raw_payloads() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let snapshot = store
            .create(SessionMetadata::new(json!({"cwd": directory.path()})))
            .unwrap();
        let id = snapshot.id;

        let original = store
            .append(
                id,
                "message",
                json!({"type":"user","payload":"Trouble [β]"}),
            )
            .unwrap();
        store
            .append(
                id,
                "message",
                json!({"type":"user","payload":"Lost branch [β]"}),
            )
            .unwrap();
        store.fork(id, original.id).unwrap();
        let assistant = store
            .append(
                id,
                "message",
                json!({
                    "type":"assistant",
                    "payload":{
                        "replay":{"content":[
                            {"type":"thinking","thinking":"Hidden [β]"},
                            {"type":"text","text":format!("{}Visible [Β]", "前".repeat(100))}
                        ]}
                    }
                }),
            )
            .unwrap();
        store
            .append(
                id,
                "message",
                json!({"type":"user","payload":"Shell [β]","vanoraRpcBash":true}),
            )
            .unwrap();
        let compacted = store
            .append(id, COMPACTION_ENTRY_KIND, json!({"summary":"Summary [β]"}))
            .unwrap();

        let hits = search_session_history(&store, directory.path(), "[β]", 10, None).unwrap();
        assert_eq!(hits.len(), 3);
        assert!(hits.iter().any(|hit| hit.entry_id == original.id));
        assert!(hits.iter().any(|hit| hit.entry_id == compacted.id));
        let hit = hits
            .iter()
            .find(|hit| hit.entry_id == assistant.id)
            .unwrap();
        assert_eq!(hit.role, SessionSearchRole::Assistant);
        assert!(hit.snippet.starts_with('…') && hit.snippet.ends_with("Visible [Β]"));
        // An unnamed session is titled by its first message, which serialized hits leave out.
        assert!(
            hits.iter()
                .all(|hit| hit.session_preview.as_deref() == Some("Trouble [β]"))
        );
        assert!(!serde_json::to_string(hit).unwrap().contains("Preview"));
        assert_eq!(
            search_session_history(&store, directory.path(), "[β]", 1, None).unwrap(),
            hits[..1]
        );
        assert!(
            search_session_history(&store, directory.path(), "[β]", 10, Some(id))
                .unwrap()
                .is_empty()
        );

        let context =
            read_session_history_for_search(&store, directory.path(), id, assistant.id).unwrap();
        assert_eq!(context.entries[context.selected].entry_id, assistant.id);
        assert_eq!(context.session_preview.as_deref(), Some("Trouble [β]"));
        assert!(
            context.entries[context.selected]
                .text
                .ends_with("Visible [Β]")
        );
        store.fork(id, original.id).unwrap();
        let context =
            read_session_history_for_search(&store, directory.path(), id, assistant.id).unwrap();
        assert_eq!(context.entries[context.selected].entry_id, assistant.id);
        assert_eq!(
            store.load_shared(id).unwrap().active_leaf,
            Some(original.id)
        );
    }

    #[test]
    fn a_named_session_is_found_by_its_name_and_opens_where_it_left_off() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let id = store
            .create(SessionMetadata::new(
                json!({"cwd": directory.path(), "name": "Footer gap cleanup"}),
            ))
            .unwrap()
            .id;
        store
            .append(id, "message", json!({"type":"user","payload":"first"}))
            .unwrap();
        let newest = store
            .append(
                id,
                "message",
                json!({"type":"user","payload":"the gap again"}),
            )
            .unwrap();

        let hits = search_session_history(&store, directory.path(), "gap", 10, None).unwrap();
        assert_eq!(
            hits.iter().map(|hit| hit.role).collect::<Vec<_>>(),
            [SessionSearchRole::Title, SessionSearchRole::User],
            "the name comes before the entry it shares a moment with"
        );
        assert_eq!(hits[0].entry_id, newest.id);
        assert_eq!(hits[0].snippet, "Footer gap cleanup");
        assert!(
            serde_json::to_string(&hits[0])
                .unwrap()
                .contains(r#""role":"title""#)
        );
        // An unnamed session's title is its first message, which is searched as that message.
        let hits = search_session_history(&store, directory.path(), "first", 10, None).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].role, SessionSearchRole::User);
    }

    #[test]
    fn the_raw_filter_reads_the_phrase_the_way_json_writes_it() {
        let filter = RawFilter::new(r#"say "hi" \ bye"#).unwrap();
        assert!(filter.may_match(br#"{"payload":"they SAY \"Hi\" \\ bye"}"#));
        assert!(!filter.may_match(br#"{"payload":"say hi bye"}"#));
        // Another writer may escape what is past ASCII.
        let filter = RawFilter::new("café").unwrap();
        assert!(filter.may_match("{\"payload\":\"CAFÉ\"}".as_bytes()));
        let escaped = format!(r#"{{"payload":"caf{}u00e9"}}"#, '\\');
        assert!(filter.may_match(escaped.as_bytes()));
        assert!(!filter.may_match(br#"{"payload":"cafe \u001b[0m"}"#));
    }

    #[test]
    fn a_cold_search_finds_escaped_text_and_phrases_split_between_blocks() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let id = store
            .create(SessionMetadata::new(json!({"cwd": directory.path()})))
            .unwrap()
            .id;
        let entry = store
            .append(
                id,
                "message",
                json!({
                    "type":"assistant", "payload":{"replay":{"content":[
                        {"type":"text", "text":"first half"},
                        {"type":"text", "text":" and second half"}
                    ]}}
                }),
            )
            .unwrap();
        let hits =
            search_session_history(&store, directory.path(), "half and second", 1, None).unwrap();
        assert_eq!(hits[0].entry_id, entry.id);
        assert!(
            RawFilter::new("first")
                .unwrap()
                .may_match(br#"{"payload":"\u0066irst"}"#)
        );
        assert!(
            RawFilter::new("a/b")
                .unwrap()
                .may_match(br#"{"payload":"a\/b"}"#)
        );
    }

    #[test]
    fn search_orders_restored_files_by_their_entries() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let mut sessions = Vec::new();
        for content in ["needle older", "needle newer"] {
            let id = store
                .create(SessionMetadata::new(json!({"cwd": directory.path()})))
                .unwrap()
                .id;
            store
                .append(id, "message", json!({"type":"user","payload":content}))
                .unwrap();
            sessions.push(id);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        std::fs::File::options()
            .write(true)
            .open(store.session_path(sessions[1]))
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
        let hits = search_session_history(&store, directory.path(), "needle", 1, None).unwrap();
        assert_eq!(hits[0].session_id, sessions[1]);
    }

    #[test]
    fn a_kept_cache_reads_only_what_changed() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let metadata = || SessionMetadata::new(json!({"cwd": directory.path()}));
        let first = store.create(metadata()).unwrap().id;
        store
            .append(
                first,
                "message",
                json!({"type":"user","payload":"alpha one"}),
            )
            .unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let other = store
            .create(SessionMetadata::new(json!({"cwd": elsewhere.path()})))
            .unwrap()
            .id;
        store
            .append(
                other,
                "message",
                json!({"type":"user","payload":"alpha two"}),
            )
            .unwrap();

        let mut cache = SessionSearchCache::default();
        let search = |cache: &mut SessionSearchCache, query| {
            search_session_history_cached(&store, directory.path(), query, 10, None, cache).unwrap()
        };
        assert_eq!(search(&mut cache, "alpha").len(), 1);
        assert!(matches!(
            cache.sessions.get(&first),
            Some(CachedSession::Indexed(..))
        ));
        assert!(matches!(
            cache.sessions.get(&other),
            Some(CachedSession::Elsewhere(_))
        ));
        // A session that changed is read again; the cached search finds what a fresh one does.
        store
            .append(
                first,
                "message",
                json!({"type":"user","payload":"alpha three"}),
            )
            .unwrap();
        let cached = search(&mut cache, "alpha");
        assert_eq!(cached.len(), 2);
        assert_eq!(
            cached,
            search_session_history(&store, directory.path(), "alpha", 10, None).unwrap()
        );
        // A deleted session leaves the cache.
        std::fs::remove_file(store.session_path(first)).unwrap();
        assert!(search(&mut cache, "alpha").is_empty());
        assert!(!cache.sessions.contains_key(&first));
    }

    #[test]
    fn full_results_keep_the_newest_matches() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let mut ids = Vec::new();
        for index in 0..4 {
            let id = store
                .create(SessionMetadata::new(json!({"cwd": directory.path()})))
                .unwrap()
                .id;
            store
                .append(
                    id,
                    "message",
                    json!({"type":"user","payload":format!("needle {index}")}),
                )
                .unwrap();
            ids.push(id);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let hits = search_session_history(&store, directory.path(), "needle", 2, None).unwrap();
        assert_eq!(
            hits.iter()
                .map(|hit| hit.snippet.as_str())
                .collect::<Vec<_>>(),
            ["needle 3", "needle 2"]
        );
    }

    /// Times searches over a generated project history of long sessions:
    /// `cargo test -p vanora --lib session_search_bench -- --ignored --nocapture`.
    #[test]
    #[ignore = "timing harness"]
    fn session_search_bench() {
        const COPIES: usize = 300;
        const TURNS: usize = 60;
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let metadata = || SessionMetadata::new(json!({"cwd": directory.path()}));
        // One long session, written through the store, then copied under new IDs: appends sync
        // to disk one by one, which would make a large history slow to build.
        let template = store.create(metadata()).unwrap().id;
        let filler = "the parser walks every function and keeps its state in a table; ";
        for turn in 0..TURNS {
            let message = |kind: &str, payload: Value| json!({"type": kind, "payload": payload});
            store
                .append(
                    template,
                    "message",
                    message("user", json!(format!("turn {turn}: {}", filler.repeat(4)))),
                )
                .unwrap();
            store
                .append(
                    template,
                    "message",
                    message(
                        "assistant",
                        json!({"text": filler.repeat(20), "tool_calls": [{"id": format!("call{turn}"), "name": "read", "input": {}}]}),
                    ),
                )
                .unwrap();
            store
                .append(
                    template,
                    "message",
                    message(
                        "tool_result",
                        json!({"id": format!("call{turn}"), "content": filler.repeat(120)}),
                    ),
                )
                .unwrap();
        }
        let template_text = std::fs::read_to_string(store.session_path(template)).unwrap();
        // Each copy took place an hour before the next, and its file was last written with its
        // last entry, the way a history built up over time looks.
        let stamp = Regex::new(r#""created_at_ms":(\d+)"#).unwrap();
        for copy in 0..COPIES {
            let id = SessionId::new();
            let shift = u64::try_from(COPIES - copy).unwrap() * 3_600_000;
            let mut last = 0;
            let text = stamp.replace_all(&template_text, |captures: &regex::Captures<'_>| {
                let at = captures[1].parse::<u64>().unwrap() - shift;
                last = last.max(at);
                format!(r#""created_at_ms":{at}"#)
            });
            let path = store.session_path(id);
            std::fs::write(&path, text.replace(&template.to_string(), &id.to_string())).unwrap();
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_millis(last))
                .unwrap();
        }
        // The template itself is the newest of them; it stays as a long session like the rest.
        // A few sessions hold a rare word, and one is named after it.
        for index in 0..3 {
            let id = store.create(metadata()).unwrap().id;
            store
                .append(
                    id,
                    "message",
                    json!({"type": "user", "payload": format!("where did zephyrine {index} go?")}),
                )
                .unwrap();
        }
        let bytes = std::fs::read_dir(store.session_path(template).parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().metadata().unwrap().len())
            .sum::<u64>();
        log::warn!(
            "{} sessions, {:.1} MB",
            COPIES + 4,
            bytes as f64 / 1_000_000.0
        );
        // What a search cost before: every session parsed and every visible text matched.
        for query in ["zephyrine", "function", "missing phrase"] {
            let started = std::time::Instant::now();
            let matcher = RegexBuilder::new(&regex::escape(query))
                .case_insensitive(true)
                .build()
                .unwrap();
            let mut found = 0;
            for id in store.list_session_ids().unwrap() {
                let snapshot = store.load_for_scan(id).unwrap();
                for entry in snapshot.active_branch().unwrap() {
                    if visible_text(entry).is_some_and(|(_, text)| matcher.is_match(&text)) {
                        found += 1;
                    }
                }
            }
            log::warn!(
                "{query:>16}: {found:>4} hits in {:?} (parse everything)",
                started.elapsed()
            );
        }
        for query in ["zephyrine", "function", "missing phrase"] {
            let started = std::time::Instant::now();
            let hits = search_session_history(
                &store,
                directory.path(),
                query,
                DEFAULT_SESSION_SEARCH_LIMIT,
                None,
            )
            .unwrap();
            log::warn!(
                "{query:>16}: {:>4} hits in {:?}",
                hits.len(),
                started.elapsed()
            );
        }
        // The interactive page searches again on every pause in typing with one cache.
        let mut cache = SessionSearchCache::default();
        for query in ["t", "the", "the par", "the parser", "zephyrine", "missing"] {
            let started = std::time::Instant::now();
            let hits = search_session_history_cached(
                &store,
                directory.path(),
                query,
                DEFAULT_SESSION_SEARCH_LIMIT,
                None,
                &mut cache,
            )
            .unwrap();
            log::warn!(
                "{query:>16}: {:>4} hits in {:?} (typing, cached)",
                hits.len(),
                started.elapsed()
            );
        }
    }
}
