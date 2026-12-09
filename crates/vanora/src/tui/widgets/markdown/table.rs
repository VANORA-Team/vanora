//! Markdown table parsing and rendering.

use super::code::parse_markdown_fence;
use super::render::{
    is_markdown_rule, markdown_heading, parse_markdown_list_marker, parse_markdown_quote_line,
    render_inline,
};
use super::*;

fn is_table_delimiter(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    let trimmed = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let trimmed = trimmed.strip_suffix('|').unwrap_or(trimmed);
    let cells = trimmed.split('|').collect::<Vec<_>>();
    if cells.is_empty() {
        return false;
    }
    cells.iter().all(|cell| {
        let cell = cell.trim();
        let cell = cell.strip_prefix(':').unwrap_or(cell);
        let cell = cell.strip_suffix(':').unwrap_or(cell);
        !cell.is_empty() && cell.chars().all(|character| character == '-')
    })
}

pub(super) struct MarkdownTable {
    header: Vec<String>,
    rows: Vec<Vec<String>>,
    raw: Vec<String>,
}

fn split_table_row(line: &str) -> Vec<String> {
    let trimmed = line.trim();
    let trimmed = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let mut cells = Vec::new();
    let mut current = String::new();
    let mut in_code = false;
    let mut escaped = false;
    let mut ending_pipe = false;
    for character in trimmed.chars() {
        if escaped {
            if character == '|' {
                current.push('|');
            } else {
                current.push('\\');
                current.push(character);
            }
            escaped = false;
            ending_pipe = false;
            continue;
        }
        if character == '\\' {
            escaped = true;
            continue;
        }
        if character == '`' {
            in_code = !in_code;
        }
        if character == '|' && !in_code {
            cells.push(current.trim().to_owned());
            current.clear();
            ending_pipe = true;
        } else {
            current.push(character);
            ending_pipe = false;
        }
    }
    if escaped {
        current.push('\\');
    }
    if !ending_pipe || !current.trim().is_empty() {
        cells.push(current.trim().to_owned());
    }
    cells
}

pub(super) fn parse_markdown_table(lines: &[&str], start: usize) -> Option<(MarkdownTable, usize)> {
    if start + 1 >= lines.len() || !is_table_delimiter(lines[start + 1]) {
        return None;
    }
    if !lines[start + 1].contains('|') && !lines[start].contains('|') {
        return None;
    }
    let header = split_table_row(lines[start]);
    if header.is_empty() {
        return None;
    }
    let mut rows = Vec::new();
    let mut raw = vec![lines[start].to_owned(), lines[start + 1].to_owned()];
    let mut index = start + 2;
    while index < lines.len() {
        let line = lines[index];
        if line.trim().is_empty()
            || parse_markdown_fence(line).is_some()
            || markdown_heading(line).is_some()
            || is_markdown_rule(line)
            || parse_markdown_quote_line(line).is_some()
            || parse_markdown_list_marker(line).is_some()
            || !line.contains('|')
        {
            break;
        }
        let mut row = split_table_row(line);
        row.resize(header.len(), String::new());
        rows.push(row);
        raw.push(line.to_owned());
        index += 1;
    }
    Some((MarkdownTable { header, rows, raw }, index - start))
}

/// The painted width of a row's runs.
fn runs_width(spans: &[Span<'static>]) -> usize {
    spans.iter().map(|span| display_width(&span.content)).sum()
}

fn longest_word_width(spans: &[Span<'static>], maximum: usize) -> usize {
    let mut widest = 0;
    let mut word = 0;
    for glyph in glyphs(spans) {
        if !glyph.text.is_empty() && glyph.text.chars().all(char::is_whitespace) {
            widest = widest.max(word);
            word = 0;
        } else {
            word += glyph.width();
        }
    }
    widest.max(word).min(maximum)
}

fn widest_grapheme_width(spans: &[Span<'static>]) -> usize {
    glyphs(spans)
        .into_iter()
        .map(|glyph| glyph.width())
        .max()
        .unwrap_or(0)
        .max(1)
}

fn render_raw_table_fallback(raw: &[String], width: usize) -> Vec<Row> {
    raw.iter()
        .flat_map(|line| {
            let mut row = Styled::default();
            row.plain(line);
            wrap_styled(row.spans, width)
                .into_iter()
                .map(|wrapped| wrapped.spans)
        })
        .collect()
}

pub(super) fn render_markdown_table(
    table: &MarkdownTable,
    width: usize,
    context: &MarkdownInlineContext<'_>,
) -> Vec<Row> {
    let columns = table.header.len();
    if columns == 0 {
        return Vec::new();
    }
    let border_overhead = 3 * columns + 1;
    let available_for_cells = width.saturating_sub(border_overhead);
    if available_for_cells < columns {
        return render_raw_table_fallback(&table.raw, width);
    }
    let rendered_header = table
        .header
        .iter()
        .map(|cell| render_inline(cell, INLINE_TEXT, context).spans)
        .collect::<Vec<_>>();
    let rendered_rows = table
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|cell| render_inline(cell, INLINE_TEXT, context).spans)
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();

    let mut natural_widths = vec![0usize; columns];
    let mut minimum_grapheme_widths = vec![1usize; columns];
    let mut minimum_word_widths = vec![1usize; columns];
    for (index, cell) in rendered_header.iter().enumerate() {
        natural_widths[index] = runs_width(cell);
        minimum_grapheme_widths[index] = widest_grapheme_width(cell);
        minimum_word_widths[index] = longest_word_width(cell, 30)
            .max(minimum_grapheme_widths[index])
            .max(1);
    }
    for row in &rendered_rows {
        for (index, cell) in row.iter().enumerate() {
            natural_widths[index] = natural_widths[index].max(runs_width(cell));
            minimum_grapheme_widths[index] =
                minimum_grapheme_widths[index].max(widest_grapheme_width(cell));
            minimum_word_widths[index] = minimum_word_widths[index]
                .max(longest_word_width(cell, 30))
                .max(minimum_grapheme_widths[index]);
        }
    }

    for index in 0..columns {
        natural_widths[index] = natural_widths[index].max(minimum_grapheme_widths[index]);
    }

    let minimum_grapheme_total = minimum_grapheme_widths.iter().sum::<usize>();
    if minimum_grapheme_total > available_for_cells {
        return render_raw_table_fallback(&table.raw, width);
    }

    let mut minimum_widths = minimum_word_widths.clone();
    let mut minimum_cells_width = minimum_widths.iter().sum::<usize>();
    if minimum_cells_width > available_for_cells {
        minimum_widths = minimum_grapheme_widths.clone();
        let remaining = available_for_cells.saturating_sub(minimum_grapheme_total);
        if remaining > 0 {
            let total_weight = minimum_word_widths
                .iter()
                .enumerate()
                .map(|(index, width)| width.saturating_sub(minimum_grapheme_widths[index]))
                .sum::<usize>();
            let growth = minimum_word_widths
                .iter()
                .enumerate()
                .map(|(index, width)| {
                    let weight = width.saturating_sub(minimum_grapheme_widths[index]);
                    (weight * remaining).checked_div(total_weight).unwrap_or(0)
                })
                .collect::<Vec<_>>();
            for (index, width) in minimum_widths.iter_mut().enumerate() {
                *width += growth[index];
            }
            let allocated = growth.iter().sum::<usize>();
            let mut leftover = remaining.saturating_sub(allocated);
            for width in &mut minimum_widths {
                if leftover == 0 {
                    break;
                }
                *width += 1;
                leftover -= 1;
            }
        }
        minimum_cells_width = minimum_widths.iter().sum::<usize>();
    }

    let total_natural_width = natural_widths
        .iter()
        .enumerate()
        .map(|(index, width)| (*width).max(minimum_widths[index]))
        .sum::<usize>()
        + border_overhead;
    let column_widths = if total_natural_width <= width {
        natural_widths
            .iter()
            .enumerate()
            .map(|(index, width)| (*width).max(minimum_widths[index]))
            .collect::<Vec<_>>()
    } else {
        let total_grow_potential = natural_widths
            .iter()
            .enumerate()
            .map(|(index, width)| width.saturating_sub(minimum_widths[index]))
            .sum::<usize>();
        let extra_width = available_for_cells.saturating_sub(minimum_cells_width);
        let mut widths = minimum_widths
            .iter()
            .enumerate()
            .map(|(index, minimum)| {
                let natural = natural_widths[index];
                let delta = natural.saturating_sub(*minimum);
                let grow = (delta * extra_width)
                    .checked_div(total_grow_potential)
                    .unwrap_or(0);
                minimum + grow
            })
            .collect::<Vec<_>>();
        let allocated = widths.iter().sum::<usize>();
        let mut remaining = available_for_cells.saturating_sub(allocated);
        while remaining > 0 {
            let mut grew = false;
            for (index, width) in widths.iter_mut().enumerate() {
                if remaining == 0 {
                    break;
                }
                if *width < natural_widths[index] {
                    *width += 1;
                    remaining -= 1;
                    grew = true;
                }
            }
            if !grew {
                break;
            }
        }
        widths
    };

    let mut lines = Vec::new();
    let top = column_widths
        .iter()
        .map(|width| "─".repeat(*width))
        .collect::<Vec<_>>()
        .join("─┬─");
    let mut border = Styled::default();
    border.foreground("mdCodeBlockBorder", &format!("┌─{top}─┐"));
    lines.push(border.spans);
    let header_cells = rendered_header
        .iter()
        .enumerate()
        .map(|(index, cell)| wrap_styled(cell.clone(), column_widths[index]))
        .collect::<Vec<_>>();
    let header_lines = header_cells.iter().map(Vec::len).max().unwrap_or(1);
    let mut carried = Style::default();
    for line_index in 0..header_lines {
        let mut row =
            Styled::follow(carried.remove_modifier(Modifier::UNDERLINED | Modifier::CROSSED_OUT));
        row.plain("│ ");
        let mut end = Style::default();
        for (index, cell_lines) in header_cells.iter().enumerate() {
            if index > 0 {
                row.remove_modifier(Modifier::UNDERLINED | Modifier::CROSSED_OUT);
                row.plain(" │ ");
            }
            row.add_modifier(Modifier::BOLD);
            if let Some(cell) = cell_lines.get(line_index) {
                row.extend_spans(cell.spans.clone());
            }
            let text_width = cell_lines
                .get(line_index)
                .map_or(0, |cell| runs_width(&cell.spans));
            // A cell row the wrap cut mid-run keeps its attributes in the padding; a cell that
            // ended its run leaves the style the row carries.
            end = match cell_lines.get(line_index + 1) {
                Some(next) => next.carried.add_modifier(Modifier::BOLD),
                None => row.carried,
            };
            row.resume(end);
            row.plain(&" ".repeat(column_widths[index].saturating_sub(text_width)));
            row.remove_modifier(
                Modifier::BOLD | Modifier::DIM | Modifier::UNDERLINED | Modifier::CROSSED_OUT,
            );
        }
        row.plain(" │");
        carried = end.remove_modifier(
            Modifier::BOLD | Modifier::DIM | Modifier::UNDERLINED | Modifier::CROSSED_OUT,
        );
        lines.push(row.spans);
    }
    let separator = column_widths
        .iter()
        .map(|width| "─".repeat(*width))
        .collect::<Vec<_>>()
        .join("─┼─");
    let mut border = Styled::default();
    border.foreground("mdCodeBlockBorder", &format!("├─{separator}─┤"));
    lines.push(border.spans);
    for (row_index, row) in rendered_rows.iter().enumerate() {
        let cells = row
            .iter()
            .enumerate()
            .map(|(index, cell)| wrap_styled(cell.clone(), column_widths[index]))
            .collect::<Vec<_>>();
        let row_lines = cells.iter().map(Vec::len).max().unwrap_or(1);
        let mut carried = Style::default();
        for line_index in 0..row_lines {
            let mut line = Styled::follow(
                carried.remove_modifier(Modifier::UNDERLINED | Modifier::CROSSED_OUT),
            );
            line.plain("│ ");
            let mut end = Style::default();
            for (index, cell_lines) in cells.iter().enumerate() {
                if index > 0 {
                    line.remove_modifier(Modifier::UNDERLINED | Modifier::CROSSED_OUT);
                    line.plain(" │ ");
                }
                if let Some(cell) = cell_lines.get(line_index) {
                    line.extend_spans(cell.spans.clone());
                }
                let text_width = cell_lines
                    .get(line_index)
                    .map_or(0, |cell| runs_width(&cell.spans));
                end = match cell_lines.get(line_index + 1) {
                    Some(next) => next.carried,
                    None => line.carried,
                };
                line.resume(end);
                line.plain(&" ".repeat(column_widths[index].saturating_sub(text_width)));
                line.remove_modifier(Modifier::UNDERLINED | Modifier::CROSSED_OUT);
            }
            line.plain(" │");
            carried = end.remove_modifier(Modifier::UNDERLINED | Modifier::CROSSED_OUT);
            lines.push(line.spans);
        }
        if row_index + 1 < rendered_rows.len() {
            let mut border = Styled::default();
            border.foreground("mdCodeBlockBorder", &format!("├─{separator}─┤"));
            lines.push(border.spans);
        }
    }
    let bottom = column_widths
        .iter()
        .map(|width| "─".repeat(*width))
        .collect::<Vec<_>>()
        .join("─┴─");
    let mut border = Styled::default();
    border.foreground("mdCodeBlockBorder", &format!("└─{bottom}─┘"));
    lines.push(border.spans);
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn narrow_wide_grapheme_tables_keep_grapheme_floor_and_fall_back_when_impossible() {
        crate::tui::widgets::init_test_theme();
        let table = MarkdownTable {
            header: vec!["列".to_owned(), "值".to_owned()],
            rows: vec![vec!["中文测试".to_owned(), "数据内容".to_owned()]],
            raw: vec![
                "| 列 | 值 |".to_owned(),
                "| --- | --- |".to_owned(),
                "| 中文测试 | 数据内容 |".to_owned(),
            ],
        };
        let references = std::collections::BTreeMap::new();
        let context = MarkdownInlineContext {
            references: &references,
            hyperlinks: false,
        };
        // Width 10 has border_overhead=7, leaving only 3 cells for two width-2 columns -> raw fallback.
        let fallback = render_markdown_table(&table, 10, &context);
        let fallback_text: String = fallback
            .iter()
            .flat_map(|row| row.iter().map(|span| span.content.as_ref()))
            .collect();
        assert!(fallback_text.contains("中文测试"), "{fallback_text}");
        assert!(!fallback_text.contains('┌'), "{fallback_text}");

        // Width 11 has available_for_cells=4 (exactly 2 per column): table renders without dropping CJK cells.
        let rendered = render_markdown_table(&table, 11, &context);
        let rendered_text: String = rendered
            .iter()
            .flat_map(|row| row.iter().map(|span| span.content.as_ref()))
            .collect();
        assert!(rendered_text.contains('┌'), "{rendered_text}");
        for ch in ['列', '值', '中', '文', '测', '试', '数', '据', '内', '容'] {
            assert!(
                rendered_text.contains(ch),
                "missing {ch} in {rendered_text}"
            );
        }
        for row in &rendered {
            assert!(
                runs_width(row) <= 11,
                "rendered row overflowed width 11: {row:?}"
            );
        }
    }

    #[test]
    fn empty_column_does_not_cause_table_to_overflow_width() {
        crate::tui::widgets::init_test_theme();
        let table = MarkdownTable {
            header: vec!["".to_owned(), "Header".to_owned()],
            rows: vec![vec!["".to_owned(), "123456".to_owned()]],
            raw: vec![
                "| | Header |".to_owned(),
                "| --- | --- |".to_owned(),
                "| | 123456 |".to_owned(),
            ],
        };
        let references = std::collections::BTreeMap::new();
        let context = MarkdownInlineContext {
            references: &references,
            hyperlinks: false,
        };
        // border_overhead=7, natural content widths would be 0+6=6 (<=13), but empty
        // col requires min width 1, making actual total 7+1+6=14 > width=13.
        let rendered = render_markdown_table(&table, 13, &context);
        for row in &rendered {
            assert!(
                runs_width(row) <= 13,
                "table with empty column must stay within width 13: {row:?}"
            );
        }
    }
}
