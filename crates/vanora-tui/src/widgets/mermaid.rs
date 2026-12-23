//! A small mermaid flowchart renderer for the transcript's mermaid fences.
//!
//! The subset is deliberate: it covers the node shapes and edge spellings the transcript sees
//! most often, and returns `None` for anything else so the caller keeps the source as a code
//! block. It draws one chain of boxes, so a flowchart that branches, joins or loops is refused too.
//! Rows are returned without the transcript's two-space code indent; the caller adds it.

use ratatui::text::{Line, Span};

use crate::{display_width, theme};

#[derive(Clone, Copy)]
enum Direction {
    TopDown,
    LeftRight,
}

struct Node {
    id: String,
    label: String,
}

struct Edge {
    from: String,
    to: String,
    label: Option<String>,
}

struct Graph {
    direction: Direction,
    nodes: Vec<Node>,
    edges: Vec<Edge>,
}

/// Renders the supported mermaid subset to rows, or `None` when the source is unsupported or does
/// not fit `width`.
pub(crate) fn render(source: &str, width: usize) -> Option<Vec<Line<'static>>> {
    let graph = parse_graph(source)?;
    let rows = match graph.direction {
        Direction::TopDown => render_top_down(&graph, width)?,
        Direction::LeftRight => match render_left_right(&graph, width) {
            Some(rows) => rows,
            None => render_top_down(&graph, width)?,
        },
    };
    Some(rows.into_iter().map(diagram_line).collect())
}

fn parse_graph(source: &str) -> Option<Graph> {
    let mut lines = source
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let header = lines.next()?;
    let (direction, remainder) = parse_header(header)?;
    let mut graph = Graph {
        direction,
        nodes: Vec::new(),
        edges: Vec::new(),
    };
    if !remainder.is_empty() {
        add_statements(&mut graph, remainder)?;
    }
    for line in lines {
        if line.starts_with("%%") {
            continue;
        }
        add_statements(&mut graph, line)?;
    }
    is_chain(&graph).then_some(graph)
}

/// Whether the edges connect each node to the one named after it, and nothing else. The rows place
/// the nodes in that order with an arrow between neighbours, which would be wrong for any other
/// graph.
fn is_chain(graph: &Graph) -> bool {
    graph.edges.len() + 1 == graph.nodes.len()
        && graph.nodes.windows(2).all(|pair| {
            graph
                .edges
                .iter()
                .any(|edge| edge.from == pair[0].id && edge.to == pair[1].id)
        })
}

fn parse_header(line: &str) -> Option<(Direction, &str)> {
    let line = line.trim();
    let keyword_end = line.find(char::is_whitespace)?;
    let keyword = &line[..keyword_end];
    if !keyword.eq_ignore_ascii_case("graph") && !keyword.eq_ignore_ascii_case("flowchart") {
        return None;
    }
    let rest = line[keyword_end..].trim_start();
    let direction_end = rest
        .find(|character: char| !character.is_ascii_alphabetic())
        .unwrap_or(rest.len());
    let direction = match rest[..direction_end].to_ascii_uppercase().as_str() {
        "TD" | "TB" => Direction::TopDown,
        "LR" => Direction::LeftRight,
        _ => return None,
    };
    let remainder = rest[direction_end..].trim_start();
    let remainder = if remainder.is_empty() {
        remainder
    } else {
        remainder.strip_prefix(';')?.trim_start()
    };
    Some((direction, remainder))
}

fn add_statements(graph: &mut Graph, text: &str) -> Option<()> {
    for statement in split_statements(text) {
        let statement = statement.trim();
        if statement.is_empty() || statement.starts_with("%%") {
            continue;
        }
        parse_statement(graph, statement)?;
    }
    Some(())
}

fn split_statements(line: &str) -> Vec<&str> {
    let mut statements = Vec::new();
    let mut depth = 0usize;
    let mut quote = None;
    let mut start = 0;
    for (index, character) in line.char_indices() {
        if let Some(active) = quote {
            if character == active {
                quote = None;
            }
            continue;
        }
        match character {
            '"' | '\'' => quote = Some(character),
            '[' | '(' | '{' => depth += 1,
            ']' | ')' | '}' => depth = depth.saturating_sub(1),
            ';' if depth == 0 => {
                statements.push(&line[start..index]);
                start = index + character.len_utf8();
            }
            _ => {}
        }
    }
    statements.push(&line[start..]);
    statements
}

fn parse_statement(graph: &mut Graph, statement: &str) -> Option<()> {
    let mut cursor = Cursor::new(statement);
    let (id, label) = cursor.parse_node()?;
    let mut previous = intern_node(graph, &id, label);
    loop {
        cursor.skip_whitespace();
        if cursor.is_end() {
            return Some(());
        }
        let edge_label = cursor.parse_edge()?;
        cursor.skip_whitespace();
        let (id, label) = cursor.parse_node()?;
        let target = intern_node(graph, &id, label);
        let from = graph.nodes[previous].id.clone();
        let to = graph.nodes[target].id.clone();
        graph.edges.push(Edge {
            from,
            to,
            label: edge_label,
        });
        previous = target;
    }
}

fn intern_node(graph: &mut Graph, id: &str, label: Option<String>) -> usize {
    if let Some(index) = graph.nodes.iter().position(|node| node.id == id) {
        if let Some(label) = label.filter(|label| !label.is_empty()) {
            graph.nodes[index].label = label;
        }
        index
    } else {
        let label = label
            .filter(|label| !label.is_empty())
            .unwrap_or_else(|| id.to_owned());
        graph.nodes.push(Node {
            id: id.to_owned(),
            label,
        });
        graph.nodes.len() - 1
    }
}

struct Cursor<'a> {
    text: &'a str,
    position: usize,
}

impl<'a> Cursor<'a> {
    fn new(text: &'a str) -> Self {
        Self { text, position: 0 }
    }

    fn rest(&self) -> &'a str {
        &self.text[self.position..]
    }

    fn is_end(&self) -> bool {
        self.position >= self.text.len()
    }

    fn skip_whitespace(&mut self) {
        while let Some(character) = self.rest().chars().next() {
            if !character.is_whitespace() {
                break;
            }
            self.position += character.len_utf8();
        }
    }

    fn parse_node(&mut self) -> Option<(String, Option<String>)> {
        self.skip_whitespace();
        let start = self.position;
        while let Some(character) = self.rest().chars().next() {
            if character.is_alphanumeric() || character == '_' {
                self.position += character.len_utf8();
            } else {
                break;
            }
        }
        if self.position == start {
            return None;
        }
        let id = self.text[start..self.position].to_owned();
        self.skip_whitespace();
        let (open, close) = match self.rest().chars().next() {
            Some('[') => ('[', ']'),
            Some('(') => ('(', ')'),
            Some('{') => ('{', '}'),
            Some(']') | Some(')') | Some('}') => return None,
            _ => return Some((id, None)),
        };
        self.position += open.len_utf8();
        let label = self.parse_label(close)?;
        Some((id, Some(label)))
    }

    fn parse_label(&mut self, close: char) -> Option<String> {
        let start = self.position;
        let mut quote = None;
        let mut end = None;
        for (offset, character) in self.rest().char_indices() {
            if let Some(active) = quote {
                if character == active {
                    quote = None;
                }
                continue;
            }
            match character {
                '"' | '\'' => quote = Some(character),
                character if character == close => {
                    end = Some(self.position + offset);
                    break;
                }
                _ => {}
            }
        }
        let end = end?;
        let raw = &self.text[start..end];
        self.position = end + close.len_utf8();
        let label = raw.trim();
        let label = label
            .strip_prefix('"')
            .and_then(|label| label.strip_suffix('"'))
            .or_else(|| {
                label
                    .strip_prefix('\'')
                    .and_then(|label| label.strip_suffix('\''))
            })
            .unwrap_or(label);
        Some(label.trim().to_owned())
    }

    fn parse_edge(&mut self) -> Option<Option<String>> {
        if self.rest().starts_with("-->") {
            self.position += 3;
            return Some(self.parse_pipe_label());
        }
        // An open link has no arrowhead, and every connector here draws one.
        if self.rest().starts_with("---") {
            return None;
        }
        if let Some(rest) = self.rest().strip_prefix("--") {
            let end = rest.find("-->")?;
            let label = rest[..end].trim();
            self.position += 2 + end + 3;
            return Some((!label.is_empty()).then(|| label.to_owned()));
        }
        None
    }

    fn parse_pipe_label(&mut self) -> Option<String> {
        self.skip_whitespace();
        let rest = self.rest().strip_prefix('|')?;
        let end = rest.find('|')?;
        let label = rest[..end].trim().to_owned();
        self.position += 1 + end + 1;
        (!label.is_empty()).then_some(label)
    }
}

struct NodeBox {
    top: String,
    bottom: String,
    middle_before: String,
    middle_after: String,
    label: String,
    width: usize,
}

fn node_box(label: &str, width: usize) -> Option<NodeBox> {
    let label_width = display_width(label);
    let inner = label_width.checked_add(2)?;
    let outer = inner.checked_add(2)?;
    if outer > width {
        return None;
    }
    Some(NodeBox {
        top: format!("┌{}┐", "─".repeat(inner)),
        bottom: format!("└{}┘", "─".repeat(inner)),
        middle_before: "│ ".to_owned(),
        middle_after: " │".to_owned(),
        label: label.to_owned(),
        width: outer,
    })
}

fn node_box_rows(node_box: &NodeBox) -> [Vec<Token>; 3] {
    [
        vec![Token::Border(node_box.top.clone())],
        vec![
            Token::Border(node_box.middle_before.clone()),
            Token::Label(node_box.label.clone()),
            Token::Border(node_box.middle_after.clone()),
        ],
        vec![Token::Border(node_box.bottom.clone())],
    ]
}

fn render_top_down(graph: &Graph, width: usize) -> Option<Vec<Vec<Token>>> {
    let mut rows = Vec::new();
    let mut previous_width = None;
    for (index, node) in graph.nodes.iter().enumerate() {
        let boxed = node_box(&node.label, width)?;
        if let Some(previous_width) = previous_width {
            let label = edge_label_between(graph, &graph.nodes[index - 1].id, &node.id);
            rows.extend(connector_rows(previous_width, label, width)?);
        }
        rows.extend(node_box_rows(&boxed));
        previous_width = Some(boxed.width);
    }
    Some(rows)
}

fn connector_rows(
    previous_width: usize,
    label: Option<&str>,
    width: usize,
) -> Option<Vec<Vec<Token>>> {
    let center = previous_width / 2;
    let mut bar = " ".repeat(center);
    bar.push('│');
    if let Some(label) = label {
        bar.push(' ');
        bar.push_str(label);
    }
    let arrow = format!("{}▼", " ".repeat(center));
    if display_width(&bar) > width || display_width(&arrow) > width {
        return None;
    }
    Some(vec![vec![Token::Border(bar)], vec![Token::Border(arrow)]])
}

fn render_left_right(graph: &Graph, width: usize) -> Option<Vec<Vec<Token>>> {
    let boxes = graph
        .nodes
        .iter()
        .map(|node| node_box(&node.label, width))
        .collect::<Option<Vec<_>>>()?;
    let connectors = graph
        .nodes
        .windows(2)
        .map(|pair| lr_connector(edge_label_between(graph, &pair[0].id, &pair[1].id)))
        .collect::<Vec<_>>();
    let total_width = boxes.iter().map(|boxed| boxed.width).sum::<usize>()
        + connectors
            .iter()
            .map(|connector| connector.width)
            .sum::<usize>();
    if total_width > width {
        return None;
    }
    let mut rows = vec![Vec::new(), Vec::new(), Vec::new()];
    for (index, boxed) in boxes.iter().enumerate() {
        if index > 0 {
            let spaces = " ".repeat(connectors[index - 1].width);
            rows[0].push(Token::Border(spaces.clone()));
            rows[2].push(Token::Border(spaces));
        }
        rows[0].push(Token::Border(boxed.top.clone()));
        rows[1].push(Token::Border(boxed.middle_before.clone()));
        rows[1].push(Token::Label(boxed.label.clone()));
        rows[1].push(Token::Border(boxed.middle_after.clone()));
        rows[2].push(Token::Border(boxed.bottom.clone()));
        if let Some(connector) = connectors.get(index) {
            rows[1].push(Token::Border(connector.text.clone()));
        }
    }
    Some(rows)
}

struct LrConnector {
    text: String,
    width: usize,
}

fn lr_connector(label: Option<&str>) -> LrConnector {
    match label {
        Some(label) => {
            let text = format!("─ {label} ─▶");
            LrConnector {
                width: display_width(&text),
                text,
            }
        }
        None => LrConnector {
            text: "──▶".to_owned(),
            width: 3,
        },
    }
}

fn edge_label_between<'a>(graph: &'a Graph, from: &str, to: &str) -> Option<&'a str> {
    graph
        .edges
        .iter()
        .find(|edge| edge.from == from && edge.to == to)
        .and_then(|edge| edge.label.as_deref())
}

enum Token {
    Border(String),
    Label(String),
}

impl Token {
    fn text(&self) -> &str {
        match self {
            Self::Border(text) | Self::Label(text) => text,
        }
    }

    fn into_span(self) -> Span<'static> {
        match self {
            Self::Border(text) => Span::styled(text, theme::fg("mdCodeBlockBorder")),
            Self::Label(text) => Span::styled(text, theme::fg("mdCodeBlock")),
        }
    }
}

fn diagram_line(tokens: Vec<Token>) -> Line<'static> {
    let spans = tokens
        .into_iter()
        .filter(|token| !token.text().is_empty())
        .map(Token::into_span)
        .collect::<Vec<_>>();
    Line::from(spans)
}
