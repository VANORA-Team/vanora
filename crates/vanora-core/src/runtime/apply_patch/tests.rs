//! Parser and hunk-matching contracts for the Codex `apply_patch` format.

use super::*;

/// The update operation for `path` in a parsed patch.
fn update<'a>(patch: &'a Patch, path: &str) -> &'a UpdateFile {
    patch
        .operations
        .iter()
        .find_map(|operation| match operation {
            PatchOperation::Update(file) if file.path == path => Some(file),
            _ => None,
        })
        .unwrap_or_else(|| panic!("patch has no update for {path}"))
}

#[test]
fn parses_every_operation_in_patch_order() {
    let patch = parse_patch(
        "*** Begin Patch\n\
         *** Add File: src/config.rs\n\
         +pub const TIMEOUT: u64 = 60;\n\
         *** Update File: src/main.rs\n\
         @@ fn main\n\
         -    let timeout = 30;\n\
         +    let timeout = 60;\n\
         *** Update File: src/old.rs\n\
         *** Move to: src/new.rs\n\
         @@\n\
         -old\n\
         +new\n\
         *** Delete File: src/obsolete.rs\n\
         *** End Patch\n",
    )
    .expect("the reference patch parses");

    assert_eq!(
        patch.affected_paths(),
        [
            "src/config.rs",
            "src/main.rs",
            "src/old.rs",
            "src/new.rs",
            "src/obsolete.rs"
        ]
    );
    assert_eq!(
        patch.operations[0],
        PatchOperation::Add(AddFile {
            path: "src/config.rs".to_owned(),
            lines: vec!["pub const TIMEOUT: u64 = 60;".to_owned()],
        })
    );
    assert_eq!(patch.operations[2].move_to(), Some("src/new.rs"));
    assert_eq!(
        patch.operations[3],
        PatchOperation::Delete(DeleteFile {
            path: "src/obsolete.rs".to_owned(),
        })
    );
    let main = update(&patch, "src/main.rs");
    assert_eq!(main.chunks.len(), 1);
    assert_eq!(main.chunks[0].context.as_deref(), Some("fn main"));
}

#[test]
fn a_wrapper_around_the_patch_is_rejected() {
    // Codex reads the patch verbatim, so a fence or a leading blank line is an
    // error the model has to correct rather than something to strip.
    for wrapped in [
        "```text\n*** Begin Patch\n*** Delete File: gone.txt\n*** End Patch\n```",
        "\n*** Begin Patch\n*** Delete File: gone.txt\n*** End Patch",
        "*** Begin Patch\n*** Delete File: gone.txt\n*** End Patch\n\n",
    ] {
        assert!(parse_patch(wrapped).is_err(), "{wrapped:?}");
    }
}

#[test]
fn applies_multiple_hunks_in_order() {
    let original = "first\nsecond\nthird\nfourth\nfifth\n";
    let patch = parse_patch(
        "*** Begin Patch\n\
         *** Update File: doc.txt\n\
         @@\n\
         -second\n\
         +SECOND\n\
         @@\n\
         -fourth\n\
         +FOURTH\n\
         *** End Patch\n",
    )
    .expect("patch parses");
    let content = apply_update_chunks("doc.txt", original, &update(&patch, "doc.txt").chunks)
        .expect("hunks match");
    assert_eq!(content, "first\nSECOND\nthird\nFOURTH\nfifth\n");
}

#[test]
fn locates_a_hunk_after_its_context_line() {
    // The context text repeats further down; only the occurrence after `@@`
    // may match, and the second hunk continues from the first.
    let original = "fn other() {\n    value = 1;\n}\n\nfn target() {\n    value = 1;\n}\n";
    let patch = parse_patch(
        "*** Begin Patch\n\
         *** Update File: lib.rs\n\
         @@ fn target\n\
         -    value = 1;\n\
         +    value = 2;\n\
         *** End Patch\n",
    )
    .expect("patch parses");
    let content = apply_update_chunks("lib.rs", original, &update(&patch, "lib.rs").chunks)
        .expect("hunks match");
    assert_eq!(
        content,
        "fn other() {\n    value = 1;\n}\n\nfn target() {\n    value = 2;\n}\n"
    );
}

#[test]
fn an_unusable_context_falls_back_to_the_previous_hunk() {
    // Codex treats `@@ text` as a hint: when the text is gone, the hunk is still
    // located from the previous hunk's end instead of failing the patch.
    let patch = parse_patch(
        "*** Begin Patch\n*** Update File: lib.rs\n@@ fn absent\n-old\n+new\n*** End Patch\n",
    )
    .expect("patch parses");
    let content = apply_update_chunks("lib.rs", "keep\nold\n", &update(&patch, "lib.rs").chunks)
        .expect("the hunk's own lines still locate it");
    assert_eq!(content, "keep\nnew\n");
}

#[test]
fn end_of_file_requires_the_final_lines() {
    let patch = parse_patch(
        "*** Begin Patch\n\
         *** Update File: doc.txt\n\
         @@\n\
         -tail\n\
         +TAIL\n\
         *** End of File\n\
         *** End Patch\n",
    )
    .expect("patch parses");
    let chunks = &update(&patch, "doc.txt").chunks;
    assert!(chunks[0].end_of_file);
    let content = apply_update_chunks("doc.txt", "head\ntail\n", chunks).expect("hunk matches");
    assert_eq!(content, "head\nTAIL\n");

    let error = apply_update_chunks("doc.txt", "tail\nhead\n", chunks)
        .expect_err("the hunk is not at the end of the file");
    assert!(error.to_string().contains("does not match"), "{error}");
}

#[test]
fn preserves_endings_bom_and_a_missing_final_newline() {
    // Untouched bytes survive: CRLF stays CRLF, a BOM stays at the front, and a
    // file that ended without a terminator still does.
    let patch =
        parse_patch("*** Begin Patch\n*** Update File: doc.txt\n@@\n-old\n+new\n*** End Patch\n")
            .expect("patch parses");
    let chunks = &update(&patch, "doc.txt").chunks;
    for (original, expected) in [
        ("keep\r\nold\r\n", "keep\r\nnew\r\n"),
        ("\u{feff}keep\nold\n", "\u{feff}keep\nnew\n"),
        ("keep\nold", "keep\nnew"),
        ("\u{feff}keep\r\nold", "\u{feff}keep\r\nnew"),
    ] {
        assert_eq!(
            apply_update_chunks("doc.txt", original, chunks).expect("hunk matches"),
            expected,
            "{original:?}"
        );
    }
}

#[test]
fn keeps_unicode_content_intact() {
    let patch = parse_patch(
        "*** Begin Patch\n\
         *** Update File: doc.txt\n\
         @@\n\
         -こんにちは “世界”\n\
         +こんにちは “地球”\n\
         *** End Patch\n",
    )
    .expect("patch parses");
    let content = apply_update_chunks(
        "doc.txt",
        "はじめに\nこんにちは “世界”\nおわりに\n",
        &update(&patch, "doc.txt").chunks,
    )
    .expect("hunk matches");
    assert_eq!(content, "はじめに\nこんにちは “地球”\nおわりに\n");
}

#[test]
fn trailing_whitespace_differences_still_match() {
    let patch =
        parse_patch("*** Begin Patch\n*** Update File: doc.txt\n@@\n-old\n+new\n*** End Patch\n")
            .expect("patch parses");
    let content = apply_update_chunks(
        "doc.txt",
        "keep  \nold\n",
        &update(&patch, "doc.txt").chunks,
    )
    .expect("a line differing only in trailing spaces still matches");
    assert_eq!(content, "keep  \nnew\n");
}

#[test]
fn rejects_patches_that_cannot_apply_unambiguously() {
    for (patch, expected) in [
        ("", "The first line of the patch must be '*** Begin Patch'"),
        (
            "*** Begin Patch\n*** Delete File: a.txt\n",
            "The last line of the patch must be '*** End Patch'",
        ),
        (
            "*** Begin Patch\n*** End Patch\n",
            "The patch contains no file operations",
        ),
        (
            "*** Begin Patch\n*** Add File: a.txt\nnot-a-line\n*** End Patch\n",
            "must start with '+'",
        ),
        (
            "*** Begin Patch\n*** Add File: \n+x\n*** End Patch\n",
            "is missing a file path",
        ),
        (
            // Added lines need a context or a removed line to anchor them.
            "*** Begin Patch\n*** Update File: a.txt\n+not-here\n*** End Patch\n",
            "has no context or removed lines",
        ),
        (
            "*** Begin Patch\n*** Update File: a.txt\n@@\n*** End Patch\n",
            "is empty",
        ),
        (
            "*** Begin Patch\n*** Update File: a.txt\n@@\n context\n*** End Patch\n",
            "has no added or removed lines",
        ),
        (
            "*** Begin Patch\n*** Update File: a.txt\n*** Move to: a.txt\n@@\n-a\n+b\n*** End Patch\n",
            "moves \"a.txt\" onto itself",
        ),
        (
            // The end-of-file marker closes the file, so a hunk may not follow it.
            "*** Begin Patch\n*** Update File: a.txt\n@@\n-a\n+b\n*** End of File\n@@\n-c\n+d\n*** End Patch\n",
            "after '*** End of File'",
        ),
        (
            "*** Begin Patch\n*** Mutate File: a.txt\n*** End Patch\n",
            "Invalid patch line 2",
        ),
        (
            "*** Begin Patch\n\n*** Delete File: a.txt\n*** End Patch\n",
            "Unexpected blank line",
        ),
    ] {
        let error = parse_patch(patch).expect_err(patch);
        assert!(
            error.to_string().contains(expected),
            "{patch:?}: {error} does not mention {expected:?}"
        );
    }
}

#[test]
fn content_starting_with_a_marker_stays_content() -> Result<()> {
    // A file can contain a line that looks like a header; only an unindented
    // marker ends a hunk, so a context line reading `*** note` is still text.
    let patch = parse_patch(
        "*** Begin Patch\n\
         *** Update File: doc.md\n\
         @@\n\
         -*** note\n\
         +*** NOTE\n\
         *** End Patch\n",
    )?;
    let content = apply_update_chunks("doc.md", "*** note\n", &update(&patch, "doc.md").chunks)?;
    assert_eq!(content, "*** NOTE\n");
    Ok(())
}

#[test]
fn only_a_repeated_add_is_rejected() {
    // `Add File Error: Duplicate Path` is the one duplicate Codex rejects.
    let patch = parse_patch(
        "*** Begin Patch\n\
         *** Add File: a.txt\n\
         +one\n\
         *** Add File: a.txt\n\
         +two\n\
         *** End Patch\n",
    )
    .expect("each operation parses");
    assert_eq!(duplicate_add_path(&patch), Some("a.txt"));

    // Every other combination runs in patch order.
    let patch = parse_patch(
        "*** Begin Patch\n\
         *** Update File: a.txt\n\
         @@\n\
         -a\n\
         +b\n\
         *** Delete File: a.txt\n\
         *** End Patch\n",
    )
    .expect("each operation parses");
    assert_eq!(duplicate_add_path(&patch), None);
}

#[test]
fn added_file_content_ends_each_line() {
    assert_eq!(
        add_file_content(&["one".to_owned(), String::new(), "three".to_owned()]),
        "one\n\nthree\n"
    );
    assert_eq!(add_file_content(&[]), "");
}
