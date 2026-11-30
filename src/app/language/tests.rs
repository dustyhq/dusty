//! Language behavior and application integration tests.

use crate::app::App;
use crate::app::AppEffect;
use crate::app::documents::tests::gate_document_worker;
use crate::app::persistence::RestoreContext;
use crate::app::startup::StartupTarget;
use crate::app::tests::*;
use crate::app::tools::LspRuntimeSource;
use crate::app::tools::lsp_runtime_source_allowed_on_host;
use crate::editor::input::KeyEvent;
use crate::editor::text::ByteOffset;
use crate::editor::text::ByteRange;
use crate::editor::text::PositionEncoding;
use crate::editor::text::TextBuffer;
use crate::editor::text::TextEdit;
use crate::editor::text::TextEditSet;
use crate::language::lsp::LspFeature;
use crate::language::lsp::LspFeatureResult;
use crate::language::lsp::LspMarkupContent;
use crate::language::lsp::LspMarkupKind;
use crate::language::lsp::LspProgressKind;
use crate::language::lsp::LspWorkspaceEdit;
use crate::language::lsp::file_uri;
use crate::persistence::PersistedWindowPlacement;
use crate::persistence::PersistedWindowRule;
use crate::tools::ToolKind;
use crate::tools::ToolStatus;
use crate::tools::is_nixos_host;
use crate::ui::DocumentationMarkupKind;
use crate::ui::DocumentationPopupKind;
use crate::ui::UiEvent;
use crate::ui::UiFold;
use crate::ui::render::COMPLETION_MAX_ROWS;
use crate::ui::render::overlays::LSP_PROGRESS_DONE_TIMEOUT_MS;
use crate::ui::render::overlays::SPINNER_FRAMES;
use crate::ui::render::overlays::SPINNER_INTERVAL_MS;
use crate::windows::DockEdge;
use crate::windows::WindowPlacement;
use crate::windows::WindowRect;
use crate::workspace::DiagnosticSeverity;
use crate::workspace::WorkspaceTrust;
#[cfg(unix)]
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::fs;
use std::thread;
use std::time::Duration;
use std::time::Instant;
#[cfg(unix)]
use tempfile::tempdir;

fn source_completion(
    label: &str,
    insertion: &str,
    rank: &str,
) -> crate::language::lsp::LspCompletionItem {
    crate::language::lsp::LspCompletionItem {
        label: label.into(),
        filter_text: None,
        sort_text: Some(rank.into()),
        detail: String::new(),
        insert_text: insertion.into(),
        text_edit: None,
        additional_edits: Vec::new(),
        kind: None,
        snippet: insertion.contains('$'),
        documentation: None,
        command: None,
        resolve_item: None,
        resolved: true,
    }
}

fn start_source_completions(app: &mut App) -> (crate::editor::BufferId, crate::editor::ViewId) {
    let path = app.state.workspace_root.join("sources.rs");
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text("pr"), Some(path.clone()))
        .unwrap();
    app.state.views[view].cursor = ByteOffset(2);
    app.state.views[view].mode = crate::editor::EditorMode::Insert;
    app.set_dashboard_visibility(false);
    app.language.begin_completion(Some(ByteOffset(0)), true);
    app.language.start_completions(
        crate::app::language::LspProjectionOwner {
            server: "words".into(),
            buffer,
            view,
            revision: app.state.buffers[buffer].text.revision(),
            text: app.state.buffers[buffer].text.source_version(),
            uri: file_uri(&path),
            language: "rust".into(),
        },
        7,
    );
    app.language
        .register_completion_source("words", PositionEncoding::Utf16, true);
    app.language
        .register_completion_source("snippets", PositionEncoding::Utf8, true);
    app.language.publish_completions(
        "words",
        vec![
            source_completion("printf", "printf", "2"),
            source_completion("unrelated", "unrelated", "0"),
        ],
        false,
        7,
    );
    app.language.publish_completions(
        "snippets",
        vec![source_completion("print", "print(${1:arg})$0", "1")],
        false,
        7,
    );
    app.narrow_lsp_completion();
    (buffer, view)
}

#[test]
fn passive_completion_leaves_enter_and_tab_to_the_editor() {
    for (key, expected) in [("enter", "pr\n"), ("tab", "pr\t")] {
        let (_dirs, mut app) = app();
        let (buffer, _) = start_source_completions(&mut app);
        assert!(app.ui.language_completion.is_some());
        app.handle_configured_key(key.parse().unwrap());
        assert_eq!(app.state.buffers[buffer].text.to_string(), expected);
        assert!(app.ui.language_completion.is_none());
    }

    let (_dirs, mut app) = app();
    let (buffer, _) = start_source_completions(&mut app);
    app.handle_configured_key("down".parse().unwrap());
    app.handle_configured_key("enter".parse().unwrap());
    assert_eq!(app.state.buffers[buffer].text.to_string(), "printf");
}

fn use_completion_test_clock(app: &mut App) -> std::sync::Arc<crate::clock::ManualClock> {
    let clock = std::sync::Arc::new(crate::clock::ManualClock::new(
        std::time::UNIX_EPOCH,
        Instant::now(),
    ));
    app.clock = clock.clone();
    clock
}

#[test]
fn completion_sources_merge_sort_filter_and_share_menu_and_inline_selection() {
    let (_dirs, mut app) = app();
    start_source_completions(&mut app);
    let menu = app.ui.language_completion.as_ref().unwrap();
    assert_eq!(
        menu.items
            .iter()
            .map(|item| item.label.as_str())
            .collect::<Vec<_>>(),
        ["print", "printf"]
    );
    assert_eq!(
        app.language.inline_completion(&app.state).as_deref(),
        Some("int(arg)")
    );
    app.move_lsp_completion(1);
    assert_eq!(
        app.language.inline_completion(&app.state).as_deref(),
        Some("intf")
    );
    assert_eq!(app.language.completion_server(1), Some("words"));
    // A streaming source replaces its own batch rather than appending duplicates.
    app.language.publish_completions(
        "words",
        vec![source_completion("printf", "printf", "2")],
        false,
        7,
    );
    app.narrow_lsp_completion();
    assert_eq!(app.language.completion_items().len(), 2);
    app.cancel_lsp_completion();
    app.language.publish_completions(
        "words",
        vec![source_completion("printf", "printf", "2")],
        false,
        7,
    );
    assert!(app.language.completion_items().is_empty());
    assert!(app.language.inline_completion(&app.state).is_none());
}

#[test]
fn inline_and_menu_accept_the_same_snippet_without_a_running_language_server() {
    for inline in [false, true] {
        let (_dirs, mut app) = app();
        let (buffer, view) = start_source_completions(&mut app);
        if inline {
            app.ui.language_completion = None;
            app.invoke_mapped_command("completion.inline.accept");
        } else {
            app.invoke_mapped_command("completion.accept");
        }
        assert_eq!(app.state.buffers[buffer].text.to_string(), "print(arg)");
        assert_eq!(app.input.snippet_buffer(), Some(buffer));
        let selection = app.state.views[view].selection.unwrap();
        assert_eq!(selection.anchor, ByteOffset(6));
        assert_eq!(selection.head, ByteOffset(9));
        assert!(app.language.inline_completion(&app.state).is_none());
    }
}

#[test]
fn inline_completion_rejects_a_changed_document() {
    let (_dirs, mut app) = app();
    let (buffer, _) = start_source_completions(&mut app);
    app.replace_with_recovered(buffer, "different".into())
        .unwrap();
    assert!(app.language.inline_completion(&app.state).is_none());
    app.process_effect(AppEffect::LspCompletionInlineAccept);
    assert_eq!(app.state.buffers[buffer].text.to_string(), "different");
}

#[test]
fn incoming_notification_runs_its_method_command_before_native_handling() {
    use crate::editor::{
        ArgumentSchema, ArgumentType, CommandOutcome, CommandRegistry, CommandSpec,
    };
    use crate::language::lsp::{LspEvent, OwnedLspEvent};
    let (_dirs, mut app) = app();
    let path = app.state.workspace_root.join("notification.rs");
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text(""), Some(path))
        .unwrap();
    let endpoint = fixture_owned_lsp(&mut app, "server", buffer);
    let notification = || OwnedLspEvent {
        event: LspEvent::Log {
            server: "server".into(),
            method: Some("window/showMessage".into()),
            message: "hello".into(),
        },
        context: endpoint.context(),
        reply: None,
    };
    app.route_lsp_event(notification());
    assert!(
        app.language
            .logs()
            .iter()
            .any(|line| line.contains("hello"))
    );
    let before = app.language.logs().len();
    let seen = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let called = seen.clone();
    let mut registry = CommandRegistry::default();
    let mut spec =
        CommandSpec::builtin("lsp.incoming.window.showmessage", "Filter notification").unwrap();
    spec.arguments = ArgumentSchema::default()
        .field("event", ArgumentType::Integer, true)
        .field("method", ArgumentType::String, true)
        .field("server", ArgumentType::String, true);
    registry
        .register(spec, move |_, invocation| {
            assert_eq!(
                invocation.arguments["method"].as_str().unwrap(),
                "window/showMessage"
            );
            assert_eq!(invocation.arguments["server"].as_str().unwrap(), "server");
            called.store(true, std::sync::atomic::Ordering::Relaxed);
            Ok(CommandOutcome::empty())
        })
        .unwrap();
    app.commands = registry;
    app.route_lsp_event(notification());
    assert!(seen.load(std::sync::atomic::Ordering::Relaxed));
    assert_eq!(app.language.logs().len(), before);
    assert!(app.language.incoming.is_empty());
}

#[test]
fn first_completion_documentation_survives_background_notifications_and_retrigger() {
    use crate::language::lsp::{LspCapabilities, LspEvent, OwnedLspEvent};
    let (_dirs, mut app) = app();
    let path = app.state.workspace_root.join("completion.rs");
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text(""), Some(path))
        .unwrap();
    app.set_dashboard_visibility(false);
    let endpoint = fixture_owned_lsp(&mut app, "server", buffer);
    app.language.running(
        "server",
        LspCapabilities {
            completion: true,
            completion_resolve: true,
            ..Default::default()
        },
    );
    app.language.select("server");
    let document = app.active_lsp_document().unwrap().1;
    app.request_lsp(LspFeature::Completion);
    let mut item = source_completion("method", "method()", "0");
    item.resolved = false;
    item.resolve_item = Some(serde_json::json!({"label": "method"}));
    endpoint.publish_result(
        app.language.request_id(),
        "textDocument/completion",
        &document,
        LspFeatureResult::Completion {
            items: vec![item.clone()],
            incomplete: false,
        },
    );
    app.process_lsp_events();
    let resolve_id = app.language.request_id();
    assert!(!app.language.completion_resolve_accepts(resolve_id));
    item.resolved = true;
    item.documentation = Some(LspMarkupContent {
        kind: LspMarkupKind::Markdown,
        value: "Documentation for the first method".into(),
    });
    endpoint.publish_result(
        resolve_id,
        "completionItem/resolve",
        &document,
        LspFeatureResult::CompletionResolved(Box::new(item.clone())),
    );
    app.process_lsp_events();
    assert!(app.ui.documentation_popup.is_some());
    app.route_lsp_event(OwnedLspEvent {
        event: LspEvent::Log {
            server: "server".into(),
            method: Some("window/logMessage".into()),
            message: "background notification".into(),
        },
        context: endpoint.context(),
        reply: None,
    });
    let popup = app
        .ui
        .documentation_popup
        .as_ref()
        .expect("background LSP commands must not dismiss completion docs");
    assert_eq!(popup.kind, DocumentationPopupKind::Completion);
    assert!(
        popup.sections[0]
            .lines
            .join(" ")
            .contains("Documentation for the first method")
    );
    assert_eq!(app.ui.language_completion.as_ref().unwrap().selected, 0);
    assert_eq!(app.state.buffers[buffer].text.to_string(), "");

    app.handle_key_in_context("completion", "ctrl-space".parse::<KeyEvent>().unwrap());
    let retrigger_id = app.language.request_id();
    assert!(
        retrigger_id > resolve_id,
        "Ctrl-Space must request completion from the open menu"
    );
    endpoint.publish_result(
        retrigger_id,
        "textDocument/completion",
        &document,
        LspFeatureResult::Completion {
            items: vec![item],
            incomplete: false,
        },
    );
    app.process_lsp_events();
    assert!(
        app.ui.documentation_popup.is_some(),
        "retriggered completion must show its first item's docs"
    );
    assert_eq!(app.ui.language_completion.as_ref().unwrap().selected, 0);
    assert_eq!(app.state.buffers[buffer].text.to_string(), "");
}

#[test]
fn auto_import_completion_keeps_snippet_tabstops_after_shifted_insertion() {
    use crate::language::lsp::LspCompletionItem;
    use crate::language::lsp::LspPosition;
    use crate::language::lsp::LspRange;
    use crate::language::lsp::LspTextEdit;
    for (snippet, expected, first, second) in [
        ("foo(${1:arg})$0", "use thing;\n\nfoo(arg)", "arg", None),
        (
            "${TM_SELECTED_TEXT:foo(${1:arg})}$0",
            "use thing;\n\nfoo(arg)",
            "arg",
            None,
        ),
        (
            "${TM_FILENAME:untitled} $TM_FILENAME ${1:a}\r\n${2:b}cd ${1/(.*)/${1:/upcase}/}$0",
            "use thing;\n\nsnippet.rs snippet.rs a\nbcd A",
            "a",
            Some("b"),
        ),
    ] {
        let (_app_dirs, mut app) = app();
        let path = app.state.workspace_root.join("snippet.rs");
        let (buffer, view) = app
            .state
            .open_text(TextBuffer::from_text("\nfoo"), Some(path))
            .unwrap();
        app.state.views[view].cursor = ByteOffset(4);
        app.state.views[view].mode = crate::editor::EditorMode::Insert;
        app.set_dashboard_visibility(false);
        let document = app.active_lsp_document().unwrap().1;
        app.language.fixture_completion_source(Some((
            1,
            crate::app::language::LspProjectionOwner {
                server: "fixture".into(),
                buffer,
                view,
                revision: app.state.buffers[buffer].text.revision(),
                text: app.state.buffers[buffer].text.source_version(),
                uri: document.uri(),
                language: document.language_id,
            },
        )));
        app.language
            .fixture_completion_items(vec![LspCompletionItem {
                label: "foo".into(),
                command: None,
                filter_text: None,
                sort_text: None,
                detail: String::new(),
                insert_text: String::new(),
                text_edit: Some(LspTextEdit {
                    range: LspRange {
                        start: LspPosition {
                            line: 1,
                            character: 0,
                        },
                        end: LspPosition {
                            line: 1,
                            character: 3,
                        },
                    },
                    new_text: snippet.into(),
                }),
                additional_edits: vec![LspTextEdit {
                    range: LspRange {
                        start: LspPosition {
                            line: 0,
                            character: 0,
                        },
                        end: LspPosition {
                            line: 0,
                            character: 0,
                        },
                    },
                    new_text: "use thing;\n".into(),
                }],
                kind: None,
                snippet: true,
                documentation: None,
                resolve_item: None,
                resolved: true,
            }]);
        app.ui.language_completion = Some(crate::ui::LanguageCompletionState {
            typed: 0,
            items: vec![crate::ui::CompletionItem {
                icon: None,
                color: None,
                label: "foo".into(),
                detail: String::new(),
            }],
            selected: 0,
            scroll: 0,
        });
        app.accept_lsp_completion();
        let text = app.state.buffers[buffer].text.to_string();
        assert_eq!(text, expected);
        assert_eq!(app.input.snippet_buffer(), Some(buffer));
        assert_eq!(
            app.state.views[view].selection.unwrap().anchor.get(),
            text.find(first).unwrap()
        );
        app.navigate_snippet(1);
        if let Some(second) = second {
            let selection = app.state.views[view].selection.unwrap();
            assert_eq!(&text[selection.anchor.get()..selection.head.get()], second);
            app.invoke_insert_text("X".into());
            assert_eq!(
                app.state.buffers[buffer].text.to_string(),
                expected.replace("bcd", "Xcd")
            );
            app.navigate_snippet(-1);
            app.invoke_insert_text("z".into());
            assert_eq!(
                app.state.buffers[buffer].text.to_string(),
                expected
                    .replace("bcd", "Xcd")
                    .replace(" a\n", " z\n")
                    .replace(" A", " Z"),
                "the transformed copy follows the first tabstop"
            );
        } else {
            assert!(app.state.views[view].selection.is_none());
        }
    }
}

#[test]
fn lsp_documentation_popup_preserves_multiline_kind_and_cancels_without_notification() {
    let (_app_dirs, mut app) = app();
    app.notify_message("keep unrelated notification".into(), false);
    app.present_lsp_result(
        "rust-analyzer",
        1,
        "textDocument/hover",
        "file:///tmp/test.rs",
        crate::language::lsp::LspFeatureResult::Hover(crate::language::lsp::LspHover {
            sections: vec![crate::language::lsp::LspMarkupContent {
                kind: crate::language::lsp::LspMarkupKind::Markdown,
                value: "first\nsecond 界".into(),
            }],
            range: None,
        }),
    );
    let popup = app.ui.documentation_popup.as_ref().expect("hover popup");
    assert_eq!(popup.kind, DocumentationPopupKind::Hover);
    assert_eq!(popup.sections[0].lines, ["first", "second 界"]);
    assert_eq!(popup.sections[0].markup, DocumentationMarkupKind::Markdown);
    assert_eq!(popup.provider, "rust-analyzer");
    assert!(popup.title.contains("rust-analyzer"));
    assert_eq!(
        app.ui.notification.as_deref(),
        Some("keep unrelated notification")
    );

    app.present_lsp_result(
        "rust-analyzer",
        2,
        "textDocument/signatureHelp",
        "file:///tmp/test.rs",
        crate::language::lsp::LspFeatureResult::Signature(vec![
            crate::language::lsp::LspMarkupContent {
                kind: crate::language::lsp::LspMarkupKind::PlainText,
                value: "fn demo(\n  value: usize\n)".into(),
            },
        ]),
    );
    let popup = app
        .ui
        .documentation_popup
        .as_ref()
        .expect("signature popup");
    assert_eq!(popup.kind, DocumentationPopupKind::Signature);
    assert_eq!(popup.line_count(), 3);

    app.present_documentation_popup(
        DocumentationPopupKind::Hover,
        "bounded".into(),
        "provider".into(),
        Some(ByteRange::new(ByteOffset(0), ByteOffset(1)).unwrap()),
        vec![
            crate::language::lsp::LspMarkupContent {
                kind: crate::language::lsp::LspMarkupKind::PlainText,
                value: "first\nsecond".into(),
            },
            crate::language::lsp::LspMarkupContent {
                kind: crate::language::lsp::LspMarkupKind::Markdown,
                value: "third".into(),
            },
        ],
    );
    let bounded = app.ui.documentation_popup.as_ref().unwrap();
    assert_eq!(bounded.sections.len(), 2);
    assert_eq!(bounded.line_count(), 3);
    assert_eq!(bounded.source_range.unwrap().end, ByteOffset(1));
    app.handle_key_in_context("dashboard", KeyEvent::character('q'));
    assert!(app.ui.documentation_popup.is_none());
    assert_eq!(
        app.ui.notification.as_deref(),
        Some("keep unrelated notification")
    );
    assert!(!app.ui.notification_error);
}

#[test]
fn interactive_lsp_results_follow_the_request_cursor() {
    use crate::language::lsp::LspHover;
    for moved in [false, true] {
        let (_app_dirs, mut app) = app();
        let path = app.state.workspace_root.join("hover.rs");
        let (buffer, view) = app
            .state
            .open_text(TextBuffer::from_text("first\nsecond"), Some(path))
            .unwrap();
        app.set_dashboard_visibility(false);
        let transport = crate::app::language::tests::fixture_owned_lsp(&mut app, "server", buffer);
        app.language.select("server");
        let document = app.active_lsp_document().unwrap().1;
        app.request_lsp(LspFeature::Hover);
        if moved {
            app.state.views[view].cursor = ByteOffset(6);
        }
        transport.publish_result(
            app.language.request_id(),
            "textDocument/hover",
            &document,
            LspFeatureResult::Hover(LspHover {
                range: None,
                sections: vec![LspMarkupContent {
                    kind: LspMarkupKind::PlainText,
                    value: "first symbol".into(),
                }],
            }),
        );
        app.process_lsp_events();
        assert_eq!(app.ui.documentation_popup.is_some(), !moved);
    }
}

#[test]
fn an_unavailable_secondary_server_does_not_discard_the_primary_reply() {
    use crate::language::lsp::*;
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("hover.rs");
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("symbol"), Some(path))
        .unwrap();
    app.set_dashboard_visibility(false);
    let first = crate::app::language::tests::fixture_owned_lsp(&mut app, "first", buffer);
    let second = crate::app::language::tests::fixture_owned_lsp(&mut app, "second", buffer);
    drop(second);
    app.language.select("first");
    let document = app.active_lsp_document().unwrap().1;
    app.request_lsp(LspFeature::Hover);
    first.publish_result(
        app.language.request_id(),
        "textDocument/hover",
        &document,
        LspFeatureResult::Hover(LspHover {
            range: None,
            sections: vec![LspMarkupContent {
                kind: LspMarkupKind::PlainText,
                value: "available".into(),
            }],
        }),
    );
    app.process_lsp_events();
    assert!(app.ui.documentation_popup.is_some());
    assert!(!app.language.request_pending(app.language.request_id()));
    assert!(!app.ui.notification_error);
}

#[test]
fn capturing_formatter_positions_does_not_copy_unrelated_buffers() {
    let (_app_dirs, mut app) = app();
    app.state
        .open_text(TextBuffer::from_text(&"other\n".repeat(1000)), None)
        .unwrap();
    let before = TextBuffer::test_materializations();
    let positions = app.view_positions(|_| true);
    assert_eq!(TextBuffer::test_materializations(), before);
    app.restore_view_positions(positions);
    assert_eq!(TextBuffer::test_materializations(), before);
}

#[test]
fn inlay_hint_results_are_revision_owned_and_projected_at_exact_unicode_offsets() {
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("hints.rs");
    let (buffer, _) = app
        .state
        .open_text(
            crate::editor::text::TextBuffer::from_text("let 界 = build();"),
            Some(path.clone()),
        )
        .unwrap();
    {
        let mut fixture = app.configuration.fixture_snapshot();
        fixture.settings.lsp.inlay_hint_level = crate::config::InlayHintLevel::Max;
        app.configuration.install_fixture(fixture);
    }
    app.present_lsp_result(
        "rust-analyzer",
        6,
        "textDocument/inlayHint",
        &crate::language::lsp::file_uri(&path),
        crate::language::lsp::LspFeatureResult::InlayHints(Vec::new()),
    );
    assert_eq!(app.language.inlay_retries(), 1);
    assert!(app.language.inlay_pending());
    app.present_lsp_result(
        "rust-analyzer",
        7,
        "textDocument/inlayHint",
        &crate::language::lsp::file_uri(&path),
        crate::language::lsp::LspFeatureResult::InlayHints(vec![
            crate::language::lsp::LspInlayHint {
                position: crate::language::lsp::LspPosition {
                    line: 0,
                    character: 5,
                },
                label: " -> {unknown}".into(),
            },
        ]),
    );
    assert_eq!(app.language.inlay_retries(), 2);
    assert!(app.language.inlay_pending());
    assert_eq!(app.ui.lsp_inlay_hints[0].label, " -> {unknown}");
    app.present_lsp_result(
        "rust-analyzer",
        8,
        "textDocument/inlayHint",
        &crate::language::lsp::file_uri(&path),
        crate::language::lsp::LspFeatureResult::InlayHints(vec![
            crate::language::lsp::LspInlayHint {
                position: crate::language::lsp::LspPosition {
                    line: 0,
                    character: 5,
                },
                label: ": Value".into(),
            },
        ]),
    );
    assert_eq!(app.ui.lsp_inlay_hints.len(), 1);
    let hint = &app.ui.lsp_inlay_hints[0];
    assert_eq!(hint.buffer, buffer);
    assert_eq!(hint.revision, app.state.buffers[buffer].text.revision());
    assert_eq!(hint.position, ByteOffset("let 界".len()));
    assert_eq!(hint.label, ": Value");
    assert_eq!(app.language.inlay_retries(), 0);
    assert!(!app.language.inlay_pending());

    // A server answers with nothing while it loads, at either hint level.
    {
        let mut fixture = app.configuration.fixture_snapshot();
        fixture.settings.lsp.inlay_hint_level = crate::config::InlayHintLevel::Standard;
        app.configuration.install_fixture(fixture);
    }
    for retry in 1..=5 {
        assert!(app.schedule_lsp_inlay_warmup_retry());
        assert_eq!(app.language.inlay_retries(), retry);
    }
    assert!(!app.schedule_lsp_inlay_warmup_retry());
}

#[test]
fn each_buffer_keeps_its_inlay_hints_and_they_follow_typing() {
    use crate::language::lsp::*;
    let (_app_dirs, mut app) = app();
    let first_path = app.state.workspace_root.join("first.rs");
    let second_path = app.state.workspace_root.join("second.rs");
    let (first, _) = app
        .state
        .open_text(
            TextBuffer::from_text("let a = f();"),
            Some(first_path.clone()),
        )
        .unwrap();
    app.set_dashboard_visibility(false);
    let hint = || {
        LspFeatureResult::InlayHints(vec![LspInlayHint {
            position: LspPosition {
                line: 0,
                character: 5,
            },
            label: ": Value".into(),
        }])
    };
    app.present_lsp_result(
        "rust-analyzer",
        1,
        "textDocument/inlayHint",
        &file_uri(&first_path),
        hint(),
    );
    let (second, _) = app
        .state
        .open_text(
            TextBuffer::from_text("let b = g();"),
            Some(second_path.clone()),
        )
        .unwrap();
    app.present_lsp_result(
        "rust-analyzer",
        2,
        "textDocument/inlayHint",
        &file_uri(&second_path),
        hint(),
    );
    let hinted = |app: &App| {
        app.ui
            .lsp_inlay_hints
            .iter()
            .map(|hint| hint.buffer)
            .collect::<Vec<_>>()
    };
    assert_eq!(hinted(&app), [first, second]);

    // Typing before a hint moves it instead of hiding it until the server answers again.
    let _transport = crate::app::language::tests::fixture_owned_lsp(&mut app, "server", second);
    app.language.running(
        "server",
        LspCapabilities {
            inlay_hints: true,
            ..Default::default()
        },
    );
    app.language.select("server");
    app.refresh_lsp_projection_owner();
    for key in ["I", "x", "escape"] {
        app.handle_event(UiEvent::Key {
            key: key.parse().unwrap(),
            kind: crate::ui::KeyInputKind::Press,
        });
    }
    app.refresh_lsp_projection_owner();
    app.project_language_marks();
    assert_eq!(app.state.buffers[second].text.to_string(), "xlet b = g();");
    let moved = app
        .ui
        .lsp_inlay_hints
        .iter()
        .find(|hint| hint.buffer == second)
        .expect("the edited buffer keeps its hint");
    assert_eq!(moved.revision, app.state.buffers[second].text.revision());
    assert_eq!(moved.position, ByteOffset("xlet b".len()));
    assert!(hinted(&app).contains(&first));
}

#[test]
fn a_file_keeps_its_inlay_hints_while_a_panel_without_a_language_is_focused() {
    use crate::language::lsp::*;
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("main.rs");
    let (file, _) = app
        .state
        .open_text(TextBuffer::from_text("let a = f();"), Some(path.clone()))
        .unwrap();
    app.set_dashboard_visibility(false);
    app.present_lsp_result(
        "rust-analyzer",
        1,
        "textDocument/inlayHint",
        &file_uri(&path),
        LspFeatureResult::InlayHints(vec![LspInlayHint {
            position: LspPosition {
                line: 0,
                character: 5,
            },
            label: ": Value".into(),
        }]),
    );
    // Like the agent panel or a terminal: a buffer with no file and no language server.
    app.state
        .open_text(TextBuffer::from_text("hello"), None)
        .unwrap();
    app.sync_lsp_document();
    assert!(
        app.ui
            .lsp_inlay_hints
            .iter()
            .any(|hint| hint.buffer == file),
        "main.rs still shows its hint"
    );
}

#[test]
fn stale_owned_inlay_replies_cannot_replace_the_projection() {
    use crate::language::lsp::*;
    for stale in [false, true] {
        let (_app_dirs, mut app) = app();
        let path = app.state.workspace_root.join("owned-hints.rs");
        let (buffer, _) = app
            .state
            .open_text(TextBuffer::from_text("let 界 = build();"), Some(path))
            .unwrap();
        app.set_dashboard_visibility(false);
        let transport = crate::app::language::tests::fixture_owned_lsp(&mut app, "server", buffer);
        app.language.running(
            "server",
            LspCapabilities {
                inlay_hints: true,
                ..Default::default()
            },
        );
        app.language.select("server");
        let document = app.active_lsp_document().unwrap().1;
        app.request_lsp_inlay_hints();
        assert!(matches!(
            transport.requested_feature(),
            Some(LspFeature::InlayHints { .. })
        ));
        if stale {
            app.state.buffers[buffer]
                .text
                .restore_text("let 界 = changed();")
                .unwrap();
        }
        transport.publish_result(
            u64::MAX - 1,
            "textDocument/inlayHint",
            &document,
            LspFeatureResult::InlayHints(vec![LspInlayHint {
                position: LspPosition {
                    line: 0,
                    character: 5,
                },
                label: ": Value".into(),
            }]),
        );
        app.process_lsp_events();
        assert_eq!(app.ui.lsp_inlay_hints.len(), usize::from(!stale));
        if !stale {
            assert_eq!(
                app.ui.lsp_inlay_hints[0].position,
                ByteOffset("let 界".len())
            );
        }
    }
}

#[test]
fn content_modified_before_any_loading_is_asked_again_a_few_times() {
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("retry.rs");
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("symbol"), Some(path))
        .unwrap();
    app.set_dashboard_visibility(false);
    let transport =
        crate::app::language::tests::fixture_owned_lsp(&mut app, "rust-analyzer", buffer);
    app.language.select("rust-analyzer");
    app.request_lsp(crate::language::lsp::LspFeature::Hover);
    assert_eq!(
        transport.requested_feature(),
        Some(crate::language::lsp::LspFeature::Hover)
    );
    let failure = |app: &mut App| {
        app.handle_lsp_request_failure(
            "rust-analyzer".into(),
            app.language.request_id(),
            "textDocument/hover".into(),
            r#"{"code":-32801,"message":"content modified"}"#.into(),
        );
    };
    for _ in 0..10 {
        failure(&mut app);
        assert!(!app.ui.notification_error);
        assert!(app.lsp_waiting.is_some());
        assert!(app.lsp_retry_at.is_some());
        let request_id = app.language.request_id();
        app.lsp_retry_at = Some(Instant::now());
        app.process_lsp_retry();
        assert!(app.lsp_retry_at.is_none());
        assert!(app.language.request_id() > request_id);
        assert_eq!(
            transport.requested_feature(),
            Some(crate::language::lsp::LspFeature::Hover)
        );
    }
    failure(&mut app);
    assert!(app.ui.notification_error, "the eleventh answer is shown");
    assert_eq!(transport.requested_feature(), None);
}

#[test]
fn stale_content_modified_failures_do_not_retry_the_latest_user_feature() {
    let (_app_dirs, mut app) = app();
    app.lsp_asked = Some(crate::language::lsp::LspFeature::Definition);
    app.lsp_asked_request_id = Some(7);
    app.ui.lsp_loading = Some("definition loading".into());
    for (request_id, method) in [
        (6, "textDocument/hover"),
        (7, "textDocument/semanticTokens/full"),
        (6, "textDocument/definition"),
    ] {
        app.handle_lsp_request_failure(
            "server".into(),
            request_id,
            method.into(),
            "-32801 content modified".into(),
        );
        assert!(app.lsp_waiting.is_none());
        assert!(app.lsp_retry_at.is_none());
        assert_eq!(app.ui.lsp_loading.as_deref(), Some("definition loading"));
    }
}

#[test]
fn background_inlay_failures_never_replace_the_user_notification() {
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("inlay-failure.rs");
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text("fn value() {}"), Some(path))
        .unwrap();
    let owner = crate::app::language::LspProjectionOwner {
        server: "rust-analyzer".into(),
        buffer,
        view,
        revision: app.state.buffers[buffer].text.revision(),
        text: app.state.buffers[buffer].text.source_version(),
        uri: "file:///inlay-failure.rs".into(),
        language: "rust".into(),
    };
    {
        let mut fixture = app.configuration.fixture_snapshot();
        fixture.settings.lsp.inlay_hint_level = crate::config::InlayHintLevel::Max;
        app.configuration.install_fixture(fixture);
    }
    app.notify_message("stable notification".into(), false);
    app.ui.lsp_loading = Some("completion loading".into());
    app.language.fixture_inlay_source(Some((42, owner.clone())));

    app.handle_lsp_request_failure(
        "rust-analyzer".into(),
        41,
        "textDocument/inlayHint".into(),
        r#"{"code":-32801,"message":"content modified"}"#.into(),
    );
    assert_eq!(app.ui.lsp_loading.as_deref(), Some("completion loading"));
    assert_eq!(app.language.inlay_source(), Some((42, owner)));
    assert_eq!(app.language.inlay_retries(), 0);
    assert_eq!(app.ui.notification.as_deref(), Some("stable notification"));
    assert!(!app.ui.notification_error);

    app.handle_lsp_request_failure(
        "rust-analyzer".into(),
        42,
        "textDocument/inlayHint".into(),
        r#"{"code":-32801,"message":"content modified"}"#.into(),
    );
    assert!(app.language.inlay_source().is_none());
    assert_eq!(app.ui.lsp_loading.as_deref(), Some("completion loading"));
    assert_eq!(app.language.inlay_retries(), 1);
    assert!(app.language.inlay_pending());
    assert_eq!(app.ui.notification.as_deref(), Some("stable notification"));
    assert!(!app.ui.notification_error);
    assert!(app.language.logs().back().is_some_and(|line| {
        line.contains("inlay hint refresh failed") && line.contains("content modified")
    }));
}

#[test]
fn documentation_resize_clamps_scroll_to_the_new_layout() {
    let (_app_dirs, mut app) = app();
    app.handle_event(UiEvent::Resize(120, 40));
    app.present_documentation_popup(
        DocumentationPopupKind::Hover,
        "hover".into(),
        "server".into(),
        None,
        vec![crate::language::lsp::LspMarkupContent {
            kind: crate::language::lsp::LspMarkupKind::PlainText,
            value: (0..8)
                .map(|_| "a ".repeat(30))
                .collect::<Vec<_>>()
                .join("\n"),
        }],
    );
    app.handle_event(UiEvent::Resize(24, 24));
    app.render_editor_frame();
    app.process_effect(AppEffect::LspDocumentationScroll(1));
    app.process_effect(AppEffect::LspDocumentationScroll(1));
    assert!(app.ui.documentation_popup.as_ref().unwrap().scroll > 0);
    app.handle_event(UiEvent::Resize(120, 40));
    app.render_editor_frame();
    let popup = app.ui.documentation_popup.as_ref().unwrap();
    let total = crate::ui::render::documentation::documentation_display_rows(
        popup,
        app.configuration.settings(),
        120,
    );
    let maximum = total.saturating_sub(app.window_session.content().documentation_rows.max(1));
    assert_eq!(maximum, 0);
    assert_eq!(popup.scroll, 0);
}

#[test]
fn retiring_a_completion_server_refreshes_the_menu_without_a_text_edit() {
    use crate::language::lsp::LspCompletionItem;
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("completion.rs");
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text(""), Some(path.clone()))
        .unwrap();
    app.set_dashboard_visibility(false);
    app.language
        .fixture_projection(Some(crate::app::language::LspProjectionOwner {
            server: "primary".into(),
            buffer,
            view,
            revision: app.state.buffers[buffer].text.revision(),
            text: app.state.buffers[buffer].text.source_version(),
            uri: crate::language::lsp::file_uri(&path),
            language: "rust".into(),
        }));
    for (server, label) in [("secondary", "a-stale"), ("primary", "z-kept")] {
        app.language.install_completions(
            server,
            vec![LspCompletionItem {
                label: label.into(),
                command: None,
                filter_text: None,
                sort_text: None,
                detail: String::new(),
                insert_text: label.into(),
                text_edit: None,
                additional_edits: Vec::new(),
                kind: None,
                snippet: false,
                documentation: None,
                resolve_item: None,
                resolved: true,
            }],
            false,
            0,
        );
    }
    app.narrow_lsp_completion();
    app.move_lsp_completion(1);
    assert_eq!(app.ui.language_completion.as_ref().unwrap().selected, 1);
    app.language.stopped("secondary");
    app.narrow_lsp_completion();
    let menu = app.ui.language_completion.as_ref().unwrap();
    assert_eq!(menu.items.len(), 1);
    assert_eq!(menu.items[0].label, "z-kept");
    assert_eq!(menu.selected, 0);
    app.language.stopped("primary");
    app.narrow_lsp_completion();
    assert!(app.ui.language_completion.is_none());
}

#[test]
fn completion_documentation_is_typed_and_exact_request_owned() {
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("completion.rs");
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text("let value = 1;"), Some(path))
        .unwrap();
    app.set_dashboard_visibility(false);
    let owner = crate::app::language::LspProjectionOwner {
        server: "fake-server".into(),
        buffer,
        view,
        revision: app.state.buffers[buffer].text.revision(),
        text: app.state.buffers[buffer].text.source_version(),
        uri: "file:///completion.rs".into(),
        language: "rust".into(),
    };
    app.language.fixture_request_id(7);
    app.language.fixture_projection(Some(owner.clone()));
    app.language
        .fixture_completion_source(Some((7, owner.clone())));
    app.language
        .fixture_completion_items(vec![crate::language::lsp::LspCompletionItem {
            label: "value".into(),
            filter_text: None,
            sort_text: None,
            detail: "usize".into(),
            insert_text: "value".into(),
            text_edit: None,
            additional_edits: Vec::new(),
            kind: None,
            snippet: false,
            documentation: Some(crate::language::lsp::LspMarkupContent {
                kind: crate::language::lsp::LspMarkupKind::Markdown,
                value: "**value docs**".into(),
            }),
            command: None,
            resolve_item: None,
            resolved: true,
        }]);
    app.ui.language_completion = Some(crate::ui::LanguageCompletionState {
        typed: 0,
        items: vec![crate::ui::CompletionItem {
            icon: None,
            color: None,
            label: "value".into(),
            detail: "usize".into(),
        }],
        selected: 0,
        scroll: 0,
    });
    app.refresh_lsp_completion_documentation();
    let popup = app
        .ui
        .documentation_popup
        .as_ref()
        .expect("selected completion documentation opens automatically");
    assert_eq!(popup.kind, DocumentationPopupKind::Completion);
    assert_eq!(popup.provider, "fake-server");
    assert_eq!(popup.sections[0].markup, DocumentationMarkupKind::Markdown);
    app.handle_event(crate::ui::UiEvent::Key {
        key: KeyEvent::character('a'),
        kind: crate::ui::KeyInputKind::Release,
    });
    assert!(
        app.ui.documentation_popup.is_some(),
        "releasing a key must not dismiss the selected completion's documentation"
    );
    app.language.fixture_documentation(
        0,
        Some(crate::language::lsp::LspMarkupContent {
            kind: crate::language::lsp::LspMarkupKind::Markdown,
            value: (0..40)
                .map(|line| format!("line {line}"))
                .collect::<Vec<_>>()
                .join("\n"),
        }),
    );
    app.refresh_lsp_completion_documentation();
    app.render_editor_frame();
    assert_eq!(app.active_input_context(), "completion");
    app.handle_configured_key("ctrl-d".parse::<KeyEvent>().expect("Ctrl-d"));
    assert_eq!(
        app.ui
            .documentation_popup
            .as_ref()
            .map(|popup| popup.scroll),
        Some(4)
    );
    assert!(app.ui.language_completion.is_some());

    // An unrelated request advances the request ID without changing the completion document.
    app.language.fixture_request_id(8);
    app.invoke_mapped_command("lsp.completion.documentation.open");
    assert!(app.ui.documentation_popup.is_some());
    assert!(!app.ui.notification_error);

    app.language.fixture_request_id(7);
    let revision = app.state.buffers[buffer].text.revision();
    app.state.buffers[buffer]
        .text
        .apply_edits(&crate::editor::text::TextEditSet::new(
            revision,
            vec![crate::editor::text::TextEdit::new(
                ByteRange::new(ByteOffset(0), ByteOffset(0)).unwrap(),
                "x",
            )],
        ))
        .unwrap();
    app.invoke_mapped_command("lsp.completion.documentation.open");
    assert!(app.ui.documentation_popup.is_none());

    let mut live_owner = owner;
    live_owner.revision = app.state.buffers[buffer].text.revision();
    app.language.fixture_projection(Some(live_owner.clone()));
    app.language
        .fixture_completion_source(Some((7, live_owner)));
    app.state
        .split_active(crate::windows::TileAxis::Horizontal, 500)
        .unwrap();
    app.invoke_mapped_command("lsp.completion.documentation.open");
    assert!(app.ui.documentation_popup.is_none());
    assert!(app.ui.notification_error);
}

pub(in crate::app) fn app_waiting_to_save_formatted(
    name: &str,
) -> (
    (tempfile::TempDir, tempfile::TempDir),
    App,
    crate::editor::BufferId,
    std::path::PathBuf,
    String,
) {
    let (dirs, mut app) = app();
    let path = app.state.workspace_root.join(name);
    std::fs::write(&path, "previous disk contents\n").unwrap();
    let (buffer, _) = app
        .state
        .open_text(
            crate::editor::text::TextBuffer::from_text("previous disk contents\n"),
            Some(path.clone()),
        )
        .unwrap();
    app.state.buffers[buffer]
        .text
        .restore_text("a  b\n")
        .unwrap();
    app.set_dashboard_visibility(false);
    app.state.set_buffer_dirty(buffer, true);
    app.reconcile_editor_windows();
    app.format_on_save.insert(
        buffer,
        crate::app::FormatOnSave {
            authority: crate::editor::CommandAuthority::Host,
            request: Some(("formatter".into(), 1)),
            buffer,
            source: app.state.buffers[buffer].text.source_version(),
            path: app.state.buffers[buffer].path.clone(),
            formatter: None,
            formatter_refusal: None,
            formatter_ran: false,
            started: true,
            quit_after: false,
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(60),
        },
    );
    let uri = file_uri(&path);
    (dirs, app, buffer, path, uri)
}

#[test]
fn a_format_result_applies_without_a_review_and_finishes_the_waiting_save() {
    use crate::language::lsp::LspDocumentEdit;
    use crate::language::lsp::LspPosition;
    use crate::language::lsp::LspRange;
    use crate::language::lsp::LspTextEdit;
    let (_app_dirs, mut app, buffer, path, uri) = app_waiting_to_save_formatted("formatted.txt");
    let transport = crate::app::language::tests::fixture_owned_lsp(&mut app, "formatter", buffer);
    let position = |character| LspPosition { line: 0, character };
    app.present_lsp_result_owned(
        "formatter",
        1,
        "textDocument/formatting",
        &uri,
        LspFeatureResult::WorkspaceEdit(LspWorkspaceEdit {
            resources: Vec::new(),
            documents: vec![LspDocumentEdit {
                uri: String::new(),
                version: None,
                edits: vec![LspTextEdit {
                    range: LspRange {
                        start: position(1),
                        end: position(3),
                    },
                    new_text: " ".into(),
                }],
            }],
        }),
        Some(transport.context()),
    );
    assert!(app.format_on_save.is_empty());
    assert_eq!(app.state.buffers[buffer].text.to_string(), "a b\n");
    crate::app::tests::wait_vfs(&mut app);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "a b\n");
}

#[test]
fn late_format_reply_does_not_edit_the_next_buffer_at_its_path() {
    use crate::language::lsp::{LspDocumentEdit, LspPosition, LspRange, LspTextEdit};
    let (_dirs, mut app, original, path, _) = app_waiting_to_save_formatted("reused.rs");
    let transport = fixture_owned_lsp(&mut app, "formatter", original);
    let renamed = path.with_file_name("renamed.rs");
    fs::rename(&path, &renamed).unwrap();
    let change = app.state.capture_path_change(&path).unwrap();
    let (draft, _) = app.state.reconcile_paths(change, Some(&renamed)).unwrap();
    app.commit_editor_draft(draft.unwrap(), None, false)
        .unwrap();
    fs::write(&path, "new file\n").unwrap();
    let (replacement, _) = app
        .state
        .open_text(TextBuffer::from_text("new file\n"), Some(path.clone()))
        .unwrap();
    let requested = crate::language::lsp::LspDocument {
        path: path.clone(),
        language_id: "rust".into(),
        version: app.state.buffers[original].text.revision().0,
        text: "a  b\n".into(),
    };
    transport.publish_result(
        1,
        "textDocument/formatting",
        &requested,
        LspFeatureResult::WorkspaceEdit(LspWorkspaceEdit {
            resources: Vec::new(),
            documents: vec![LspDocumentEdit {
                uri: String::new(),
                version: None,
                edits: vec![LspTextEdit {
                    range: LspRange {
                        start: LspPosition {
                            line: 0,
                            character: 0,
                        },
                        end: LspPosition {
                            line: 0,
                            character: 1,
                        },
                    },
                    new_text: "X".into(),
                }],
            }],
        }),
    );
    app.handle_lsp_event(app.language.poll_event().unwrap());
    assert_eq!(
        app.state.buffers[replacement].text.to_string(),
        "new file\n"
    );
    assert_eq!(app.state.buffers[original].text.to_string(), "a  b\n");
    assert!(app.format_on_save.is_empty());
}

fn rename_edit(targets: &[&std::path::Path]) -> LspWorkspaceEdit {
    use crate::language::lsp::{LspDocumentEdit, LspPosition, LspRange, LspTextEdit};
    LspWorkspaceEdit {
        resources: Vec::new(),
        documents: targets
            .iter()
            .map(|path| LspDocumentEdit {
                uri: file_uri(path),
                version: None,
                edits: vec![LspTextEdit {
                    range: LspRange {
                        start: LspPosition {
                            line: 0,
                            character: 0,
                        },
                        end: LspPosition {
                            line: 0,
                            character: 6,
                        },
                    },
                    new_text: "rename".into(),
                }],
            })
            .collect(),
    }
}

#[test]
fn rename_checks_unopened_bytes_not_mtime() {
    for same_bytes in [false, true] {
        let (_dirs, mut app) = app();
        let root = app.state.workspace_root.clone();
        let source = root.join("source.rs");
        let target = root.join("target.rs");
        fs::write(&target, "before\n").unwrap();
        let (buffer, _) = app
            .state
            .open_text(TextBuffer::from_text("before\n"), Some(source.clone()))
            .unwrap();
        let transport = fixture_owned_lsp(&mut app, "rename", buffer);
        let original_time = fs::metadata(&target).unwrap().modified().unwrap();
        let context = transport.context().with_workspace_baseline(&root);
        let modified = if same_bytes {
            original_time + Duration::from_secs(60)
        } else {
            fs::write(&target, "edited\n").unwrap(); // same length, restore the dispatch mtime
            original_time
        };
        fs::File::options()
            .write(true)
            .open(&target)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        assert_eq!(fs::metadata(&target).unwrap().modified().unwrap(), modified);
        app.present_lsp_result_owned(
            "rename",
            1,
            "textDocument/rename",
            &file_uri(&source),
            LspFeatureResult::WorkspaceEdit(rename_edit(&[&target])),
            Some(context),
        );
        wait_vfs(&mut app);
        assert!(!app.workspace_edits.preparing());
        assert_eq!(app.workspace_edits.proposal().is_some(), same_bytes);
        if same_bytes {
            app.accept_workspace_proposal();
            wait_workspace_approval(&mut app);
            assert!(app.state.buffers.iter().any(|(_, buffer)| {
                buffer.path.as_ref() == Some(&target) && buffer.text.to_string() == "rename\n"
            }));
        }
    }
}

// Exercise the real capture queue and wire dispatch. The server waits for a
// marker so the test can change disk state after the request but before its reply.
fn rename_through_live_session(
    app: &mut App,
    target: &std::path::Path,
    after_launch: impl FnOnce(&mut App),
    after_dispatch: impl FnOnce(),
) -> crate::language::lsp::EditContext {
    use crate::app::language::LspLaunch;
    use crate::language::lsp::{LspEvent, LspPolicy, LspServerConfiguration, LspSessionLaunch};

    const SERVER: &str = r#"
import json, pathlib, sys, time
def read():
    size = 0
    while True:
        line = sys.stdin.buffer.readline()
        if not line: return None
        if line in (b'\r\n', b'\n'): break
        if line.lower().startswith(b'content-length:'): size = int(line.split(b':', 1)[1])
    return json.loads(sys.stdin.buffer.read(size))
def send(id, result):
    data = json.dumps({'jsonrpc':'2.0', 'id':id, 'result':result}).encode()
    sys.stdout.buffer.write(('Content-Length: %d\r\n\r\n' % len(data)).encode() + data)
    sys.stdout.buffer.flush()
send(read()['id'], {'capabilities':{'renameProvider':True, 'textDocumentSync':1}})
while (m := read()) is not None:
    if m.get('method') == 'textDocument/rename':
        pathlib.Path('.rename-received').touch()
        deadline = time.monotonic() + 18
        while not pathlib.Path('.rename-reply').exists():
            if time.monotonic() > deadline: sys.exit(1)
            time.sleep(0.005)
        send(m['id'], {'changes':{sys.argv[1]:[{
            'range':{'start':{'line':0,'character':0},'end':{'line':0,'character':6}},
            'newText':'rename'
        }]}})
    if m.get('method') == 'shutdown': send(m['id'], None)
    if m.get('method') == 'exit': break
"#;
    prepare_trust_identity(app);
    let key = "live-rename";
    let root = app.workspace.roots()[0].identity.canonical_path.clone();
    let source = root.join("main.rs");
    fs::write(&source, "before\n").unwrap();
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("before\n"), Some(source))
        .unwrap();
    app.set_dashboard_visibility(false);
    let (_, document) = app.active_lsp_document().unwrap();
    let script = root.join(".rename-server.py");
    fs::write(&script, SERVER).unwrap();
    let mut definition = crate::tools::bundled_tool_catalog()
        .into_iter()
        .find(|tool| tool.id == "rust-analyzer")
        .unwrap();
    let executable = crate::debugger::test_python();
    definition.executable = executable.display().to_string();
    app.language
        .start(
            LspSessionLaunch {
                session_key: key,
                definition: &definition,
                executable: executable.clone(),
                arguments: vec!["-u".into(), script.display().to_string(), file_uri(target)],
                root: root.clone(),
                document: Some(document),
                policy: LspPolicy::default(),
                configuration: LspServerConfiguration::standard(),
                environment: Default::default(),
            },
            (buffer, app.state.buffers[buffer].text.source_version()),
            (
                app.workspace.active_root().unwrap(),
                LspLaunch::Direct {
                    executable,
                    managed: false,
                },
                false,
            ),
            &app.state,
        )
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !app.language.sessions()[key]
        .capabilities
        .as_ref()
        .is_some_and(|caps| caps.rename)
    {
        app.process_lsp_events();
        assert!(
            Instant::now() < deadline,
            "rename server did not initialize"
        );
        thread::sleep(Duration::from_millis(2));
    }
    after_launch(app);
    app.request_lsp(LspFeature::Rename {
        new_name: "rename".into(),
    });
    let deadline = Instant::now() + Duration::from_secs(20);
    while !root.join(".rename-received").exists() {
        assert!(Instant::now() < deadline, "rename was not sent");
        thread::sleep(Duration::from_millis(2));
    }
    after_dispatch();
    fs::write(root.join(".rename-reply"), "").unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let context = loop {
        if let Some(event) = app.language.poll_event() {
            if matches!(&event.event, LspEvent::Result { method, .. } if method == "textDocument/rename")
            {
                let context = event.context.clone();
                app.handle_lsp_event(event);
                break context;
            }
            app.handle_lsp_event(event);
        }
        assert!(Instant::now() < deadline, "rename reply was not received");
        thread::sleep(Duration::from_millis(2));
    };
    wait_vfs(app);
    context
}

fn assert_unopened_rename_applies(app: &mut App, target: &std::path::Path) {
    assert_eq!(
        app.workspace_edits.proposal().unwrap().files[0].canonical_path,
        target
    );
    app.accept_workspace_proposal();
    wait_workspace_approval(app);
    assert!(app.state.buffers.iter().any(|(_, buffer)| {
        buffer.path.as_deref() == Some(target) && buffer.text.to_string() == "rename\n"
    }));
}

#[test]
fn rename_dispatch_skips_over_budget_ignored_build_output() {
    let (_dirs, mut app) = app();
    let root = crate::files::canonicalize(&app.state.workspace_root).unwrap();
    fs::create_dir(root.join("src")).unwrap();
    let target = root.join("src/reference.rs");
    fs::write(&target, "before\n").unwrap();
    fs::create_dir(root.join(".git")).unwrap();
    fs::write(root.join(".gitignore"), "/target/\n").unwrap();
    let build = root.join("target");
    fs::create_dir(&build).unwrap();
    // More than 256 MiB of hashable output without allocating 256 MiB of test data.
    for index in 0..33 {
        fs::File::create(build.join(format!("{index}.rlib")))
            .unwrap()
            .set_len(8 * 1024 * 1024)
            .unwrap();
    }
    let context = rename_through_live_session(
        &mut app,
        &target,
        |_| {},
        || {
            // A touch inside the unsafe mtime window is OK only with a captured hash.
            fs::File::options()
                .write(true)
                .open(&target)
                .unwrap()
                .set_modified(std::time::SystemTime::now() + Duration::from_secs(60))
                .unwrap();
        },
    );
    assert!(
        !context
            .workspace_capture_entries()
            .iter()
            .any(|path| path.starts_with(&build)),
        "ignored build output entered the bounded walk"
    );
    assert_unopened_rename_applies(&mut app, &target);
}

#[test]
fn rename_dispatch_uses_old_mtime_only_for_uncaptured_targets() {
    for changed in [false, true] {
        let (_dirs, mut app) = app();
        let root = crate::files::canonicalize(&app.state.workspace_root).unwrap();
        let target = root.join("ignored.rs");
        fs::write(root.join(".ignore"), "/ignored.rs\n").unwrap();
        fs::write(&target, "before\n").unwrap();
        fs::File::options()
            .write(true)
            .open(&target)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(30))
            .unwrap();
        rename_through_live_session(
            &mut app,
            &target,
            |_| {},
            || {
                if changed {
                    fs::write(&target, "edited\n").unwrap();
                }
            },
        );
        if changed {
            assert!(app.workspace_edits.proposal().is_none());
            assert!(!app.workspace_edits.preparing());
        } else {
            assert_unopened_rename_applies(&mut app, &target);
        }
    }
}

#[test]
fn rename_dispatch_captures_a_root_added_after_server_launch() {
    let (_dirs, mut app) = app();
    let sibling = tempfile::tempdir().unwrap();
    let identity = crate::files::RootIdentity::capture(sibling.path()).unwrap();
    let target = identity.canonical_path.join("reference.rs");
    fs::write(&target, "before\n").unwrap();
    rename_through_live_session(
        &mut app,
        &target,
        |app| {
            app.workspace
                .fixture_add_root("shared".into(), identity)
                .unwrap();
            app.invalidate_root_scoped_operations();
        },
        || {},
    );
    assert_unopened_rename_applies(&mut app, &target);
}

#[cfg(unix)]
#[test]
fn rename_resolves_an_in_root_alias_and_rechecks_it_at_approval() {
    use std::os::unix::fs::symlink;

    for retarget in [false, true] {
        let (_dirs, mut app) = app();
        let root = app.state.workspace_root.clone();
        let source = root.join("source.rs");
        let shared = root.join("shared");
        let other = root.join("other");
        let linked = root.join("linked");
        fs::create_dir(&shared).unwrap();
        fs::create_dir(&other).unwrap();
        let canonical = shared.join("target.rs");
        fs::write(&canonical, "before\n").unwrap();
        fs::write(other.join("target.rs"), "before\n").unwrap();
        symlink(&shared, &linked).unwrap();
        let (buffer, _) = app
            .state
            .open_text(TextBuffer::from_text("before\n"), Some(source.clone()))
            .unwrap();
        let transport = fixture_owned_lsp(&mut app, "rename", buffer);
        let context = transport.context().with_workspace_baseline(&root);
        app.present_lsp_result_owned(
            "rename",
            1,
            "textDocument/rename",
            &file_uri(&source),
            LspFeatureResult::WorkspaceEdit(rename_edit(&[&linked.join("target.rs")])),
            Some(context),
        );
        wait_vfs(&mut app);
        assert_eq!(
            app.workspace_edits.proposal().unwrap().files[0].canonical_path,
            canonical
        );
        if retarget {
            fs::remove_file(&linked).unwrap();
            symlink(&other, &linked).unwrap();
        }
        app.accept_workspace_proposal();
        wait_workspace_approval(&mut app);
        assert_eq!(
            !retarget,
            app.state.buffers.iter().any(|(_, buffer)| {
                buffer.path.as_ref() == Some(&canonical) && buffer.text.to_string() == "rename\n"
            })
        );
    }
}

#[test]
fn code_action_can_create_an_absent_target_after_an_unrelated_sibling_changes() {
    use crate::language::lsp::{LspCodeAction, LspResourceOperation};

    let (_dirs, mut app) = app();
    let root = app.state.workspace_root.clone();
    let source = root.join("source.rs");
    let created = root.join("created.rs");
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("before\n"), Some(source.clone()))
        .unwrap();
    app.set_dashboard_visibility(false);
    let transport = fixture_owned_lsp(&mut app, "actions", buffer);
    let context = transport.context().with_workspace_baseline(&root);
    fs::write(root.join("unrelated.rs"), "unrelated\n").unwrap();
    app.present_lsp_result_owned(
        "actions",
        1,
        "textDocument/codeAction",
        &file_uri(&source),
        LspFeatureResult::CodeActions(vec![LspCodeAction {
            title: "Create a file".into(),
            kind: None,
            preferred: false,
            edit: Some(LspWorkspaceEdit {
                documents: Vec::new(),
                resources: vec![LspResourceOperation::Create {
                    uri: file_uri(&created),
                    overwrite: false,
                    ignore_if_exists: false,
                }],
            }),
            command: None,
        }]),
        Some(context),
    );
    assert!(app.ui.picker.is_some());
    app.accept_picker();
    wait_vfs(&mut app);
    assert_eq!(
        app.workspace_edits.proposal().unwrap().files[0].canonical_path,
        created
    );
}

fn preview_code_action_resource(
    app: &mut App,
    source: &std::path::Path,
    context: crate::language::lsp::EditContext,
    resource: crate::language::lsp::LspResourceOperation,
) {
    app.present_lsp_result_owned(
        "actions",
        1,
        "textDocument/codeAction",
        &file_uri(source),
        LspFeatureResult::CodeActions(vec![crate::language::lsp::LspCodeAction {
            title: "Refactor".into(),
            kind: None,
            preferred: false,
            edit: Some(LspWorkspaceEdit {
                documents: Vec::new(),
                resources: vec![resource],
            }),
            command: None,
        }]),
        Some(context),
    );
    assert!(app.ui.picker.is_some());
    app.accept_picker();
    wait_vfs(app);
    assert!(app.workspace_edits.proposal().is_some());
}

#[test]
fn code_action_creates_a_file_in_a_hidden_parent() {
    use crate::language::lsp::LspResourceOperation;

    let (_dirs, mut app) = app();
    let root = crate::files::canonicalize(&app.state.workspace_root).unwrap();
    let hidden = root.join(".storybook");
    fs::create_dir(&hidden).unwrap();
    let source = hidden.join("main.ts");
    let created = hidden.join("helpers.ts");
    fs::write(&source, "before\n").unwrap();
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("before\n"), Some(source.clone()))
        .unwrap();
    app.set_dashboard_visibility(false);
    let transport = fixture_owned_lsp(&mut app, "actions", buffer);
    let context = transport.context().with_workspace_baseline(&root);
    assert!(!context.workspace_capture_entries().contains(&hidden));
    preview_code_action_resource(
        &mut app,
        &source,
        context,
        LspResourceOperation::Create {
            uri: file_uri(&created),
            overwrite: false,
            ignore_if_exists: false,
        },
    );
    app.accept_workspace_proposal();
    wait_workspace_approval(&mut app);
    assert!(app.state.buffers.iter().any(|(_, buffer)| {
        buffer.path.as_ref() == Some(&created) && buffer.dirty && buffer.new_file
    }));
    assert!(!created.exists()); // Create is staged as an unsaved buffer.
}

#[test]
fn code_action_renames_to_a_parent_beyond_the_capture_budget() {
    use crate::language::lsp::LspResourceOperation;

    let (_dirs, mut app) = app();
    let root = crate::files::canonicalize(&app.state.workspace_root).unwrap();
    let parent = root.join("src");
    fs::create_dir(&parent).unwrap();
    let source = root.join("old.rs");
    let target = parent.join("renamed.rs");
    fs::write(&source, "before\n").unwrap();
    fs::File::options()
        .write(true)
        .open(&source)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(30))
        .unwrap();
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("before\n"), Some(source.clone()))
        .unwrap();
    app.set_dashboard_visibility(false);
    let transport = fixture_owned_lsp(&mut app, "actions", buffer);
    // Stop after the root entry. The destination's visible parent and the
    // source file both miss the capture, independent of traversal order.
    let context = transport
        .context()
        .with_workspace_capture_entry_limit(&root, 1);
    let visited = context.workspace_capture_entries();
    assert_eq!(visited.len(), 1);
    assert!(visited.contains(&root));
    preview_code_action_resource(
        &mut app,
        &source,
        context,
        LspResourceOperation::Rename {
            old_uri: file_uri(&source),
            new_uri: file_uri(&target),
            overwrite: false,
            ignore_if_exists: false,
        },
    );
    app.accept_workspace_proposal();
    wait_workspace_approval(&mut app);
    app.process_effect(AppEffect::WorkspaceResourceApply);
    wait_vfs(&mut app);
    assert!(!source.exists());
    assert_eq!(fs::read_to_string(&target).unwrap(), "before\n");
    assert_eq!(app.state.buffers[buffer].path.as_ref(), Some(&target));
}

#[test]
fn occupied_resource_destinations_use_dispatch_hash_or_safe_mtime() {
    use std::time::SystemTime;

    let (_dirs, mut app) = app();
    let root = crate::files::canonicalize(&app.state.workspace_root).unwrap();
    let source = root.join("main.rs");
    let target = root.join("destination.rs");
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("before\n"), Some(source))
        .unwrap();
    let transport = fixture_owned_lsp(&mut app, "actions", buffer);
    fs::write(&target, "before\n").unwrap();
    let set_mtime = |time| {
        fs::File::options()
            .write(true)
            .open(&target)
            .unwrap()
            .set_modified(time)
            .unwrap();
    };
    let old = SystemTime::now() - Duration::from_secs(30);
    set_mtime(old);
    let captured = transport.context().with_workspace_baseline(&root);
    let uncaptured = transport
        .context()
        .with_workspace_capture_entry_limit(&root, 1);
    assert!(uncaptured.destination_current(&target, &target));

    set_mtime(SystemTime::now() + Duration::from_secs(60));
    assert!(!uncaptured.destination_current(&target, &target));
    assert!(captured.destination_current(&target, &target));

    fs::write(&target, "edited\n").unwrap();
    set_mtime(old);
    assert!(!captured.destination_current(&target, &target));

    fs::remove_file(&target).unwrap();
    assert!(captured.destination_current(&target, &target));
}

#[cfg(windows)]
#[test]
fn rename_accepts_ntfs_case_alias_after_scoped_resolution() {
    let (_dirs, mut app) = app();
    let root = app.state.workspace_root.clone();
    let canonical = root.join("Types.rs");
    let alias = root.join("types.rs");
    fs::write(&canonical, "before\n").unwrap();
    if !alias.exists() {
        return; // This directory opts into case sensitivity.
    }
    let source = root.join("source.rs");
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("before\n"), Some(source.clone()))
        .unwrap();
    let transport = fixture_owned_lsp(&mut app, "rename", buffer);
    let context = transport.context().with_workspace_baseline(&root);
    app.present_lsp_result_owned(
        "rename",
        1,
        "textDocument/rename",
        &file_uri(&source),
        LspFeatureResult::WorkspaceEdit(rename_edit(&[&alias])),
        Some(context),
    );
    wait_vfs(&mut app);
    assert_eq!(
        app.workspace_edits.proposal().unwrap().files[0].canonical_path,
        canonical
    );
}

#[test]
fn rename_and_inline_actions_accept_unchanged_unopened_and_detached_targets() {
    use crate::language::lsp::LspCodeAction;

    for inline in [false, true] {
        let (_dirs, mut app) = app();
        let root = app.state.workspace_root.clone();
        let source = root.join("source.rs");
        let package = root.join("other-package");
        fs::create_dir(&package).unwrap();
        let detached = package.join("open.rs");
        let unopened = package.join("closed.rs");
        fs::write(&detached, "before\n").unwrap();
        fs::write(&unopened, "before\n").unwrap();
        let (detached_buffer, _) = app
            .state
            .open_text(TextBuffer::from_text("before\n"), Some(detached.clone()))
            .unwrap();
        let (buffer, _) = app
            .state
            .open_text(TextBuffer::from_text("before\n"), Some(source.clone()))
            .unwrap();
        app.set_dashboard_visibility(false);
        let transport = fixture_owned_lsp(&mut app, "edits", buffer);
        let edit = rename_edit(&[&detached, &unopened]);
        let context = transport.context().with_workspace_baseline(&root);
        let (method, result) = if inline {
            (
                "textDocument/codeAction",
                LspFeatureResult::CodeActions(vec![LspCodeAction {
                    title: "Fix the name".into(),
                    kind: None,
                    preferred: false,
                    edit: Some(edit),
                    command: None,
                }]),
            )
        } else {
            ("textDocument/rename", LspFeatureResult::WorkspaceEdit(edit))
        };
        app.present_lsp_result_owned(
            "edits",
            1,
            method,
            &file_uri(&source),
            result,
            Some(context),
        );
        if inline {
            app.accept_picker();
        }
        wait_vfs(&mut app);
        assert_eq!(app.workspace_edits.proposal().unwrap().files.len(), 2);
        app.accept_workspace_proposal();
        wait_workspace_approval(&mut app);
        assert_eq!(
            app.state.buffers[detached_buffer].text.to_string(),
            "rename\n"
        );
        assert!(app.state.buffers.iter().any(|(_, buffer)| {
            buffer.path.as_ref() == Some(&unopened) && buffer.text.to_string() == "rename\n"
        }));
    }
}

#[test]
fn changed_deselected_disk_target_does_not_block_workspace_approval() {
    let (_dirs, mut app) = app();
    let root = app.state.workspace_root.clone();
    let source = root.join("source.rs");
    let selected = root.join("selected.rs");
    let deselected = root.join("deselected.rs");
    fs::write(&selected, "before\n").unwrap();
    fs::write(&deselected, "before\n").unwrap();
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("before\n"), Some(source.clone()))
        .unwrap();
    let transport = fixture_owned_lsp(&mut app, "rename", buffer);
    let edit = rename_edit(&[&selected, &deselected]);
    let context = transport.context().with_workspace_baseline(&root);
    app.present_lsp_result_owned(
        "rename",
        1,
        "textDocument/rename",
        &file_uri(&source),
        LspFeatureResult::WorkspaceEdit(edit),
        Some(context),
    );
    wait_vfs(&mut app);
    let index = app
        .workspace_edits
        .proposal()
        .unwrap()
        .files
        .iter()
        .position(|file| file.canonical_path == deselected)
        .unwrap();
    app.workspace_edits.toggle(index).unwrap();
    fs::write(&deselected, "edited\n").unwrap();
    app.accept_workspace_proposal();
    wait_workspace_approval(&mut app);
    assert!(app.state.buffers.iter().any(|(_, buffer)| {
        buffer.path.as_ref() == Some(&selected) && buffer.text.to_string() == "rename\n"
    }));
    assert!(
        !app.state
            .buffers
            .iter()
            .any(|(_, buffer)| buffer.path.as_ref() == Some(&deselected))
    );
    assert_eq!(fs::read_to_string(deselected).unwrap(), "edited\n");
}

#[test]
fn command_apply_edit_accepts_unversioned_unchanged_synced_document() {
    check_command_apply_edit(1, 0);
}

#[test]
fn overlapping_commands_can_apply_an_unversioned_edit() {
    check_command_apply_edit(2, 0);
}

#[test]
fn a_just_finished_command_can_still_apply_an_unversioned_edit() {
    check_command_apply_edit(1, 1);
}

fn check_command_apply_edit(commands: usize, finished: usize) {
    use crate::language::lsp::{LspCodeAction, LspCommand};

    let (_dirs, mut app) = app();
    let root = crate::files::canonicalize(&app.state.workspace_root).unwrap();
    let source = root.join("source.rs");
    let uri = file_uri(&source);
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("before\n"), Some(source))
        .unwrap();
    app.set_dashboard_visibility(false);
    let mut transport = fixture_owned_lsp(&mut app, "quick-fix", buffer);
    app.language.select("quick-fix");
    app.present_lsp_result_owned(
        "quick-fix",
        1,
        "textDocument/codeAction",
        &uri,
        LspFeatureResult::CodeActions(vec![LspCodeAction {
            title: "Fix the name".into(),
            kind: None,
            preferred: false,
            edit: None,
            command: Some(LspCommand {
                command: "fixName".into(),
                arguments: Vec::new(),
            }),
        }]),
        Some(transport.context()),
    );
    app.accept_picker();
    for _ in 1..commands {
        app.request_lsp(LspFeature::ExecuteCommand(LspCommand {
            command: "fixNameToo".into(),
            arguments: Vec::new(),
        }));
    }
    transport.apply_edit_during_commands(
        &root,
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "workspace/applyEdit",
            "id": 31,
            "params": {"edit": {"changes": { (uri): [{
                "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 6}},
                "newText": "rename"
            }]}}}
        }),
        commands,
        finished,
    );
    // A finished command's reply comes first; a slow machine can spend the event budget on it.
    while app.process_lsp_events() {}
    wait_vfs(&mut app);
    assert!(
        app.workspace_edits.proposal().is_some(),
        "unversioned command edit must reach the preview"
    );
    app.accept_workspace_proposal();
    wait_workspace_approval(&mut app);
    assert_eq!(app.state.buffers[buffer].text.to_string(), "rename\n");
}

#[test]
fn obsolete_code_action_reply_does_not_hide_the_other_servers_actions() {
    use crate::language::lsp::{LspCodeAction, LspEvent, LspPosition, LspRange, OwnedLspEvent};
    for obsolete_first in [false, true] {
        let (_dirs, mut app) = app();
        let path = app.state.workspace_root.join("source.rs");
        let (buffer, _) = app
            .state
            .open_text(TextBuffer::from_text("before\n"), Some(path))
            .unwrap();
        app.set_dashboard_visibility(false);
        let working = fixture_owned_lsp(&mut app, "working", buffer);
        let obsolete = fixture_owned_lsp(&mut app, "obsolete", buffer);
        app.language.select("working");
        let (_, document) = app.active_lsp_document().unwrap();
        let position = LspPosition {
            line: 0,
            character: 0,
        };
        app.request_lsp(LspFeature::CodeAction {
            range: LspRange {
                start: position.clone(),
                end: position,
            },
            diagnostics: Vec::new(),
        });
        let request_id = app.language.request_id();
        let obsolete_event = OwnedLspEvent {
            event: LspEvent::RequestObsolete {
                server: "obsolete".into(),
                request_id,
                method: "textDocument/codeAction".into(),
            },
            context: obsolete.context(),
            reply: None,
        };
        let valid = LspFeatureResult::CodeActions(vec![LspCodeAction {
            title: "Fix the name".into(),
            kind: None,
            preferred: false,
            edit: Some(LspWorkspaceEdit::default()),
            command: None,
        }]);
        assert!(matches!(
            obsolete.requested_feature(),
            Some(LspFeature::CodeAction { .. })
        ));
        working.publish_result(request_id, "textDocument/codeAction", &document, valid);
        let valid_event = app.language.poll_event().unwrap();
        let (first, last) = if obsolete_first {
            (obsolete_event, valid_event)
        } else {
            (valid_event, obsolete_event)
        };
        app.handle_lsp_event(first);
        assert_eq!(app.ui.picker.is_some(), !obsolete_first);
        assert!(app.language.request_pending(request_id));
        app.handle_lsp_event(last);
        assert!(
            app.ui
                .picker
                .as_ref()
                .unwrap()
                .rows
                .iter()
                .any(|row| row.label == "Fix the name")
        );
    }
}

#[test]
fn typing_sync_shares_the_exact_text_without_flattening_it() {
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("typing.rs");
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("old"), Some(path))
        .unwrap();
    let transport = fixture_owned_lsp(&mut app, "typing", buffer);
    app.state.buffers[buffer].text.restore_text("new").unwrap();

    let before = TextBuffer::test_materializations();
    app.sync_lsp_document();
    assert_eq!(TextBuffer::test_materializations(), before);
    let synced = transport
        .synced_document()
        .expect("send the unsynced revision");
    assert!(
        synced
            .text
            .is_instance(&app.state.buffers[buffer].text.rope_snapshot())
    );
}

#[test]
fn formatting_syncs_unsent_edits_before_requesting_the_server() {
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("unsynced.rs");
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("old"), Some(path))
        .unwrap();
    let transport = crate::app::language::tests::fixture_owned_lsp(&mut app, "formatter", buffer);
    app.language.select("formatter");
    app.state.buffers[buffer]
        .text
        .restore_text("new unsent text")
        .unwrap();
    app.request_lsp(LspFeature::Formatting {
        tab_size: app.state.policy.tab_width,
        insert_spaces: app.state.policy.expand_tabs,
    });
    let synced = transport
        .synced_document()
        .expect("sync precedes formatting");
    assert_eq!(synced.text, "new unsent text");
    assert_eq!(synced.version, app.state.buffers[buffer].text.revision().0);
    assert_eq!(
        transport.requested_feature(),
        Some(LspFeature::Formatting {
            tab_size: app.state.policy.tab_width,
            insert_spaces: app.state.policy.expand_tabs
        })
    );
}

#[test]
fn formatting_rejects_missing_and_stale_document_sources() {
    use crate::language::lsp::*;
    for ownership in ["missing context", "missing source", "stale source"] {
        let (_app_dirs, mut app) = app();
        let path = app.state.workspace_root.join("owned.rs");
        let (buffer, _) = app
            .state
            .open_text(TextBuffer::from_text("current"), Some(path.clone()))
            .unwrap();
        let source_buffer = if ownership == "missing source" {
            app.state
                .open_text(
                    TextBuffer::from_text("other"),
                    Some(path.with_file_name("other.rs")),
                )
                .unwrap()
                .0
        } else {
            buffer
        };
        let transport =
            crate::app::language::tests::fixture_owned_lsp(&mut app, "formatter", source_buffer);
        if ownership == "stale source" {
            app.state.buffers[buffer]
                .text
                .restore_text("newer")
                .unwrap();
        }
        let before = app.state.buffers[buffer].text.to_string();
        app.present_lsp_result_owned(
            "formatter",
            1,
            "textDocument/formatting",
            &file_uri(&path),
            LspFeatureResult::WorkspaceEdit(LspWorkspaceEdit {
                resources: Vec::new(),
                documents: vec![LspDocumentEdit {
                    uri: file_uri(&path),
                    version: None,
                    edits: vec![LspTextEdit {
                        range: LspRange {
                            start: LspPosition {
                                line: 0,
                                character: 0,
                            },
                            end: LspPosition {
                                line: 0,
                                character: 5,
                            },
                        },
                        new_text: "stale".into(),
                    }],
                }],
            }),
            (ownership != "missing context").then(|| transport.context()),
        );
        assert_eq!(
            app.state.buffers[buffer].text.to_string(),
            before,
            "{ownership}"
        );
    }
}

#[test]
fn debugger_navigation_converts_character_columns_for_open_and_unopened_files() {
    for already_open in [true, false] {
        let (_app_dirs, mut app) = app();
        let path = app.state.workspace_root.join("debug.rs");
        fs::write(&path, "first\né😀value\n").unwrap();
        if already_open {
            app.state
                .open_text(
                    TextBuffer::from_text("first\né😀value\n"),
                    Some(path.clone()),
                )
                .unwrap();
        }
        app.navigate_debug_location(crate::app::debugger::DebugLocation {
            path: path.clone(),
            line: 2,
            column: 2,
        });
        wait_vfs(&mut app);
        let view = &app.state.views[app.state.active_view().unwrap()];
        assert_eq!(view.cursor, ByteOffset("first\né".len()));
        app.navigate_debug_location(crate::app::debugger::DebugLocation {
            path,
            line: 2,
            column: u64::MAX,
        });
        assert_eq!(
            app.state.views[app.state.active_view().unwrap()].cursor,
            ByteOffset("first\né😀value".len())
        );
    }
}

#[test]
fn an_unowned_empty_answer_while_the_server_loads_stays_quiet() {
    let (_app_dirs, mut app, _, _, uri) = app_waiting_to_save_formatted("loading.rs");
    app.format_on_save.clear();
    app.update_lsp_progress(
        "server".into(),
        "token".into(),
        LspProgressKind::Begin,
        "Indexing".into(),
        "4/330".into(),
        Some(1),
    );
    app.present_lsp_result(
        "server",
        1,
        "textDocument/hover",
        &uri,
        LspFeatureResult::Empty,
    );
    assert!(!app.ui.notification_error);
    assert!(app.ui.lsp_loading.is_none());
    assert!(app.lsp_waiting.is_none(), "nothing was asked for");
    app.update_lsp_progress(
        "server".into(),
        "token".into(),
        LspProgressKind::End,
        String::new(),
        String::new(),
        None,
    );

    app.present_lsp_result(
        "other",
        1,
        "textDocument/hover",
        &uri,
        LspFeatureResult::Empty,
    );
    assert!(app.ui.notification_error);
}

#[test]
fn code_actions_show_the_first_batch_and_keep_its_selection() {
    use crate::language::lsp::LspCodeAction;
    let (_app_dirs, mut app, _, _, uri) = app_waiting_to_save_formatted("actions.rs");
    app.format_on_save.clear();
    let action = |title: &str| LspCodeAction {
        title: title.into(),
        kind: Some("quickfix".into()),
        preferred: false,
        edit: Some(LspWorkspaceEdit {
            resources: Vec::new(),
            documents: Vec::new(),
        }),
        command: None,
    };
    let buffer = app.state.active_buffer_id().unwrap();
    let first = crate::app::language::tests::fixture_owned_lsp(&mut app, "types", buffer);
    let second = crate::app::language::tests::fixture_owned_lsp(&mut app, "linter", buffer);
    app.language.select("types");
    let document = app.active_lsp_document().unwrap().1;
    assert_eq!(document.uri(), uri);
    let position = crate::language::lsp::LspPosition {
        line: 0,
        character: 0,
    };
    let feature = crate::language::lsp::LspFeature::CodeAction {
        range: crate::language::lsp::LspRange {
            start: position.clone(),
            end: position,
        },
        diagnostics: Vec::new(),
    };
    app.request_lsp(feature.clone());
    assert!(matches!(
        first.requested_feature(),
        Some(crate::language::lsp::LspFeature::CodeAction { .. })
    ));
    assert!(matches!(
        second.requested_feature(),
        Some(crate::language::lsp::LspFeature::CodeAction { .. })
    ));
    let superseded = app.language.request_id();
    app.request_lsp(feature);
    let request_id = app.language.request_id();
    assert_ne!(superseded, request_id);
    first.publish_result(
        request_id,
        "textDocument/codeAction",
        &document,
        LspFeatureResult::CodeActions(vec![action("from types")]),
    );
    app.process_lsp_events();
    let selected = app
        .search
        .picker()
        .unwrap()
        .selected_item()
        .unwrap()
        .id
        .clone();
    assert!(app.language.request_pending(request_id));
    app.handle_lsp_request_failure(
        "linter".into(),
        superseded,
        "textDocument/codeAction".into(),
        "late failure".into(),
    );
    assert_eq!(app.ui.picker.as_ref().unwrap().rows.len(), 1);
    second.publish_result(
        request_id,
        "textDocument/codeAction",
        &document,
        LspFeatureResult::CodeActions(vec![action("from linter")]),
    );
    app.process_lsp_events();
    assert!(!app.language.request_pending(request_id));
    assert_eq!(
        app.search.picker().unwrap().selected_item().unwrap().id,
        selected
    );
    let labels = app
        .ui
        .picker
        .as_ref()
        .unwrap()
        .rows
        .iter()
        .map(|row| row.label.clone())
        .collect::<Vec<_>>();
    assert!(labels.contains(&"from types".to_owned()), "{labels:?}");
    assert!(labels.contains(&"from linter".to_owned()), "{labels:?}");
}

#[test]
fn a_late_code_action_does_not_reopen_the_picker() {
    use crate::language::lsp::*;
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("actions.rs");
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("fn main() {}"), Some(path))
        .unwrap();
    app.set_dashboard_visibility(false);
    let first = crate::app::language::tests::fixture_owned_lsp(&mut app, "first", buffer);
    let second = crate::app::language::tests::fixture_owned_lsp(&mut app, "second", buffer);
    app.language.select("first");
    let document = app.active_lsp_document().unwrap().1;
    let position = LspPosition {
        line: 0,
        character: 0,
    };
    app.request_lsp(LspFeature::CodeAction {
        range: LspRange {
            start: position.clone(),
            end: position,
        },
        diagnostics: Vec::new(),
    });
    let request_id = app.language.request_id();
    first.publish_result(
        request_id,
        "textDocument/codeAction",
        &document,
        LspFeatureResult::CodeActions(vec![LspCodeAction {
            title: "available action".into(),
            kind: None,
            preferred: false,
            edit: Some(LspWorkspaceEdit::default()),
            command: None,
        }]),
    );
    app.process_lsp_events();
    assert!(app.ui.picker.is_some());
    app.close_picker();
    assert!(app.language.request_pending(request_id));
    second.publish_result(
        request_id,
        "textDocument/codeAction",
        &document,
        LspFeatureResult::CodeActions(vec![LspCodeAction {
            title: "late action".into(),
            kind: None,
            preferred: false,
            edit: Some(LspWorkspaceEdit::default()),
            command: None,
        }]),
    );
    app.process_lsp_events();
    assert!(!app.language.request_pending(request_id));
    assert!(app.ui.picker.is_none());
}

#[test]
fn null_completion_preserves_other_servers_items_without_an_error() {
    use crate::language::lsp::*;
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("completion.rs");
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text(""), Some(path))
        .unwrap();
    app.set_dashboard_visibility(false);
    let first = crate::app::language::tests::fixture_owned_lsp(&mut app, "first", buffer);
    let second = crate::app::language::tests::fixture_owned_lsp(&mut app, "second", buffer);
    app.language.select("first");
    let document = app.active_lsp_document().unwrap().1;
    app.request_lsp(LspFeature::Completion);
    let request_id = app.language.request_id();
    first.publish_result(
        request_id,
        "textDocument/completion",
        &document,
        LspFeatureResult::Completion {
            incomplete: false,
            items: vec![LspCompletionItem {
                label: "available".into(),
                insert_text: "available".into(),
                command: None,
                filter_text: None,
                sort_text: None,
                detail: String::new(),
                text_edit: None,
                additional_edits: Vec::new(),
                kind: None,
                snippet: false,
                documentation: None,
                resolve_item: None,
                resolved: true,
            }],
        },
    );
    app.process_lsp_events();
    assert!(app.ui.language_completion.is_some());
    second.publish_result(
        request_id,
        "textDocument/completion",
        &document,
        LspFeatureResult::Empty,
    );
    app.process_lsp_events();
    assert_eq!(
        app.ui.language_completion.as_ref().unwrap().items[0].label,
        "available"
    );
    assert!(!app.ui.notification_error);
}

#[test]
fn null_projection_results_clear_previous_ranges_and_commands_succeed_quietly() {
    use crate::language::lsp::*;
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("highlights.rs");
    app.state
        .open_text(TextBuffer::from_text("symbol"), Some(path.clone()))
        .unwrap();
    let uri = file_uri(&path);
    app.present_lsp_result(
        "server",
        1,
        "textDocument/documentHighlight",
        &uri,
        LspFeatureResult::Ranges(vec![LspRange {
            start: LspPosition {
                line: 0,
                character: 0,
            },
            end: LspPosition {
                line: 0,
                character: 6,
            },
        }]),
    );
    assert_eq!(app.ui.lsp_highlight_spans.len(), 1);
    for method in [
        "textDocument/semanticTokens/full",
        "textDocument/semanticTokens/full/delta",
    ] {
        app.ui.lsp_semantic_spans = app.ui.lsp_highlight_spans.clone();
        app.present_lsp_result("server", 2, method, &uri, LspFeatureResult::Empty);
        assert!(app.ui.lsp_semantic_spans.is_empty(), "{method}");
    }
    app.present_lsp_result(
        "server",
        2,
        "textDocument/documentHighlight",
        &uri,
        LspFeatureResult::Empty,
    );
    assert!(app.ui.lsp_highlight_spans.is_empty());
    app.notify_message("keep this".into(), false);
    app.present_lsp_result(
        "server",
        3,
        "workspace/executeCommand",
        &uri,
        LspFeatureResult::Empty,
    );
    assert_eq!(app.ui.notification.as_deref(), Some("keep this"));
    assert!(!app.ui.notification_error);
}

#[test]
fn a_format_replacing_the_whole_file_keeps_the_cursor_on_its_line() {
    use crate::language::lsp::LspDocumentEdit;
    use crate::language::lsp::LspPosition;
    use crate::language::lsp::LspRange;
    use crate::language::lsp::LspTextEdit;
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("whole.py");
    let source = "x  =  1\ny  =  2\nz  =  3\n";
    std::fs::write(&path, source).unwrap();
    let (buffer, view) = app
        .state
        .open_text(
            crate::editor::text::TextBuffer::from_text(source),
            Some(path.clone()),
        )
        .unwrap();
    app.set_dashboard_visibility(false);
    app.reconcile_editor_windows();
    app.state.views[view].cursor = crate::editor::text::ByteOffset(8);
    let transport = crate::app::language::tests::fixture_owned_lsp(&mut app, "formatter", buffer);
    app.present_lsp_result_owned(
        "formatter",
        1,
        "textDocument/formatting",
        &file_uri(&path),
        LspFeatureResult::WorkspaceEdit(LspWorkspaceEdit {
            resources: Vec::new(),
            documents: vec![LspDocumentEdit {
                uri: String::new(),
                version: None,
                edits: vec![LspTextEdit {
                    range: LspRange {
                        start: LspPosition {
                            line: 0,
                            character: 0,
                        },
                        end: LspPosition {
                            line: 3,
                            character: 0,
                        },
                    },
                    new_text: "x = 1\ny = 2\nz = 3\n".into(),
                }],
            }],
        }),
        Some(transport.context()),
    );
    let text = &app.state.buffers[buffer].text;
    assert_eq!(text.to_string(), "x = 1\ny = 2\nz = 3\n");
    assert_eq!(text.byte_to_line(app.state.views[view].cursor).unwrap(), 1);
}

#[test]
fn a_save_still_happens_when_the_formatter_has_nothing_fails_or_is_slow() {
    let (_nothing_dirs, mut app, _, path, uri) = app_waiting_to_save_formatted("nothing.txt");
    app.present_lsp_result(
        "formatter",
        1,
        "textDocument/formatting",
        &uri,
        crate::language::lsp::LspFeatureResult::Empty,
    );
    assert!(app.format_on_save.is_empty());
    crate::app::tests::wait_vfs(&mut app);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "a  b\n");
    assert!(!app.state.buffers[app.state.active_buffer_id().unwrap()].dirty);

    let (_app_dirs, mut app, buffer, path, _) = app_waiting_to_save_formatted("failed.txt");
    app.handle_lsp_request_failure(
        "formatter".into(),
        1,
        "textDocument/formatting".into(),
        "formatter crashed".into(),
    );
    assert!(app.format_on_save.is_empty());
    crate::app::tests::wait_vfs(&mut app);
    assert!(!app.state.buffers[buffer].dirty);

    assert_eq!(std::fs::read_to_string(path).unwrap(), "a  b\n");

    let (_app_dirs, mut app, buffer, path, _) = app_waiting_to_save_formatted("slow.txt");
    app.process_format_on_save_deadline();
    assert!(!app.format_on_save.is_empty());
    app.format_on_save.get_mut(&buffer).unwrap().deadline = std::time::Instant::now();
    app.process_format_on_save_deadline();
    assert!(app.format_on_save.is_empty());
    crate::app::tests::wait_vfs(&mut app);
    assert!(!app.state.buffers[buffer].dirty);
    assert_eq!(std::fs::read_to_string(path).unwrap(), "a  b\n");
}

#[cfg(unix)]
#[test]
fn formatting_saves_using_the_same_managed_tool_run_in_turn() {
    let (_app_dirs, mut app, first, first_path, _) =
        app_waiting_to_save_formatted("first-managed.txt");
    let mut fixture = app.configuration.fixture_snapshot();
    fixture.settings.tasks.insert(
        "serial-formatter".into(),
        crate::config::TaskConfig {
            kind: crate::config::TaskKind::Formatter,
            executable: "/bin/sh".into(),
            arguments: vec!["-c".into(), "tr -s ' '".into()],
            cwd: None,
            environment: BTreeMap::new(),
            dependencies: Vec::new(),
            timeout_ms: Some(2000),
            stdin: true,
            matcher: None,
        },
    );
    app.configuration.install_fixture(fixture);
    prepare_trust_identity(&mut app);
    for root in app.workspace.roots().to_vec() {
        app.workspace.fixture_trust_identity(root.identity);
    }
    app.reconcile_workspace_trust();
    let pending = app.format_on_save.get_mut(&first).unwrap();
    pending.request = None;
    pending.formatter = Some("serial-formatter".into());
    app.tasks.fixture_formatter_result(
        "serial-formatter",
        first,
        b"a b\n",
        &app.state,
        &app.workspace,
        app.configuration.binding_revision(),
    );
    let second_path = app.state.workspace_root.join("second-managed.txt");
    fs::write(&second_path, "c  d\n").unwrap();
    let (second, _) = app
        .state
        .open_text(TextBuffer::from_text("c  d\n"), Some(second_path.clone()))
        .unwrap();
    app.state.set_buffer_dirty(second, true);
    app.format_on_save.insert(
        second,
        crate::app::FormatOnSave {
            authority: crate::editor::CommandAuthority::Host,
            request: None,
            buffer: second,
            source: app.state.buffers[second].text.source_version(),
            path: Some(second_path.clone()),
            formatter: Some("serial-formatter".into()),
            formatter_refusal: None,
            formatter_ran: false,
            started: false,
            quit_after: false,
            deadline: Instant::now(),
        },
    );
    app.process_format_on_save_deadline();
    assert!(!app.format_on_save[&second].started);
    app.process_job_events();
    app.process_format_on_save_deadline();
    assert!(app.format_on_save[&second].started);
    let deadline = Instant::now() + Duration::from_secs(20);
    while !app.format_on_save.is_empty() {
        app.process_execution_preflight();
        app.process_job_events();
        assert!(Instant::now() < deadline, "{:?}", app.ui.notification);
        thread::sleep(Duration::from_millis(2));
    }
    wait_vfs(&mut app);
    assert_eq!(fs::read_to_string(first_path).unwrap(), "a b\n");
    assert_eq!(fs::read_to_string(second_path).unwrap(), "c d\n");
    assert!(!app.state.buffers[first].dirty);
    assert!(!app.state.buffers[second].dirty);
}

#[test]
fn a_timed_out_managed_formatting_save_discards_already_buffered_results() {
    let (_app_dirs, mut app, buffer, path, _) = app_waiting_to_save_formatted("slow-managed.txt");
    let pending = app.format_on_save.get_mut(&buffer).unwrap();
    pending.request = None;
    pending.formatter = Some("slow-formatter".into());
    pending.deadline = Instant::now();
    app.tasks.fixture_formatter_result(
        "slow-formatter",
        buffer,
        b"late formatted text\n",
        &app.state,
        &app.workspace,
        app.configuration.binding_revision(),
    );
    app.process_format_on_save_deadline();
    assert!(app.format_on_save.is_empty());
    wait_vfs(&mut app);
    app.process_job_events();
    assert_eq!(fs::read_to_string(path).unwrap(), "a  b\n");
    assert_eq!(app.state.buffers[buffer].text.to_string(), "a  b\n");
    assert!(!app.state.buffers[buffer].dirty);
}

#[test]
fn loading_a_session_refuses_to_replace_unsaved_work() {
    let (_app_dirs, mut app, buffer, ..) = app_waiting_to_save_formatted("unsaved.txt");
    app.load_session_on_request();
    assert!(!app.session_load_requested);
    assert!(app.state.buffers.contains_key(buffer));
    assert!(app.state.buffers[buffer].dirty);
}

#[test]
fn managed_formatter_keeps_cursor_and_selection_on_code_after_inserted_punctuation() {
    let (_app_dirs, mut app) = app();
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text("foo()\nbar()\n"), None)
        .unwrap();
    app.state.views[view].cursor = ByteOffset(6);
    app.state.views[view].selection = Some(crate::editor::Selection {
        anchor: ByteOffset(0),
        head: ByteOffset(6),
        kind: crate::editor::SelectionKind::Character,
    });
    app.state.views[view].mode = crate::editor::EditorMode::VisualChar;
    app.tasks.fixture_formatter_result(
        "punctuation",
        buffer,
        b"foo();\nbar()\n",
        &app.state,
        &app.workspace,
        app.configuration.binding_revision(),
    );
    app.process_job_events();
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "foo();\nbar()\n"
    );
    assert_eq!(app.state.views[view].cursor, ByteOffset(7));
    assert_eq!(app.state.views[view].selection.unwrap().head, ByteOffset(7));
}

#[test]
fn debugger_file_locations_use_utf16_columns_for_open_and_unopened_files() {
    for open in [false, true] {
        let (_app_dirs, mut app) = app();
        let path = app.state.workspace_root.join("unicode.rs");
        fs::write(&path, "é😀x\n").unwrap();
        if open {
            app.state
                .open_text(TextBuffer::from_text("é😀x\n"), Some(path.clone()))
                .unwrap();
        }
        app.set_dashboard_visibility(false);
        app.navigate_debug_location(crate::app::debugger::DebugLocation {
            path: path.clone(),
            line: 1,
            column: 4,
        });
        wait_vfs(&mut app);
        let view = &app.state.views[app.state.active_view().unwrap()];
        assert_eq!(app.state.buffers[view.buffer].path.as_ref(), Some(&path));
        assert_eq!(view.cursor, ByteOffset(6));
    }
}

#[test]
fn pending_debugger_file_navigation_does_not_interrupt_a_new_prompt() {
    let (_app_dirs, mut app) = app();
    let (_, view) = app
        .state
        .open_text(TextBuffer::from_text("keep editing"), None)
        .unwrap();
    let path = app.state.workspace_root.join("debug-target.rs");
    fs::write(&path, "é😀x\n").unwrap();
    app.set_dashboard_visibility(false);
    app.navigate_debug_location(crate::app::debugger::DebugLocation {
        path,
        line: 1,
        column: 4,
    });
    app.open_prompt(crate::ui::PromptKind::Command, "keep draft".into());
    wait_vfs(&mut app);
    assert_eq!(app.state.active_view(), Some(view));
    assert_eq!(
        app.state.buffers[app.state.views[view].buffer]
            .text
            .to_string(),
        "keep editing"
    );
    assert_eq!(app.input.prompt().unwrap().input, "keep draft");
}

#[test]
fn formatter_cursor_restoration_keeps_the_visual_head_synchronized() {
    let (_app_dirs, mut app) = app();
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text("a   bé\n"), None)
        .unwrap();
    app.state.views[view].cursor = ByteOffset(4);
    app.state.views[view].selection = Some(crate::editor::Selection {
        anchor: ByteOffset(0),
        head: ByteOffset(4),
        kind: crate::editor::SelectionKind::Character,
    });
    app.state.views[view].mode = crate::editor::EditorMode::VisualChar;
    let positions = app.view_positions(|_| true);
    app.state.buffers[buffer]
        .text
        .restore_text("a bé\n")
        .unwrap();
    app.state.views[view].cursor = ByteOffset(6);
    app.state.views[view].selection.as_mut().unwrap().head = ByteOffset(6);
    app.restore_view_positions(positions);
    assert_eq!(app.state.views[view].cursor.get(), 2);
    assert_eq!(
        app.state.views[view].selection.unwrap().head,
        app.state.views[view].cursor
    );
}

#[test]
fn formatter_code_changes_keep_the_cursor_mapped_by_the_edits() {
    let (_app_dirs, mut app) = app();
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text("foo()\nbar()\n"), None)
        .unwrap();
    app.state.views[view].cursor = ByteOffset(6);
    let positions = app.view_positions(|_| true);
    let revision = app.state.buffers[buffer].text.revision();
    let transaction = crate::editor::EditorTransaction::new(app.transaction_id()).with_operation(
        crate::editor::EditorOperation::ApplyEdits {
            buffer,
            edits: crate::editor::text::TextEditSet::new(
                revision,
                vec![
                    crate::editor::text::TextEdit::new(ByteRange::empty(ByteOffset(5)), ";"),
                    crate::editor::text::TextEdit::new(ByteRange::empty(ByteOffset(11)), ";"),
                ],
            ),
        },
    );
    app.state.apply_transaction(&transaction).unwrap();
    app.restore_view_positions(positions);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "foo();\nbar();\n"
    );
    assert_eq!(app.state.views[view].cursor, ByteOffset(7));
}

#[test]
fn obsolete_formatting_failures_do_not_finish_a_newer_save() {
    let (_app_dirs, mut app, buffer, ..) = app_waiting_to_save_formatted("newer-save.txt");
    app.format_on_save.get_mut(&buffer).unwrap().request = Some(("formatter".into(), 2));
    app.handle_lsp_request_failure(
        "formatter".into(),
        1,
        "textDocument/formatting".into(),
        "old failure".into(),
    );
    assert!(!app.format_on_save.is_empty());
    assert!(app.state.buffers[buffer].dirty);
}

#[test]
fn formatting_save_finishes_its_original_buffer_after_focus_changes() {
    let (_app_dirs, mut app, buffer, path, ..) =
        app_waiting_to_save_formatted("save-in-background.txt");
    app.state
        .open_text(TextBuffer::from_text("other"), None)
        .unwrap();
    let other = app.state.active_buffer_id();
    app.finish_format_on_save(buffer);
    crate::app::tests::wait_vfs(&mut app);
    assert!(!app.state.buffers[buffer].dirty);
    assert_eq!(fs::read_to_string(path).unwrap(), "a  b\n");
    assert_eq!(app.state.active_buffer_id(), other);
}

#[test]
fn delayed_lsp_navigation_loads_without_stealing_the_same_pane() {
    use crate::language::lsp::LspLocation;
    use crate::language::lsp::LspPosition;
    use crate::language::lsp::LspRange;
    let (_app_dirs, mut app) = app();
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text("first"), None)
        .unwrap();
    let path = app.state.workspace_root.join("definition.txt");
    fs::write(&path, "definition").unwrap();
    app.navigate_lsp_location_encoded(
        &LspLocation {
            uri: file_uri(&path),
            range: LspRange {
                start: LspPosition {
                    line: 0,
                    character: 0,
                },
                end: LspPosition {
                    line: 0,
                    character: 0,
                },
            },
        },
        crate::editor::text::PositionEncoding::Utf16,
    );
    app.state.views[view].cursor = ByteOffset(1);
    crate::app::tests::wait_vfs(&mut app);
    assert_eq!(app.state.active_view(), Some(view));
    assert_eq!(app.state.active_buffer_id(), Some(buffer));
    assert_eq!(app.state.views[view].cursor, ByteOffset(1));
    assert!(
        app.state
            .buffers
            .values()
            .any(|buffer| buffer.path.as_ref() == Some(&path))
    );
}

#[test]
fn lsp_fold_toggle_uses_the_innermost_fold_and_moves_out_of_hidden_text() {
    let (_app_dirs, mut app) = app();
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text("outer\ninner\nbody\nend\ntail"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    app.state.views[view].cursor = ByteOffset(13);
    app.ui.lsp_folds = vec![
        UiFold {
            view,
            start_line: 0,
            end_line: 4,
            collapsed: false,
        },
        UiFold {
            view,
            start_line: 1,
            end_line: 3,
            collapsed: false,
        },
    ];
    app.invoke_mapped_command("mode.visual_char");
    assert!(app.state.views[view].selection.is_some());
    app.process_effect(AppEffect::LspFoldToggle);
    assert!(!app.ui.lsp_folds[0].collapsed);
    assert!(app.ui.lsp_folds[1].collapsed);
    assert_eq!(app.state.views[view].cursor, ByteOffset(6));
    assert!(app.state.views[view].selection.is_none());
    let mode_after_fold = app.state.views[view].mode;
    app.handle_configured_key(KeyEvent::character('d'));
    assert!(!app.ui.notification_error);
    assert_eq!(mode_after_fold, crate::editor::EditorMode::Normal);
    assert_eq!(
        app.state.views[view].mode,
        crate::editor::EditorMode::OperatorPending
    );
    app.handle_configured_key(KeyEvent::character('l'));
    assert!(!app.ui.notification_error);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "outer\nnner\nbody\nend\ntail"
    );
    app.process_effect(AppEffect::LspFoldToggle);
    assert!(!app.ui.lsp_folds[1].collapsed);
}

#[test]
fn lsp_selection_expands_parents_and_preserves_exclusive_range_ends() {
    let (_app_dirs, mut app) = app();
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text("abc def;"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    app.state.views[view].cursor = ByteOffset(5);
    app.language.install_selection_ranges(vec![
        ByteRange::new(ByteOffset(4), ByteOffset(7)).unwrap(),
        ByteRange::new(ByteOffset(0), ByteOffset(7)).unwrap(),
    ]);
    app.process_effect(AppEffect::LspSelectionExpand);
    assert_eq!(app.state.views[view].selection.unwrap().head, ByteOffset(6));
    app.process_effect(AppEffect::LspSelectionExpand);
    assert_eq!(
        app.state.views[view].selection.unwrap().anchor,
        ByteOffset(0)
    );
    app.handle_configured_key(KeyEvent::character('d'));
    assert_eq!(app.state.buffers[buffer].text.to_string(), ";");
}

#[test]
fn location_picker_keeps_utf8_positions_after_server_capabilities_disappear() {
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("encoded.rs");
    let (_, view) = app
        .state
        .open_text(TextBuffer::from_text("é def"), Some(path.clone()))
        .unwrap();
    app.set_dashboard_visibility(false);
    app.open_lsp_locations_picker(
        vec![crate::language::lsp::LspLocation {
            uri: crate::language::lsp::file_uri(&path),
            range: crate::language::lsp::LspRange {
                start: crate::language::lsp::LspPosition {
                    line: 0,
                    character: 3,
                },
                end: crate::language::lsp::LspPosition {
                    line: 0,
                    character: 6,
                },
            },
        }],
        crate::editor::text::PositionEncoding::Utf8,
    );
    app.accept_picker();
    assert_eq!(app.state.views[view].cursor, ByteOffset(3));
}

#[test]
fn an_unrelated_formatter_cannot_release_a_pending_save() {
    let (_app_dirs, mut app, pending_buffer, path, _) = app_waiting_to_save_formatted("pending.rs");
    app.format_on_save
        .get_mut(&pending_buffer)
        .unwrap()
        .formatter = Some("wanted".into());
    let (other, _) = app
        .state
        .open_text(TextBuffer::from_text("other"), None)
        .unwrap();
    app.tasks.fixture_formatter_result(
        "unrelated",
        other,
        b"other formatted",
        &app.state,
        &app.workspace,
        app.configuration.binding_revision(),
    );
    app.process_job_events();
    assert!(!app.format_on_save.is_empty());
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "previous disk contents\n"
    );
    app.tasks.fixture_formatter_result(
        "wanted",
        pending_buffer,
        b"a b\n",
        &app.state,
        &app.workspace,
        app.configuration.binding_revision(),
    );
    app.process_job_events();
    wait_vfs(&mut app);
    assert!(app.format_on_save.is_empty());
    assert_eq!(fs::read_to_string(path).unwrap(), "a b\n");
}

#[test]
fn leaving_the_last_snippet_stop_clears_its_selection() {
    let (_app_dirs, mut app) = app();
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text("foo"), None)
        .unwrap();
    let source = app.state.window_version();
    app.input.install_snippet(
        crate::app::language::snippets::SnippetDocument {
            editor: &source,
            buffer,
            text: &app.state.buffers[buffer].text,
            view: Some(view),
        },
        ByteOffset(0),
        crate::language::lsp::parse_snippet("${1:foo}", 1024)
            .unwrap()
            .tabstops,
    );
    app.select_snippet_current();
    assert!(app.state.views[view].selection.is_some());
    app.navigate_snippet(1);
    assert!(app.input.snippet_buffer().is_none());
    assert!(app.state.views[view].selection.is_none());
    assert_eq!(app.state.views[view].cursor, ByteOffset(3));
}

#[test]
fn auto_import_completion_keeps_snippet_tabstops_after_normalized_shifted_insertion() {
    use crate::language::lsp::LspCompletionItem;
    use crate::language::lsp::LspPosition;
    use crate::language::lsp::LspRange;
    use crate::language::lsp::LspTextEdit;
    for (snippet, expected, first, second) in [
        ("foo(${1:arg})$0", "use thing;\n\nfoo(arg)", "arg", None),
        (
            "foo(\r\n${1:arg})$0",
            "use thing;\n\nfoo(\narg)",
            "arg",
            None,
        ),
        (
            "${TM_SELECTED_TEXT:foo(${1:arg})}$0",
            "use thing;\n\nfoo(arg)",
            "arg",
            None,
        ),
        (
            "${TM_FILENAME:untitled} $TM_FILENAME ${1:a}\r\n${2:b}cd ${1/(.*)/${1:/upcase}/}$0",
            "use thing;\n\nsnippet.rs snippet.rs a\nbcd A",
            "a",
            Some("b"),
        ),
    ] {
        let (_app_dirs, mut app) = app();
        let path = app.state.workspace_root.join("snippet.rs");
        let (buffer, view) = app
            .state
            .open_text(TextBuffer::from_text("\nfoo"), Some(path))
            .unwrap();
        app.state.views[view].cursor = ByteOffset(4);
        app.state.views[view].mode = crate::editor::EditorMode::Insert;
        app.set_dashboard_visibility(false);
        let document = app.active_lsp_document().unwrap().1;
        app.language.fixture_completion_source(Some((
            1,
            crate::app::language::LspProjectionOwner {
                server: "fixture".into(),
                buffer,
                view,
                revision: app.state.buffers[buffer].text.revision(),
                text: app.state.buffers[buffer].text.source_version(),
                uri: document.uri(),
                language: document.language_id,
            },
        )));
        app.language
            .fixture_completion_items(vec![LspCompletionItem {
                label: "foo".into(),
                command: None,
                filter_text: None,
                sort_text: None,
                detail: String::new(),
                insert_text: String::new(),
                text_edit: Some(LspTextEdit {
                    range: LspRange {
                        start: LspPosition {
                            line: 1,
                            character: 0,
                        },
                        end: LspPosition {
                            line: 1,
                            character: 3,
                        },
                    },
                    new_text: snippet.into(),
                }),
                additional_edits: vec![LspTextEdit {
                    range: LspRange {
                        start: LspPosition {
                            line: 0,
                            character: 0,
                        },
                        end: LspPosition {
                            line: 0,
                            character: 0,
                        },
                    },
                    new_text: "use thing;\n".into(),
                }],
                kind: None,
                snippet: true,
                documentation: None,
                resolve_item: None,
                resolved: true,
            }]);
        app.ui.language_completion = Some(crate::ui::LanguageCompletionState {
            typed: 0,
            items: vec![crate::ui::CompletionItem {
                icon: None,
                color: None,
                label: "foo".into(),
                detail: String::new(),
            }],
            selected: 0,
            scroll: 0,
        });
        app.accept_lsp_completion();
        let text = app.state.buffers[buffer].text.to_string();
        assert_eq!(text, expected);
        assert_eq!(app.input.snippet_buffer(), Some(buffer));
        assert_eq!(
            app.state.views[view].selection.unwrap().anchor.get(),
            text.find(first).unwrap()
        );
        app.navigate_snippet(1);
        if let Some(second) = second {
            let selection = app.state.views[view].selection.unwrap();
            assert_eq!(&text[selection.anchor.get()..selection.head.get()], second);
            app.invoke_insert_text("X".into());
            assert_eq!(
                app.state.buffers[buffer].text.to_string(),
                expected.replace("bcd", "Xcd")
            );
            app.navigate_snippet(-1);
            app.invoke_insert_text("z".into());
            assert_eq!(
                app.state.buffers[buffer].text.to_string(),
                expected
                    .replace("bcd", "Xcd")
                    .replace(" a\n", " z\n")
                    .replace(" A", " Z"),
                "the transformed copy follows the first tabstop"
            );
        } else {
            assert!(app.state.views[view].selection.is_none());
        }
    }
}

#[test]
fn installed_language_server_autostarts_after_workspace_trust_is_exact() {
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("main.rs");
    app.state
        .open_text(
            crate::editor::text::TextBuffer::from_text("fn main() {}"),
            Some(path),
        )
        .unwrap();
    app.set_dashboard_visibility(false);
    app.tooling
        .fixture_retain(|entry| entry.definition.kind != crate::tools::ToolKind::Lsp);
    let false_executable = crate::tools::discover_executable("false").expect("false executable");
    app.tooling.fixture_insert(crate::tools::ToolEntry {
        definition: crate::tools::ToolDefinition {
            id: "automatic-rust".into(),
            name: "Automatic Rust".into(),
            kind: crate::tools::ToolKind::Lsp,
            languages: vec!["rust".into()],
            executable: false_executable.display().to_string(),
            version: None,
            release: None,
            launch_args: Vec::new(),
            format_arguments: Vec::new(),
            probe_args: Vec::new(),
            debug_program_policy: crate::tools::DebugProgramPolicy::default(),
            project_root_markers: vec!["Cargo.toml".into()],
            project_root_strategy: crate::files::ProjectRootStrategy::Cargo,
            install: None,
            pins: Vec::new(),
        },
        status: crate::tools::ToolStatus::Installed(false_executable),
    });

    app.sync_lsp_document();
    assert!(!app.language.project_pending());
    assert!(!app.ui.notification_error);

    prepare_trust_identity(&mut app);
    for root in app.workspace.roots().to_vec() {
        app.workspace.fixture_trust_identity(root.identity.clone());
    }
    app.reconcile_workspace_trust();
    let definition = app
        .tooling
        .entries()
        .iter()
        .find(|entry| entry.definition.id == "automatic-rust")
        .unwrap()
        .definition
        .clone();
    app.tooling
        .fixture_retain(|entry| entry.definition.id != "automatic-rust");
    app.tooling.fixture_insert(crate::tools::ToolEntry {
        definition: definition.clone(),
        status: ToolStatus::Installing {
            phase: "queued".into(),
            completed: 0,
            total: None,
        },
    });
    app.sync_lsp_document();
    assert!(
        !app.language.project_pending(),
        "a queued runtime change blocks autostart"
    );
    app.start_lsp(Some("automatic-rust".into()));
    assert!(
        !app.language.project_pending(),
        "explicit startup cannot race runtime removal either"
    );
    assert!(
        app.ui.notification_error,
        "explicit startup explains why it was refused"
    );
    app.notify_message("Checking automatic startup".into(), false);
    app.tooling
        .fixture_retain(|entry| entry.definition.id != "automatic-rust");
    app.tooling.fixture_insert(crate::tools::ToolEntry {
        definition,
        status: ToolStatus::Installed(crate::tools::discover_executable("false").unwrap()),
    });
    app.sync_lsp_document();
    assert!(
        app.language.project_pending(),
        "trusting the workspace starts the server after its runtime change finishes"
    );
    assert_eq!(app.workspace.trust(), WorkspaceTrust::Trusted);

    // Switching languages during discovery must neither consume the next
    // document's observation nor repeatedly report a busy error on each frame.
    let mut python = app
        .tooling
        .entries()
        .iter()
        .find(|entry| entry.definition.id == "automatic-rust")
        .unwrap()
        .clone();
    python.definition.id = "automatic-python".into();
    python.definition.languages = vec!["python".into()];
    app.tooling.fixture_insert(python);
    let path = app.state.workspace_root.join("main.py");
    app.state
        .open_text(TextBuffer::from_text("print('hello')"), Some(path))
        .unwrap();
    for _ in 0..3 {
        app.sync_lsp_document();
        assert!(
            !app.ui.notification_error,
            "busy discovery is not an autostart error"
        );
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    while app.language.project_pending() {
        app.process_lsp_project_root();
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
    app.sync_lsp_document();
    assert!(
        app.language.launch_pending("automatic-python"),
        "the unchanged document retries after discovery finishes"
    );
}

#[test]
fn autostart_waits_for_other_languages_and_skips_servers_without_a_project_root() {
    let (_app_dirs, mut app) = app();
    fs::create_dir(app.state.workspace_root.join(".git")).unwrap();
    let template = app
        .tooling
        .entries()
        .iter()
        .find(|entry| entry.definition.id == "rust-analyzer")
        .unwrap()
        .definition
        .clone();
    app.tooling
        .fixture_retain(|entry| entry.definition.kind != ToolKind::Lsp);
    let executable = crate::tools::discover_executable("false").unwrap();
    for (id, languages, marker) in [
        ("rust", vec!["rust"], "Cargo.toml"),
        ("typescript", vec!["typescript"], "package.json"),
        ("tailwind", vec!["typescript", "html"], ".git"),
    ] {
        let mut definition = template.clone();
        definition.id = id.into();
        definition.languages = languages.into_iter().map(str::to_owned).collect();
        definition.executable = executable.display().to_string();
        definition.install = None;
        definition.project_root_markers = vec![marker.into()];
        definition.project_root_strategy = crate::files::ProjectRootStrategy::Marker;
        app.tooling.fixture_insert(crate::tools::ToolEntry {
            definition,
            status: ToolStatus::Installed(executable.clone()),
        });
    }
    prepare_trust_identity(&mut app);
    for root in app.workspace.roots().to_vec() {
        app.workspace.fixture_trust_identity(root.identity.clone());
    }
    app.reconcile_workspace_trust();
    let path = app.state.workspace_root.join("main.rs");
    app.state
        .open_text(TextBuffer::from_text("fn main() {}"), Some(path))
        .unwrap();
    app.sync_lsp_document();
    assert!(app.language.launch_pending("rust"));
    let path = app.state.workspace_root.join("main.ts");
    app.state
        .open_text(TextBuffer::from_text("let value = 1;"), Some(path.clone()))
        .unwrap();
    app.sync_lsp_document();
    assert!(!app.language.launch_pending("typescript"));
    let deadline = Instant::now() + Duration::from_secs(20);
    for expected in ["typescript", "tailwind"] {
        while app.language.project_pending() {
            app.process_lsp_project_root();
            assert!(Instant::now() < deadline, "root discovery timed out");
            thread::yield_now();
        }
        app.sync_lsp_document();
        assert!(
            app.language.launch_pending(expected),
            "next candidate {expected} must be attempted"
        );
    }
    while app.language.project_pending() {
        app.process_lsp_project_root();
        assert!(Instant::now() < deadline, "Tailwind discovery timed out");
        thread::yield_now();
    }
    assert!(app.language.project_root_missing(
        "typescript",
        &path,
        &app.workspace.version(),
        app.configuration.binding_revision()
    ));
    assert!(
        app.language
            .fixture_preflight_projects()
            .any(|(key, _)| key.contains("tailwind"))
    );
}

#[test]
fn a_server_the_user_stopped_stays_stopped_until_asked_for() {
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("main.rs");
    app.state
        .open_text(
            crate::editor::text::TextBuffer::from_text("fn main() {}"),
            Some(path),
        )
        .unwrap();
    app.set_dashboard_visibility(false);
    app.tooling
        .fixture_retain(|entry| entry.definition.kind != crate::tools::ToolKind::Lsp);
    let false_executable = crate::tools::discover_executable("false").expect("false executable");
    app.tooling.fixture_insert(crate::tools::ToolEntry {
        definition: crate::tools::ToolDefinition {
            id: "automatic-rust".into(),
            name: "Automatic Rust".into(),
            kind: crate::tools::ToolKind::Lsp,
            languages: vec!["rust".into()],
            executable: false_executable.display().to_string(),
            version: None,
            release: None,
            launch_args: Vec::new(),
            format_arguments: Vec::new(),
            probe_args: Vec::new(),
            debug_program_policy: crate::tools::DebugProgramPolicy::default(),
            project_root_markers: vec!["Cargo.toml".into()],
            project_root_strategy: crate::files::ProjectRootStrategy::Cargo,
            install: None,
            pins: Vec::new(),
        },
        status: crate::tools::ToolStatus::Installed(false_executable),
    });
    prepare_trust_identity(&mut app);
    for root in app.workspace.roots().to_vec() {
        app.workspace.fixture_trust_identity(root.identity.clone());
    }
    app.reconcile_workspace_trust();

    app.language.mark_stopped("automatic-rust");
    app.sync_lsp_document();
    assert!(
        !app.language.project_pending(),
        "a stopped server does not autostart"
    );

    app.language.clear_stopped("automatic-rust");
    app.sync_lsp_document();
    assert!(
        app.language.project_pending(),
        "starting it again allows autostart"
    );
}

#[test]
fn nested_marker_backed_project_gets_its_own_lsp_preflight_root() {
    let (_app_dirs, mut app) = app();
    let nested = app.state.workspace_root.join("nested");
    fs::create_dir_all(nested.join("src")).unwrap();
    fs::write(
        app.state.workspace_root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"nested\"]\n",
    )
    .unwrap();
    fs::write(
        nested.join("Cargo.toml"),
        "[package]\nname = \"nested\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let source = nested.join("src/main.rs");
    fs::write(&source, "fn main() {}\n").unwrap();
    let source = crate::files::canonicalize(source).unwrap();
    let nested = crate::files::canonicalize(nested).unwrap();
    app.state
        .open_text(TextBuffer::from_text("fn main() {}"), Some(source))
        .unwrap();
    app.tooling
        .fixture_retain(|entry| entry.definition.kind != ToolKind::Lsp);
    let false_executable = crate::tools::discover_executable("false").expect("false executable");
    app.tooling.fixture_insert(crate::tools::ToolEntry {
        definition: crate::tools::ToolDefinition {
            id: "nested-rust".into(),
            name: "Nested Rust".into(),
            kind: ToolKind::Lsp,
            languages: vec!["rust".into()],
            executable: false_executable.display().to_string(),
            version: None,
            release: None,
            launch_args: Vec::new(),
            format_arguments: Vec::new(),
            probe_args: Vec::new(),
            debug_program_policy: crate::tools::DebugProgramPolicy::default(),
            project_root_markers: vec!["Cargo.toml".into()],
            project_root_strategy: crate::files::ProjectRootStrategy::Cargo,
            install: None,
            pins: Vec::new(),
        },
        status: ToolStatus::Installed(false_executable),
    });
    prepare_trust_identity(&mut app);
    for root in app.workspace.roots().to_vec() {
        app.workspace.fixture_trust_identity(root.identity.clone());
    }
    app.reconcile_workspace_trust();
    app.start_lsp(Some("nested-rust".into()));
    let deadline = Instant::now() + Duration::from_secs(20);
    while app.language.project_pending() {
        app.process_lsp_project_root();
        assert!(
            Instant::now() < deadline,
            "project-root resolution timed out"
        );
        thread::yield_now();
    }
    let action = app
        .language
        .fixture_preflight_projects()
        .next()
        .expect("nested project must queue an LSP preflight");
    assert_eq!(action.1, &nested);
    let expected_key = crate::language::lsp::LspSessionKey {
        root_id: app.workspace.active_root().expect("root").0,
        project_root: nested.clone(),
        server_id: "nested-rust".into(),
    }
    .transport_key();
    assert_eq!(action.0, &expected_key);
    while app.pending_preflight_count() != 0 {
        app.process_execution_preflight();
        assert!(Instant::now() < deadline, "LSP startup timed out");
        thread::yield_now();
    }
    let registered = app
        .language
        .sessions()
        .get(&expected_key)
        .expect("actual transport-accepted session");
    assert_eq!(registered.root_path, nested);
    assert!(
        registered
            .documents
            .contains_key(&app.state.active_buffer_id().unwrap())
    );
    app.show_lsp_sessions();
    let item = app.search.picker().unwrap().selected_item().unwrap();
    assert!(item.detail.starts_with("nested ·"));
    assert_eq!(item.source, nested.display().to_string());
    assert!(app.language.capabilities().is_none()); // `false` is not an initialized language server.
    // Synthetic Running publication over the actual accepted transport: idle
    // document sync must not start a fresh completion request every frame.
    app.language.running(
        &expected_key,
        crate::language::lsp::LspCapabilities::default(),
    );
    app.refresh_lsp_projection_owner();
    let request_id = app.language.request_id();
    app.present_lsp_result(
        &expected_key,
        request_id,
        "textDocument/completion",
        "",
        crate::language::lsp::LspFeatureResult::Completion {
            incomplete: false,
            items: vec![crate::language::lsp::LspCompletionItem {
                label: "main".into(),
                filter_text: None,
                sort_text: None,
                detail: String::new(),
                command: None,
                insert_text: "main".into(),
                text_edit: None,
                additional_edits: Vec::new(),
                kind: None,
                snippet: false,
                documentation: None,
                resolve_item: None,
                resolved: false,
            }],
        },
    );
    for _ in 0..3 {
        app.sync_lsp_document();
    }
    assert_eq!(
        app.language.request_id(),
        request_id,
        "idle frames restarted completion"
    );
    assert!(app.ui.language_completion.is_some());
    let (buffer, document) = app.active_lsp_document().unwrap();
    let source = app.state.buffers[buffer].text.source_version();
    assert!(matches!(
        app.language
            .sync_owned("foreign", document.clone(), (buffer, source.clone())),
        Err(crate::language::lsp::LspError::NotRunning(_))
    ));
    assert!(!app.language.synced("foreign", buffer, &source));
    app.language.stop(&expected_key).unwrap();
    app.language.invalidate_document(&expected_key, buffer);
    assert!(matches!(
        app.language
            .sync_owned(&expected_key, document, (buffer, source.clone())),
        Err(crate::language::lsp::LspError::NotRunning(_))
    ));
    assert!(!app.language.synced(&expected_key, buffer, &source));
}

#[test]
fn nested_marker_backed_project_gets_its_own_dap_preflight_root() {
    let (_app_dirs, mut app) = app();
    let nested = app.state.workspace_root.join("nested-debug");
    fs::create_dir_all(nested.join("src")).unwrap();
    fs::write(
        app.state.workspace_root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"nested-debug\"]\n",
    )
    .unwrap();
    fs::write(
        nested.join("Cargo.toml"),
        "[package]\nname = \"nested-debug\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let source = nested.join("src/main.rs");
    fs::write(&source, "fn main() {}\n").unwrap();
    let source = crate::files::canonicalize(source).unwrap();
    let nested = crate::files::canonicalize(nested).unwrap();
    app.state
        .open_text(TextBuffer::from_text("fn main() {}"), Some(source.clone()))
        .unwrap();
    app.tooling
        .fixture_retain(|entry| entry.definition.kind != ToolKind::Dap);
    let false_executable = crate::tools::discover_executable("false").expect("false executable");
    app.tooling.fixture_insert(crate::tools::ToolEntry {
        definition: crate::tools::ToolDefinition {
            id: "nested-rust-dap".into(),
            name: "Nested Rust DAP".into(),
            kind: ToolKind::Dap,
            languages: vec!["rust".into()],
            executable: false_executable.display().to_string(),
            version: None,
            release: None,
            launch_args: Vec::new(),
            format_arguments: Vec::new(),
            probe_args: Vec::new(),
            debug_program_policy: crate::tools::DebugProgramPolicy::default(),
            project_root_markers: vec!["Cargo.toml".into()],
            project_root_strategy: crate::files::ProjectRootStrategy::Cargo,
            install: None,
            pins: Vec::new(),
        },
        status: ToolStatus::Installed(false_executable),
    });
    prepare_trust_identity(&mut app);
    for root in app.workspace.roots().to_vec() {
        app.workspace.fixture_trust_identity(root.identity.clone());
    }
    app.reconcile_workspace_trust();
    app.start_dap(Some("nested-rust-dap".into()), Some(source.clone()));
    let deadline = Instant::now() + Duration::from_secs(20);
    while app.debugger_session.debug_discovering() {
        app.process_dap_project_root();
        assert!(
            Instant::now() < deadline,
            "DAP project-root resolution timed out"
        );
        thread::yield_now();
    }
    let action = app
        .debugger_session
        .debug_preflight_paths()
        .expect("nested project must queue a DAP preflight");
    assert_eq!(action.0, &nested);
    assert_eq!(action.1, &source);
}

#[test]
fn untrusted_workspace_blocks_project_local_language_server_launch() {
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("main.rs");
    app.state
        .open_text(
            crate::editor::text::TextBuffer::from_text("fn main() {}"),
            Some(path),
        )
        .unwrap();
    // Windows only runs files with an executable extension.
    let server = if cfg!(windows) {
        "bin/server.exe"
    } else {
        "bin/server"
    };
    fs::create_dir_all(app.state.workspace_root.join("bin")).expect("server bin");
    fs::write(app.state.workspace_root.join(server), b"not executable")
        .expect("project-local server");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            app.state.workspace_root.join(server),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
    }
    app.tooling.fixture_insert(crate::tools::ToolEntry {
        definition: crate::tools::ToolDefinition {
            id: "project-local".into(),
            name: "Project local".into(),
            kind: crate::tools::ToolKind::Lsp,
            languages: vec!["rust".into()],
            executable: app.state.workspace_root.join(server).display().to_string(),
            version: None,
            release: None,
            launch_args: Vec::new(),
            format_arguments: Vec::new(),
            probe_args: Vec::new(),
            debug_program_policy: crate::tools::DebugProgramPolicy::default(),
            project_root_markers: vec!["Cargo.toml".into()],
            project_root_strategy: crate::files::ProjectRootStrategy::Cargo,
            install: None,
            pins: Vec::new(),
        },
        status: crate::tools::ToolStatus::Installed(app.state.workspace_root.join(server)),
    });
    app.start_lsp(Some("project-local".into()));
    assert!(app.language.active().is_none());
    assert!(!app.language.project_pending());
    assert!(app.ui.notification_error);
    assert!(
        app.ui
            .notification
            .as_deref()
            .unwrap()
            .contains("Project tools are blocked")
    );
    prepare_trust_identity(&mut app);
    for root in app.workspace.roots().to_vec() {
        app.workspace.fixture_trust_identity(root.identity.clone());
    }
    app.reconcile_workspace_trust();
    fs::write(
        app.state.workspace_root.join("Cargo.toml"),
        "[package]\nname = \"project-local\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            app.state.workspace_root.join("bin/server"),
            fs::Permissions::from_mode(0o600),
        )
        .unwrap();
    }
    // Windows has no execute bit; a missing server fails the same launch check.
    #[cfg(windows)]
    fs::remove_file(app.state.workspace_root.join(server)).unwrap();
    app.start_lsp(Some("project-local".into()));
    let deadline = Instant::now() + Duration::from_secs(10);
    while app.language.project_pending() && Instant::now() < deadline {
        app.process_lsp_project_root();
        thread::sleep(Duration::from_millis(5));
    }
    while app.pending_preflight_count() != 0 && Instant::now() < deadline {
        app.process_execution_preflight();
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        app.language.active().is_none()
            && app.ui.notification_error
            && app
                .ui
                .notification
                .as_deref()
                .is_some_and(|message| !message.is_empty())
    );
}

#[test]
fn generic_picker_filters_and_invokes_registry_commands() {
    let (_app_dirs, mut app) = app();
    app.open_builtin_picker(crate::app::commands::PickerKind::Commands);
    assert!(
        app.ui
            .picker
            .as_ref()
            .is_some_and(|picker| !picker.rows.is_empty())
    );
    app.picker_insert("show health");
    let picker = app.ui.picker.as_ref().expect("picker");
    assert!(picker.rows.iter().any(|row| {
        format!("{} {}", row.label, row.detail)
            .to_lowercase()
            .contains("health")
    }));
    app.accept_picker();
    assert!(app.ui.picker.is_none());
    assert!(
        app.ui
            .notification
            .as_deref()
            .is_some_and(|message| message.contains("Dusty status"))
    );
}

#[test]
fn workspace_edit_preparation_retries_unopened_files_after_queue_backpressure() {
    use crate::language::lsp::LspDocumentEdit;
    use crate::language::lsp::LspPosition;
    use crate::language::lsp::LspRange;
    use crate::language::lsp::LspTextEdit;
    let (_app_dirs, mut app) = app();
    let paths = (0..17)
        .map(|index| app.state.workspace_root.join(format!("file-{index}.rs")))
        .collect::<Vec<_>>();
    for path in &paths {
        fs::write(path, "old").unwrap();
    }
    app.begin_workspace_proposal(
        "many unopened files".into(),
        LspWorkspaceEdit {
            documents: paths
                .iter()
                .map(|path| LspDocumentEdit {
                    uri: crate::language::lsp::file_uri(path),
                    version: None,
                    edits: vec![LspTextEdit {
                        range: LspRange {
                            start: LspPosition {
                                line: 0,
                                character: 0,
                            },
                            end: LspPosition {
                                line: 0,
                                character: 3,
                            },
                        },
                        new_text: "new".into(),
                    }],
                })
                .collect(),
            resources: Vec::new(),
        },
        None,
        PositionEncoding::Utf16,
    );
    assert!(app.workspace_edits.preparing());
    assert_eq!(app.documents.pending_count(), 8);
    wait_vfs(&mut app);
    assert!(!app.workspace_edits.preparing());
    assert_eq!(
        app.workspace_edits.proposal().unwrap().files.len(),
        paths.len()
    );
    app.accept_workspace_proposal();
    wait_workspace_approval(&mut app);
    for path in &paths {
        let (_, buffer) = app
            .state
            .buffers
            .iter()
            .find(|(_, buffer)| buffer.path.as_ref() == Some(path))
            .unwrap();
        assert_eq!(buffer.text.to_string(), "new");
        assert!(buffer.dirty);
        assert_eq!(fs::read_to_string(path).unwrap(), "old");
    }
}

#[test]
fn staged_workspace_resources_survive_queue_backpressure_and_can_be_retried() {
    use crate::language::lsp::LspResourceOperation;
    let (_app_dirs, mut app) = app();
    let paths = (0..9)
        .map(|index| {
            (
                app.state.workspace_root.join(format!("old-{index}")),
                app.state.workspace_root.join(format!("new-{index}")),
            )
        })
        .collect::<Vec<_>>();
    // Independent previews can accumulate more resources than one submitted batch.
    for (source, target) in &paths {
        fs::write(source, "resource").unwrap();
        app.begin_workspace_proposal(
            "rename".into(),
            LspWorkspaceEdit {
                documents: Vec::new(),
                resources: vec![LspResourceOperation::Rename {
                    old_uri: crate::language::lsp::file_uri(source),
                    new_uri: crate::language::lsp::file_uri(target),
                    overwrite: false,
                    ignore_if_exists: false,
                }],
            },
            None,
            PositionEncoding::Utf16,
        );
        wait_vfs(&mut app);
        assert!(app.workspace_edits.proposal().is_some());
        app.accept_workspace_proposal();
    }
    app.process_effect(AppEffect::WorkspaceResourceApply);
    assert_eq!(app.documents.pending_count(), 8);
    wait_vfs(&mut app);
    for (source, target) in &paths[..8] {
        assert!(!source.exists());
        assert_eq!(fs::read_to_string(target).unwrap(), "resource");
    }
    assert!(paths[8].0.exists() && !paths[8].1.exists());
    app.process_effect(AppEffect::WorkspaceResourceApply);
    assert_eq!(app.documents.pending_count(), 1);
    wait_vfs(&mut app);
    assert!(!paths[8].0.exists());
    assert_eq!(fs::read_to_string(&paths[8].1).unwrap(), "resource");
    app.process_effect(AppEffect::WorkspaceResourceApply);
    assert_eq!(app.documents.pending_count(), 0);
}

#[test]
fn unopened_multifile_workspace_edit_previews_then_applies_only_to_editor_buffers() {
    let (_app_dirs, mut app) = app();
    let first = app.state.workspace_root.join("first.rs");
    let second = app.state.workspace_root.join("second.rs");
    fs::write(&first, "abc").expect("first");
    fs::write(&second, "xyz").expect("second");
    let first = crate::files::canonicalize(first).expect("canonical first");
    let second = crate::files::canonicalize(second).expect("canonical second");
    let (first_buffer, _) = app
        .state
        .open_text(
            crate::editor::text::TextBuffer::from_bytes(b"abc").expect("text"),
            Some(first.clone()),
        )
        .unwrap();
    let range = |start, end| crate::language::lsp::LspRange {
        start: crate::language::lsp::LspPosition {
            line: 0,
            character: start,
        },
        end: crate::language::lsp::LspPosition {
            line: 0,
            character: end,
        },
    };
    let edit = crate::language::lsp::LspWorkspaceEdit {
        documents: vec![
            crate::language::lsp::LspDocumentEdit {
                uri: crate::language::lsp::file_uri(&first),
                version: Some(0),
                edits: vec![crate::language::lsp::LspTextEdit {
                    range: range(1, 2),
                    new_text: "B".into(),
                }],
            },
            crate::language::lsp::LspDocumentEdit {
                uri: crate::language::lsp::file_uri(&second),
                version: None,
                edits: vec![crate::language::lsp::LspTextEdit {
                    range: range(1, 2),
                    new_text: "Y".into(),
                }],
            },
        ],
        resources: Vec::new(),
    };
    app.begin_workspace_proposal(
        "rename preview".into(),
        edit,
        None,
        crate::editor::text::PositionEncoding::Utf16,
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    while app.workspace_edits.proposal().is_none() && Instant::now() < deadline {
        app.process_vfs_results();
        thread::sleep(Duration::from_millis(5));
    }
    assert!(app.workspace_edits.proposal().is_some());
    assert_eq!(app.state.buffers[first_buffer].text.to_string(), "abc");
    assert_eq!(fs::read_to_string(&second).expect("disk"), "xyz");
    app.accept_workspace_proposal();
    wait_workspace_approval(&mut app);
    assert_eq!(app.state.buffers[first_buffer].text.to_string(), "aBc");
    let second_buffer = app
        .state
        .buffers
        .iter()
        .find(|(_, buffer)| buffer.path.as_ref() == Some(&second))
        .map(|(buffer, _)| buffer)
        .expect("hidden second buffer");
    assert_eq!(app.state.buffers[second_buffer].text.to_string(), "xYz");
    assert!(app.state.buffers[first_buffer].dirty && app.state.buffers[second_buffer].dirty);
    assert_eq!(fs::read_to_string(&second).expect("disk remains"), "xyz");

    let target = first.with_file_name("renamed.rs");
    let rename = || crate::language::lsp::LspWorkspaceEdit {
        documents: Vec::new(),
        resources: vec![crate::language::lsp::LspResourceOperation::Rename {
            old_uri: crate::language::lsp::file_uri(&first),
            new_uri: crate::language::lsp::file_uri(&target),
            overwrite: false,
            ignore_if_exists: false,
        }],
    };
    app.begin_workspace_proposal(
        "cancelled resource".into(),
        rename(),
        None,
        PositionEncoding::Utf16,
    );
    app.reject_workspace_proposal();
    app.begin_workspace_proposal("resource".into(), rename(), None, PositionEncoding::Utf16);
    wait_vfs(&mut app);
    assert!(app.workspace_edits.proposal().is_some());
    app.accept_workspace_proposal();
    app.process_effect(AppEffect::WorkspaceResourceApply);
    wait_vfs(&mut app);
    assert!(
        first.exists() && !target.exists(),
        "dirty resource source must not reach disk apply"
    );
    assert_eq!(app.state.buffers[first_buffer].path.as_ref(), Some(&first));
    app.start_save(false, None, false);
    wait_vfs(&mut app);
    assert!(!app.state.buffers[first_buffer].dirty);
    assert_eq!(fs::read_to_string(&first).unwrap(), "aBc");
    app.begin_workspace_proposal(
        "fresh resource".into(),
        rename(),
        None,
        PositionEncoding::Utf16,
    );
    wait_vfs(&mut app);
    assert!(app.workspace_edits.proposal().is_some());
    app.accept_workspace_proposal();
    app.apply_configuration_candidate(crate::config::load_bundled_config(), false)
        .unwrap();
    app.process_effect(AppEffect::WorkspaceResourceApply);
    wait_vfs(&mut app);
    assert!(
        first.exists() && !target.exists(),
        "configuration change must discard unsubmitted resources"
    );
    app.begin_workspace_proposal(
        "after configuration".into(),
        rename(),
        None,
        PositionEncoding::Utf16,
    );
    wait_vfs(&mut app);
    app.accept_workspace_proposal();
    app.process_effect(AppEffect::WorkspaceResourceApply);
    wait_vfs(&mut app);
    assert!(!first.exists());
    assert_eq!(fs::read_to_string(&target).unwrap(), "aBc");
    assert_eq!(app.state.buffers[first_buffer].path.as_ref(), Some(&target));
    assert!(!app.state.buffers[first_buffer].dirty);
}

#[test]
fn lsp_progress_hides_transport_keys_preserves_begin_titles_and_animates() {
    let (_app_dirs, mut app) = app();
    let server = "root:1:rust-analyzer".to_owned();
    let token = "cargo-check".to_owned();
    app.update_lsp_progress(
        server.clone(),
        token.clone(),
        crate::language::lsp::LspProgressKind::Begin,
        "Building".into(),
        "workspace".into(),
        Some(0),
    );
    app.update_lsp_progress(
        server.clone(),
        token.clone(),
        crate::language::lsp::LspProgressKind::Report,
        String::new(),
        "ring (lib)".into(),
        Some(72),
    );
    assert!(app.ui.lsp_progress.is_empty());
    app.update_lsp_progress(
        server.clone(),
        "fast".into(),
        LspProgressKind::Begin,
        "Fast".into(),
        String::new(),
        None,
    );
    app.update_lsp_progress(
        server.clone(),
        "fast".into(),
        LspProgressKind::End,
        String::new(),
        String::new(),
        None,
    );
    let now = app.clock.monotonic() + crate::app::notifications::PROGRESS_NOTICE_DELAY;
    app.language
        .fixture_progress_epoch(now - Duration::from_millis(SPINNER_INTERVAL_MS * 3 / 2));
    app.update_lsp_progress_animation(now);
    assert_eq!(app.ui.lsp_progress.len(), 1);
    let progress = app.ui.lsp_progress.first().expect("active progress");
    assert_eq!(progress.server, "rust-analyzer");
    assert_eq!(progress.title, "Building");
    assert_eq!(progress.message, "ring (lib)");
    assert_eq!(progress.percentage, Some(72));
    assert!(!progress.server.contains("root:1"));
    assert!(SPINNER_FRAMES.contains(&"⠇"));
    assert_eq!(app.ui.lsp_progress_frame, 1);

    app.update_lsp_progress(
        server,
        token,
        crate::language::lsp::LspProgressKind::End,
        String::new(),
        "Finished".into(),
        None,
    );
    let timeout = LSP_PROGRESS_DONE_TIMEOUT_MS;
    let completed = app.ui.lsp_progress.first_mut().expect("completed progress");
    assert!(completed.done);
    assert_eq!(completed.message, "Finished");
    app.language
        .fixture_progress_completed(now - Duration::from_millis(timeout.saturating_add(1)));
    app.update_lsp_progress_animation(now);
    assert!(app.ui.lsp_progress.is_empty());
    assert!(app.ui.notification.is_none());
}

#[test]
fn completion_executes_its_command_on_the_offering_server_only_after_insertion() {
    use crate::language::lsp::*;
    for invalid_edit in [false, true] {
        let (_app_dirs, mut app) = app();
        let path = app.state.workspace_root.join("completion.rs");
        let (buffer, view) = app
            .state
            .open_text(TextBuffer::from_text("ex"), Some(path))
            .unwrap();
        app.state.views[view].cursor = ByteOffset(2);
        app.set_dashboard_visibility(false);
        let offering = fixture_owned_lsp(&mut app, "offering", buffer);
        let other = fixture_owned_lsp(&mut app, "other", buffer);
        app.language.select("other");
        app.refresh_lsp_projection_owner();
        app.mark_lsp_completion_start(false);
        let item = LspCompletionItem {
            label: "example".into(),
            filter_text: None,
            sort_text: None,
            detail: String::new(),
            insert_text: "example".into(),
            text_edit: invalid_edit.then(|| LspTextEdit {
                range: LspRange {
                    start: LspPosition {
                        line: 0,
                        character: 2,
                    },
                    end: LspPosition {
                        line: 0,
                        character: 1,
                    },
                },
                new_text: "example".into(),
            }),
            additional_edits: Vec::new(),
            kind: None,
            snippet: false,
            documentation: None,
            command: Some(LspCommand {
                command: "add.import".into(),
                arguments: vec![serde_json::json!("example")],
            }),
            resolve_item: None,
            resolved: true,
        };
        app.present_lsp_result(
            "offering",
            app.language.request_id(),
            "textDocument/completion",
            "",
            LspFeatureResult::Completion {
                items: vec![item],
                incomplete: false,
            },
        );
        assert!(app.ui.language_completion.is_some());
        assert_eq!(offering.executed_command(), None);
        app.accept_lsp_completion();
        if invalid_edit {
            assert_eq!(app.state.buffers[buffer].text.to_string(), "ex");
            assert_eq!(offering.executed_command(), None);
            assert!(app.ui.notification_error);
        } else {
            assert_eq!(app.state.buffers[buffer].text.to_string(), "example");
            assert_eq!(offering.executed_command(), Some("add.import".into()));
        }
        assert_eq!(other.executed_command(), None);
    }
}

#[test]
fn unresolved_code_lenses_are_resolved_and_run_on_the_offering_server() {
    use crate::language::lsp::*;
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("lens.rs");
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("test"), Some(path.clone()))
        .unwrap();
    let offering = fixture_owned_lsp(&mut app, "offering", buffer);
    let other = fixture_owned_lsp(&mut app, "other", buffer);
    app.language.running(
        "offering",
        LspCapabilities {
            code_lens: true,
            code_lens_resolve: true,
            execute_command: true,
            ..Default::default()
        },
    );
    app.language.select("other");
    app.refresh_lsp_projection_owner();
    let item = serde_json::json!({"range":{"start":{"line":0,"character":0},"end":{"line":0,"character":4}},"data":{"id":42}});
    let range = LspRange {
        start: LspPosition {
            line: 0,
            character: 0,
        },
        end: LspPosition {
            line: 0,
            character: 4,
        },
    };
    offering.publish_disk_diagnostics(&file_uri(&path), "test", Vec::new());
    let context = app.language.poll_event().unwrap().context;
    app.present_lsp_result_owned(
        "offering",
        1,
        "textDocument/codeLens",
        &file_uri(&path),
        LspFeatureResult::CodeLens(vec![LspCodeLens {
            range: range.clone(),
            title: String::new(),
            command: None,
            resolve_item: Some(item.clone()),
        }]),
        Some(context.clone()),
    );
    assert!(app.ui.picker.is_some());
    app.accept_picker();
    assert!(
        matches!(offering.requested_feature(), Some(LspFeature::CodeLensResolve { item: sent }) if sent == item)
    );
    assert_eq!(offering.executed_command(), None);
    assert!(other.requested_feature().is_none());
    app.present_lsp_result_owned(
        "offering",
        app.language.request_id(),
        "codeLens/resolve",
        &file_uri(&path),
        LspFeatureResult::CodeLens(vec![LspCodeLens {
            range,
            title: "Run test".into(),
            command: Some(LspCommand {
                command: "run.test".into(),
                arguments: Vec::new(),
            }),
            resolve_item: None,
        }]),
        Some(context),
    );
    assert!(
        app.ui
            .picker
            .as_ref()
            .unwrap()
            .rows
            .iter()
            .any(|row| row.label == "Run test")
    );
    assert_eq!(offering.executed_command(), None);
    app.accept_picker();
    assert_eq!(offering.executed_command(), Some("run.test".into()));
    assert_eq!(other.executed_command(), None);
}

#[test]
fn lsp_formatting_captures_the_active_indentation_policy() {
    use crate::language::lsp::*;
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("format.rs");
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("text"), Some(path))
        .unwrap();
    let transport = fixture_owned_lsp(&mut app, "formatter", buffer);
    app.language.running(
        "formatter",
        LspCapabilities {
            formatting: true,
            range_formatting: true,
            ..Default::default()
        },
    );
    app.language.select("formatter");
    app.state.policy.tab_width = 2;
    app.state.policy.expand_tabs = false;
    app.request_lsp(LspFeature::Formatting {
        tab_size: 0,
        insert_spaces: true,
    });
    assert!(matches!(
        transport.requested_feature(),
        Some(LspFeature::Formatting {
            tab_size: 2,
            insert_spaces: false
        })
    ));
    app.request_lsp(LspFeature::RangeFormatting {
        range: LspRange {
            start: LspPosition {
                line: 0,
                character: 0,
            },
            end: LspPosition {
                line: 0,
                character: 4,
            },
        },
        tab_size: 0,
        insert_spaces: true,
    });
    assert!(matches!(
        transport.requested_feature(),
        Some(LspFeature::RangeFormatting {
            tab_size: 2,
            insert_spaces: false,
            ..
        })
    ));
}

#[test]
fn empty_document_highlights_replace_previous_highlights() {
    use crate::language::lsp::*;
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("highlights.rs");
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("name"), Some(path.clone()))
        .unwrap();
    let _transport = fixture_owned_lsp(&mut app, "highlight", buffer);
    app.language.select("highlight");
    let uri = file_uri(&path);
    let range = LspRange {
        start: LspPosition {
            line: 0,
            character: 0,
        },
        end: LspPosition {
            line: 0,
            character: 4,
        },
    };
    app.present_lsp_result(
        "highlight",
        1,
        "textDocument/documentHighlight",
        &uri,
        LspFeatureResult::Ranges(vec![range]),
    );
    assert_eq!(app.ui.lsp_highlight_spans.len(), 1);
    app.present_lsp_result(
        "highlight",
        2,
        "textDocument/documentHighlight",
        &uri,
        LspFeatureResult::Ranges(Vec::new()),
    );
    assert!(app.ui.lsp_highlight_spans.is_empty());
}

#[test]
fn lsp_completion_applies_through_one_validated_transaction() {
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("main.rs");
    let (buffer, view) = app
        .state
        .open_text(
            crate::editor::text::TextBuffer::from_text("fn ma"),
            Some(path),
        )
        .unwrap();
    app.state.views[view].cursor = ByteOffset(5);
    app.set_dashboard_visibility(false);
    let owner = crate::app::language::LspProjectionOwner {
        server: "server".into(),
        buffer,
        view,
        revision: app.state.buffers[buffer].text.revision(),
        text: app.state.buffers[buffer].text.source_version(),
        uri: crate::language::lsp::file_uri(app.state.buffers[buffer].path.as_ref().unwrap()),
        language: "rust".into(),
    };
    app.language.fixture_projection(Some(owner.clone()));
    app.language.fixture_completion_source(Some((7, owner)));

    app.language
        .fixture_capabilities(crate::language::lsp::LspCapabilities {
            position_encoding: crate::editor::text::PositionEncoding::Utf16,
            ..Default::default()
        });
    app.language
        .fixture_completion_items(vec![crate::language::lsp::LspCompletionItem {
            label: "main".into(),
            filter_text: None,
            sort_text: None,
            detail: "function".into(),
            command: None,
            insert_text: "in".into(),
            text_edit: None,
            additional_edits: vec![crate::language::lsp::LspTextEdit {
                range: crate::language::lsp::LspRange {
                    start: crate::language::lsp::LspPosition {
                        line: 0,
                        character: 0,
                    },
                    end: crate::language::lsp::LspPosition {
                        line: 0,
                        character: 0,
                    },
                },
                new_text: "// imported\n".into(),
            }],
            kind: None,
            snippet: false,
            documentation: None,
            resolve_item: None,
            resolved: false,
        }]);
    app.ui.language_completion = Some(crate::ui::LanguageCompletionState {
        typed: 0,
        items: vec![crate::ui::CompletionItem {
            icon: None,
            color: None,
            label: "main".into(),
            detail: "function".into(),
        }],
        selected: 0,
        scroll: 0,
    });
    app.accept_lsp_completion();
    let buffer = app.state.active_buffer_id().expect("buffer");
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "// imported\nfn main"
    );
    assert!(app.ui.language_completion.is_none());
    assert!(app.state.buffers[buffer].dirty);
    app.invoke_mapped_command("history.undo");
    assert_eq!(app.state.buffers[buffer].text.to_string(), "fn ma");
}

#[test]
fn vimmulti_r13_completion_before_typing_invalidates_dot() {
    use crate::app::editing::tests::press_keys;

    let (_dirs, mut app) = app();
    let path = app.state.workspace_root.join("completion.rs");
    let uri = file_uri(&path);
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text("foo foo foo\nXbar"), Some(path))
        .unwrap();
    app.set_dashboard_visibility(false);
    press_keys(&mut app, &["x", "w", "ctrl-n", "ctrl-n", "i"]);
    assert_eq!(app.state.views[view].cursor, ByteOffset(3));
    let owner = crate::app::language::LspProjectionOwner {
        server: "server".into(),
        buffer,
        view,
        revision: app.state.buffers[buffer].text.revision(),
        text: app.state.buffers[buffer].text.source_version(),
        uri,
        language: "rust".into(),
    };
    app.language.fixture_projection(Some(owner.clone()));
    app.language.fixture_completion_source(Some((7, owner)));
    let here = crate::language::lsp::LspPosition {
        line: 0,
        character: 3,
    };
    let mut item = source_completion("X", "X", "0");
    item.text_edit = Some(crate::language::lsp::LspTextEdit {
        range: crate::language::lsp::LspRange {
            start: here.clone(),
            end: here,
        },
        new_text: "X".into(),
    });
    app.language.fixture_completion_items(vec![item]);
    app.invoke_mapped_command("completion.accept");
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "oo Xfoo foo\nXbar"
    );
    press_keys(&mut app, &["escape", "j", "0", "."]);
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "oo Xfoo foo\nXbar"
    );
}

#[test]
fn lsp_completion_selection_scrolls_and_wraps_inside_the_visible_window() {
    let (_app_dirs, mut app) = app();
    let count = usize::from(COMPLETION_MAX_ROWS) + 2;
    app.ui.language_completion = Some(crate::ui::LanguageCompletionState {
        typed: 0,
        items: (0..count)
            .map(|index| crate::ui::CompletionItem {
                icon: None,
                color: None,
                label: format!("item-{index}"),
                detail: String::new(),
            })
            .collect(),
        selected: 0,
        scroll: 0,
    });
    app.language.fixture_completion_items(
        (0..count)
            .map(|index| crate::language::lsp::LspCompletionItem {
                label: format!("item-{index}"),
                command: None,
                filter_text: None,
                sort_text: None,
                detail: String::new(),
                insert_text: String::new(),
                text_edit: None,
                additional_edits: Vec::new(),
                kind: None,
                snippet: false,
                documentation: None,
                resolve_item: None,
                resolved: false,
            })
            .collect(),
    );
    for _ in 1..count {
        app.move_lsp_completion(1);
    }
    let completion = app.ui.language_completion.as_ref().expect("completion");
    assert_eq!((completion.selected, completion.scroll), (count - 1, 2));
    app.move_lsp_completion(1);
    let completion = app.ui.language_completion.as_ref().expect("completion");
    assert_eq!((completion.selected, completion.scroll), (0, 0));
    app.move_lsp_completion(-1);
    let completion = app.ui.language_completion.as_ref().expect("completion");
    assert_eq!((completion.selected, completion.scroll), (count - 1, 2));
}

#[test]
fn stale_lsp_workspace_edit_is_rejected_without_mutation() {
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("main.rs");
    let (buffer, _) = app
        .state
        .open_text(
            crate::editor::text::TextBuffer::from_text("abc"),
            Some(path.clone()),
        )
        .unwrap();
    let edit = crate::language::lsp::LspWorkspaceEdit {
        documents: vec![crate::language::lsp::LspDocumentEdit {
            uri: crate::language::lsp::file_uri(&path),
            version: Some(99),
            edits: vec![crate::language::lsp::LspTextEdit {
                range: crate::language::lsp::LspRange {
                    start: crate::language::lsp::LspPosition {
                        line: 0,
                        character: 0,
                    },
                    end: crate::language::lsp::LspPosition {
                        line: 0,
                        character: 1,
                    },
                },
                new_text: "z".into(),
            }],
        }],
        resources: Vec::new(),
    };
    assert!(
        app.apply_lsp_formatter_edit(buffer, edit, crate::editor::text::PositionEncoding::Utf16)
            .is_err()
    );
    assert_eq!(app.state.buffers[buffer].text.to_string(), "abc");
}

#[test]
fn rust_analyzer_toolchain_and_standalone_versions_are_not_conflated() {
    assert_eq!(
        App::rust_analyzer_path_version("1.96.1 (31fca3a 2026-08-21)", true,),
        ("rustup bundled".into(), "2026-08-21".into())
    );
    assert_eq!(
        App::rust_analyzer_path_version("0.3.3025-standalone", false),
        ("0.3.3025".into(), "standalone build".into())
    );
}

#[test]
fn rustup_working_directory_follows_the_selected_document() {
    let (_app_dirs, mut app) = app();
    let root = app.state.workspace_root.clone();
    let project = root.join("nested");
    fs::create_dir(&project).unwrap();
    fs::write(
        project.join("rust-toolchain.toml"),
        "[toolchain]\nchannel = 'nightly'\n",
    )
    .unwrap();
    app.state
        .open_text(
            TextBuffer::from_text("fn main() {}"),
            Some(project.join("main.rs")),
        )
        .unwrap();
    assert_eq!(app.tool_probe_directory(), Some(project));
    app.state
        .open_text(
            TextBuffer::from_text("fn main() {}"),
            Some(root.join("main.rs")),
        )
        .unwrap();
    assert_eq!(app.tool_probe_directory(), Some(root));
}

#[cfg(unix)]
#[test]
fn rust_analyzer_rustup_proxy_detection_accepts_symlinks_and_hardlinks() {
    let directory = tempdir().expect("temporary proxy directory");
    let rustup = directory.path().join("rustup");
    crate::testing::write_executable(&rustup, b"rustup");
    let hardlink = directory.path().join("rust-analyzer");
    fs::hard_link(&rustup, &hardlink).expect("rustup hardlink proxy");
    assert!(App::rust_analyzer_is_rustup_proxy(&hardlink));
    fs::remove_file(&hardlink).expect("remove hardlink proxy");
    std::os::unix::fs::symlink(&rustup, &hardlink).expect("rustup symlink proxy");
    assert!(App::rust_analyzer_is_rustup_proxy(&hardlink));
}

#[cfg(unix)]
#[test]
fn background_tool_install_updates_preserve_the_selected_row() {
    let (_app_dirs, mut app) = app();
    let directory = tempdir().unwrap();
    let rustup = directory.path().join("rustup");
    crate::testing::write_executable(&rustup, "#!/bin/sh\nexit 0\n");
    let proxy = directory.path().join("rust-analyzer");
    fs::hard_link(&rustup, &proxy).unwrap();
    let definition = app
        .tooling
        .entries()
        .iter()
        .find(|entry| entry.definition.id == "rust-analyzer")
        .unwrap()
        .definition
        .clone();
    app.rebuild_tool_menu("lsp", None);
    let menu = app.ui.tool_menu.as_mut().unwrap();
    menu.selected = menu
        .rows
        .iter()
        .position(|row| row.id != "rust-analyzer")
        .unwrap();
    let selected = menu.rows[menu.selected].id.clone();
    app.tooling
        .install(crate::app::tools::ToolInstall::Rustup {
            definition,
            rustup,
            proxy,
            cwd: directory.path().into(),
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        app.process_tool_progress();
        let menu = app.ui.tool_menu.as_ref().unwrap();
        assert_eq!(
            menu.rows[menu.selected].id, selected,
            "progress must preserve selection"
        );
        app.process_tool_results();
        let menu = app.ui.tool_menu.as_ref().unwrap();
        assert_eq!(
            menu.rows[menu.selected].id, selected,
            "completion must preserve selection"
        );
        if !app.tooling.entries().iter().any(|entry| {
            entry.definition.id == "rust-analyzer"
                && matches!(entry.status, ToolStatus::Installing { .. })
        }) {
            break;
        }
        assert!(Instant::now() < deadline, "installation timed out");
        thread::yield_now();
    }
}

#[cfg(unix)]
#[test]
fn finished_tool_install_progress_cannot_restore_the_installing_state() {
    let (_app_dirs, mut app) = app();
    let directory = tempdir().expect("temporary rustup directory");
    let rustup = directory.path().join("rustup");
    crate::testing::write_executable(&rustup, "#!/bin/sh\nexit 0\n");
    let proxy = directory.path().join("rust-analyzer");
    fs::hard_link(&rustup, &proxy).expect("rustup proxy");
    let definition = app
        .tooling
        .entries()
        .iter()
        .find(|entry| entry.definition.id == "rust-analyzer")
        .expect("rust-analyzer catalog entry")
        .definition
        .clone();
    app.tooling
        .install(crate::app::tools::ToolInstall::Rustup {
            definition,
            rustup,
            proxy,
            cwd: directory.path().to_path_buf(),
        })
        .expect("queue rustup install");

    // Consume completion before polling the worker's separate progress queue.
    let deadline = Instant::now() + Duration::from_secs(20);
    let result = loop {
        if let Some((_, result)) = app.tooling.poll_install() {
            break result;
        }
        assert!(Instant::now() < deadline, "rustup install timed out");
        thread::yield_now();
    };
    assert!(result.result.is_ok(), "{:?}", result.result);
    let _ = app.tooling.poll_progress();
    let entry = app
        .tooling
        .entries()
        .iter()
        .find(|entry| entry.definition.id == "rust-analyzer")
        .expect("completed tool entry");
    assert!(
        !matches!(entry.status, crate::tools::ToolStatus::Installing { .. }),
        "queued progress must not overwrite a completed install: {:?}",
        entry.status
    );
}

#[cfg(unix)]
#[test]
fn failed_rustup_proxy_probe_is_not_a_launchable_path_runtime() {
    let (_app_dirs, mut app) = app();
    let directory = tempdir().expect("temporary proxy directory");
    let rustup = directory.path().join("rustup");
    crate::testing::write_executable(&rustup, b"rustup");
    let proxy = directory.path().join("rust-analyzer");
    fs::hard_link(&rustup, &proxy).expect("rustup proxy");
    let mut definition = app
        .tooling
        .entries()
        .iter()
        .find(|entry| entry.definition.id == "rust-analyzer")
        .expect("rust-analyzer catalog entry")
        .definition
        .clone();
    definition.executable = proxy.display().to_string();
    assert!(app.selected_lsp_runtime_available(&definition));
    let key = app.tool_version_key(&definition, LspRuntimeSource::Path, Some(&proxy));
    app.tooling
        .fixture_version(key, Err("active toolchain has no rust-analyzer".into()));
    assert!(!app.selected_lsp_runtime_available(&definition));
    let path_runtime = app
        .runtime_options_for(&definition)
        .into_iter()
        .find(|option| option.source == LspRuntimeSource::Path.key())
        .expect("PATH runtime");
    assert!(!path_runtime.installed);
    assert!(path_runtime.installable);
    assert_eq!(path_runtime.status, "not working");
    assert!(path_runtime.note.contains("i installs"));
    let message = App::unavailable_rust_analyzer_message();
    assert!(message.contains("Press i in :lsp"));
    assert!(!message.contains("version probe exited"));
    app.tooling
        .check_probe_worker_replacement(&definition, proxy);
}

#[cfg(unix)]
#[test]
fn opening_a_file_whose_server_does_not_work_installs_it() {
    let (_app_dirs, mut app) = app();
    let directory = tempdir().expect("temporary proxy directory");
    let rustup = directory.path().join("rustup");
    crate::testing::write_executable(&rustup, "#!/bin/sh\nexit 0\n");
    let proxy = directory.path().join("rust-analyzer");
    fs::hard_link(&rustup, &proxy).expect("rustup proxy");
    let path = app.state.workspace_root.join("main.rs");
    app.state
        .open_text(TextBuffer::from_text("fn main() {}"), Some(path))
        .unwrap();
    app.set_dashboard_visibility(false);
    prepare_trust_identity(&mut app);
    for root in app.workspace.roots().to_vec() {
        app.workspace.fixture_trust_identity(root.identity.clone());
    }
    app.reconcile_workspace_trust();
    let mut definition = app
        .tooling
        .entries()
        .iter()
        .find(|entry| entry.definition.id == "rust-analyzer")
        .expect("rust-analyzer catalog entry")
        .definition
        .clone();
    definition.executable = proxy.display().to_string();
    app.tooling
        .fixture_retain(|entry| entry.definition.kind != crate::tools::ToolKind::Lsp);
    app.tooling.fixture_insert(crate::tools::ToolEntry {
        definition: definition.clone(),
        status: ToolStatus::Installed(proxy.clone()),
    });
    let key = app.tool_version_key(&definition, LspRuntimeSource::Path, Some(&proxy));
    app.tooling
        .fixture_version(key, Err("active toolchain has no rust-analyzer".into()));
    app.sync_lsp_document();
    assert!(
        app.tooling.entries().iter().any(|entry| {
            entry.definition.id == "rust-analyzer"
                && matches!(entry.status, ToolStatus::Installing { .. })
        }),
        "rustup adds the missing rust-analyzer without a key press"
    );
    assert!(
        app.ui.tool_menu.is_none(),
        "an automatic install notifies instead of opening the tools menu"
    );
}

#[cfg(unix)]
#[test]
fn a_server_that_cannot_run_build_scripts_gets_its_toolchain_repaired_once() {
    let (_app_dirs, mut app) = app();
    let directory = tempdir().expect("temporary proxy directory");
    let rustup = directory.path().join("rustup");
    crate::testing::write_executable(&rustup, "#!/bin/sh\nexit 0\n");
    let proxy = directory.path().join("rust-analyzer");
    fs::hard_link(&rustup, &proxy).expect("rustup proxy");
    let path = app.state.workspace_root.join("main.rs");
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("fn main() {}"), Some(path))
        .unwrap();
    app.set_dashboard_visibility(false);
    prepare_trust_identity(&mut app);
    for root in app.workspace.roots().to_vec() {
        app.workspace.fixture_trust_identity(root.identity.clone());
    }
    app.reconcile_workspace_trust();
    let mut definition = app
        .tooling
        .entries()
        .iter()
        .find(|entry| entry.definition.id == "rust-analyzer")
        .expect("rust-analyzer catalog entry")
        .definition
        .clone();
    definition.executable = proxy.display().to_string();
    app.tooling
        .fixture_retain(|entry| entry.definition.kind != crate::tools::ToolKind::Lsp);
    app.tooling.fixture_insert(crate::tools::ToolEntry {
        definition,
        status: ToolStatus::Installed(proxy.clone()),
    });
    let _transport = fixture_owned_lsp(&mut app, "rust-analyzer", buffer);
    let message = "Failed to run build scripts of some packages.\n\nSee the logs.";
    assert!(app.language.status_changed("rust-analyzer", false, message));
    assert!(
        !app.language.status_changed("rust-analyzer", false, message),
        "a repeated status is not reported twice"
    );
    app.report_lsp_status("rust-analyzer", message);
    assert!(
        app.tooling.entries().iter().any(|entry| {
            entry.definition.id == "rust-analyzer"
                && matches!(entry.status, ToolStatus::Installing { .. })
        }),
        "rustup adds the missing toolchain parts"
    );
    assert!(
        !app.language.repair_once("rust-analyzer"),
        "the repair runs once per session"
    );
}

#[test]
fn references_use_one_async_preview_for_the_selected_row() {
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("references.rs");
    let location = |line| {
        let position = crate::language::lsp::LspPosition { line, character: 0 };
        crate::language::lsp::LspLocation {
            uri: crate::language::lsp::file_uri(&path),
            range: crate::language::lsp::LspRange {
                start: position.clone(),
                end: position,
            },
        }
    };
    fs::write(&path, "first line\nshort line\n").unwrap();
    let mut other = location(0);
    other.uri = file_uri(&app.state.workspace_root.join("unselected.rs"));
    app.open_lsp_locations_picker(vec![location(1), other], PositionEncoding::Utf16);

    let picker = app.ui.picker.as_ref().unwrap();
    assert_eq!(picker.rows.len(), 2);
    assert_eq!(picker.rows[0].label, "references.rs:2");
    assert_eq!(app.documents.pending_count(), 1);

    crate::app::tests::wait_vfs(&mut app);
    let picker = app.ui.picker.as_ref().unwrap();
    assert_eq!(picker.rows[0].label, "references.rs:2");
    let preview = picker.preview.as_ref().unwrap().as_text().unwrap();
    assert_eq!(preview.highlight_line, Some(1));
    assert!(preview.lines().iter().any(|line| line == "short line"));
}

#[test]
fn symbol_picker_uses_the_session_key_to_resolve_position_encoding() {
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("symbol.rs");
    let (_, view) = app
        .state
        .open_text(TextBuffer::from_text("éx"), Some(path.clone()))
        .unwrap();
    let definition = app
        .tooling
        .entries()
        .iter()
        .find(|entry| entry.definition.id == "rust-analyzer")
        .unwrap()
        .definition
        .clone();
    let key = "rust-analyzer@nested-project";
    app.language.fixture_session(
        key.into(),
        crate::app::language::LspRuntimeState {
            root: app.workspace.active_root().unwrap(),
            root_path: app.state.workspace_root.clone(),
            server_id: definition.id.clone(),
            definition,
            launch: crate::app::language::LspLaunch::Direct {
                executable: crate::tools::discover_executable("false").unwrap(),
                managed: false,
            },
            capabilities: Some(crate::language::lsp::LspCapabilities {
                position_encoding: crate::editor::text::PositionEncoding::Utf8,
                ..Default::default()
            }),
            documents: HashMap::new(),
            restart_count: 0,
            restart_due: None,
            circuit_open: false,
            desired_running: true,
            activate_on_restart: true,
        },
    );
    let position = crate::language::lsp::LspPosition {
        line: 0,
        character: 2,
    };
    app.open_lsp_symbols_picker(
        key,
        vec![crate::language::lsp::LspSymbol {
            name: "x".into(),
            kind: None,
            extent: None,
            location: Some(crate::language::lsp::LspLocation {
                uri: crate::language::lsp::file_uri(&path),
                range: crate::language::lsp::LspRange {
                    start: position.clone(),
                    end: position,
                },
            }),
        }],
    );
    app.accept_picker();
    assert_eq!(app.state.views[view].cursor, ByteOffset(2));
}

#[test]
fn typing_narrows_the_completion_menu_instead_of_closing_it() {
    use crate::editor::text::ByteOffset;
    use crate::editor::text::ByteRange;
    let (_app_dirs, mut app) = app();
    let definition = app
        .tooling
        .entries()
        .iter()
        .find(|entry| entry.definition.id == "rust-analyzer")
        .expect("rust-analyzer catalog entry")
        .definition
        .clone();
    let path = app.state.workspace_root.join("main.rs");
    let (buffer, view) = app
        .state
        .open_text(
            crate::editor::text::TextBuffer::from_text("console.l"),
            Some(path),
        )
        .unwrap();
    app.state.views[view].cursor = ByteOffset(9);
    let (_, document) = app.active_lsp_document().expect("document");
    let key = "typing".to_owned();
    app.language.fixture_session(
        key.clone(),
        crate::app::language::LspRuntimeState {
            root: app.workspace.active_root().expect("workspace root"),
            root_path: app.state.workspace_root.clone(),
            server_id: definition.id.clone(),
            definition,
            launch: crate::app::language::LspLaunch::Direct {
                executable: crate::tools::discover_executable("false").expect("false executable"),
                managed: false,
            },
            capabilities: None,
            documents: HashMap::from([(buffer, document)]),
            restart_count: 0,
            restart_due: None,
            circuit_open: false,
            desired_running: true,
            activate_on_restart: true,
        },
    );
    app.language.select(&key);
    app.refresh_lsp_projection_owner();
    app.mark_lsp_completion_start(false);
    let item = |label: &str| crate::language::lsp::LspCompletionItem {
        label: label.into(),
        command: None,
        filter_text: None,
        sort_text: None,
        detail: String::new(),
        insert_text: label.into(),
        text_edit: None,
        additional_edits: Vec::new(),
        kind: None,
        snippet: false,
        documentation: None,
        resolve_item: None,
        resolved: true,
    };
    let request_id = app.language.request_id();
    app.language
        .install_completions(&key, vec![item("log"), item("list")], false, request_id);
    app.narrow_lsp_completion();
    assert_eq!(
        app.ui
            .language_completion
            .as_ref()
            .map(|menu| menu.items.len()),
        Some(2)
    );

    let revision = app.state.buffers[buffer].text.revision();
    let at_end = ByteRange::new(ByteOffset(9), ByteOffset(9)).expect("range");
    app.state.buffers[buffer]
        .text
        .apply_edits(&TextEditSet::new(
            revision,
            vec![TextEdit::new(at_end, "o")],
        ))
        .expect("edit");
    app.state.views[view].cursor = ByteOffset(10);
    app.refresh_lsp_projection_owner();
    app.narrow_lsp_completion();

    let labels = app.ui.language_completion.as_ref().map(|menu| {
        menu.items
            .iter()
            .map(|item| item.label.clone())
            .collect::<Vec<_>>()
    });
    assert_eq!(labels, Some(vec!["log".to_owned()]));
}

#[test]
fn lsp_status_missing_server_points_to_tools_and_scratch_has_no_server() {
    let (_dirs, mut app) = app();
    app.tooling.fixture_retain(|_| false);
    let source = app.state.workspace_root.join("main.rs");
    app.state
        .open_text(TextBuffer::from_text("fn main() {}"), Some(source))
        .unwrap();
    app.sync_lsp_status_ui();
    assert_eq!(app.ui.lsp_server.as_deref(), Some("no server: <leader>cm"));
    app.state
        .open_text(TextBuffer::from_text("notes"), None)
        .unwrap();
    app.sync_lsp_status_ui();
    assert!(app.ui.lsp_server.is_none());
}

#[test]
fn lsp_status_never_labels_failed_or_backing_off_sessions_as_starting() {
    let (_app_dirs, mut app) = app();
    let rust = app.state.workspace_root.join("main.rs");
    app.state
        .open_text(TextBuffer::from_text("fn main() {}"), Some(rust))
        .unwrap();
    let (buffer, document) = app.active_lsp_document_without_text().unwrap();
    let definition = app
        .tooling
        .entries()
        .iter()
        .find(|entry| entry.definition.id == "rust-analyzer")
        .expect("rust-analyzer catalog entry")
        .definition
        .clone();
    let executable = crate::tools::discover_executable("false").expect("false executable");
    let root = app.workspace.active_root().expect("workspace root");
    let key = "failed-rust-analyzer".to_owned();
    app.language.fixture_session(
        key.clone(),
        crate::app::language::LspRuntimeState {
            root,
            root_path: app.state.workspace_root.clone(),
            server_id: definition.id.clone(),
            definition,
            launch: crate::app::language::LspLaunch::Direct {
                executable,
                managed: false,
            },
            capabilities: None,
            documents: HashMap::from([(buffer, document)]),
            restart_count: 1,
            restart_due: None,
            circuit_open: true,
            desired_running: true,
            activate_on_restart: true,
        },
    );
    app.language.select(&key);
    app.sync_lsp_status_ui();
    assert_eq!(app.ui.lsp_server.as_deref(), Some("rust-analyzer failed"));
    app.language
        .request_start(&key, Some(Instant::now() + Duration::from_secs(1)));
    app.sync_lsp_status_ui();
    assert_eq!(
        app.ui.lsp_server.as_deref(),
        Some("rust-analyzer restarting")
    );
    assert!(!app.language.select("foreign-session"));
    assert_eq!(app.language.active(), Some(&key));
    app.language.running(&key, Default::default());
    app.sync_lsp_status_ui();
    assert_eq!(app.ui.lsp_server.as_deref(), Some("rust-analyzer ✓"));
    let python = app.state.workspace_root.join("main.py");
    app.state
        .open_text(TextBuffer::from_text("print('hello')"), Some(python))
        .unwrap();
    app.sync_lsp_status_ui();
    assert!(
        !app.ui
            .lsp_server
            .as_deref()
            .unwrap()
            .contains("rust-analyzer")
    );
    assert!(app.language.capabilities().is_some());
    assert!(app.language.stopped(&key));
    assert!(app.language.capabilities().is_none());
    let now = Instant::now();
    app.language.request_start(&key, None);
    let mut due = now;
    for attempt in 0..crate::app::language::LSP_RESTART_LIMIT {
        assert!(app.language.schedule_restart(&key, due).is_none());
        assert!(app.language.restart_due(due).is_none());
        due += Duration::from_millis(crate::app::language::LSP_RESTART_BACKOFF_MS << attempt);
        assert_eq!(app.language.restart_due(due), Some(key.clone()));
    }
    assert_eq!(
        app.language.schedule_restart(&key, due),
        Some("rust-analyzer".into())
    );
    app.language.request_stop(&key);
    assert!(
        app.language
            .restart_due(now + Duration::from_secs(60))
            .is_none()
    );
}

#[test]
fn lsp_installation_mechanisms_are_host_specific() {
    assert!(lsp_runtime_source_allowed_on_host(
        LspRuntimeSource::Path,
        true
    ));
    assert!(lsp_runtime_source_allowed_on_host(
        LspRuntimeSource::Path,
        false
    ));
    assert!(!lsp_runtime_source_allowed_on_host(
        LspRuntimeSource::Managed,
        true
    ));
    assert!(lsp_runtime_source_allowed_on_host(
        LspRuntimeSource::Managed,
        false
    ));
    assert!(lsp_runtime_source_allowed_on_host(
        LspRuntimeSource::Nix,
        true
    ));
    assert!(!lsp_runtime_source_allowed_on_host(
        LspRuntimeSource::Nix,
        false
    ));
}

#[test]
fn tool_manager_probes_require_trust_and_follow_category_changes() {
    for safe in [false, true] {
        let (_app_dirs, mut app) = app();
        app.tooling.fixture_retain(|_| false);
        let echo = crate::tools::discover_executable("echo").unwrap();
        for (id, kind) in [("probe-lsp", ToolKind::Lsp), ("probe-dap", ToolKind::Dap)] {
            let mut definition = crate::tools::bundled_tool_catalog().remove(0);
            definition.id = id.into();
            definition.kind = kind;
            definition.executable = echo.display().to_string();
            definition.probe_args = vec![id.into()];
            definition.install = None;
            definition.pins.clear();
            app.tooling.fixture_insert(crate::tools::ToolEntry {
                definition,
                status: ToolStatus::Installed(echo.clone()),
            });
        }
        app.open_tool_menu("lsp".into());
        let definition = app.tooling.entries()[0].definition.clone();
        let key = app.tool_version_key(&definition, LspRuntimeSource::Path, Some(&echo));
        assert_eq!(
            app.observed_tool_version(&definition, LspRuntimeSource::Path, Some(&echo))
                .0,
            "unknown"
        );
        assert!(app.tooling.version(&key).is_none());
        prepare_trust_identity(&mut app);
        for root in app.workspace.roots().to_vec() {
            app.workspace.fixture_trust_identity(root.identity);
        }
        app.workspace.fixture_safe_mode(safe);
        app.reconcile_workspace_trust();
        app.open_tool_menu("lsp".into());
        app.cycle_tool_category(1);
        assert_eq!(app.ui.tool_menu.as_ref().unwrap().category, "dap");
        let definition = app.tooling.entries()[1].definition.clone();
        let key = app.tool_version_key(&definition, LspRuntimeSource::Path, Some(&echo));
        if safe {
            assert_eq!(
                app.observed_tool_version(&definition, LspRuntimeSource::Path, Some(&echo))
                    .0,
                "unknown"
            );
            assert!(app.tooling.version(&key).is_none());
        } else {
            let deadline = Instant::now() + Duration::from_secs(20);
            while app.tooling.version(&key).is_none() {
                app.process_tool_version_results();
                assert!(Instant::now() < deadline);
                thread::yield_now();
            }
            assert_eq!(
                app.tooling.version(&key).unwrap().as_ref().unwrap(),
                "probe-dap"
            );
        }
    }
}

#[test]
fn lsp_tool_menu_reports_real_path_version_executable_and_lifecycle() {
    let (_app_dirs, mut app) = app();
    let source = app.state.workspace_root.join("main.rs");
    app.state
        .open_text(TextBuffer::from_text("fn main() {}"), Some(source))
        .unwrap();
    app.set_dashboard_visibility(false);
    app.tooling
        .fixture_retain(|entry| entry.definition.kind != ToolKind::Lsp);
    let echo = crate::tools::discover_executable("echo").expect("echo executable");
    app.tooling.fixture_insert(crate::tools::ToolEntry {
        definition: crate::tools::ToolDefinition {
            id: "observed-rust".into(),
            name: "Observed Rust".into(),
            kind: ToolKind::Lsp,
            languages: vec!["rust".into()],
            executable: echo.display().to_string(),
            version: Some("managed-9.9.9".into()),
            release: None,
            launch_args: Vec::new(),
            format_arguments: Vec::new(),
            probe_args: vec!["path-1.2.3".into()],
            debug_program_policy: crate::tools::DebugProgramPolicy::default(),
            project_root_markers: vec!["Cargo.toml".into()],
            project_root_strategy: crate::files::ProjectRootStrategy::Cargo,
            install: None,
            pins: Vec::new(),
        },
        status: ToolStatus::Installed(echo.clone()),
    });

    assert!(app.workspace.execution_allowed().is_err());
    app.open_tool_menu("lsp".into());
    let definition = app
        .tooling
        .entries()
        .iter()
        .find(|entry| entry.definition.id == "observed-rust")
        .unwrap()
        .definition
        .clone();
    assert_eq!(
        app.observed_tool_version(&definition, LspRuntimeSource::Path, Some(&echo))
            .0,
        "unknown",
        "opening the tool menu must not probe an untrusted workspace"
    );
    app.queue_tool_version_probe(&definition, LspRuntimeSource::Path, echo.clone());
    assert_eq!(
        app.observed_tool_version(&definition, LspRuntimeSource::Path, Some(&echo))
            .0,
        "unknown",
        "individual probes must also respect workspace trust"
    );
    prepare_trust_identity(&mut app);
    for root in app.workspace.roots().to_vec() {
        app.workspace.fixture_trust_identity(root.identity);
    }
    app.reconcile_workspace_trust();
    app.workspace.fixture_safe_mode(true);
    app.open_tool_menu("lsp".into());
    assert_eq!(
        app.observed_tool_version(&definition, LspRuntimeSource::Path, Some(&echo))
            .0,
        "unknown",
        "safe mode must not run probes even in a trusted workspace"
    );
    app.workspace.fixture_safe_mode(false);
    app.reconcile_workspace_trust();
    assert!(app.workspace.execution_allowed().is_ok());
    app.open_tool_menu("lsp".into());
    assert_eq!(
        app.ui.tool_menu.as_ref().expect("menu").rows[0].version,
        "—"
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        app.process_tool_version_results();
        let row = &app.ui.tool_menu.as_ref().expect("menu").rows[0];
        if !matches!(row.version.as_str(), "—" | "probing…") {
            assert_eq!(row.version, "path-1.2.3");
            assert_eq!(row.runtime, "PATH");
            assert_eq!(row.executable, echo.display().to_string());
            assert_eq!(row.lifecycle, "installed");
            assert!(row.note.contains("Found on PATH"));
            break;
        }
        assert!(Instant::now() < deadline, "version probe timed out");
        thread::yield_now();
    }
}

#[test]
fn installed_path_server_without_a_qualified_probe_never_says_not_probed() {
    let (_app_dirs, mut app) = app();
    app.tooling
        .fixture_retain(|entry| entry.definition.kind != ToolKind::Lsp);
    let echo = crate::tools::discover_executable("echo").expect("echo executable");
    app.tooling.fixture_insert(crate::tools::ToolEntry {
        definition: crate::tools::ToolDefinition {
            id: "external-no-version-command".into(),
            name: "External Server".into(),
            kind: ToolKind::Lsp,
            languages: vec!["external-test".into()],
            executable: echo.display().to_string(),
            version: None,
            release: None,
            launch_args: Vec::new(),
            format_arguments: Vec::new(),
            probe_args: Vec::new(),
            debug_program_policy: crate::tools::DebugProgramPolicy::default(),
            project_root_markers: vec!["external.test".into()],
            project_root_strategy: crate::files::ProjectRootStrategy::Marker,
            install: None,
            pins: Vec::new(),
        },
        status: ToolStatus::Installed(echo),
    });

    app.open_tool_menu("lsp".into());
    let row = &app.ui.tool_menu.as_ref().expect("menu").rows[0];
    assert_eq!(row.version, "—");
    assert_eq!(row.release, "—");
    assert_eq!(row.lifecycle, "blocked: untrusted");
    assert!(row.note.contains("Press t"));
}

#[test]
fn lsp_tool_menu_hides_missing_noninstallable_compatibility_entries() {
    let (_app_dirs, mut app) = app();
    app.tooling
        .fixture_retain(|entry| entry.definition.kind != ToolKind::Lsp);
    app.tooling.fixture_insert(crate::tools::ToolEntry {
        definition: crate::tools::ToolDefinition {
            id: "missing-catalog-server".into(),
            name: "Missing Catalog Server".into(),
            kind: ToolKind::Lsp,
            languages: vec!["catalog-test".into()],
            executable: "dusty-certainly-missing-language-server".into(),
            version: None,
            release: None,
            launch_args: Vec::new(),
            format_arguments: Vec::new(),
            probe_args: Vec::new(),
            debug_program_policy: crate::tools::DebugProgramPolicy::default(),
            project_root_markers: vec!["catalog.test".into()],
            project_root_strategy: crate::files::ProjectRootStrategy::Marker,
            install: None,
            pins: Vec::new(),
        },
        status: ToolStatus::Available,
    });

    app.open_tool_menu("lsp".into());
    assert!(app.ui.tool_menu.as_ref().expect("menu").rows.is_empty());
}

#[test]
fn enter_installs_a_missing_managed_lsp_instead_of_trying_to_start_it() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("tools");
    let artifact = directory.path().join("fixture-lsp");
    fs::write(&artifact, "#!/bin/sh\nexit 0\n").unwrap();
    fs::create_dir(&store).unwrap();
    // NixOS must also fail locally, before trying to realize a compatibility runtime.
    fs::write(store.join("nix-lsp-workspace"), "occupied by fixture").unwrap();
    let (_app_dirs, mut app) = app();
    app.tooling.fixture_installer(store.clone());
    app.tooling
        .fixture_retain(|entry| entry.definition.kind != ToolKind::Lsp);
    app.tooling.fixture_insert(crate::tools::ToolEntry {
        definition: crate::tools::ToolDefinition {
            id: "installable-lsp".into(),
            name: "Installable LSP".into(),
            kind: ToolKind::Lsp,
            languages: vec!["install-test".into()],
            executable: "dusty-certainly-missing-installable-lsp".into(),
            version: Some("1.0.0".into()),
            release: None,
            launch_args: Vec::new(),
            format_arguments: Vec::new(),
            probe_args: Vec::new(),
            debug_program_policy: crate::tools::DebugProgramPolicy::default(),
            project_root_markers: vec!["install.test".into()],
            project_root_strategy: crate::files::ProjectRootStrategy::Marker,
            // A local URL is deliberately rejected by the HTTPS-only installer after
            // submission: this test checks the menu action, not artifact downloading.
            install: Some(crate::tools::ToolInstall::Archive {
                url: format!("file://{}", artifact.display()),
                sha256: "0".repeat(64),
                archive: crate::tools::ToolArchiveFormat::Raw,
                executable_path: "fixture-lsp".into(),
                tree: None,
            }),
            pins: Vec::new(),
        },
        status: ToolStatus::Available,
    });

    app.open_tool_menu("lsp".into());
    let row = &app.ui.tool_menu.as_ref().expect("menu").rows[0];
    assert_eq!(row.lifecycle, "not installed");
    assert!(row.can_install);
    prepare_trust_identity(&mut app);
    for root in app.workspace.roots().to_vec() {
        app.workspace.fixture_trust_identity(root.identity.clone());
    }
    app.reconcile_workspace_trust();
    app.activate_selected_tool();
    assert!(
        app.ui
            .notification
            .as_deref()
            .is_some_and(|message| message.starts_with("installing Installable LSP")),
        "{:?}",
        app.ui.notification
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    let result = loop {
        if let Some((_, result)) = app.tooling.poll_install() {
            break result;
        }
        assert!(Instant::now() < deadline, "fixture installation timed out");
        thread::yield_now();
    };
    let (operation, diagnostic) = if is_nixos_host() {
        (
            crate::tools::ToolOperation::InstallNix,
            "cannot create tool store",
        )
    } else {
        (crate::tools::ToolOperation::InstallManaged, "HTTPS")
    };
    assert_eq!(result.operation, operation);
    let error = result.result.unwrap_err();
    assert!(error.contains(diagnostic), "{error}");
    assert!(store.join(".installer.lock").is_file());
    assert_eq!(
        fs::read_to_string(store.join("nix-lsp-workspace")).unwrap(),
        "occupied by fixture"
    );
    assert_eq!(fs::read_dir(store).unwrap().count(), 2);
}

#[test]
fn tool_menu_navigation_keeps_the_selected_server_inside_the_rendered_list() {
    let (_app_dirs, mut app) = app();
    app.open_tool_menu("lsp".into());
    let row_count = app.ui.tool_menu.as_ref().expect("menu").rows.len();
    for _ in 0..row_count {
        app.move_tool_menu(1);
        let menu = app.ui.tool_menu.as_ref().expect("menu");
        let modal_height = (u32::from(app.window_session.height())
            * u32::from(crate::ui::render::tools::TOOL_MANAGER_HEIGHT_PERCENT)
            / 100) as u16;
        let modal_height = modal_height
            .max(
                crate::ui::render::tools::TOOL_MANAGER_MINIMUM_HEIGHT
                    .min(app.window_session.height()),
            )
            .min(app.window_session.height());
        let visible = usize::from(modal_height.saturating_sub(18)).max(1);
        assert!(menu.selected >= menu.scroll);
        assert!(menu.selected < menu.scroll.saturating_add(visible));
    }
}

#[test]
fn lsp_tool_menu_is_registry_driven_filterable_and_configurable() {
    let (_app_dirs, mut app) = app();
    app.process_effect(crate::app::commands::AppEffect::OpenToolMenu("lsp".into()));
    let menu = app.ui.tool_menu.as_ref().expect("tool menu");
    assert_eq!(menu.category, "lsp");
    assert!(menu.rows.iter().all(|row| row.kind == "LSP"));
    assert!(menu.rows.iter().any(|row| row.id == "rust-analyzer"));
    let rust = menu
        .rows
        .iter()
        .position(|row| row.id == "rust-analyzer")
        .expect("Rust analyzer row");
    app.ui.tool_menu.as_mut().expect("tool menu").selected = rust;
    app.handle_configured_key(KeyEvent::character('p'));
    let picker = app
        .ui
        .tool_menu
        .as_ref()
        .and_then(|menu| menu.runtime_picker.as_ref())
        .expect("runtime picker");
    assert_eq!(picker.options.first().unwrap().source, "path");
    if is_nixos_host() {
        assert!(
            picker
                .options
                .iter()
                .all(|option| option.source != "managed")
        );
        assert_eq!(
            picker
                .options
                .iter()
                .filter(|option| option.source == "nix")
                .filter_map(|option| option.version_pin.as_deref())
                .collect::<Vec<_>>(),
            vec!["0.3.3025", "0.3.3016", "0.3.3008", "0.3.2997", "0.3.2989"]
        );
        assert_eq!(
            picker
                .options
                .iter()
                .filter(|option| option.source == "nix")
                .map(|option| option.release.as_str())
                .collect::<Vec<_>>(),
            vec![
                "2026-08-24",
                "2026-08-17.4",
                "2026-08-10.1",
                "2026-08-03",
                "2026-07-27",
            ]
        );
        app.ui
            .tool_menu
            .as_mut()
            .unwrap()
            .runtime_picker
            .as_mut()
            .unwrap()
            .selected = 1;
        app.handle_configured_key(KeyEvent::plain(crate::editor::input::KeyCode::Enter));
        assert!(
            app.tooling
                .metadata()
                .get("lsp.runtime.rust-analyzer")
                .is_some_and(|s| s == "nix")
        );
        assert_eq!(
            app.tooling
                .managed_version("rust-analyzer")
                .map(String::as_str),
            Some("0.3.3025")
        );
        assert_eq!(
            app.ui.tool_menu.as_ref().expect("tool menu").rows[rust].runtime,
            "Dusty (Nix)"
        );
    } else {
        assert!(picker.options.iter().all(|option| option.source != "nix"));
        assert_eq!(
            picker
                .options
                .iter()
                .filter(|option| option.source == "managed")
                .filter_map(|option| option.version_pin.as_deref())
                .collect::<Vec<_>>(),
            vec!["0.3.3025", "0.3.3016", "0.3.3008", "0.3.2997", "0.3.2989",]
        );
        assert_eq!(
            picker
                .options
                .iter()
                .filter(|option| option.source == "managed")
                .map(|option| option.release.as_str())
                .collect::<Vec<_>>(),
            vec![
                "2026-08-24",
                "2026-08-17.4",
                "2026-08-10.1",
                "2026-08-03",
                "2026-07-27",
            ]
        );
        let older = picker
            .options
            .iter()
            .position(|option| option.version_pin.as_deref() == Some("0.3.3008"))
            .expect("older exact pin");
        app.ui
            .tool_menu
            .as_mut()
            .unwrap()
            .runtime_picker
            .as_mut()
            .unwrap()
            .selected = older;
        app.handle_configured_key(KeyEvent::plain(crate::editor::input::KeyCode::Enter));
        assert!(
            app.tooling
                .metadata()
                .get("lsp.runtime.rust-analyzer")
                .is_some_and(|s| s == "managed")
        );
        assert_eq!(
            app.tooling
                .managed_version("rust-analyzer")
                .map(String::as_str),
            Some("0.3.3008")
        );
        assert_eq!(
            app.ui.tool_menu.as_ref().expect("tool menu").rows[rust].runtime,
            "Dusty"
        );
    }
    app.handle_configured_key(KeyEvent::character('j'));
    assert_eq!(
        app.ui.tool_menu.as_ref().expect("menu").selected,
        rust.saturating_add(1)
    );
    app.handle_configured_key(KeyEvent::plain(crate::editor::input::KeyCode::Tab));
    assert_eq!(app.ui.tool_menu.as_ref().expect("menu").category, "dap");
    app.handle_configured_key(KeyEvent::plain(crate::editor::input::KeyCode::Escape));
    assert!(app.ui.tool_menu.is_none());
}

#[test]
fn plugin_workspace_preview_uses_invocation_source_and_is_cleared_on_dismissal() {
    use crate::plugins::ExecutionFixture;
    use crate::plugins::PluginEdit;
    use crate::plugins::PluginEditProposal;
    use slotmap::Key;
    let root = tempfile::tempdir().unwrap();
    let saved = tempfile::tempdir().unwrap();
    let mut app = App::new(
        StartupTarget::Dashboard {
            root: root.path().into(),
        },
        crate::config::load_bundled_config(),
        false,
        saved.path().into(),
        false,
        false,
        std::sync::Arc::new(crate::clock::SystemClock),
    )
    .unwrap();
    app.window_session.observe_size((80, 24));
    let path = root.path().join("source.txt");
    fs::write(&path, "éab").unwrap();
    let (buffer, _) = app
        .state
        .open_text(
            crate::editor::text::TextBuffer::from_text("éab"),
            Some(path.clone()),
        )
        .unwrap();
    app.set_dashboard_visibility(false);
    app.reconcile_editor_windows();
    let (manager, endpoint) = ExecutionFixture::new(2);
    app.extension.fixture_manager(manager);
    let execute = AppEffect::PluginExecute {
        plugin: "demo".into(),
        command: "run".into(),
        arguments: Vec::new(),
    };
    let proposed = |revision| {
        vec![PluginEditProposal {
            buffer: buffer.data().as_ffi(),
            revision,
            edits: vec![PluginEdit {
                start: 2,
                end: 3,
                replacement: "X".into(),
            }],
        }]
    };
    app.process_effect(execute.clone());
    let captured = endpoint.take();
    endpoint.reply(&captured, proposed(0));
    app.process_plugin_events();
    assert!(app.workspace_edits.proposal().is_some());
    assert_eq!(app.active_input_context(), "workspace_edit");
    assert!(
        app.ui
            .picker
            .as_ref()
            .unwrap()
            .input_hint
            .starts_with("Review")
    );
    for key in ["i", "j", "k"] {
        app.handle_configured_key(key.parse().unwrap());
    }
    app.process_effect(AppEffect::PickerInsertMode);
    assert_eq!(app.active_input_context(), "workspace_edit");
    assert_eq!(app.ui.picker.as_ref().unwrap().query, "");
    assert_eq!(app.state.buffers[buffer].text.to_string(), "éab");
    // The picker API toggles without dismissing the source-bound preview;
    // the review keymap retains its explicit apply/reject commands.
    app.accept_picker();
    assert!(!app.workspace_edits.proposal().unwrap().files[0].selected);
    app.accept_picker();
    assert!(app.workspace_edits.proposal().unwrap().files[0].selected);
    app.process_effect(AppEffect::PickerCancel);
    assert!(app.workspace_edits.proposal().is_none());
    app.accept_workspace_proposal();
    assert_eq!(app.state.buffers[buffer].text.to_string(), "éab");
    endpoint.reply(&captured, proposed(0));
    app.process_plugin_events();
    assert!(
        app.workspace_edits.proposal().is_none(),
        "duplicate cannot resurrect closed preview"
    );
    app.process_effect(execute.clone());
    let configured = endpoint.take();
    endpoint.reply(&configured, proposed(0));
    app.process_plugin_events();
    app.apply_configuration_candidate(crate::config::load_bundled_config(), false)
        .unwrap();
    app.accept_workspace_proposal();
    assert_eq!(app.state.buffers[buffer].text.to_string(), "éab");
    app.process_effect(execute.clone());
    let fresh = endpoint.take();
    endpoint.reply(&fresh, proposed(0));
    app.process_plugin_events();
    app.accept_workspace_proposal();
    assert_eq!(app.state.buffers[buffer].text.to_string(), "éXb");
    assert!(app.state.buffers[buffer].dirty);
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "éab",
        "approval edits buffers, not disk"
    );
    app.process_effect(execute.clone());
    let replaced = endpoint.take();
    endpoint.reply(
        &replaced,
        proposed(app.state.buffers[buffer].text.revision().0),
    );
    app.process_plugin_events();
    app.install_picker("other".into(), Vec::new());
    assert!(
        app.workspace_edits.proposal().is_none(),
        "another picker invalidates the old preview source"
    );
    app.process_effect(execute);
    let late = endpoint.take();
    app.extension.disable("demo").unwrap();
    endpoint.reply(&late, proposed(app.state.buffers[buffer].text.revision().0));
    app.process_plugin_events();
    assert!(app.workspace_edits.proposal().is_none());
    app.extension.close_edits();
}

#[test]
fn slash_searches_the_tool_manager_by_name_and_language() {
    let (_app_dirs, mut app) = app();
    app.open_tool_menu("all".into());
    app.handle_configured_key(KeyEvent::character('/'));
    assert_eq!(app.active_input_context(), "tool_manager_search");
    for key in "tailwind".chars() {
        app.handle_configured_key(KeyEvent::character(key));
    }
    let menu = app.ui.tool_menu.as_ref().expect("menu");
    assert_eq!(menu.query, "tailwind");
    assert!(!menu.rows.is_empty());
    assert!(
        menu.rows
            .iter()
            .all(|row| row.id.contains("tailwind") || row.name.to_lowercase().contains("tailwind"))
    );
    app.handle_configured_key(KeyEvent::plain(crate::editor::input::KeyCode::Enter));
    assert_eq!(app.active_input_context(), "tool_manager");
    // A search reaches servers outside the default list, as Mason does.
    app.handle_configured_key(KeyEvent::plain(crate::editor::input::KeyCode::Escape));
    assert!(
        app.ui
            .tool_menu
            .as_ref()
            .is_some_and(|menu| menu.query.is_empty())
    );
    app.handle_configured_key(KeyEvent::character('/'));
    for key in "zls".chars() {
        app.handle_configured_key(KeyEvent::character(key));
    }
    assert!(
        app.ui
            .tool_menu
            .as_ref()
            .expect("menu")
            .rows
            .iter()
            .any(|row| row.id == "zls")
    );
    app.handle_configured_key(KeyEvent::plain(crate::editor::input::KeyCode::Escape));
    app.handle_configured_key(KeyEvent::plain(crate::editor::input::KeyCode::Escape));
    assert!(app.ui.tool_menu.is_none());
}

#[test]
fn completion_keeps_its_start_when_the_request_takes_ownership_of_the_buffer() {
    let (_app_dirs, mut app) = app();
    let definition = app
        .tooling
        .entries()
        .iter()
        .find(|entry| entry.definition.id == "rust-analyzer")
        .expect("rust-analyzer catalog entry")
        .definition
        .clone();
    let path = app.state.workspace_root.join("main.rs");
    let (buffer, view) = app
        .state
        .open_text(
            crate::editor::text::TextBuffer::from_text("person.na"),
            Some(path),
        )
        .unwrap();
    app.state.views[view].cursor = ByteOffset(9);
    let (_, document) = app.active_lsp_document().expect("document");
    let key = "owner".to_owned();
    app.language.fixture_session(
        key.clone(),
        crate::app::language::LspRuntimeState {
            root: app.workspace.active_root().expect("workspace root"),
            root_path: app.state.workspace_root.clone(),
            server_id: definition.id.clone(),
            definition,
            launch: crate::app::language::LspLaunch::Direct {
                executable: crate::tools::discover_executable("false").expect("false executable"),
                managed: false,
            },
            capabilities: Some(crate::language::lsp::LspCapabilities {
                completion: true,
                ..Default::default()
            }),
            documents: HashMap::from([(buffer, document)]),
            restart_count: 0,
            restart_due: None,
            circuit_open: false,
            desired_running: true,
            activate_on_restart: true,
        },
    );
    app.mark_lsp_completion_start(false);
    app.request_lsp(crate::language::lsp::LspFeature::Completion);
    assert_eq!(app.language.completion_start(), Some(ByteOffset(7)));
    assert!(app.ui.lsp_loading.is_none());
}

#[test]
fn completion_anchor_measures_wide_identifiers_in_terminal_cells() {
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("wide.rs");
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text("obj.变量"), Some(path))
        .unwrap();
    app.state.views[view].cursor = ByteOffset("obj.变量".len());
    let owner = crate::app::language::LspProjectionOwner {
        server: "server".into(),
        buffer,
        view,
        revision: app.state.buffers[buffer].text.revision(),
        text: app.state.buffers[buffer].text.source_version(),
        uri: crate::language::lsp::file_uri(app.state.buffers[buffer].path.as_ref().unwrap()),
        language: "rust".into(),
    };
    app.language.fixture_projection(Some(owner.clone()));
    app.language.fixture_completion_source(Some((7, owner)));
    app.mark_lsp_completion_start(false);
    app.language.install_completions(
        "server",
        vec![crate::language::lsp::LspCompletionItem {
            label: "变量名称".into(),
            insert_text: "变量名称".into(),
            command: None,
            filter_text: None,
            sort_text: None,
            detail: String::new(),
            text_edit: None,
            additional_edits: Vec::new(),
            kind: None,
            snippet: false,
            documentation: None,
            resolve_item: None,
            resolved: true,
        }],
        false,
        7,
    );
    app.narrow_lsp_completion();
    assert_eq!(app.ui.language_completion.as_ref().unwrap().typed, 4);
}

#[test]
fn completion_narrows_as_you_type_and_replaces_what_was_typed() {
    use crate::language::lsp::LspCompletionItem;
    let item = |label: &str| LspCompletionItem {
        label: label.into(),
        command: None,
        filter_text: None,
        sort_text: None,
        detail: String::new(),
        insert_text: label.into(),
        text_edit: None,
        additional_edits: Vec::new(),
        kind: None,
        snippet: false,
        documentation: None,
        resolve_item: None,
        resolved: true,
    };
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("main.rs");
    let (buffer, view) = app
        .state
        .open_text(
            crate::editor::text::TextBuffer::from_text("person.na"),
            Some(path),
        )
        .unwrap();
    app.state.views[view].cursor = ByteOffset(9);
    app.set_dashboard_visibility(false);
    let owner = crate::app::language::LspProjectionOwner {
        server: "server".into(),
        buffer,
        view,
        revision: app.state.buffers[buffer].text.revision(),
        text: app.state.buffers[buffer].text.source_version(),
        uri: crate::language::lsp::file_uri(app.state.buffers[buffer].path.as_ref().unwrap()),
        language: "rust".into(),
    };
    app.language.fixture_projection(Some(owner.clone()));
    app.language.fixture_completion_source(Some((7, owner)));

    app.language
        .fixture_capabilities(crate::language::lsp::LspCapabilities {
            position_encoding: crate::editor::text::PositionEncoding::Utf16,
            ..Default::default()
        });
    app.mark_lsp_completion_start(false);
    assert_eq!(app.language.completion_start(), Some(ByteOffset(7)));
    app.language.install_completions(
        "server",
        vec![item("age"), item("name"), item("nickname")],
        false,
        7,
    );
    app.narrow_lsp_completion();

    let labels = |app: &App| {
        app.ui.language_completion.as_ref().map(|menu| {
            menu.items
                .iter()
                .map(|item| item.label.clone())
                .collect::<Vec<_>>()
        })
    };
    assert_eq!(
        labels(&app),
        Some(vec!["name".to_owned(), "nickname".to_owned()]),
        "`na` drops `age` and ranks the whole-word match first"
    );

    app.accept_lsp_completion();
    assert_eq!(app.state.buffers[buffer].text.to_string(), "person.name");
    assert!(app.ui.language_completion.is_none());
}

pub(in crate::app) fn fixture_owned_lsp(
    app: &mut App,
    key: &str,
    buffer: crate::editor::BufferId,
) -> crate::language::lsp::EditSourceFixture {
    let definition = app
        .tooling
        .entries()
        .iter()
        .find(|entry| entry.definition.id == "rust-analyzer")
        .unwrap()
        .definition
        .clone();
    let state = &app.state.buffers[buffer];
    let document = crate::language::lsp::LspDocument {
        path: state.path.clone().unwrap(),
        language_id: "rust".into(),
        version: state.text.revision().0,
        text: state.text.rope_snapshot(),
    };
    let endpoint =
        app.language
            .fixture_transport(key, &document, (buffer, state.text.source_version()));
    app.language.fixture_session(
        key.into(),
        crate::app::language::LspRuntimeState {
            root: app.workspace.active_root().unwrap(),
            root_path: app.state.workspace_root.clone(),
            server_id: definition.id.clone(),
            definition,
            launch: crate::app::language::LspLaunch::Direct {
                executable: "/bin/false".into(),
                managed: false,
            },
            capabilities: Some(crate::language::lsp::LspCapabilities {
                code_action: true,
                execute_command: true,
                selection_ranges: true,
                hover: true,
                completion: true,
                formatting: true,
                ..Default::default()
            }),
            documents: HashMap::from([(buffer, document)]),
            restart_count: 0,
            restart_due: None,
            circuit_open: false,
            desired_running: true,
            activate_on_restart: true,
        },
    );
    endpoint
}

#[test]
fn overlapping_formatting_saves_wait_for_their_own_results() {
    let (_app_dirs, mut app) = app();
    let mut fixture = app.configuration.fixture_snapshot();
    fixture.settings.lsp.format_on_save = true;
    app.configuration.install_fixture(fixture);
    app.set_dashboard_visibility(false);
    let mut pending = Vec::new();
    let mut transports = Vec::new();
    for index in 0..2 {
        let path = app.state.workspace_root.join(format!("format-{index}.rs"));
        fs::write(&path, "old").unwrap();
        let (buffer, _) = app
            .state
            .open_text(TextBuffer::from_text("old"), Some(path.clone()))
            .unwrap();
        app.replace_with_recovered(buffer, "a  b".into()).unwrap();
        let server = format!("formatter-{index}");
        transports.push(fixture_owned_lsp(&mut app, &server, buffer));
        app.language.running(
            &server,
            crate::language::lsp::LspCapabilities {
                formatting: true,
                ..Default::default()
            },
        );
        app.language.select(&server);
        app.process_effect(AppEffect::Save {
            quit_after: false,
            path: None,
            force: false,
        });
        let request = app
            .format_on_save
            .get(&buffer)
            .unwrap()
            .request
            .clone()
            .unwrap();
        pending.push((buffer, path, request));
    }
    assert_eq!(app.format_on_save.len(), 2);
    assert!(
        pending
            .iter()
            .all(|(_, path, _)| fs::read_to_string(path).unwrap() == "old")
    );
    for (transport, (buffer, path, (server, request_id))) in
        transports.into_iter().rev().zip(pending.into_iter().rev())
    {
        app.present_lsp_result_owned(
            &server,
            request_id,
            "textDocument/formatting",
            &crate::language::lsp::file_uri(&path),
            crate::language::lsp::LspFeatureResult::WorkspaceEdit(
                crate::language::lsp::LspWorkspaceEdit {
                    resources: Vec::new(),
                    documents: vec![crate::language::lsp::LspDocumentEdit {
                        uri: crate::language::lsp::file_uri(&path),
                        version: None,
                        edits: vec![crate::language::lsp::LspTextEdit {
                            range: crate::language::lsp::LspRange {
                                start: crate::language::lsp::LspPosition {
                                    line: 0,
                                    character: 1,
                                },
                                end: crate::language::lsp::LspPosition {
                                    line: 0,
                                    character: 3,
                                },
                            },
                            new_text: " ".into(),
                        }],
                    }],
                },
            ),
            Some(transport.context()),
        );
        wait_vfs(&mut app);
        assert_eq!(fs::read_to_string(path).unwrap(), "a b");
        assert!(!app.state.buffers[buffer].dirty);
    }
    assert!(app.format_on_save.is_empty());
}

#[test]
fn save_notifications_describe_written_text_not_newer_unsaved_edits() {
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("saved-snapshot.rs");
    let mut fixture = app.configuration.fixture_snapshot();
    fixture.settings.editor.final_newline = crate::config::FinalNewlinePolicy::Insert;
    app.configuration.install_fixture(fixture);
    fs::write(&path, "old").unwrap();
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("old"), Some(path.clone()))
        .unwrap();
    let transport = fixture_owned_lsp(&mut app, "owner", buffer);
    app.replace_with_recovered(buffer, "written".into())
        .unwrap();
    let revision = app.state.buffers[buffer].text.revision().0;
    app.start_save(false, None, false);
    app.replace_with_recovered(buffer, "newer unsaved text".into())
        .unwrap();
    wait_vfs(&mut app);
    assert_eq!(fs::read_to_string(path).unwrap(), "written\n");
    let saved = transport.saved_document().unwrap();
    assert_eq!(saved.text, "written\n");
    assert_eq!(saved.version, revision);
    assert_eq!(
        app.language.sessions()["owner"].documents[&buffer].text,
        "newer unsaved text"
    );
    assert!(app.language.synced(
        "owner",
        buffer,
        &app.state.buffers[buffer].text.source_version()
    ));
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "newer unsaved text"
    );
    assert!(app.state.buffers[buffer].dirty);
}

#[test]
fn leader_u_c_toggles_completion_while_typing_but_keeps_ctrl_space() {
    let (_app_dirs, mut app) = app();
    let clock = use_completion_test_clock(&mut app);
    let path = app.state.workspace_root.join("completion.rs");
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text(""), Some(path))
        .unwrap();
    app.set_dashboard_visibility(false);
    let mut transport = fixture_owned_lsp(&mut app, "server", buffer);
    app.language.select("server");
    let mut config = app.configuration.fixture_snapshot();
    config.settings.lsp.auto_completion = true;
    config.settings.lsp.auto_start = false;
    app.configuration.install_fixture(config);
    app.sync_lsp_document();

    for key in ["space", "u", "c", "i", "p"] {
        app.handle_configured_key(key.parse().unwrap());
    }
    app.sync_lsp_document();
    assert_eq!(app.state.buffers[buffer].text.to_string(), "p");
    assert_eq!(
        app.state.views[view].mode,
        crate::editor::EditorMode::Insert
    );
    assert!(transport.requested_feature_after_sync().is_none());
    assert!(app.ui.language_completion.is_none());

    app.handle_configured_key("ctrl-space".parse().unwrap());
    assert_eq!(
        transport.requested_feature_after_sync(),
        Some(LspFeature::Completion)
    );
    app.cancel_lsp_completion();

    for key in ["escape", "space", "u", "c", "a", "r"] {
        app.handle_configured_key(key.parse().unwrap());
    }
    app.sync_lsp_document();
    assert_eq!(app.state.buffers[buffer].text.to_string(), "pr");
    clock.advance(Duration::from_millis(120));
    app.process_lsp_completion();
    assert_eq!(
        transport.requested_feature_after_sync(),
        Some(LspFeature::Completion)
    );
    transport.publish_result(
        app.language.request_id(),
        "textDocument/completion",
        &app.active_lsp_document().unwrap().1,
        LspFeatureResult::Completion {
            items: vec![source_completion("print", "print", "0")],
            incomplete: false,
        },
    );
    app.process_lsp_events();
    assert!(app.ui.language_completion.is_some());
}

#[test]
fn inline_diagnostics_off_notice_shows_a_problems_popup_shortcut() {
    let (_app_dirs, mut app) = app();
    app.state
        .open_text(TextBuffer::from_text(""), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    assert_eq!(app.active_input_context(), "editor.normal");
    for key in ["space", "u", "d"] {
        app.handle_configured_key(key.parse().unwrap());
    }
    assert_eq!(
        app.ui.notification.as_deref(),
        Some("Messages beside code: off · Space s d opens Problems")
    );
}

#[test]
fn inline_diagnostics_off_notice_uses_live_editor_key_layers() {
    use crate::app::input::InputCommand;
    use crate::editor::input::Keymap;

    let (_app_dirs, mut app) = app();
    app.state
        .open_text(TextBuffer::from_text("source"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    let stock = ["space", "x", "x"].map(|key| key.parse().unwrap());
    let mut layer = Keymap::default();
    layer.insert_disabled(&stock);
    layer.insert_disabled(&["space", "s", "d"].map(|key| key.parse().unwrap()));
    app.process_effect(AppEffect::Input(InputCommand::PushLayer(Box::new(layer))));

    let toggle = |app: &mut App| {
        for key in ["space", "u", "d"] {
            app.handle_configured_key(key.parse().unwrap());
        }
    };
    toggle(&mut app);
    assert_eq!(
        app.ui.notification.as_deref(),
        Some("Messages beside code: off")
    );
    toggle(&mut app);

    let mut layer = Keymap::default();
    layer.insert(
        &["f6".parse().unwrap()],
        crate::app::command("diagnostic.open").unwrap(),
    );
    app.process_effect(AppEffect::Input(InputCommand::PushLayer(Box::new(layer))));
    toggle(&mut app);
    assert_eq!(
        app.ui.notification.as_deref(),
        Some("Messages beside code: off · f6 opens Problems")
    );
    app.handle_configured_key("f6".parse().unwrap());
    assert_eq!(
        app.ui.picker.as_ref().unwrap().surface,
        crate::ui::PickerSurfaceKind::Problems
    );
}

#[test]
fn insert_completion_toggle_cancels_only_the_automatic_request() {
    for (automatic, failure) in [(true, false), (false, false), (true, true), (false, true)] {
        let (_app_dirs, mut app) = app();
        let path = app.state.workspace_root.join("completion.rs");
        let text = TextBuffer::from_text(if automatic { "" } else { "p" });
        let (buffer, view) = app.state.open_text(text, Some(path)).unwrap();
        app.set_dashboard_visibility(false);
        let transport = fixture_owned_lsp(&mut app, "server", buffer);
        app.language.select("server");
        let mut config = app.configuration.fixture_snapshot();
        config.settings.lsp.auto_completion = true;
        config.settings.lsp.auto_start = false;
        app.configuration.install_fixture(config);
        let mut loaded = crate::config::load_bundled_config().keymaps;
        loaded.entries.push(crate::config::KeymapEntry {
            id: "user.test.toggle-completion".into(),
            context: Some("editor".into()),
            mode: "insert".into(),
            keys: Some("f2".into()),
            command: Some("lsp.auto_completion.toggle".into()),
            arguments: Default::default(),
            unmap: false,
            disable: false,
            pass_through: false,
            desc: None,
        });
        let (keymaps, diagnostic) = crate::app::configuration::compile_keymaps(
            &app.commands,
            &loaded,
            &app.configuration.settings().input.keymaps,
        );
        assert!(diagnostic.is_none(), "{diagnostic:?}");
        app.configuration.install_bindings(keymaps, false);
        let clock = use_completion_test_clock(&mut app);
        app.sync_lsp_document();

        let keys = if automatic {
            ["i", "p"]
        } else {
            ["a", "ctrl-space"]
        };
        for key in keys {
            app.handle_configured_key(key.parse().unwrap());
        }
        app.sync_lsp_document();
        assert_eq!(app.state.buffers[buffer].text.to_string(), "p");
        assert_eq!(
            app.state.views[view].mode,
            crate::editor::EditorMode::Insert
        );
        clock.advance(Duration::from_millis(120));
        app.process_lsp_completion();
        assert_eq!(transport.requested_feature(), Some(LspFeature::Completion));
        assert_eq!(app.language.completion_automatic(), automatic);
        let request = app.language.request_id();
        let document = app.active_lsp_document().unwrap().1;
        assert!(app.language.request_pending(request));
        let failure = failure.then(|| crate::language::lsp::OwnedLspEvent {
            event: crate::language::lsp::LspEvent::RequestFailed {
                server: "server".into(),
                request_id: request,
                method: "textDocument/completion".into(),
                message: "fixture completion failure".into(),
            },
            context: transport.context(),
            reply: None,
        });

        app.handle_configured_key("f2".parse().unwrap());
        assert!(!app.configuration.settings().lsp.auto_completion);
        assert_eq!(app.language.request_pending(request), !automatic);
        if let Some(failure) = failure {
            app.handle_lsp_event(failure);
            assert_eq!(app.ui.notification_error, !automatic);
            let notice = app.ui.notification.as_deref().unwrap();
            if automatic {
                assert_eq!(notice, "Completion while typing: off");
            } else {
                assert!(notice.contains("Couldn't use completions"));
                assert!(
                    app.language
                        .logs()
                        .back()
                        .unwrap()
                        .contains("fixture completion failure")
                );
            }
            continue;
        }

        transport.publish_result(
            request,
            "textDocument/completion",
            &document,
            LspFeatureResult::Completion {
                items: vec![source_completion("print", "print", "0")],
                incomplete: false,
            },
        );
        app.process_lsp_events();
        assert_eq!(app.ui.language_completion.is_some(), !automatic);
    }
}

fn start_completion_resolve_after_trigger_refresh(
    app: &mut App,
) -> (
    crate::editor::BufferId,
    crate::language::lsp::EditSourceFixture,
    crate::language::lsp::LspCompletionItem,
) {
    use crate::language::lsp::LspCapabilities;

    let clock = use_completion_test_clock(app);
    let path = app.state.workspace_root.join("completion.rs");
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text("receiver"), Some(path))
        .unwrap();
    app.state.views[view].mode = crate::editor::EditorMode::Insert;
    app.state.views[view].cursor = ByteOffset(8);
    app.set_dashboard_visibility(false);
    let mut config = app.configuration.fixture_snapshot();
    config.settings.lsp.auto_completion = false;
    config.settings.lsp.auto_start = false;
    app.configuration.install_fixture(config);
    let mut transport = fixture_owned_lsp(app, "server", buffer);
    app.language.running(
        "server",
        LspCapabilities {
            completion: true,
            completion_resolve: true,
            completion_triggers: vec![".".into()],
            ..Default::default()
        },
    );
    app.language.select("server");
    app.sync_lsp_document();

    app.handle_configured_key("ctrl-space".parse().unwrap());
    assert_eq!(
        transport.requested_feature_after_sync(),
        Some(LspFeature::Completion)
    );
    assert!(!app.language.completion_automatic());
    transport.publish_result(
        app.language.request_id(),
        "textDocument/completion",
        &app.active_lsp_document().unwrap().1,
        LspFeatureResult::Completion {
            items: vec![source_completion("receiver", "receiver", "0")],
            incomplete: false,
        },
    );
    app.process_lsp_events();
    assert_eq!(app.active_input_context(), "completion");

    app.handle_configured_key(KeyEvent::character('.'));
    app.sync_lsp_document();
    assert_eq!(app.state.buffers[buffer].text.to_string(), "receiver.");
    clock.advance(Duration::from_millis(120));
    app.process_lsp_completion();
    assert_eq!(
        transport.requested_feature_after_sync(),
        Some(LspFeature::Completion)
    );
    assert!(app.language.completion_automatic());
    let document = app.active_lsp_document().unwrap().1;

    let mut item = source_completion("method", "method()", "0");
    item.resolved = false;
    item.resolve_item = Some(serde_json::json!({"label": "method"}));
    transport.publish_result(
        app.language.request_id(),
        "textDocument/completion",
        &document,
        LspFeatureResult::Completion {
            items: vec![item.clone()],
            incomplete: false,
        },
    );
    app.process_lsp_events();
    assert!(matches!(
        transport.requested_feature_after_sync(),
        Some(LspFeature::CompletionResolve { .. })
    ));
    app.handle_configured_key("down".parse().unwrap());
    (buffer, transport, item)
}

fn deliver_completion_resolve_failure(
    app: &mut App,
    transport: &crate::language::lsp::EditSourceFixture,
    request_id: u64,
    message: &str,
) {
    use crate::language::lsp::{LspEvent, OwnedLspEvent};

    app.handle_lsp_event(OwnedLspEvent {
        event: LspEvent::RequestFailed {
            server: "server".into(),
            request_id,
            method: "completionItem/resolve".into(),
            message: message.into(),
        },
        context: transport.context(),
        reply: None,
    });
    assert!(
        app.language.logs().back().is_some_and(|line| {
            line.contains("completionItem/resolve") && line.contains(message)
        })
    );
}

#[test]
fn completion_preview_failure_is_logged_without_a_notice() {
    let (_dirs, mut app) = app();
    let (_, transport, _) = start_completion_resolve_after_trigger_refresh(&mut app);
    let request_id = app.language.request_id();
    assert!(!app.language.completion_resolve_accepts(request_id));
    app.clear_notice();
    deliver_completion_resolve_failure(
        &mut app,
        &transport,
        request_id,
        r#"{"code":-32801,"message":"content modified"}"#,
    );
    assert!(app.ui.notification.is_none());
    assert!(!app.language.request_pending(request_id));

    app.handle_configured_key("enter".parse().unwrap());
    assert!(matches!(
        transport.requested_feature(),
        Some(LspFeature::CompletionResolve { .. })
    ));
    assert!(app.language.request_id() > request_id);
}

#[test]
fn completion_acceptance_failure_after_typing_is_logged_without_a_notice() {
    let (_dirs, mut app) = app();
    let (buffer, transport, _) = start_completion_resolve_after_trigger_refresh(&mut app);
    let request_id = app.language.request_id();
    app.handle_configured_key("enter".parse().unwrap());
    assert!(app.language.completion_resolve_accepts(request_id));

    app.handle_configured_key(KeyEvent::character('m'));
    assert_eq!(app.state.buffers[buffer].text.to_string(), "receiver.m");
    // A queued reply can arrive before the next document sync updates the projection.
    assert!(
        app.language
            .expects_result("server", request_id, "completionItem/resolve")
    );
    app.clear_notice();
    deliver_completion_resolve_failure(&mut app, &transport, request_id, "obsolete resolve");
    assert!(app.ui.notification.is_none());
    assert!(!app.language.request_pending(request_id));
    assert!(!app.language.completion_resolve_accepts(request_id));
}

#[test]
fn failed_completion_acceptance_after_trigger_refresh_reports_and_can_retry() {
    let (_dirs, mut app) = app();
    let (buffer, mut transport, mut item) =
        start_completion_resolve_after_trigger_refresh(&mut app);
    let document = app.active_lsp_document().unwrap().1;
    let failed_request = app.language.request_id();

    app.handle_configured_key("enter".parse().unwrap());
    assert!(app.language.completion_resolve_accepts(failed_request));
    deliver_completion_resolve_failure(
        &mut app,
        &transport,
        failed_request,
        "fixture resolve failure",
    );
    assert!(app.ui.notification_error);
    assert_eq!(
        app.ui.notification.as_deref(),
        Some("Could not insert the suggestion. Try again.")
    );
    assert!(!app.language.request_pending(failed_request));
    assert_eq!(app.active_input_context(), "completion");

    app.handle_configured_key("enter".parse().unwrap());
    assert_eq!(
        transport.requested_feature_after_sync(),
        Some(LspFeature::CompletionResolve {
            item: item.resolve_item.clone().unwrap(),
        })
    );
    let retry = app.language.request_id();
    assert!(retry > failed_request);
    assert!(app.language.completion_resolve_accepts(retry));
    item.resolved = true;
    transport.publish_result(
        retry,
        "completionItem/resolve",
        &document,
        LspFeatureResult::CompletionResolved(Box::new(item)),
    );
    app.process_lsp_events();
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "receiver.method()"
    );
}

#[test]
fn automatic_completion_waits_for_a_pause_and_requests_the_latest_prefix_once() {
    let (_app_dirs, mut app) = app();
    let clock = use_completion_test_clock(&mut app);
    let path = app.state.workspace_root.join("completion.rs");
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text(""), Some(path))
        .unwrap();
    app.set_dashboard_visibility(false);
    let transport = fixture_owned_lsp(&mut app, "server", buffer);
    app.language.select("server");
    let mut config = app.configuration.fixture_snapshot();
    config.settings.lsp.auto_completion = true;
    config.settings.lsp.auto_start = false;
    app.configuration.install_fixture(config);
    app.state.views[view].mode = crate::editor::EditorMode::Insert;
    app.sync_lsp_document();
    assert!(transport.requested_feature().is_none());

    for typed in ['a', 'b', 'c'] {
        app.handle_key_in_context("editor.insert", KeyEvent::character(typed));
        app.sync_lsp_document();
        clock.advance(Duration::from_millis(80));
        app.process_lsp_completion();
        assert!(transport.requested_feature().is_none());
    }
    clock.advance(Duration::from_millis(40));
    app.process_lsp_completion();
    assert_eq!(transport.requested_feature(), Some(LspFeature::Completion));
    app.process_lsp_completion();
    assert!(transport.requested_feature().is_none());
}

#[test]
fn waiting_lsp_requests_resume_when_their_server_finishes_even_without_progress_ui() {
    use crate::language::lsp::LspPosition;
    use crate::language::lsp::LspRange;
    for display_progress in [true, false] {
        let (_app_dirs, mut app) = app();
        let path = app.state.workspace_root.join("loading.rs");
        let (buffer, _) = app
            .state
            .open_text(TextBuffer::from_text("fn main() {}"), Some(path))
            .unwrap();
        app.set_dashboard_visibility(false);
        let first = fixture_owned_lsp(&mut app, "first", buffer);
        let second = fixture_owned_lsp(&mut app, "second", buffer);
        app.language.select("first");
        let mut fixture = app.configuration.fixture_snapshot();
        fixture.settings.ui.lsp_progress.enabled = display_progress;
        app.configuration.install_fixture(fixture);
        let feature = LspFeature::CodeAction {
            range: LspRange {
                start: LspPosition {
                    line: 0,
                    character: 0,
                },
                end: LspPosition {
                    line: 0,
                    character: 0,
                },
            },
            diagnostics: Vec::new(),
        };
        app.request_lsp(feature);
        assert!(matches!(
            first.requested_feature(),
            Some(LspFeature::CodeAction { .. })
        ));
        assert!(matches!(
            second.requested_feature(),
            Some(LspFeature::CodeAction { .. })
        ));
        for server in ["first", "second"] {
            app.update_lsp_progress(
                server.into(),
                "index".into(),
                LspProgressKind::Begin,
                "Indexing".into(),
                String::new(),
                None,
            );
        }
        app.show_lsp_no_result("first", app.language.request_id());
        assert!(app.lsp_waiting.is_some());
        assert!(app.ui.lsp_loading.is_none());
        if !display_progress {
            assert!(app.ui.lsp_progress.is_empty());
        }
        app.update_lsp_progress(
            "first".into(),
            "index".into(),
            LspProgressKind::End,
            String::new(),
            String::new(),
            None,
        );
        assert!(app.language.server_loading("second"));
        assert!(app.lsp_waiting.is_none());
        assert!(matches!(
            first.requested_feature(),
            Some(LspFeature::CodeAction { .. })
        ));
    }
}

#[test]
fn waiting_lsp_requests_stay_queued_while_their_server_is_starting() {
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("starting.rs");
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("fn main() {}"), Some(path))
        .unwrap();
    app.set_dashboard_visibility(false);
    let endpoint = fixture_owned_lsp(&mut app, "starting", buffer);
    app.language.select("starting");
    let capabilities = app.language.sessions()["starting"]
        .capabilities
        .clone()
        .unwrap();
    app.language.stopped("starting");
    app.request_lsp(crate::language::lsp::LspFeature::CodeAction {
        range: crate::language::lsp::LspRange {
            start: crate::language::lsp::LspPosition {
                line: 0,
                character: 0,
            },
            end: crate::language::lsp::LspPosition {
                line: 0,
                character: 0,
            },
        },
        diagnostics: Vec::new(),
    });
    let due = app.lsp_loading_at.expect("waiting request has a deadline");
    app.update_lsp_progress_animation(due - Duration::from_millis(1));
    assert!(app.ui.lsp_loading.is_none());
    app.update_lsp_progress_animation(due);
    assert!(app.ui.lsp_loading.is_some());
    assert!(app.lsp_waiting.is_some());
    assert!(endpoint.requested_feature().is_none());
    app.language.running("starting", capabilities);
    app.update_lsp_progress_animation(app.clock.monotonic());
    assert!(app.lsp_waiting.is_none());
    assert!(matches!(
        endpoint.requested_feature(),
        Some(crate::language::lsp::LspFeature::CodeAction { .. })
    ));
}

#[test]
fn save_notifications_reach_every_document_owner_after_buffer_switch() {
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("saved.rs");
    fs::write(&path, "old").unwrap();
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("old"), Some(path.clone()))
        .unwrap();
    let first = fixture_owned_lsp(&mut app, "first", buffer);
    let second = fixture_owned_lsp(&mut app, "second", buffer);
    app.replace_with_recovered(buffer, "saved".into()).unwrap();
    app.start_save(false, None, false);
    let other_path = app.state.workspace_root.join("other.rs");
    let (other, _) = app
        .state
        .open_text(TextBuffer::from_text("other"), Some(other_path))
        .unwrap();
    let unrelated = fixture_owned_lsp(&mut app, "unrelated", other);
    app.language.select("unrelated");
    wait_vfs(&mut app);
    assert_eq!(
        first.saved_uri(),
        Some(crate::language::lsp::file_uri(&path))
    );
    assert_eq!(
        second.saved_uri(),
        Some(crate::language::lsp::file_uri(&path))
    );
    assert_eq!(unrelated.saved_uri(), None);
    for server in ["first", "second"] {
        assert_eq!(
            app.language.sessions()[server].documents[&buffer].text,
            "saved"
        );
        assert!(app.language.synced(
            server,
            buffer,
            &app.state.buffers[buffer].text.source_version()
        ));
    }
}

#[test]
fn save_as_detaches_previous_project_ownership_before_sync() {
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("old.rs");
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("text"), Some(path))
        .unwrap();
    let _transport = fixture_owned_lsp(&mut app, "old-project", buffer);
    app.language.select("old-project");
    fs::create_dir(app.state.workspace_root.join("new-project")).unwrap();
    app.start_save(
        false,
        Some(app.state.workspace_root.join("new-project/new.rs")),
        false,
    );
    wait_vfs(&mut app);
    app.sync_lsp_document();
    assert!(
        !app.language.sessions()["old-project"]
            .documents
            .contains_key(&buffer)
    );
}

#[test]
fn explicit_lsp_stop_clears_push_and_pull_diagnostic_sources() {
    use crate::app::diagnostics::DiagnosticBatch;
    use crate::app::diagnostics::DiagnosticDocument;
    use crate::app::diagnostics::DiagnosticValidity;
    for effect in [
        AppEffect::LspStop,
        AppEffect::LspDetach,
        AppEffect::StopSelectedLsp,
    ] {
        let (_app_dirs, mut app) = app();
        let path = app.state.workspace_root.join("problem.rs");
        let (buffer, _) = app
            .state
            .open_text(TextBuffer::from_text("text"), Some(path.clone()))
            .unwrap();
        let _transport = fixture_owned_lsp(&mut app, "owned", buffer);
        app.language.select("owned");
        for prefix in ["lsp.", "lsp-pull:"] {
            let producer = app.language.diagnostic_producer("owned", prefix).unwrap();
            app.diagnostics.activate(producer.clone());
            app.diagnostics
                .publish(
                    DiagnosticBatch {
                        disk_points: Default::default(),
                        producer,
                        uri: crate::language::lsp::file_uri(&path),
                        document: DiagnosticDocument::capture(&app.state, buffer),
                        validity: DiagnosticValidity::UnversionedReport,
                        items: vec![crate::workspace::Diagnostic {
                            uri: crate::language::lsp::file_uri(&path),
                            version: None,
                            range: ByteRange::new(ByteOffset(0), ByteOffset(1)).unwrap(),
                            severity: DiagnosticSeverity::Error,
                            source: "server".into(),
                            code: None,
                            message: "problem".into(),
                            related: Vec::new(),
                            tags: Vec::new(),
                            fixes: Vec::new(),
                            data: None,
                            timestamp: std::time::SystemTime::UNIX_EPOCH,
                        }],
                    },
                    &app.state,
                )
                .unwrap();
        }
        assert_eq!(app.diagnostics.choices().count(), 2);
        if matches!(effect, AppEffect::StopSelectedLsp) {
            app.stop_lsp_sessions_for_server("rust-analyzer");
        } else {
            app.process_effect(effect);
        }
        assert_eq!(app.diagnostics.choices().count(), 0);
    }
}

#[test]
fn code_lens_commands_keep_their_originating_session() {
    use crate::language::lsp::*;
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("lens.rs");
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("fn f() {}"), Some(path.clone()))
        .unwrap();
    let first = fixture_owned_lsp(&mut app, "first", buffer);
    let second = fixture_owned_lsp(&mut app, "second", buffer);
    app.language.select("second");
    let uri = file_uri(&path);
    first.publish_disk_diagnostics(&uri, "fn f() {}", Vec::new());
    let context = app.language.poll_event().unwrap().context;
    let lens = || {
        LspFeatureResult::CodeLens(vec![LspCodeLens {
            range: LspRange {
                start: LspPosition {
                    line: 0,
                    character: 0,
                },
                end: LspPosition {
                    line: 0,
                    character: 2,
                },
            },
            title: "Run".into(),
            resolve_item: None,
            command: Some(LspCommand {
                command: "run-lens".into(),
                arguments: vec![serde_json::json!(42)],
            }),
        }])
    };
    app.present_lsp_result_owned(
        "first",
        1,
        "textDocument/codeLens",
        &uri,
        lens(),
        Some(context.clone()),
    );
    app.accept_picker();
    assert_eq!(first.executed_command().as_deref(), Some("run-lens"));
    assert_eq!(second.executed_command(), None);

    app.present_lsp_result_owned(
        "first",
        2,
        "textDocument/codeLens",
        &uri,
        lens(),
        Some(context),
    );
    let replacement = fixture_owned_lsp(&mut app, "first", buffer);
    app.accept_picker();
    assert_eq!(replacement.executed_command(), None);
    assert_eq!(second.executed_command(), None);
    assert_eq!(
        app.ui.notification.as_deref(),
        Some("This code action is out of date. Ask for the list again.")
    );
}

#[test]
fn code_action_command_waits_for_approval_of_its_edits() {
    code_action_command_waits_for_approval_and_closes_the_consumed_preview_on_failure();
}

#[test]
fn code_action_command_waits_for_approval_and_closes_the_consumed_preview_on_failure() {
    use crate::language::lsp::*;
    for disconnect in [false, true] {
        let (_app_dirs, mut app) = app();
        let path = app.state.workspace_root.join("action.rs");
        let (buffer, _) = app
            .state
            .open_text(TextBuffer::from_text("old"), Some(path.clone()))
            .unwrap();
        let transport = fixture_owned_lsp(&mut app, "action-server", buffer);
        app.language.select("action-server");
        let unrelated = app
            .state
            .open_text(
                TextBuffer::from_text("other"),
                Some(path.with_file_name("unrelated.rs")),
            )
            .unwrap()
            .0;
        drop(fixture_owned_lsp(&mut app, "stopped-server", unrelated));
        let uri = file_uri(&path);
        app.present_lsp_result(
            "action-server",
            1,
            "textDocument/codeAction",
            &uri,
            LspFeatureResult::CodeActions(vec![LspCodeAction {
                title: "edit and command".into(),
                kind: None,
                preferred: false,
                edit: Some(LspWorkspaceEdit {
                    resources: Vec::new(),
                    documents: vec![LspDocumentEdit {
                        uri: uri.clone(),
                        version: None,
                        edits: vec![LspTextEdit {
                            range: LspRange {
                                start: LspPosition {
                                    line: 0,
                                    character: 0,
                                },
                                end: LspPosition {
                                    line: 0,
                                    character: 3,
                                },
                            },
                            new_text: "new".into(),
                        }],
                    }],
                }),
                command: Some(LspCommand {
                    command: "finish-action".into(),
                    arguments: Vec::new(),
                }),
            }]),
        );
        app.accept_picker();
        assert_eq!(transport.executed_command(), None);
        let transport = if disconnect {
            drop(transport);
            None
        } else {
            Some(transport)
        };
        app.accept_workspace_proposal();
        assert_eq!(app.state.buffers[buffer].text.to_string(), "new");
        assert!(app.ui.picker.is_none());
        if let Some(transport) = transport {
            assert_eq!(transport.synced_document().unwrap().text, "new");
            assert_eq!(transport.executed_command(), Some("finish-action".into()));
        } else {
            assert!(app.ui.notification_error);
        }
    }
}

#[test]
fn code_action_command_waits_for_resource_application_and_stops_on_failure() {
    use crate::language::lsp::*;
    for fail in [false, true] {
        let (_app_dirs, mut app) = app();
        let path = app.state.workspace_root.join("action.rs");
        let target = path.with_file_name("renamed.rs");
        fs::write(&path, "old").unwrap();
        let (buffer, _) = app
            .state
            .open_text(TextBuffer::from_text("old"), Some(path.clone()))
            .unwrap();
        app.set_dashboard_visibility(false);
        let transport = fixture_owned_lsp(&mut app, "action-server", buffer);
        app.language.select("action-server");
        app.present_lsp_result(
            "action-server",
            1,
            "textDocument/codeAction",
            &file_uri(&path),
            LspFeatureResult::CodeActions(vec![LspCodeAction {
                title: "rename and command".into(),
                kind: None,
                preferred: false,
                edit: Some(LspWorkspaceEdit {
                    documents: Vec::new(),
                    resources: vec![LspResourceOperation::Rename {
                        old_uri: file_uri(&path),
                        new_uri: file_uri(&target),
                        overwrite: false,
                        ignore_if_exists: false,
                    }],
                }),
                command: Some(LspCommand {
                    command: "after-rename".into(),
                    arguments: Vec::new(),
                }),
            }]),
        );
        app.accept_picker();
        wait_vfs(&mut app);
        app.accept_workspace_proposal();
        assert!(app.ui.picker.is_none());
        assert!(path.exists() && !target.exists());
        assert_eq!(
            transport.executed_command(),
            None,
            "resource is still staged"
        );
        // Accepting a resource edit must release its source, and must not delay an
        // independent text-only action behind the explicitly staged rename.
        app.present_lsp_result(
            "action-server",
            2,
            "textDocument/codeAction",
            &file_uri(&path),
            LspFeatureResult::CodeActions(vec![LspCodeAction {
                title: "independent".into(),
                kind: None,
                preferred: false,
                edit: Some(LspWorkspaceEdit::default()),
                command: Some(LspCommand {
                    command: "independent".into(),
                    arguments: Vec::new(),
                }),
            }]),
        );
        app.accept_picker();
        app.accept_workspace_proposal();
        assert!(app.ui.picker.is_none());
        assert_eq!(transport.executed_command(), Some("independent".into()));
        if fail {
            fs::write(&target, "conflict").unwrap();
        }
        app.process_effect(AppEffect::WorkspaceResourceApply);
        wait_vfs(&mut app);
        if fail {
            assert!(app.ui.notification_error);
            assert_eq!(transport.executed_command(), None);
            assert!(path.exists());
        } else {
            assert!(!path.exists());
            assert_eq!(app.state.buffers[buffer].path.as_ref(), Some(&target));
            assert_eq!(transport.closed_uri(), Some(file_uri(&path)));
            assert_eq!(transport.synced_document().unwrap().path, target);
            assert_eq!(transport.executed_command(), Some("after-rename".into()));
        }
    }
}

#[test]
fn deferred_code_action_commands_belong_to_their_own_resource_proposals() {
    use crate::language::lsp::*;
    let (_app_dirs, mut app) = app();
    let mut fixtures = Vec::new();
    for (request_id, name) in [(1, "first"), (2, "second")] {
        let path = app.state.workspace_root.join(format!("{name}.rs"));
        let target = path.with_file_name(format!("{name}-renamed.rs"));
        fs::write(&path, "old").unwrap();
        let (buffer, _) = app
            .state
            .open_text(TextBuffer::from_text("old"), Some(path.clone()))
            .unwrap();
        let transport = fixture_owned_lsp(&mut app, name, buffer);
        app.language.select(name);
        app.present_lsp_result(
            name,
            request_id,
            "textDocument/codeAction",
            &file_uri(&path),
            LspFeatureResult::CodeActions(vec![LspCodeAction {
                title: name.into(),
                kind: None,
                preferred: false,
                edit: Some(LspWorkspaceEdit {
                    documents: Vec::new(),
                    resources: vec![LspResourceOperation::Rename {
                        old_uri: file_uri(&path),
                        new_uri: file_uri(&target),
                        overwrite: false,
                        ignore_if_exists: false,
                    }],
                }),
                command: Some(LspCommand {
                    command: name.into(),
                    arguments: Vec::new(),
                }),
            }]),
        );
        app.accept_picker();
        wait_vfs(&mut app);
        assert!(
            app.workspace_edits.proposal().is_some(),
            "{name} proposal was not offered: {:?}",
            app.ui.notification
        );
        app.accept_workspace_proposal();
        crate::app::tests::wait_workspace_approval(&mut app);
        assert!(app.ui.picker.is_none());
        assert_eq!(transport.executed_command(), None);
        fixtures.push((transport, path, target));
    }
    // The first resource fails; the second command must still run after its rename.
    fs::write(&fixtures[0].2, "conflict").unwrap();
    app.process_effect(AppEffect::WorkspaceResourceApply);
    wait_vfs(&mut app);
    assert_eq!(fixtures[0].0.executed_command(), None);
    assert!(fixtures[0].1.exists());
    assert_eq!(fixtures[1].0.executed_command(), Some("second".into()));
    assert!(!fixtures[1].1.exists());
    assert!(fixtures[1].2.exists());
}

#[test]
fn selection_expansion_requests_ranges_and_finishes_when_they_arrive() {
    use crate::language::lsp::LspPosition;
    use crate::language::lsp::LspRange;
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("selection.rs");
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text("abc def;"), Some(path.clone()))
        .unwrap();
    app.set_dashboard_visibility(false);
    let _transport = fixture_owned_lsp(&mut app, "owned", buffer);
    app.language.select("owned");
    app.state.views[view].cursor = ByteOffset(5);
    let request_id = app.language.request_id();
    app.process_effect(AppEffect::LspSelectionExpand);
    assert!(app.language.request_id() > request_id);
    assert!(app.state.views[view].selection.is_none());
    app.present_lsp_result(
        "owned",
        app.language.request_id(),
        "textDocument/selectionRange",
        &crate::language::lsp::file_uri(&path),
        LspFeatureResult::Ranges(vec![
            LspRange {
                start: LspPosition {
                    line: 0,
                    character: 4,
                },
                end: LspPosition {
                    line: 0,
                    character: 7,
                },
            },
            LspRange {
                start: LspPosition {
                    line: 0,
                    character: 0,
                },
                end: LspPosition {
                    line: 0,
                    character: 7,
                },
            },
        ]),
    );
    assert_eq!(
        app.state.views[view].selection.unwrap().anchor,
        ByteOffset(4)
    );
    assert_eq!(app.state.views[view].selection.unwrap().head, ByteOffset(6));
    app.process_effect(AppEffect::LspSelectionExpand);
    assert_eq!(
        app.state.views[view].selection.unwrap().anchor,
        ByteOffset(0)
    );
    app.state.views[view].selection = None;
    app.state.views[view].cursor = ByteOffset(1);
    let request_id = app.language.request_id();
    app.process_effect(AppEffect::LspSelectionExpand);
    assert!(
        app.language.request_id() > request_id,
        "ranges for another cursor must be requested again"
    );
}

#[test]
fn explicit_detach_survives_autostart_until_attach() {
    let (_app_dirs, mut app) = app();
    // A Rust server on this machine's PATH would autostart beside the fixture.
    let servers = app
        .tooling
        .entries()
        .iter()
        .filter(|entry| entry.definition.kind == crate::tools::ToolKind::Lsp)
        .cloned()
        .collect::<Vec<_>>();
    app.tooling
        .fixture_retain(|entry| entry.definition.kind != crate::tools::ToolKind::Lsp);
    for mut server in servers {
        server.status = crate::tools::ToolStatus::Available;
        server.definition.executable = "dusty-missing-language-server".into();
        app.tooling.fixture_insert(server);
    }
    prepare_trust_identity(&mut app);
    for root in app.workspace.roots().to_vec() {
        app.workspace.fixture_trust_identity(root.identity);
    }
    app.reconcile_workspace_trust();
    let path = app.state.workspace_root.join("detach.rs");
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("text"), Some(path))
        .unwrap();
    let _transport = fixture_owned_lsp(&mut app, "owned", buffer);
    app.language.select("owned");
    app.process_effect(AppEffect::LspDetach);
    app.sync_lsp_document();
    assert!(!app.language.project_pending());
    assert!(
        !app.language.sessions()["owned"]
            .documents
            .contains_key(&buffer)
    );
    app.language.select("owned");
    app.process_effect(AppEffect::LspAttach);
    assert!(
        app.language.sessions()["owned"]
            .documents
            .contains_key(&buffer)
    );
}

#[test]
fn stopping_a_starting_server_discards_its_launch() {
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("main.rs");
    app.state
        .open_text(
            crate::editor::text::TextBuffer::from_text("fn main() {}"),
            Some(path),
        )
        .unwrap();
    app.set_dashboard_visibility(false);
    app.tooling
        .fixture_retain(|entry| entry.definition.kind != crate::tools::ToolKind::Lsp);
    let false_executable = crate::tools::discover_executable("false").expect("false executable");
    app.tooling.fixture_insert(crate::tools::ToolEntry {
        definition: crate::tools::ToolDefinition {
            id: "automatic-rust".into(),
            name: "Automatic Rust".into(),
            kind: crate::tools::ToolKind::Lsp,
            languages: vec!["rust".into()],
            executable: false_executable.display().to_string(),
            version: None,
            release: None,
            launch_args: Vec::new(),
            format_arguments: Vec::new(),
            probe_args: Vec::new(),
            debug_program_policy: crate::tools::DebugProgramPolicy::default(),
            project_root_markers: vec!["Cargo.toml".into()],
            project_root_strategy: crate::files::ProjectRootStrategy::Cargo,
            install: None,
            pins: Vec::new(),
        },
        status: crate::tools::ToolStatus::Installed(false_executable),
    });
    prepare_trust_identity(&mut app);
    for root in app.workspace.roots().to_vec() {
        app.workspace.fixture_trust_identity(root.identity.clone());
    }
    app.reconcile_workspace_trust();

    app.sync_lsp_document();
    assert!(app.language.project_pending());
    assert!(app.language.active().is_none());
    app.process_effect(AppEffect::LspStop);
    assert!(app.language.is_stopped("automatic-rust"));
    assert!(!app.language.project_pending());
    assert!(!app.language.launch_pending("automatic-rust"));
    wait_vfs(&mut app);
    app.sync_lsp_document();
    assert!(!app.language.project_pending());
}

#[test]
fn lsp_log_selection_keeps_the_same_message_when_old_entries_are_evicted() {
    let (_app_dirs, mut app) = app();
    for index in 0..200 {
        app.append_lsp_log(format!("message {index}"));
    }
    app.show_lsp_logs();
    app.search.picker_move(-1, false);
    app.sync_picker_ui();
    let before = app
        .search
        .picker()
        .unwrap()
        .selected_item()
        .unwrap()
        .clone();
    app.append_lsp_log("new message".into());
    let after = app.search.picker().unwrap().selected_item().unwrap();
    assert_eq!(before.id, after.id);
    assert_eq!(before.label, after.label);
}

#[test]
fn lsp_log_enter_opens_the_full_message() {
    let (_app_dirs, mut app) = app();
    let message = format!("{}final detail", "server startup details ".repeat(40));
    app.append_lsp_log(message.clone());
    app.show_lsp_logs();
    app.handle_configured_key("enter".parse().unwrap());
    let popup = app.input.documentation().expect("full log message");
    assert_eq!(popup.kind, crate::ui::DocumentationPopupKind::Notice);
    assert_eq!(popup.title, "Language server logs");
    assert!(
        popup
            .sections
            .iter()
            .any(|section| section.lines.join(" ") == message)
    );
}

#[test]
fn saves_and_reloads_wait_for_the_same_buffers_completion() {
    for reload_first in [false, true] {
        let (_app_dirs, mut app) = app();
        let root = app.state.workspace_root.clone();
        let original = root.join("a.txt");
        fs::write(&original, "disk").unwrap();
        let (buffer, _) = app
            .state
            .open_text(TextBuffer::from_text("buffer"), Some(original.clone()))
            .unwrap();
        let gate = gate_document_worker(&mut app);
        if reload_first {
            app.start_reload(true);
        } else {
            app.start_save(false, Some(root.join("b.txt")), false);
        }
        app.start_save(false, Some(root.join("c.txt")), true);
        assert!(
            app.ui
                .notification
                .as_deref()
                .unwrap()
                .contains("already pending")
        );
        app.start_reload(true);
        assert!(
            app.ui
                .notification
                .as_deref()
                .unwrap()
                .contains("already pending")
        );
        gate.send(()).unwrap();
        wait_vfs(&mut app);
        assert!(!root.join("c.txt").exists());
        if reload_first {
            assert_eq!(app.state.buffers[buffer].text.to_string(), "disk");
            assert_eq!(app.state.buffers[buffer].path.as_ref(), Some(&original));
        } else {
            assert_eq!(fs::read(root.join("b.txt")).unwrap(), b"buffer");
            assert_eq!(
                app.state.buffers[buffer].path.as_ref(),
                Some(&root.join("b.txt"))
            );
        }
        // Submission resumes after the first result has been reconciled.
        app.start_save(false, Some(root.join("c.txt")), false);
        wait_vfs(&mut app);
        assert_eq!(
            app.state.buffers[buffer].path.as_ref(),
            Some(&root.join("c.txt"))
        );
        assert_eq!(
            fs::read(root.join("c.txt")).unwrap(),
            app.state.buffers[buffer].text.to_bytes()
        );
    }
}

#[test]
fn documentation_scrolling_uses_the_final_completion_box_and_reaches_its_tail() {
    let (_app_dirs, mut app) = app();
    app.state
        .open_text(TextBuffer::from_text(&"line\n".repeat(30)), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    app.handle_event(crate::ui::UiEvent::Resize(80, 24));
    app.ui.language_completion = Some(crate::ui::LanguageCompletionState {
        typed: 0,
        items: (0..16)
            .map(|_| crate::ui::CompletionItem {
                icon: None,
                color: None,
                label: "completion".into(),
                detail: "detail".repeat(12),
            })
            .collect(),
        selected: 0,
        scroll: 0,
    });
    app.input.present_documentation(
        crate::ui::DocumentationPopupKind::Completion,
        "Completion".into(),
        String::new(),
        None,
        [(
            crate::ui::DocumentationMarkupKind::PlainText,
            format!("{}THE-END", "x".repeat(2000)),
        )],
        app.configuration.settings(),
        80,
    );
    app.project_input_documentation();
    app.render_editor_frame();
    for _ in 0..100 {
        app.process_effect(AppEffect::LspDocumentationScroll(1));
        app.render_editor_frame();
    }
    let frame = app.render_editor_frame();
    let (visible, total) = app.documentation_geometry.unwrap();
    assert_eq!(app.input.documentation().unwrap().scroll, total - visible);
    assert!((0..24).any(|y| frame.grid.row_text(y).contains("THE-END")));
}

#[test]
fn recovery_delete_completion_cannot_forget_a_newer_queued_write() {
    let (_app_dirs, mut app) = app();
    app.recovery.skip_maintenance();
    app.state
        .open_text(crate::editor::text::TextBuffer::from_text("base"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    let buffer = app.state.active_buffer_id().expect("buffer");
    let journal = app.recovery.directory().join("recovered-draft.toml");
    app.recovery.retain_recovered(buffer, journal.clone());
    app.invoke_insert_text("A".into());
    app.schedule_recovery_work();
    std::thread::sleep(Duration::from_millis(
        crate::app::documents::recovery::WRITE_DEBOUNCE_MS + 10,
    ));
    app.schedule_recovery_work();
    wait_vfs(&mut app);

    let saved_revision = app.state.buffers[buffer].text.revision();
    app.state.buffers[buffer].mark_saved(saved_revision);
    app.schedule_recovery_work();
    assert!(app.recovery.deleting());

    app.invoke_insert_text("B".into());
    let latest = app.state.buffers[buffer].text.revision();
    app.schedule_recovery_work();
    std::thread::sleep(Duration::from_millis(
        crate::app::documents::recovery::WRITE_DEBOUNCE_MS + 10,
    ));
    app.schedule_recovery_work();
    assert_eq!(app.recovery.revisions().get(&buffer), Some(&latest));
    app.recovery.check_foreign_completions();
    wait_vfs(&mut app);

    let recovered = crate::files::discover_recovery(app.recovery.directory());
    assert_eq!(recovered.records.len(), 1);
    assert_eq!(recovered.records[0].1.revision, latest.0);
    assert_eq!(app.recovery.revisions().get(&buffer), Some(&latest));
    assert_eq!(app.recovery.path(buffer), journal);
    app.schedule_recovery_work();
    assert!(!app.recovery.writing(None));
    app.state.buffers[buffer].mark_saved(latest);
    app.schedule_recovery_work();
    wait_vfs(&mut app);
    assert!(
        !journal.exists(),
        "saving removes the recovered journal, not a new session path"
    );
}

#[test]
fn semantic_window_layout_persistence_is_strict_transactional_and_id_free() {
    let (_source_dirs, mut source) = app();
    let path = source.state.workspace_root.join("editor.rs");
    source
        .state
        .open_text(TextBuffer::from_text("editor"), Some(path))
        .unwrap();
    source.set_dashboard_visibility(false);
    source.open_explorer();
    source.process_effect(crate::app::commands::AppEffect::WindowDock {
        target: "explorer".into(),
        edge: "right".into(),
        size: 27,
    });
    let session = source.capture_session().expect("session");
    assert_eq!(session.window_rules.len(), 1);
    assert_eq!(session.window_rules[0].content_type, "builtin.explorer");
    let encoded = serde_json::to_string(&session.window_rules).expect("encode rules");
    assert!(!encoded.contains("content_id"));
    assert!(!encoded.contains("view_id"));
    assert!(!encoded.contains("window_id"));
    assert!(!encoded.contains("pty"));

    let (_restored_dirs, mut restored) = app();
    restored
        .state
        .open_text(TextBuffer::from_text("restored"), None)
        .unwrap();
    restored.set_dashboard_visibility(false);
    restored.open_explorer();
    let ids = restored
        .window_session
        .native_ids()
        .explorer()
        .expect("fresh runtime ids");
    restored
        .apply_persisted_window_rules(&session.window_rules)
        .expect("apply semantic rules");
    assert_eq!(
        restored
            .window_session
            .graph()
            .window(ids.window)
            .expect("restored")
            .placement,
        WindowPlacement::Docked {
            edge: DockEdge::Right,
            size: 27,
        }
    );

    let before = restored.window_session.native_ids().semantic_defaults(None);
    let hostile = vec![
        PersistedWindowRule {
            content_type: "builtin.explorer".into(),
            placement: PersistedWindowPlacement::Fullscreen,
        },
        PersistedWindowRule {
            content_type: "unknown.surface".into(),
            placement: PersistedWindowPlacement::Hidden,
        },
    ];
    assert!(restored.apply_persisted_window_rules(&hostile).is_err());
    assert_eq!(
        restored.window_session.native_ids().semantic_defaults(None),
        before
    );
    assert_eq!(restored.window_session.native_ids().explorer(), Some(ids));

    let two_fullscreen = vec![
        PersistedWindowRule {
            content_type: "builtin.explorer".into(),
            placement: PersistedWindowPlacement::Fullscreen,
        },
        PersistedWindowRule {
            content_type: "builtin.terminal".into(),
            placement: PersistedWindowPlacement::Fullscreen,
        },
    ];
    let graph_before = restored.window_session.graph().clone();
    assert!(
        restored
            .apply_persisted_window_rules(&two_fullscreen)
            .is_err()
    );
    assert_eq!(restored.window_session.graph(), &graph_before);
    assert_eq!(
        restored.window_session.native_ids().semantic_defaults(None),
        before
    );

    let candidate = restored
        .prepare_configured_window_rules(&crate::config::WindowsConfig {
            rules: vec![crate::config::WindowRuleConfig {
                content_type: "builtin.dashboard".into(),
                placement: crate::config::WindowPlacementConfig::Fullscreen,
            }],
        })
        .expect("configured fullscreen candidate");
    restored
        .window_session
        .accept_current(
            candidate,
            &restored.state.window_version(),
            &mut restored.state,
        )
        .expect("one configured fullscreen");
    let merged_conflict = [PersistedWindowRule {
        content_type: "builtin.explorer".into(),
        placement: PersistedWindowPlacement::Fullscreen,
    }];
    let graph_before_merged = restored.window_session.graph().clone();
    let defaults_before_merged = restored.window_session.native_ids().semantic_defaults(None);
    assert!(
        restored
            .apply_persisted_window_rules(&merged_conflict)
            .is_err()
    );
    assert_eq!(restored.window_session.graph(), &graph_before_merged);
    assert_eq!(
        restored.window_session.native_ids().semantic_defaults(None),
        defaults_before_merged
    );
}

#[test]
fn semantic_content_restore_uses_fresh_ids_and_preserves_unclamped_desired_placement() {
    use crate::persistence::PersistedWindowPlacement;

    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("descriptor-restore.txt");
    std::fs::write(&path, "restored descriptor\n").expect("fixture file");
    app.state
        .open_text(
            TextBuffer::from_text("restored descriptor\n"),
            Some(path.clone()),
        )
        .unwrap();
    app.set_dashboard_visibility(false);
    app.reconcile_editor_windows();
    let old_window = app.window_session.graph().focused().expect("old window");
    let old_view = app
        .window_session
        .graph()
        .window(old_window)
        .expect("old descriptor")
        .view;
    let old_content = app
        .window_session
        .graph()
        .view(old_view)
        .expect("old view")
        .content;

    let mut session = app.capture_session().expect("captured session");
    assert_eq!(session.content_descriptors.len(), 1);
    let desired = PersistedWindowPlacement::Floating {
        x: 90,
        y: 30,
        width: 73,
        height: 19,
    };
    session.content_descriptors[0].desired_placement = desired.clone();
    let encoded = serde_json::to_string(&session.content_descriptors).expect("descriptor JSON");
    for forbidden in [
        "content_id",
        "view_id",
        "window_id",
        "instance_id",
        "capabilities",
    ] {
        assert!(!encoded.contains(forbidden));
    }

    macro_rules! context {
        () => {
            RestoreContext {
                editor: &app.state,
                workspace: &app.workspace,
                input: &app.input,
                windows: &app.window_session,
                configuration: app.configuration.binding_revision(),
            }
        };
    }
    app.persistence.fixture_restore_source(context!());
    app.restore_session(session);
    wait_vfs(&mut app);

    let new_window = app.window_session.graph().focused().expect("fresh window");
    let new_descriptor = app
        .window_session
        .graph()
        .window(new_window)
        .expect("fresh descriptor");
    let new_view = new_descriptor.view;
    let new_content = app
        .window_session
        .graph()
        .view(new_view)
        .expect("fresh view")
        .content;
    assert!(new_window.0 > old_window.0);
    assert!(new_view.0 > old_view.0);
    assert!(new_content.0 > old_content.0);
    // The graph retains the unclamped desire while the compositor publishes a
    // bounded effective rectangle for rendering and input.
    assert_eq!(
        new_descriptor.placement,
        WindowPlacement::Floating(WindowRect {
            x: 90,
            y: 30,
            width: 73,
            height: 19,
        })
    );
    app.reconcile_editor_windows();
    assert_eq!(
        app.compositor_projection()
            .and_then(|projection| projection.window(new_window))
            .expect("clamped restored editor projection")
            .rect,
        WindowRect {
            x: 7,
            y: 5,
            width: 73,
            height: 19,
        }
    );
    assert_eq!(
        app.capture_session()
            .expect("recaptured")
            .content_descriptors[0]
            .desired_placement,
        desired
    );
    assert_eq!(
        app.state.buffers[app.state.active_buffer_id().expect("buffer")]
            .path
            .as_ref(),
        Some(&path)
    );
    app.window_session.graph().validate().expect("valid graph");
}
