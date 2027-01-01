//! Project picker rows: the list, the directory draft row, and the forms.

use ratatui::text::Line;

use super::fixtures::{app_with, row_text};
use crate::project_picker::{Page, ProjectPicker, Row};
use crate::widgets::overlays::block;
use crate::widgets::{init_test_theme, text};
use vanora_core::runtime::projects::{Project, ProjectVariable};

fn picker_with(projects: Vec<Project>) -> ProjectPicker {
    let mut picker = ProjectPicker::new(None);
    picker.projects = projects;
    picker.rebuild_rows_for_tests();
    picker
}

fn project(name: &str, directories: &[&str], variables: Vec<ProjectVariable>) -> Project {
    Project {
        id: format!("id-{name}"),
        name: name.to_owned(),
        directories: directories.iter().map(std::path::PathBuf::from).collect(),
        variables,
    }
}

fn picker_rows(picker: &ProjectPicker, width: u16) -> Vec<Line<'static>> {
    let app = app_with(|app| {
        app.project_picker = Some(clone_picker(picker));
    });
    block(crate::widgets::overlays::projects::picker_block(&app, width).rows)
}

fn clone_picker(picker: &ProjectPicker) -> ProjectPicker {
    // The picker holds an editor with a cursor; the tests exercise the rows
    // the live picker paints, so a plain field copy through the public
    // constructor is what the other picker tests do too.
    let mut copy = ProjectPicker::new(None);
    copy.projects = picker.projects.clone();
    copy.rebuild_rows_for_tests();
    copy.selected = picker.selected;
    copy.page = picker.page.clone();
    copy.feedback = picker.feedback.clone();
    copy.directory_draft = picker.directory_draft.clone();
    copy
}

#[test]
fn the_list_names_every_project_and_the_new_row() {
    init_test_theme();
    let picker = picker_with(vec![project("work", &["/tmp/a", "/tmp/b"], Vec::new())]);
    let rendered = picker_rows(&picker, 80);
    let text_rows: Vec<String> = rendered.iter().map(row_text).collect();
    assert!(
        text_rows.iter().any(|row| row.contains("work")),
        "{text_rows:?}"
    );
    assert!(
        text_rows.iter().any(|row| row.contains("2 directories")),
        "{text_rows:?}"
    );
    assert!(
        text_rows.iter().any(|row| row.contains("+ New project")),
        "the create row is a visible list item: {text_rows:?}"
    );
    for row in &rendered {
        assert!(
            text::line_width(row) <= 80,
            "a row never wraps into the row below it: {:?}",
            row_text(row)
        );
    }
}

#[test]
fn an_empty_registry_says_so_and_still_offers_creation() {
    init_test_theme();
    let picker = picker_with(Vec::new());
    let text_rows: Vec<String> = picker_rows(&picker, 60).iter().map(row_text).collect();
    assert!(
        text_rows.iter().any(|row| row.contains("No projects yet")),
        "{text_rows:?}"
    );
    assert!(text_rows.iter().any(|row| row.contains("+ New project")));
}

#[test]
fn the_directories_page_shows_the_draft_line() {
    init_test_theme();
    let mut picker = picker_with(vec![project("work", &["/tmp/a"], Vec::new())]);
    picker.directory_draft = Some("/tmp/b".to_owned());
    picker.page = Page::Directories { selected: 0 };
    let text_rows: Vec<String> = picker_rows(&picker, 80).iter().map(row_text).collect();
    assert!(
        text_rows.iter().any(|row| row.contains("1. /tmp/a")),
        "{text_rows:?}"
    );
    assert!(
        text_rows.iter().any(|row| row.contains("/tmp/b")),
        "the line being typed is visible as the next entry: {text_rows:?}"
    );
}

#[test]
fn the_variable_page_masks_nothing_but_names_the_vault_state() {
    init_test_theme();
    let mut picker = picker_with(vec![project(
        "work",
        &["/tmp/a"],
        vec![ProjectVariable {
            name: "TOKEN".to_owned(),
            value: "vanora-enc:v1:sealed".to_owned(),
            vault: true,
        }],
    )]);
    picker.page = Page::Variable {
        selected: 0,
        name: crate::LineEditor::at_end("TOKEN"),
        value: crate::LineEditor::at_end("vanora-enc:v1:sealed"),
        vault: true,
        original: Some("TOKEN".to_owned()),
    };
    let text_rows: Vec<String> = picker_rows(&picker, 80).iter().map(row_text).collect();
    assert!(
        text_rows.iter().any(|row| row.contains("TOKEN")),
        "{text_rows:?}"
    );
    assert!(
        text_rows.iter().any(|row| row.contains("Vault")),
        "the vault state is named on the form: {text_rows:?}"
    );
}

#[test]
fn a_registry_error_reaches_the_panel_instead_of_closing_it() {
    init_test_theme();
    let mut picker = picker_with(Vec::new());
    picker.feedback = Some("the Vanora projects file is invalid".to_owned());
    let text_rows: Vec<String> = picker_rows(&picker, 80).iter().map(row_text).collect();
    assert!(
        text_rows
            .iter()
            .any(|row| row.contains("the Vanora projects file is invalid")),
        "{text_rows:?}"
    );
}

#[test]
fn narrow_terminals_clip_the_list_rows() {
    init_test_theme();
    let picker = picker_with(vec![project(
        "a-very-long-project-name-that-overflows",
        &["/tmp/a"],
        Vec::new(),
    )]);
    for width in [30u16, 44] {
        let rendered = picker_rows(&picker, width);
        for row in &rendered {
            assert!(
                text::line_width(row) <= usize::from(width),
                "every row clips to {width}: {:?}",
                row_text(row)
            );
        }
    }
}

#[test]
fn rows_carry_the_selection_index_the_mouse_targets() {
    init_test_theme();
    let picker = picker_with(vec![
        project("one", &["/tmp/a"], Vec::new()),
        project("two", &["/tmp/b"], Vec::new()),
    ]);
    let app = app_with(|app| {
        app.project_picker = Some(clone_picker(&picker));
    });
    let framed = super::super::projects::picker_block(&app, 80);
    assert_eq!(framed.items.len(), 3, "two projects plus the create row");
    assert_eq!(
        framed.selected_row,
        Some(1),
        "the first project is selected"
    );
    for (row, item) in &framed.items {
        assert!(*row < framed.rows.len(), "item {item} names a painted row");
    }
}

#[test]
fn the_row_type_maps_the_registry_one_to_one() {
    // The manager's rows mirror its registry: one Project row each plus the
    // create row. This contract is what the mouse target index relies on.
    let picker = picker_with(vec![
        project("one", &["/tmp/a"], Vec::new()),
        project("two", &["/tmp/b"], Vec::new()),
    ]);
    assert_eq!(picker.rows.len(), 3);
    assert_eq!(
        picker.rows[0],
        Row::Project {
            id: "id-one".to_owned(),
            name: "one".to_owned(),
            directories: 1,
        }
    );
    assert_eq!(picker.rows[2], Row::AddProject);
}
