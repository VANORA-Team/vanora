//! The embedded `lovely-mermaid` renderer, which gives the transcript pi's full mermaid grammar.
//!
//! `assets/lovely-mermaid.js` is `lovely-mermaid` 0.3.3 (Apache-2.0, see
//! `assets/lovely-mermaid.LICENSE`) bundled by esbuild into one IIFE that assigns
//! `globalThis.LovelyMermaid`. It is pure JavaScript with no Node runtime or network use, so each
//! thread keeps one QuickJS engine and reuses it for every fence. Rows are painted at the widths and
//! indentation upstream produced; only the abstract `role` becomes a theme token. A source this
//! renderer refuses (`null`) or an art wider than the available space returns `None` so the caller
//! can fall back.

use std::{
    cell::RefCell,
    sync::atomic::{AtomicUsize, Ordering},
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

/// How many engines this process has built; the tests assert a thread builds at most one.
static ENGINES_BUILT: AtomicUsize = AtomicUsize::new(0);

#[cfg(test)]
pub(super) fn engines_built() -> usize {
    ENGINES_BUILT.load(Ordering::Relaxed)
}

thread_local! {
    /// The thread's engine, built on first use. `RefCell` is why the engine is per thread: a
    /// QuickJS runtime may not be entered from two threads at once.
    static ENGINE: RefCell<Option<Engine>> = const { RefCell::new(None) };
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
        ENGINES_BUILT.fetch_add(1, Ordering::Relaxed);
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
pub(super) fn render(source: &str, width: usize) -> Option<Vec<Line<'static>>> {
    let art = match ENGINE.with(|engine| {
        let mut engine = engine.borrow_mut();
        let engine = match engine.as_mut() {
            Some(engine) => engine,
            None => engine.insert(Engine::new()?),
        };
        engine.render(source)
    }) {
        Some(json) => serde_json::from_str::<Art>(&json).ok(),
        None => None,
    }?;
    if art.width > width {
        return None;
    }
    let mut rows = art.styled.into_iter().map(styled_row).collect::<Vec<_>>();
    if let Some(warning) = warning_row(&art.warnings) {
        rows.push(warning);
    }
    Some(rows)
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

fn styled_row(spans: Vec<ArtSpan>) -> Line<'static> {
    Line::from(
        spans
            .into_iter()
            .filter(|span| !span.text.is_empty())
            .map(|span| Span::styled(span.text, span.role.style()))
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
