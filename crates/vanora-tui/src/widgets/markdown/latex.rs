//! LaTeX rendering for markdown.

use crate::display_width;

/// The characters pi's LaTeX renderer uses to carry a layout node and a protected space.
///
/// An expression renders to one string; the markers in it name the nodes of the private-use
/// plane, so a rendered formula can sit inside a larger expression until the layout resolves it.
const LATEX_LAYOUT_MARKER_START: char = '\u{f0000}';
const LATEX_LAYOUT_MARKER_END: char = '\u{f0001}';
const LATEX_PROTECTED_SPACE: char = '\u{f0002}';
const LATEX_NAMED_OPERATOR_START: char = '\u{f0004}';
const LATEX_NAMED_OPERATOR_END: char = '\u{f0005}';
/// The marker a negative spacing command leaves behind for the caller to trim.
const LATEX_NEGATIVE_SPACE: &str = "\u{0}";
/// The deepest group, command-argument, script, and environment nesting the
/// renderer supports. Real formulas nest far less than this bound, which
/// keeps a pathological expression in untrusted model output from exhausting
/// the thread's stack while the transcript renders it.
const LATEX_MAX_DEPTH: usize = 64;

/// A node pi stacks into rows when the expression does not fit on one line.
enum LatexLayoutNode {
    Fraction {
        numerator: String,
        denominator: String,
    },
    Operator {
        operator: String,
        lower: Option<String>,
        upper: Option<String>,
    },
    Script {
        lower: Option<String>,
        upper: Option<String>,
    },
    Matrix {
        lines: Vec<String>,
        baseline: usize,
    },
}

/// One rendered block: the rows, their painted width, and the first row the expression sits on.
struct LatexLayout {
    lines: Vec<String>,
    width: usize,
    baseline: usize,
}

/// The lower limit style of an operator, which pi brackets inline and subscripts on display.
enum LatexLowerStyle {
    Bracket,
    Script,
}

/// Renders a LaTeX expression the way pi's terminal renderer does.
///
/// Returns `None` for syntax pi does not support, which the caller answers by keeping the source.
pub(super) fn render_latex(source: &str, display: bool) -> Option<String> {
    // Only the parser may write a marker. One in the source would name a layout node of the
    // author's choice, even the node it sits in.
    let markers = LATEX_LAYOUT_MARKER_START..=LATEX_NAMED_OPERATOR_END;
    let characters = source
        .chars()
        .filter(|character| !markers.contains(character))
        .collect::<Vec<_>>();
    let mut nodes = Vec::new();
    let mut depth = LATEX_MAX_DEPTH;
    let mut parser = LatexParser::new(&characters, &mut nodes, display, &mut depth);
    let rendered = parser.render()?;
    if nodes.is_empty() {
        return Some(rendered.replace(LATEX_PROTECTED_SPACE, " "));
    }
    let layout = latex_render_layout(&rendered, &nodes);
    // The layout centers every row, so the shared indentation is what the narrowest row needs.
    let indentation = layout
        .lines
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.chars().count() - line.trim_start().chars().count())
        .min();
    let lines = match indentation {
        Some(indentation) => layout
            .lines
            .iter()
            .map(|line| {
                line.chars()
                    .skip(indentation)
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>(),
        None => vec![String::new(); layout.lines.len()],
    };
    Some(
        lines
            .join("\n")
            .trim_end()
            .replace(LATEX_PROTECTED_SPACE, " "),
    )
}

/// The parser pi runs over an expression, mirroring its command, script, and environment handling.
struct LatexParser<'source, 'nodes> {
    source: &'source [char],
    position: usize,
    nodes: &'nodes mut Vec<LatexLayoutNode>,
    display: bool,
    supported: bool,
    stack_fractions: bool,
    script_depth: usize,
    /// Remaining recursion budget, shared with nested environment parsers so
    /// that nesting through `\begin{...}` bodies cannot reset it.
    depth: &'nodes mut usize,
}

impl<'source, 'nodes> LatexParser<'source, 'nodes> {
    fn new(
        source: &'source [char],
        nodes: &'nodes mut Vec<LatexLayoutNode>,
        display: bool,
        depth: &'nodes mut usize,
    ) -> Self {
        Self {
            source,
            position: 0,
            nodes,
            display,
            supported: true,
            stack_fractions: true,
            script_depth: 0,
            depth,
        }
    }

    /// Take one unit of recursion budget, reporting exhaustion by taking the
    /// unsupported path: the caller then keeps the formula's source text.
    fn enter_nested(&mut self) -> bool {
        if *self.depth == 0 {
            return false;
        }
        *self.depth -= 1;
        true
    }

    fn leave_nested(&mut self) {
        *self.depth += 1;
    }

    fn render(&mut self) -> Option<String> {
        let rendered = self.parse_sequence(None);
        if !self.supported || self.position != self.source.len() {
            return None;
        }
        Some(latex_normalize_output(&rendered))
    }

    fn at(&self, index: usize) -> Option<char> {
        self.source.get(index).copied()
    }

    fn parse_sequence(&mut self, end_character: Option<char>) -> String {
        let mut result = String::new();
        while self.position < self.source.len() {
            // An unsupported construct poisons the whole render, so stop
            // instead of burning CPU on a result `render` will discard. This
            // also keeps a budget-exhausted formula from being re-entered
            // for every remaining token.
            if !self.supported {
                return result;
            }
            let character = self.source[self.position];
            if end_character == Some(character) {
                self.position += 1;
                return result;
            }
            if character == '}' {
                self.supported = false;
                return result;
            }
            if character == '{' {
                self.position += 1;
                if !self.enter_nested() {
                    self.supported = false;
                    return result;
                }
                let inner = self.parse_sequence(Some('}'));
                self.leave_nested();
                result.push_str(&inner);
                continue;
            }
            if character == '\\' {
                let command = self.parse_command();
                if command == LATEX_NEGATIVE_SPACE {
                    result.truncate(result.trim_end().len());
                    if result.ends_with(LATEX_NAMED_OPERATOR_END) {
                        result.pop();
                    }
                } else {
                    result.push_str(&command);
                }
                continue;
            }
            if character == '^' || character == '_' {
                self.position += 1;
                result.truncate(result.trim_end().len());
                let script = self.parse_scripts(character);
                if result.ends_with(LATEX_NAMED_OPERATOR_END) {
                    result.pop();
                    result.push_str(&script);
                    result.push(LATEX_NAMED_OPERATOR_END);
                } else {
                    result.push_str(&script);
                }
                continue;
            }
            if character.is_whitespace() {
                self.parse_whitespace();
                result.push(' ');
                continue;
            }
            if character == '=' || character == '<' || character == '>' {
                result.truncate(result.trim_end().len());
                result.push(' ');
                result.push(character);
                result.push(' ');
                self.position += 1;
                continue;
            }
            if character == '&' {
                self.position += 1;
                continue;
            }
            if character == '~' {
                self.position += 1;
                result.push(' ');
                continue;
            }
            if character == '.'
                && let Some(index) = latex_trailing_layout_marker(&result)
            {
                let mut appended = false;
                if let Some(LatexLayoutNode::Matrix { lines, .. }) = self.nodes.get_mut(index)
                    && let Some(last) = lines.last_mut()
                {
                    last.push(character);
                    appended = true;
                }
                if appended {
                    self.position += 1;
                    continue;
                }
            }
            result.push(character);
            self.position += 1;
        }
        if end_character.is_some() {
            self.supported = false;
        }
        result
    }

    fn parse_scripts(&mut self, initial_marker: char) -> String {
        let mut sub = None;
        let mut sup = None;
        let mut order = Vec::new();
        let first = self.parse_script();
        if initial_marker == '_' {
            sub = Some(first);
        } else {
            sup = Some(first);
        }
        order.push(initial_marker);
        let mut next_position = self.position;
        while self.at(next_position).is_some_and(char::is_whitespace) {
            next_position += 1;
        }
        let next_marker = self.at(next_position);
        if let Some(marker) = next_marker
            && (marker == '^' || marker == '_')
            && marker != initial_marker
        {
            self.position = next_position + 1;
            let value = self.parse_script();
            if marker == '_' {
                sub = Some(value);
            } else {
                sup = Some(value);
            }
            order.push(marker);
        }
        let sub_unicode = sub
            .as_deref()
            .and_then(|value| latex_unicode_script(value, '_'));
        let sup_unicode = sup
            .as_deref()
            .and_then(|value| latex_unicode_script(value, '^'));
        // A script that is a fraction, a layout of its own, or a multi-character word stays inline so
        // the row stays readable; pi only stacks scripts that a Unicode subscript cannot carry.
        let can_use_layout = [sub.as_deref(), sup.as_deref()]
            .into_iter()
            .flatten()
            .all(|value| !latex_script_needs_layout(value));
        let needs_layout = self.display
            && can_use_layout
            && (self.script_depth > 0
                || (sub.is_some() && sub_unicode.is_none())
                || (sup.is_some() && sup_unicode.is_none()));
        if !needs_layout {
            return order
                .into_iter()
                .map(|kind| {
                    if kind == '_' {
                        sub_unicode.clone().unwrap_or_else(|| {
                            latex_format_script(sub.as_deref().unwrap_or_default(), '_')
                        })
                    } else {
                        sup_unicode.clone().unwrap_or_else(|| {
                            latex_format_script(sup.as_deref().unwrap_or_default(), '^')
                        })
                    }
                })
                .collect();
        }
        let index = self.nodes.len();
        self.nodes.push(LatexLayoutNode::Script {
            lower: sub.as_deref().map(latex_normalize_output),
            upper: sup.as_deref().map(latex_normalize_output),
        });
        latex_layout_marker(index)
    }

    fn parse_script(&mut self) -> String {
        self.script_depth += 1;
        let value = self.parse_required_argument(false);
        self.script_depth -= 1;
        value
    }

    fn parse_whitespace(&mut self) {
        while self.at(self.position).is_some_and(char::is_whitespace) {
            self.position += 1;
        }
    }

    fn parse_command(&mut self) -> String {
        self.position += 1;
        if self.position >= self.source.len() {
            self.supported = false;
            return String::new();
        }
        let first = self.source[self.position];
        if first == '\n' || first == '\r' {
            self.position += 1;
            if first == '\r' && self.at(self.position) == Some('\n') {
                self.position += 1;
            }
            return " ".to_owned();
        }
        let command = if first.is_ascii_alphabetic() {
            let start = self.position;
            while self
                .at(self.position)
                .is_some_and(|character| character.is_ascii_alphabetic())
            {
                self.position += 1;
            }
            self.source[start..self.position].iter().collect::<String>()
        } else {
            self.position += 1;
            first.to_string()
        };
        if command == "\\" {
            return "\n".to_owned();
        }
        if LATEX_SPACING_COMMANDS.contains(&command.as_str()) {
            return " ".to_owned();
        }
        if LATEX_NEGATIVE_SPACING_COMMANDS.contains(&command.as_str()) {
            return LATEX_NEGATIVE_SPACE.to_owned();
        }
        if LATEX_FONT_SWITCH_COMMANDS.contains(&command.as_str()) {
            while self.at(self.position).is_some_and(char::is_whitespace) {
                self.position += 1;
            }
            return String::new();
        }
        if LATEX_IGNORED_COMMANDS.contains(&command.as_str()) {
            return String::new();
        }
        if matches!(command.as_str(), "{" | "}" | "$" | "%" | "#" | "_" | "&") {
            return command;
        }
        if command == "|" {
            return "‖".to_owned();
        }
        if command == "not" {
            let value = self.parse_required_argument(false).trim().to_owned();
            let mut characters = value.chars();
            if let (Some(only), None) = (characters.next(), characters.next())
                && let Some(negated) = latex_negated_symbol(only)
            {
                return format!(" {negated} ");
            }
            let mut characters = value.chars();
            // A stroke through a stacked value would tear its marker apart.
            let Some(first) = characters
                .next()
                .filter(|first| *first != LATEX_LAYOUT_MARKER_START)
            else {
                self.supported = false;
                return String::new();
            };
            let rest = characters.collect::<String>();
            return format!(" {first}\u{338}{rest} ");
        }
        if LATEX_LIMIT_OPERATORS.contains(&command.as_str()) {
            return self.parse_operator(&command, LatexLowerStyle::Bracket, true, true);
        }
        if let Some(symbol) = latex_symbol(&command) {
            if LATEX_DISPLAY_LIMIT_SYMBOLS.contains(&command.as_str()) {
                return self.parse_operator(symbol, LatexLowerStyle::Script, true, false);
            }
            if command == "cdot"
                || command == "times"
                || LATEX_RELATION_COMMANDS.contains(&command.as_str())
            {
                return format!(" {symbol} ");
            }
            return symbol.to_owned();
        }
        if LATEX_NAMED_OPERATORS.contains(&command.as_str()) {
            return format!("{LATEX_NAMED_OPERATOR_START}{command}{LATEX_NAMED_OPERATOR_END}");
        }
        if LATEX_SIZE_COMMANDS.contains(&command.as_str()) {
            return String::new();
        }
        if matches!(command.as_str(), "left" | "middle" | "right") {
            if self.at(self.position) == Some('.') {
                self.position += 1;
            }
            return String::new();
        }
        if matches!(command.as_str(), "frac" | "dfrac" | "tfrac") {
            let should_stack = self.display && self.stack_fractions && command != "tfrac";
            let numerator = self.parse_required_argument(!should_stack);
            let denominator = self.parse_required_argument(!should_stack);
            if should_stack {
                let index = self.nodes.len();
                self.nodes.push(LatexLayoutNode::Fraction {
                    numerator: latex_normalize_output(&numerator),
                    denominator: latex_normalize_output(&denominator),
                });
                return latex_layout_marker(index);
            }
            return latex_format_fraction(&numerator, &denominator);
        }
        if command == "sqrt" {
            let degree = self
                .parse_optional_argument()
                .map(|value| value.trim().to_owned());
            let value = self.parse_required_argument(true);
            return match degree.as_deref() {
                None | Some("2") => latex_format_root(&value, '√'),
                Some("3") => latex_format_root(&value, '∛'),
                Some("4") => latex_format_root(&value, '∜'),
                Some(degree) => format!(
                    "{}{}",
                    latex_format_script(degree, '^'),
                    latex_format_root(&value, '√')
                ),
            };
        }
        if command == "boxed" || command == "fbox" {
            return format!("[{}]", self.parse_required_argument(true).trim());
        }
        if matches!(command.as_str(), "binom" | "dbinom" | "tbinom") {
            let upper = self.parse_required_argument(true);
            let lower = self.parse_required_argument(true);
            return format!("({upper} choose {lower})");
        }
        if let Some(accent) = latex_accent_mark(&command) {
            let value = self.parse_required_argument(true);
            return if value.chars().count() == 1 {
                format!("{value}{accent}")
            } else {
                format!("{command}({value})")
            };
        }
        if command == "mathbb" {
            let value = self.parse_required_argument(true);
            return value
                .chars()
                .map(|character| latex_blackboard(character).unwrap_or(character))
                .collect();
        }
        if command == "operatorname" {
            let starred = self.at(self.position) == Some('*');
            if starred {
                self.position += 1;
            }
            let operator = latex_normalize_output(&self.parse_required_argument(true))
                .trim()
                .to_owned();
            return self.parse_operator(&operator, LatexLowerStyle::Bracket, starred, true);
        }
        if command == "mod" || command == "bmod" {
            return " mod ".to_owned();
        }
        if command == "pmod" || command == "pod" {
            let value = self.parse_required_argument(true).trim().to_owned();
            return if command == "pmod" {
                format!(" (mod {value})")
            } else {
                format!(" ({value})")
            };
        }
        if command == "overset" || command == "stackrel" {
            let upper = self.parse_required_argument(true);
            let value = self.parse_required_argument(true).trim().to_owned();
            return format!("{value}{}", latex_format_script(&upper, '^'));
        }
        if command == "underset" {
            let lower = self.parse_required_argument(true);
            let value = self.parse_required_argument(true).trim().to_owned();
            return format!("{value}{}", latex_format_script(&lower, '_'));
        }
        if LATEX_PLAIN_WRAPPERS.contains(&command.as_str()) {
            let value = self.parse_required_argument(true);
            // `\text` and `\mbox` keep their spacing; the font wrappers only carry their content.
            return if command.starts_with("text") || command == "mbox" {
                value
            } else {
                value.trim().to_owned()
            };
        }
        if command == "begin" {
            return self.parse_environment();
        }
        if command == "end" {
            self.supported = false;
            return String::new();
        }
        self.supported = false;
        format!("\\{command}")
    }

    fn parse_operator(
        &mut self,
        operator: &str,
        inline_lower_style: LatexLowerStyle,
        display_limits: bool,
        spaced: bool,
    ) -> String {
        let mut use_display_limits = display_limits;
        let mut modifier_position = self.position;
        while self
            .at(modifier_position)
            .is_some_and(|character| character == ' ' || character == '\t')
        {
            modifier_position += 1;
        }
        if let Some(modifier) = self.parse_limits_modifier(modifier_position) {
            use_display_limits = modifier.0;
            self.position = modifier.1;
        }
        let mut lower = None;
        let mut upper = None;
        loop {
            let mut script_position = self.position;
            while self
                .at(script_position)
                .is_some_and(|character| character == ' ' || character == '\t')
            {
                script_position += 1;
            }
            match self.at(script_position) {
                Some('_') | Some('^') => {}
                _ => break,
            }
            let kind = self.source[script_position];
            self.position = script_position + 1;
            let value =
                latex_normalize_output(&self.parse_required_argument(false)).replace(' ', "");
            if kind == '_' {
                if lower.is_some() {
                    self.supported = false;
                }
                lower = Some(value);
            } else {
                if upper.is_some() {
                    self.supported = false;
                }
                upper = Some(value);
            }
        }
        if self.display && use_display_limits && (lower.is_some() || upper.is_some()) {
            let index = self.nodes.len();
            self.nodes.push(LatexLayoutNode::Operator {
                operator: operator.to_owned(),
                lower,
                upper,
            });
            return latex_layout_marker(index);
        }
        let mut rendered = operator.to_owned();
        if let Some(lower) = &lower {
            rendered.push_str(&match inline_lower_style {
                LatexLowerStyle::Bracket => format!("[{lower}]"),
                LatexLowerStyle::Script => latex_format_script(lower, '_'),
            });
        }
        if let Some(upper) = &upper {
            rendered.push_str(&latex_format_script(upper, '^'));
        }
        if spaced {
            format!(" {rendered} ")
        } else {
            rendered
        }
    }

    /// The `\limits` or `\nolimits` modifier at `position`, and the position after it.
    fn parse_limits_modifier(&self, position: usize) -> Option<(bool, usize)> {
        for (name, display) in [("limits", true), ("nolimits", false)] {
            let rest = self.remaining_from(position);
            let Some(after) = rest.strip_prefix('\\')?.strip_prefix(name) else {
                continue;
            };
            if !after.starts_with(|character: char| character.is_ascii_alphabetic()) {
                return Some((display, position + 1 + name.len()));
            }
        }
        None
    }

    fn remaining_from(&self, position: usize) -> String {
        self.source[position.min(self.source.len())..]
            .iter()
            .collect()
    }

    fn parse_required_argument(&mut self, stack_fractions: bool) -> String {
        let previous = self.stack_fractions;
        self.stack_fractions = previous && stack_fractions;
        if !self.enter_nested() {
            self.supported = false;
            return String::new();
        }
        let value = self.parse_required_argument_value();
        self.leave_nested();
        self.stack_fractions = previous;
        value
    }

    fn parse_required_argument_value(&mut self) -> String {
        while self.at(self.position).is_some_and(char::is_whitespace) {
            self.position += 1;
        }
        let Some(character) = self.at(self.position) else {
            self.supported = false;
            return String::new();
        };
        if character == '{' {
            self.position += 1;
            return self.parse_sequence(Some('}'));
        }
        if character == '\\' {
            return self.parse_command();
        }
        self.position += 1;
        character.to_string()
    }

    fn parse_optional_argument(&mut self) -> Option<String> {
        while self
            .at(self.position)
            .is_some_and(|character| character == ' ' || character == '\t')
        {
            self.position += 1;
        }
        if self.at(self.position) != Some('[') {
            return None;
        }
        let end = (self.position + 1..self.source.len()).find(|index| self.source[*index] == ']');
        let Some(end) = end else {
            self.supported = false;
            return None;
        };
        let value = self.source[self.position + 1..end]
            .iter()
            .collect::<String>();
        self.position = end + 1;
        Some(self.render_nested(&value, true))
    }

    fn read_raw_group(&mut self) -> Option<String> {
        while self
            .at(self.position)
            .is_some_and(|character| character == ' ' || character == '\t')
        {
            self.position += 1;
        }
        if self.at(self.position) != Some('{') {
            self.supported = false;
            return None;
        }
        self.position += 1;
        let start = self.position;
        let mut depth = 1;
        while self.position < self.source.len() {
            let character = self.source[self.position];
            if character == '\\' {
                self.position += 2;
                continue;
            }
            if character == '{' {
                depth += 1;
            }
            if character == '}' {
                depth -= 1;
            }
            if depth == 0 {
                let value = self.source[start..self.position].iter().collect::<String>();
                self.position += 1;
                return Some(value);
            }
            self.position += 1;
        }
        self.supported = false;
        None
    }

    fn render_nested(&mut self, source: &str, stack_fractions: bool) -> String {
        let display = self.display && stack_fractions;
        let characters = source.chars().collect::<Vec<_>>();
        if !self.enter_nested() {
            self.supported = false;
            return source.to_owned();
        }
        let mut nested = LatexParser::new(&characters, &mut *self.nodes, display, &mut *self.depth);
        let rendered = nested.render();
        self.leave_nested();
        match rendered {
            Some(rendered) => rendered,
            None => {
                self.supported = false;
                source.to_owned()
            }
        }
    }

    fn parse_environment(&mut self) -> String {
        let Some(environment) = self.read_raw_group() else {
            return String::new();
        };
        let end_marker = format!("\\end{{{environment}}}");
        let marker = end_marker.chars().collect::<Vec<_>>();
        let end = (self.position..self.source.len())
            .find(|start| self.source[*start..].starts_with(&marker));
        let Some(end) = end else {
            self.supported = false;
            return String::new();
        };
        let body = self.source[self.position..end].iter().collect::<String>();
        self.position = end + marker.len();
        if matches!(
            environment.as_str(),
            "equation" | "equation*" | "displaymath"
        ) {
            return self.render_nested(&body, true).trim().to_owned();
        }
        if matches!(
            environment.as_str(),
            "aligned"
                | "align"
                | "align*"
                | "alignedat"
                | "alignat"
                | "alignat*"
                | "gather"
                | "gathered"
                | "multline"
                | "multline*"
                | "split"
        ) {
            let aligned_at = matches!(environment.as_str(), "alignedat" | "alignat" | "alignat*");
            let aligned_body = if aligned_at {
                latex_strip_leading_group(&body)
            } else {
                body
            };
            let rows = latex_split_environment_rows(&aligned_body)
                .iter()
                .map(|row| {
                    let cells = row.split('&').collect::<Vec<_>>();
                    let source = if aligned_at {
                        let mut parts = Vec::new();
                        let mut index = 0;
                        while index < cells.len() {
                            let end = (index + 2).min(cells.len());
                            parts.push(cells[index..end].join(""));
                            index += 2;
                        }
                        parts.join(" ")
                    } else {
                        cells.join("")
                    };
                    self.render_nested(&source, true).trim().to_owned()
                })
                .filter(|row| !row.is_empty())
                .collect::<Vec<_>>();
            return rows.join("\n");
        }
        if matches!(environment.as_str(), "cases" | "cases*") {
            return self.parse_cases(&body);
        }
        if matches!(
            environment.as_str(),
            "array"
                | "matrix"
                | "smallmatrix"
                | "pmatrix"
                | "bmatrix"
                | "Bmatrix"
                | "vmatrix"
                | "Vmatrix"
        ) {
            let matrix_body = if environment == "array" {
                latex_strip_leading_group(&body)
            } else {
                body
            };
            return self.parse_matrix(&environment, &matrix_body);
        }
        self.supported = false;
        body
    }

    fn parse_cases(&mut self, body: &str) -> String {
        let rows = latex_split_environment_rows(body)
            .iter()
            .map(|row| {
                row.split('&')
                    .map(|cell| self.render_nested(cell, false).trim().to_owned())
                    .collect::<Vec<_>>()
            })
            .filter(|row| row.iter().any(|cell| !cell.is_empty()))
            .collect::<Vec<_>>();
        let values = rows
            .iter()
            .map(|row| latex_strip_trailing_comma(row.first().map_or("", String::as_str)))
            .collect::<Vec<_>>();
        let value_width = values
            .iter()
            .map(|value| display_width(value))
            .max()
            .unwrap_or(0);
        let contents = rows
            .iter()
            .enumerate()
            .map(|(index, row)| {
                let value = &values[index];
                let condition = row.get(1).map_or("", String::as_str);
                if condition.is_empty() {
                    return value.clone();
                }
                let prefix = if latex_cases_condition_prefix(condition) {
                    " "
                } else {
                    " if "
                };
                format!(
                    "{value}{}{prefix}{condition}",
                    LATEX_PROTECTED_SPACE
                        .to_string()
                        .repeat(value_width.saturating_sub(display_width(value)))
                )
            })
            .collect::<Vec<_>>();
        if contents.len() <= 1 {
            return contents
                .first()
                .map_or_else(String::new, |content| format!("⎧ {content}"));
        }
        let middle = contents.len() / 2;
        let mut visual_rows = contents
            .iter()
            .map(|content| Some(content.clone()))
            .collect::<Vec<_>>();
        if contents.len() % 2 == 0 {
            visual_rows.insert(middle, None);
        }
        let count = visual_rows.len();
        let lines = visual_rows
            .into_iter()
            .enumerate()
            .map(|(index, content)| {
                let delimiter = if index == 0 {
                    "⎧"
                } else if index + 1 == count {
                    "⎩"
                } else {
                    "⎨"
                };
                match content {
                    Some(content) => format!("{delimiter} {content}"),
                    None => delimiter.to_owned(),
                }
            })
            .collect::<Vec<_>>();
        let index = self.nodes.len();
        self.nodes.push(LatexLayoutNode::Matrix {
            lines,
            baseline: middle,
        });
        latex_layout_marker(index)
    }

    fn parse_matrix(&mut self, environment: &str, body: &str) -> String {
        let matrix = latex_split_environment_rows(body)
            .iter()
            .map(|row| {
                row.split('&')
                    .map(|cell| self.render_nested(cell, false).trim().to_owned())
                    .collect::<Vec<_>>()
            })
            .filter(|row| row.iter().any(|cell| !cell.is_empty()))
            .collect::<Vec<_>>();
        let column_count = matrix.iter().map(Vec::len).max().unwrap_or(0);
        let column_widths = (0..column_count)
            .map(|column| {
                matrix
                    .iter()
                    .map(|row| display_width(row.get(column).map_or("", String::as_str)))
                    .max()
                    .unwrap_or(0)
            })
            .collect::<Vec<_>>();
        let rows = matrix
            .iter()
            .map(|row| {
                (0..column_count)
                    .map(|column| {
                        let cell = row.get(column).map_or("", String::as_str);
                        format!(
                            "{cell}{}",
                            LATEX_PROTECTED_SPACE
                                .to_string()
                                .repeat(column_widths[column].saturating_sub(display_width(cell)))
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(" │ ")
            })
            .collect::<Vec<_>>();
        let lines = if matches!(environment, "array" | "matrix" | "smallmatrix") {
            rows
        } else {
            let Some(delimiters) = latex_matrix_delimiters(environment) else {
                self.supported = false;
                return rows.join("\n");
            };
            rows.iter()
                .enumerate()
                .map(|(index, row)| {
                    let count = rows.len();
                    let (left, right) = if index == 0 {
                        (delimiters[0], delimiters[1])
                    } else if index + 1 == count {
                        (delimiters[4], delimiters[5])
                    } else {
                        (delimiters[2], delimiters[3])
                    };
                    format!("{left} {row} {right}")
                })
                .collect::<Vec<_>>()
        };
        if lines.len() <= 1 {
            return lines.first().cloned().unwrap_or_default();
        }
        let index = self.nodes.len();
        self.nodes
            .push(LatexLayoutNode::Matrix { lines, baseline: 0 });
        latex_layout_marker(index)
    }
}

/// The delimiters a matrix environment wraps its rows in.
fn latex_matrix_delimiters(environment: &str) -> Option<[&'static str; 6]> {
    Some(match environment {
        "pmatrix" => ["⎛", "⎞", "⎜", "⎟", "⎝", "⎠"],
        "bmatrix" => ["⎡", "⎤", "⎢", "⎥", "⎣", "⎦"],
        "Bmatrix" => ["⎧", "⎫", "⎨", "⎬", "⎩", "⎭"],
        "vmatrix" => ["│", "│", "│", "│", "│", "│"],
        "Vmatrix" => ["║", "║", "║", "║", "║", "║"],
        _ => return None,
    })
}

fn latex_layout_marker(index: usize) -> String {
    format!("{LATEX_LAYOUT_MARKER_START}{index}{LATEX_LAYOUT_MARKER_END}")
}

/// The index of the layout node a rendered value ends with, if it ends with a marker.
fn latex_trailing_layout_marker(value: &str) -> Option<usize> {
    let rest = value.strip_suffix(LATEX_LAYOUT_MARKER_END)?;
    let start = rest.rfind(LATEX_LAYOUT_MARKER_START)?;
    rest[start + LATEX_LAYOUT_MARKER_START.len_utf8()..]
        .parse()
        .ok()
}

/// The layout markers in one rendered row, with the byte range each marker spans.
fn latex_layout_markers(line: &str) -> Vec<(usize, usize, usize)> {
    let mut markers = Vec::new();
    let mut cursor = 0;
    while let Some(offset) = line[cursor..].find(LATEX_LAYOUT_MARKER_START) {
        let start = cursor + offset;
        let digits_start = start + LATEX_LAYOUT_MARKER_START.len_utf8();
        let Some(end_offset) = line[digits_start..].find(LATEX_LAYOUT_MARKER_END) else {
            break;
        };
        let digits_end = digits_start + end_offset;
        let end = digits_end + LATEX_LAYOUT_MARKER_END.len_utf8();
        if let Ok(index) = line[digits_start..digits_end].parse::<usize>() {
            markers.push((start, end, index));
        }
        cursor = end;
    }
    markers
}

/// Stacks the layout nodes a rendered formula refers to into rows.
fn latex_render_layout(source: &str, nodes: &[LatexLayoutNode]) -> LatexLayout {
    let mut rendered_lines = Vec::new();
    let mut first_baseline = 0;
    for (line_index, source_line) in source.split('\n').enumerate() {
        let mut layouts = Vec::new();
        let mut position = 0;
        let mut previous: Option<&LatexLayoutNode> = None;
        for (start, end, index) in latex_layout_markers(source_line) {
            let Some(node) = nodes.get(index) else {
                continue;
            };
            if start > position {
                let sliced = &source_line[position..start];
                let trimmed = if previous.is_some() {
                    sliced.trim_start()
                } else {
                    sliced
                }
                .trim_end();
                let preserve_leading_space =
                    matches!(previous, Some(LatexLayoutNode::Matrix { .. }))
                        && sliced.starts_with(char::is_whitespace);
                let preserve_trailing_space = matches!(node, LatexLayoutNode::Matrix { .. })
                    && sliced.ends_with(char::is_whitespace);
                let text = if !trimmed.is_empty() {
                    format!(
                        "{}{trimmed}{}",
                        if preserve_leading_space { " " } else { "" },
                        if preserve_trailing_space { " " } else { "" }
                    )
                } else if preserve_leading_space || preserve_trailing_space {
                    " ".to_owned()
                } else {
                    String::new()
                };
                layouts.push(LatexLayout {
                    width: display_width(&text),
                    lines: vec![text],
                    baseline: 0,
                });
            }
            // A node only holds markers of nodes that were parsed before it. Handing down no others
            // bounds the recursion.
            layouts.push(latex_node_layout(node, &nodes[..index]));
            position = end;
            previous = Some(node);
        }
        if position < source_line.len() {
            let sliced = &source_line[position..];
            let trimmed = if previous.is_some() {
                sliced.trim_start()
            } else {
                sliced
            };
            let text = if matches!(previous, Some(LatexLayoutNode::Matrix { .. }))
                && sliced.starts_with(char::is_whitespace)
            {
                format!(" {trimmed}")
            } else {
                trimmed.to_owned()
            };
            layouts.push(LatexLayout {
                width: display_width(&text),
                lines: vec![text],
                baseline: 0,
            });
        }
        let line_layout = latex_join_layouts(&layouts);
        if line_index == 0 {
            first_baseline = line_layout.baseline;
        }
        rendered_lines.extend(line_layout.lines);
    }
    LatexLayout {
        width: rendered_lines
            .iter()
            .map(|line| display_width(line))
            .max()
            .unwrap_or(0),
        lines: rendered_lines,
        baseline: first_baseline,
    }
}

fn latex_node_layout(node: &LatexLayoutNode, nodes: &[LatexLayoutNode]) -> LatexLayout {
    match node {
        LatexLayoutNode::Fraction {
            numerator,
            denominator,
        } => {
            let numerator = latex_render_layout(numerator, nodes);
            let denominator = latex_render_layout(denominator, nodes);
            let content_width = numerator.width.max(denominator.width).max(1);
            let width = content_width + 2;
            let mut lines = numerator
                .lines
                .iter()
                .map(|line| latex_pad_layout_line(line, width, true))
                .collect::<Vec<_>>();
            lines.push(format!(" {} ", "─".repeat(content_width)));
            lines.extend(
                denominator
                    .lines
                    .iter()
                    .map(|line| latex_pad_layout_line(line, width, true)),
            );
            LatexLayout {
                lines,
                width,
                baseline: numerator.lines.len(),
            }
        }
        LatexLayoutNode::Operator {
            operator,
            lower,
            upper,
        } => {
            let operator = latex_render_layout(operator, nodes);
            let upper = upper
                .as_deref()
                .map(|upper| latex_render_layout(upper, nodes));
            let lower = lower
                .as_deref()
                .map(|lower| latex_render_layout(lower, nodes));
            let content_width = operator
                .width
                .max(upper.as_ref().map_or(0, |upper| upper.width))
                .max(lower.as_ref().map_or(0, |lower| lower.width));
            let upper_rows = upper.as_ref().map_or(0, |upper| upper.lines.len());
            let baseline = upper_rows + operator.baseline;
            let lines = upper
                .iter()
                .chain([&operator])
                .chain(&lower)
                .flat_map(|part| {
                    // The rows of one part keep their columns, so they are centered as a block.
                    part.lines.iter().map(move |line| {
                        let line = latex_pad_layout_line(line, part.width, false);
                        format!("{} ", latex_pad_layout_line(&line, content_width, true))
                    })
                })
                .collect();
            LatexLayout {
                lines,
                width: content_width + 1,
                baseline,
            }
        }
        LatexLayoutNode::Script { lower, upper } => {
            let upper = upper
                .as_deref()
                .map(|upper| latex_render_layout(upper, nodes));
            let lower = lower
                .as_deref()
                .map(|lower| latex_render_layout(lower, nodes));
            let width = upper
                .as_ref()
                .map_or(0, |upper| upper.width)
                .max(lower.as_ref().map_or(0, |lower| lower.width));
            let mut lines = Vec::new();
            if let Some(upper) = &upper {
                lines.extend(
                    upper
                        .lines
                        .iter()
                        .map(|line| latex_pad_layout_line(line, width, false)),
                );
            }
            lines.push(" ".repeat(width));
            if let Some(lower) = &lower {
                lines.extend(
                    lower
                        .lines
                        .iter()
                        .map(|line| latex_pad_layout_line(line, width, false)),
                );
            }
            LatexLayout {
                lines,
                width,
                baseline: upper.as_ref().map_or(0, |upper| upper.lines.len()),
            }
        }
        LatexLayoutNode::Matrix { lines, baseline } => {
            let width = lines
                .iter()
                .map(|line| display_width(line))
                .max()
                .unwrap_or(0);
            LatexLayout {
                lines: lines
                    .iter()
                    .map(|line| latex_pad_layout_line(line, width, false))
                    .collect(),
                width,
                baseline: *baseline,
            }
        }
    }
}

fn latex_pad_layout_line(line: &str, width: usize, centered: bool) -> String {
    let padding = width.saturating_sub(display_width(line));
    let left = if centered { padding / 2 } else { 0 };
    format!("{}{line}{}", " ".repeat(left), " ".repeat(padding - left))
}

/// Places layouts side by side on the shared baseline, which is how a row of nodes becomes rows.
fn latex_join_layouts(layouts: &[LatexLayout]) -> LatexLayout {
    if layouts.is_empty() {
        return LatexLayout {
            lines: vec![String::new()],
            width: 0,
            baseline: 0,
        };
    }
    let baseline = layouts
        .iter()
        .map(|layout| layout.baseline)
        .max()
        .unwrap_or(0);
    let below = layouts
        .iter()
        .map(|layout| layout.lines.len().saturating_sub(layout.baseline + 1))
        .max()
        .unwrap_or(0);
    let mut lines = Vec::new();
    for row in 0..=baseline + below {
        let mut line = String::new();
        for layout in layouts {
            let source_row = row as isize - baseline as isize + layout.baseline as isize;
            if source_row >= 0 && (source_row as usize) < layout.lines.len() {
                let source_line = &layout.lines[source_row as usize];
                line.push_str(&latex_pad_layout_line(source_line, layout.width, false));
            } else {
                line.push_str(&" ".repeat(layout.width));
            }
        }
        lines.push(line.trim_end().to_owned());
    }
    LatexLayout {
        lines,
        width: layouts.iter().map(|layout| layout.width).sum(),
        baseline,
    }
}

fn latex_normalize_script_value(value: &str) -> String {
    let mut output = String::new();
    let mut characters = value.trim().chars().peekable();
    while let Some(character) = characters.next() {
        if matches!(character, '=' | '+' | '-') {
            output.truncate(output.trim_end().len());
            output.push(character);
            while characters.peek().is_some_and(|next| next.is_whitespace()) {
                characters.next();
            }
        } else {
            output.push(character);
        }
    }
    output
}

/// The Unicode form of a script, when every character of it sits on the same baseline.
fn latex_unicode_script(value: &str, kind: char) -> Option<String> {
    latex_normalize_script_value(value)
        .chars()
        .map(|character| {
            if kind == '_' {
                latex_subscript(character)
            } else {
                latex_superscript(character)
            }
        })
        .collect()
}

fn latex_format_script(value: &str, kind: char) -> String {
    let value = latex_normalize_script_value(value);
    if let Some(unicode) = latex_unicode_script(&value, kind) {
        return unicode;
    }
    let prefix = if kind == '_' { "_" } else { "^" };
    let single_character = value.chars().count() == 1;
    let short_word = kind == '_'
        && !value.is_empty()
        && value
            .chars()
            .all(|character| character.is_ascii_alphabetic());
    if single_character || short_word {
        format!("{prefix}{value}")
    } else {
        format!("{prefix}({value})")
    }
}

/// Whether a script cannot be stacked because it already carries a layout or reads as a word.
fn latex_script_needs_layout(value: &str) -> bool {
    value.contains('/')
        || (!value.contains(LATEX_LAYOUT_MARKER_START)
            && value.chars().count() > 1
            && !value.chars().any(|character| {
                character.is_ascii_uppercase() || character == '*' || character == '∗'
            }))
}

fn latex_format_fraction(numerator: &str, denominator: &str) -> String {
    let numerator = numerator.trim();
    let denominator = denominator.trim();
    let simple_numerator = !numerator.is_empty()
        && numerator
            .chars()
            .all(|character| character.is_alphanumeric() || character == '.');
    let simple_denominator = (!denominator.is_empty()
        && denominator
            .chars()
            .all(|character| character.is_numeric() || character == '.'))
        || denominator.chars().count() == 1;
    let numerator = if simple_numerator {
        numerator.to_owned()
    } else {
        format!("({numerator})")
    };
    let denominator = if simple_denominator {
        denominator.to_owned()
    } else {
        format!("({denominator})")
    };
    format!("{numerator}/{denominator}")
}

fn latex_format_root(value: &str, symbol: char) -> String {
    let value = value.trim();
    let simple = !value.is_empty()
        && value
            .chars()
            .all(|character| character.is_alphanumeric() || character == '.');
    if simple {
        format!("{symbol}{value}")
    } else {
        format!("{symbol}({value})")
    }
}

/// Collapses a rendered expression to the spacing and rows pi paints.
fn latex_normalize_output(value: &str) -> String {
    let characters = value.chars().collect::<Vec<_>>();
    let mut output = String::with_capacity(value.len());
    for (index, character) in characters.iter().copied().enumerate() {
        if character == LATEX_NAMED_OPERATOR_START {
            let previous = output.chars().next_back();
            if previous.is_some_and(|previous| {
                previous.is_alphanumeric()
                    || matches!(previous, ')' | '}' | LATEX_LAYOUT_MARKER_END)
            }) {
                output.push(' ');
            }
            continue;
        }
        if character == LATEX_NAMED_OPERATOR_END {
            let next = characters.get(index + 1).copied();
            if next.is_some_and(|next| {
                next.is_alphanumeric() || next == '√' || next == LATEX_LAYOUT_MARKER_START
            }) {
                output.push(' ');
            }
            continue;
        }
        output.push(character);
    }
    let lines = output
        .split('\n')
        .map(|line| {
            let mut collapsed = String::with_capacity(line.len());
            let mut in_run = false;
            for character in line.chars() {
                if character == ' ' || character == '\t' {
                    if !in_run {
                        collapsed.push(' ');
                    }
                    in_run = true;
                } else {
                    collapsed.push(character);
                    in_run = false;
                }
            }
            collapsed.trim().to_owned()
        })
        .collect::<Vec<_>>();
    let count = lines.len();
    lines
        .iter()
        .enumerate()
        .filter(|(index, line)| !line.is_empty() || (*index > 0 && index + 1 < count))
        .map(|(_, line)| line.as_str())
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_owned()
}

fn latex_strip_leading_group(body: &str) -> String {
    let trimmed = body.trim_start();
    if let Some(rest) = trimmed.strip_prefix('{')
        && let Some(end) = rest.find('}')
    {
        return rest[end + 1..].to_owned();
    }
    body.to_owned()
}

fn latex_strip_trailing_comma(value: &str) -> String {
    match value.trim_end().strip_suffix(',') {
        Some(rest) => rest.to_owned(),
        None => value.to_owned(),
    }
}

fn latex_cases_condition_prefix(condition: &str) -> bool {
    let lowercase = condition.to_lowercase();
    ["if", "when", "for", "otherwise"].iter().any(|prefix| {
        lowercase.starts_with(prefix)
            && !lowercase[prefix.len()..]
                .chars()
                .next()
                .is_some_and(|character| character.is_alphanumeric() || character == '_')
    })
}

/// Splits an environment body at the `\\` row separators, dropping an optional `[..]` spacing.
fn latex_split_environment_rows(body: &str) -> Vec<String> {
    let characters = body.chars().collect::<Vec<_>>();
    let mut rows = Vec::new();
    let mut current = String::new();
    let mut index = 0;
    while index < characters.len() {
        if characters[index] == '\\' && characters.get(index + 1) == Some(&'\\') {
            let mut end = index + 2;
            if characters.get(end) == Some(&'[') {
                let mut cursor = end + 1;
                let mut close = None;
                while cursor < characters.len() {
                    let character = characters[cursor];
                    if character == ']' {
                        close = Some(cursor);
                        break;
                    }
                    if character == '\n' {
                        break;
                    }
                    cursor += 1;
                }
                if let Some(close) = close {
                    end = close + 1;
                }
            }
            rows.push(std::mem::take(&mut current));
            index = end;
            continue;
        }
        current.push(characters[index]);
        index += 1;
    }
    rows.push(current);
    rows
}

/// Whether display math would swallow a table that starts inside it.
#[cfg(test)]
fn latex_contains_table_start(source: &str) -> bool {
    let lines = source.split('\n').collect::<Vec<_>>();
    for index in 0..lines.len().saturating_sub(1) {
        let delimiter_row = lines[index + 1];
        if (delimiter_row.contains('|') || lines[index].contains('|'))
            && is_latex_table_delimiter_row(delimiter_row)
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
fn is_latex_table_delimiter_row(line: &str) -> bool {
    let indentation = line.bytes().take_while(|byte| *byte == b' ').count();
    if indentation > 3 {
        return false;
    }
    let bytes = line.as_bytes();
    let mut index = indentation;
    if bytes.get(index) == Some(&b'|') {
        index += 1;
    }
    loop {
        while matches!(bytes.get(index), Some(&b' ' | &b'\t')) {
            index += 1;
        }
        if bytes.get(index) == Some(&b':') {
            index += 1;
        }
        let dashes = index;
        while bytes.get(index) == Some(&b'-') {
            index += 1;
        }
        if index == dashes {
            return false;
        }
        if bytes.get(index) == Some(&b':') {
            index += 1;
        }
        while matches!(bytes.get(index), Some(&b' ' | &b'\t')) {
            index += 1;
        }
        match bytes.get(index) {
            None => return true,
            Some(b'|') => {
                index += 1;
                if bytes[index..]
                    .iter()
                    .all(|byte| *byte == b' ' || *byte == b'\t')
                {
                    return true;
                }
            }
            Some(_) => return false,
        }
    }
}

/// The TeX commands pi treats as math when a dollar sign is still open at the end of a segment.
#[cfg(test)]
fn latex_looks_like_pending_math(value: &str) -> bool {
    let mut characters = value.chars().peekable();
    while let Some(character) = characters.next() {
        if character == '\\'
            && characters
                .peek()
                .is_some_and(|next| next.is_ascii_alphabetic())
        {
            return true;
        }
        if matches!(
            character,
            '_' | '^'
                | '='
                | '+'
                | '*'
                | '/'
                | '<'
                | '>'
                | '('
                | ')'
                | '['
                | ']'
                | '|'
                | '±'
                | '≤'
                | '≥'
                | '≠'
                | '≈'
                | '∈'
                | '→'
                | '⇒'
                | '∞'
                | '∫'
                | '∑'
                | '√'
                | '-'
        ) {
            return true;
        }
    }
    false
}

/// pi keeps `$NAME$word` as text so shell variables and identifiers are not read as math.
#[cfg(test)]
fn latex_is_upper_identifier(value: &str) -> bool {
    let characters = value.chars().collect::<Vec<_>>();
    let Some(first) = characters.first() else {
        return false;
    };
    if !(first.is_ascii_uppercase() || *first == '_') {
        return false;
    }
    let mut index = 1;
    while index < characters.len()
        && (characters[index].is_ascii_uppercase()
            || characters[index].is_ascii_digit()
            || characters[index] == '_')
    {
        index += 1;
    }
    if index == characters.len() {
        return true;
    }
    index + 1 == characters.len()
        && !(characters[index].is_ascii_alphanumeric()
            || characters[index] == '_'
            || characters[index].is_ascii_whitespace())
}

#[cfg(test)]
fn latex_starts_identifier(value: &str) -> bool {
    value
        .chars()
        .next()
        .is_some_and(|character| character.is_ascii_alphabetic() || character == '_')
}

#[cfg(test)]
fn latex_is_escaped(text: &str, index: usize) -> bool {
    let mut backslashes = 0;
    for character in text[..index].chars().rev() {
        if character != '\\' {
            break;
        }
        backslashes += 1;
    }
    backslashes % 2 == 1
}

/// One inline LaTeX token pi's tokenizer recognizes.
#[cfg(test)]
pub(super) enum LatexSpan<'a> {
    /// A closed formula, rendered unless the renderer rejects it.
    Formula { end: usize, source: &'a str },
    /// A formula still open at the end of the segment, which pi passes through unchanged.
    Literal { end: usize },
}

/// The inline LaTeX token at `start`, following pi's delimiters and its dollar-sign guards.
#[cfg(test)]
pub(super) fn parse_latex_span(text: &str, start: usize) -> Option<LatexSpan<'_>> {
    let rest = &text[start..];
    let (opening, closing) = if rest.starts_with("$$") {
        ("$$", "$$")
    } else if rest.starts_with("\\(") {
        ("\\(", "\\)")
    } else if rest.starts_with("\\[") {
        ("\\[", "\\]")
    } else if rest.starts_with('$')
        && rest[1..]
            .chars()
            .next()
            .is_some_and(|character| !character.is_whitespace())
    {
        ("$", "$")
    } else {
        return None;
    };
    let content_start = start + opening.len();
    let mut search = content_start;
    let mut closing_start = None;
    while let Some(offset) = text[search..].find(closing) {
        let position = search + offset;
        if !latex_is_escaped(text, position) {
            closing_start = Some(position);
            break;
        }
        search = position + closing.len();
    }
    let Some(closing_start) = closing_start else {
        if opening == "$"
            && text[content_start..]
                .chars()
                .next()
                .is_some_and(|character| character.is_ascii_digit())
        {
            return None;
        }
        if opening.starts_with('\\') || latex_looks_like_pending_math(&text[content_start..]) {
            return Some(LatexSpan::Literal { end: text.len() });
        }
        return None;
    };
    let content = &text[content_start..closing_start];
    if content.is_empty() || content.contains('\n') {
        return None;
    }
    let end = closing_start + closing.len();
    if opening == "$" {
        let after = &text[end..];
        if content.ends_with(char::is_whitespace)
            || after.starts_with(|character: char| character.is_ascii_digit())
            || (latex_is_upper_identifier(content) && latex_starts_identifier(after))
            || content.contains('`')
        {
            return None;
        }
    }
    Some(LatexSpan::Formula {
        end,
        source: content,
    })
}

/// A block-level LaTeX token pi's block tokenizer recognizes at the start of a segment.
#[cfg(test)]
pub(super) struct LatexBlock {
    /// The source lines the token consumes.
    pub(super) lines: usize,
    /// The TeX between the delimiters.
    pub(super) source: String,
    /// The raw block pi falls back to when the renderer rejects it or it does not fit.
    pub(super) raw: String,
    /// Whether the block is still open, which pi passes through unchanged.
    pub(super) pending: bool,
}

/// The display math block starting at `tail`, following pi's block tokenizer.
#[cfg(test)]
pub(super) fn parse_latex_block(tail: &str) -> Option<LatexBlock> {
    if let Some(block) = latex_delimited_block(tail, "$$", "$$") {
        return Some(block);
    }
    if let Some(block) = latex_delimited_block(tail, "\\[", "\\]") {
        return Some(block);
    }
    if let Some(block) = latex_pending_block(tail, "\\[", false) {
        return Some(block);
    }
    latex_pending_block(tail, "$$", true)
}

#[cfg(test)]
fn latex_block_indent(tail: &str) -> Option<&str> {
    let indentation = tail.bytes().take_while(|byte| *byte == b' ').count();
    (indentation <= 3).then(|| &tail[indentation..])
}

#[cfg(test)]
fn latex_delimited_block(tail: &str, opening: &str, closing: &str) -> Option<LatexBlock> {
    let content_start = tail.len() - latex_block_indent(tail)?.strip_prefix(opening)?.len();
    let rest = &tail[content_start..];
    let rest = rest.trim_start_matches([' ', '\t']);
    let rest = rest.strip_prefix('\n').unwrap_or(rest);
    let mut search = 0;
    let mut closing_at = None;
    while let Some(offset) = rest[search..].find(closing) {
        let position = search + offset;
        let after = rest[position + closing.len()..].trim_start_matches([' ', '\t']);
        if after.is_empty() || after.starts_with('\n') {
            closing_at = Some(position);
            break;
        }
        search = position + closing.len();
    }
    let closing_at = closing_at?;
    let content = &rest[..closing_at];
    if content.is_empty() || latex_contains_table_start(content) {
        return None;
    }
    let mut raw_end = tail.len() - rest.len() + closing_at + closing.len();
    let after = &tail[raw_end..];
    raw_end += after.len() - after.trim_start_matches([' ', '\t']).len();
    if tail[raw_end..].starts_with('\n') {
        raw_end += 1;
    }
    let raw = &tail[..raw_end];
    Some(LatexBlock {
        lines: latex_block_lines(raw),
        source: content.to_owned(),
        raw: raw.to_owned(),
        pending: false,
    })
}

#[cfg(test)]
fn latex_pending_block(tail: &str, opening: &str, needs_math: bool) -> Option<LatexBlock> {
    let rest = latex_block_indent(tail)?.strip_prefix(opening)?;
    let rest = rest.trim_start_matches([' ', '\t']);
    let rest = rest.strip_prefix('\n').unwrap_or(rest);
    if rest.is_empty()
        || latex_contains_table_start(rest)
        || (needs_math && !latex_looks_like_pending_math(rest))
    {
        return None;
    }
    Some(LatexBlock {
        lines: latex_block_lines(tail),
        source: rest.to_owned(),
        raw: tail.to_owned(),
        pending: true,
    })
}

/// The number of source lines a raw block token covers.
#[cfg(test)]
fn latex_block_lines(raw: &str) -> usize {
    let newlines = raw.matches('\n').count();
    if raw.ends_with('\n') {
        newlines
    } else {
        newlines + 1
    }
}

/// The TeX command symbols pi's LaTeX renderer maps to Unicode.
fn latex_symbol(command: &str) -> Option<&'static str> {
    Some(match command {
        "alpha" => "\u{3b1}",
        "beta" => "\u{3b2}",
        "gamma" => "\u{3b3}",
        "delta" => "\u{3b4}",
        "epsilon" => "\u{3f5}",
        "varepsilon" => "\u{3b5}",
        "zeta" => "\u{3b6}",
        "eta" => "\u{3b7}",
        "theta" => "\u{3b8}",
        "vartheta" => "\u{3d1}",
        "iota" => "\u{3b9}",
        "kappa" => "\u{3ba}",
        "varkappa" => "\u{3f0}",
        "lambda" => "\u{3bb}",
        "mu" => "\u{3bc}",
        "nu" => "\u{3bd}",
        "xi" => "\u{3be}",
        "pi" => "\u{3c0}",
        "varpi" => "\u{3d6}",
        "rho" => "\u{3c1}",
        "varrho" => "\u{3f1}",
        "sigma" => "\u{3c3}",
        "varsigma" => "\u{3c2}",
        "tau" => "\u{3c4}",
        "upsilon" => "\u{3c5}",
        "phi" => "\u{3d5}",
        "varphi" => "\u{3c6}",
        "chi" => "\u{3c7}",
        "psi" => "\u{3c8}",
        "omega" => "\u{3c9}",
        "Gamma" => "\u{393}",
        "Delta" => "\u{394}",
        "Theta" => "\u{398}",
        "Lambda" => "\u{39b}",
        "Xi" => "\u{39e}",
        "Pi" => "\u{3a0}",
        "Sigma" => "\u{3a3}",
        "Upsilon" => "\u{3a5}",
        "Phi" => "\u{3a6}",
        "Psi" => "\u{3a8}",
        "Omega" => "\u{3a9}",
        "pm" => "\u{b1}",
        "mp" => "\u{2213}",
        "times" => "\u{d7}",
        "div" => "\u{f7}",
        "cdot" => "\u{b7}",
        "ast" => "\u{2217}",
        "star" => "\u{22c6}",
        "circ" => "\u{2218}",
        "bullet" => "\u{2022}",
        "oplus" => "\u{2295}",
        "ominus" => "\u{2296}",
        "otimes" => "\u{2297}",
        "oslash" => "\u{2298}",
        "odot" => "\u{2299}",
        "bigcirc" => "\u{25cb}",
        "dagger" => "\u{2020}",
        "ddagger" => "\u{2021}",
        "amalg" => "\u{2a3f}",
        "uplus" => "\u{228e}",
        "sqcap" => "\u{2293}",
        "sqcup" => "\u{2294}",
        "bowtie" => "\u{22c8}",
        "Join" => "\u{22c8}",
        "ltimes" => "\u{22c9}",
        "rtimes" => "\u{22ca}",
        "leftouterjoin" => "\u{27d5}",
        "rightouterjoin" => "\u{27d6}",
        "fullouterjoin" => "\u{27d7}",
        "triangleleft" => "\u{25c1}",
        "triangleright" => "\u{25b7}",
        "wr" => "\u{2240}",
        "cap" => "\u{2229}",
        "cup" => "\u{222a}",
        "bigcap" => "\u{22c2}",
        "bigcup" => "\u{22c3}",
        "bigwedge" => "\u{22c0}",
        "bigvee" => "\u{22c1}",
        "bigsqcup" => "\u{2a06}",
        "biguplus" => "\u{2a04}",
        "bigoplus" => "\u{2a01}",
        "bigotimes" => "\u{2a02}",
        "bigodot" => "\u{2a00}",
        "setminus" => "\u{2216}",
        "in" => "\u{2208}",
        "notin" => "\u{2209}",
        "ni" => "\u{220b}",
        "subset" => "\u{2282}",
        "supset" => "\u{2283}",
        "subseteq" => "\u{2286}",
        "supseteq" => "\u{2287}",
        "sqsubset" => "\u{228f}",
        "sqsupset" => "\u{2290}",
        "sqsubseteq" => "\u{2291}",
        "sqsupseteq" => "\u{2292}",
        "prec" => "\u{227a}",
        "preceq" => "\u{227c}",
        "succ" => "\u{227b}",
        "succeq" => "\u{227d}",
        "ll" => "\u{226a}",
        "gg" => "\u{226b}",
        "le" => "\u{2264}",
        "leq" => "\u{2264}",
        "leqslant" => "\u{2264}",
        "ge" => "\u{2265}",
        "geq" => "\u{2265}",
        "geqslant" => "\u{2265}",
        "ne" => "\u{2260}",
        "neq" => "\u{2260}",
        "equiv" => "\u{2261}",
        "approx" => "\u{2248}",
        "sim" => "\u{223c}",
        "simeq" => "\u{2243}",
        "cong" => "\u{2245}",
        "asymp" => "\u{224d}",
        "doteq" => "\u{2250}",
        "propto" => "\u{221d}",
        "parallel" => "\u{2225}",
        "perp" => "\u{22a5}",
        "mid" => "\u{2223}",
        "vdash" => "\u{22a2}",
        "dashv" => "\u{22a3}",
        "models" => "\u{22a8}",
        "Vdash" => "\u{22a9}",
        "Vvdash" => "\u{22aa}",
        "nvdash" => "\u{22ac}",
        "nvDash" => "\u{22ad}",
        "forall" => "\u{2200}",
        "exists" => "\u{2203}",
        "nexists" => "\u{2204}",
        "neg" => "\u{ac}",
        "land" => "\u{2227}",
        "wedge" => "\u{2227}",
        "lor" => "\u{2228}",
        "vee" => "\u{2228}",
        "to" => "\u{2192}",
        "rightarrow" => "\u{2192}",
        "longrightarrow" => "\u{2192}",
        "leftarrow" => "\u{2190}",
        "longleftarrow" => "\u{2190}",
        "gets" => "\u{2190}",
        "leftrightarrow" => "\u{2194}",
        "longleftrightarrow" => "\u{2194}",
        "hookleftarrow" => "\u{21a9}",
        "hookrightarrow" => "\u{21aa}",
        "twoheadleftarrow" => "\u{219e}",
        "twoheadrightarrow" => "\u{21a0}",
        "leftharpoonup" => "\u{21bc}",
        "leftharpoondown" => "\u{21bd}",
        "rightharpoonup" => "\u{21c0}",
        "rightharpoondown" => "\u{21c1}",
        "rightleftharpoons" => "\u{21cc}",
        "leftrightharpoons" => "\u{21cb}",
        "nearrow" => "\u{2197}",
        "searrow" => "\u{2198}",
        "swarrow" => "\u{2199}",
        "nwarrow" => "\u{2196}",
        "rightsquigarrow" => "\u{21dd}",
        "leadsto" => "\u{21dd}",
        "Rightarrow" => "\u{21d2}",
        "Longrightarrow" => "\u{21d2}",
        "Leftarrow" => "\u{21d0}",
        "Longleftarrow" => "\u{21d0}",
        "Leftrightarrow" => "\u{21d4}",
        "Longleftrightarrow" => "\u{21d4}",
        "implies" => "\u{21d2}",
        "iff" => "\u{21d4}",
        "mapsto" => "\u{21a6}",
        "longmapsto" => "\u{21a6}",
        "uparrow" => "\u{2191}",
        "downarrow" => "\u{2193}",
        "partial" => "\u{2202}",
        "nabla" => "\u{2207}",
        "int" => "\u{222b}",
        "iint" => "\u{222c}",
        "iiint" => "\u{222d}",
        "oint" => "\u{222e}",
        "sum" => "\u{2211}",
        "prod" => "\u{220f}",
        "coprod" => "\u{2210}",
        "infty" => "\u{221e}",
        "emptyset" => "\u{2205}",
        "varnothing" => "\u{2205}",
        "angle" => "\u{2220}",
        "therefore" => "\u{2234}",
        "because" => "\u{2235}",
        "aleph" => "\u{2135}",
        "beth" => "\u{2136}",
        "gimel" => "\u{2137}",
        "daleth" => "\u{2138}",
        "top" => "\u{22a4}",
        "bot" => "\u{22a5}",
        "triangle" => "\u{25b3}",
        "square" => "\u{25a1}",
        "lozenge" => "\u{25ca}",
        "checkmark" => "\u{2713}",
        "complement" => "\u{2201}",
        "wp" => "\u{2118}",
        "prime" => "\u{2032}",
        "ldots" => "\u{2026}",
        "dots" => "\u{2026}",
        "cdots" => "\u{22ef}",
        "vdots" => "\u{22ee}",
        "ddots" => "\u{22f1}",
        "ell" => "\u{2113}",
        "hbar" => "\u{210f}",
        "Im" => "\u{2111}",
        "Re" => "\u{211c}",
        "langle" => "\u{27e8}",
        "rangle" => "\u{27e9}",
        "vert" => "|",
        "lvert" => "|",
        "rvert" => "|",
        "Vert" => "\u{2016}",
        "lVert" => "\u{2016}",
        "rVert" => "\u{2016}",
        "lbrace" => "{",
        "rbrace" => "}",
        "backslash" => "\\",
        "lfloor" => "\u{230a}",
        "rfloor" => "\u{230b}",
        "lceil" => "\u{2308}",
        "rceil" => "\u{2309}",
        "colon" => ":",
        _ => return None,
    })
}

/// The named operators pi renders with letter spacing.
const LATEX_NAMED_OPERATORS: &[&str] = &[
    "arccos", "arcsin", "arctan", "arg", "cos", "cosh", "cot", "coth", "csc", "deg", "det", "dim",
    "exp", "gcd", "hom", "inf", "ker", "lg", "lim", "liminf", "limsup", "ln", "log", "max", "min",
    "Pr", "sec", "sin", "sinh", "sup", "tan", "tanh",
];

/// The operators pi renders with bracketed, display-aware limits.
const LATEX_LIMIT_OPERATORS: &[&str] = &[
    "argmax", "argmin", "inf", "injlim", "lim", "liminf", "limsup", "max", "min", "projlim", "sup",
];

/// The symbols pi renders with display limits.
const LATEX_DISPLAY_LIMIT_SYMBOLS: &[&str] = &[
    "bigcap",
    "bigcup",
    "bigodot",
    "bigoplus",
    "bigotimes",
    "bigsqcup",
    "biguplus",
    "bigvee",
    "bigwedge",
    "coprod",
    "int",
    "iint",
    "iiint",
    "oint",
    "prod",
    "sum",
];

/// The relations pi pads with spaces.
const LATEX_RELATION_COMMANDS: &[&str] = &[
    "Leftarrow",
    "Leftrightarrow",
    "Longleftarrow",
    "Longleftrightarrow",
    "Longrightarrow",
    "Rightarrow",
    "Join",
    "Vdash",
    "Vvdash",
    "approx",
    "asymp",
    "bowtie",
    "cong",
    "dashv",
    "fullouterjoin",
    "doteq",
    "downarrow",
    "equiv",
    "ge",
    "geq",
    "geqslant",
    "gets",
    "gg",
    "hookleftarrow",
    "hookrightarrow",
    "iff",
    "implies",
    "in",
    "leadsto",
    "le",
    "leftarrow",
    "leftharpoondown",
    "leftharpoonup",
    "leftrightarrow",
    "leftrightharpoons",
    "leftouterjoin",
    "leq",
    "leqslant",
    "ll",
    "longleftarrow",
    "longleftrightarrow",
    "longmapsto",
    "longrightarrow",
    "ltimes",
    "mapsto",
    "mid",
    "models",
    "ne",
    "nearrow",
    "neq",
    "ni",
    "notin",
    "nvdash",
    "nvDash",
    "nwarrow",
    "parallel",
    "perp",
    "prec",
    "preceq",
    "propto",
    "rightharpoondown",
    "rightharpoonup",
    "rightleftharpoons",
    "rightouterjoin",
    "rightarrow",
    "rightsquigarrow",
    "rtimes",
    "searrow",
    "sim",
    "simeq",
    "sqsubset",
    "sqsubseteq",
    "sqsupset",
    "sqsupseteq",
    "subset",
    "subseteq",
    "succ",
    "succeq",
    "supset",
    "supseteq",
    "swarrow",
    "to",
    "triangleleft",
    "triangleright",
    "twoheadleftarrow",
    "twoheadrightarrow",
    "uparrow",
    "vdash",
];

/// The commands pi renders as one space.
const LATEX_SPACING_COMMANDS: &[&str] = &[
    ",",
    ":",
    ";",
    " ",
    ">",
    "enspace",
    "enskip",
    "medspace",
    "quad",
    "qquad",
    "thickspace",
    "thinspace",
];

/// The commands pi renders as a trimming space.
const LATEX_NEGATIVE_SPACING_COMMANDS: &[&str] =
    &["!", "negmedspace", "negthickspace", "negthinspace"];

/// The font switches pi drops.
const LATEX_FONT_SWITCH_COMMANDS: &[&str] = &["bf", "cal", "it", "rm", "sf", "sl", "tt"];

/// The style commands pi drops.
const LATEX_IGNORED_COMMANDS: &[&str] = &[
    "displaystyle",
    "limits",
    "nolimits",
    "scriptstyle",
    "scriptscriptstyle",
    "textstyle",
];

/// The delimiter size commands pi drops.
const LATEX_SIZE_COMMANDS: &[&str] = &[
    "big", "Big", "bigg", "Bigg", "bigl", "Bigl", "biggl", "Biggl", "bigr", "Bigr", "biggr",
    "Biggr",
];

/// The commands pi renders as their argument.
const LATEX_PLAIN_WRAPPERS: &[&str] = &[
    "emph",
    "mathcal",
    "mathbf",
    "mathfrak",
    "mathit",
    "mathrm",
    "mathnormal",
    "mathscr",
    "mathsf",
    "mathtt",
    "mathup",
    "mbox",
    "overbrace",
    "pmb",
    "smash",
    "substack",
    "text",
    "textbf",
    "textit",
    "textmd",
    "textnormal",
    "textrm",
    "textsc",
    "textsf",
    "textsl",
    "texttt",
    "textup",
    "underbrace",
    "bm",
    "boldsymbol",
];

/// The `\not` negations pi maps to a precomposed symbol.
fn latex_negated_symbol(character: char) -> Option<char> {
    Some(match character {
        '<' => '\u{226e}',
        '>' => '\u{226f}',
        '=' => '\u{2260}',
        '\u{2208}' => '\u{2209}',
        '\u{220b}' => '\u{220c}',
        '\u{2223}' => '\u{2224}',
        '\u{2225}' => '\u{2226}',
        '\u{223c}' => '\u{2241}',
        '\u{2243}' => '\u{2244}',
        '\u{2245}' => '\u{2247}',
        '\u{2248}' => '\u{2249}',
        '\u{2261}' => '\u{2262}',
        '\u{2264}' => '\u{2270}',
        '\u{2265}' => '\u{2271}',
        '\u{227a}' => '\u{2280}',
        '\u{227b}' => '\u{2281}',
        '\u{2282}' => '\u{2284}',
        '\u{2283}' => '\u{2285}',
        '\u{2286}' => '\u{2288}',
        '\u{2287}' => '\u{2289}',
        '\u{22a2}' => '\u{22ac}',
        '\u{22a8}' => '\u{22ad}',
        '\u{2194}' => '\u{21ae}',
        '\u{2190}' => '\u{219a}',
        '\u{2192}' => '\u{219b}',
        '\u{21d2}' => '\u{21cf}',
        '\u{21d0}' => '\u{21cd}',
        '\u{21d4}' => '\u{21ce}',
        '\u{227c}' => '\u{22e0}',
        '\u{227d}' => '\u{22e1}',
        _ => return None,
    })
}

/// The blackboard letters `\mathbb` maps.
fn latex_blackboard(character: char) -> Option<char> {
    Some(match character {
        'C' => '\u{2102}',
        'H' => '\u{210d}',
        'N' => '\u{2115}',
        'P' => '\u{2119}',
        'Q' => '\u{211a}',
        'R' => '\u{211d}',
        'Z' => '\u{2124}',
        _ => return None,
    })
}

/// The characters pi renders above the baseline.
fn latex_superscript(character: char) -> Option<char> {
    Some(match character {
        '0' => '\u{2070}',
        '1' => '\u{b9}',
        '2' => '\u{b2}',
        '3' => '\u{b3}',
        '4' => '\u{2074}',
        '5' => '\u{2075}',
        '6' => '\u{2076}',
        '7' => '\u{2077}',
        '8' => '\u{2078}',
        '9' => '\u{2079}',
        '+' => '\u{207a}',
        '-' => '\u{207b}',
        '=' => '\u{207c}',
        '(' => '\u{207d}',
        ')' => '\u{207e}',
        'a' => '\u{1d43}',
        'b' => '\u{1d47}',
        'c' => '\u{1d9c}',
        'd' => '\u{1d48}',
        'e' => '\u{1d49}',
        'f' => '\u{1da0}',
        'g' => '\u{1d4d}',
        'h' => '\u{2b0}',
        'i' => '\u{2071}',
        'j' => '\u{2b2}',
        'k' => '\u{1d4f}',
        'l' => '\u{2e1}',
        'm' => '\u{1d50}',
        'n' => '\u{207f}',
        'o' => '\u{1d52}',
        'p' => '\u{1d56}',
        'r' => '\u{2b3}',
        's' => '\u{2e2}',
        't' => '\u{1d57}',
        'u' => '\u{1d58}',
        'v' => '\u{1d5b}',
        'w' => '\u{2b7}',
        'x' => '\u{2e3}',
        'y' => '\u{2b8}',
        'z' => '\u{1dbb}',
        _ => return None,
    })
}

/// The characters pi renders below the baseline.
fn latex_subscript(character: char) -> Option<char> {
    Some(match character {
        '0' => '\u{2080}',
        '1' => '\u{2081}',
        '2' => '\u{2082}',
        '3' => '\u{2083}',
        '4' => '\u{2084}',
        '5' => '\u{2085}',
        '6' => '\u{2086}',
        '7' => '\u{2087}',
        '8' => '\u{2088}',
        '9' => '\u{2089}',
        '+' => '\u{208a}',
        '-' => '\u{208b}',
        '=' => '\u{208c}',
        '(' => '\u{208d}',
        ')' => '\u{208e}',
        'a' => '\u{2090}',
        'e' => '\u{2091}',
        'h' => '\u{2095}',
        'i' => '\u{1d62}',
        'j' => '\u{2c7c}',
        'k' => '\u{2096}',
        'l' => '\u{2097}',
        'm' => '\u{2098}',
        'n' => '\u{2099}',
        'o' => '\u{2092}',
        'p' => '\u{209a}',
        'r' => '\u{1d63}',
        's' => '\u{209b}',
        't' => '\u{209c}',
        'u' => '\u{1d64}',
        'v' => '\u{1d65}',
        'x' => '\u{2093}',
        _ => return None,
    })
}

/// The combining marks the accent commands append to a single character.
fn latex_accent_mark(command: &str) -> Option<&'static str> {
    Some(match command {
        "acute" => "\u{301}",
        "bar" => "\u{305}",
        "breve" => "\u{306}",
        "check" => "\u{30c}",
        "ddot" => "\u{308}",
        "dot" => "\u{307}",
        "grave" => "\u{300}",
        "hat" => "\u{302}",
        "mathring" => "\u{30a}",
        "overleftarrow" => "\u{20d6}",
        "overleftrightarrow" => "\u{20e1}",
        "overline" => "\u{305}",
        "overrightarrow" => "\u{20d7}",
        "tilde" => "\u{303}",
        "underline" => "\u{332}",
        "vec" => "\u{20d7}",
        "widehat" => "\u{302}",
        "widetilde" => "\u{303}",
        _ => return None,
    })
}
