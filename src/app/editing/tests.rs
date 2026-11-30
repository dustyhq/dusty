//! Editing behavior and application integration tests.

use crate::app::App;
use crate::app::AppEffect;
use crate::app::configuration::compile_keymaps;
use crate::app::startup::StartupTarget;
use crate::app::tests::*;
use crate::editor::CommandInvocation;
use crate::editor::CommandValue;
use crate::editor::EditorOperation;
use crate::editor::EditorTransaction;
use crate::editor::InvocationSource;
use crate::editor::UndoPolicy;
use crate::editor::input::KeyEvent;
use crate::editor::text::ByteOffset;
use crate::editor::text::ByteRange;
use crate::editor::text::TextBuffer;
use crate::ui::UiEvent;
use crate::ui::UiFold;
use crate::ui::render;
use crate::workspace::DiagnosticSeverity;
use std::collections::BTreeMap;
use std::fs;
use std::thread;
use std::time::Duration;
use std::time::Instant;
use tempfile::tempdir;

#[test]
fn startup_holds_the_first_frame_until_the_named_file_opens() {
    let root = tempdir().unwrap();
    let state = tempdir().unwrap();
    let path = root.path().join("startup.txt");
    fs::write(&path, b"file contents loaded\n").expect("startup file");
    let mut app = App::new(
        StartupTarget::File {
            workspace_root: root.path().into(),
            path: path.clone(),
            additional_files: Vec::new(),
        },
        crate::config::load_bundled_config(),
        false,
        state.path().into(),
        false,
        false,
        std::sync::Arc::new(crate::clock::SystemClock),
    )
    .unwrap();
    app.handle_event(crate::ui::UiEvent::Resize(80, 24));
    assert!(app.documents.has_startup_work());
    assert!(!app.ui.dashboard);
    app.queue_startup_reads();
    app.sync_startup_file(Duration::ZERO);
    assert_eq!(
        app.ui.startup_file,
        Some(crate::ui::render::StartupFile::Waiting)
    );
    assert_eq!(app.documents.startup_pending(), 1);
    let slow = Duration::from_secs(1);
    app.sync_startup_file(slow);
    app.reconcile_editor_windows();
    assert_eq!(
        app.ui.startup_file,
        Some(crate::ui::render::StartupFile::Slow)
    );
    let frame = render(
        &app.state,
        &app.ui,
        app.configuration.settings(),
        app.configuration.dashboard(),
        80,
        24,
    );
    let hint = app.message("opening_file", &[]);
    assert!((0..frame.grid.height()).any(|row| frame.grid.row_text(row).trim() == hint));
    wait_vfs(&mut app);
    app.sync_startup_file(Duration::ZERO);
    app.reconcile_editor_windows();
    assert!(app.ui.startup_file.is_none());
    let buffer = app.state.active_buffer_id().unwrap_or_else(|| {
        panic!(
            "startup buffer was not activated: {:?}",
            app.ui.notification
        )
    });
    assert_eq!(
        app.state.buffers[buffer].path.as_deref(),
        Some(path.as_path())
    );
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "file contents loaded\n"
    );
    let frame = render(
        &app.state,
        &app.ui,
        app.configuration.settings(),
        app.configuration.dashboard(),
        80,
        24,
    );
    assert!(
        (0..frame.grid.height())
            .any(|row| frame.grid.row_text(row).contains("file contents loaded"))
    );
    assert!(!app.documents.has_startup_work());
    assert_eq!(app.documents.startup_pending(), 0);
}

#[test]
fn deferred_startup_additional_files_restore_the_primary_buffer() {
    let (_app_dirs, mut app) = app();
    let primary = app.state.workspace_root.join("primary.txt");
    let additional = app.state.workspace_root.join("additional.txt");
    fs::write(&primary, b"primary").expect("primary");
    fs::write(&additional, b"additional").expect("additional");
    app.documents.enqueue_startup_fixture(primary.clone(), true);
    app.documents
        .enqueue_startup_fixture(additional.clone(), false);
    app.queue_startup_reads();
    wait_vfs(&mut app);
    assert_eq!(app.state.buffers.len(), 2);
    let active = app.state.active_buffer_id().expect("active primary");
    assert_eq!(
        app.state.buffers[active].path.as_deref(),
        Some(primary.as_path())
    );
    assert!(
        app.state
            .buffers
            .iter()
            .any(|(_, buffer)| { buffer.path.as_deref() == Some(additional.as_path()) })
    );
    app.state.validate_layout().expect("valid startup layout");
    // Files opened from the command line are recent files.
    let mut recent = app
        .persistence
        .recent_files()
        .iter()
        .map(|file| file.path.clone())
        .collect::<Vec<_>>();
    recent.sort();
    assert_eq!(recent, [additional, primary]);
}

#[test]
fn marks_follow_ordinary_edits_before_any_window_transition() {
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("marks.txt");
    fs::write(&path, "abc target").unwrap();
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text("abc target"), Some(path))
        .unwrap();
    app.set_dashboard_visibility(false);
    app.state.views[view].cursor = ByteOffset(4);
    app.process_effect(AppEffect::MarkSet("a".into()));
    app.state.views[view].cursor = ByteOffset(0);
    for key in ["i", "X", "escape"] {
        app.handle_configured_key(key.parse().unwrap());
    }
    assert_eq!(app.state.buffers[buffer].text.to_string(), "Xabc target");
    assert_eq!(app.persistence.marks()[0].location.byte, 5);
    app.process_effect(AppEffect::MarkJump("a".into()));
    wait_vfs(&mut app);
    assert_eq!(app.state.views[view].cursor, ByteOffset(5));
}

#[test]
fn path_completion_is_bounded_async_and_rejects_stale_requests() {
    let (_app_dirs, mut app) = app();
    fs::write(app.state.workspace_root.join("alpha.txt"), b"a").expect("alpha");
    wait_vfs(&mut app);
    app.open_prompt(crate::ui::PromptKind::Command, "e a".into());
    assert_eq!(app.documents.pending_count(), 1);
    // Leave the old listing outstanding while invalidating its query.
    app.prompt_insert("z");
    wait_vfs(&mut app);
    assert!(
        app.ui
            .prompt
            .as_ref()
            .expect("prompt")
            .completions
            .is_empty()
    );
    app.open_prompt(crate::ui::PromptKind::Command, "e a".into());
    wait_vfs(&mut app);
    assert!(
        app.ui
            .prompt
            .as_ref()
            .expect("prompt")
            .completions
            .iter()
            .any(|item| item.label == "alpha.txt")
    );
}

#[test]
fn path_completion_limits_matching_entries() {
    use crate::app::input::COMPLETION_LIMIT;
    let (_app_dirs, mut app) = app();
    for index in 0..COMPLETION_LIMIT + 10 {
        fs::write(
            app.state
                .workspace_root
                .join(format!("match-{index:04}.txt")),
            b"",
        )
        .expect("completion entry");
    }
    app.open_prompt(crate::ui::PromptKind::Command, "e match-".into());
    wait_vfs(&mut app);
    let completions = &app.ui.prompt.as_ref().expect("prompt").completions;
    assert_eq!(completions.len(), COMPLETION_LIMIT);
    assert!(
        completions
            .iter()
            .all(|item| item.label.starts_with("match-"))
    );
}

#[test]
fn path_completion_keeps_open_buffers_and_lists_directory_children() {
    let (_app_dirs, mut app) = app();
    let directory = app.state.workspace_root.join("src");
    fs::create_dir(&directory).expect("src");
    let path = directory.join("needle.rs");
    fs::write(&path, b"").expect("needle");
    app.state
        .open_text(TextBuffer::from_text(""), Some(path))
        .unwrap();
    app.set_dashboard_visibility(false);
    app.open_prompt(crate::ui::PromptKind::Command, "e needle".into());
    wait_vfs(&mut app);
    let completions = &app.ui.prompt.as_ref().expect("prompt").completions;
    assert_eq!(completions.len(), 1);
    assert_eq!(
        completions[0].label,
        format!("src{}needle.rs", std::path::MAIN_SEPARATOR)
    );

    app.open_prompt(crate::ui::PromptKind::Command, "e src/".into());
    wait_vfs(&mut app);
    let completions = &app.ui.prompt.as_ref().expect("prompt").completions;
    assert_eq!(
        completions.len(),
        1,
        "buffer and directory results are deduplicated"
    );
    assert_eq!(completions[0].label, "src/needle.rs");
    fs::write(directory.join("other.rs"), b"").expect("other");
    app.prompt_insert("o");
    wait_vfs(&mut app);
    let completions = &app.ui.prompt.as_ref().expect("prompt").completions;
    assert_eq!(completions.len(), 1);
    assert_eq!(
        completions[0].label,
        format!("src{}other.rs", std::path::MAIN_SEPARATOR)
    );
}

#[test]
fn typing_a_path_keeps_one_listing_in_flight_and_completes_the_latest_input() {
    let (_app_dirs, mut app) = app();
    fs::write(app.state.workspace_root.join("alpha.txt"), b"a").expect("alpha");
    fs::write(app.state.workspace_root.join("beta.txt"), b"b").expect("beta");
    wait_vfs(&mut app);
    app.open_prompt(crate::ui::PromptKind::Command, "e ".into());
    for character in ["a", "l", "p", "h", "a"] {
        app.prompt_insert(character);
    }
    assert!(
        app.documents.pending_count() <= 1,
        "keystrokes must not queue one directory listing each"
    );
    wait_vfs(&mut app);
    let completions = &app.ui.prompt.as_ref().expect("prompt").completions;
    assert!(completions.iter().any(|item| item.label == "alpha.txt"));
    assert!(!completions.iter().any(|item| item.label == "beta.txt"));
}

#[test]
fn command_completion_accepts_registry_items_and_preserves_invalid_input() {
    let (_app_dirs, mut app) = app();
    {
        let mut fixture = app.configuration.fixture_snapshot();
        fixture
            .settings
            .command_labels
            .insert("health.open".into(), "Vitals".into());
        app.configuration.install_fixture(fixture);
    }
    app.open_prompt(crate::ui::PromptKind::Command, "hea".into());
    let index = app
        .ui
        .prompt
        .as_ref()
        .expect("prompt")
        .completions
        .iter()
        .position(|item| item.label == "health" && item.detail == "Vitals")
        .expect("health completion");
    for _ in 0..app.ui.prompt.as_ref().expect("prompt").completions.len() {
        if app.ui.prompt.as_ref().expect("prompt").selected_completion == Some(index) {
            break;
        }
        app.prompt_complete(1);
    }
    assert_eq!(
        app.ui.prompt.as_ref().expect("prompt").selected_completion,
        Some(index)
    );
    // Enter on a chosen command runs it.
    app.submit_prompt();
    assert!(app.ui.prompt.is_none());
    assert!(!app.ui.notification_error);
    assert!(
        app.ui.notification.as_deref().is_some_and(|message| {
            message.starts_with("Dusty status ·") && message.contains("Terminal: test")
        }),
        "health command result: {:?}",
        app.ui.notification
    );
    app.open_prompt(crate::ui::PromptKind::Command, "health-not-real".into());
    app.submit_prompt();
    let prompt = app.ui.prompt.as_ref().expect("invalid prompt stays open");
    assert_eq!(prompt.input, "health-not-real");
    assert!(prompt.error.is_some());
}

#[test]
fn dot_repeats_semantic_insert_session() {
    let (_app_dirs, mut app) = app();
    app.state
        .open_text(crate::editor::text::TextBuffer::from_text("one"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    for key in ['i', 'X'] {
        app.handle_configured_key(KeyEvent::character(key));
    }
    app.handle_configured_key(KeyEvent::plain(crate::editor::input::KeyCode::Escape));
    app.handle_configured_key(KeyEvent::character('.'));
    let buffer = app.state.active_buffer_id().expect("buffer");
    assert_eq!(app.state.buffers[buffer].text.to_string(), "XXone");
    assert_eq!(app.input.repeat_plan(3, None).unwrap().len(), 3);
}

#[test]
fn a_yank_lights_up_the_yanked_text_for_a_moment() {
    let (_app_dirs, mut app) = app();
    app.state
        .open_text(
            crate::editor::text::TextBuffer::from_text("one\ntwo\n"),
            None,
        )
        .unwrap();
    app.set_dashboard_visibility(false);
    press_keys(&mut app, &["y", "y"]);
    let yanked = app.ui.yanked.clone().expect("the line lights up");
    assert_eq!(
        yanked.ranges,
        vec![crate::editor::text::ByteRange::new(ByteOffset(0), ByteOffset(4)).unwrap()]
    );
    app.handle_event(UiEvent::Resize(40, 6));
    app.reconcile_editor_windows();
    let frame = crate::ui::render(
        &app.state,
        &app.ui,
        app.configuration.settings(),
        app.configuration.dashboard(),
        40,
        6,
    );
    let lit = (0..6)
        .flat_map(|y| (0..40).map(move |x| (x, y)))
        .filter(|(x, y)| frame.grid.get(*x, *y).unwrap().style == crate::ui::Style::Search)
        .count();
    assert_eq!(lit, 3, "the three letters of `one`");
    app.update_yank_highlight();
    assert!(app.ui.yanked.is_some(), "it stays for a moment");
    std::thread::sleep(
        yanked
            .until
            .saturating_duration_since(std::time::Instant::now()),
    );
    app.update_yank_highlight();
    assert!(app.ui.yanked.is_none());
}

#[test]
fn counted_dot_overrides_the_recorded_count_and_keeps_it_for_later_repeats() {
    let (_app_dirs, mut app) = app();
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("abcdefghij"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    for key in "2x3.".chars() {
        app.handle_configured_key(KeyEvent::character(key));
    }
    assert_eq!(app.state.buffers[buffer].text.to_string(), "fghij");
    app.handle_configured_key(KeyEvent::character('.'));
    assert_eq!(app.state.buffers[buffer].text.to_string(), "ij");
    for key in "1.".chars() {
        app.handle_configured_key(KeyEvent::character(key));
    }
    assert_eq!(app.state.buffers[buffer].text.to_string(), "j");
}

#[test]
fn counted_dot_repeats_inserted_text_and_open_lines() {
    for (key, original, expected) in [
        ('i', "ABone", "ABABABABone"),
        ('a', "oABne", "oABABABABne"),
        ('o', "one\nAB", "one\nAB\nAB\nAB\nAB"),
        ('O', "AB\none", "AB\nAB\nAB\nAB\none"),
    ] {
        let (_app_dirs, mut app) = app();
        let (buffer, view) = app
            .state
            .open_text(TextBuffer::from_text("one"), None)
            .unwrap();
        app.set_dashboard_visibility(false);
        for key in [key, 'A', 'B'] {
            app.handle_configured_key(KeyEvent::character(key));
        }
        app.handle_configured_key(KeyEvent::plain(crate::editor::input::KeyCode::Escape));
        assert_eq!(app.state.buffers[buffer].text.to_string(), original);
        if key == 'i' || key == 'a' {
            app.state.views[view].cursor = ByteOffset(0);
        }
        for key in "3.".chars() {
            app.handle_configured_key(KeyEvent::character(key));
        }
        assert_eq!(
            app.state.buffers[buffer].text.to_string(),
            expected,
            "{key}"
        );
    }
}

#[test]
fn counted_search_commands_move_to_the_requested_match() {
    for (keys, cursor, expected, selected) in [
        ("3n", 0, 12, false),
        ("3N", 20, 8, false),
        ("3*", 0, 12, false),
        ("3#", 20, 8, false),
        ("3gn", 0, 10, true),
    ] {
        let (_app_dirs, mut app) = app();
        let (_, view) = app
            .state
            .open_text(TextBuffer::from_text("foo foo foo foo foo foo"), None)
            .unwrap();
        app.set_dashboard_visibility(false);
        app.ui.search_query = Some("foo".into());
        app.state.views[view].cursor = ByteOffset(cursor);
        for key in keys.chars() {
            app.handle_configured_key(KeyEvent::character(key));
        }
        assert_eq!(app.state.views[view].cursor, ByteOffset(expected), "{keys}");
        assert_eq!(
            app.state.views[view].selection.is_some(),
            selected,
            "{keys}"
        );
    }
}

#[test]
fn counted_diagnostic_commands_move_the_requested_number_of_problems() {
    use crate::app::diagnostics::DiagnosticBatch;
    use crate::app::diagnostics::DiagnosticDocument;
    use crate::app::diagnostics::DiagnosticValidity;
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("problems.rs");
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text("a\nb\nc\nd\ne\n"), Some(path.clone()))
        .unwrap();
    app.set_dashboard_visibility(false);
    let producer = crate::workspace::DiagnosticProducer::new(
        crate::workspace::DiagnosticOwner::new("fixture").unwrap(),
    );
    app.diagnostics.activate(producer.clone());
    let uri = crate::language::lsp::file_uri(&path);
    let items = [2, 4, 6, 8]
        .into_iter()
        .map(|start| crate::workspace::Diagnostic {
            uri: uri.clone(),
            version: None,
            range: ByteRange::new(ByteOffset(start), ByteOffset(start + 1)).unwrap(),
            severity: DiagnosticSeverity::Error,
            source: "fixture".into(),
            code: None,
            message: "problem".into(),
            related: Vec::new(),
            tags: Vec::new(),
            fixes: Vec::new(),
            data: None,
            timestamp: std::time::SystemTime::UNIX_EPOCH,
        })
        .collect();
    app.diagnostics
        .publish(
            DiagnosticBatch {
                disk_points: Default::default(),
                producer,
                uri,
                document: DiagnosticDocument::capture(&app.state, buffer),
                validity: DiagnosticValidity::RequestedSnapshot,
                items,
            },
            &app.state,
        )
        .unwrap();
    for key in "3]d".chars() {
        app.handle_configured_key(KeyEvent::character(key));
    }
    assert_eq!(app.state.views[view].cursor, ByteOffset(6));
    for key in "2[d".chars() {
        app.handle_configured_key(KeyEvent::character(key));
    }
    assert_eq!(app.state.views[view].cursor, ByteOffset(2));
    for key in "1000000]d".chars() {
        app.handle_configured_key(KeyEvent::character(key));
    }
    assert_eq!(app.state.views[view].cursor, ByteOffset(2));
}

#[test]
fn counted_buffer_tab_and_pane_commands_keep_their_counts() {
    let (_app_dirs, mut app) = app();
    let buffers = (0..5)
        .map(|_| {
            app.state
                .open_text(TextBuffer::from_text("text"), None)
                .unwrap()
                .0
        })
        .collect::<Vec<_>>();
    app.state.show_buffer(buffers[0]).unwrap();
    app.set_dashboard_visibility(false);
    for key in "3]b".chars() {
        app.handle_configured_key(KeyEvent::character(key));
    }
    assert_eq!(app.state.active_buffer_id(), Some(buffers[3]));
    for _ in 0..4 {
        app.process_effect(AppEffect::Layout(crate::app::windows::LayoutAction::NewTab));
    }
    let tabs = app
        .state
        .editor_tabs()
        .map(|tab| tab.id)
        .collect::<Vec<_>>();
    for key in "3gt".chars() {
        app.handle_configured_key(KeyEvent::character(key));
    }
    assert_eq!(app.state.active_tab(), Some(tabs[2]));
    for key in "2gT".chars() {
        app.handle_configured_key(KeyEvent::character(key));
    }
    assert_eq!(app.state.active_tab(), Some(tabs[0]));
    app.handle_configured_key(KeyEvent::character('g'));
    app.handle_configured_key(KeyEvent::character('t'));
    assert_eq!(app.state.active_tab(), Some(tabs[1]));
    for key in "1gt".chars() {
        app.handle_configured_key(KeyEvent::character(key));
    }
    assert_eq!(app.state.active_tab(), Some(tabs[0]));
    app.process_effect(AppEffect::Layout(crate::app::windows::LayoutAction::Split(
        crate::windows::TileAxis::Horizontal,
    )));
    let mut invocation =
        crate::editor::CommandInvocation::new("pane.resize.grow", InvocationSource::Test).unwrap();
    invocation.count = std::num::NonZeroU64::new(3);
    app.invoke(invocation);
    let crate::windows::TiledLayoutNode::Split { ratio, .. } =
        &app.state.tab_layout(tabs[0]).unwrap()
    else {
        panic!("split")
    };
    assert_eq!(*ratio, 350);
}

#[test]
fn empty_insert_sessions_preserve_the_previous_dot_change() {
    let (_app_dirs, mut app) = app();
    app.state
        .open_text(crate::editor::text::TextBuffer::from_text("abc"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    for key in ["x", "i", "escape", "."] {
        app.handle_configured_key(key.parse().unwrap());
    }
    let buffer = app.state.active_buffer_id().unwrap();
    assert_eq!(app.state.buffers[buffer].text.to_string(), "c");
}

#[test]
fn insert_cursor_motion_splits_dot_recording() {
    let (_app_dirs, mut app) = app();
    app.state
        .open_text(crate::editor::text::TextBuffer::from_text("one"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    for key in ["i", "a", "left", "b", "escape", "."] {
        app.handle_configured_key(key.parse().unwrap());
    }
    let buffer = app.state.active_buffer_id().unwrap();
    assert_eq!(app.state.buffers[buffer].text.to_string(), "bbaone");
    let view = app.state.active_view().unwrap();
    assert_eq!(app.state.views[view].cursor, ByteOffset(0));
    assert_eq!(
        app.state.views[view].mode,
        crate::editor::EditorMode::Normal
    );
    assert!(!app.ui.notification_error, "{:?}", app.ui.notification);
}

#[test]
fn normalized_multiline_character_repeat_preserves_lines_and_end_column() {
    let (_app_dirs, mut app) = app();
    app.state
        .open_text(
            crate::editor::text::TextBuffer::from_text("ab\ncd\n0123456789\nuvwxyz"),
            None,
        )
        .unwrap();
    app.set_dashboard_visibility(false);
    for key in ["l", "v", "j", "h", "d", "j", "."] {
        app.handle_configured_key(key.parse().unwrap());
    }
    let buffer = app.state.active_buffer_id().unwrap();
    assert_eq!(app.state.buffers[buffer].text.to_string(), "ad\n0vwxyz");
}

#[test]
fn multiline_visual_repeat_at_document_end_deletes_the_remaining_text() {
    for terminated in [false, true] {
        let (_app_dirs, mut app) = app();
        let source = format!("ab\ncd\n0123456789{}", if terminated { "\n" } else { "" });
        app.state
            .open_text(crate::editor::text::TextBuffer::from_text(&source), None)
            .unwrap();
        app.set_dashboard_visibility(false);
        for key in ["l", "v", "j", "h", "d", "G", "$", "."] {
            app.handle_configured_key(key.parse().unwrap());
        }
        let buffer = app.state.active_buffer_id().unwrap();
        assert_eq!(app.state.buffers[buffer].text.to_string(), "ad\n012345678");
        assert!(!app.ui.notification_error, "{:?}", app.ui.notification);
    }
}

#[test]
fn normalized_visual_comment_and_surround_keep_operator_arguments() {
    for (operator, argument, value, expected) in [
        ("surround_add", "character", ")", "(ab) (cd)"),
        ("comment", "comment", "//", "// ab\n// cd"),
    ] {
        let (_app_dirs, mut app) = app();
        let source = if operator == "comment" {
            "ab\ncd"
        } else {
            "ab cd"
        };
        app.state
            .open_text(crate::editor::text::TextBuffer::from_text(source), None)
            .unwrap();
        app.set_dashboard_visibility(false);
        for key in ["v", "l"] {
            app.handle_configured_key(key.parse().unwrap());
        }
        app.invoke(
            crate::editor::CommandInvocation::new("edit.operator", InvocationSource::Test)
                .unwrap()
                .with_argument("operator", CommandValue::String(operator.into()))
                .with_argument("motion", CommandValue::String("visual".into()))
                .with_argument("linewise", CommandValue::Bool(false))
                .with_argument(argument, CommandValue::String(value.into())),
        );
        let view = app.state.active_view().unwrap();
        app.state.views[view].cursor = ByteOffset(if operator == "comment" { 6 } else { 5 });
        app.state.views[view].selection = None;
        app.state.views[view].mode = crate::editor::EditorMode::Normal;
        app.handle_configured_key(".".parse().unwrap());
        let buffer = app.state.active_buffer_id().unwrap();
        assert_eq!(app.state.buffers[buffer].text.to_string(), expected);
    }
}

#[test]
fn normalized_visual_indent_repeats_the_level_count() {
    let (_app_dirs, mut app) = app();
    app.state
        .open_text(crate::editor::text::TextBuffer::from_text("a\nb"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    for key in ["V", "3", ">", "j", "."] {
        app.handle_configured_key(key.parse().unwrap());
    }
    let buffer = app.state.active_buffer_id().unwrap();
    let indent = " ".repeat(app.state.policy.indent_width * 3);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        format!("{indent}a\n{indent}b")
    );
}

#[test]
fn counted_insert_and_dot_preserve_the_insertion_count() {
    let (_app_dirs, mut app) = app();
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text("z"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    press_keys(&mut app, &["3", "i", "a", "b", "c", "escape"]);
    assert_eq!(app.state.buffers[buffer].text.to_string(), "abcabcabcz");
    assert_eq!(app.state.views[view].cursor, ByteOffset(8));
    press_keys(&mut app, &["$", "."]);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "abcabcabcabcabcabcz"
    );
    press_keys(&mut app, &["u"]);
    assert_eq!(app.state.buffers[buffer].text.to_string(), "abcabcabcz");
}

#[test]
fn visual_comment_and_surround_dot_retain_operator_arguments() {
    let (_comment_dirs, mut comment) = app();
    let path = comment.state.workspace_root.join("repeat.rs");
    let (buffer, _) = comment
        .state
        .open_text(TextBuffer::from_text("a\nb\n"), Some(path))
        .unwrap();
    comment.set_dashboard_visibility(false);
    press_keys(&mut comment, &["V", "g", "c", "j", "."]);
    assert_eq!(
        comment.state.buffers[buffer].text.to_string(),
        "// a\n// b\n"
    );

    let (_surround_dirs, mut surround) = app();
    let (buffer, _) = surround
        .state
        .open_text(TextBuffer::from_text("ab\ncd\n"), None)
        .unwrap();
    surround.set_dashboard_visibility(false);
    press_keys(
        &mut surround,
        &["v", "l", "g", "s", "a", ")", "j", "0", "."],
    );
    assert_eq!(
        surround.state.buffers[buffer].text.to_string(),
        "(ab)\n(cd)\n"
    );
}

#[test]
fn visual_indent_dot_retains_the_number_of_levels() {
    let (_app_dirs, mut app) = app();
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("a\nb\n"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    press_keys(&mut app, &["V", "2", ">", "j", "."]);
    let level = if app.state.policy.expand_tabs {
        " ".repeat(app.state.policy.indent_width)
    } else {
        "\t".into()
    };
    let indent = level.repeat(2);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        format!("{indent}a\n{indent}b\n")
    );
}

#[test]
fn normalized_characterwise_and_linewise_changes_repeat_without_selection() {
    let (_character_dirs, mut character) = app();
    character
        .state
        .open_text(crate::editor::text::TextBuffer::from_text("abcdef"), None)
        .unwrap();
    character.set_dashboard_visibility(false);
    for key in ['v', 'l', 'd', 'l', '.'] {
        character.handle_configured_key(KeyEvent::character(key));
    }
    let buffer = character
        .state
        .active_buffer_id()
        .expect("character buffer");
    assert_eq!(character.state.buffers[buffer].text.to_string(), "cf");

    let (_line_dirs, mut line) = app();
    line.state
        .open_text(
            crate::editor::text::TextBuffer::from_text("a\nb\nc\nd\n"),
            None,
        )
        .unwrap();
    line.set_dashboard_visibility(false);
    for key in ['V', 'j', 'd', '.'] {
        line.handle_configured_key(KeyEvent::character(key));
    }
    let buffer = line.state.active_buffer_id().expect("line buffer");
    assert_eq!(line.state.buffers[buffer].text.to_string(), "");
}

#[test]
fn normalized_multiline_character_repeat_keeps_its_last_line_extent() {
    for reverse in [false, true] {
        let (_app_dirs, mut app) = app();
        let (buffer, view) = app
            .state
            .open_text(
                crate::editor::text::TextBuffer::from_text(
                    "abc\ne\u{301}fg\n0123456789\ne\u{301}xyz\n",
                ),
                None,
            )
            .unwrap();
        app.set_dashboard_visibility(false);
        let (anchor, head) = if reverse { (4, 1) } else { (1, 4) };
        app.state.views[view].cursor = ByteOffset(head);
        app.state.views[view].mode = crate::editor::EditorMode::VisualChar;
        app.state.views[view].selection = Some(crate::editor::Selection {
            anchor: ByteOffset(anchor),
            head: ByteOffset(head),
            kind: crate::editor::SelectionKind::Character,
        });
        app.handle_configured_key(KeyEvent::character('d'));
        assert_eq!(
            app.state.buffers[buffer].text.to_string(),
            "afg\n0123456789\ne\u{301}xyz\n"
        );
        app.state.views[view].cursor = ByteOffset(4);
        app.handle_configured_key(KeyEvent::character('.'));
        assert_eq!(app.state.buffers[buffer].text.to_string(), "afg\nxyz\n");
        app.state.views[view].cursor = ByteOffset(6);
        app.handle_configured_key(KeyEvent::character('.'));
        assert_eq!(app.state.buffers[buffer].text.to_string(), "afg\nxy");
    }
}

#[test]
fn normalized_block_repeat_does_not_insert_on_the_trailing_phantom_line() {
    let (_app_dirs, mut app) = app();
    let (buffer, view) = app
        .state
        .open_text(
            crate::editor::text::TextBuffer::from_text("ab\ncd\nef\n"),
            None,
        )
        .unwrap();
    app.set_dashboard_visibility(false);
    app.handle_configured_key("ctrl-v".parse().unwrap());
    for key in ['j', 'c', 'Z'] {
        app.handle_configured_key(KeyEvent::character(key));
    }
    app.handle_configured_key(KeyEvent::plain(crate::editor::input::KeyCode::Escape));
    app.state.views[view].cursor = ByteOffset(6);
    app.handle_configured_key(KeyEvent::character('.'));
    assert_eq!(app.state.buffers[buffer].text.to_string(), "Zb\nZd\nZf\n");
}

#[test]
fn normalized_blockwise_change_repeats_without_a_stale_selection() {
    let (_app_dirs, mut app) = app();
    app.state
        .open_text(
            crate::editor::text::TextBuffer::from_text("abc\ndef\nghi\njkl"),
            None,
        )
        .unwrap();
    app.set_dashboard_visibility(false);
    app.handle_configured_key("ctrl-v".parse().expect("block key"));
    app.handle_configured_key(KeyEvent::character('l'));
    app.handle_configured_key(KeyEvent::character('j'));
    app.handle_configured_key(KeyEvent::character('c'));
    app.handle_configured_key(KeyEvent::character('Z'));
    app.handle_configured_key(KeyEvent::plain(crate::editor::input::KeyCode::Escape));
    app.handle_configured_key(KeyEvent::character('j'));
    app.handle_configured_key(KeyEvent::character('j'));
    app.handle_configured_key(KeyEvent::character('.'));
    let buffer = app.state.active_buffer_id().expect("buffer");
    assert_eq!(app.state.buffers[buffer].text.to_string(), "Zc\nZf\nZi\nZl");
}

#[test]
fn normalized_block_change_skips_new_ragged_and_empty_rows() {
    let (_app_dirs, mut app) = app();
    let (buffer, view) = app
        .state
        .open_text(
            crate::editor::text::TextBuffer::from_text("abcd\nx\npqrs\né---\n\n界--"),
            None,
        )
        .unwrap();
    app.set_dashboard_visibility(false);
    app.state.views[view].cursor = ByteOffset(10);
    app.state.views[view].mode = crate::editor::EditorMode::VisualBlock;
    app.state.views[view].selection = Some(crate::editor::Selection {
        anchor: ByteOffset(2),
        head: ByteOffset(10),
        kind: crate::editor::SelectionKind::Block,
    });
    for key in [
        KeyEvent::character('c'),
        KeyEvent::character('Z'),
        KeyEvent::plain(crate::editor::input::KeyCode::Escape),
    ] {
        app.handle_configured_key(key);
    }
    // Repeat the two-column block at display column two, after é and one dash.
    let destination = app.state.buffers[buffer]
        .text
        .to_string()
        .find("é-")
        .unwrap()
        + "é-".len();
    app.state.views[view].cursor = ByteOffset(destination);
    app.state.views[view].selection = None;
    app.handle_configured_key(KeyEvent::character('.'));
    let buffer = app.state.active_buffer_id().expect("buffer");
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "abZ\nx\npqZ\né-Z\n\n界Z"
    );
}

#[test]
fn replace_mode_session_is_semantically_repeatable() {
    let (_app_dirs, mut app) = app();
    app.state
        .open_text(crate::editor::text::TextBuffer::from_text("abc"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    app.handle_configured_key(KeyEvent::character('R'));
    app.handle_configured_key(KeyEvent::character('X'));
    app.handle_configured_key(KeyEvent::plain(crate::editor::input::KeyCode::Escape));
    app.handle_configured_key(KeyEvent::character('l'));
    app.handle_configured_key(KeyEvent::character('.'));
    let buffer = app.state.active_buffer_id().expect("buffer");
    assert_eq!(app.state.buffers[buffer].text.to_string(), "XXc");
}

#[test]
fn surround_find_keeps_the_target_separate_from_the_delimiter() {
    for (keys, expected) in [("gsafX)", "(abcX)def"), ("gsatX]", "[abc]Xdef")] {
        let (_app_dirs, mut app) = app();
        app.state
            .open_text(TextBuffer::from_text("abcXdef"), None)
            .unwrap();
        app.set_dashboard_visibility(false);
        for key in keys.chars() {
            app.handle_configured_key(KeyEvent::character(key));
        }
        let buffer = app.state.active_buffer_id().unwrap();
        assert_eq!(app.state.buffers[buffer].text.to_string(), expected);
    }
}

#[test]
fn command_line_macro_recording_is_stopped_by_the_normal_toggle() {
    let (_app_dirs, mut app) = app();
    app.state
        .open_text(TextBuffer::from_text("abcde"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    app.open_prompt(
        crate::ui::PromptKind::Command,
        "macro.record.start register=a".into(),
    );
    app.submit_prompt();
    for key in ['x', 'q', '@', 'a'] {
        app.handle_configured_key(KeyEvent::character(key));
    }
    let buffer = app.state.active_buffer_id().unwrap();
    assert_eq!(app.state.buffers[buffer].text.to_string(), "cde");
}

#[test]
fn blockwise_visual_commands_record_and_replay_as_typed_macro_invocations() {
    let (_app_dirs, mut app) = app();
    app.state
        .open_text(
            crate::editor::text::TextBuffer::from_text("abc\ndef\nghi\njkl"),
            None,
        )
        .unwrap();
    app.set_dashboard_visibility(false);
    app.handle_configured_key(KeyEvent::character('q'));
    app.handle_configured_key(KeyEvent::character('a'));
    app.handle_configured_key("ctrl-v".parse().expect("block key"));
    for key in ['l', 'j', 'd', 'q', 'j', 'j', '@', 'a'] {
        app.handle_configured_key(KeyEvent::character(key));
    }
    let buffer = app.state.active_buffer_id().expect("buffer");
    assert_eq!(app.state.buffers[buffer].text.to_string(), "c\nf\ni\nl");
}

#[test]
fn explicit_macro_commands_and_q_share_recording_state() {
    let (_app_dirs, mut app) = app();
    app.state
        .open_text(TextBuffer::from_text("abc"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    let start = crate::editor::CommandInvocation::new("macro.record.start", InvocationSource::Test)
        .unwrap()
        .with_argument("register", CommandValue::String("a".into()));
    app.invoke(start.clone());
    app.handle_configured_key(KeyEvent::character('x'));
    app.handle_configured_key(KeyEvent::character('q'));
    assert_eq!(app.state.registers.get_macro('a').unwrap().len(), 1);
    assert!(app.input.pending_context().is_none());
    app.invoke(start);
    app.invoke(
        crate::editor::CommandInvocation::new("macro.record.stop", InvocationSource::Test).unwrap(),
    );
    app.handle_configured_key(KeyEvent::character('q'));
    assert_eq!(
        app.input.pending_context(),
        Some(crate::editor::input::PendingInputContext::MacroRecord)
    );
    app.handle_configured_key(KeyEvent::character('b'));
    app.handle_configured_key(KeyEvent::character('q'));
    assert!(app.state.registers.get_macro('b').is_some());
}

#[test]
fn macros_record_command_line_edits_once() {
    let (_app_dirs, mut app) = app();
    app.state
        .open_text(crate::editor::text::TextBuffer::from_text("abcde"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    for key in ["q", "a", ":"] {
        app.handle_configured_key(key.parse().unwrap());
    }
    for character in "edit.delete_char".chars() {
        app.handle_configured_key(KeyEvent::character(character));
    }
    for key in ["enter", "q", "@", "a"] {
        app.handle_configured_key(key.parse().unwrap());
    }
    let buffer = app.state.active_buffer_id().unwrap();
    assert_eq!(app.state.buffers[buffer].text.to_string(), "cde");
    let recorded = app.state.registers.get_macro('a').unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].id.as_str(), "edit.delete_char");
}

#[test]
fn macro_edits_replace_the_previous_dot_change() {
    let (_app_dirs, mut app) = app();
    app.state
        .open_text(crate::editor::text::TextBuffer::from_text("abc"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    for key in ["q", "a", "i", "X", "escape", "q", "x", "@", "a", "."] {
        app.handle_configured_key(key.parse().unwrap());
    }
    let buffer = app.state.active_buffer_id().unwrap();
    assert_eq!(app.state.buffers[buffer].text.to_string(), "XXabc");
}

#[test]
fn direct_macro_commands_keep_the_recording_grammar_in_sync() {
    let (_app_dirs, mut app) = app();
    app.state
        .open_text(crate::editor::text::TextBuffer::from_text("abcd"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    for key in ["q", "a", "x"] {
        app.handle_configured_key(key.parse().unwrap());
    }
    app.invoke(
        crate::editor::CommandInvocation::new("macro.record.stop", InvocationSource::Test).unwrap(),
    );
    for key in ["q", "b", "x", "q"] {
        app.handle_configured_key(key.parse().unwrap());
    }
    assert_eq!(app.state.registers.get_macro('a').unwrap().len(), 1);
    assert_eq!(app.state.registers.get_macro('b').unwrap().len(), 1);
    app.invoke(
        crate::editor::CommandInvocation::new("macro.record.start", InvocationSource::Test)
            .unwrap()
            .with_argument("register", CommandValue::String("c".into())),
    );
    for key in ["x", "q"] {
        app.handle_configured_key(key.parse().unwrap());
    }
    assert_eq!(app.state.registers.get_macro('c').unwrap().len(), 1);
}

#[test]
fn macro_replay_honors_configured_counts() {
    let (_app_dirs, mut app) = app();
    app.state
        .open_text(crate::editor::text::TextBuffer::from_text("abcde"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    for key in ['q', 'a', 'x', 'q'] {
        app.handle_configured_key(KeyEvent::character(key));
    }
    app.show_error("an unrelated earlier error");
    for key in ['3', '@', 'a'] {
        app.handle_configured_key(KeyEvent::character(key));
    }
    let buffer = app.state.active_buffer_id().expect("buffer");
    assert_eq!(app.state.buffers[buffer].text.to_string(), "e");
}

#[test]
fn counted_macro_replay_stops_when_a_nested_macro_fails() {
    let (_app_dirs, mut app) = app();
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("abcdef"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    // b calls a, which does not exist. Neither b's deletion nor its next repetition may run.
    let replay = crate::editor::CommandInvocation::new("macro.replay", InvocationSource::Test)
        .unwrap()
        .with_argument("register", CommandValue::String("a".into()));
    let delete =
        crate::editor::CommandInvocation::new("edit.delete_char", InvocationSource::Test).unwrap();
    app.state
        .registers
        .set_macro('b', vec![delete.clone(), replay, delete]);
    assert!(!app.process_effect_checked(AppEffect::MacroReplay {
        register: 'b',
        count: 3
    }));
    assert_eq!(app.state.buffers[buffer].text.to_string(), "bcdef");
    assert_eq!(app.input.replay_depth(), 0);
    assert!(app.ui.notification_error);
}

#[test]
fn root_key_hints_keep_editor_text_visible_above_a_twelve_row_dock() {
    let mut session =
        crate::app::tests::driver::TestSession::new(crate::config::load_bundled_config());
    let app = session.application_mut();
    app.state
        .open_text(
            crate::editor::text::TextBuffer::from_text("source text remains visible"),
            None,
        )
        .unwrap();
    app.set_dashboard_visibility(false);
    session.terminal_fixture();
    session
        .place_terminal(crate::windows::WindowPlacement::Docked {
            edge: crate::windows::DockEdge::Bottom,
            size: 12,
        })
        .unwrap();
    session.terminal_unfocus();
    let before = session.frame();
    let source_row = (0..before.grid.height())
        .find(|&row| {
            before
                .grid
                .row_text(row)
                .contains("source text remains visible")
        })
        .expect("source text should be visible before opening key hints");

    session.key("space");
    session.advance_input(Duration::from_millis(500));
    let hints = session.projection().key_hints.as_ref().unwrap();
    assert_eq!(hints.prefix, "space");
    assert!(hints.rows.iter().any(|hint| hint.next_key == "x"));
    let frame = session.frame();
    assert!((0..10).any(|y| frame.grid.row_text(y).contains("Keys: space")));
    assert!((0..10).any(|y| frame.grid.row_text(y).contains("[x]")));
    assert!(frame.grid.row_text(source_row).contains("source text"));
    assert_eq!(
        frame.grid.get(18, 0).unwrap().style,
        crate::ui::Style::KeyHintBorder
    );
}

#[test]
fn key_hint_lifecycle_tracks_exact_prefix_delay_and_cancellation() {
    let (_app_dirs, mut app) = app();
    let clock = std::sync::Arc::new(crate::clock::ManualClock::new(
        std::time::UNIX_EPOCH,
        Instant::now(),
    ));
    app.clock = clock.clone();
    app.state
        .open_text(crate::editor::text::TextBuffer::from_text("hint"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    {
        let mut fixture = app.configuration.fixture_snapshot();
        fixture.settings.ui.key_hints.delay_ms = 0;
        app.configuration.install_fixture(fixture);
    }
    app.handle_configured_key("space".parse().expect("leader"));
    assert_eq!(
        app.input
            .mapping_prefix()
            .map(|prefix| (prefix, app.input.mapping_deadline())),
        Some(("space", None))
    );
    app.update_key_hint_ui();
    assert_eq!(
        app.ui.key_hints.as_ref().map(|hints| hints.prefix.as_str()),
        Some("space")
    );
    app.flush_keymap_timeout();
    assert!(app.input.mapping_pending());
    assert!(app.ui.key_hints.is_some());
    app.handle_configured_key(KeyEvent::character('f'));
    assert_eq!(app.input.mapping_prefix(), Some("space f"));
    app.update_key_hint_ui();
    assert_eq!(
        app.ui.key_hints.as_ref().map(|hints| hints.prefix.as_str()),
        Some("space f")
    );
    app.handle_configured_key(KeyEvent::character('b'));
    app.update_key_hint_ui();
    assert!(!app.input.mapping_pending());
    assert!(app.ui.key_hints.is_none());

    app.close_picker();
    {
        let mut fixture = app.configuration.fixture_snapshot();
        fixture.settings.ui.key_hints.delay_ms = 500;
        app.configuration.install_fixture(fixture);
    }
    app.handle_configured_key("space".parse().expect("leader"));
    app.update_key_hint_ui();
    assert!(app.ui.key_hints.is_none());
    clock.advance(Duration::from_millis(600));
    app.update_key_hint_ui();
    assert!(app.ui.key_hints.is_some());
    {
        let mut fixture = app.configuration.fixture_snapshot();
        fixture.settings.ui.key_hints.enabled = false;
        app.configuration.install_fixture(fixture);
    }
    app.update_key_hint_ui();
    assert!(app.ui.key_hints.is_none());
    {
        let mut fixture = app.configuration.fixture_snapshot();
        fixture.settings.ui.key_hints.enabled = true;
        app.configuration.install_fixture(fixture);
    }
    app.handle_configured_paste("x".into());
    assert!(!app.input.mapping_pending());
    assert!(app.ui.key_hints.is_none());

    app.handle_configured_key("space".parse().expect("leader"));
    app.open_prompt(crate::ui::PromptKind::WorkspaceTrust, String::new());
    assert!(!app.input.mapping_pending());
    assert!(app.ui.key_hints.is_none());
    app.close_prompt();
    app.handle_configured_key("space".parse().expect("leader"));
    app.handle_event(crate::ui::UiEvent::FocusLost);
    assert!(!app.input.mapping_pending());
    assert!(app.ui.key_hints.is_none());
}

#[test]
fn key_hint_timeout_reload_and_pass_through_never_leave_stale_actions() {
    let (_app_dirs, mut app) = app();
    let clock = std::sync::Arc::new(crate::clock::ManualClock::new(
        std::time::UNIX_EPOCH,
        Instant::now(),
    ));
    app.clock = clock.clone();
    let mut loaded = crate::config::load_bundled_config().keymaps;
    loaded.entries.extend([
        crate::config::KeymapEntry {
            id: "user.test.ambiguous-exact".into(),
            context: Some("dashboard".into()),
            mode: String::new(),
            keys: Some("x".into()),
            command: Some("health.open".into()),
            arguments: BTreeMap::new(),
            unmap: false,
            disable: false,
            pass_through: false,
            desc: None,
        },
        crate::config::KeymapEntry {
            id: "user.test.ambiguous-long".into(),
            context: Some("dashboard".into()),
            mode: String::new(),
            keys: Some("x y".into()),
            command: Some("file.new".into()),
            arguments: BTreeMap::new(),
            unmap: false,
            disable: false,
            pass_through: false,
            desc: None,
        },
        crate::config::KeymapEntry {
            id: "user.test.hidden-pass-through".into(),
            context: Some("editor".into()),
            mode: "normal".into(),
            keys: Some("<leader> f z".into()),
            command: None,
            arguments: BTreeMap::new(),
            unmap: false,
            disable: false,
            pass_through: true,
            desc: None,
        },
        crate::config::KeymapEntry {
            id: "user.test.lower-command-pass-through".into(),
            context: Some("editor".into()),
            mode: "normal".into(),
            keys: Some("<leader> f p".into()),
            command: None,
            arguments: BTreeMap::new(),
            unmap: false,
            disable: false,
            pass_through: true,
            desc: None,
        },
    ]);
    let (keymaps, diagnostic) = compile_keymaps(
        &app.commands,
        &loaded,
        &app.configuration.settings().input.keymaps,
    );
    assert!(diagnostic.is_none(), "{diagnostic:?}");
    app.configuration.install_bindings(keymaps, false);
    assert!(
        app.configuration
            .keymaps()
            .hints_for_prefix(
                "editor.normal",
                "space f",
                &app.configuration.settings().command_labels,
            )
            .is_some_and(|projection| {
                !projection.rows.iter().any(|row| row.next_key == "z")
                    && projection.rows.iter().any(|row| {
                        row.next_key == "p"
                            && row.mappings.iter().any(|mapping| {
                                mapping.command.as_deref() == Some("workspace.root.list")
                            })
                    })
            })
    );

    {
        let mut fixture = app.configuration.fixture_snapshot();
        fixture.settings.ui.key_hints.delay_ms = 0;
        app.configuration.install_fixture(fixture);
    }
    app.handle_key_in_context("dashboard", KeyEvent::character('x'));
    app.update_key_hint_ui();
    assert!(app.input.mapping_pending());
    assert!(app.ui.key_hints.is_some());
    clock.advance(Duration::from_millis(
        app.configuration.settings().input.mapping_timeout_ms + 1,
    ));
    app.flush_keymap_timeout();
    assert!(!app.input.mapping_pending());
    assert!(app.ui.key_hints.is_none());

    app.handle_key_in_context("dashboard", KeyEvent::character('x'));
    assert!(app.input.mapping_pending());
    let mut candidate = crate::config::load_bundled_config();
    candidate.config.input.keymaps.leader = ",".into();
    app.apply_configuration_candidate(candidate, false)
        .expect("accepted configuration");
    assert!(!app.input.mapping_pending());
    assert!(app.ui.key_hints.is_none());
}

#[test]
fn an_unfinished_insert_mapping_types_its_keys() {
    for (snippet, context, mode) in [
        (false, "editor", "insert"),
        (true, "editor", "insert"),
        (true, "snippet", ""),
    ] {
        let (_app_dirs, mut app) = app();
        let clock = std::sync::Arc::new(crate::clock::ManualClock::new(
            std::time::UNIX_EPOCH,
            Instant::now(),
        ));
        app.clock = clock.clone();
        let mut loaded = crate::config::load_bundled_config().keymaps;
        loaded.entries.push(crate::config::KeymapEntry {
            id: "user.test.jk".into(),
            context: Some(context.into()),
            mode: mode.into(),
            keys: Some("j k".into()),
            command: Some("input.cancel".into()),
            arguments: BTreeMap::new(),
            unmap: false,
            disable: false,
            pass_through: false,
            desc: None,
        });
        let (keymaps, diagnostic) = compile_keymaps(
            &app.commands,
            &loaded,
            &app.configuration.settings().input.keymaps,
        );
        assert!(diagnostic.is_none(), "{diagnostic:?}");
        app.configuration.install_bindings(keymaps, false);
        let (buffer, view) = app
            .state
            .open_text(TextBuffer::from_text(""), None)
            .unwrap();
        app.set_dashboard_visibility(false);
        if snippet {
            app.input.install_snippet(
                crate::app::language::snippets::SnippetDocument {
                    editor: &app.state.window_version(),
                    buffer,
                    text: &app.state.buffers[buffer].text,
                    view: Some(view),
                },
                ByteOffset(0),
                crate::language::lsp::parse_snippet("${1:}$0", 1024)
                    .unwrap()
                    .tabstops,
            );
        }
        let text = |app: &App| {
            app.state.buffers[app.state.views[view].buffer]
                .text
                .to_string()
        };

        app.handle_configured_key(KeyEvent::character('i'));
        app.handle_configured_key(KeyEvent::character('j'));
        app.handle_configured_key(KeyEvent::character('a'));
        assert_eq!(text(&app), "ja");
        if snippet {
            assert_eq!(app.input.snippet_buffer(), Some(buffer));
        }

        app.handle_configured_key(KeyEvent::character('j'));
        app.update_key_hint_ui();
        assert!(app.input.mapping_pending());
        clock.advance(Duration::from_millis(
            app.configuration.settings().input.mapping_timeout_ms + 1,
        ));
        app.flush_keymap_timeout();
        assert_eq!(text(&app), "jaj");

        app.handle_configured_key(KeyEvent::character('j'));
        app.handle_configured_paste("foo".into());
        assert_eq!(text(&app), "jajjfoo");
        assert!(!app.input.mapping_pending());
        if snippet {
            assert_eq!(app.input.snippet_buffer(), Some(buffer));
        }

        app.handle_configured_key(KeyEvent::character('j'));
        app.handle_configured_key(KeyEvent::character('k'));
        assert_eq!(text(&app), "jajjfoo");
        assert_eq!(
            app.state.views[view].mode,
            crate::editor::EditorMode::Normal
        );
    }
}

#[test]
fn snippet_keys_only_route_in_the_owning_buffer() {
    let (_app_dirs, mut app) = app();
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text("one two"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    app.input.install_snippet(
        crate::app::language::snippets::SnippetDocument {
            editor: &app.state.window_version(),
            buffer,
            text: &app.state.buffers[buffer].text,
            view: Some(view),
        },
        ByteOffset(0),
        crate::language::lsp::parse_snippet("${1:one} ${2:two}", 1024)
            .unwrap()
            .tabstops,
    );
    let (other, _) = app
        .state
        .open_text(TextBuffer::from_text(""), None)
        .unwrap();
    press_keys(&mut app, &["i", "tab"]);
    assert!(!app.state.buffers[other].text.to_string().is_empty());
    assert_eq!(app.state.buffers[buffer].text.to_string(), "one two");
    assert_eq!(app.state.active_buffer_id(), Some(other));
}

#[test]
fn timeout_executes_an_earlier_exact_mapping_and_replays_its_suffix() {
    let (_app_dirs, mut app) = app();
    let clock = std::sync::Arc::new(crate::clock::ManualClock::new(
        std::time::UNIX_EPOCH,
        Instant::now(),
    ));
    app.clock = clock.clone();
    let mut loaded = crate::config::load_bundled_config().keymaps;
    for (id, keys, command) in [
        ("short", "x", "edit.delete_char"),
        ("long", "x y z", "file.new"),
    ] {
        loaded.entries.push(crate::config::KeymapEntry {
            id: format!("user.test.{id}"),
            context: Some("editor".into()),
            mode: "normal".into(),
            keys: Some(keys.into()),
            command: Some(command.into()),
            arguments: BTreeMap::new(),
            unmap: false,
            disable: false,
            pass_through: false,
            desc: None,
        });
    }
    let (keymaps, diagnostic) = compile_keymaps(
        &app.commands,
        &loaded,
        &app.configuration.settings().input.keymaps,
    );
    assert!(diagnostic.is_none(), "{diagnostic:?}");
    app.configuration.install_bindings(keymaps, false);
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("abc"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    press_keys(&mut app, &["x", "y"]);
    clock.advance(Duration::from_millis(
        app.configuration.settings().input.mapping_timeout_ms + 1,
    ));
    app.flush_keymap_timeout();
    assert_eq!(app.state.buffers[buffer].text.to_string(), "bc");
    // Replayed y starts the ordinary yank operator.
    assert!(app.input.grammar_pending());
}

#[test]
fn delayed_open_preserves_newer_unsaved_canonical_buffer_and_closed_reload_cannot_reopen_it() {
    let (_app_dirs, mut app) = app();
    let root = app.state.workspace_root.clone();
    let state_directory = app.workspace.state_path().parent().unwrap().to_path_buf();
    let path = app.state.workspace_root.join("late.txt");
    fs::write(&path, b"disk").unwrap();
    app.start_open(path.clone());
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("new unsaved"), Some(path.clone()))
        .unwrap();
    app.state.set_buffer_dirty(buffer, true);
    wait_vfs(&mut app);
    assert_eq!(app.state.buffers[buffer].text.to_string(), "new unsaved");
    assert!(app.state.buffers[buffer].dirty);
    app.start_reload(true);
    app.close_active_buffer(true);
    wait_vfs(&mut app);
    assert!(!app.state.buffers.contains_key(buffer));
    assert!(
        app.state
            .buffers
            .values()
            .all(|b| b.path.as_ref() != Some(&path))
    );
    drop(app);
    fs::remove_dir_all(root).unwrap();
    fs::remove_dir_all(state_directory).unwrap();
}

/// Includes startup VFS submission/read/decode, editor+window publication and
/// final primary selection, but not rendering or general process startup.
#[test]
#[ignore = "explicit startup lifecycle cost probe"]
pub(in crate::app) fn startup_lifecycle_cost_probe() {
    use crate::app::plugins::Plugins;
    let (_app_dirs, mut app) = app();
    let root = app.state.workspace_root.clone();
    let state_directory = app.workspace.state_path().parent().unwrap().to_path_buf();
    let bytes = "0123456789abcdef\n".repeat(3856);
    for n in 0..4 {
        let path = app.state.workspace_root.join(format!("file-{n}.txt"));
        fs::write(&path, &bytes).unwrap();
        app.documents.enqueue_startup_fixture(path, n == 0);
    }
    let baseline = (
        crate::windows::WindowGraph::test_clone_count(),
        crate::editor::EditorState::test_clone_count(),
        Plugins::fixture_window_clone_count(),
        TextBuffer::test_materializations(),
    );
    eprintln!("DUSTY_ALLOC_START");
    let start = Instant::now();
    app.queue_startup_reads();
    wait_vfs(&mut app);
    let elapsed = start.elapsed().as_nanos();
    eprintln!("DUSTY_ALLOC_END");
    let materializations = TextBuffer::test_materializations();
    println!(
        "startup_files=4 bytes_per_file={} elapsed_ns={elapsed} graph_copies={} editor_copies={} host_copies={} text_decodes={} text_displays={}",
        bytes.len(),
        crate::windows::WindowGraph::test_clone_count() - baseline.0,
        crate::editor::EditorState::test_clone_count() - baseline.1,
        Plugins::fixture_window_clone_count() - baseline.2,
        materializations.0 - baseline.3.0,
        materializations.1 - baseline.3.1
    );
    assert_eq!(app.state.buffers.len(), 4);
    assert!(
        app.state.buffers[app.state.active_buffer_id().unwrap()]
            .path
            .as_ref()
            .unwrap()
            .ends_with("file-0.txt")
    );
    drop(app);
    fs::remove_dir_all(root).unwrap();
    fs::remove_dir_all(state_directory).unwrap();
}

#[test]
fn pending_open_cannot_resurrect_closed_path_or_steal_newer_navigation() {
    crate::app::tests::driver::TestSession::new(crate::config::load_bundled_config())
        .verify_open_lifetimes();
}

#[test]
fn force_save_as_does_not_overwrite_another_open_document() {
    crate::app::tests::driver::TestSession::new(crate::config::load_bundled_config())
        .verify_save_collisions();
}

#[test]
fn expired_shutdown_does_not_accept_or_report_an_exit_snapshot() {
    crate::app::tests::driver::TestSession::new(crate::config::load_bundled_config())
        .verify_expired_shutdown_does_not_write();
}

#[test]
fn the_line_after_a_final_newline_is_never_a_normal_mode_line() {
    let (_app_dirs, mut app) = app();
    let (buffer, _) = app
        .state
        .open_text(
            crate::editor::text::TextBuffer::from_text("one\n  two\n"),
            None,
        )
        .unwrap();
    app.set_dashboard_visibility(false);
    let view = app.state.active_view().expect("view");
    let line = |app: &App| {
        app.state.buffers[buffer]
            .text
            .byte_to_line(app.state.views[view].cursor)
            .unwrap()
    };
    assert_eq!(app.state.buffers[buffer].text.visible_lines(), 2);
    for _ in 0..3 {
        app.handle_configured_key(KeyEvent::character('j'));
    }
    assert_eq!(line(&app), 1, "j stops at the last real line");
    app.handle_configured_key(KeyEvent::character('g'));
    app.handle_configured_key(KeyEvent::character('g'));
    app.handle_configured_key(KeyEvent::character('G'));
    assert_eq!(
        app.state.views[view].cursor.get(),
        6,
        "G lands on the last line's first non-blank"
    );
    app.handle_configured_key(KeyEvent::character('d'));
    app.handle_configured_key(KeyEvent::character('d'));
    assert_eq!(app.state.buffers[buffer].text.to_string(), "one\n");
    assert_eq!(line(&app), 0, "dd on the last line lands on the line above");
}

#[test]
fn tutor_moves_on_when_each_step_is_done() {
    fn press(app: &mut App, key: &str) {
        self::press(app, key);
        app.tutor_tick();
    }
    pub(in crate::app) fn title(app: &App) -> String {
        app.ui
            .tutor
            .as_ref()
            .map(|bar| bar.title.clone())
            .unwrap_or_default()
    }
    fn cursor_line(app: &App) -> String {
        let view = &app.state.views[app.state.active_view().unwrap()];
        let text = &app.state.buffers[view.buffer].text;
        text.line(text.byte_to_line(view.cursor).unwrap())
            .unwrap()
            .trim()
            .to_owned()
    }
    fn wait_root(app: &mut App) {
        crate::app::tutor::tests::enter(app);
        wait_vfs(app);
        app.tutor_tick();
    }
    /// A done step says so for a moment before the next one comes.
    fn next_step(app: &mut App) {
        assert!(
            app.ui.tutor.as_ref().is_some_and(|bar| bar.praised),
            "{}",
            title(app)
        );
        let before = title(app);
        let deadline = Instant::now() + Duration::from_secs(20);
        while title(app) == before {
            assert!(Instant::now() < deadline, "{before} never moved on");
            thread::sleep(Duration::from_millis(10));
            app.tutor_tick();
        }
        wait_vfs(app);
        app.tutor_tick();
    }
    let (_app_dirs, mut app) = app();
    let home = crate::files::canonicalize(&app.state.workspace_root).unwrap();
    // The first start asks for a language; Rust comes first.
    app.process_effect(AppEffect::Tutor);
    assert!(app.ui.tutor.is_none());
    press(&mut app, "enter");
    wait_root(&mut app);
    assert!(title(&app).starts_with("Tutor 1/"), "{}", title(&app));
    assert!(app.ui.tutor.as_ref().unwrap().press.contains("`j`"));
    // The tutor moved the editor into its own practice repository.
    let practice = app.state.workspace_root.clone();
    assert_ne!(practice, home);
    assert!(practice.join(".git").is_dir() && practice.join("src/greet.rs").is_file());
    assert!(practice.join("practice.rs").is_file());
    press(&mut app, "j");
    next_step(&mut app);
    assert!(title(&app).starts_with("Tutor 2/"), "{}", title(&app));
    assert!(
        cursor_line(&app).starts_with("h  left"),
        "{}",
        cursor_line(&app)
    );
    assert!(
        app.ui.tutor.as_ref().unwrap().target.is_some(),
        "the X is marked"
    );
    for _ in 0..2 {
        press(&mut app, "j");
    }
    assert_eq!(cursor_line(&app), "The X marks the spot.");
    // `j` kept the column of `h` through the blank line, so `w` lands on the X.
    press(&mut app, "w");
    next_step(&mut app);
    assert!(title(&app).starts_with("Tutor 3/"), "{}", title(&app));
    // A step that checks text waits for the practice line to read right.
    app.process_effect(AppEffect::TutorBack);
    for _ in 0..13 {
        app.process_effect(AppEffect::TutorNext);
    }
    app.tutor_tick();
    wait_vfs(&mut app);
    app.tutor_tick();
    assert!(title(&app).starts_with("Tutor 15/"), "{}", title(&app));
    assert_eq!(cursor_line(&app), "Thhe cow jumpped over thee moon.");
    for key in ["l", "x", "f", "p", "x", "$", "6", "h", "x"] {
        press(&mut app, key);
    }
    let view = &app.state.views[app.state.active_view().unwrap()];
    assert!(
        app.state.buffers[view.buffer]
            .text
            .to_string()
            .contains("    The cow jumped over the moon.\n")
    );
    // The next step put the cursor on its own practice line.
    next_step(&mut app);
    assert!(title(&app).starts_with("Tutor 16/"), "{}", title(&app));
    assert_eq!(cursor_line(&app), "Dusty is a editor");
    // The card says which line, and the gutter marks it.
    let card = app.ui.tutor.as_ref().unwrap();
    let line = card.line.expect("the step's line").1;
    assert_eq!(card.place, format!("practice.rs, line {}", line + 1));
    assert!(!card.away);
    // Going back to a step already done in the text stays there.
    app.process_effect(AppEffect::TutorBack);
    app.tutor_tick();
    assert!(title(&app).starts_with("Tutor 15/"), "{}", title(&app));
    app.process_effect(AppEffect::TutorNext);
    app.tutor_tick();
    // A file of the user's own pauses the tutor, whose card says how to get back; :Tutor goes
    // back too.
    let own = home.join("notes.txt");
    fs::write(&own, "mine\n").unwrap();
    app.start_open(own);
    wait_vfs(&mut app);
    app.tutor_tick();
    let card = app.ui.tutor.as_ref().expect("the card stays");
    assert!(
        card.away && card.place.contains("`:e practice.rs`"),
        "{}",
        card.place
    );
    // Back in the practice file, the cursor is on the step's line again.
    app.start_open(practice.join("practice.rs"));
    wait_vfs(&mut app);
    app.tutor_tick();
    assert_eq!(cursor_line(&app), "Dusty is a editor");
    app.process_effect(AppEffect::Tutor);
    wait_vfs(&mut app);
    app.tutor_tick();
    assert!(title(&app).starts_with("Tutor 16/"), "{}", title(&app));
    assert_eq!(cursor_line(&app), "Dusty is a editor");
    // Quitting moves back home and deletes the practice project.
    app.process_effect(AppEffect::TutorQuit);
    wait_root(&mut app);
    assert!(app.ui.tutor.is_none());
    assert_eq!(app.state.workspace_root, home);
    assert!(!practice.exists());
    assert!(app.state.buffers.values().all(|buffer| {
        buffer
            .path
            .as_deref()
            .is_none_or(|path| !path.starts_with(&practice))
    }));
    // The next start asks first; continuing is a fresh practice project at the step the user
    // stopped at.
    app.process_effect(AppEffect::Tutor);
    assert!(app.ui.tutor.is_none());
    press(&mut app, "enter");
    wait_root(&mut app);
    assert!(title(&app).starts_with("Tutor 16/"), "{}", title(&app));
    assert_ne!(app.state.workspace_root, practice);
}

#[test]
fn j_and_k_keep_their_column_across_shorter_lines() {
    fn press(app: &mut App, key: &str) {
        app.handle_event(UiEvent::Key {
            key: key.parse().unwrap(),
            kind: crate::ui::KeyInputKind::Press,
        });
    }
    let (_app_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    let (_, view) = app
        .state
        .open_text(TextBuffer::from_text("abcdef\n\nab\nabcdef\n"), None)
        .unwrap();
    app.state.views[view].cursor = ByteOffset(4);
    for _ in 0..3 {
        press(&mut app, "j");
    }
    assert_eq!(app.state.views[view].cursor, ByteOffset(15));
    press(&mut app, "h");
    press(&mut app, "k");
    assert_eq!(app.state.views[view].cursor, ByteOffset(9));
}

#[test]
fn vertical_keys_skip_closed_folds_but_addressed_lines_open_them() {
    let (_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    let source = "head\nsecond\nthird\nfourth\nfifth\nsixth\nseventh\neighth\nninth\ntenth\n";
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text(source), None)
        .unwrap();
    app.ui.syntax_folds.push(UiFold {
        view,
        start_line: 0,
        end_line: 4,
        collapsed: false,
    });

    let line = |app: &App| {
        app.state.buffers[buffer]
            .text
            .byte_to_line(app.state.views[view].cursor)
            .unwrap()
            + 1
    };

    press_keys(&mut app, &["z", "c", "j"]);
    assert_eq!(line(&app), 6);
    assert!(app.ui.syntax_folds[0].collapsed);
    press(&mut app, "k");
    assert_eq!(line(&app), 1);
    press(&mut app, "down");
    assert_eq!(line(&app), 6);
    press(&mut app, "up");
    assert_eq!(line(&app), 1);
    press_keys(&mut app, &["3", "j"]);
    assert_eq!(line(&app), 8);
    assert!(app.ui.syntax_folds[0].collapsed);

    press_keys(&mut app, &[":", "3", "enter"]);
    assert_eq!(line(&app), 3);
    assert!(!app.ui.syntax_folds[0].collapsed);
    press_keys(&mut app, &["z", "c"]);
    assert_eq!(line(&app), 1);
    assert!(app.ui.syntax_folds[0].collapsed);
    press_keys(&mut app, &["i", "X", "escape"]);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        format!("X{source}")
    );
}

pub(in crate::app) fn press(app: &mut App, key: &str) {
    app.handle_event(UiEvent::Key {
        key: key.parse().unwrap(),
        kind: crate::ui::KeyInputKind::Press,
    });
}

pub(in crate::app) fn press_keys(app: &mut App, keys: &[&str]) {
    for key in keys {
        press(app, key);
    }
}

#[test]
fn visual_line_delete_keeps_the_body_of_a_closed_fold() {
    let (_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    let (buffer, view) = app
        .state
        .open_text(
            TextBuffer::from_text("before\nhead\nbody\nend\nafter"),
            None,
        )
        .unwrap();
    app.ui.syntax_folds.push(UiFold {
        view,
        start_line: 1,
        end_line: 3,
        collapsed: true,
    });

    // Vim's `Vjd` from above a closed fold deletes the header but keeps its body.
    press_keys(&mut app, &["V", "j", "d"]);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "body\nend\nafter"
    );
}

#[test]
fn upper_d_c_and_y_act_to_the_end_of_the_line_as_in_neovim() {
    let (_app_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    let open = |app: &mut App| {
        let (buffer, view) = app
            .state
            .open_text(TextBuffer::from_text("one two three\n"), None)
            .unwrap();
        app.state.views[view].cursor = ByteOffset(4);
        buffer
    };
    let buffer = open(&mut app);
    press_keys(&mut app, &["D"]);
    assert_eq!(app.state.buffers[buffer].text.to_string(), "one \n");
    let buffer = open(&mut app);
    press_keys(&mut app, &["C", "x", "escape"]);
    assert_eq!(app.state.buffers[buffer].text.to_string(), "one x\n");
    let buffer = open(&mut app);
    // `Y` yanks to the end of the line (neovim's default), not the whole line.
    press_keys(&mut app, &["Y", "0", "P"]);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "two threeone two three\n"
    );
}

#[test]
fn gi_reopens_insert_mode_where_it_last_stopped_and_follows_edits_above() {
    let (_app_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text("one\ntwo\n"), None)
        .unwrap();
    app.state.views[view].cursor = ByteOffset(0);
    // Esc steps the cursor back onto `x`, but Insert mode stopped after it.
    press_keys(&mut app, &["A", "x", "escape"]);
    assert_eq!(app.state.views[view].cursor, ByteOffset(3));
    assert_eq!(app.state.buffers[buffer].last_insert, Some(ByteOffset(4)));
    // A line put above moves the mark with its text.
    press_keys(&mut app, &["y", "y", "P", "G", "g", "i", "y", "escape"]);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "onex\nonexy\ntwo\n"
    );
    // A buffer that has never been in Insert mode inserts at the cursor.
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text("abc\n"), None)
        .unwrap();
    app.state.views[view].cursor = ByteOffset(1);
    press_keys(&mut app, &["g", "i", "z", "escape"]);
    assert_eq!(app.state.buffers[buffer].text.to_string(), "azbc\n");
}

#[test]
fn gv_reselects_the_last_visual_selection_with_its_kind() {
    let (_app_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    let (_buffer, view) = app
        .state
        .open_text(TextBuffer::from_text("alpha beta\ngamma delta\n"), None)
        .unwrap();
    app.state.views[view].cursor = ByteOffset(0);
    let selected = |app: &App| {
        let view = &app.state.views[view];
        let selection = view.selection.expect("a selection");
        (view.mode, selection.anchor.get(), selection.head.get())
    };
    press_keys(&mut app, &["v", "e", "escape", "j"]);
    assert_eq!(
        app.state.views[view].mode,
        crate::editor::EditorMode::Normal
    );
    press_keys(&mut app, &["g", "v"]);
    assert_eq!(
        selected(&app),
        (crate::editor::EditorMode::VisualChar, 0, 4)
    );
    // In Visual mode `gv` swaps the current selection with the previous one.
    press_keys(&mut app, &["escape", "w", "v", "e"]);
    assert_eq!(
        selected(&app),
        (crate::editor::EditorMode::VisualChar, 6, 9)
    );
    press_keys(&mut app, &["g", "v"]);
    assert_eq!(
        selected(&app),
        (crate::editor::EditorMode::VisualChar, 0, 4)
    );
    press_keys(&mut app, &["g", "v"]);
    assert_eq!(
        selected(&app),
        (crate::editor::EditorMode::VisualChar, 6, 9)
    );
    // A Visual yank leaves the cursor at the start; `gv` still gets the whole selection.
    press_keys(
        &mut app,
        &["escape", "g", "g", "v", "e", "y", "j", "g", "v"],
    );
    assert_eq!(
        selected(&app),
        (crate::editor::EditorMode::VisualChar, 0, 4)
    );
    // Line and block selections come back as lines and blocks.
    press_keys(
        &mut app,
        &["escape", "g", "g", "V", "j", "escape", "g", "g"],
    );
    press_keys(&mut app, &["g", "v"]);
    assert_eq!(selected(&app).0, crate::editor::EditorMode::VisualLine);
    press_keys(
        &mut app,
        &["escape", "g", "g", "ctrl-v", "j", "l", "escape", "g", "g"],
    );
    press_keys(&mut app, &["g", "v"]);
    assert_eq!(selected(&app).0, crate::editor::EditorMode::VisualBlock);
    // After `V >`, `gv` brings the indented lines back.
    press_keys(&mut app, &["escape", "g", "g", "V", "j", ">", "g", "v"]);
    assert_eq!(selected(&app).0, crate::editor::EditorMode::VisualLine);
}

#[test]
fn tag_text_objects_change_delete_yank_and_select_elements() {
    let (_app_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    // A buffer without a parser matches the nearest enclosing tag pair in the text.
    let source = "<div class=\"a>b\"><p>hi <b>you</b></p><br></div>\n";
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text(source), None)
        .unwrap();
    let at = |app: &mut App, needle: &str| {
        let position = app.state.buffers[buffer]
            .text
            .to_string()
            .find(needle)
            .unwrap();
        app.state.views[view].cursor = ByteOffset(position);
    };
    at(&mut app, "hi");
    press_keys(&mut app, &["c", "i", "t", "X", "escape"]);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "<div class=\"a>b\"><p>X</p><br></div>\n"
    );
    press_keys(&mut app, &["u"]);
    at(&mut app, "you");
    press_keys(&mut app, &["d", "a", "t"]);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "<div class=\"a>b\"><p>hi </p><br></div>\n"
    );
    press_keys(&mut app, &["u"]);
    // A count reaches the outer pair; an unclosed `<br>` is not one.
    at(&mut app, "you");
    press_keys(&mut app, &["y", "2", "i", "t"]);
    assert_eq!(
        app.state
            .registers
            .get('"')
            .map(|value| value.text.as_str()),
        Some("hi <b>you</b>")
    );
    at(&mut app, "<br>");
    press_keys(&mut app, &["v", "a", "t"]);
    let selection = app.state.views[view].selection.unwrap();
    let end = crate::editor::text::next_grapheme_boundary(
        &app.state.buffers[buffer].text,
        selection.head,
    );
    assert_eq!(
        &source[selection.anchor.get()..end.get()],
        source.trim_end()
    );
    press_keys(&mut app, &["escape"]);
    assert_eq!(app.state.buffers[buffer].text.to_string(), source);

    // HTML and JSX buffers take the element from the parse: an `<li>` closes implicitly.
    for (name, source, needle, keys, expected) in [
        (
            "page.html",
            "<ul><li>one<li>two</ul>\n",
            "two",
            ["d", "i", "t"],
            "<ul><li>one<li></ul>\n",
        ),
        (
            "view.tsx",
            "const v = <div><span>{n}</span></div>;\n",
            "{n}",
            ["d", "a", "t"],
            "const v = <div></div>;\n",
        ),
    ] {
        let path = app.state.workspace_root.join(name);
        let (buffer, view) = app
            .state
            .open_text(TextBuffer::from_text(source), Some(path))
            .unwrap();
        wait_syntax(&mut app, buffer);
        assert!(
            app.state.buffers[buffer]
                .current_syntax_objects()
                .iter()
                .any(|object| object.kind == crate::editor::SyntaxObjectKind::Tag),
            "{name}"
        );
        app.state.views[view].cursor = ByteOffset(source.find(needle).unwrap());
        press_keys(&mut app, &keys);
        assert_eq!(
            app.state.buffers[buffer].text.to_string(),
            expected,
            "{name}"
        );
    }
}

#[test]
fn vim_edits_that_lazyvim_users_reach_for() {
    let (_app_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text("The cat sat.\n"), None)
        .unwrap();
    app.state.views[view].cursor = ByteOffset(4);
    // `cw` keeps the space after the word.
    press_keys(&mut app, &["c", "w", "d", "o", "g", "escape"]);
    assert_eq!(app.state.buffers[buffer].text.to_string(), "The dog sat.\n");

    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text("a\nb\n\nc\n"), None)
        .unwrap();
    app.state.views[view].cursor = ByteOffset(0);
    // Visual `>` with a count indents that many levels and leaves blank lines alone.
    press_keys(&mut app, &["V", "j", "j", "2", ">"]);
    let level = if app.state.policy.expand_tabs {
        " ".repeat(app.state.policy.indent_width)
    } else {
        "\t".into()
    };
    let indent = level.repeat(2);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        format!("{indent}a\n{indent}b\n\nc\n")
    );

    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text("one two\nthree\n"), None)
        .unwrap();
    app.state.views[view].cursor = ByteOffset(0);
    // Visual `U`, `J` and `p`.
    press_keys(&mut app, &["v", "e", "U"]);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "ONE two\nthree\n"
    );
    press_keys(&mut app, &["V", "j", "J"]);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "ONE two three\n"
    );
    app.state.views[view].cursor = ByteOffset(0);
    press_keys(&mut app, &["y", "i", "w"]);
    app.state.views[view].cursor = ByteOffset(4);
    press_keys(&mut app, &["v", "e", "p"]);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "ONE ONE three\n"
    );
}

#[test]
fn paragraph_moves_are_jumps_that_ctrl_o_returns_from() {
    let (_app_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    let path = app.state.workspace_root.join("jumps.txt");
    fs::write(&path, b"a\nb\n\nc\n").expect("jumps");
    app.start_open(path);
    wait_vfs(&mut app);
    let view = app.state.active_view().expect("view");
    app.state.views[view].cursor = ByteOffset(0);
    press_keys(&mut app, &["}"]);
    assert_eq!(app.state.views[view].cursor, ByteOffset(4));
    press_keys(&mut app, &["G", "ctrl-o"]);
    wait_vfs(&mut app);
    let view = app.state.active_view().expect("view");
    assert_eq!(app.state.views[view].cursor, ByteOffset(4));
    press_keys(&mut app, &["ctrl-o"]);
    wait_vfs(&mut app);
    let view = app.state.active_view().expect("view");
    assert_eq!(app.state.views[view].cursor, ByteOffset(0));
    press_keys(&mut app, &["tab"]);
    wait_vfs(&mut app);
    let view = app.state.active_view().expect("view");
    assert_eq!(app.state.views[view].cursor, ByteOffset(4));
}

#[test]
fn markdown_lines_comment_with_html_comments() {
    let (_app_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    let path = app.state.workspace_root.join("notes.md");
    fs::write(&path, b"hello\n").expect("notes");
    app.start_open(path);
    wait_vfs(&mut app);
    let buffer = app.state.active_buffer_id().expect("notes buffer");
    press_keys(&mut app, &["g", "c", "c"]);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "<!-- hello -->\n"
    );
    press_keys(&mut app, &["g", "c", "c"]);
    assert_eq!(app.state.buffers[buffer].text.to_string(), "hello\n");
}

#[test]
fn several_cursors_change_every_match_and_type_on_every_line() {
    let (_app_dirs, mut app) = app();
    let (_, view) = app
        .state
        .open_text(TextBuffer::from_text("foo bar food foo\nx\nyy\n"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    let press = |app: &mut App, key: &str| {
        let event = match key.chars().collect::<Vec<_>>()[..] {
            [character] => KeyEvent::character(character),
            _ => key.parse().expect("key"),
        };
        app.handle_configured_key(event);
    };
    let text = |app: &App| {
        app.state.buffers[app.state.views[view].buffer]
            .text
            .to_string()
    };

    // Ctrl-N takes whole words only: `food` is not a match.
    press(&mut app, "ctrl-n");
    press(&mut app, "ctrl-n");
    assert_eq!(app.state.views[view].mode, crate::editor::EditorMode::Multi);
    assert_eq!(app.state.views[view].multi_marks.len(), 2);
    press(&mut app, "c");
    for key in ["z", "z"] {
        press(&mut app, key);
    }
    press(&mut app, "escape");
    assert_eq!(text(&app), "zz bar food zz\nx\nyy\n");
    assert!(app.state.views[view].multi_marks.is_empty());

    // Cursors on the lines below, typing at each.
    app.state.views[view].cursor = ByteOffset("zz bar food zz\n".len());
    press(&mut app, "ctrl-alt-j");
    assert_eq!(app.state.views[view].multi_marks.len(), 2);
    press(&mut app, "i");
    press(&mut app, "-");
    press(&mut app, "escape");
    assert_eq!(text(&app), "zz bar food zz\n-x\n-yy\n");

    // `d` removes each match.
    app.state.views[view].cursor = ByteOffset(0);
    press(&mut app, "ctrl-n");
    press(&mut app, "ctrl-n");
    press(&mut app, "d");
    assert_eq!(
        app.state.views[view].mode,
        crate::editor::EditorMode::Normal
    );
    assert_eq!(text(&app), " bar food \n-x\n-yy\n");
}

#[test]
fn dot_stops_before_inserting_after_a_failed_search_operator() {
    let (_app_dirs, mut app) = app();
    app.state
        .open_text(TextBuffer::from_text("cat cat"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    app.ui.search_query = Some("cat".into());
    press_keys(&mut app, &["c", "g", "n", "d", "o", "g", "escape"]);
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("unrelated"), None)
        .unwrap();
    press_keys(&mut app, &["."]);
    assert_eq!(app.state.buffers[buffer].text.to_string(), "unrelated");
    assert!(app.ui.notification_error);
}

#[test]
fn word_search_projects_its_boundary_policy_until_an_ordinary_search_replaces_it() {
    let (_app_dirs, mut app) = app();
    app.state
        .open_text(TextBuffer::from_text("foo foobar foo"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    press_keys(&mut app, &["*"]);
    assert!(app.ui.search_whole_word);
    assert_eq!(app.ui.search_query.as_deref(), Some("foo"));
    let view = app.state.active_view().unwrap();
    assert_eq!(app.state.views[view].cursor, ByteOffset(11));
    press_keys(&mut app, &["/", "f", "o", "o", "enter"]);
    assert!(!app.ui.search_whole_word);
    assert!(!app.input.whole_word_search());
}

#[test]
fn search_operators_and_dot_use_the_counted_match() {
    let (_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    for (edit, expected) in [
        (&["2", "d", "g", "n"][..], "one a  b one c\n"),
        (
            &["2", "c", "g", "n", "X", "escape"][..],
            "one a X b one c\n",
        ),
        (&["d", "g", "n", "2", "."][..], " a one b  c\n"),
    ] {
        let (buffer, _) = app
            .state
            .open_text(TextBuffer::from_text("one a one b one c\n"), None)
            .unwrap();
        press_keys(&mut app, &["/", "o", "n", "e", "enter", "g", "g"]);
        press_keys(&mut app, edit);
        assert_eq!(
            app.state.buffers[buffer].text.to_string(),
            expected,
            "{edit:?}"
        );
    }
}

#[test]
fn vimmulti_r13_counted_search_delete_wraps_to_the_third_match() {
    let (_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    let tail = "unmatched line\n".repeat(4096);
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text(&format!("one one one\n{tail}")), None)
        .unwrap();
    app.ui.search_query = Some("one".into());
    press_keys(&mut app, &["9", "9", "9", "9", "9", "9", "d", "g", "n"]);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        format!("one one \n{tail}")
    );
}

#[test]
fn vimmulti_r13_counted_search_uses_non_overlapping_matches() {
    let (_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    for (wrap, expected) in [(true, "ba j aba"), (false, "ababa j aba")] {
        let mut fixture = app.configuration.fixture_snapshot();
        fixture.settings.search.wrap = wrap;
        app.configuration.install_fixture(fixture);
        let (buffer, _) = app
            .state
            .open_text(TextBuffer::from_text("ababa j aba"), None)
            .unwrap();
        press_keys(
            &mut app,
            &[
                "/", "a", "b", "a", "enter", "0", "3", "l", "2", "d", "g", "n",
            ],
        );
        assert_eq!(
            app.state.buffers[buffer].text.to_string(),
            expected,
            "wrap = {wrap}"
        );
    }
}

#[test]
fn cgn_repeats_with_dot_substitute_confirms_each_match_and_global_deletes_lines() {
    let (_app_dirs, mut app) = app();
    let (_, view) = app
        .state
        .open_text(
            TextBuffer::from_text("cat one\ncat two\n// cat three\ncat four\n"),
            None,
        )
        .unwrap();
    app.set_dashboard_visibility(false);
    let press = |app: &mut App, key: &str| {
        let event = match key.chars().collect::<Vec<_>>()[..] {
            [character] => KeyEvent::character(character),
            _ => key.parse().expect("key"),
        };
        app.handle_configured_key(event);
    };
    let typed = |app: &mut App, keys: &str| {
        for character in keys.chars() {
            app.handle_configured_key(KeyEvent::character(character));
        }
    };
    let text = |app: &App| {
        app.state.buffers[app.state.views[view].buffer]
            .text
            .to_string()
    };

    // `/cat` goes to the second cat; `cgn` changes it and `.` the one after.
    typed(&mut app, "/cat");
    press(&mut app, "enter");
    typed(&mut app, "cgndog");
    press(&mut app, "escape");
    assert_eq!(text(&app), "cat one\ndog two\n// cat three\ncat four\n");
    press(&mut app, ".");
    assert_eq!(text(&app), "cat one\ndog two\n// dog three\ncat four\n");

    // `:s///c` asks about each match: skip the first, replace the second.
    typed(&mut app, ":%s/cat/cow/c");
    press(&mut app, "enter");
    assert_eq!(
        app.input.prompt().map(|prompt| prompt.kind),
        Some(crate::ui::PromptKind::SubstituteConfirm)
    );
    press(&mut app, "n");
    press(&mut app, "y");
    assert_eq!(text(&app), "cat one\ndog two\n// dog three\ncow four\n");
    assert!(app.input.prompt().is_none());
    assert_eq!(
        app.state.views[view].mode,
        crate::editor::EditorMode::Normal
    );
    press(&mut app, "u");
    assert_eq!(text(&app), "cat one\ndog two\n// dog three\ncat four\n");

    // `a` replaces every match left.
    typed(&mut app, ":%s/cat/cow/c");
    press(&mut app, "enter");
    press(&mut app, "a");
    assert_eq!(text(&app), "cow one\ndog two\n// dog three\ncow four\n");

    // `:g` deletes the lines that match, `:v` the ones that don't.
    typed(&mut app, ":g#^//#d");
    press(&mut app, "enter");
    assert_eq!(text(&app), "cow one\ndog two\ncow four\n");
    typed(&mut app, ":v/cow/d");
    press(&mut app, "enter");
    assert_eq!(text(&app), "cow one\ncow four\n");
}

#[test]
fn typed_substitute_only_previews_rows_in_the_viewport() {
    let (_dirs, mut app) = app();
    let (_, view) = app
        .state
        .open_text(TextBuffer::from_text(&"a\n".repeat(1_000)), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    app.open_prompt(crate::ui::PromptKind::Command, "%s/a/b/g".into());

    let first = app.ui.substitute_preview.first().unwrap().position;
    let pane = crate::ui::active_editor_pane_viewport(&app.state, &app.ui).unwrap();
    assert!(app.ui.substitute_preview.len() <= usize::from(pane.height));
    app.state.views[view].scroll_line = 500;
    app.preview_substitute();
    assert!(app.ui.substitute_preview.first().unwrap().position > first);
    assert_eq!(
        app.ui.substitute_preview.first().unwrap().position,
        crate::editor::text::ByteOffset(1_001)
    );
}

#[test]
fn substitute_rejects_out_of_range_addresses_without_editing() {
    let (_app_dirs, mut app) = app();
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("foo\nfoo"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    app.run_substitute("999", "foo", "bar", "");
    assert_eq!(app.state.buffers[buffer].text.to_string(), "foo\nfoo");
    app.run_global_delete("1,999", "foo", false);
    assert_eq!(app.state.buffers[buffer].text.to_string(), "foo\nfoo");
}

#[test]
fn substitute_cursor_stays_on_a_normal_mode_grapheme() {
    for flags in ["", "c"] {
        let (_app_dirs, mut app) = app();
        let (buffer, view) = app
            .state
            .open_text(TextBuffer::from_text("a"), None)
            .unwrap();
        app.set_dashboard_visibility(false);
        app.run_substitute("", "a", "e\u{301}", flags);
        if flags == "c" {
            app.answer_substitution(true, false);
        }
        assert_eq!(app.state.buffers[buffer].text.to_string(), "e\u{301}");
        assert_eq!(app.state.views[view].cursor, ByteOffset(0));
        press_keys(&mut app, &["x"]);
        assert_eq!(app.state.buffers[buffer].text.to_string(), "");
    }
}

#[test]
fn substitute_cursor_does_not_split_a_grapheme_after_partial_replacement() {
    for flags in ["", "c"] {
        let (_app_dirs, mut app) = app();
        let (buffer, view) = app
            .state
            .open_text(TextBuffer::from_text("a\u{301}!"), None)
            .unwrap();
        app.set_dashboard_visibility(false);
        app.run_substitute("", "a", "e", flags);
        if flags == "c" {
            app.answer_substitution(true, false);
        }
        assert_eq!(app.state.buffers[buffer].text.to_string(), "e\u{301}!");
        assert_eq!(app.state.views[view].cursor, ByteOffset(0));
        press_keys(&mut app, &["x"]);
        assert_eq!(app.state.buffers[buffer].text.to_string(), "!");
    }
}

#[test]
fn substitute_and_global_delete_record_change_locations() {
    for flags in ["", "c"] {
        let (_app_dirs, mut app) = app();
        let path = app.state.workspace_root.join("substitute.txt");
        let (buffer, _) = app
            .state
            .open_text(TextBuffer::from_text("cat"), Some(path))
            .unwrap();
        app.set_dashboard_visibility(false);
        assert!(app.persistence.changes().is_empty());
        app.run_substitute("", "cat", "cow", flags);
        if flags == "c" {
            app.answer_substitution(true, false);
        }
        assert_eq!(app.state.buffers[buffer].text.to_string(), "cow");
        assert_eq!(app.persistence.changes().len(), 1);
    }
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("global.txt");
    app.state
        .open_text(TextBuffer::from_text("drop\nkeep\n"), Some(path))
        .unwrap();
    app.set_dashboard_visibility(false);
    assert!(app.persistence.changes().is_empty());
    app.run_global_delete("", "drop", false);
    assert_eq!(app.persistence.changes().len(), 1);
}

#[test]
fn global_delete_updates_the_linewise_register_and_paste() {
    let (_app_dirs, mut app) = app();
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("drop one\nkeep\ndrop two\n"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    press_keys(&mut app, &["y", "y"]);
    app.run_global_delete("", "drop", false);
    let register = app.state.registers.get('"').unwrap();
    assert_eq!(register.text, "drop one\ndrop two\n");
    assert_eq!(register.shape, crate::editor::RegisterShape::Line);
    press_keys(&mut app, &["p"]);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "keep\ndrop one\ndrop two\n"
    );
}

#[test]
fn substitute_confirmation_refuses_reloaded_text_at_the_same_revision() {
    for finish in [false, true] {
        let (_app_dirs, mut app) = app();
        let (buffer, _) = app
            .state
            .open_text(TextBuffer::from_text("cat cat cat"), None)
            .unwrap();
        app.set_dashboard_visibility(false);
        app.run_substitute("%", "cat", "cow", "gc");
        app.answer_substitution(true, false);
        let revision = app.state.buffers[buffer].text.revision();
        app.state.buffers[buffer].text = TextBuffer::from_text("dog dog dog");
        assert_eq!(app.state.buffers[buffer].text.revision(), revision);
        if finish {
            app.finish_substitution();
        } else {
            app.answer_substitution(true, false);
        }
        assert!(app.substitute_confirm.is_none());
        assert_eq!(app.state.buffers[buffer].text.to_string(), "dog dog dog");
    }
}

#[test]
fn substitute_confirmation_bounds_long_match_and_replacement_previews() {
    let (_app_dirs, mut app) = app();
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text(&"a".repeat(2000)), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    app.window_session.observe_size((80, 24));
    app.run_substitute("", ".*", &"b".repeat(2000), "c");
    let prompt = app.input.prompt().unwrap();
    assert!(crate::ui::confirmation_fully_visible(
        80,
        24,
        app.configuration.settings(),
        prompt
    ));
    assert!(prompt.confirmation.as_ref().unwrap().message.contains('…'));
    press_keys(&mut app, &["y"]);
    assert_eq!(app.state.buffers[buffer].text.to_string(), "b".repeat(2000));
}

#[test]
fn substitute_confirmation_keeps_empty_matches_as_insertion_points() {
    let (_app_dirs, mut app) = app();
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text("one\ntwo\n"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    app.run_substitute("%", "^", ">", "gc");
    app.answer_substitution(true, false);
    assert_eq!(app.state.views[view].cursor, ByteOffset(4));
    assert!(app.state.views[view].selection.is_none());
    app.answer_substitution(true, false);
    assert_eq!(app.state.buffers[buffer].text.to_string(), ">one\n>two\n");
}

#[test]
fn substitute_confirmation_scrolls_visual_rows_above_the_dialog() {
    for wrap in [false, true] {
        let (_app_dirs, mut app) = app();
        let text = if wrap {
            format!("{}cat\n", "padding ".repeat(150))
        } else {
            format!("{}cat\n", "padding\n".repeat(16))
        };
        let (_, view) = app
            .state
            .open_text(TextBuffer::from_text(&text), None)
            .unwrap();
        app.set_dashboard_visibility(false);
        app.window_session.observe_size((80, 24));
        let mut configuration = app.configuration.fixture_snapshot();
        configuration.settings.editor.wrap = wrap;
        app.configuration.install_fixture(configuration);
        app.run_substitute("%", "cat", &"界".repeat(400), "c");
        let viewport = crate::ui::view_pane_viewport(&app.state, &app.ui, view).unwrap();
        let prompt = app.input.prompt().unwrap();
        let geometry =
            crate::ui::prompt_geometry_for_state(80, 24, app.configuration.settings(), prompt);
        assert!(geometry.height > 6);
        let target = &app.state.views[view];
        let rows = crate::ui::VisualRowModel::new_for_state(
            &app.state,
            &app.state.buffers[target.buffer].text,
            view,
            &app.ui,
            app.configuration.settings(),
            viewport.width,
            wrap,
        );
        let row = rows
            .screen_row(
                crate::ui::VisualRowAnchor {
                    line: target.scroll_line,
                    wrap_row: target.scroll_wrap_row,
                },
                rows.cursor_anchor(target.cursor),
                usize::from(viewport.height),
            )
            .expect("match is visible");
        assert!(usize::from(viewport.y) + row < usize::from(geometry.top));
    }
}

#[test]
fn multi_cursors_take_every_match_skip_remove_and_move_together() {
    let (_app_dirs, mut app) = app();
    let (_, view) = app
        .state
        .open_text(
            TextBuffer::from_text("let cat = 1;\nlet cat = 2;\nlet cat = 3;\nlet dog = cat;\n"),
            None,
        )
        .unwrap();
    app.set_dashboard_visibility(false);
    let press = |app: &mut App, key: &str| {
        let event = match key.chars().collect::<Vec<_>>()[..] {
            [character] => KeyEvent::character(character),
            _ => key.parse().expect("key"),
        };
        app.handle_configured_key(event);
    };
    let text = |app: &App| {
        app.state.buffers[app.state.views[view].buffer]
            .text
            .to_string()
    };
    let marks = |app: &App| app.state.views[view].multi_marks.len();

    // Ctrl-Shift-L takes every match; Q drops the one the cursor is on.
    app.state.views[view].cursor = ByteOffset(4);
    press(&mut app, "ctrl-shift-l");
    assert_eq!(marks(&app), 4);
    press(&mut app, "N");
    assert_eq!(
        app.state.views[view].cursor,
        ByteOffset("let cat = 1;\nlet cat = 2;\nlet cat = 3;\nlet dog = ".len())
    );
    press(&mut app, "Q");
    assert_eq!(marks(&app), 3);
    press(&mut app, "c");
    for key in ["c", "o", "w"] {
        press(&mut app, key);
    }
    press(&mut app, "escape");
    assert_eq!(
        text(&app),
        "let cow = 1;\nlet cow = 2;\nlet cow = 3;\nlet dog = cat;\n"
    );

    // q skips the second match for the one after it.
    app.state.views[view].cursor = ByteOffset(4);
    press(&mut app, "ctrl-n");
    press(&mut app, "ctrl-n");
    press(&mut app, "q");
    let starts: Vec<usize> = app.state.views[view]
        .multi_marks
        .iter()
        .map(|mark| mark.start.get())
        .collect();
    assert_eq!(starts, vec![4, "let cow = 1;\nlet cow = 2;\nlet ".len()]);
    press(&mut app, "escape");
    // With every match already taken, q just drops the one it is on.
    app.state.views[view].cursor = ByteOffset(4);
    press(&mut app, "ctrl-shift-l");
    assert_eq!(marks(&app), 3);
    press(&mut app, "q");
    assert_eq!(marks(&app), 2);
    press(&mut app, "escape");

    // Motions move every cursor; x deletes at each, and A types at each line's end.
    app.state.views[view].cursor = ByteOffset(0);
    press(&mut app, "ctrl-alt-j");
    press(&mut app, "ctrl-alt-j");
    press(&mut app, "w");
    press(&mut app, "x");
    assert_eq!(
        text(&app),
        "let ow = 1;\nlet ow = 2;\nlet ow = 3;\nlet dog = cat;\n"
    );
    press(&mut app, "A");
    press(&mut app, "!");
    press(&mut app, "escape");
    assert_eq!(
        text(&app),
        "let ow = 1;!\nlet ow = 2;!\nlet ow = 3;!\nlet dog = cat;\n"
    );
}

#[test]
fn selecting_every_match_of_a_selected_part_of_a_word_matches_it_as_typed() {
    let (_app_dirs, mut app) = app();
    let (_, view) = app
        .state
        .open_text(TextBuffer::from_text("foobar\nxfoo\n"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    for key in ["v", "l", "l"] {
        app.handle_configured_key(KeyEvent::character(key.chars().next().unwrap()));
    }
    app.handle_configured_key("ctrl-shift-l".parse().expect("key"));
    let starts: Vec<usize> = app.state.views[view]
        .multi_marks
        .iter()
        .map(|mark| mark.start.get())
        .collect();
    assert_eq!(starts, vec![0, "foobar\nx".len()]);
}

#[test]
fn visual_block_i_and_a_type_before_and_after_every_row() {
    let (_app_dirs, mut app) = app();
    let (_, view) = app
        .state
        .open_text(TextBuffer::from_text("  x = 1\n  y = 2\n  z = 3\n"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    let keys = |app: &mut App, keys: &str| {
        for character in keys.chars() {
            app.handle_configured_key(KeyEvent::character(character));
        }
    };
    let text = |app: &App| {
        app.state.buffers[app.state.views[view].buffer]
            .text
            .to_string()
    };
    app.state.views[view].cursor = ByteOffset(2);
    app.handle_configured_key("ctrl-v".parse().expect("key"));
    keys(&mut app, "2jIlet ");
    app.handle_configured_key(KeyEvent::plain(crate::editor::input::KeyCode::Escape));
    assert_eq!(text(&app), "  let x = 1\n  let y = 2\n  let z = 3\n");
    app.state.views[view].cursor = ByteOffset("  let ".len());
    app.handle_configured_key("ctrl-v".parse().expect("key"));
    keys(&mut app, "jA:");
    app.handle_configured_key(KeyEvent::plain(crate::editor::input::KeyCode::Escape));
    assert_eq!(text(&app), "  let x: = 1\n  let y: = 2\n  let z = 3\n");
}

#[test]
fn synchronized_insert_navigation_edits_at_the_moved_caret() {
    let (_dirs, mut app) = app();
    app.set_dashboard_visibility(false);

    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("foo foo\n"), None)
        .unwrap();
    press_keys(&mut app, &["ctrl-n", "ctrl-n", "i", "right", "X", "escape"]);
    assert_eq!(app.state.buffers[buffer].text.to_string(), "fXoo foo\n");

    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text("foo foo\n"), None)
        .unwrap();
    press_keys(&mut app, &["ctrl-n", "ctrl-n", "i"]);
    let navigate = EditorTransaction::new(app.transaction_id())
        .with_operation(EditorOperation::SetCursor {
            view,
            position: ByteOffset(1),
        })
        .with_undo_policy(UndoPolicy::Ignore);
    app.state.apply_transaction(&navigate).unwrap();
    press_keys(&mut app, &["backspace", "escape"]);
    assert_eq!(app.state.buffers[buffer].text.to_string(), "oo foo\n");

    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("foo foo\nbar bar\n"), None)
        .unwrap();
    press_keys(&mut app, &["ctrl-v", "j", "A", "right", "X", "escape"]);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "foXo foo\nboar bar\n"
    );
}

#[test]
fn block_append_keeps_esc_copy_after_two_rights_without_live_followers() {
    let (_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text("foo foo\nbar bar\n"), None)
        .unwrap();
    press_keys(&mut app, &["ctrl-v", "j", "A"]);
    assert_eq!(app.state.views[view].block_insert.len(), 2);
    press_keys(&mut app, &["right"]);
    // The renderer highlights only the live positions in block_insert.
    assert!(app.state.views[view].block_insert.is_empty());
    press_keys(&mut app, &["right", "X"]);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "fooX foo\nbar bar\n"
    );
    press_keys(&mut app, &["escape"]);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "fooX foo\nboar bar\n"
    );
}

#[test]
fn dot_does_not_replay_an_older_change_after_a_multi_edit() {
    let (_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    for (edit, expected) in [
        (&["d"][..], "oo  \nXbar\n"),
        (&["x", "escape"][..], "oo oo oo\nXbar\n"),
        (&["i", "X", "escape"][..], "oo Xfoo Xfoo\nXbar\n"),
        (&["c", "escape"][..], "oo  \nXbar\n"),
        (&["n", "i", "escape"][..], "oo foo foo\nbar\n"),
    ] {
        let (buffer, _) = app
            .state
            .open_text(TextBuffer::from_text("foo foo foo\nXbar\n"), None)
            .unwrap();
        press_keys(&mut app, &["x", "w", "ctrl-n", "ctrl-n"]);
        press_keys(&mut app, edit);
        press_keys(&mut app, &["j", "0", "."]);
        assert_eq!(
            app.state.buffers[buffer].text.to_string(),
            expected,
            "{edit:?}"
        );
    }
}

#[test]
fn api_edit_during_multi_insert_invalidates_dot() {
    let (_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("foo foo foo\nXbar\n"), None)
        .unwrap();
    press_keys(&mut app, &["x", "w", "ctrl-n", "ctrl-n", "i"]);
    let revision = i64::try_from(app.state.buffers[buffer].text.revision().0).unwrap();
    let edit = CommandInvocation::new("edit.apply", InvocationSource::Test)
        .unwrap()
        .with_argument("revision", CommandValue::Integer(revision))
        .with_argument("start", CommandValue::Integer(3))
        .with_argument("end", CommandValue::Integer(3))
        .with_argument("text", CommandValue::String("X".into()))
        .with_argument("cursor", CommandValue::Integer(4));
    assert!(app.invoke_checked(edit));
    press_keys(&mut app, &["escape", "j", "0", "."]);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "oo Xfoo foo\nXbar\n"
    );
}

#[test]
fn vimmulti_r13_dot_records_changes_in_the_other_split() {
    let (_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    let (first_buffer, first_view) = app
        .state
        .open_text(TextBuffer::from_text("foo foo"), None)
        .unwrap();
    let first_pane = app.state.focused_window().unwrap();
    app.state
        .split_active(crate::windows::TileAxis::Horizontal, 500)
        .unwrap();
    let (second_buffer, second_view) = app
        .state
        .open_text(TextBuffer::from_text("abcd"), None)
        .unwrap();
    let second_pane = app.state.focused_window().unwrap();
    assert_ne!(first_pane, second_pane);

    app.state.focus_pane_id(first_pane).unwrap();
    assert_eq!(app.state.active_view(), Some(first_view));
    press_keys(&mut app, &["ctrl-n", "ctrl-n", "i"]);
    assert_eq!(app.state.views[first_view].block_insert.len(), 2);

    app.state.focus_pane_id(second_pane).unwrap();
    assert_eq!(app.state.active_view(), Some(second_view));
    press_keys(&mut app, &["x", "."]);
    assert_eq!(app.state.buffers[first_buffer].text.to_string(), "foo foo");
    assert_eq!(app.state.buffers[second_buffer].text.to_string(), "cd");
}

#[test]
fn vimmulti_r14_empty_multi_insert_preserves_other_splits_pending_change() {
    let (_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    let (first_buffer, first_view) = app
        .state
        .open_text(TextBuffer::from_text("abcd"), None)
        .unwrap();
    let first_pane = app.state.focused_window().unwrap();
    app.state
        .split_active(crate::windows::TileAxis::Horizontal, 500)
        .unwrap();
    let (second_buffer, second_view) = app
        .state
        .open_text(TextBuffer::from_text("foo foo"), None)
        .unwrap();
    let second_pane = app.state.focused_window().unwrap();

    app.state.focus_pane_id(first_pane).unwrap();
    press_keys(&mut app, &["i", "X"]);
    assert_eq!(app.state.views[first_view].cursor, ByteOffset(1));

    app.state.focus_pane_id(second_pane).unwrap();
    assert_eq!(app.state.active_view(), Some(second_view));
    press_keys(&mut app, &["ctrl-n", "ctrl-n", "i", "escape"]);
    assert_eq!(app.state.buffers[second_buffer].text.to_string(), "foo foo");

    app.state.focus_pane_id(first_pane).unwrap();
    assert_eq!(app.state.active_view(), Some(first_view));
    press_keys(&mut app, &["escape", "0", "."]);
    assert_eq!(app.state.buffers[first_buffer].text.to_string(), "XXabcd");
}

#[test]
fn vimmulti_r14_disk_reload_retires_multi_insert_before_normal_dot() {
    let (_dirs, mut app) = app();
    let path = app.state.workspace_root.join("multi-reload.txt");
    fs::write(&path, "foo foo").unwrap();
    app.start_open(path.clone());
    wait_vfs(&mut app);
    let buffer = app.state.active_buffer_id().unwrap();
    let view = app.state.active_view().unwrap();
    let source = app.state.buffers[buffer].text.source_version();
    app.set_dashboard_visibility(false);
    press_keys(&mut app, &["ctrl-n", "ctrl-n", "i"]);
    assert_eq!(app.state.views[view].block_insert.len(), 2);

    fs::write(&path, "abcd").unwrap();
    app.next_disk_check = None;
    crate::app::tests::wait_disk_check(&mut app);
    wait_vfs(&mut app);
    assert_eq!(app.state.active_view(), Some(view));
    assert_eq!(app.state.active_buffer_id(), Some(buffer));
    assert!(
        !app.state.buffers[buffer]
            .text
            .source_version()
            .same_instance(&source)
    );
    assert_eq!(
        app.state.views[view].mode,
        crate::editor::EditorMode::Normal
    );

    press_keys(&mut app, &["0", "x", "."]);
    assert_eq!(app.state.buffers[buffer].text.to_string(), "cd");
}

fn choose_vimmulti_r15_palette_command(app: &mut App, label: &str) {
    press_keys(app, &["f1"]);
    assert!(app.palette_is_open());
    app.picker_insert(label);
    let palette = app.search.picker_projection().expect("command palette");
    let selected = &palette.rows[palette.selected.unwrap()].label;
    assert_eq!(
        selected
            .rsplit_once(": ")
            .map_or(selected.as_str(), |(_, title)| title),
        label
    );
    press_keys(app, &["enter"]);
    assert!(!app.palette_is_open());
}

#[test]
fn vimmulti_r15_split_continues_recording_the_insert_change() {
    let (_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    let (buffer, from) = app
        .state
        .open_text(TextBuffer::from_text("abcd"), None)
        .unwrap();
    press_keys(&mut app, &["x", "i", "X"]);
    choose_vimmulti_r15_palette_command(&mut app, "Split pane horizontally");
    assert_ne!(app.state.active_view(), Some(from));
    assert_eq!(app.state.active_buffer_id(), Some(buffer));

    press_keys(&mut app, &["Y", "escape", "0", "."]);
    assert_eq!(app.state.buffers[buffer].text.to_string(), "XYXYbcd");
}

#[test]
fn vimmulti_r15_split_moves_multi_insert_without_replaying_the_old_dot() {
    let (_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    let (buffer, from) = app
        .state
        .open_text(TextBuffer::from_text("foo foo foo\nXbar"), None)
        .unwrap();
    press_keys(&mut app, &["x", "w", "ctrl-n", "ctrl-n", "i"]);
    choose_vimmulti_r15_palette_command(&mut app, "Split pane horizontally");
    let to = app.state.active_view().unwrap();
    assert_ne!(from, to);
    assert_eq!(app.state.active_buffer_id(), Some(buffer));

    let source = app.state.buffers[buffer].text.source_version();
    assert!(app.state.views[to].is_multi_insert(to, &source));
    assert!(!app.state.views[from].is_multi_insert(from, &source));
    assert!(app.state.views[from].block_insert.is_empty());
    assert_eq!(
        app.state.views[from].mode,
        crate::editor::EditorMode::Normal
    );

    press_keys(&mut app, &["X", "escape", "j", "0", "."]);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "oo Xfoo Xfoo\nXbar"
    );
}

#[test]
fn vimmulti_r15_tab_and_zoom_continue_recording_the_insert_change() {
    for zoom in [false, true] {
        let (_dirs, mut app) = app();
        app.set_dashboard_visibility(false);
        let (buffer, _) = app
            .state
            .open_text(TextBuffer::from_text("abcd"), None)
            .unwrap();
        if zoom {
            choose_vimmulti_r15_palette_command(&mut app, "Split pane horizontally");
        }
        let origin = app.state.active_view().unwrap();
        press_keys(&mut app, &["x", "i", "X"]);
        choose_vimmulti_r15_palette_command(
            &mut app,
            if zoom {
                "Zoom the pane"
            } else {
                "Open new tab"
            },
        );
        assert_ne!(app.state.active_view(), Some(origin));
        assert_eq!(app.state.active_buffer_id(), Some(buffer));
        assert_eq!(
            app.state.views[origin].mode,
            crate::editor::EditorMode::Normal
        );

        press_keys(&mut app, &["Y"]);
        if zoom {
            choose_vimmulti_r15_palette_command(&mut app, "Zoom the pane");
            assert_eq!(app.state.active_view(), Some(origin));
        }
        press_keys(&mut app, &["escape", "0", "."]);
        assert_eq!(
            app.state.buffers[buffer].text.to_string(),
            "XYXYbcd",
            "zoom={zoom}"
        );
    }
}

#[test]
fn vimmulti_r16_split_source_is_normal_and_keeps_only_the_previous_dot() {
    let (_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    let (buffer, from) = app
        .state
        .open_text(TextBuffer::from_text("abcd"), None)
        .unwrap();
    press_keys(&mut app, &["x", "i", "X"]);
    assert_eq!(app.state.views[from].cursor, ByteOffset(1));
    choose_vimmulti_r15_palette_command(&mut app, "Split pane horizontally");
    let to = app.state.active_view().unwrap();
    assert_ne!(to, from);
    assert_eq!(
        app.state.views[from].mode,
        crate::editor::EditorMode::Normal
    );
    assert_eq!(app.state.views[from].cursor, ByteOffset(0));
    assert_eq!(app.state.views[to].mode, crate::editor::EditorMode::Insert);
    assert_eq!(app.state.views[to].cursor, ByteOffset(1));
    assert_eq!(app.state.buffers[buffer].last_insert, None);

    choose_vimmulti_r15_palette_command(&mut app, "Focus next pane");
    assert_eq!(app.state.active_view(), Some(from));
    press_keys(&mut app, &["Y", "escape", "0"]);
    assert_eq!(app.state.registers.get('"').unwrap().text, "Xbcd");
    assert_eq!(app.state.buffers[buffer].text.to_string(), "Xbcd");
    press_keys(&mut app, &["."]);
    assert_eq!(app.state.buffers[buffer].text.to_string(), "bcd");
}

#[test]
fn vimmulti_r16_only_the_split_destination_finalizes_counted_insert() {
    let (_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    let (buffer, from) = app
        .state
        .open_text(TextBuffer::from_text("bcd"), None)
        .unwrap();
    press_keys(&mut app, &["2", "i", "X"]);
    choose_vimmulti_r15_palette_command(&mut app, "Split pane horizontally");
    assert_eq!(
        app.state.views[from].mode,
        crate::editor::EditorMode::Normal
    );
    assert_eq!(app.state.buffers[buffer].text.to_string(), "Xbcd");
    press_keys(&mut app, &["escape"]);
    assert_eq!(app.state.buffers[buffer].text.to_string(), "XXbcd");
}

#[test]
fn vimmulti_r17_split_source_at_final_newline_matches_escape() {
    let escaped_cursor = {
        let (_dirs, mut app) = app();
        app.set_dashboard_visibility(false);
        let (_, view) = app
            .state
            .open_text(TextBuffer::from_text("abc"), None)
            .unwrap();
        press_keys(&mut app, &["o", "escape"]);
        app.state.views[view].cursor
    };

    let (_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    let (buffer, from) = app
        .state
        .open_text(TextBuffer::from_text("abc"), None)
        .unwrap();
    press_keys(&mut app, &["o"]);
    let insert_cursor = app.state.views[from].cursor;
    assert_ne!(insert_cursor, escaped_cursor);
    choose_vimmulti_r15_palette_command(&mut app, "Split pane horizontally");
    let to = app.state.active_view().unwrap();
    assert_ne!(from, to);
    assert_eq!(
        app.state.views[from].mode,
        crate::editor::EditorMode::Normal
    );
    assert_eq!(app.state.views[from].cursor, escaped_cursor);
    assert_eq!(app.state.views[to].mode, crate::editor::EditorMode::Insert);
    assert_eq!(app.state.views[to].cursor, insert_cursor);

    choose_vimmulti_r15_palette_command(&mut app, "Focus next pane");
    assert_eq!(app.state.active_view(), Some(from));
    assert_eq!(app.state.views[from].cursor, escaped_cursor);
    press_keys(&mut app, &["x"]);
    assert_eq!(app.state.buffers[buffer].text.to_string(), "bc\n");
}

#[test]
fn vimmulti_r13_undo_ends_multi_insert_before_typing() {
    let (_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text("foo foo\nXbar\n"), None)
        .unwrap();
    press_keys(
        &mut app,
        &["j", "0", "x", "k", "0", "ctrl-n", "ctrl-n", "i"],
    );
    assert_eq!(app.state.views[view].block_insert.len(), 2);
    let undo = CommandInvocation::new("history.undo", InvocationSource::Test).unwrap();
    assert!(app.invoke_checked(undo));
    press_keys(&mut app, &["Y"]);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "foo foo\nYXbar\n"
    );
}

#[test]
fn vimmulti_r13_erasing_block_append_removes_generated_padding() {
    let (_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    let source = "abcde\nx\nvwxyz";
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text(source), None)
        .unwrap();
    press_keys(
        &mut app,
        &[
            "2",
            "l",
            "ctrl-v",
            "2",
            "j",
            "A",
            "X",
            "backspace",
            "escape",
        ],
    );
    assert_eq!(app.state.buffers[buffer].text.to_string(), source);
}

#[test]
fn block_insert_and_change_respect_short_rows() {
    let (_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    for (edit, expected) in [
        (&["I", "X", "escape"][..], "abXcde\nx\nvwXxyz\n"),
        (&["c", "X", "escape"][..], "abXde\nx\nvwXyz\n"),
        (&["A", "escape"][..], "abcde\nx\nvwxyz\n"),
        (&["A", "X", "escape"][..], "abcXde\nx  X\nvwxXyz\n"),
    ] {
        let (buffer, _) = app
            .state
            .open_text(TextBuffer::from_text("abcde\nx\nvwxyz\n"), None)
            .unwrap();
        press_keys(&mut app, &["0", "2", "l", "ctrl-v", "2", "j"]);
        press_keys(&mut app, edit);
        assert_eq!(
            app.state.buffers[buffer].text.to_string(),
            expected,
            "{edit:?}"
        );
    }
}

#[test]
fn block_insert_change_and_dot_include_rows_ending_at_the_edge() {
    let (_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    for (source, prefix, edit, expected) in [
        (
            "abcd\nx\nxyz\n",
            &["l"][..],
            &["I", "X", "escape"][..],
            "aXbcd\nxX\nxXyz\n",
        ),
        (
            "abcd\n\nxyz\n",
            &[][..],
            &["I", "X", "escape"][..],
            "Xabcd\nX\nXxyz\n",
        ),
        (
            "abcd\nx\nxyz\nabcd\nx\nxyz\n",
            &["l"][..],
            &["c", "X", "escape", "3", "j", "0", "l", "."][..],
            "aXcd\nxX\nxXz\naXcd\nxX\nxXz\n",
        ),
        (
            "abcd\n\nxyz\nabcd\n\nxyz\n",
            &[][..],
            &["c", "X", "escape", "3", "j", "0", "."][..],
            "Xbcd\nX\nXyz\nXbcd\nX\nXyz\n",
        ),
    ] {
        let (buffer, _) = app
            .state
            .open_text(TextBuffer::from_text(source), None)
            .unwrap();
        press_keys(&mut app, prefix);
        press_keys(&mut app, &["ctrl-v", "2", "j"]);
        press_keys(&mut app, edit);
        assert_eq!(
            app.state.buffers[buffer].text.to_string(),
            expected,
            "{source:?} {edit:?}"
        );
    }
}

#[test]
fn block_append_backspace_before_typing_does_not_erase_short_rows() {
    let (_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("abcde\nx\nvwxyz\n"), None)
        .unwrap();
    press_keys(
        &mut app,
        &[
            "2",
            "l",
            "ctrl-v",
            "2",
            "j",
            "A",
            "backspace",
            "X",
            "escape",
        ],
    );
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "abXde\nx\nvwxyz\n"
    );
}

#[test]
fn unknown_key_after_a_prefix_ends_the_sequence_without_editing() {
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("prefix.txt");
    fs::write(&path, b"Header\n").expect("file");
    app.start_open(path);
    wait_vfs(&mut app);
    // Neither sequence is bound; the second key must not run as `a` or `o` would.
    for character in ['[', 'o', ']', 'a'] {
        app.handle_configured_key(KeyEvent::character(character));
    }
    assert_eq!(
        app.state.buffers[app.state.active_buffer_id().expect("buffer")]
            .text
            .to_string(),
        "Header\n"
    );
    assert_eq!(
        app.state.views[app.state.active_view().expect("view")].mode,
        crate::editor::EditorMode::Normal
    );
}

#[test]
fn conflict_accept_rejects_unknown_sides_and_preserves_malformed_blocks() {
    let (_app_dirs, mut app) = app();
    let source = "<<<<<<< orphan\n>>>>>>> early\nunrelated\n<<<<<<<content\n<<<<< ours\nours\n=====\ntheirs\n>>>>> other\n";
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text(source), None)
        .unwrap();
    let revision = app.state.buffers[buffer].text.revision();
    app.process_effect(AppEffect::GitConflictAccept { side: "our".into() });
    assert_eq!(app.state.buffers[buffer].text.to_string(), source);
    assert_eq!(app.state.buffers[buffer].text.revision(), revision);
    assert!(
        app.ui
            .notification
            .as_ref()
            .is_some_and(|message| message.contains("conflict side"))
    );
    app.process_effect(AppEffect::GitConflictAccept {
        side: "theirs".into(),
    });
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "<<<<<<< orphan\n>>>>>>> early\nunrelated\n<<<<<<<content\ntheirs\n",
    );
    assert!(
        app.ui
            .notification
            .as_ref()
            .is_some_and(|message| message.contains("no conflicts left"))
    );
}

#[test]
fn conflict_keys_move_between_markers_and_wrap() {
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("merged.txt");
    fs::write(&path, b"Header\n<<<<<<< ours\na\n=======\nb\n>>>>>>> theirs\nmid\n<<<<<<< ours\nc\n=======\nd\n>>>>>>> theirs\n").expect("file");
    app.start_open(path);
    wait_vfs(&mut app);
    let line = |app: &mut App| {
        wait_vfs(app);
        let view = &app.state.views[app.state.active_view().expect("view")];
        app.state.buffers[view.buffer]
            .text
            .byte_to_line(view.cursor)
            .expect("line")
    };
    app.process_effect(AppEffect::GitConflictNavigate(1));
    assert_eq!(line(&mut app), 1);
    app.process_effect(AppEffect::GitConflictNavigate(1));
    assert_eq!(line(&mut app), 7);
    app.process_effect(AppEffect::GitConflictNavigate(1));
    assert_eq!(line(&mut app), 1, "wraps to the first");
    app.process_effect(AppEffect::GitConflictNavigate(-1));
    assert_eq!(line(&mut app), 7, "wraps to the last");
}

#[test]
fn the_first_disk_poll_detects_changes_since_opening() {
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("changed-before-poll.txt");
    fs::write(&path, "before\n").unwrap();
    app.start_open(path.clone());
    wait_vfs(&mut app);
    let buffer = app.state.active_buffer_id().unwrap();
    fs::write(&path, "after opening\n").unwrap();
    app.next_disk_check = None;
    crate::app::tests::wait_disk_check(&mut app);
    assert!(app.documents.file_work_pending());
    assert_eq!(app.state.buffers[buffer].text.to_string(), "before\n");
    wait_vfs(&mut app);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "after opening\n"
    );
    assert!(!app.state.buffers[buffer].dirty);
}

#[test]
fn disk_checks_preserve_unsaved_edits_and_warn_only_when_disk_contents_differ() {
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("dirty-before-poll.txt");
    fs::write(&path, "disk\n").unwrap();
    app.start_open(path.clone());
    wait_vfs(&mut app);
    let buffer = app.state.active_buffer_id().unwrap();
    app.replace_with_recovered(buffer, "unsaved\n".into())
        .unwrap();
    let source = app.state.buffers[buffer].text.source_version();
    app.clear_notice();
    app.next_disk_check = None;
    crate::app::tests::wait_disk_check(&mut app);
    wait_vfs(&mut app);
    assert!(app.ui.notification.is_none());
    assert_eq!(app.state.buffers[buffer].text.source_version(), source);
    assert!(app.state.buffers[buffer].dirty);
    fs::write(&path, "different disk contents\n").unwrap();
    app.next_disk_check = None;
    crate::app::tests::wait_disk_check(&mut app);
    wait_vfs(&mut app);
    assert_eq!(app.state.buffers[buffer].text.to_string(), "unsaved\n");
    assert_eq!(app.state.buffers[buffer].text.source_version(), source);
    assert_eq!(
        app.ui.notification.as_deref(),
        Some(
            app.message(
                "file_changed_on_disk",
                &[("path", app.workspace_relative_label(&path))],
            )
            .as_str()
        )
    );
}

#[test]
fn reload_normalizes_every_view_of_the_buffer_without_changing_focus() {
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("shortened.txt");
    fs::write(&path, "long first line\nsecond line\n").unwrap();
    app.start_open(path.clone());
    wait_vfs(&mut app);
    let buffer = app.state.active_buffer_id().unwrap();
    let first = app.state.active_view().unwrap();
    app.state
        .split_active(crate::windows::TileAxis::Horizontal, 500)
        .unwrap();
    let second = app.state.active_view().unwrap();
    app.state.views[first].cursor = ByteOffset(20);
    app.state.views[second].cursor = ByteOffset(20);
    app.state
        .split_active(crate::windows::TileAxis::Vertical, 500)
        .unwrap();
    fs::write(&path, "x\n").unwrap();
    app.start_reload(false);
    let (_, other) = app
        .state
        .open_text(TextBuffer::from_text("other"), None)
        .unwrap();
    wait_vfs(&mut app);
    assert_eq!(app.state.active_view(), Some(other));
    assert_eq!(app.state.buffers[buffer].text.to_string(), "x\n");
    // Both views retain the nearest column on the shortened line.
    assert_eq!(app.state.views[first].cursor, ByteOffset(1));
    assert_eq!(app.state.views[second].cursor, ByteOffset(1));
}

#[test]
fn clean_buffers_follow_the_disk_and_changed_ones_keep_their_text() {
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("watched.txt");
    fs::write(&path, b"first\n").expect("file");
    app.start_open(path.clone());
    wait_vfs(&mut app);
    let buffer = app.state.active_buffer_id().expect("buffer");
    let source = app.state.buffers[buffer].text.source_version();
    app.next_disk_check = None;
    crate::app::tests::wait_disk_check(&mut app);
    wait_vfs(&mut app);
    assert_eq!(app.state.buffers[buffer].text.source_version(), source);

    // Longer content, so the length differs even if the clock did not tick.
    fs::write(&path, b"from outside\n").expect("rewrite");
    app.next_disk_check = None;
    crate::app::tests::wait_disk_check(&mut app);
    wait_vfs(&mut app);
    assert_eq!(app.state.buffers[buffer].text.to_string(), "from outside\n");

    app.state.buffers[buffer].dirty = true;
    fs::write(&path, b"outside again and longer\n").expect("rewrite");
    app.next_disk_check = None;
    crate::app::tests::wait_disk_check(&mut app);
    wait_vfs(&mut app);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "from outside\n",
        "unsaved work stays"
    );
}

pub(in crate::app) fn wait_syntax(app: &mut App, buffer: crate::editor::BufferId) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        app.process_syntax();
        if app.syntax.source(buffer) == Some(&app.state.buffers[buffer].text.source_version())
            && app.syntax.result(buffer).is_some_and(|result| {
                Some(result.language)
                    == crate::language::syntax::language_for_document(
                        app.state.buffers[buffer].path.as_deref(),
                        "",
                    )
            })
        {
            break;
        }
        assert!(Instant::now() < deadline, "syntax reply timed out");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn parsed_multiline_string_does_not_change_pairs_outside_it() {
    let (_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    // The quote closing the multiline literal is on the same line as the stray comment quote.
    let source = "fn main() {\n    call(first,\n        \"prefix\nlast\", // (\" is shown in the output\n        42);\n}";
    let path = app.state.workspace_root.join("outside.rs");
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text(source), Some(path))
        .unwrap();
    wait_syntax(&mut app, buffer);
    assert!(
        app.state.buffers[buffer]
            .current_syntax_objects()
            .iter()
            .any(|object| object.kind == crate::editor::SyntaxObjectKind::MultilineString)
    );

    let open = ByteOffset(source.find("call(").unwrap() + "call".len());
    let close = ByteOffset(source.find("42)").unwrap() + "42".len());
    app.state.views[view].cursor = close;
    press(&mut app, "%");
    assert_eq!(app.state.views[view].cursor, open);
    press(&mut app, "%");
    assert_eq!(app.state.views[view].cursor, close);
    press_keys(&mut app, &["d", "%"]);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "fn main() {\n    call;\n}"
    );
}

#[test]
fn parsed_multiline_string_finds_its_next_delimiter_from_text() {
    let (_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    let source = "fn main() {\n    f(\"prefix\ntext (ok)\");\n}";
    let path = app.state.workspace_root.join("inside.rs");
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text(source), Some(path))
        .unwrap();
    wait_syntax(&mut app, buffer);

    let start = ByteOffset(source.find("text").unwrap());
    app.state.views[view].cursor = start;
    press(&mut app, "%");
    assert_eq!(
        app.state.views[view].cursor,
        ByteOffset(source.find("(ok)").unwrap() + "(ok".len())
    );
    app.state.views[view].cursor = start;
    press_keys(&mut app, &["d", "%"]);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "fn main() {\n    f(\"prefix\n\");\n}"
    );
}

#[test]
fn closing_quote_of_parsed_multiline_string_uses_normal_pair_lookahead() {
    assert_closing_quote_matches_call("fn main() {\n    println!(\"hello\nworld\");\n}\n");
}

#[test]
fn closing_quote_of_parsed_multiline_string_skips_inner_delimiters() {
    assert_closing_quote_matches_call("fn main() {\n    println!(\"expected (\ntry again\");\n}\n");
}

fn assert_closing_quote_matches_call(source: &str) {
    let (_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    let path = app.state.workspace_root.join("closing_quote.rs");
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text(source), Some(path))
        .unwrap();
    wait_syntax(&mut app, buffer);

    let quote = ByteOffset(source.rfind('"').unwrap());
    assert!(
        app.state.buffers[buffer]
            .current_syntax_objects()
            .iter()
            .any(
                |object| object.kind == crate::editor::SyntaxObjectKind::MultilineString
                    && object.outer.1 == quote.get() + 1
            )
    );
    // Vim and Neovim look ahead to the call's closing parenthesis, then jump back.
    app.state.views[view].cursor = quote;
    press(&mut app, "%");
    assert_eq!(
        app.state.views[view].cursor,
        ByteOffset(source.find("println!(").unwrap() + "println!".len())
    );
    app.state.views[view].cursor = quote;
    press_keys(&mut app, &["d", "%"]);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "fn main() {\n    println!);\n}\n"
    );
}

#[test]
fn matching_pair_uses_only_current_enabled_syntax_after_a_string_moves() {
    let (_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    let source = "fn main() {\n    f(\"(\ntext\");\n}";
    let path = app.state.workspace_root.join("moving.rs");
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text(source), Some(path))
        .unwrap();
    wait_syntax(&mut app, buffer);

    let start = source.find("\"(").unwrap() + 1;
    app.state.views[view].cursor = ByteOffset(start);
    press(&mut app, "%");
    assert_eq!(app.state.views[view].cursor, ByteOffset(start));
    press_keys(&mut app, &["d", "%"]);
    assert_eq!(app.state.buffers[buffer].text.to_string(), source);

    // Move the string by editing the source, before the next parse can be used.
    press_keys(&mut app, &["g", "g", "0", "i", "space", "escape"]);
    let moved = format!(" {source}");
    assert_eq!(app.state.buffers[buffer].text.to_string(), moved);
    let start = ByteOffset(start + 1);
    let close = ByteOffset(moved.find("\");").unwrap() + 1);
    let fallback = " fn main() {\n    f(\";\n}";
    app.state.views[view].cursor = start;
    press(&mut app, "%");
    assert_eq!(app.state.views[view].cursor, close);
    app.state.views[view].cursor = start;
    press_keys(&mut app, &["d", "%"]);
    assert_eq!(app.state.buffers[buffer].text.to_string(), fallback);
    press(&mut app, "u");
    assert_eq!(app.state.buffers[buffer].text.to_string(), moved);
    wait_syntax(&mut app, buffer);
    app.state.views[view].cursor = start;
    press(&mut app, "%");
    assert_eq!(app.state.views[view].cursor, start);

    let mut config = crate::config::load_bundled_config();
    config.config.syntax.enabled = false;
    app.apply_configuration_candidate(config, false).unwrap();
    app.process_syntax();
    assert!(app.state.buffers[buffer].syntax_objects.is_none());
    assert_eq!(app.state.buffers[buffer].text.to_string(), moved);
    app.state.views[view].cursor = start;
    press(&mut app, "%");
    assert_eq!(app.state.views[view].cursor, close);
    app.state.views[view].cursor = start;
    press_keys(&mut app, &["d", "%"]);
    assert_eq!(app.state.buffers[buffer].text.to_string(), fallback);
}

#[test]
fn syntax_selection_grows_shrinks_and_resets_after_motion() {
    let (_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    let source = "fn main() { call(alpha, beta); }";
    let path = app.state.workspace_root.join("select.rs");
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text(source), Some(path))
        .unwrap();
    wait_syntax(&mut app, buffer);
    let start = ByteOffset(source.find("alpha").unwrap());
    app.state.views[view].cursor = start;
    press_keys(&mut app, &["ctrl-space"]);
    let small = app.state.views[view].selection.unwrap();
    assert_eq!(small.anchor, start);
    assert_eq!(small.head.get(), start.get() + 4);
    press_keys(&mut app, &["ctrl-space"]);
    let large = app.state.views[view].selection.unwrap();
    assert!(large.anchor < small.anchor && large.head > small.head);
    press_keys(&mut app, &["backspace"]);
    assert_eq!(app.state.views[view].selection, Some(small));
    press_keys(&mut app, &["backspace"]);
    assert_eq!(app.state.views[view].selection, None);
    assert_eq!(app.state.views[view].cursor, start);
    assert_eq!(
        app.state.views[view].mode,
        crate::editor::EditorMode::Normal
    );
    press_keys(&mut app, &["ctrl-space", "l", "backspace"]);
    assert!(app.state.views[view].syntax_selections.is_empty());
    assert_eq!(app.state.views[view].cursor.get(), small.head.get() + 1);
    assert_eq!(app.state.buffers[buffer].text.to_string(), source);
}

#[test]
fn syntax_argument_swaps_follow_the_argument_repeat_and_undo_atomically() {
    let (_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    let source = "fn main() { call(éclair, two, three); }";
    let path = app.state.workspace_root.join("swap.rs");
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text(source), Some(path))
        .unwrap();
    wait_syntax(&mut app, buffer);
    app.state.views[view].cursor = ByteOffset(source.find("éclair").unwrap());
    press_keys(&mut app, &["space", "c", ">"]);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "fn main() { call(two, éclair, three); }"
    );
    assert_eq!(
        app.state.views[view].cursor.get(),
        source.find("éclair").unwrap() + 5
    );
    wait_syntax(&mut app, buffer);
    press_keys(&mut app, &["."]);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "fn main() { call(two, three, éclair); }"
    );
    press_keys(&mut app, &["u"]);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "fn main() { call(two, éclair, three); }"
    );
    press_keys(&mut app, &["u"]);
    assert_eq!(app.state.buffers[buffer].text.to_string(), source);
    press_keys(&mut app, &["ctrl-r"]);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "fn main() { call(two, éclair, three); }"
    );
    wait_syntax(&mut app, buffer);
    app.state.views[view].cursor = ByteOffset(
        app.state.buffers[buffer]
            .text
            .to_string()
            .find("éclair")
            .unwrap(),
    );
    press_keys(&mut app, &["space", "c", "<"]);
    assert_eq!(app.state.buffers[buffer].text.to_string(), source);
}

#[test]
fn syntax_swaps_stay_with_siblings_and_preserve_comments_and_separators() {
    let (_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    let source = "fn main() { call(inner(a, b), /* note */ c, d,); }";
    let path = app.state.workspace_root.join("nested.rs");
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text(source), Some(path))
        .unwrap();
    wait_syntax(&mut app, buffer);
    app.state.views[view].cursor = ByteOffset(source.find("a, b").unwrap());
    press_keys(&mut app, &["space", "c", ">"]);
    let swapped = "fn main() { call(inner(b, a), /* note */ c, d,); }";
    assert_eq!(app.state.buffers[buffer].text.to_string(), swapped);
    wait_syntax(&mut app, buffer);
    press_keys(&mut app, &["space", "c", ">"]);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        swapped,
        "must not swap an inner argument with c"
    );
    app.state.views[view].cursor = ByteOffset(swapped.find("inner").unwrap());
    press_keys(&mut app, &["2", "space", "c", ">"]);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "fn main() { call(d, /* note */ c, inner(b, a),); }"
    );
}

#[test]
fn syntax_objects_and_definition_motions_work_through_operators_and_dot() {
    let (_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    let source = "// first\nfn one() {}\n// second\nfn two() {}\nstruct A {}\nstruct B {}\n";
    let path = app.state.workspace_root.join("objects.rs");
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text(source), Some(path))
        .unwrap();
    wait_syntax(&mut app, buffer);
    press_keys(&mut app, &["2", "]", "f"]);
    assert_eq!(
        app.state.views[view].cursor.get(),
        source.find("fn two").unwrap()
    );
    press_keys(&mut app, &["[", "f"]);
    assert_eq!(
        app.state.views[view].cursor.get(),
        source.find("fn one").unwrap()
    );
    press_keys(&mut app, &["]", "c", "]", "c", "[", "c"]);
    assert_eq!(
        app.state.views[view].cursor.get(),
        source.find("struct A").unwrap()
    );
    app.state.views[view].cursor = ByteOffset(3);
    press_keys(&mut app, &["d", "i", "/"]);
    assert!(
        app.state.buffers[buffer]
            .text
            .to_string()
            .starts_with("// \n")
    );
    wait_syntax(&mut app, buffer);
    app.state.views[view].cursor = ByteOffset(
        app.state.buffers[buffer]
            .text
            .to_string()
            .find("second")
            .unwrap(),
    );
    press_keys(&mut app, &["."]);
    assert!(
        !app.state.buffers[buffer]
            .text
            .to_string()
            .contains("second")
    );
    press_keys(&mut app, &["u", "u"]);
    assert_eq!(app.state.buffers[buffer].text.to_string(), source);
    wait_syntax(&mut app, buffer);
    app.state.views[view].cursor = ByteOffset(source.find("fn one").unwrap());
    press_keys(&mut app, &["d", "]", "f"]);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "// first\nfn two() {}\nstruct A {}\nstruct B {}\n"
    );
    press_keys(&mut app, &["u"]);
    assert_eq!(app.state.buffers[buffer].text.to_string(), source);
}

#[test]
fn syntax_palette_objects_select_functions_classes_arguments_and_comments() {
    let (_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    let source = "// hello\nstruct A { field: u8 }\nfn one(x: u8) { call(x); }";
    let path = app.state.workspace_root.join("palette.rs");
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text(source), Some(path))
        .unwrap();
    wait_syntax(&mut app, buffer);
    for (kind, at, expected) in [
        ("inner_function", "call", " call(x); "),
        ("a_function", "call", "fn one(x: u8) { call(x); }"),
        ("inner_class", "field", " field: u8 "),
        ("a_class", "field", "struct A { field: u8 }"),
        ("inner_argument", "x: u8", "x: u8"),
        ("a_argument", "x: u8", "x: u8"),
        ("inner_comment", "hello", "hello"),
        ("a_comment", "hello", "// hello"),
    ] {
        app.state.views[view].cursor = ByteOffset(source.find(at).unwrap());
        assert!(
            app.invoke_checked(
                crate::editor::CommandInvocation::new(
                    &format!("syntax.select.{kind}"),
                    InvocationSource::CommandLine
                )
                .unwrap()
            )
        );
        let selection = app.state.views[view].selection.unwrap();
        let end = crate::editor::text::next_grapheme_boundary(
            &app.state.buffers[buffer].text,
            selection.head,
        );
        assert_eq!(
            &source[selection.anchor.get()..end.get()],
            expected,
            "{kind}"
        );
        press_keys(&mut app, &["escape"]);
    }
}

#[test]
fn syntax_edits_refuse_stale_ranges_and_selection_history_does_not_cross_edits() {
    let (_dirs, mut app) = app();
    app.set_dashboard_visibility(false);
    let source = "fn main() { call(a, b); }";
    let path = app.state.workspace_root.join("stale.rs");
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text(source), Some(path))
        .unwrap();
    wait_syntax(&mut app, buffer);
    app.state.views[view].cursor = ByteOffset(source.find("a, b").unwrap());
    press_keys(&mut app, &["ctrl-space", "d"]);
    assert!(app.state.views[view].syntax_selections.is_empty());
    let after = app.state.buffers[buffer].text.to_string();
    assert!(
        !app.invoke_checked(
            crate::editor::CommandInvocation::new(
                "syntax.argument.swap_next",
                InvocationSource::CommandLine
            )
            .unwrap()
        )
    );
    assert_eq!(app.state.buffers[buffer].text.to_string(), after);
    press_keys(&mut app, &["u"]);
    assert_eq!(app.state.buffers[buffer].text.to_string(), source);
}

#[test]
fn syntax_objects_refresh_when_only_the_document_language_changes() {
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("hello.rs");
    let (buffer, _) = app
        .state
        .open_text(
            TextBuffer::from_text("def hello():\n    return 1\n"),
            Some(path),
        )
        .unwrap();
    wait_syntax(&mut app, buffer);
    let revision = app.state.buffers[buffer].text.revision();
    app.state.buffers[buffer].path = Some(app.state.workspace_root.join("hello.py"));
    wait_syntax(&mut app, buffer);
    let (at, objects) = app.state.buffers[buffer].syntax_objects.as_ref().unwrap();
    assert_eq!(*at, revision);
    assert!(
        objects
            .iter()
            .any(|object| object.kind == crate::editor::SyntaxObjectKind::Function)
    );

    app.state.buffers[buffer].path = Some(app.state.workspace_root.join("hello.txt"));
    app.process_syntax();
    assert_eq!(app.state.buffers[buffer].text.revision(), revision);
    assert!(app.state.buffers[buffer].syntax_objects.is_none());
}

#[test]
fn collapsed_syntax_folds_follow_lines_inserted_above_them() {
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("hello.rs");
    let (buffer, _) = app
        .state
        .open_text(
            TextBuffer::from_text("\nfn hello() {\n    let a = 1;\n}\n"),
            Some(path),
        )
        .unwrap();
    app.set_dashboard_visibility(false);
    wait_syntax(&mut app, buffer);
    let fold = app
        .ui
        .syntax_folds
        .iter_mut()
        .find(|fold| fold.start_line == 1)
        .unwrap();
    fold.collapsed = true;
    let end = fold.end_line;
    let revision = app.state.buffers[buffer].text.revision();
    app.state.buffers[buffer]
        .text
        .apply_edits(&crate::editor::text::TextEditSet::new(
            revision,
            vec![crate::editor::text::TextEdit::new(
                ByteRange::empty(ByteOffset(0)),
                "\n",
            )],
        ))
        .unwrap();
    // A view change rebuilds rows while this buffer still has its older parse.
    app.process_syntax();
    app.state
        .split_active(crate::windows::TileAxis::Horizontal, 500)
        .unwrap();
    app.process_syntax();
    assert!(
        app.ui
            .syntax_folds
            .iter()
            .any(|fold| fold.collapsed && fold.start_line == 2 && fold.end_line == end + 1)
    );
    wait_syntax(&mut app, buffer);
    assert!(
        app.ui
            .syntax_folds
            .iter()
            .any(|fold| fold.collapsed && fold.start_line == 2 && fold.end_line == end + 1)
    );
}

#[test]
fn idle_syntax_and_clipboard_polls_preserve_frame_revisions() {
    let (_app_dirs, mut app) = app();
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("let word = 1;"), None)
        .unwrap();
    app.ui.lsp_semantic_spans = vec![crate::ui::UiSyntaxSpan {
        buffer,
        revision: app.state.buffers[buffer].text.revision(),
        range: ByteRange::new(ByteOffset(4), ByteOffset(8)).unwrap(),
        role: crate::config::Highlight::VARIABLE,
    }];
    app.process_syntax();
    let before = (app.state.revision, app.ui.revision);
    for _ in 0..3 {
        app.process_syntax();
        assert!(app.process_clipboard().is_none());
        assert_eq!((app.state.revision, app.ui.revision), before);
    }
}

#[test]
fn colours_follow_typed_text_until_the_next_parse_or_token_reply() {
    let (_app_dirs, mut app) = app();
    app.state
        .open_text(
            crate::editor::text::TextBuffer::from_text("let word = 1;"),
            None,
        )
        .unwrap();
    app.set_dashboard_visibility(false);
    let buffer = app.state.active_buffer_id().expect("buffer");
    let word = ByteRange::new(ByteOffset(4), ByteOffset(8)).unwrap();
    app.ui.lsp_semantic_spans = vec![crate::ui::UiSyntaxSpan {
        buffer,
        revision: app.state.buffers[buffer].text.revision(),
        range: word,
        role: crate::config::Highlight::VARIABLE,
    }];
    for key in ['i', 'X'] {
        app.handle_configured_key(KeyEvent::character(key));
    }
    let revision = app.ui.revision;
    app.process_syntax();
    assert!(app.ui.revision > revision);
    let span = app.ui.lsp_semantic_spans.first().expect("the colour stays");
    assert_eq!(span.revision, app.state.buffers[buffer].text.revision());
    assert_eq!(
        span.range,
        ByteRange::new(ByteOffset(5), ByteOffset(9)).unwrap()
    );
}

#[cfg(unix)]
#[test]
fn recovery_through_an_alias_preserves_the_already_open_dirty_buffer() {
    let (_app_dirs, mut app) = app();
    app.recovery.skip_maintenance();
    let path = app.state.workspace_root.join("current.txt");
    let alias = app.state.workspace_root.join("old.txt");
    fs::write(&path, "disk").unwrap();
    std::os::unix::fs::symlink(&path, &alias).unwrap();
    let (original, _) = app
        .state
        .open_text(TextBuffer::from_text("disk"), Some(path.clone()))
        .unwrap();
    app.replace_with_recovered(original, "new unsaved work".into())
        .unwrap();
    let journal = app.state.workspace_root.join("journal.toml");
    fs::write(&journal, "journal").unwrap();
    let record = crate::files::RecoveryRecord::new(Some(&alias), 1, "recovered draft".into());
    let id = app
        .documents
        .read_scoped(alias, vec![app.state.workspace_root.clone()])
        .unwrap();
    app.recovery
        .register_read(id, journal, record, app.workspace.version(), None);
    wait_vfs(&mut app);
    let recovered = app.state.active_buffer_id().unwrap();
    assert_ne!(recovered, original);
    assert_eq!(
        app.state.buffers[original].text.to_string(),
        "new unsaved work"
    );
    assert!(app.state.buffers[original].dirty);
    assert_eq!(app.state.buffers[original].path.as_ref(), Some(&path));
    assert_eq!(
        app.state.buffers[recovered].text.to_string(),
        "recovered draft"
    );
    assert!(app.state.buffers[recovered].dirty);
    assert!(app.state.buffers[recovered].path.is_none());
    assert_eq!(fs::read_to_string(path).unwrap(), "disk");
}

#[test]
fn recovery_replies_never_replace_a_buffer_opened_during_the_read() {
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("recover.txt");
    fs::write(&path, "disk").unwrap();
    let id = app
        .documents
        .read_scoped(path.clone(), vec![app.state.workspace_root.clone()])
        .unwrap();
    let mut record = crate::files::RecoveryRecord::new(Some(&path), 1, "recovered".into());
    record.base = crate::files::RecoveryBase::from_persisted(b"disk");
    app.recovery.register_read(
        id,
        path.with_extension("journal"),
        record,
        app.workspace.version(),
        None,
    );
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("disk"), Some(path))
        .unwrap();
    app.replace_with_recovered(buffer, "new edits".into())
        .unwrap();
    wait_vfs(&mut app);
    assert_eq!(app.state.buffers[buffer].text.to_string(), "new edits");
    let recovered = &app.state.buffers[app.state.active_buffer_id().unwrap()];
    assert_eq!(recovered.text.to_string(), "recovered");
    assert!(recovered.path.is_none());
    assert!(recovered.dirty);
}

#[test]
fn recovery_missing_original_is_bound_only_inside_the_workspace() {
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("missing.txt");
    let id = app
        .documents
        .read_scoped(path.clone(), vec![app.state.workspace_root.clone()])
        .unwrap();
    let mut record = crate::files::RecoveryRecord::new(Some(&path), 1, "recovered".into());
    record.base = crate::files::RecoveryBase::Missing;
    app.recovery.register_read(
        id,
        path.with_extension("journal"),
        record,
        app.workspace.version(),
        None,
    );
    wait_vfs(&mut app);
    let recovered = &app.state.buffers[app.state.active_buffer_id().unwrap()];
    assert_eq!(recovered.path.as_ref(), Some(&path));
    assert_eq!(recovered.text.to_string(), "recovered");
}

#[test]
fn recovery_missing_parent_does_not_bind_an_unvalidated_destination() {
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("missing-parent/original.txt");
    let id = app
        .documents
        .read_scoped(path.clone(), vec![app.state.workspace_root.clone()])
        .unwrap();
    let mut record = crate::files::RecoveryRecord::new(Some(&path), 1, "recovered".into());
    record.base = crate::files::RecoveryBase::Missing;
    app.recovery.register_read(
        id,
        path.with_extension("journal"),
        record,
        app.workspace.version(),
        None,
    );
    wait_vfs(&mut app);
    let recovered = &app.state.buffers[app.state.active_buffer_id().unwrap()];
    assert_eq!(recovered.text.to_string(), "recovered");
    assert!(recovered.path.is_none());
    assert!(recovered.dirty);
}

#[cfg(unix)]
#[test]
fn recovery_rejected_paths_and_missing_files_under_outside_symlinks_become_scratch() {
    for exists in [true, false] {
        let (_app_dirs, mut app) = app();
        let outside = tempdir().unwrap();
        if exists {
            fs::write(outside.path().join("original.txt"), "").unwrap();
        }
        let link = app.state.workspace_root.join("link");
        std::os::unix::fs::symlink(outside.path(), &link).unwrap();
        let path = link.join("original.txt");
        let id = app
            .documents
            .read_scoped(path.clone(), vec![app.state.workspace_root.clone()])
            .unwrap();
        let mut record = crate::files::RecoveryRecord::new(Some(&path), 1, "recovered".into());
        record.base = if exists {
            crate::files::RecoveryBase::from_persisted(b"")
        } else {
            crate::files::RecoveryBase::Missing
        };
        app.recovery.register_read(
            id,
            path.with_extension("journal"),
            record,
            app.workspace.version(),
            None,
        );
        wait_vfs(&mut app);
        let recovered = &app.state.buffers[app.state.active_buffer_id().unwrap()];
        assert_eq!(recovered.text.to_string(), "recovered");
        assert!(recovered.path.is_none());
        assert!(recovered.dirty);
        assert_eq!(outside.path().join("original.txt").exists(), exists);
    }
}

#[test]
fn recovery_failure_and_cancelled_reads_preserve_the_journal() {
    let (_app_dirs, mut app) = app();
    app.recovery.skip_maintenance();
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("saved"), None)
        .unwrap();
    app.state.buffers[buffer].read_only = true;
    assert!(app.replace_with_recovered(buffer, "draft".into()).is_err());
    assert_eq!(app.state.buffers[buffer].text.to_string(), "saved");
    let path = app.state.workspace_root.join("recover.txt");
    fs::write(&path, "disk").unwrap();
    let journal = app.state.workspace_root.join("journal.toml");
    fs::write(&journal, "recoverable").unwrap();
    let record = crate::files::RecoveryRecord::new(Some(&path), 1, "draft".into());
    app.recovery
        .fixture_records(vec![(journal.clone(), record)]);
    app.recover_journal(&journal);
    app.open_recovery_picker();
    assert!(!app.recovery_picker_open());
    app.workspace.fixture_safe_mode(true);
    wait_vfs(&mut app);
    app.open_recovery_picker();
    assert!(
        app.recovery_picker_open(),
        "cancelled reads release the journal"
    );
    assert_eq!(fs::read_to_string(journal).unwrap(), "recoverable");
    assert!(
        app.state
            .buffers
            .values()
            .all(|buffer| buffer.text.to_string() != "draft")
    );
}

#[test]
fn flash_labels_only_visible_wrapped_rows_and_horizontal_columns() {
    for wrap in [true, false] {
        let (_app_dirs, mut app) = app();
        app.window_session.observe_size((12, 8));
        let mut fixture = app.configuration.fixture_snapshot();
        fixture.settings.editor.wrap = wrap;
        fixture.settings.editor.line_numbers = crate::config::LineNumbers::Off;
        fixture.settings.ui.status_line.enabled = false;
        app.configuration.install_fixture(fixture);
        let (_, view) = app
            .state
            .open_text(
                TextBuffer::from_text(&format!("{}\nx x x", "x ".repeat(200))),
                None,
            )
            .unwrap();
        app.set_dashboard_visibility(false);
        app.reconcile_editor_windows();
        let viewport = crate::ui::active_editor_pane_viewport(&app.state, &app.ui).unwrap();
        let width = crate::ui::editor_state_content_width(
            &app.state,
            &app.state.buffers[app.state.views[view].buffer].text,
            &app.configuration.settings().editor,
            viewport.width,
        );
        let (first, end) = if wrap {
            app.state.views[view].scroll_wrap_row = 1;
            app.state.views[view].cursor = ByteOffset(width);
            (width, width * (usize::from(viewport.height) + 1))
        } else {
            app.state.views[view].scroll_column = 10;
            app.state.views[view].cursor = ByteOffset(10);
            (10, 10 + width)
        };
        app.begin_flash();
        press_keys(&mut app, &["x"]);
        let flash = app.flash.as_ref().expect("several visible matches");
        let starts = flash
            .targets
            .iter()
            .map(|(mark, _)| {
                app.state.buffers[flash.buffer]
                    .decorations
                    .range(*mark)
                    .unwrap()
                    .start
                    .get()
            })
            .collect::<Vec<_>>();
        let expected = (first..end)
            .filter(|at| at % 2 == 0 && *at != first)
            .collect::<Vec<_>>();
        assert_eq!(starts, expected, "wrap={wrap}");
        assert!(flash.targets.iter().any(|(_, label)| label.is_some()));
    }
}

#[test]
fn flash_follows_source_scrolling_and_does_not_label_clipped_inlay_anchors() {
    let (_app_dirs, mut app) = app();
    app.window_session.observe_size((20, 8));
    let mut fixture = app.configuration.fixture_snapshot();
    fixture.settings.editor.wrap = false;
    fixture.settings.editor.line_numbers = crate::config::LineNumbers::Off;
    fixture.settings.ui.status_line.enabled = false;
    app.configuration.install_fixture(fixture);
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text(&"x ".repeat(100)), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    app.reconcile_editor_windows();
    app.state.views[view].scroll_column = 10;
    app.state.views[view].cursor = ByteOffset(10);
    for position in [0, 18] {
        app.ui.lsp_inlay_hints.push(crate::ui::UiInlayHint {
            buffer,
            revision: app.state.buffers[buffer].text.revision(),
            position: ByteOffset(position),
            label: "hint".repeat(20),
        });
    }
    app.begin_flash();
    press_keys(&mut app, &["x"]);
    let flash = app.flash.as_ref().expect("three visible matches");
    assert_eq!(
        flash
            .targets
            .iter()
            .map(|(mark, _)| app.state.buffers[flash.buffer]
                .decorations
                .range(*mark)
                .unwrap()
                .start
                .get())
            .collect::<Vec<_>>(),
        vec![12, 14, 16]
    );
    let frame = render(
        &app.state,
        &app.ui,
        app.configuration.settings(),
        app.configuration.dashboard(),
        20,
        8,
    );
    for label in flash.targets.iter().filter_map(|(_, label)| *label) {
        assert!((0..8).any(|row| frame.grid.row_text(row).contains(label)));
    }
}

#[test]
fn flash_ignores_wrapped_folded_and_horizontally_clipped_text() {
    for (source, wrap, fold, scroll) in [
        (format!("{}\nz", "a".repeat(4000)), true, false, 0),
        ("a\nhidden z\na".into(), true, true, 0),
        (format!("{}z", "a".repeat(100)), false, false, 0),
        (format!("z{}", "a".repeat(100)), false, false, 10),
    ] {
        let (_app_dirs, mut app) = app();
        let (_, view) = app
            .state
            .open_text(TextBuffer::from_text(&source), None)
            .unwrap();
        app.set_dashboard_visibility(false);
        let mut fixture = app.configuration.fixture_snapshot();
        fixture.settings.editor.wrap = wrap;
        app.configuration.install_fixture(fixture);
        app.reconcile_editor_windows();
        if fold {
            app.ui.lsp_folds.push(UiFold {
                view,
                start_line: 0,
                end_line: 1,
                collapsed: true,
            });
        }
        app.state.views[view].scroll_column = scroll;
        app.begin_flash();
        press_keys(&mut app, &["z"]);
        assert!(app.flash.is_none());
        assert_eq!(app.state.views[view].cursor, ByteOffset(0));
        assert_eq!(app.ui.notification.as_deref(), Some("no match for z"));
    }
}

#[test]
fn flash_targets_follow_insertions_before_the_label_is_chosen() {
    let (_dirs, mut app) = app();
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text("abc abc abc"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    app.reconcile_editor_windows();
    app.begin_flash();
    press_keys(&mut app, &["a"]);
    let (mark, label) = app.flash.as_ref().unwrap().targets[0];
    let before = app.state.buffers[buffer]
        .decorations
        .range(mark)
        .unwrap()
        .start;
    let revision = app.state.buffers[buffer].text.revision();
    app.state
        .apply_transaction(
            &crate::editor::EditorTransaction::new(crate::editor::TransactionId(1)).with_operation(
                crate::editor::EditorOperation::ApplyEdits {
                    buffer,
                    edits: crate::editor::text::TextEditSet::new(
                        revision,
                        vec![crate::editor::text::TextEdit::new(
                            crate::editor::text::ByteRange::empty(ByteOffset(0)),
                            "new ",
                        )],
                    ),
                },
            ),
        )
        .unwrap();
    app.sync_flash_ui();
    assert_eq!(
        app.ui.flash.as_ref().unwrap().matches[0].start,
        ByteOffset(before.get() + 4)
    );
    press_keys(&mut app, &[&label.unwrap().to_string()]);
    assert_eq!(app.state.views[view].cursor, ByteOffset(before.get() + 4));
    assert!(app.flash.is_none());
}

#[test]
fn flash_cancels_cached_targets_after_a_reload() {
    let (_app_dirs, mut app) = app();
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text("abc abc abc"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    app.reconcile_editor_windows();
    app.begin_flash();
    press_keys(&mut app, &["a"]);
    let label = app
        .flash
        .as_ref()
        .unwrap()
        .targets
        .iter()
        .find_map(|(_, label)| *label)
        .unwrap();
    app.state.buffers[buffer].text = TextBuffer::from_text("é");
    app.state.views[view].cursor = ByteOffset(0);
    press_keys(&mut app, &[&label.to_string()]);
    assert!(app.flash.is_none());
    assert_eq!(app.state.views[view].cursor.get(), 0);
}

#[test]
fn persisted_navigation_clamps_multibyte_offsets() {
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("mark.txt");
    fs::write(&path, "éx").unwrap();
    app.navigate_persisted_location(
        crate::persistence::PersistedLocation {
            path,
            byte: 1,
            line: None,
            anchor: 2,
            scroll_line: 0,
            scroll_column: 0,
        },
        crate::app::documents::NavigationOrigin::Editor,
    );
    wait_vfs(&mut app);
    let view = &app.state.views[app.state.active_view().unwrap()];
    assert_eq!(view.cursor.get(), 0);
    assert_eq!(view.selection.unwrap().anchor.get(), 2);
    assert_eq!(view.selection.unwrap().head, view.cursor);
}

#[test]
fn cursor_only_commands_do_not_enter_the_change_list() {
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("changes.txt");
    app.state
        .open_text(TextBuffer::from_text("abc def"), Some(path))
        .unwrap();
    app.set_dashboard_visibility(false);
    press_keys(&mut app, &["l", "w", "h"]);
    assert!(app.persistence.changes().is_empty());
    press_keys(&mut app, &["x"]);
    assert_eq!(app.persistence.changes().len(), 1);
}

#[test]
fn count_errors_return_operator_pending_views_to_normal() {
    let (_app_dirs, mut app) = app();
    let (_, view) = app
        .state
        .open_text(TextBuffer::from_text("abc"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    press_keys(
        &mut app,
        &["1", "0", "0", "1", "d", "1", "0", "0", "0", "w"],
    );
    assert_eq!(
        app.state.views[view].mode,
        crate::editor::EditorMode::Normal
    );
}

#[test]
fn count_only_and_empty_pattern_substitutions_preserve_their_meaning() {
    let (_app_dirs, mut app) = app();
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text("cat cat\nkeep\n"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    app.run_substitute("%", "cat", "dog", "gn");
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "cat cat\nkeep\n"
    );
    app.run_substitute("%", "cat", "dog", "z");
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "cat cat\nkeep\n"
    );
    app.ui.search_query = Some("cat".into());
    app.run_substitute("%", "", "dog", "g");
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "dog dog\nkeep\n"
    );
    app.state.views[view].cursor = ByteOffset(8);
    app.run_global_delete("", "keep", false);
    assert_eq!(app.state.buffers[buffer].text.to_string(), "dog dog\n");
    assert!(app.state.views[view].cursor.get() < app.state.buffers[buffer].text.len_bytes());
}

#[test]
fn recorded_dot_and_insert_delete_and_yank_replay_the_expected_change() {
    let (_app_dirs, mut app) = app();
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("abcdef"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    press_keys(&mut app, &["x", "q", "a", ".", "q", "@", "a"]);
    assert_eq!(app.state.buffers[buffer].text.to_string(), "def");
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("abc"), None)
        .unwrap();
    press_keys(&mut app, &["i", "X", "delete", "escape", "."]);
    assert_eq!(app.state.buffers[buffer].text.to_string(), "Xbc");
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("abc"), None)
        .unwrap();
    press_keys(&mut app, &["x", "y", "y", "."]);
    assert_eq!(app.state.buffers[buffer].text.to_string(), "c");
}

#[test]
fn macro_replay_stops_before_an_edit_after_a_failed_search_effect() {
    let (_app_dirs, mut app) = app();
    let mut fixture = app.configuration.fixture_snapshot();
    fixture.settings.search.wrap = false;
    app.configuration.install_fixture(fixture);
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text("cat cat tail"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    app.ui.search_query = Some("cat".into());
    press_keys(&mut app, &["q", "a", "n", "x", "q"]);
    app.state.views[view].cursor = ByteOffset(7);
    let before = app.state.buffers[buffer].text.to_string();
    app.replay_macro('a', 1);
    assert_eq!(app.state.buffers[buffer].text.to_string(), before);
    assert!(app.ui.notification_error);
}

#[test]
fn macro_replay_waits_for_clipboard_put_before_deleting() {
    let (_app_dirs, mut app) = app();
    app.state
        .open_text(TextBuffer::from_text("recording"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    app.state.registers.set(
        '"',
        crate::editor::RegisterValue {
            text: "old".into(),
            shape: crate::editor::RegisterShape::Character,
        },
        true,
        false,
    );
    press_keys(&mut app, &["q", "a", "p", "h", "x", "q"]);
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("abc"), None)
        .unwrap();
    let mut fixture = app.configuration.fixture_snapshot();
    fixture.settings.editor.registers.clipboard = crate::config::ClipboardSync::Unnamedplus;
    app.configuration.install_fixture(fixture);
    let reply = app.clipboard.fixture_read();
    app.replay_macro('a', 1);
    assert_eq!(app.state.buffers[buffer].text.to_string(), "abc");
    assert_eq!(app.input.replay_depth(), 1);
    app.process_clipboard_paste();
    assert_eq!(app.state.buffers[buffer].text.to_string(), "abc");
    reply.send(Some("XY".into())).unwrap();
    app.process_clipboard_paste();
    assert_eq!(app.state.buffers[buffer].text.to_string(), "aYbc");
    assert_eq!(app.state.registers.get('"').unwrap().text, "X");
    assert_eq!(app.input.replay_depth(), 0);
    assert!(app.macro_replays.is_empty());
}

#[test]
fn macro_replay_stops_before_an_edit_after_a_failed_find() {
    let (_app_dirs, mut app) = app();
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text("az\nkeep"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    for key in "qafzxq".chars() {
        app.handle_configured_key(KeyEvent::character(key));
    }
    app.state.views[view].cursor = ByteOffset(3);
    let before = app.state.buffers[buffer].text.to_string();
    app.replay_macro('a', 1);
    assert_eq!(app.state.buffers[buffer].text.to_string(), before);
    assert!(app.ui.notification_error);
}

#[test]
fn star_and_hash_repeat_only_whole_identifiers() {
    let (_app_dirs, mut app) = app();
    let (_, view) = app
        .state
        .open_text(TextBuffer::from_text("foo foobar foo"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    app.search_word_under_cursor(true, 1);
    assert_eq!(app.state.views[view].cursor, ByteOffset(11));
    app.perform_search(true, 1);
    assert_eq!(app.state.views[view].cursor, ByteOffset(0));
    app.search_word_under_cursor(false, 1);
    assert_eq!(app.state.views[view].cursor, ByteOffset(11));
}

#[test]
fn empty_substitution_selection_positions_the_cursor_without_selecting_text() {
    let (_app_dirs, mut app) = app();
    let (_, view) = app
        .state
        .open_text(TextBuffer::from_text("abc"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    assert!(app.select_text(view, 0, 2));
    assert!(app.select_text(view, 3, 3));
    assert_eq!(app.state.views[view].cursor, ByteOffset(3));
    assert_eq!(
        app.state.views[view].mode,
        crate::editor::EditorMode::Normal
    );
    assert!(app.state.views[view].selection.is_none());
}

#[test]
fn word_search_keeps_combining_marks_and_search_selection_keeps_word_boundaries() {
    let (_app_dirs, mut app) = app();
    let (_, view) = app
        .state
        .open_text(TextBuffer::from_text("e\u{301} e e\u{301}"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    assert!(app.search_word_under_cursor(true, 1));
    assert_eq!(app.ui.search_query.as_deref(), Some("e\u{301}"));
    assert_eq!(app.state.views[view].cursor, ByteOffset(6));

    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text("foo foobar foo"), None)
        .unwrap();
    app.state.views[view].cursor = ByteOffset(0);
    app.search_word_under_cursor(true, 1);
    app.state.views[view].cursor = ByteOffset(5);
    assert!(app.select_next_search_match(1));
    let selection = app.state.views[view].selection.as_ref().unwrap();
    assert_eq!(selection.anchor, ByteOffset(11));
    assert_eq!(selection.head, ByteOffset(13));
    app.set_mode(crate::editor::EditorMode::Normal);
    app.state.views[view].cursor = ByteOffset(5);
    press_keys(&mut app, &["c", "g", "n", "X", "escape"]);
    assert_eq!(app.state.buffers[buffer].text.to_string(), "foo foobar X");
}

fn open_screen_motion_buffer(
    app: &mut App,
    source: &str,
    wrap: bool,
) -> (crate::editor::BufferId, crate::editor::ViewId) {
    app.window_session.observe_size((40, 12));
    let mut fixture = app.configuration.fixture_snapshot();
    fixture.settings.editor.wrap = wrap;
    fixture.settings.editor.line_numbers = crate::config::LineNumbers::Off;
    fixture.settings.ui.status_line.enabled = false;
    app.configuration.install_fixture(fixture);
    let ids = app
        .state
        .open_text(TextBuffer::from_text(source), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    app.reconcile_editor_windows();
    ids
}

fn screen_motion_words() -> String {
    (0..30)
        .map(|word| format!("w{word:03}"))
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn gj_and_gk_follow_wrapped_rows_at_the_screen_column() {
    let (_dirs, mut app) = app();
    let words = screen_motion_words();
    let source = format!("short one\n{words}\nshort three\ntiny");
    let (buffer, view) = open_screen_motion_buffer(&mut app, &source, true);
    let at = |app: &App, line: usize, column: usize| {
        let start = app.state.buffers[buffer]
            .text
            .line_to_byte(line - 1)
            .unwrap();
        assert_eq!(
            app.state.views[view].cursor,
            ByteOffset(start.get() + column - 1)
        );
    };

    for column in [1, 41, 81] {
        press_keys(&mut app, &["g", "j"]);
        at(&app, 2, column);
    }
    press_keys(&mut app, &["g", "g", "2", "g", "j"]);
    at(&app, 2, 41);

    press_keys(&mut app, &["g", "g", "w", "w", "w"]);
    at(&app, 2, 6);
    for column in [46, 86, 126] {
        press_keys(&mut app, &["g", "j"]);
        at(&app, 2, column);
    }
    press_keys(&mut app, &["g", "g", "j", "1", "0", "w"]);
    at(&app, 2, 51);
    press_keys(&mut app, &["g", "k"]);
    at(&app, 2, 11);

    press_keys(&mut app, &["g", "g", "j", "l", "l", "l"]);
    for column in [44, 84, 124] {
        press_keys(&mut app, &["g", "j"]);
        at(&app, 2, column);
    }
    press_keys(&mut app, &["g", "k"]);
    at(&app, 2, 84);
    press_keys(&mut app, &["g", "g", "$", "g", "j"]);
    at(&app, 2, 40);

    press_keys(&mut app, &["g", "g", "2", "g", "j", "y", "g", "k"]);
    let yank = app.state.registers.get('"').unwrap();
    assert_eq!(yank.shape, crate::editor::RegisterShape::Character);
    assert_eq!(yank.text, words[..40]);
    press_keys(&mut app, &["g", "g", "j", "d", "g", "j"]);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        format!("short one\n{}\nshort three\ntiny", &words[40..]),
    );
}

#[test]
fn default_j_and_k_use_screen_rows_only_without_a_count() {
    let (_dirs, mut app) = app();
    let (buffer, view) = open_screen_motion_buffer(
        &mut app,
        &format!("{}\nsecond\nthird", screen_motion_words()),
        true,
    );
    press_keys(&mut app, &["j", "down"]);
    assert_eq!(app.state.views[view].cursor, ByteOffset(80));
    press_keys(&mut app, &["k"]);
    assert_eq!(app.state.views[view].cursor, ByteOffset(40));
    press_keys(&mut app, &["up"]);
    assert_eq!(app.state.views[view].cursor, ByteOffset(0));
    press_keys(&mut app, &["1", "j"]);
    assert_eq!(
        app.state.views[view].cursor,
        app.state.buffers[buffer].text.line_to_byte(1).unwrap(),
    );
    press_keys(&mut app, &["g", "g", "2", "j"]);
    assert_eq!(
        app.state.views[view].cursor,
        app.state.buffers[buffer].text.line_to_byte(2).unwrap(),
    );
}

#[test]
fn dj_remains_linewise_when_the_line_wraps() {
    let (_dirs, mut app) = app();
    let source = format!("{}\nsecond\nthird", screen_motion_words());
    let (buffer, _) = open_screen_motion_buffer(&mut app, &source, true);
    press_keys(&mut app, &["d", "j"]);
    assert_eq!(app.state.buffers[buffer].text.to_string(), "third");
    let deleted = app.state.registers.get('"').unwrap();
    assert_eq!(deleted.shape, crate::editor::RegisterShape::Line);
}

#[test]
fn gj_and_gk_share_the_file_motion_column_when_wrap_is_off() {
    let (_dirs, mut app) = app();
    let source = format!("{}\nx\n123456789\n", screen_motion_words());
    let (buffer, view) = open_screen_motion_buffer(&mut app, &source, false);
    let text = &app.state.buffers[buffer].text;
    let first = ByteOffset(5);
    let short = text.line_to_byte(1).unwrap();
    let third = ByteOffset(text.line_to_byte(2).unwrap().get() + 5);

    press_keys(&mut app, &["5", "l", "j"]);
    assert_eq!(app.state.views[view].cursor, short);
    press_keys(&mut app, &["g", "j"]);
    assert_eq!(app.state.views[view].cursor, third);
    press_keys(&mut app, &["k"]);
    assert_eq!(app.state.views[view].cursor, short);
    press_keys(&mut app, &["g", "k"]);
    assert_eq!(app.state.views[view].cursor, first);
}

#[test]
fn screen_motions_extend_each_kind_of_visual_selection() {
    use crate::editor::SelectionKind;

    let (_dirs, mut app) = app();
    let source = format!("{}\nsecond\nthird", screen_motion_words());
    let (buffer, view) = open_screen_motion_buffer(&mut app, &source, true);
    let third = app.state.buffers[buffer].text.line_to_byte(2).unwrap();
    for (key, kind) in [
        ("v", SelectionKind::Character),
        ("V", SelectionKind::Line),
        ("ctrl-v", SelectionKind::Block),
    ] {
        press_keys(&mut app, &["g", "g", key, "j", "g", "down"]);
        let selection = app.state.views[view].selection.unwrap();
        assert_eq!(selection.kind, kind);
        assert_eq!(selection.anchor, ByteOffset(0));
        assert_eq!(selection.head, ByteOffset(80));

        press_keys(&mut app, &["g", "up", "k"]);
        assert_eq!(app.state.views[view].selection.unwrap().head, ByteOffset(0));
        press_keys(&mut app, &["2", "down"]);
        assert_eq!(app.state.views[view].selection.unwrap().head, third);
        press_keys(&mut app, &["escape"]);
    }
}

#[test]
fn a_closed_fold_with_a_long_header_is_one_screen_row() {
    let (_dirs, mut app) = app();
    let source = format!("before\n{}\nhidden\nafter", screen_motion_words());
    let (buffer, view) = open_screen_motion_buffer(&mut app, &source, true);
    let header = app.state.buffers[buffer].text.line_to_byte(1).unwrap();
    let after = app.state.buffers[buffer].text.line_to_byte(3).unwrap();
    app.ui.syntax_folds.push(UiFold {
        view,
        start_line: 1,
        end_line: 2,
        collapsed: true,
    });
    press_keys(&mut app, &["g", "j"]);
    assert_eq!(app.state.views[view].cursor, header);
    press_keys(&mut app, &["g", "j"]);
    assert_eq!(app.state.views[view].cursor, after);
    press_keys(&mut app, &["g", "k"]);
    assert_eq!(app.state.views[view].cursor, header);
}

#[test]
fn gj_counts_cells_after_gutter_tabs_wide_text_and_inlays() {
    let (_dirs, mut app) = app();
    let (buffer, view) = open_screen_motion_buffer(&mut app, "\t界abcde\nend", true);
    // 11 columns minus the line number, separator and padding leaves eight text cells.
    app.window_session.observe_size((11, 8));
    let mut fixture = app.configuration.fixture_snapshot();
    fixture.settings.editor.line_numbers = crate::config::LineNumbers::Absolute;
    fixture.settings.editor.git_signs.enabled = false;
    fixture.settings.editor.tab_width = 4;
    app.configuration.install_fixture(fixture);
    app.ui.lsp_inlay_hints.push(crate::ui::UiInlayHint {
        buffer,
        revision: app.state.buffers[buffer].text.revision(),
        position: ByteOffset("\t界".len()),
        label: "++".into(),
    });
    // The four-cell tab and wide glyph leave two cells, so the inlay plus 'a' wraps.
    // The glyph's cell (4) lines up with 'c' after the two-cell inlay.
    press_keys(&mut app, &["l", "g", "j"]);
    assert_eq!(app.state.views[view].cursor, ByteOffset("\t界ab".len()));
    press_keys(&mut app, &["g", "k"]);
    assert_eq!(app.state.views[view].cursor, ByteOffset(1));
}

#[test]
fn dot_and_macro_replay_resolve_screen_rows_at_the_current_width() {
    let (_dirs, mut app) = app();
    let words = screen_motion_words();
    let (buffer, view) = open_screen_motion_buffer(&mut app, &format!("{words}\n{words}"), true);
    press_keys(&mut app, &["2", "d", "g", "j"]);
    app.window_session.observe_size((30, 12));
    press_keys(&mut app, &["1", "j", "."]);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        format!("{}\n{}", &words[80..], &words[60..]),
    );

    press_keys(&mut app, &["g", "g", "q", "a", "g", "j", "q"]);
    app.window_session.observe_size((35, 12));
    press_keys(&mut app, &["1", "j", "0", "@", "a"]);
    let second = app.state.buffers[buffer].text.line_to_byte(1).unwrap();
    assert_eq!(app.state.views[view].cursor, ByteOffset(second.get() + 35));
}

#[test]
fn operator_arrow_motions_are_linewise_like_j_and_k() {
    for (motion, cursor) in [("down", 1), ("up", 5)] {
        let (_app_dirs, mut app) = app();
        let (buffer, view) = app
            .state
            .open_text(
                crate::editor::text::TextBuffer::from_text("abc\ndef\nghi\n"),
                None,
            )
            .unwrap();
        app.set_dashboard_visibility(false);
        app.state.views[view].cursor = crate::editor::text::ByteOffset(cursor);
        app.handle_configured_key(KeyEvent::character('d'));
        app.handle_configured_key(motion.parse().unwrap());
        assert_eq!(
            app.state.buffers[buffer].text.to_string(),
            "ghi\n",
            "{motion}"
        );
    }
}

#[test]
fn change_up_cancels_in_an_empty_buffer() {
    let (_app_dirs, mut app) = app();
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text(""), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    // Vim cancels `ck` in an empty buffer: no edit, and no Insert mode.
    press_keys(&mut app, &["c", "k"]);
    assert_eq!(
        app.state.views[view].mode,
        crate::editor::EditorMode::Normal
    );
    assert_eq!(app.state.buffers[buffer].text.to_string(), "");
}

#[test]
fn a_new_primary_startup_file_stays_selected_after_existing_files_load() {
    let (_app_dirs, mut app) = app();
    let primary = app.state.workspace_root.join("new.rs");
    let additional = app.state.workspace_root.join("existing.rs");
    fs::write(&additional, "existing").unwrap();
    let startup = StartupTarget::File {
        workspace_root: app.state.workspace_root.clone(),
        path: primary.clone(),
        additional_files: vec![additional],
    };
    app.documents = crate::app::documents::Documents::new(
        crate::files::VfsWorker::start(2),
        &startup,
        app.state.window_version(),
        app.workspace.root_revision(),
        2,
    );
    app.edit_path(primary.clone());
    let new_buffer = app.state.active_buffer_id().unwrap();
    app.queue_startup_reads();
    wait_vfs(&mut app);
    assert_eq!(app.state.buffers.len(), 2);
    assert_eq!(app.state.active_buffer_id(), Some(new_buffer));
    assert_eq!(app.state.buffers[new_buffer].path.as_ref(), Some(&primary));
}

#[test]
fn startup_reads_load_without_changing_focus_after_user_navigation() {
    let (_app_dirs, mut app) = app();
    let primary = app.state.workspace_root.join("primary.txt");
    let additional = app.state.workspace_root.join("additional.txt");
    fs::write(&primary, "primary").unwrap();
    fs::write(&additional, "additional").unwrap();
    app.documents.enqueue_startup_fixture(primary, true);
    app.documents.enqueue_startup_fixture(additional, false);
    app.queue_startup_reads();
    app.edit_path(app.state.workspace_root.join("chosen.txt"));
    let chosen = app.state.active_buffer_id();
    let focus = app.window_session.graph().focused();
    wait_vfs(&mut app);
    assert_eq!(app.state.buffers.len(), 3);
    assert_eq!(app.state.active_buffer_id(), chosen);
    assert_eq!(app.window_session.graph().focused(), focus);
    assert!(!app.documents.has_startup_work());
}
