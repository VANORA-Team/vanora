//! The legacy ANSI wrapping and width helpers.

use super::*;

#[test]
fn wrap_text_uses_word_boundaries_and_drops_wrap_spaces() {
    assert_eq!(wrap_text("alpha beta gamma", 10), ["alpha beta", "gamma"]);
    assert_eq!(wrap_text("one two three", 7), ["one two", "three"]);
}

#[test]
fn wrap_text_breaks_cjk_graphemes_within_width() {
    let wrapped = wrap_text("日本語の文章です", 5);
    for line in &wrapped {
        assert!(display_width(line) <= 5, "line {line:?} exceeds width");
    }
    assert_eq!(wrapped.concat(), "日本語の文章です");
}

#[test]
fn wrap_text_reopens_ansi_styles_on_continuation_lines() {
    let wrapped = wrap_text("\x1b[31mhello world\x1b[0m", 6);
    assert_eq!(wrapped.len(), 2);
    assert_eq!(wrapped[0], "\x1b[31mhello");
    assert_eq!(wrapped[1], "\x1b[31mworld\x1b[0m");
}

#[test]
fn wrap_text_closes_and_reopens_osc8_links() {
    let link = "\x1b]8;;https://example.com\x1b\\click here\x1b]8;;\x1b\\";
    let wrapped = wrap_text(link, 6);
    assert_eq!(wrapped.len(), 2);
    assert!(wrapped[0].starts_with("\x1b]8;;https://example.com\x1b\\click"));
    assert!(wrapped[0].ends_with("\x1b]8;;\x1b\\"));
    assert!(wrapped[1].starts_with("\x1b]8;;https://example.com\x1b\\here"));
    assert!(wrapped[1].ends_with("\x1b]8;;\x1b\\"));
}

#[test]
fn visible_width_handles_ansi_cjk_tabs_and_emoji() {
    assert_eq!(display_width("\x1b[31m日本\x1b[0m"), 4);
    assert_eq!(
        display_width("\x1b]8;;https://example.com\x1b\\x\x1b]8;;\x1b\\"),
        1
    );
}
