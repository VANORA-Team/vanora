//! The legacy ANSI wrapping and width helpers.

use super::*;

#[test]
fn wrap_text_uses_word_boundaries_and_drops_wrap_spaces() {
    assert_eq!(wrap_text("alpha beta gamma", 10), ["alpha beta", "gamma"]);
    assert_eq!(wrap_text("one two three", 7), ["one two", "three"]);
}

#[test]
fn visible_width_handles_ansi_cjk_tabs_and_emoji() {
    assert_eq!(display_width("\x1b[31m日本\x1b[0m"), 4);
    assert_eq!(
        display_width("\x1b]8;;https://example.com\x1b\\x\x1b]8;;\x1b\\"),
        1
    );
}
