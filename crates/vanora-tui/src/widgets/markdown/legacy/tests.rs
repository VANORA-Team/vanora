//! Frozen-oracle and rendering tests for the markdown module.

use super::latex::render_latex;
use super::render::render_inline;
use super::*;

use crate::widgets::text::{to_ansi, wrap_ansi};

fn init_test_theme() {
    crate::widgets::init_test_theme();
}

/// The ANSI the transcript composes for a segment: its rows, then the fence closer it left open.
fn rendered_ansi(text: &str, width: usize) -> String {
    let mut layout = sdk::MarkdownLayout::default();
    let normalized = vanora_tui_sdk::markdown::MarkdownText::new(text);
    let rendered = sdk::MarkdownSource::new(&normalized, false)
        .prepare(&mut layout)
        .render(0, &mut layout, width, false);
    let mut ansi = to_ansi(&rendered.lines);
    if rendered.ends_with_newline {
        ansi.push('\n');
    }
    let mut closer = Vec::new();
    sdk::close_layout(&mut closer, &layout, ansi.ends_with('\n'));
    ansi.push_str(&to_ansi(&closer));
    ansi
}

/// The rows the transcript paints: rendered, serialized, wrapped again, and ingested.
fn shown_rows(text: &str, width: usize) -> Vec<Line<'static>> {
    wrap_ansi(&rendered_ansi(text, width), width)
}

/// A source rendered one cut at a time renders what rendering it whole does, and cuts inside
/// its fence after every line.
#[test]
fn a_source_rendered_cut_by_cut_renders_like_one_render() {
    init_test_theme();
    let text = "See [the docs][docs] and $x$ inline.\n\n$$\na^2 + b^2\n$$\n\n| a | b |\n| --- | --- |\n| 1 | 2 |\n\n```rust\nlet\tx = 1; /* opens\n   closes */ let y = 2;\n\nfn main() {}\n```\n\n- item\n\n[docs]: https://example.com/docs\n";
    let normalized = vanora_tui_sdk::markdown::MarkdownText::new(text);
    let presentation = sdk::MarkdownSource::new(&normalized, false);
    for width in [30_usize, 80] {
        let mut whole_layout = sdk::MarkdownLayout::default();
        let whole =
            presentation
                .prepare(&mut whole_layout)
                .render(0, &mut whole_layout, width, false);

        let mut layout = sdk::MarkdownLayout::default();
        let source = presentation.prepare(&mut layout);
        let mut lines = Vec::new();
        let mut first_line = 0;
        let mut cuts = 0;
        let mut ends_with_newline = false;
        loop {
            let rows = source.render(first_line, &mut layout, width, true);
            // A chunk that renders no rows (here the trailing reference definition) says nothing
            // about the newline; the transcript keeps the previous chunk's state for an empty
            // atom (`push_transcript_atom`), so compose the flag the same way.
            if !rows.lines.is_empty() {
                ends_with_newline = rows.ends_with_newline;
            }
            lines.extend(rows.lines);
            match rows.used_lines {
                Some(used) => {
                    assert!(rows.ends_with_newline, "a cut ends its rows with a newline");
                    first_line += used;
                    cuts += 1;
                }
                None => break,
            }
        }
        assert_eq!(lines, whole.lines, "rows at {width} columns");
        assert_eq!(ends_with_newline, whole.ends_with_newline);
        assert!(
            layout == whole_layout,
            "the layout after the last cut at {width} columns"
        );
        // Five blank lines outside the fence, and every line from its opening to its last code
        // line inside it.
        assert!(cuts >= 10, "{cuts} cuts at {width} columns");
    }
}

fn strip_terminal_sequences(text: &str) -> String {
    let mut stripped = String::new();
    let mut cursor = 0;
    while cursor < text.len() {
        let rest = &text[cursor..];
        if let Some(sequence_len) = terminal_escape_sequence_len(rest) {
            cursor += sequence_len;
            continue;
        }
        let grapheme = rest
            .graphemes(true)
            .next()
            .expect("cursor points to a non-empty text suffix");
        stripped.push_str(grapheme);
        cursor += grapheme.len();
    }
    stripped
}

fn plain_lines(text: &str) -> Vec<String> {
    strip_terminal_sequences(text)
        .lines()
        .map(str::to_owned)
        .collect()
}

fn render_markdown_text(text: &str, width: usize) -> String {
    init_test_theme();
    rendered_ansi(text, width)
}

#[test]
fn markdown_tables_render_pi_boxes_and_wrap_cells() {
    let rendered = render_markdown_text(
        "| Name | Quantity |\n| --- | ---: |\n| apple | 3 |\n| pear | 120 |\n",
        32,
    );
    let lines = plain_lines(&rendered);
    assert!(lines[0].starts_with("┌─"), "{lines:?}");
    assert!(lines[1].starts_with("│ Name"), "{lines:?}");
    assert!(lines.iter().any(|line| line.starts_with("├─")), "{lines:?}");
    assert!(lines.iter().any(|line| line.contains("apple")), "{lines:?}");
    assert!(
        lines.last().is_some_and(|line| line.starts_with("└─")),
        "{lines:?}"
    );
    for line in &lines {
        assert!(
            display_width(line) <= 32,
            "table line {line:?} exceeds width"
        );
    }
}

#[test]
fn markdown_table_vertical_borders_never_inherit_underline_or_strikethrough() {
    init_test_theme();
    let doc = "| [very long header link](https://example.com) | ~~struck header~~ |\n| --- | --- |\n| [a wrapped link label across rows](https://example.com) | ~~a wrapped struck cell across rows~~ |\n";
    let mut layout = sdk::MarkdownLayout::default();
    let rendered = sdk::markdown_lines(doc, &mut layout, 34);
    for row in &rendered.lines {
        let buffer = crate::widgets::equivalence::buffer_from_line(row, 34);
        for column in 0..34u16 {
            let cell = &buffer[(column, 0)];
            if cell.symbol() == "│" {
                assert!(
                    !cell
                        .modifier
                        .intersects(Modifier::UNDERLINED | Modifier::CROSSED_OUT),
                    "vertical border at column {column} inherited modifier {:?} in row {:?}",
                    cell.modifier,
                    crate::line_text(row)
                );
            }
        }
    }
}

#[test]
fn markdown_reference_links_resolve_and_definitions_are_hidden() {
    init_test_theme();
    let mut references = BTreeMap::new();
    references.insert(
        "docs".to_owned(),
        MarkdownReference {
            destination: "https://example.com/docs".to_owned(),
        },
    );
    let context = MarkdownInlineContext {
        references: &references,
        hyperlinks: false,
    };
    let rendered = render_inline("[documentation][docs]", INLINE_TEXT, &context);
    let lines = vec![text::line(rendered.spans)];
    assert_eq!(
        strip_terminal_sequences(&to_ansi(&lines)),
        "documentation (https://example.com/docs)"
    );

    let rendered = render_markdown_text("See [docs][d].\n\n[d]: https://example.com\n", 80);
    assert!(!rendered.contains("[d]:"));
    assert!(strip_terminal_sequences(&rendered).contains("docs"));
}

#[test]
fn markdown_bare_urls_autolink_and_hide_comments() {
    init_test_theme();
    let empty = BTreeMap::new();
    let context = MarkdownInlineContext {
        references: &empty,
        hyperlinks: false,
    };
    let rendered = render_inline(
        "see https://example.com. <!-- hidden -->",
        INLINE_TEXT,
        &context,
    );
    let lines = vec![text::line(rendered.spans)];
    let plain = strip_terminal_sequences(&to_ansi(&lines));
    assert_eq!(plain, "see https://example.com.");
    assert!(!plain.contains("hidden"));

    let rendered = render_inline(
        "https://example.com",
        INLINE_TEXT,
        &MarkdownInlineContext {
            references: &empty,
            hyperlinks: true,
        },
    );
    let lines = vec![text::line(rendered.spans)];
    let hyperlinked = to_ansi(&lines);
    assert!(hyperlinked.contains("\x1b]8;;https://example.com\x1b\\"));
}

/// pi 1.5.2 `Markdown` rows, captured with an unstyled theme at 40 and 80 columns.
const PI_MARKDOWN: [(&str, &[&str], &[&str]); 17] = [
    // inline symbols
    (
        "Inline $\\alpha + \\beta = \\gamma$ math.\n",
        &["Inline \u{3b1} + \u{3b2} = \u{3b3} math."],
        &["Inline \u{3b1} + \u{3b2} = \u{3b3} math."],
    ),
    // inline scripts
    (
        "Sum $\\sum_{i=1}^{n} i^2$ and $a_b^2$ and $\\frac{a}{b}$ and $\\sqrt{x+1}$.\n",
        &[
            "Sum \u{2211}\u{1d62}\u{208c}\u{2081}\u{207f} i\u{b2} and a_b\u{b2} and a/b and",
            "\u{221a}(x+1).",
        ],
        &[
            "Sum \u{2211}\u{1d62}\u{208c}\u{2081}\u{207f} i\u{b2} and a_b\u{b2} and a/b and \u{221a}(x+1).",
        ],
    ),
    // inline integral
    (
        "See $\\int_0^1 x^2\\,dx$ here.\n",
        &["See \u{222b}\u{2080}\u{b9} x\u{b2} dx here."],
        &["See \u{222b}\u{2080}\u{b9} x\u{b2} dx here."],
    ),
    // nested scripts
    (
        "Nested $x^{a_b}$ and $a_b^2$.\n",
        &["Nested x^(a_b) and a_b\u{b2}."],
        &["Nested x^(a_b) and a_b\u{b2}."],
    ),
    // dollar guards
    (
        "Keep $HOME and $A_1 plus $5 and $10 and `$code$`.\n",
        &["Keep $HOME and $A_1 plus $5 and $10 and", "$code$."],
        &["Keep $HOME and $A_1 plus $5 and $10 and $code$."],
    ),
    // unsupported inline
    (
        "Value $\\unknowncmd{x}$ here.\n",
        &["Value $\\unknowncmd{x}$ here."],
        &["Value $\\unknowncmd{x}$ here."],
    ),
    // inline matrix
    (
        "Inline $\\begin{pmatrix} a & b \\\\ c & d \\end{pmatrix}$ text.\n",
        &[
            "Inline \u{239b} a \u{2502} b \u{239e}",
            "\u{239d} c \u{2502} d \u{23a0} text.",
        ],
        &[
            "Inline \u{239b} a \u{2502} b \u{239e}",
            "\u{239d} c \u{2502} d \u{23a0} text.",
        ],
    ),
    // display fraction
    (
        "$$\n\\frac{a}{b}\n$$\n",
        &["a", "\u{2500}", "b"],
        &["a", "\u{2500}", "b"],
    ),
    // display sum
    (
        "$$\n\\sum_{i=1}^{n} i^2\n$$\n",
        &[" n", " \u{2211}  i\u{b2}", "i=1"],
        &[" n", " \u{2211}  i\u{b2}", "i=1"],
    ),
    // display limits
    (
        "$$\n\\lim_{x \\to 0} f(x)\n$$\n",
        &["lim f(x)", "x\u{2192}0"],
        &["lim f(x)", "x\u{2192}0"],
    ),
    // display matrix
    (
        "$$\n\\begin{pmatrix} a & b \\\\ c & d \\end{pmatrix}\n$$\n",
        &[
            "\u{239b} a \u{2502} b \u{239e}",
            "\u{239d} c \u{2502} d \u{23a0}",
        ],
        &[
            "\u{239b} a \u{2502} b \u{239e}",
            "\u{239d} c \u{2502} d \u{23a0}",
        ],
    ),
    // display then text
    (
        "$$\n\\frac{a}{b}\n$$\nAfter the formula.\n",
        &["a", "\u{2500}", "b", "", "After the formula."],
        &["a", "\u{2500}", "b", "", "After the formula."],
    ),
    // bracket display
    ("\\[\n\\sqrt{x}\n\\]\n", &["\u{221a}x"], &["\u{221a}x"]),
    // indented display
    (
        "  $$\n\\frac{a}{b}\n$$\n",
        &["a", "\u{2500}", "b"],
        &["a", "\u{2500}", "b"],
    ),
    // unsupported display
    (
        "$$\n\\unknowncmd{x}\n$$\n",
        &["$$", "\\unknowncmd{x}", "$$"],
        &["$$", "\\unknowncmd{x}", "$$"],
    ),
    // two displays
    ("$$\na\n$$\n\n$$\nb\n$$\n", &["a", "", "b"], &["a", "", "b"]),
    // wide display
    (
        "$$\n\\frac{a_{1} + a_{2} + a_{3} + a_{4} + a_{5} + a_{6} + a_{7} + a_{8} + a_{9} + a_{10} + a_{11} + a_{12}}{b}\n$$\n",
        &[
            "$$",
            "\\frac{a_{1} + a_{2} + a_{3} + a_{4} +",
            "a_{5} + a_{6} + a_{7} + a_{8} + a_{9} +",
            "a_{10} + a_{11} + a_{12}}{b}",
            "$$",
        ],
        &[
            "a\u{2081} + a\u{2082} + a\u{2083} + a\u{2084} + a\u{2085} + a\u{2086} + a\u{2087} + a\u{2088} + a\u{2089} + a\u{2081}\u{2080} + a\u{2081}\u{2081} + a\u{2081}\u{2082}",
            "\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}",
            "                             b",
        ],
    ),
];

#[test]
fn latex_renderer_falls_back_quickly_instead_of_recursing_without_bound() {
    // Group nesting, command arguments, and nested environments each recurse
    // while rendering untrusted model output. A formula nested far deeper
    // than any real expression must fall back to its source instead of
    // exhausting the thread's stack or burning CPU on discarded work.
    let braces = format!("{}x{}", "{".repeat(10_000), "}".repeat(10_000));
    assert_eq!(render_latex(&braces, false), None);
    let negations = "\\not".repeat(10_000);
    assert_eq!(render_latex(&negations, false), None);
    let environments = format!(
        "{}1 & 2\\\\ 3 & 4{}",
        "\\begin{cases}".repeat(10_000),
        "\\end{cases}"
    );
    assert_eq!(render_latex(&environments, true), None);
    // The characters the renderer marks its layout with name no layout when the source holds them.
    // Here they would name the fraction they stand in.
    assert_eq!(
        render_latex("\\frac{\u{f0000}0\u{f0001}}{2}", true).as_deref(),
        Some("0\n─\n2")
    );
    // Nesting within the supported bound keeps rendering.
    assert!(render_latex("\\frac{\\frac{1}{2}}{\\sqrt{x^2}}", true).is_some());
}

#[test]
fn latex_operators_lay_out_the_scripts_inside_their_limits() {
    // A script without a Unicode form is a layout of its own inside the limit.
    for (source, expected) in [
        ("\\sum_{i \\in I^*} x_i", " ∑   xᵢ\n   *\ni∈I"),
        ("\\max_{x \\in X_N}", "max\nx∈X\n   N"),
        ("\\int_{\\mathbb{R}^N} f", "∫  f\n N\nℝ"),
    ] {
        assert_eq!(
            render_latex(source, true).as_deref(),
            Some(expected),
            "{source}"
        );
    }
}

/// The rows the transcript paints for a segment, as plain text.
fn painted_lines(text: &str, width: usize) -> Vec<String> {
    let rows = shown_rows(text, width);
    strip_terminal_sequences(&to_ansi(&rows))
        .lines()
        .map(|line| line.trim_end().to_owned())
        .collect()
}

#[test]
fn markdown_latex_paints_the_rows_pi_paints() {
    init_test_theme();
    for (document, narrow, wide) in PI_MARKDOWN {
        for (width, expected) in [(40, narrow), (80, wide)] {
            assert_eq!(
                painted_lines(document, width),
                expected,
                "document {document:?} at {width} columns"
            );
        }
    }
}

#[test]
fn markdown_mermaid_td_renders_vertical_boxes() {
    init_test_theme();
    let lines = painted_lines("```mermaid\ngraph TD\n  A[Start] --> B{Ready?}\n```\n", 40);
    assert_eq!(
        lines,
        [
            "   ┌───────┐",
            "   │ Start │",
            "   └───┬───┘",
            "       │",
            "       ▼",
            "  ╔════════╗",
            "  ║ Ready? ║",
            "  ╚════════╝",
        ]
    );
}

#[test]
fn markdown_mermaid_lr_falls_back_to_vertical_when_too_wide() {
    init_test_theme();
    let lines = painted_lines("```mermaid\nflowchart LR\nA[Start] --> B[End]\n```\n", 12);
    assert_eq!(
        lines,
        [
            "  ┌───────┐",
            "  │ Start │",
            "  └───────┘",
            "      │",
            "      ▼",
            "  ┌─────┐",
            "  │ End │",
            "  └─────┘",
        ]
    );
}

#[test]
fn markdown_unsupported_mermaid_keeps_the_code_block() {
    init_test_theme();
    // `journey` is outside both lovely-mermaid's grammars and the Rust fallback's subset. The
    // branching chart is wider than the row, and the fallback could only draw it as one chain.
    for (source, width) in [
        ("journey\n  title My day\n  Make tea: 5", 80),
        (
            "graph TD\nA[Route] --> B[One]\nA --> C[Two]\nA --> D[Something else]",
            30,
        ),
    ] {
        let mut expected = vec!["╭─ mermaid".to_owned()];
        expected.extend(source.lines().map(|line| format!("│ {line}")));
        expected.push("╰─".to_owned());
        assert_eq!(
            painted_lines(&format!("```mermaid\n{source}\n```\n"), width),
            expected
        );
    }
}

/// The rows the embedded renderer paints for a fence, without the transcript's two-space indent.
#[test]
fn markdown_images_render_as_plain_text_without_network_access() {
    let rendered = render_markdown_text(
        "before ![alt text](https://example.com/image.png) after\n",
        18,
    );
    let plain = plain_lines(&rendered).join("");
    assert!(
        plain.contains("![alt text](https://example.com/image.png)"),
        "{plain}"
    );
    assert!(
        !plain.contains("\x1b]8;;"),
        "image syntax must not become a hyperlink"
    );
}

#[test]
fn unclosed_dollar_before_number_does_not_swallow_markdown_formatting() {
    init_test_theme();
    let rendered = render_markdown_text("+$50 and **bold** (20% off)\n", 80);
    let plain = plain_lines(&rendered).join("");
    assert!(plain.contains("+$50 and bold (20% off)"), "{plain}");
    assert!(
        !plain.contains("**bold**"),
        "bold delimiter should be parsed rather than swallowed by pending math: {plain}"
    );
}

#[test]
fn huge_bare_url_renders_quickly_without_osc8_hyperlinks() {
    init_test_theme();
    let url = format!("https://example.com/{})", "a".repeat(256 * 1024));
    let rendered = render_markdown_text(&url, 80);
    assert!(
        !rendered.contains("\x1b]8;;"),
        "oversized bare URL must not emit OSC 8 hyperlink sequences"
    );
}

#[test]
fn wrapped_markdown_hyperlinks_stay_self_contained_for_text_wrap_and_paint() {
    init_test_theme();
    let references = BTreeMap::new();
    let rendered = render_inline(
        "see [docs](https://example.com/a/very/long/path/that/exceeds/twenty/columns) ok",
        INLINE_TEXT,
        &MarkdownInlineContext {
            references: &references,
            hyperlinks: true,
        },
    );
    // Paragraph rows bypass wrap_styled and go straight to text::wrap_lines.
    let direct_line = text::line(rendered.spans.clone());
    let direct_wrapped = text::wrap_lines(std::slice::from_ref(&direct_line), 20);
    assert_eq!(
        direct_wrapped.len(),
        1,
        "paragraph link span must not wrap on hidden OSC 8 bytes: {direct_wrapped:?}"
    );
    assert_eq!(crate::line_text(&direct_wrapped[0]), "see docs ok");

    let rows = wrap_styled(rendered.spans, 20)
        .into_iter()
        .map(|row| text::line(row.spans))
        .collect::<Vec<_>>();
    assert_eq!(rows.len(), 1, "visible text 'see docs ok' fits in 20 cols");

    // Downstream text wrapping must measure visible label width, not OSC 8 URL bytes.
    let rewrapped = text::wrap_lines(&rows, 20);
    assert_eq!(
        rewrapped.len(),
        1,
        "link span must not wrap on hidden OSC 8 bytes: {rewrapped:?}"
    );
    assert_eq!(crate::line_text(&rewrapped[0]), "see docs ok");
    let mut buffer = ratatui::buffer::Buffer::empty(ratatui::layout::Rect::new(0, 0, 20, 1));
    crate::paint::paint_text_line(&mut buffer, 0, &rewrapped[0]);
    assert_eq!(
        buffer[(4, 0)].symbol(),
        "\x1b]8;;https://example.com/a/very/long/path/that/exceeds/twenty/columns\x1b\\docs\x1b]8;;\x1b\\".to_owned(),
        "painted buffer must preserve OSC 8 hyperlink cell"
    );
}

#[test]
fn migrated_markdown_matches_the_existing_rows() {
    init_test_theme();
    let documents = PI_MARKDOWN.iter().map(|(source,_,_)| *source).chain([
        "# Title\nParagraph **bold** *emphasis* [docs](https://example.com)\n\n### Level three\n- first\n  + nested item with enough content to wrap\n> quoted text and [link](https://example.com/quote)\n\n| Name | Quantity |\n| --- | ---: |\n| a long name | 21 |\n\n```rust\nlet\tx = 1; /* start\ncontinues */ let y = 2;\n```\n",
        "See [the docs][docs]\n\n[docs]: https://example.com/docs\n\n![image](https://example.com/a.png)\n\n```rust\nfn main() {}\n``",
        "```mermaid\ngraph TD\n A[Start] --> B{Ready?}\n```\n",
    ]);
    for doc in documents {
        let normalized = vanora_tui_sdk::markdown::MarkdownText::new(doc);
        let presentation = sdk::MarkdownSource::new(&normalized, false);
        for width in [30_usize, 80] {
            let old = markdown_lines(doc, &mut MarkdownLayout::default(), width);
            let mut layout = sdk::MarkdownLayout::default();
            let mapped = presentation
                .prepare(&mut layout)
                .render(0, &mut layout, width, false);
            let painted = sdk::markdown_lines(doc, &mut sdk::MarkdownLayout::default(), width);
            assert_eq!(
                mapped.ends_with_newline, old.ends_with_newline,
                "newline {doc:?}"
            );
            assert_eq!(
                painted.ends_with_newline, mapped.ends_with_newline,
                "newline {doc:?}"
            );
            // Compare the actual display cells, including color, links, and line breaks.
            let paint = |rows: &[Line<'static>]| -> Vec<_> {
                text::wrap_lines(rows, width)
                    .iter()
                    .map(|row| crate::widgets::equivalence::buffer_from_line(row, width as u16))
                    .collect()
            };
            let new = paint(&mapped.lines);
            let old = paint(&old.lines);
            assert_eq!(
                paint(&painted.lines),
                new,
                "paint-only rows of {doc:?} at {width}"
            );
            assert_eq!(new.len(), old.len(), "row count of {doc:?} at {width}");
            for (row, (actual, expected)) in new.iter().zip(&old).enumerate() {
                assert_eq!(actual, expected, "row {row} of {doc:?} at {width}");
            }
        }
    }
}
