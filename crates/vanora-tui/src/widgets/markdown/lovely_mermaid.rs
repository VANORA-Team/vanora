//! The embedded `lovely-mermaid` renderer, which gives the transcript pi's full mermaid grammar.
//!
//! `assets/lovely-mermaid.js` is `lovely-mermaid` 0.3.3 (Apache-2.0, see
//! `assets/lovely-mermaid.LICENSE`) bundled by esbuild into one IIFE that assigns
//! `globalThis.LovelyMermaid`. It is pure JavaScript with no Node runtime or network use, so one
//! QuickJS engine, owned by a thread of its own, renders every fence. Rows are painted at the widths
//! and indentation upstream produced; only the abstract `role` becomes a theme token. A source this
//! renderer refuses (`null`) or an art wider than the available space returns `None` so the caller
//! can fall back.
//!
//! Evaluating the bundle takes a noticeable moment, and the transcript lays a diagram out again on
//! every full layout and on every frame its block is still streaming. The engine thread starts, and
//! evaluates the bundle, as soon as [`warm`] or the first fence asks for it, so the UI thread does
//! not pay for it; and every art is kept by its source, which is all it depends on, so a diagram
//! runs through QuickJS once. Only the check that the art fits is made per width.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock, PoisonError, mpsc},
    thread,
};

use ratatui::{
    style::Style,
    text::{Line, Span},
};
use rquickjs::{Context, Function, Runtime};
use serde::Deserialize;
use unicode_segmentation::UnicodeSegmentation;

use crate::theme;

/// The vendored bundle; see the module docs for its provenance.
const BUNDLE: &str = include_str!("../../../assets/lovely-mermaid.js");

/// QuickJS has no `Intl`, but the bundle measures labels in grapheme clusters. The host supplies
/// the clusters from `unicode-segmentation` (the crate already measures the transcript with it) and
/// this shim hand-shapes them into the one `Intl.Segmenter` call upstream makes.
const GRAPHEME_POLYFILL: &str = r#"
if (typeof Intl === "undefined") globalThis.Intl = {};
if (typeof Intl.Segmenter !== "function") {
    Intl.Segmenter = class Segmenter {
        constructor() {}
        segment(input) {
            let index = 0;
            return __vanoraGraphemes(String(input)).map((segment) => {
                const entry = { segment, index, input };
                index += segment.length;
                return entry;
            });
        }
    };
}
"#;

/// Installs the JSON-returning entry point the host calls once per fence.
const ENTRY_POINT: &str = r#"
globalThis.__vanoraRenderMermaid = (source) => {
    const art = LovelyMermaid.render(source);
    return art == null ? null : JSON.stringify(art);
};
"#;

/// The most arts kept at once; a session showing more diagrams than this starts the cache over.
const MAX_CACHED_ARTS: usize = 256;

/// Every art rendered so far, by the diagram source it came from; `None` when upstream declined
/// the source, which it does every time for the same source.
static ARTS: OnceLock<Mutex<HashMap<String, Option<Arc<Art>>>>> = OnceLock::new();

/// The requests the engine thread serves; `None` when the thread could not be started.
static ENGINE: OnceLock<Option<mpsc::Sender<RenderRequest>>> = OnceLock::new();

/// QuickJS checks its own stack against a 1 MiB limit, so its thread gets room beyond that for
/// the Rust frames around it.
const ENGINE_STACK_BYTES: usize = 4 * 1024 * 1024;

/// One diagram for the engine thread, and where its JSON art goes back to.
struct RenderRequest {
    source: String,
    reply: mpsc::Sender<Option<String>>,
}

/// Starts the engine thread, which evaluates the bundle right away, so the first diagram does
/// not wait for it on the UI thread.
pub(super) fn warm() {
    let _ = engine();
}

/// The engine thread's request channel, starting the thread on first use.
///
/// A QuickJS runtime may not be entered from two threads at once, so the one engine lives on a
/// thread of its own and every caller hands it the source and waits for the answer.
fn engine() -> Option<&'static mpsc::Sender<RenderRequest>> {
    ENGINE
        .get_or_init(|| {
            let (requests, received) = mpsc::channel::<RenderRequest>();
            thread::Builder::new()
                .name("vanora-mermaid".to_owned())
                .stack_size(ENGINE_STACK_BYTES)
                .spawn(move || {
                    let engine = Engine::new();
                    for request in received {
                        let art = engine
                            .as_ref()
                            .and_then(|engine| engine.render(&request.source));
                        let _ = request.reply.send(art);
                    }
                })
                .ok()?;
            Some(requests)
        })
        .as_ref()
}

struct Engine {
    /// Dropped before `_runtime`, which owns the context it belongs to.
    context: Context,
    _runtime: Runtime,
}

impl Engine {
    fn new() -> Option<Self> {
        let runtime = Runtime::new().ok()?;
        runtime.set_memory_limit(64 * 1024 * 1024);
        runtime.set_max_stack_size(1024 * 1024);
        let context = Context::full(&runtime).ok()?;
        context.with(|ctx| {
            let graphemes = Function::new(ctx.clone(), |text: String| -> Vec<String> {
                UnicodeSegmentation::graphemes(text.as_str(), true)
                    .map(str::to_owned)
                    .collect()
            })
            .ok()?;
            ctx.globals().set("__vanoraGraphemes", graphemes).ok()?;
            ctx.eval::<(), _>(GRAPHEME_POLYFILL).ok()?;
            ctx.eval::<(), _>(BUNDLE).ok()?;
            ctx.eval::<(), _>(ENTRY_POINT).ok()
        })?;
        Some(Self {
            context,
            _runtime: runtime,
        })
    }

    /// Returns the art as JSON, or `None` when the bundle declined or threw.
    fn render(&self, source: &str) -> Option<String> {
        self.context.with(|ctx| {
            let render: Function = ctx.globals().get("__vanoraRenderMermaid").ok()?;
            render.call::<_, Option<String>>((source,)).ok().flatten()
        })
    }
}

/// Renders `source` to rows, or `None` when upstream has no art or the art is wider than `width`.
///
/// The rows are painted from the kept art on every call, so they always carry the active theme.
pub(super) fn render(source: &str, width: usize) -> Option<Vec<Line<'static>>> {
    let art = cached_art(source)?;
    if art.width > width {
        return None;
    }
    let mut rows = art
        .styled
        .iter()
        .map(Vec::as_slice)
        .map(styled_row)
        .collect::<Vec<_>>();
    if let Some(warning) = warning_row(&art.warnings) {
        rows.push(warning);
    }
    Some(rows)
}

/// The art of `source`, rendered by the engine thread the first time the source is seen.
fn cached_art(source: &str) -> Option<Arc<Art>> {
    let arts = ARTS.get_or_init(Mutex::default);
    if let Some(art) = arts
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(source)
    {
        return art.clone();
    }
    // The lock is not held while the engine works, so another thread's lookup does not wait on a
    // render it does not need.
    let art = render_art(source).map(Arc::new);
    let mut arts = arts.lock().unwrap_or_else(PoisonError::into_inner);
    if arts.len() >= MAX_CACHED_ARTS {
        arts.clear();
    }
    arts.insert(source.to_owned(), art.clone());
    art
}

/// Asks the engine thread for the art of `source`.
fn render_art(source: &str) -> Option<Art> {
    let (reply, answer) = mpsc::channel();
    engine()?
        .send(RenderRequest {
            source: source.to_owned(),
            reply,
        })
        .ok()?;
    let json = answer.recv().ok().flatten()?;
    serde_json::from_str::<Art>(&json).ok()
}

/// The art upstream serializes. `plain` and `classDefs` are not consumed: `styled` carries the
/// same rows with their roles, and class definitions are not themed yet.
#[derive(Deserialize)]
struct Art {
    styled: Vec<Vec<ArtSpan>>,
    width: usize,
    #[serde(default)]
    warnings: Vec<String>,
}

#[derive(Deserialize)]
struct ArtSpan {
    text: String,
    role: Role,
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "camelCase")]
enum Role {
    Border,
    Text,
    Edge,
    EdgeLabel,
    Title,
    None,
    /// A role this build does not know yet; paint it like `none`.
    #[serde(other)]
    Other,
}

impl Role {
    fn style(self) -> Style {
        match self {
            Self::Border => theme::fg("borderMuted"),
            Self::Text => theme::fg("text"),
            Self::Edge => theme::fg("dim"),
            Self::EdgeLabel => theme::fg("muted"),
            Self::Title => theme::fg("accent"),
            Self::None | Self::Other => Style::default(),
        }
    }
}

fn styled_row(spans: &[ArtSpan]) -> Line<'static> {
    Line::from(
        spans
            .iter()
            .filter(|span| !span.text.is_empty())
            .map(|span| Span::styled(span.text.clone(), span.role.style()))
            .collect::<Vec<_>>(),
    )
}

/// pi's advisory line after a diagram whose statements were partly dropped.
fn warning_row(warnings: &[String]) -> Option<Line<'static>> {
    let first = warnings.first()?;
    let suffix = if warnings.len() > 1 {
        format!(" (+{} more)", warnings.len() - 1)
    } else {
        String::new()
    };
    Some(Line::from(Span::styled(
        format!("Mermaid diagram not rendered: {first}{suffix}"),
        theme::fg("dim"),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sequence_diagram_uses_lovely() {
        let art = render("sequenceDiagram\n  A->>B: hi", 80).expect("sequence diagram renders");
        assert!(art.len() > 1, "{art:?}");
        let text = art
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect()
            })
            .collect::<Vec<String>>()
            .join("\n");
        assert!(text.contains('┌') && text.contains('▶'), "{text}");
    }
}
