//! Tasks behavior and application integration tests.

use crate::app::App;
use crate::app::AppEffect;
#[cfg(unix)]
use crate::app::PickerKind;
use crate::app::startup::StartupTarget;
use crate::app::tests::*;
use crate::editor::text::ByteOffset;
use crate::editor::text::TextBuffer;
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;
use std::time::Instant;
use tempfile::tempdir;

#[cfg(unix)]
#[test]
fn formatter_deadline_saves_the_original_instead_of_its_partial_output() {
    const FORMAT_TIMEOUT_MS: u64 = 500;
    let root = tempdir().unwrap();
    let state_dir = tempdir().unwrap();
    let mut loaded = crate::config::load_bundled_config();
    loaded.config.tasks.insert(
        "save-format".into(),
        crate::config::TaskConfig {
            kind: crate::config::TaskKind::Formatter,
            executable: "/bin/sh".into(),
            arguments: vec![
                "-c".into(),
                concat!(
                    "IFS= read -r edit && IFS= read -r source && { ",
                    "(i=0; while [ ! -e release ] && [ \"$i\" -lt 500 ]; do ",
                    "sleep 0.02; i=$((i + 1)); done; exec 1>&-; : > closed) 2>/dev/null & ",
                    "printf '%s\\n' \"$edit\"; }",
                )
                .into(),
            ],
            cwd: None,
            environment: BTreeMap::new(),
            dependencies: vec![],
            timeout_ms: Some(FORMAT_TIMEOUT_MS),
            stdin: true,
            matcher: None,
        },
    );
    let mut app = App::new(
        StartupTarget::Dashboard {
            root: root.path().into(),
        },
        loaded,
        false,
        state_dir.path().into(),
        false,
        false,
        std::sync::Arc::new(crate::clock::SystemClock),
    )
    .unwrap();
    let mut fixture = app.configuration.fixture_snapshot();
    fixture.settings.lsp.format_on_save = true;
    app.configuration.install_fixture(fixture);
    app.documents.set_formatters(
        "rust".into(),
        vec![crate::app::documents::save_work::Formatter::Tool(
            "save-format".into(),
        )],
    );
    let path = app.state.workspace_root.join("formatted.rs");
    fs::write(&path, "let x=1;\n").unwrap();
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("let x=1;\n"), Some(path.clone()))
        .unwrap();
    app.window_session.observe_size((80, 24));
    app.set_dashboard_visibility(false);
    app.reconcile_editor_windows();
    prepare_trust_identity(&mut app);
    for root in app.workspace.roots().to_vec() {
        app.workspace.fixture_trust_identity(root.identity);
    }
    app.reconcile_workspace_trust();
    app.invoke_insert_text("// edit\n".into());
    app.process_effect(AppEffect::Save {
        quit_after: false,
        path: None,
        force: false,
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while !app
        .tasks
        .output_items("save-format")
        .iter()
        .any(|(row, _)| row.label == "// edit")
    {
        app.process_execution_preflight();
        app.process_job_events();
        assert!(Instant::now() < deadline, "formatter prefix did not arrive");
        thread::yield_now();
    }

    // Keep the job worker between polls until the helper closes stdout. The prefix
    // arrived after the formatter started, so waiting one deadline from here is enough.
    let (paused, waiting) = std::sync::mpsc::sync_channel(0);
    let (resume, resume_rx) = std::sync::mpsc::channel::<()>();
    app.tasks
        .jobs
        .start_checked(
            JobRequest {
                program: "/bin/sh".into(),
                argv0: None,
                arguments: vec!["-c".into(), "exit 0".into()],
                cwd: path.parent().unwrap().into(),
                environment: BTreeMap::new(),
                root_revision: 0,
                stdin: None,
                policy: JobPolicy::default(),
            },
            move |_| {
                paused.send(()).map_err(|err| err.to_string())?;
                let _ = resume_rx.recv_timeout(Duration::from_secs(5));
                Ok(())
            },
        )
        .unwrap();
    waiting.recv_timeout(Duration::from_secs(3)).unwrap();
    let release_at = Instant::now() + Duration::from_millis(FORMAT_TIMEOUT_MS);
    while Instant::now() < release_at {
        thread::yield_now();
    }
    let cwd = path.parent().unwrap();
    fs::write(cwd.join("release"), []).unwrap();
    while !cwd.join("closed").exists() {
        assert!(Instant::now() < deadline, "helper did not close stdout");
        thread::yield_now();
    }
    drop(resume);

    while app.state.buffers[buffer].dirty {
        app.process_job_events();
        app.process_save_work();
        app.process_vfs_results();
        assert!(Instant::now() < deadline, "save did not finish");
        thread::yield_now();
    }
    assert_eq!(fs::read_to_string(path).unwrap(), "// edit\nlet x=1;\n");
    let output = app.tasks.output_items("save-format");
    assert!(output.iter().any(|(row, _)| row.label == "// edit"));
    assert!(
        output
            .iter()
            .any(|(row, _)| row.label == "[save-format · timed out (exit 0)]")
    );
}

#[cfg(unix)]
#[test]
fn successful_task_dependencies_publish_their_matched_diagnostics() {
    let root = tempdir().unwrap();
    let state_dir = tempdir().unwrap();
    fs::write(root.path().join("a.txt"), "éx\n").unwrap();
    let mut loaded = crate::config::load_bundled_config();
    let dependency = crate::config::TaskConfig {
        kind: crate::config::TaskKind::Task,
        executable: "/bin/sh".into(),
        arguments: vec![
            "-c".into(),
            "printf 'a.txt:1:3:warning:dependency warning\\n'".into(),
        ],
        cwd: None,
        environment: BTreeMap::new(),
        dependencies: vec![],
        timeout_ms: Some(2000),
        stdin: false,
        matcher: Some(crate::config::ProblemMatcherConfig {
            pattern: r"(?m)^(?P<path>[^:]+):(?P<line>\d+):(?P<column>\d+):(?P<severity>[^:]+):(?P<message>[^\n]+)$"
                .into(),
            path_group: "path".into(),
            line_group: "line".into(),
            column_group: Some("column".into()),
            column_encoding: None,
            severity_group: Some("severity".into()),
            message_group: "message".into(),
            name_group: None,
            status_group: None,
            duration_group: None,
        }),
    };
    let mut parent = dependency.clone();
    parent.arguments = vec![
        "-c".into(),
        "printf 'a.txt:1:3:warning:parent warning\\n'; printf done > parent-finished".into(),
    ];
    parent.dependencies = vec!["dependency".into()];
    loaded.config.tasks.insert("dependency".into(), dependency);
    loaded.config.tasks.insert("parent".into(), parent);
    let mut app = App::new(
        StartupTarget::Dashboard {
            root: root.path().into(),
        },
        loaded,
        false,
        state_dir.path().into(),
        false,
        false,
        std::sync::Arc::new(crate::clock::SystemClock),
    )
    .unwrap();
    prepare_trust_identity(&mut app);
    for root in app.workspace.roots().to_vec() {
        app.workspace.fixture_trust_identity(root.identity);
    }
    app.reconcile_workspace_trust();
    app.process_effect(AppEffect::TaskRun("parent".into()));
    let deadline = Instant::now() + Duration::from_secs(20);
    while !root.path().join("parent-finished").exists() || app.diagnostics.choices().count() < 2 {
        app.process_execution_preflight();
        app.process_job_events();
        app.process_vfs_results();
        assert!(Instant::now() < deadline, "{:?}", app.ui.notification);
        thread::sleep(Duration::from_millis(2));
    }
    for (_, row, _) in app.diagnostics.choices() {
        assert_eq!(app.diagnostics.point(row, &app.state), Some((0, 1)));
    }
    app.open_builtin_picker(PickerKind::Diagnostics);
    let rows = &app.ui.picker.as_ref().unwrap().rows;
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .any(|row| row.label == "a.txt:1:2" && row.detail == "dependency warning"),
        "{rows:?}"
    );
    assert!(
        rows.iter()
            .any(|row| row.label == "a.txt:1:2" && row.detail == "parent warning"),
        "{rows:?}"
    );
}

#[cfg(unix)]
#[test]
fn clipped_task_output_does_not_fail_the_task_or_block_its_dependent() {
    let root = tempdir().unwrap();
    let state_dir = tempdir().unwrap();
    let mut loaded = crate::config::load_bundled_config();
    let verbose = crate::config::TaskConfig {
        kind: crate::config::TaskKind::Task,
        executable: "/bin/sh".into(),
        arguments: vec![
            "-ec".into(),
            "yes \"$(printf '%4096s' x)\" | head -c 33554432; head -c 2097152 /dev/zero >&2".into(),
        ],
        cwd: None,
        environment: BTreeMap::new(),
        dependencies: vec![],
        timeout_ms: Some(20_000),
        stdin: false,
        matcher: None,
    };
    let parent = crate::config::TaskConfig {
        arguments: vec!["-ec".into(), "printf done > parent-finished".into()],
        dependencies: vec!["verbose".into()],
        ..verbose.clone()
    };
    loaded.config.tasks.insert("verbose".into(), verbose);
    loaded.config.tasks.insert("parent".into(), parent);
    let mut app = App::new(
        StartupTarget::Dashboard {
            root: root.path().into(),
        },
        loaded,
        false,
        state_dir.path().into(),
        false,
        false,
        std::sync::Arc::new(crate::clock::SystemClock),
    )
    .unwrap();
    prepare_trust_identity(&mut app);
    for root in app.workspace.roots().to_vec() {
        app.workspace.fixture_trust_identity(root.identity);
    }
    app.reconcile_workspace_trust();

    app.process_effect(AppEffect::TaskRun("parent".into()));
    let deadline = Instant::now() + Duration::from_secs(20);
    while app.tasks.is_running("parent") {
        app.process_execution_preflight();
        app.process_job_events();
        assert!(Instant::now() < deadline, "{:?}", app.ui.notification);
        thread::yield_now();
    }
    let output = &app.tasks.rows["parent"];
    assert!(
        output.iter().any(|row| row.text == "[verbose · exit 0]"),
        "verbose task did not exit successfully: {:?}",
        output.back().map(|row| &row.text)
    );
    assert_eq!(
        output
            .iter()
            .filter(|row| row.text == "Output too long; some text was cut")
            .count(),
        1
    );
    assert_eq!(app.tasks.statuses["parent"], "succeeded");
    assert!(root.path().join("parent-finished").exists());
}

#[cfg(unix)]
#[test]
fn task_formatter_uses_authorized_worker_and_refuses_reloaded_snapshot() {
    let root = tempdir().unwrap();
    let state_dir = tempdir().unwrap();
    let mut loaded = crate::config::load_bundled_config();
    loaded.config.tasks.insert(
        "owned-dependency".into(),
        crate::config::TaskConfig {
            kind: crate::config::TaskKind::Task,
            executable: PathBuf::from("/bin/sh"),
            arguments: vec![
                "-c".into(),
                "printf dependency-output; printf ok >> dependency-runs".into(),
            ],
            cwd: None,
            environment: BTreeMap::new(),
            dependencies: vec![],
            timeout_ms: Some(2000),
            stdin: false,
            matcher: None,
        },
    );
    loaded.config.tasks.insert(
        "owned-format".into(),
        crate::config::TaskConfig {
            kind: crate::config::TaskKind::Formatter,
            executable: PathBuf::from("/bin/sh"),
            arguments: vec![
                "-c".into(),
                "IFS= read -r input || :; printf ready > ready; while [ ! -f go ]; do :; done; if [ -f invalid ]; then printf '\\377'; else printf XYZ; fi".into(),
            ],
            cwd: None,
            environment: BTreeMap::new(),
            dependencies: vec!["owned-dependency".into()],
            timeout_ms: Some(2000),
            stdin: true,
            matcher: None,
        },
    );
    let mut app = App::new(
        StartupTarget::Dashboard {
            root: root.path().into(),
        },
        loaded,
        false,
        state_dir.path().into(),
        false,
        false,
        std::sync::Arc::new(crate::clock::SystemClock),
    )
    .unwrap();
    app.window_session.observe_size((80, 24));
    let path = root.path().join("source.txt");
    fs::write(&path, "abc").unwrap();
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("abc"), Some(path.clone()))
        .unwrap();
    app.set_dashboard_visibility(false);
    app.reconcile_editor_windows();
    prepare_trust_identity(&mut app);
    for root in app.workspace.roots().to_vec() {
        app.workspace.fixture_trust_identity(root.identity.clone());
    }
    app.reconcile_workspace_trust();
    for stale in [true, false] {
        if stale {
            fs::write(root.path().join("invalid"), "").unwrap();
        }
        app.process_effect(AppEffect::FormatRun("owned-format".into()));
        let deadline = Instant::now() + Duration::from_secs(3);
        while !root.path().join("ready").exists() && Instant::now() < deadline {
            app.process_execution_preflight();
            app.process_job_events();
            thread::sleep(Duration::from_millis(2));
        }
        assert!(
            root.path().join("ready").exists(),
            "{:?}",
            app.ui.notification
        );
        if stale {
            app.state.buffers[buffer].text = TextBuffer::from_text("abc");
        }
        fs::write(root.path().join("go"), "").unwrap();
        while app.tasks.running_count() != 0 && Instant::now() < deadline {
            app.process_job_events();
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(app.tasks.running_count(), 0);
        assert_eq!(
            app.state.buffers[buffer].text.to_string(),
            if stale { "abc" } else { "XYZ" },
            "notification: {:?}; history: {:?}",
            app.ui.notification,
            app.notices.history().collect::<Vec<_>>()
        );
        if stale {
            assert!(
                app.ui
                    .notification
                    .as_ref()
                    .is_some_and(|message| message.contains("formatter document instance")),
                "{:?}",
                app.ui.notification
            );
            fs::remove_file(root.path().join("invalid")).unwrap();
        }
        fs::remove_file(root.path().join("ready")).unwrap();
        fs::remove_file(root.path().join("go")).unwrap();
    }
    assert_eq!(fs::read_to_string(path).unwrap(), "abc");
    assert_eq!(
        fs::read_to_string(root.path().join("dependency-runs")).unwrap(),
        "okok"
    );

    // Restart formats the original document's current text, not the newly focused buffer.
    app.state.buffers[buffer]
        .text
        .restore_text("again")
        .unwrap();
    let (other, view) = app
        .state
        .open_text(TextBuffer::from_text("leave alone"), None)
        .unwrap();
    app.reconcile_editor_windows();
    fs::write(root.path().join("go"), "").unwrap();
    app.process_effect(AppEffect::TaskRestart("owned-format".into()));
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.tasks.is_running("owned-format") && Instant::now() < deadline {
        app.process_execution_preflight();
        app.process_job_events();
        thread::sleep(Duration::from_millis(2));
    }
    assert!(!app.tasks.is_running("owned-format"));
    assert_eq!(app.state.buffers[buffer].text.to_string(), "XYZ");
    assert_eq!(app.state.buffers[other].text.to_string(), "leave alone");
    assert_eq!(app.state.active_view(), Some(view));
    assert_eq!(
        fs::read_to_string(root.path().join("dependency-runs")).unwrap(),
        "okokok"
    );
}

#[cfg(unix)]
#[test]
fn format_run_refuses_an_ordinary_task_without_changing_the_buffer() {
    let root = tempdir().unwrap();
    let state_dir = tempdir().unwrap();
    let mut loaded = crate::config::load_bundled_config();
    loaded.config.tasks.insert(
        "build".into(),
        crate::config::TaskConfig {
            kind: crate::config::TaskKind::Task,
            executable: "/bin/sh".into(),
            arguments: vec![
                "-ec".into(),
                "cat >/dev/null; printf wrong > build-ran".into(),
            ],
            cwd: None,
            environment: BTreeMap::new(),
            dependencies: vec![],
            timeout_ms: Some(2000),
            stdin: false,
            matcher: None,
        },
    );
    let mut app = App::new(
        StartupTarget::Dashboard {
            root: root.path().into(),
        },
        loaded,
        false,
        state_dir.path().into(),
        false,
        false,
        std::sync::Arc::new(crate::clock::SystemClock),
    )
    .unwrap();
    app.window_session.observe_size((80, 24));
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("keep this code\n"), None)
        .unwrap();
    app.set_dashboard_visibility(false);
    app.reconcile_editor_windows();
    prepare_trust_identity(&mut app);
    for root in app.workspace.roots().to_vec() {
        app.workspace.fixture_trust_identity(root.identity);
    }
    app.reconcile_workspace_trust();

    app.process_effect(AppEffect::FormatRun("build".into()));
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.tasks.is_running("build") {
        app.process_execution_preflight();
        app.process_job_events();
        assert!(Instant::now() < deadline, "{:?}", app.ui.notification);
        thread::yield_now();
    }
    assert_eq!(
        app.state.buffers[buffer].text.to_string(),
        "keep this code\n"
    );
    assert!(!root.path().join("build-ran").exists());
    assert_eq!(
        app.ui.notification.as_deref(),
        Some("\"build\" is not a formatter")
    );
}

#[cfg(unix)]
#[test]
fn a_task_inherits_the_shell_environment_and_its_own_settings_win() {
    let root = tempdir().unwrap();
    let state_dir = tempdir().unwrap();
    let mut loaded = crate::config::load_bundled_config();
    loaded.config.tasks.insert(
        "env".into(),
        crate::config::TaskConfig {
            kind: crate::config::TaskKind::Task,
            executable: "/bin/sh".into(),
            arguments: vec![
                "-c".into(),
                "printf '%s|%s' \"$PATH\" \"$HOME\" > env.tmp; mv env.tmp env.txt".into(),
            ],
            cwd: None,
            environment: BTreeMap::from([("HOME".to_owned(), "/task-home".to_owned())]),
            dependencies: vec![],
            timeout_ms: Some(2000),
            stdin: false,
            matcher: None,
        },
    );
    let mut app = App::new(
        StartupTarget::Dashboard {
            root: root.path().into(),
        },
        loaded,
        false,
        state_dir.path().into(),
        false,
        false,
        std::sync::Arc::new(crate::clock::SystemClock),
    )
    .unwrap();
    app.window_session.observe_size((80, 24));
    app.set_dashboard_visibility(false);
    app.reconcile_editor_windows();
    prepare_trust_identity(&mut app);
    for root in app.workspace.roots().to_vec() {
        app.workspace.fixture_trust_identity(root.identity.clone());
    }
    app.reconcile_workspace_trust();
    app.process_effect(AppEffect::TaskRun("env".into()));
    let output = root.path().join("env.txt");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !output.exists() && Instant::now() < deadline {
        app.process_execution_preflight();
        app.process_job_events();
        thread::sleep(Duration::from_millis(2));
    }
    let path = std::env::var("PATH").unwrap();
    assert_eq!(
        fs::read_to_string(output).unwrap(),
        format!("{path}|/task-home")
    );
}

#[cfg(unix)]
#[test]
fn linter_job_and_vfs_publish_only_original_source_then_recover() {
    let root = tempdir().unwrap();
    let state_dir = tempdir().unwrap();
    fs::write(root.path().join("open.txt"), "abc\n").unwrap();
    fs::write(root.path().join("disk.txt"), "abc\n").unwrap();
    let mut loaded = crate::config::load_bundled_config();
    loaded.config.tasks.insert(
        "owned-lint".into(),
        crate::config::TaskConfig {
            kind: crate::config::TaskKind::Linter,
            executable: "/bin/sh".into(),
            arguments: vec![
                "-c".into(),
                "printf 'open.txt:1:1:open message\ndisk.txt:1:1:disk message\n'; if [ -e hold-stderr ]; then sleep 4 >/dev/null & fi".into(),
            ],
            cwd: None,
            environment: BTreeMap::new(),
            dependencies: vec![],
            timeout_ms: Some(2000),
            stdin: false,
            matcher: Some(crate::config::ProblemMatcherConfig {
                pattern: r"(?m)^(?P<path>[^:]+):(?P<line>\d+):(?P<column>\d+):(?P<message>[^\n]+)$"
                    .into(),
                path_group: "path".into(),
                line_group: "line".into(),
                column_group: Some("column".into()),
                column_encoding: None,
                severity_group: None,
                message_group: "message".into(),
                name_group: None,
                status_group: None,
                duration_group: None,
            }),
        },
    );
    let mut app = App::new(
        StartupTarget::Dashboard {
            root: root.path().into(),
        },
        loaded,
        false,
        state_dir.path().into(),
        false,
        false,
        std::sync::Arc::new(crate::clock::SystemClock),
    )
    .unwrap();
    app.window_session.observe_size((80, 24));
    let (buffer, _) = app
        .state
        .open_text(
            TextBuffer::from_text("abc\n"),
            Some(root.path().join("open.txt")),
        )
        .unwrap();
    app.set_dashboard_visibility(false);
    app.reconcile_editor_windows();
    prepare_trust_identity(&mut app);
    for root in app.workspace.roots().to_vec() {
        app.workspace.fixture_trust_identity(root.identity.clone());
    }
    app.reconcile_workspace_trust();
    for (stale, incomplete) in [(true, false), (false, true), (false, false)] {
        let hold = root.path().join("hold-stderr");
        if incomplete {
            fs::write(&hold, []).unwrap();
        }
        app.process_effect(AppEffect::LintRun("owned-lint".into()));
        let deadline = Instant::now() + Duration::from_secs(5);
        if incomplete {
            // The leader exited, but its helper kept stderr open past the deadline.
            let timeout_message = concat!(
                "Task owned-lint timed out. ",
                "No lint results shown: some error output may be missing",
            );
            while app.ui.notification.as_deref() != Some(timeout_message) {
                app.process_execution_preflight();
                app.process_job_events();
                app.process_vfs_results();
                assert!(
                    Instant::now() < deadline,
                    "lint did not warn: {:?}",
                    app.notices.history().collect::<Vec<_>>()
                );
                thread::sleep(Duration::from_millis(2));
            }
            assert!(app.ui.notification_error);
            assert_eq!(app.tasks.linter_count(), 0);
            assert_eq!(app.diagnostics.choices().count(), 0);
            assert!(
                app.tasks
                    .output_items("owned-lint")
                    .iter()
                    .any(|(row, _)| { row.label.contains("open.txt:1:1:open message") })
            );
            fs::remove_file(hold).unwrap();
            continue;
        }
        while app.tasks.linter_count() == 0 && Instant::now() < deadline {
            app.process_execution_preflight();
            app.process_job_events();
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            app.tasks.linter_count(),
            1,
            "{:?}",
            app.notices.history().collect::<Vec<_>>()
        );
        if stale {
            app.state.buffers[buffer].text = TextBuffer::from_text("abc\n");
        }
        let before = TextBuffer::test_materializations();
        while app.tasks.linter_count() != 0 && Instant::now() < deadline {
            app.process_vfs_results();
            app.process_job_events();
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(app.tasks.linter_count(), 0);
        assert_eq!(
            app.diagnostics.choices().count(),
            if stale { 0 } else { 2 },
            "{:?}",
            app.notices.history().collect::<Vec<_>>()
        );
        if stale {
            assert_eq!(TextBuffer::test_materializations(), before);
        }
    }
    assert!(app.diagnostics.choices().all(
        |(_, _, validity)| validity == crate::app::diagnostics::DiagnosticValidity::DiskReport
    ));
    assert_eq!(
        fs::read_to_string(root.path().join("open.txt")).unwrap(),
        "abc\n"
    );
}

// The task fixtures are POSIX shell scripts.
#[cfg(unix)]
#[test]
fn a_task_with_a_matcher_puts_what_it_matched_in_problems() {
    check_task_diagnostics(false);
}

pub(in crate::app) fn check_task_diagnostics(with_dependency: bool) {
    let root = tempdir().unwrap();
    let state_dir = tempdir().unwrap();
    fs::write(root.path().join("notes.txt"), "one\ntwo\n").unwrap();
    let mut loaded = crate::config::load_bundled_config();
    loaded.config.tasks.insert(
        "build".into(),
        crate::config::TaskConfig {
            kind: crate::config::TaskKind::Task,
            executable: "/bin/sh".into(),
            arguments: vec![
                "-c".into(),
                "printf 'notes.txt:2:1: error: broken\n'; exit 1".into(),
            ],
            cwd: None,
            environment: BTreeMap::new(),
            dependencies: vec![],
            timeout_ms: Some(2000),
            stdin: false,
            matcher: Some(crate::config::ProblemMatcherConfig {
                pattern: r"(?m)^(?P<path>[^:]+):(?P<line>\d+):(?P<column>\d+): (?P<severity>\w+): (?P<message>[^\n]+)$"
                    .into(),
                path_group: "path".into(),
                line_group: "line".into(),
                column_group: Some("column".into()),
                column_encoding: None,
                severity_group: Some("severity".into()),
                message_group: "message".into(),
                name_group: None,
                status_group: None,
                duration_group: None,
            }),
        },
    );
    if with_dependency {
        let mut dependency = loaded.config.tasks["build"].clone();
        dependency.arguments = vec!["-c".into(), "printf 'notes.txt:1:1: warning: stdout'; exec 1>&-; printf 'notes.txt:2:1: warning: stderr' >&2".into()];
        loaded.config.tasks.insert("check".into(), dependency);
        let build = loaded.config.tasks.get_mut("build").unwrap();
        build.dependencies = vec!["check".into()];
        build.arguments = vec![
            "-c".into(),
            "printf 'notes.txt:2:1: warning: main task\\n'".into(),
        ];
    }
    let mut app = App::new(
        StartupTarget::Dashboard {
            root: root.path().into(),
        },
        loaded,
        false,
        state_dir.path().into(),
        false,
        false,
        std::sync::Arc::new(crate::clock::SystemClock),
    )
    .unwrap();
    app.window_session.observe_size((80, 24));
    app.set_dashboard_visibility(false);
    app.reconcile_editor_windows();
    prepare_trust_identity(&mut app);
    for root in app.workspace.roots().to_vec() {
        app.workspace.fixture_trust_identity(root.identity.clone());
    }
    app.reconcile_workspace_trust();
    app.process_effect(AppEffect::TaskRun("build".into()));
    let deadline = Instant::now() + Duration::from_secs(3);
    let expected = if with_dependency { 3 } else { 1 };
    while (app.diagnostics.choices().count() < expected || app.tasks.is_running("build"))
        && Instant::now() < deadline
    {
        app.process_execution_preflight();
        app.process_job_events();
        app.process_vfs_results();
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(
        app.diagnostics.choices().count(),
        expected,
        "{:?}",
        app.notices.history().collect::<Vec<_>>()
    );
    // A build that exits 1 still failed, unlike a linter reporting findings.
    let status = if with_dependency {
        "succeeded"
    } else {
        "failed"
    };
    assert!(
        app.tasks
            .task_items()
            .iter()
            .any(|item| item.label == "build" && item.detail == status)
    );
    if with_dependency {
        let messages = app
            .diagnostics
            .choices()
            .map(|(_, diagnostic, _)| diagnostic.message.as_str())
            .collect::<Vec<_>>();
        assert!(messages.contains(&"stdout"));
        assert!(messages.contains(&"stderr"));
        assert!(messages.contains(&"main task"));
    }
}

#[test]
fn matcher_navigation_uses_the_open_buffer_after_its_file_is_deleted() {
    let (_app_dirs, mut app) = app();
    let path = app.state.workspace_root.join("deleted.txt");
    fs::write(&path, "first\nsecond\n").unwrap();
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("first\nsecond\n"), Some(path.clone()))
        .unwrap();
    fs::remove_file(&path).unwrap();
    app.state
        .open_text(TextBuffer::from_text("other"), None)
        .unwrap();
    app.navigate_matcher_source(
        crate::app::picker::MatcherSource {
            path,
            line: 1,
            column: 2,
            encoding: crate::editor::text::PositionEncoding::Utf8,
        },
        crate::app::documents::NavigationOrigin::Editor,
    );
    assert_eq!(app.state.active_buffer_id(), Some(buffer));
    assert_eq!(
        app.state.views[app.state.active_view().unwrap()].cursor,
        ByteOffset(8)
    );
}

use crate::app::tasks::*;
use crate::files::RootIdentity;
use crate::workspace::WorkspaceId;
use crate::workspace::WorkspaceState;
#[test]
fn formatter_stderr_is_visible_without_entering_the_replacement_payload() {
    let root = tempfile::tempdir().unwrap();
    let scope = WorkspaceState::new(
        WorkspaceId(1),
        [("root".into(), RootIdentity::capture(root.path()).unwrap())],
    )
    .unwrap();
    let workspace = Workspace::new(scope, root.path().join("trust"), 1, false, false, 1);
    let mut editor = EditorState::new(root.path().into());
    let (buffer, _) = editor
        .open_text(TextBuffer::from_text("old"), None)
        .unwrap();
    let mut tasks = Tasks::new(&Config::default());
    tasks.fixture_formatter_result("format", buffer, b"formatted", &editor, &workspace, 1);
    tasks.events.push_front(JobEvent::Output {
        job: JobId(1000),
        stream: JobStream::Stderr,
        bytes: b"syntax error at line 4\n".to_vec(),
        truncated: false,
        abandoned: false,
    });
    assert!(matches!(
        tasks.next_update(&workspace, 1),
        Some(TaskUpdate::Output)
    ));
    assert!(
        tasks.output_items("format")[0]
            .0
            .label
            .contains("syntax error")
    );
    let Some(TaskUpdate::Finished { task, .. }) = tasks.next_update(&workspace, 1) else {
        panic!("completion missing")
    };
    assert_eq!(task.output, b"formatted");
}
pub(in crate::app) fn fixture() -> (tempfile::TempDir, EditorState, Workspace, Tasks) {
    let root = tempfile::tempdir().unwrap();
    let scope = WorkspaceState::new(
        WorkspaceId(1),
        [("root".into(), RootIdentity::capture(root.path()).unwrap())],
    )
    .unwrap();
    let workspace = Workspace::new(scope, root.path().join("trust"), 1, false, false, 1);
    let mut editor = EditorState::new(root.path().into());
    let (buffer, _) = editor
        .open_text(TextBuffer::from_text("text"), None)
        .unwrap();
    let mut tasks = Tasks::new(&Config::default());
    tasks.fixture_formatter_result("task", buffer, b"text", &editor, &workspace, 1);
    (root, editor, workspace, tasks)
}
#[test]
fn finished_output_keeps_its_name_exit_status_and_source_location() {
    let (root, _editor, workspace, mut tasks) = fixture();
    tasks.running.get_mut(&JobId(1000)).unwrap().adapter = AdapterContext::Plain;
    tasks.running.get_mut(&JobId(1000)).unwrap().cwd = root.path().join("nested");
    tasks.events.clear();
    tasks.events.push_back(JobEvent::Output {
        job: JobId(1000),
        stream: JobStream::Stderr,
        bytes: b"  --> src/main.rs:2:3\n".to_vec(),
        truncated: false,
        abandoned: false,
    });
    tasks.events.push_back(JobEvent::Exited {
        job: JobId(1000),
        code: Some(7),
        timed_out: false,
    });
    assert!(matches!(
        tasks.next_update(&workspace, 1),
        Some(TaskUpdate::Output)
    ));
    assert!(matches!(
        tasks.next_update(&workspace, 1),
        Some(TaskUpdate::Finished { code: Some(7), .. })
    ));
    let items = tasks.output_items("task");
    assert_eq!(items[1].0.label, "[task · exit 7]");
    let PickerPayload::MatcherSource(source) = &items[0].1 else {
        panic!("source missing")
    };
    assert_eq!(source.path, root.path().join("nested/src/main.rs"));
    assert_eq!((source.line, source.column), (1, 2));
}

#[test]
fn stop_keeps_the_clipping_note_in_the_open_output_footer() {
    let (_dirs, mut app) = app();
    let (buffer, _) = app
        .state
        .open_text(TextBuffer::from_text("text"), None)
        .unwrap();
    let revision = app.configuration.binding_revision();
    app.tasks
        .fixture_formatter_result("task", buffer, b"", &app.state, &app.workspace, revision);
    app.tasks
        .append_output_status("task", "before clipping".into());
    app.show_output_picker("task");
    assert!(app.search.picker_follows_tail());
    app.tasks.events.push_front(JobEvent::Output {
        job: JobId(1000),
        stream: JobStream::Stdout,
        bytes: Vec::new(),
        truncated: true,
        abandoned: false,
    });
    app.stop_task("task");
    app.process_job_events();
    assert!(app.search.picker_follows_tail());
    assert_eq!(
        app.ui.picker.as_ref().unwrap().footer.as_deref(),
        Some("Output too long; some text was cut")
    );
    assert_eq!(app.tasks.statuses["task"], "cancelled");
    let items = app.tasks.output_items("task");
    assert_eq!(items.len(), 2);
    assert_eq!(items[1].0.label, "Output too long; some text was cut");
}

#[cfg(unix)]
#[test]
fn stop_keeps_clipping_before_the_marker_reaches_the_app_queue() {
    let (root, _editor, _workspace, mut tasks) = fixture();
    tasks.jobs = JobSupervisor::new(256);
    tasks.events.clear();
    let job = tasks
        .jobs
        .start(JobRequest {
            program: "/bin/sh".into(),
            argv0: None,
            arguments: vec![
                "-c".into(),
                "i=0; while [ \"$i\" -lt 301 ]; do printf 'x\\n'; i=$((i + 1)); done".into(),
            ],
            cwd: root.path().into(),
            environment: BTreeMap::new(),
            root_revision: 1,
            stdin: None,
            policy: JobPolicy {
                maximum_output_bytes: 600,
                timeout: Duration::from_secs(10),
                ..JobPolicy::default()
            },
        })
        .unwrap();
    let task = tasks.running.remove(&JobId(1000)).unwrap();
    tasks.running.insert(job, task);
    // At least 300 output records precede the marker, so Stop's single poll
    // (at most 256 events) cannot see it.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !tasks.jobs.output_clipped(job) {
        assert!(Instant::now() < deadline, "reader never reached the cap");
        thread::yield_now();
    }
    tasks.stop("task").unwrap();
    let rows = tasks.output_items("task");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0.label, "Output too long; some text was cut");
}

#[test]
fn incomplete_lint_output_warns_instead_of_publishing_partial_results() {
    for (code, timed_out, abandoned, expected) in [
        (
            Some(7),
            false,
            false,
            "lint failed (exit code 7). See task output for details. No lint results shown: output was too long",
        ),
        (
            None,
            true,
            false,
            "Task lint timed out. No lint results shown: output was too long",
        ),
        (
            Some(0),
            false,
            true,
            "No lint results shown: output was too long and some error output may be missing",
        ),
    ] {
        let (_dirs, mut app) = app();
        let (buffer, _) = app
            .state
            .open_text(TextBuffer::from_text("text"), None)
            .unwrap();
        app.tasks.fixture_formatter_result(
            "lint",
            buffer,
            b"",
            &app.state,
            &app.workspace,
            app.configuration.binding_revision(),
        );
        let job = JobId(1000);
        app.tasks.running.get_mut(&job).unwrap().adapter = AdapterContext::Linter {
            lint: true,
            matcher: crate::config::ProblemMatcherConfig {
                pattern: String::new(),
                path_group: "path".into(),
                line_group: "line".into(),
                column_group: None,
                column_encoding: None,
                severity_group: None,
                message_group: "message".into(),
                name_group: None,
                status_group: None,
                duration_group: None,
            },
        };
        app.tasks.events.clear();
        if abandoned {
            app.tasks.events.push_back(JobEvent::Output {
                job,
                stream: JobStream::Stdout,
                bytes: Vec::new(),
                truncated: true,
                abandoned: false,
            });
        }
        app.tasks.events.extend([
            JobEvent::Output {
                job,
                stream: JobStream::Stderr,
                bytes: Vec::new(),
                truncated: true,
                abandoned,
            },
            JobEvent::Exited {
                job,
                code,
                timed_out,
            },
        ]);
        app.process_job_events();
        assert_eq!(
            app.tasks.statuses["lint"],
            if abandoned {
                "process exited"
            } else {
                "failed"
            }
        );
        assert_eq!(app.ui.notification_error, !abandoned);
        assert_eq!(app.ui.notification_warning, abandoned);
        assert_eq!(app.ui.notification.as_deref(), Some(expected));
        if abandoned {
            assert!(app.tasks.output_items("lint").iter().any(|(row, _)| {
                row.label == "Some task output may be missing (standard error); output was too long"
            }));
        }
    }
}

#[test]
fn output_rollover_keeps_the_selected_line_until_it_is_evicted() {
    let (_dirs, mut app) = app();
    for line in 0..10_000 {
        app.tasks
            .append_output_status("build", format!("line {line}"));
    }
    app.show_output_picker("build");
    let selected = PickerItemId("output:build:2".into());
    app.search
        .restore_picker_view(Some((String::new(), Some(selected.clone()))), false);

    app.tasks.append_output_status("build", "next".into());
    app.process_job_events();
    assert_eq!(
        app.search.picker_bookmark().unwrap().1,
        Some(selected.clone())
    );

    app.tasks.append_output_status("build", "last".into());
    app.process_job_events();
    assert_ne!(app.search.picker_bookmark().unwrap().1, Some(selected));
    assert_eq!(
        app.ui.picker.as_ref().unwrap().footer.as_deref(),
        Some("The selected line is no longer available.")
    );
}

#[test]
fn task_output_enter_and_gf_open_the_selected_source() {
    for keys in [vec!["enter"], vec!["escape", "g", "f"]] {
        let (_dirs, mut app) = app();
        let path = app.state.workspace_root.join("task-source.rs");
        fs::write(&path, "first\nsecond\n").unwrap();
        app.tasks.rows.insert(
            "build".into(),
            VecDeque::from([TaskOutputRecord {
                id: 0,
                source: output::source_location("task-source.rs:2:3", &app.state.workspace_root),
                stream: JobStream::Stderr,
                text: "task-source.rs:2:3: error".into(),
                truncated: false,
                capture_notice: None,
            }]),
        );
        app.show_output_picker("build");
        for key in keys {
            app.handle_configured_key(key.parse().unwrap());
        }
        crate::app::tests::wait_vfs(&mut app);
        let buffer = app.state.active_buffer_id().expect("opened source");
        assert_eq!(app.state.buffers[buffer].path.as_ref(), Some(&path));
        assert_eq!(
            app.state.views[app.state.active_view().unwrap()].cursor,
            ByteOffset(8)
        );
    }
}

#[test]
fn task_list_opens_output_and_plain_rows_open_the_full_message() {
    let (_dirs, mut app) = app();
    let name = "build with spaces";
    let message = format!("{}final detail", "a long task message ".repeat(40));
    app.tasks.statuses.insert(name.into(), "succeeded".into());
    app.tasks.rows.insert(
        name.into(),
        VecDeque::from([TaskOutputRecord {
            id: 0,
            source: None,
            stream: JobStream::Stdout,
            text: message.clone(),
            truncated: false,
            capture_notice: None,
        }]),
    );
    app.show_task_picker();
    app.handle_configured_key("enter".parse().unwrap());
    assert_eq!(app.tasks.active_output(), Some(name));
    assert_eq!(
        app.search.picker_surface(),
        crate::ui::PickerSurfaceKind::Output
    );
    app.handle_configured_key("enter".parse().unwrap());
    let popup = app.input.documentation().expect("full task message");
    assert_eq!(popup.kind, crate::ui::DocumentationPopupKind::Notice);
    assert!(
        popup
            .sections
            .iter()
            .any(|section| section.lines.join(" ") == message)
    );
}

#[test]
fn configuration_changes_cancel_pending_statuses_but_keeps_finished_ones() {
    let (_root, _editor, workspace, mut tasks) = fixture();
    tasks.statuses.insert("task".into(), "running:task".into());
    tasks.statuses.insert("queued".into(), "queued".into());
    tasks
        .statuses
        .insert("starting".into(), "starting:build".into());
    tasks.statuses.insert("finished".into(), "succeeded".into());
    tasks.configure(&Config::default());
    for name in ["task", "queued", "starting"] {
        assert_eq!(tasks.statuses[name], "cancelled");
    }
    assert_eq!(tasks.statuses["finished"], "succeeded");
    assert!(tasks.next_update(&workspace, 1).is_none());
    assert_eq!(
        tasks
            .task_items()
            .iter()
            .filter(|item| item.detail == "cancelled")
            .count(),
        3
    );
}
#[test]
fn stopping_a_finished_task_keeps_its_test_results_current() {
    let (root, editor, workspace, mut tasks) = fixture();
    // The cancelled predecessor can still be waiting for its terminal event when
    // its replacement has already finished.
    tasks.events.clear();
    tasks.stop("task").unwrap();
    let buffer = editor.buffers.iter().next().unwrap().0;
    tasks.fixture_formatter_result("task", buffer, b"new", &editor, &workspace, 1);
    assert!(matches!(
        tasks.next_update(&workspace, 1),
        Some(TaskUpdate::Finished { .. })
    ));
    tasks.tests.insert(
        "task".into(),
        vec![TestCaseResult {
            name: "test".into(),
            status: "failed".into(),
            duration: String::new(),
            message: "failure".into(),
            source: Some(crate::app::picker::MatcherSource {
                path: root.path().join("source"),
                line: 0,
                column: 0,
                encoding: crate::editor::text::PositionEncoding::Utf8,
            }),
        }],
    );
    let key = tasks.test_items("task")[0].1.clone();
    assert!(tasks.stop("task").is_err());
    assert_eq!(tasks.test_items("task").len(), 1);
    assert_eq!(tasks.failed_tests().len(), 1);
    let source = tasks.resolve_test(&key).expect("finished test source");
    assert_eq!(source.path, root.path().join("source"));
    assert_eq!((source.line, source.column), (0, 0));
    assert_eq!(source.encoding, crate::editor::text::PositionEncoding::Utf8);
}
#[test]
fn restarted_task_suppresses_the_cancelled_runs_launch_failure() {
    let (_root, editor, workspace, mut tasks) = fixture();
    tasks.events.clear();
    tasks.stop("task").unwrap();
    let buffer = editor.buffers.iter().next().unwrap().0;
    tasks.fixture_formatter_result("task", buffer, b"new", &editor, &workspace, 1);
    tasks.statuses.insert("task".into(), "starting:task".into());
    tasks.events.push_front(JobEvent::Failed {
        job: JobId(1000),
        message: "cancelled before launch".into(),
    });
    assert!(matches!(
        tasks.next_update(&workspace, 1),
        Some(TaskUpdate::Finished { .. })
    ));
    assert_eq!(tasks.statuses["task"], "process exited");
}
#[test]
fn output_tabs_expand_without_altering_the_matcher_payload() {
    let (_root, _editor, workspace, mut tasks) = fixture();
    tasks.running.get_mut(&JobId(1000)).unwrap().adapter = AdapterContext::Plain;
    tasks.running.get_mut(&JobId(1000)).unwrap().output.clear();
    tasks.events.push_front(JobEvent::Output {
        job: JobId(1000),
        stream: JobStream::Stdout,
        bytes: b"A\tB".to_vec(),
        truncated: false,
        abandoned: false,
    });
    assert!(matches!(
        tasks.next_update(&workspace, 1),
        Some(TaskUpdate::Output)
    ));
    assert_eq!(tasks.output_items("task")[0].0.label, "A    B");
    assert_eq!(tasks.running[&JobId(1000)].output, b"A\tB\n");
}
#[test]
fn stopping_with_a_buffered_terminal_event_still_finalizes_cancellation() {
    let root = tempfile::tempdir().unwrap();
    let scope = WorkspaceState::new(
        WorkspaceId(1),
        [("root".into(), RootIdentity::capture(root.path()).unwrap())],
    )
    .unwrap();
    let workspace = Workspace::new(scope, root.path().join("trust"), 1, false, false, 1);
    let mut editor = EditorState::new(root.path().into());
    let (buffer, _) = editor
        .open_text(TextBuffer::from_text("text"), None)
        .unwrap();
    let mut tasks = Tasks::new(&Config::default());
    tasks.fixture_formatter_result("format", buffer, b"text", &editor, &workspace, 1);
    assert!(tasks.stop("format").is_ok());
    assert_eq!(tasks.statuses["format"], "cancelled");
    assert!(tasks.next_update(&workspace, 1).is_none());
}
#[test]
fn identity_formatter_normalizes_bom_and_line_endings() {
    let root = tempfile::tempdir().unwrap();
    let scope = WorkspaceState::new(
        WorkspaceId(1),
        [("root".into(), RootIdentity::capture(root.path()).unwrap())],
    )
    .unwrap();
    let workspace = Workspace::new(scope, root.path().join("trust"), 1, false, false, 1);
    for bytes in [b"a\r\n".as_slice(), b"\xef\xbb\xbfa\r\n".as_slice()] {
        let mut editor = EditorState::new(root.path().into());
        let (buffer, _) = editor
            .open_text(TextBuffer::from_bytes(bytes).unwrap(), None)
            .unwrap();
        let source = FormatterSource::capture(&editor, buffer).unwrap();
        let mut owner = Tasks::new(&Config::default());
        let key = RunKey {
            epoch: Arc::new(()),
            workspace: workspace.version(),
            configuration: 1,
        };
        owner.keys.insert("format".into(), key.clone());
        let task = RunningTask {
            output: bytes.to_vec(),
            cancelled: false,
            key,
            diagnostic_source: None,
            requested: "format".into(),
            name: "format".into(),
            adapter: AdapterContext::Formatter { source },
            root: root.path().into(),
            cwd: root.path().into(),
        };
        let transaction = owner
            .formatter_transaction(&task, &editor, &workspace, 1, TransactionId(1))
            .unwrap()
            .unwrap();
        editor.apply_transaction(&transaction).unwrap();
        assert_eq!(editor.buffers[buffer].text.to_bytes(), bytes);
        assert_eq!(editor.buffers[buffer].text.to_string(), "a\n");
    }
}
#[test]
fn task_owner_rejects_stale_plans_and_formatter_instances_before_materialization() {
    let root = tempfile::tempdir().unwrap();
    let scope = WorkspaceState::new(
        WorkspaceId(1),
        [("root".into(), RootIdentity::capture(root.path()).unwrap())],
    )
    .unwrap();
    let workspace = Workspace::new(scope, root.path().join("trust"), 1, false, false, 1);
    let mut editor = EditorState::new(root.path().into());
    let (buffer, _) = editor
        .open_text(
            TextBuffer::from_text("abc"),
            Some(root.path().join("source")),
        )
        .unwrap();
    let mut config = Config::default();
    config.tasks.insert(
        "task".into(),
        TaskConfig {
            kind: crate::config::TaskKind::Task,
            executable: PathBuf::from("/bin/sh"),
            arguments: vec![],
            cwd: None,
            environment: BTreeMap::new(),
            dependencies: vec![],
            timeout_ms: None,
            stdin: false,
            matcher: None,
        },
    );
    let mut owner = Tasks::new(&config);
    owner.configure(&config);
    owner
        .plan_checked("task", &AdapterContext::Plain, &config, &workspace, 1)
        .unwrap();
    assert!(
        owner
            .plan_checked("task", &AdapterContext::Plain, &config, &workspace, 1)
            .is_err()
    );
    let (step, _) = owner.step("task", &workspace, 1).unwrap();
    assert!(owner.step("task", &workspace, 1).is_err());
    owner.cancel_workspace_tasks();
    let before = TextBuffer::test_materializations();
    assert!(
        owner
            .launch(
                step,
                crate::app::workspace::ExecutionReady::fixture(
                    &workspace,
                    ExecutionPreflightResult {
                        id: crate::process::PreflightId(1),
                        executable: PathBuf::from("/bin/sh"),
                        cwd: root.path().into(),
                        root: root.path().into(),
                        root_revision: workspace.root_revision()
                    }
                ),
                &editor,
                &workspace,
                1
            )
            .is_err()
    );
    assert_eq!(TextBuffer::test_materializations(), before);
    let source = FormatterSource::capture(&editor, buffer).unwrap();
    editor.buffers[buffer].text = TextBuffer::from_text("abc");
    assert!(source.stdin(&editor, 1024).is_err());
    assert_eq!(TextBuffer::test_materializations(), before);
    owner
        .plan_checked("task", &AdapterContext::Plain, &config, &workspace, 1)
        .unwrap();
    let (step, _) = owner.step("task", &workspace, 1).unwrap();
    let key = TestKey {
        name: "task".into(),
        run: step.key.epoch.clone(),
        index: 0,
    };
    owner.tests.insert(
        "task".into(),
        vec![TestCaseResult {
            name: "one".into(),
            status: "ok".into(),
            duration: String::new(),
            message: String::new(),
            source: Some(crate::app::picker::MatcherSource {
                path: root.path().join("source"),
                line: 0,
                column: 0,
                encoding: crate::editor::text::PositionEncoding::Utf8,
            }),
        }],
    );
    assert!(owner.resolve_test(&key).is_some());
    owner.cancel_workspace_tasks();
    assert!(owner.resolve_test(&key).is_none());
}

#[test]
fn problems_uses_workspace_paths_and_drops_failed_tests_after_config_reload() {
    use crate::app::diagnostics::{DiagnosticBatch, DiagnosticDocument, DiagnosticValidity};
    use crate::app::tests::driver::TestSession;
    use crate::editor::text::{ByteRange, PositionEncoding};
    use crate::workspace::{Diagnostic, DiagnosticSeverity};

    let mut loaded = crate::config::load_bundled_config();
    let matcher = crate::config::ProblemMatcherConfig {
        pattern: r"(?m)^(?P<status>\S+) (?P<path>[^:]+):(?P<line>\d+):(?P<column>\d+) (?P<message>[^\n]+)$".into(),
        path_group: "path".into(),
        line_group: "line".into(),
        column_group: Some("column".into()),
        column_encoding: Some(PositionEncoding::Utf8),
        severity_group: None,
        message_group: "message".into(),
        name_group: None,
        status_group: Some("status".into()),
        duration_group: None,
    };
    loaded.config.tasks.insert(
        "unit".into(),
        TaskConfig {
            kind: crate::config::TaskKind::Test,
            executable: crate::files::absolute_test_path("/usr/bin/fixture-test"),
            arguments: vec![],
            cwd: None,
            environment: BTreeMap::new(),
            dependencies: vec![],
            timeout_ms: None,
            stdin: false,
            matcher: Some(matcher.clone()),
        },
    );
    let mut session = TestSession::new(loaded);
    let app = session.application_mut();
    let root = app.state.workspace_root.clone();
    let path = root.join("src/a.rs");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "éx\n").unwrap();
    let (buffer, view) = app
        .state
        .open_text(TextBuffer::from_text("éx\n"), Some(path.clone()))
        .unwrap();
    app.set_dashboard_visibility(false);
    app.reconcile_editor_windows();
    let producer = DiagnosticProducer::new(DiagnosticOwner::new("lsp.fixture").unwrap());
    let uri = crate::language::lsp::file_uri(&path);
    app.diagnostics.activate(producer.clone());
    app.diagnostics
        .publish(
            DiagnosticBatch {
                producer,
                uri: uri.clone(),
                document: DiagnosticDocument::capture(&app.state, buffer),
                validity: DiagnosticValidity::UnversionedReport,
                disk_points: Default::default(),
                items: vec![Diagnostic {
                    uri,
                    version: None,
                    range: ByteRange::new(ByteOffset(2), ByteOffset(3)).unwrap(),
                    severity: DiagnosticSeverity::Warning,
                    source: "fixture".into(),
                    code: None,
                    message: "nearby warning".into(),
                    related: vec![],
                    tags: vec![],
                    fixes: vec![],
                    data: None,
                    timestamp: std::time::SystemTime::UNIX_EPOCH,
                }],
            },
            &app.state,
        )
        .unwrap();
    app.sync_ui_diagnostics();
    let adapter = AdapterContext::Test { matcher };
    app.tasks
        .plan_checked(
            "unit",
            &adapter,
            app.configuration.settings(),
            &app.workspace,
            app.configuration.binding_revision(),
        )
        .unwrap();
    let report = if cfg!(windows) {
        b"FAILED .\\src\\a.rs:1:3 failure\n"
    } else {
        b"FAILED ./src/a.rs:1:3 failure\n"
    };
    let task = RunningTask {
        output: report.to_vec(),
        cancelled: false,
        key: app.tasks.keys["unit"].clone(),
        diagnostic_source: None,
        requested: "unit".into(),
        name: "unit".into(),
        adapter,
        root: root.clone(),
        cwd: root,
    };
    app.tasks.apply_test_result(&task);
    let test_key = app.tasks.failed_tests()[0].3.clone();
    for key in ["space", "x", "X"] {
        session.key(key);
    }
    let app = session.application();
    let rows = &app.ui.picker.as_ref().unwrap().rows;
    let location = format!("src{0}a.rs:1:2", std::path::MAIN_SEPARATOR);
    assert_eq!(rows.len(), 2);
    assert_eq!(
        (rows[0].label.as_str(), rows[0].detail.as_str()),
        (location.as_str(), "test: failure")
    );
    assert_eq!(
        (rows[1].label.as_str(), rows[1].detail.as_str()),
        (location.as_str(), "nearby warning")
    );
    session.key("enter");
    assert_eq!(
        session.application().state.views[view].cursor,
        ByteOffset(2)
    );
    session
        .apply_candidate(crate::config::load_bundled_config())
        .unwrap();
    let app = session.application();
    assert!(app.tasks.resolve_test(&test_key).is_none());
    for key in ["space", "x", "X"] {
        session.key(key);
    }
    let rows = &session.application().ui.picker.as_ref().unwrap().rows;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].detail, "nearby warning");
}
