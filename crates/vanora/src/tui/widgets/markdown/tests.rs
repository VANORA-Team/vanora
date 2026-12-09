//! Frozen-oracle and rendering tests for the markdown module.

use super::latex::render_latex;
use super::render::render_inline;
use super::*;

use crate::tui::widgets::{
    equivalence::{assert_same_lines, assert_same_rows},
    markdown_legacy,
    text::{from_ansi, to_ansi, wrap_ansi},
};

fn init_test_theme() {
    crate::tui::widgets::init_test_theme();
}

/// The rows the frozen ANSI renderer produced, wrapped the way the transcript wraps them.
fn legacy_rows(text: &str, width: usize) -> Vec<String> {
    crate::tui::wrap_text(&markdown_legacy::render_markdown(text, width), width)
}

/// The ANSI the transcript composes for a segment: its rows, then the fence closer it left open.
fn rendered_ansi(text: &str, width: usize) -> String {
    let mut layout = MarkdownLayout::default();
    let rendered = markdown_lines(text, &mut layout, width);
    let mut ansi = to_ansi(&rendered.lines);
    if rendered.ends_with_newline {
        ansi.push('\n');
    }
    let mut closer = Vec::new();
    close_layout(&mut closer, &layout, ansi.ends_with('\n'));
    ansi.push_str(&to_ansi(&closer));
    ansi
}

/// The rows the transcript paints: rendered, serialized, wrapped again, and ingested.
fn shown_rows(text: &str, width: usize) -> Vec<Line<'static>> {
    wrap_ansi(&rendered_ansi(text, width), width)
}

/// Asserts the new rows paint the cells the frozen ANSI renderer's rows painted.
///
/// Both sides are ingested first: the transcript paints what it parsed back out of the wrapped
/// rows, so that is the form whose cells the screen shows.
#[track_caller]
fn assert_same_cells(label: &str, text: &str, width: usize) {
    init_test_theme();
    let row_width = u16::try_from(width).expect("test widths fit a screen row");
    let legacy = from_ansi(&legacy_rows(text, width).join("\n"));
    assert_same_lines(label, &shown_rows(text, width), &legacy, row_width);
}

/// Every oracle document, checked at the widths the transcript renders at.
const ORACLE_WIDTHS: [usize; 3] = [40, 80, 120];

fn assert_oracle(label: &str, text: &str) {
    for width in ORACLE_WIDTHS {
        assert_same_cells(&format!("{label} at {width} columns"), text, width);
    }
}

#[test]
fn headings_render_the_same_cells_as_the_frozen_renderer() {
    assert_oracle(
        "headings",
        "# Top\n\n## Section\n\n### Subsection\n\n#### Detail\n\n##### Deeper\n\n###### Deepest\n\nText after the headings.\n",
    );
}

#[test]
fn lists_render_the_same_cells_as_the_frozen_renderer() {
    assert_oracle(
        "plain and nested lists",
        "- first item\n- second item with enough words to wrap when the terminal is narrow\n  - nested item\n  - another nested item\n- third item\n\n- [x] finished task\n- [ ] pending task\n",
    );
}

#[test]
fn ordered_lists_render_the_same_cells_as_the_frozen_renderer() {
    assert_oracle(
        "ordered lists",
        "1. first\n2. second\n3. third with a longer body that has to wrap at the narrow width\n\n1. parent\n    1. child one\n    2. child two\n",
    );
}

#[test]
fn quoted_blocks_render_the_same_cells_as_the_frozen_renderer() {
    assert_oracle(
        "quoted blocks",
        "> a quoted line that runs long enough to wrap at the narrow width\n> > nested quote\n>\n> - quoted list item\n> ## quoted heading\n",
    );
}

#[test]
fn fenced_code_renders_the_same_cells_as_the_frozen_renderer() {
    assert_oracle(
        "fenced rust",
        "```rust\nfn main() {\n    // comment\n    let value = 42;\n    println!(\"{value}\");\n}\n```\n",
    );
    assert_oracle(
        "fenced python",
        "```python\ndef total(items):\n    # sum them\n    return sum(items)\n```\n",
    );
    assert_oracle(
        "fenced bash",
        "```bash\n#!/bin/bash\nset -e\necho \"hello world\"\n```\n",
    );
    assert_oracle(
        "fenced json",
        "```json\n{\"key\": true, \"value\": null}\n```\n",
    );
    assert_oracle(
        "fenced go",
        "```go\nfunc main() {\n\tfmt.Println(\"hi\")\n}\n```\n",
    );
    assert_oracle("unlabelled fence", "```\nplain text in a fence\n```\n");
    assert_oracle("unknown language", "```brainfuck\n+++[->++<]\n```\n");
}

#[test]
fn inline_code_renders_the_same_cells_as_the_frozen_renderer() {
    assert_oracle(
        "inline code",
        "run `cargo test -p vanora` and ``a ` b`` and `x` before the line ends\n",
    );
}

#[test]
fn emphasis_renders_the_same_cells_as_the_frozen_renderer() {
    assert_oracle(
        "emphasis",
        "**bold** *italic* ~~struck~~ __bold__ _italic_ **mixed *nested* text** and plain\n",
    );
}

#[test]
fn links_render_the_same_cells_as_the_frozen_renderer() {
    assert_oracle(
        "links",
        "See [the docs](https://example.com/docs) and [ref][docs] and <https://example.com> and https://example.com/bare.\n\n[docs]: https://example.com/reference\n",
    );
    assert_oracle(
        "label only link",
        "[https://example.com/label](https://example.com/label) and [other](https://example.com/other)\n",
    );
    assert_oracle(
        "link label that wraps",
        "Read [the transcript rendering guide for wrapping widths](https://example.com/guide) and then continue.\n",
    );
}

#[test]
fn hyperlinks_keep_the_same_cells_as_the_frozen_renderer() {
    init_test_theme();
    let references = BTreeMap::new();
    let context = MarkdownInlineContext {
        references: &references,
        hyperlinks: true,
    };
    for text in [
        "see [the docs](https://example.com/docs) here",
        "<https://example.com>",
        "a <me@example.com> b",
        "https://example.com/bare",
        "[docs][d]",
    ] {
        let ours = render_inline(text, INLINE_TEXT, &context);
        let line = text::line(ours.spans);
        let legacy = markdown_legacy::render_inline_text(text, true);
        let width = 60;
        assert_same_rows(
            &format!("hyperlink {text:?}"),
            std::slice::from_ref(&line),
            &crate::tui::wrap_text(&legacy, width),
            u16::try_from(width).expect("width fits"),
        );
    }
}

#[test]
fn escapes_render_the_same_cells_as_the_frozen_renderer() {
    assert_oracle(
        "escapes",
        "\\*not italic\\* and \\`not code\\` and a\\\\b and \\#not a heading\n",
    );
}

#[test]
fn hard_wrapped_paragraphs_render_the_same_cells_as_the_frozen_renderer() {
    assert_oracle(
        "paragraph",
        "The agent keeps working on the transcript render path and reports progress on wrapping, spacing, and the fence borders it draws around code.\n\nA second paragraph with a supercalifragilisticexpialidocious-and-even-longer-word-that-must-break inside it.\n",
    );
}

#[test]
fn cjk_text_renders_the_same_cells_as_the_frozen_renderer() {
    assert_oracle(
        "cjk",
        "日本語の文章です。これはラップの確認のための長い行です。\n\nmixed 日本語 and latin text that has to wrap at the narrow width\n",
    );
}

#[test]
fn unterminated_fences_render_the_same_cells_as_the_frozen_renderer() {
    assert_oracle(
        "unterminated fence",
        "```rust\nfn main() {\n    let value = 1;\n",
    );
}

#[test]
fn partial_closing_fences_render_the_same_cells_as_the_frozen_renderer() {
    assert_oracle("partial closing fence", "```rust\nfn main() {}\n``");
    assert_oracle(
        "partial closing fence then text",
        "```rust\nfn main() {}\n``",
    );
}

#[test]
fn empty_documents_render_the_same_cells_as_the_frozen_renderer() {
    assert_oracle("empty document", "");
    assert_oracle("one newline", "\n");
    assert_oracle("blank lines", "\n\n\n");
    assert_oracle("whitespace only", "   \n");
}

#[test]
fn tables_render_the_same_cells_as_the_frozen_renderer() {
    assert_oracle(
        "table",
        "| Name | Quantity |\n| --- | ---: |\n| apple | 3 |\n| pear | 120 |\n",
    );
    assert_oracle(
        "table with inline markup",
        "| Key | Value |\n| --- | --- |\n| `code` | **bold** |\n| [link](https://example.com) | plain text that is long enough to wrap |\n",
    );
}

#[test]
fn html_blocks_render_the_same_cells_as_the_frozen_renderer() {
    assert_oracle(
        "html block",
        "<div>\n*not italic*\n</div>\n\n<!-- hidden comment -->\n\nvisible text\n",
    );
}

/// The wrapper has to produce the rows `wrap_text` produces, at the width markdown wraps at.
///
/// Hyperlink labels are left out here: a label is one cell for `paint_row` and plain graphemes
/// once ingested, so the hyperlink oracle compares those rows through the ingest instead.
#[test]
fn wrap_styled_keeps_the_rows_wrap_text_builds() {
    init_test_theme();
    let samples = [
        ("plain", "alpha beta gamma delta"),
        ("styled", "\x1b[4;38;5;3malpha beta\x1b[0m gamma"),
        ("long word", "\x1b[38;5;3mabc supercalifragilistic\x1b[0m"),
        ("cjk", "日本語の文章です"),
        ("mixed cjk", "abc 日本語 def"),
        ("trailing space", "ab  cd "),
        ("leading space", "  ab"),
        ("multiple spaces", "a  b   c"),
        ("wide grapheme", "😀😀😀"),
        ("single word", "abcdefgh"),
    ];
    for (label, ansi) in samples {
        for width in 1..=12usize {
            let line = from_ansi(ansi).into_iter().next().expect("one row");
            let rows = wrap_styled(line.spans, width)
                .into_iter()
                .map(|wrapped| text::line(wrapped.spans))
                .collect::<Vec<_>>();
            assert_same_rows(
                &format!("wrap {label} at {width}"),
                &rows,
                &crate::tui::wrap_text(ansi, width),
                u16::try_from(width).expect("width fits"),
            );
        }
    }
}

/// A row that fits comes back from the fast path with the runs the wrapper would have built.
#[test]
fn a_fitting_row_keeps_the_runs_the_wrapper_merges() {
    init_test_theme();
    let link = "\x1b]8;;https://example.com\x1b\\";
    let close = "\x1b]8;;\x1b\\";
    let bold = Style::new().add_modifier(Modifier::BOLD);
    let plain = Style::default();
    let samples: Vec<Vec<Span<'static>>> = vec![
        vec![text::span(plain, "plain "), text::span(plain, "text")],
        vec![
            text::span(bold, "bold"),
            text::span(plain, ""),
            text::span(bold, " still bold"),
        ],
        vec![
            text::span(plain, format!("{link}label{close}")),
            text::span(bold, " after"),
        ],
        vec![
            text::span(plain, link),
            text::span(bold, "label"),
            text::span(plain, format!("{close}{link}")),
            text::span(bold, "next"),
            text::span(plain, close),
        ],
        vec![text::span(plain, "e\u{301}cole 日本 😀")],
        vec![
            text::span(plain, "tab\there"),
            text::span(bold, "\x1b stray"),
        ],
        vec![text::span(plain, "two\nlines")],
    ];
    for spans in samples {
        for width in [4_usize, 12, 40] {
            let fast = wrap_styled(spans.clone(), width)
                .into_iter()
                .map(|row| (row.carried, row.spans))
                .collect::<Vec<_>>();
            let slow = split_lines(glyphs(&spans))
                .into_iter()
                .flat_map(|line| wrap_line(line, width))
                .map(|(carried, glyphs)| (carried, row_spans(glyphs)))
                .collect::<Vec<_>>();
            assert_eq!(fast, slow, "{spans:?} at {width} columns");
        }
    }
}

/// A source rendered one cut at a time renders what rendering it whole does, and cuts inside
/// its fence after every line.
#[test]
fn a_source_rendered_cut_by_cut_renders_like_one_render() {
    init_test_theme();
    let text = "See [the docs][docs] and $x$ inline.\n\n$$\na^2 + b^2\n$$\n\n| a | b |\n| --- | --- |\n| 1 | 2 |\n\n```rust\nlet\tx = 1; /* opens\n   closes */ let y = 2;\n\nfn main() {}\n```\n\n- item\n\n[docs]: https://example.com/docs\n";
    for width in [30_usize, 80] {
        let mut whole_layout = MarkdownLayout::default();
        let whole = markdown_lines(text, &mut whole_layout, width);

        let mut layout = MarkdownLayout::default();
        let normalized = normalize(text);
        let source = MarkdownSource::new(&normalized, &mut layout, false);
        let mut lines = Vec::new();
        let mut first_line = 0;
        let mut cuts = 0;
        let mut ends_with_newline = false;
        loop {
            let rows = markdown_source_rows(&source, first_line, &mut layout, width, true);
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
    let mut layout = MarkdownLayout::default();
    let rendered = markdown_lines(doc, &mut layout, 34);
    for row in &rendered.lines {
        let buffer = crate::tui::widgets::equivalence::buffer_from_line(row, 34);
        for column in 0..34u16 {
            let cell = &buffer[(column, 0)];
            if cell.symbol() == "│" {
                assert!(
                    !cell
                        .modifier
                        .intersects(Modifier::UNDERLINED | Modifier::CROSSED_OUT),
                    "vertical border at column {column} inherited modifier {:?} in row {:?}",
                    cell.modifier,
                    crate::tui::line_text(row)
                );
            }
        }
    }
}

#[test]
fn markdown_task_lists_render_checkboxes() {
    let rendered = render_markdown_text("- [x] finished\n- [ ] pending\n", 24);
    let lines = plain_lines(&rendered);
    assert_eq!(lines, ["- [x] finished", "- [ ] pending"]);
}

#[test]
fn markdown_nested_lists_and_quotes_use_pi_prefixes() {
    let rendered = render_markdown_text("- parent\n  - child\n", 24);
    let lines = plain_lines(&rendered);
    assert_eq!(lines, ["- parent", "    - child"]);

    let rendered = render_markdown_text("> outer\n> > inner\n", 24);
    let lines = plain_lines(&rendered);
    assert_eq!(lines, ["│ outer", "│ │ inner"]);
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

#[test]
fn markdown_partial_code_fences_are_literal() {
    let rendered = render_markdown_text("```rust\nfn main() {}\n``", 80);
    let lines = plain_lines(&rendered);
    assert_eq!(lines, ["╭─ rust", "│ fn main() {}", "╰─"]);
}

#[test]
fn markdown_block_spacing_and_html_blocks_are_literal() {
    let rendered = render_markdown_text("paragraph\n### Heading\n", 80);
    assert_eq!(plain_lines(&rendered), ["paragraph", "", "### Heading"]);

    let rendered = render_markdown_text("<div>\n*not italic*\n</div>\n", 80);
    assert_eq!(plain_lines(&rendered), ["<div>", "*not italic*", "</div>"]);
}

/// pi 1.5.2 `renderLatex` output, captured from the installed package.
const PI_LATEX: [(&str, bool, Option<&str>); 32] = [
    (
        "\\alpha + \\beta = \\gamma",
        false,
        Some("\u{3b1} + \u{3b2} = \u{3b3}"),
    ),
    ("a_b^2", false, Some("a_b\u{b2}")),
    ("\\frac{a}{b}", false, Some("a/b")),
    ("\\sqrt{x}", false, Some("\u{221a}x")),
    ("\\sqrt[3]{x+1}", false, Some("\u{221b}(x+1)")),
    ("\\int_0^1", false, Some("\u{222b}\u{2080}\u{b9}")),
    (
        "\\int_0^1 x^2\\,dx",
        false,
        Some("\u{222b}\u{2080}\u{b9} x\u{b2} dx"),
    ),
    (
        "\\sum_{i=1}^{n} i^2",
        false,
        Some("\u{2211}\u{1d62}\u{208c}\u{2081}\u{207f} i\u{b2}"),
    ),
    (
        "\\sum_{i=1}^{n} i^2",
        true,
        Some(" n\n \u{2211}  i\u{b2}\ni=1"),
    ),
    ("\\frac{a}{b}", true, Some("a\n\u{2500}\nb")),
    (
        "\\frac{a_1 + a_2}{b_1 + b_2}",
        true,
        Some(
            "a\u{2081} + a\u{2082}\n\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\nb\u{2081} + b\u{2082}",
        ),
    ),
    ("x^{a_b}", true, Some(" a\n  b\nx")),
    ("x^2", true, Some("x\u{b2}")),
    ("\\lim_{x \\to 0} f(x)", false, Some("lim[x\u{2192}0] f(x)")),
    ("\\lim_{x \\to 0} f(x)", true, Some("lim f(x)\nx\u{2192}0")),
    (
        "\\begin{pmatrix} a & b \\\\ c & d \\end{pmatrix}",
        true,
        Some("\u{239b} a \u{2502} b \u{239e}\n\u{239d} c \u{2502} d \u{23a0}"),
    ),
    (
        "\\begin{pmatrix} a & b \\\\ c & d \\end{pmatrix}",
        false,
        Some("\u{239b} a \u{2502} b \u{239e}\n\u{239d} c \u{2502} d \u{23a0}"),
    ),
    (
        "\\begin{bmatrix} 1 \\\\ 2 \\\\ 3 \\end{bmatrix}",
        true,
        Some("\u{23a1} 1 \u{23a4}\n\u{23a2} 2 \u{23a5}\n\u{23a3} 3 \u{23a6}"),
    ),
    (
        "\\begin{cases} a & x \\\\ b & y \\end{cases}",
        true,
        Some("\u{23a7} a if x\n\u{23a8}\n\u{23a9} b if y"),
    ),
    (
        "\\begin{aligned} a &= b \\\\ c &= d \\end{aligned}",
        true,
        Some("a = b\nc = d"),
    ),
    (
        "\\mathbb{R} \\times \\mathbb{N}",
        false,
        Some("\u{211d} \u{d7} \u{2115}"),
    ),
    ("\\hat{x} + \\vec{v}", false, Some("x\u{302} + v\u{20d7}")),
    ("\\not\\in", false, Some("\u{2209}")),
    ("\\text{hello world}", false, Some("hello world")),
    ("\\binom{n}{k}", false, Some("(n choose k)")),
    ("\\boxed{x^2}", false, Some("[x\u{b2}]")),
    ("\\operatorname{sinc}(x)", false, Some("sinc (x)")),
    ("\\sin x + \\cos y", false, Some("sin x + cos y")),
    (
        "a_1 + a_2 + a_3 + a_4 + a_5 + a_6 + a_7 + a_8 + a_9 + a_{10} + a_{11} + a_{12}",
        false,
        Some(
            "a\u{2081} + a\u{2082} + a\u{2083} + a\u{2084} + a\u{2085} + a\u{2086} + a\u{2087} + a\u{2088} + a\u{2089} + a\u{2081}\u{2080} + a\u{2081}\u{2081} + a\u{2081}\u{2082}",
        ),
    ),
    ("\\unknowncmd{x}", false, None),
    ("x^", false, None),
    ("", false, Some("")),
];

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
fn latex_renderer_matches_pi() {
    for (source, display, expected) in PI_LATEX {
        assert_eq!(
            render_latex(source, display).as_deref(),
            expected,
            "renderLatex({source:?}, display: {display})"
        );
    }
}

#[test]
fn latex_renderer_falls_back_quickly_instead_of_recursing_without_bound() {
    // Group nesting, command arguments, and nested environments each recurse
    // while rendering untrusted model output. A formula nested far deeper
    // than any real expression must fall back to its source quickly instead
    // of exhausting the thread's stack or burning CPU on discarded work.
    let started = std::time::Instant::now();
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
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "pathological formulas took {:?}",
        started.elapsed()
    );
    // Nesting within the supported bound keeps rendering.
    assert!(render_latex("\\frac{\\frac{1}{2}}{\\sqrt{x^2}}", true).is_some());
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
fn markdown_mermaid_td_renders_edge_labels_on_the_connector() {
    init_test_theme();
    let lines = painted_lines("```mermaid\ngraph TD\nA -- go --> B\n```\n", 40);
    assert_eq!(
        lines,
        [
            "   ┌───┐",
            "   │ A │",
            "   └─┬─┘",
            "     │",
            "     ▼go",
            "   ┌───┐",
            "   │ B │",
            "   └───┘",
        ]
    );
}

#[test]
fn markdown_mermaid_lr_renders_horizontal_boxes() {
    init_test_theme();
    let lines = painted_lines("```mermaid\nflowchart LR\nA[Start] --> B[End]\n```\n", 40);
    assert_eq!(
        lines,
        [
            "  ┌───────┐    ┌─────┐",
            "  │ Start ├───▶│ End │",
            "  └───────┘    └─────┘",
        ]
    );
}

#[test]
fn markdown_mermaid_lr_renders_edge_labels() {
    init_test_theme();
    let lines = painted_lines("```mermaid\ngraph LR\nA -->|yes| B\n```\n", 40);
    assert_eq!(
        lines,
        [
            "  ┌───┐ yes  ┌───┐",
            "  │ A ├─────▶│ B │",
            "  └───┘      └───┘",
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
    // `journey` is outside both lovely-mermaid's grammars and the Rust fallback's subset.
    let lines = painted_lines(
        "```mermaid\njourney\n  title My day\n  Make tea: 5\n```\n",
        80,
    );
    assert_eq!(
        lines,
        [
            "╭─ mermaid",
            "│ journey",
            "│   title My day",
            "│   Make tea: 5",
            "╰─",
        ]
    );
}

/// The rows the embedded renderer paints for a fence, without the transcript's two-space indent.
fn lovely_lines(source: &str, width: usize) -> Vec<String> {
    super::lovely_mermaid::render(source, width)
        .unwrap_or_else(|| panic!("lovely-mermaid declined {source:?}"))
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect()
}

#[test]
fn markdown_mermaid_renders_pi_grammars() {
    init_test_theme();
    // Every grammar pi renders; `None` from today's engine would fall back to the source block.
    let cases = [
        ("sequenceDiagram\n  Alice->>Bob: hello", '┌', '▶'),
        (
            "classDiagram\n  class Animal {\n    +name\n  }\n  Animal <|-- Dog",
            '┌',
            '│',
        ),
        (
            "stateDiagram-v2\n  [*] --> Idle\n  Idle --> Done: go",
            '╭',
            '│',
        ),
        ("erDiagram\n  CUSTOMER ||--o{ ORDER : places", '┌', '│'),
        ("pie\n  \"Dogs\" : 40\n  \"Cats\" : 60", '█', '░'),
        (
            "timeline\n  title History\n  2020 : start\n  2021 : more",
            '─',
            'H',
        ),
        (
            "gitGraph\n  commit\n  branch dev\n  checkout dev\n  commit",
            '●',
            '│',
        ),
        ("mindmap\n  root\n    child\n    other", 'r', '│'),
    ];
    for (source, first, _second) in cases {
        let rows = lovely_lines(source, 80);
        let art = rows.join("\n");
        assert!(!art.trim().is_empty(), "{source:?} painted nothing");
        assert!(art.contains(first), "{source:?} missing {first:?}:\n{art}");
        assert!(
            art.chars().any(|c| "│┌┐└┘─╭╮╰╯●█░".contains(c)),
            "{source:?} painted no box or connector characters:\n{art}"
        );
    }
}

#[test]
fn markdown_mermaid_fences_paint_every_grammar_through_the_transcript() {
    init_test_theme();
    let painted = painted_lines(
        "```mermaid\nsequenceDiagram\n  Alice->>Bob: hello\n```\n",
        80,
    );
    assert_eq!(
        painted,
        [
            "  ┌───────┐  ┌─────┐",
            "  │ Alice │  │ Bob │",
            "  └───┬───┘  └──┬──┘",
            "      │         │",
            "      │  hello  │",
            "      ├────────▶│",
            "      │         │",
            "  ┌───┴───┐  ┌──┴──┐",
            "  │ Alice │  │ Bob │",
            "  └───────┘  └─────┘",
        ]
    );
}

#[test]
fn markdown_mermaid_roles_use_distinct_theme_colors() {
    init_test_theme();
    // Frontmatter title plus a labelled flowchart edge exercises every role at once.
    init_test_theme();
    let art = super::lovely_mermaid::render(
        "---\ntitle: Kinds\n---\ngraph TD\n  A[Start] -->|go| B[End]\n",
        80,
    )
    .expect("flowchart renders");
    let painted = art
        .iter()
        .flat_map(|line| line.spans.iter().filter_map(|span| span.style.fg))
        .collect::<Vec<_>>();
    let expected = ["borderMuted", "text", "dim", "muted", "accent"].map(|token| {
        crate::tui::theme::fg(token)
            .fg
            .unwrap_or_else(|| panic!("{token} has no foreground"))
    });
    for (token, color) in ["borderMuted", "text", "dim", "muted", "accent"]
        .into_iter()
        .zip(expected)
    {
        assert!(
            painted.contains(&color),
            "{token} never painted: {painted:?}"
        );
    }
    let unique = expected
        .into_iter()
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(unique.len(), expected.len(), "roles share a color");
}

#[test]
fn markdown_mermaid_art_wider_than_the_row_falls_back() {
    init_test_theme();
    // The pie chart is 31 columns wide; at 12 columns the Rust renderer cannot draw it either.
    let lines = painted_lines(
        "```mermaid\npie\n  \"Dogs\" : 40\n  \"Cats\" : 60\n```\n",
        12,
    );
    assert_eq!(
        lines,
        [
            "╭─ mermaid",
            "│ pie",
            "│   \"Dogs\" :",
            "40",
            "│   \"Cats\" :",
            "60",
            "╰─",
        ]
    );
}

#[test]
fn markdown_mermaid_warnings_follow_the_art() {
    init_test_theme();
    let lines = painted_lines(
        "```mermaid\ngraph TD\n  A[Start] --> B[End]\n  this is not a statement\n```\n",
        80,
    );
    // The diagram still paints; the dropped statement is reported in pi's wording.
    assert!(lines.iter().any(|line| line.contains('┌')), "{lines:?}");
    assert_eq!(
        lines.last().map(String::as_str),
        Some("  Mermaid diagram not rendered: dropped, expected a link: \"is not a statement\"")
    );
}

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
    let started = std::time::Instant::now();
    let rendered = render_markdown_text(&url, 80);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "256 KiB bare URL took {:?}",
        started.elapsed()
    );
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
    assert_eq!(crate::tui::line_text(&direct_wrapped[0]), "see docs ok");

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
    assert_eq!(crate::tui::line_text(&rewrapped[0]), "see docs ok");
    let mut buffer = ratatui::buffer::Buffer::empty(ratatui::layout::Rect::new(0, 0, 20, 1));
    crate::tui::paint::paint_text_line(&mut buffer, 0, &rewrapped[0]);
    assert_eq!(
        buffer[(4, 0)].symbol(),
        "\x1b]8;;https://example.com/a/very/long/path/that/exceeds/twenty/columns\x1b\\docs\x1b]8;;\x1b\\".to_owned(),
        "painted buffer must preserve OSC 8 hyperlink cell"
    );
}
