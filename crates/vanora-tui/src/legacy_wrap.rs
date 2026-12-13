//! Legacy ANSI wrapping kept as a test oracle.

use super::*;

/// Tracks SGR attributes and OSC 8 hyperlinks so wrapping can close and reopen them across lines.
///
/// Only the frozen ANSI oracles still wrap: the production pipeline wraps lines.
#[cfg(test)]
#[derive(Default, Clone)]
pub(crate) struct AnsiStyleTracker {
    pub(crate) bold: bool,
    pub(crate) dim: bool,
    pub(crate) italic: bool,
    pub(crate) underline: bool,
    pub(crate) blink: bool,
    pub(crate) inverse: bool,
    pub(crate) hidden: bool,
    pub(crate) strikethrough: bool,
    pub(crate) foreground: Option<String>,
    pub(crate) background: Option<String>,
    pub(crate) hyperlink: Option<Osc8Link>,
}

#[cfg(test)]
impl AnsiStyleTracker {
    pub(crate) fn process(&mut self, sequence: &str) {
        if let Some(link) = parse_osc8_sequence(sequence) {
            self.hyperlink = link;
            return;
        }
        if !sequence.ends_with('m') {
            return;
        }
        let Some(parameters) = sequence
            .strip_prefix("\x1b[")
            .and_then(|sequence| sequence.strip_suffix('m'))
        else {
            return;
        };
        if parameters.is_empty() || parameters == "0" {
            self.reset();
            return;
        }
        let parts = parameters.split(';').collect::<Vec<_>>();
        let mut index = 0;
        while index < parts.len() {
            let Ok(code) = parts[index].parse::<u32>() else {
                index += 1;
                continue;
            };
            match code {
                38 | 48 if parts.get(index + 1) == Some(&"5") && parts.get(index + 2).is_some() => {
                    let color = format!("{code};5;{}", parts[index + 2]);
                    if code == 38 {
                        self.foreground = Some(color);
                    } else {
                        self.background = Some(color);
                    }
                    index += 3;
                    continue;
                }
                38 | 48 if parts.get(index + 1) == Some(&"2") && parts.get(index + 4).is_some() => {
                    let color = format!(
                        "{code};2;{};{};{}",
                        parts[index + 2],
                        parts[index + 3],
                        parts[index + 4]
                    );
                    if code == 38 {
                        self.foreground = Some(color);
                    } else {
                        self.background = Some(color);
                    }
                    index += 5;
                    continue;
                }
                0 => self.reset(),
                1 => self.bold = true,
                2 => self.dim = true,
                3 => self.italic = true,
                4 => self.underline = true,
                5 => self.blink = true,
                7 => self.inverse = true,
                8 => self.hidden = true,
                9 => self.strikethrough = true,
                21 => self.bold = false,
                22 => {
                    self.bold = false;
                    self.dim = false;
                }
                23 => self.italic = false,
                24 => self.underline = false,
                25 => self.blink = false,
                27 => self.inverse = false,
                28 => self.hidden = false,
                29 => self.strikethrough = false,
                39 => self.foreground = None,
                49 => self.background = None,
                30..=37 | 90..=97 => self.foreground = Some(code.to_string()),
                40..=47 | 100..=107 => self.background = Some(code.to_string()),
                _ => {}
            }
            index += 1;
        }
    }

    pub(crate) fn reset(&mut self) {
        self.bold = false;
        self.dim = false;
        self.italic = false;
        self.underline = false;
        self.blink = false;
        self.inverse = false;
        self.hidden = false;
        self.strikethrough = false;
        self.foreground = None;
        self.background = None;
        // SGR reset does not affect OSC 8 hyperlink state.
    }

    pub(crate) fn active_codes(&self) -> String {
        let mut codes = Vec::new();
        if self.bold {
            codes.push("1");
        }
        if self.dim {
            codes.push("2");
        }
        if self.italic {
            codes.push("3");
        }
        if self.underline {
            codes.push("4");
        }
        if self.blink {
            codes.push("5");
        }
        if self.inverse {
            codes.push("7");
        }
        if self.hidden {
            codes.push("8");
        }
        if self.strikethrough {
            codes.push("9");
        }
        if let Some(foreground) = &self.foreground {
            codes.push(foreground);
        }
        if let Some(background) = &self.background {
            codes.push(background);
        }
        let mut result = if codes.is_empty() {
            String::new()
        } else {
            format!("\x1b[{}m", codes.join(";"))
        };
        if let Some(link) = &self.hyperlink {
            result.push_str(&osc8_open(link));
        }
        result
    }

    fn line_end_reset(&self) -> String {
        let mut result = String::new();
        if self.underline {
            result.push_str("\x1b[24m");
        }
        if self.strikethrough {
            result.push_str("\x1b[29m");
        }
        if let Some(link) = &self.hyperlink {
            result.push_str(&osc8_close(link));
        }
        result
    }

    fn has_active_codes(&self) -> bool {
        self.bold
            || self.dim
            || self.italic
            || self.underline
            || self.blink
            || self.inverse
            || self.hidden
            || self.strikethrough
            || self.foreground.is_some()
            || self.background.is_some()
            || self.hyperlink.is_some()
    }
}

#[cfg(test)]
pub(crate) fn update_style_tracker_from_text(text: &str, tracker: &mut AnsiStyleTracker) {
    let mut cursor = 0;
    while cursor < text.len() {
        let rest = &text[cursor..];
        if let Some(sequence_len) = terminal_escape_sequence_len(rest) {
            tracker.process(&rest[..sequence_len]);
            cursor += sequence_len;
        } else {
            cursor += rest.graphemes(true).next().map_or(1, str::len);
        }
    }
}

#[cfg(test)]
fn extract_ansi_codes(text: &str) -> String {
    let mut codes = String::new();
    let mut cursor = 0;
    while cursor < text.len() {
        let rest = &text[cursor..];
        if let Some(sequence_len) = terminal_escape_sequence_len(rest) {
            codes.push_str(&rest[..sequence_len]);
            cursor += sequence_len;
        } else {
            cursor += rest.graphemes(true).next().map_or(1, str::len);
        }
    }
    codes
}

#[cfg(test)]
pub(crate) fn trim_line_end_keeping_ansi(line: &str) -> String {
    let mut end = line.len();
    let mut suffix = String::new();
    loop {
        let prefix = &line[..end];
        let Some(position) = prefix.rfind('\x1b') else {
            break;
        };
        let sequence_len = terminal_escape_sequence_len(&prefix[position..]).unwrap_or(0);
        if position + sequence_len != prefix.len() || sequence_len == 0 {
            break;
        }
        suffix.insert_str(0, &prefix[position..]);
        end = position;
    }
    let trimmed = line[..end].trim_end_matches(char::is_whitespace);
    format!("{trimmed}{suffix}")
}

#[cfg(test)]
pub(crate) struct WrapToken {
    pub(crate) text: String,
    pub(crate) whitespace: bool,
}

#[cfg(test)]
fn split_tokens_with_ansi(text: &str) -> Vec<WrapToken> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut current_whitespace = None;
    let mut pending = String::new();
    let mut cursor = 0;
    while cursor < text.len() {
        let rest = &text[cursor..];
        if let Some(sequence_len) = terminal_escape_sequence_len(rest) {
            pending.push_str(&rest[..sequence_len]);
            cursor += sequence_len;
            continue;
        }
        let grapheme = rest
            .graphemes(true)
            .next()
            .expect("cursor points to a non-empty text suffix");
        let whitespace = grapheme.chars().all(char::is_whitespace);
        if is_cjk_break_grapheme(grapheme) {
            if !current.is_empty() {
                tokens.push(WrapToken {
                    text: std::mem::take(&mut current),
                    whitespace: current_whitespace.unwrap_or(false),
                });
            }
            let mut token = std::mem::take(&mut pending);
            token.push_str(grapheme);
            tokens.push(WrapToken {
                text: token,
                whitespace: false,
            });
            current_whitespace = None;
            cursor += grapheme.len();
            continue;
        }
        if current_whitespace.is_some_and(|kind| kind != whitespace) && !current.is_empty() {
            tokens.push(WrapToken {
                text: std::mem::take(&mut current),
                whitespace: current_whitespace.unwrap_or(false),
            });
        }
        if !pending.is_empty() {
            current.push_str(&pending);
            pending.clear();
        }
        current_whitespace = Some(whitespace);
        current.push_str(grapheme);
        cursor += grapheme.len();
    }
    if !pending.is_empty() {
        if current.is_empty() && !tokens.is_empty() {
            tokens
                .last_mut()
                .expect("token exists")
                .text
                .push_str(&pending);
        } else {
            current.push_str(&pending);
        }
    }
    if !current.is_empty() {
        tokens.push(WrapToken {
            text: current,
            whitespace: current_whitespace.unwrap_or(false),
        });
    }
    tokens
}

#[cfg(test)]
fn break_long_word(word: &str, width: usize, tracker: &mut AnsiStyleTracker) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = tracker.active_codes();
    let mut current_width = 0;
    let mut cursor = 0;
    while cursor < word.len() {
        let rest = &word[cursor..];
        if let Some(sequence_len) = terminal_escape_sequence_len(rest) {
            let sequence = &rest[..sequence_len];
            current.push_str(sequence);
            tracker.process(sequence);
            cursor += sequence_len;
            continue;
        }
        let grapheme = rest
            .graphemes(true)
            .next()
            .expect("cursor points to a non-empty word suffix");
        let grapheme_width = grapheme_width(grapheme);
        if current_width + grapheme_width > width {
            current.push_str(&tracker.line_end_reset());
            lines.push(std::mem::take(&mut current));
            current = tracker.active_codes();
            current_width = 0;
        }
        current.push_str(grapheme);
        current_width += grapheme_width;
        cursor += grapheme.len();
    }
    if !current.is_empty() {
        lines.push(current);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

#[cfg(test)]
fn wrap_single_line(line: &str, width: usize) -> Vec<String> {
    if line.is_empty() {
        return vec![String::new()];
    }
    if visible_width(line) <= width {
        return vec![line.to_owned()];
    }
    let mut wrapped = Vec::new();
    let mut tracker = AnsiStyleTracker::default();
    let tokens = split_tokens_with_ansi(line);
    let mut current = String::new();
    let mut current_width = 0;
    for token in tokens {
        let token_width = visible_width(&token.text);
        if token_width > width && !token.whitespace {
            if !current.is_empty() {
                let mut line_to_wrap = trim_line_end_keeping_ansi(&current);
                line_to_wrap.push_str(&tracker.line_end_reset());
                wrapped.push(line_to_wrap);
                current.clear();
            }
            let mut broken = break_long_word(&token.text, width, &mut tracker);
            let last = broken.pop().unwrap_or_default();
            wrapped.extend(broken);
            current_width = visible_width(&last);
            current = last;
            continue;
        }
        let total = current_width + token_width;
        if total > width && current_width > 0 {
            let mut line_to_wrap = trim_line_end_keeping_ansi(&current);
            if token.whitespace {
                line_to_wrap.push_str(&extract_ansi_codes(&token.text));
                update_style_tracker_from_text(&token.text, &mut tracker);
            }
            line_to_wrap.push_str(&tracker.line_end_reset());
            wrapped.push(line_to_wrap);
            if token.whitespace {
                current = tracker.active_codes();
                current_width = 0;
                continue;
            }
            current = tracker.active_codes();
            current.push_str(&token.text);
            current_width = token_width;
        } else if token.whitespace && total > width && token.text.contains('\x1b') {
            current.push_str(&extract_ansi_codes(&token.text));
        } else {
            current.push_str(&token.text);
            current_width += token_width;
        }
        update_style_tracker_from_text(&token.text, &mut tracker);
    }
    if !current.is_empty() {
        wrapped.push(trim_line_end_keeping_ansi(&current));
    }
    if wrapped.is_empty() {
        vec![String::new()]
    } else {
        wrapped
            .into_iter()
            .map(|line| trim_line_end_keeping_ansi(&line))
            .collect()
    }
}

/// The ANSI wrapper the frozen oracle copies still wrap with.
#[cfg(test)]
pub(crate) fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    if text.is_empty() {
        return vec![String::new()];
    }
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut result = Vec::new();
    let mut tracker = AnsiStyleTracker::default();
    for input_line in normalized.split('\n') {
        let prefix = if result.is_empty() {
            String::new()
        } else {
            tracker.active_codes()
        };
        let line = format!("{prefix}{input_line}");
        result.extend(wrap_single_line(&line, width));
        update_style_tracker_from_text(input_line, &mut tracker);
    }
    if let Some(last) = result.last_mut()
        && tracker.has_active_codes()
    {
        last.push_str(&tracker.line_end_reset());
        last.push_str("\x1b[0m");
    }
    result
}
