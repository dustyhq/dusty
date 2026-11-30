use super::*;
use crate::app::persistence::tests::{poll_until, startup_with_saved_layout, submit_ex};
use crate::app::picker::{MatcherSource, PickerPayload};
use crate::app::tests::driver::TestSession;
use crate::app::tests::{app, wait_vfs};
use crate::editor::text::PositionEncoding;
use crate::ui::{PickerPreviewBody, Style};
use crate::workspace::{PickerAction, PickerItem, PickerItemId, PickerItemKind};
use std::fs;

fn png(path: &Path) {
    use std::io::Write;
    fn chunk(output: &mut Vec<u8>, name: &[u8; 4], data: &[u8]) {
        output.extend((data.len() as u32).to_be_bytes());
        output.extend(name);
        output.extend(data);
        let mut crc = 0xffffffffu32;
        for byte in name.iter().chain(data) {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = if crc & 1 == 0 {
                    crc >> 1
                } else {
                    (crc >> 1) ^ 0xedb88320
                };
            }
        }
        output.extend((!crc).to_be_bytes());
    }
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    chunk(&mut png, b"IHDR", &[0, 0, 0, 2, 0, 0, 0, 1, 8, 2, 0, 0, 0]);
    let mut pixels = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    pixels.write_all(&[0, 255, 0, 0, 0, 0, 255]).unwrap();
    chunk(&mut png, b"IDAT", &pixels.finish().unwrap());
    chunk(&mut png, b"IEND", &[]);
    fs::write(path, png).unwrap();
}

fn settle(app: &mut App, mut ready: impl FnMut(&mut App) -> bool) {
    poll_until(app, |app| {
        app.process_vfs_results();
        app.reconcile_editor_windows();
        app.process_media();
        ready(app)
    });
}

fn picker(app: &mut App, path: &Path) {
    app.install_picker(
        "Files".into(),
        vec![(
            PickerItem {
                id: PickerItemId("media".into()),
                label: "photo.png".into(),
                detail: String::new(),
                source: String::new(),
                badge: String::new(),
                action: PickerAction::None,
                kind: PickerItemKind::Entry,
            },
            PickerPayload::MatcherSource(MatcherSource {
                path: path.to_owned(),
                line: 0,
                column: 0,
                encoding: PositionEncoding::Utf8,
            }),
        )],
    );
}

fn check_tab(app: &App) {
    let window = app.state.focused_window().unwrap();
    let content = app
        .window_session
        .graph()
        .content_for_window(window)
        .unwrap();
    assert_eq!(content.content_type.as_str(), "builtin.media");
    assert_eq!(content.adapter, crate::windows::ContentAdapterKind::Media);
    assert_eq!(app.active_input_context(), "media");
}

#[test]
fn command_opens_a_png_and_still_opens_text_as_text() {
    let (_dirs, mut app) = app();
    let root = app.state.workspace_root.clone();
    png(&root.join("photo.png"));
    fs::write(root.join("note.txt"), "some text").unwrap();
    submit_ex(&mut app, "e photo.png");
    settle(&mut app, |app| app.focused_media().is_some());
    check_tab(&app);
    submit_ex(&mut app, "e note.txt");
    wait_vfs(&mut app);
    assert_eq!(
        app.state.buffers[app.state.active_buffer_id().unwrap()]
            .text
            .to_string(),
        "some text"
    );
}

#[test]
fn explorer_waits_for_the_media_tab_and_then_focuses_it() {
    let (_dirs, mut app) = app();
    let path = app.state.workspace_root.join("photo.png");
    png(&path);
    app.open_explorer();
    poll_until(&mut app, |app| {
        app.process_explorer_result();
        app.explorer.tree().id_for_path(&path).is_some()
    });
    app.explorer
        .select(app.explorer.tree().id_for_path(&path).unwrap());
    app.explorer_open_file(false);
    assert!(app.window_session.explorer_focused());
    settle(&mut app, |app| app.focused_media().is_some());
    check_tab(&app);
}

#[test]
fn picker_previews_a_png_then_opens_it() {
    let (_dirs, mut app) = app();
    app.window_session.observe_size((100, 30));
    let path = app.state.workspace_root.join("photo.png");
    png(&path);
    picker(&mut app, &path);
    settle(&mut app, |app| {
        app.ui.picker.as_ref().and_then(|picker| picker.preview.as_ref()).is_some_and(|preview| {
            matches!(&preview.body, PickerPreviewBody::Media(media) if media.picture.is_some())
        })
    });
    app.accept_picker();
    settle(&mut app, |app| app.focused_media().is_some());
    check_tab(&app);
    assert!(app.search.preview_media.is_none());
}

#[test]
fn media_keys_zoom_fit_and_leave_the_command_line_available() {
    let mut session = TestSession::new(crate::config::load_bundled_config());
    let app = session.application_mut();
    let path = app.state.workspace_root.join("photo.png");
    png(&path);
    let buffer = app.open_media(path, MediaKind::Image, 100, true).unwrap();
    app.reconcile_editor_windows();
    session.key("+");
    assert!(session.application().media.views[&buffer].zoom > 1.0);
    session.key("0");
    assert_eq!(session.application().media.views[&buffer].zoom, 1.0);
    session.key(":");
    assert!(session.application().ui.prompt.is_some());
}

/// A media tab keeps the status line every file has, in a mode of its own and without a
/// cursor position, and its own details sit on the row above.
#[test]
fn a_media_tab_keeps_the_status_line() {
    let mut session = TestSession::new(crate::config::load_bundled_config());
    let app = session.application_mut();
    let path = app.state.workspace_root.join("photo.png");
    png(&path);
    let buffer = app.open_media(path, MediaKind::Image, 100, true).unwrap();
    settle(app, |app| app.ui.media[&buffer].picture.is_some());
    let frame = session.frame();
    let last = frame.grid.height() - 1;
    let status = frame.grid.row_text(last);
    assert!(status.contains("MEDIA"), "{status}");
    assert!(status.contains("photo.png"), "{status}");
    assert!(!status.contains("1:1"), "{status}");
    let details = frame.grid.row_text(last - 1);
    assert!(details.contains("PNG"), "{details}");
    // The cursor stays on screen, on the first cell of the details: the picture's name.
    let (x, y, _) = frame.cursor.expect("a focused media tab keeps the cursor");
    assert_eq!(y, last - 1);
    assert_eq!(frame.grid.get(x, y).unwrap().symbol, "p");
    session.key(":");
    let frame = session.frame();
    let status = frame.grid.row_text(frame.grid.height() - 1);
    assert!(status.contains("COMMAND"), "{status}");
}

#[test]
fn a_media_session_round_trips_and_a_legacy_session_still_opens() {
    let (_dirs, mut app) = app();
    let root = app.state.workspace_root.clone();
    let path = root.join("photo.png");
    png(&path);
    app.open_media(path, MediaKind::Image, 100, true).unwrap();
    app.reconcile_editor_windows();
    let captured = app.capture_session().unwrap();
    let state = tempfile::tempdir().unwrap();
    let bytes = serde_json::to_vec(&crate::persistence::PersistedState {
        session: Some(captured.clone()),
        ..Default::default()
    })
    .unwrap();
    fs::write(
        state.path().join(crate::app::persistence::STATE_FILE),
        bytes,
    )
    .unwrap();
    let mut restarted = startup_with_saved_layout(&root, state.path(), false, false, true);
    restarted.load_persistence();
    settle(&mut restarted, |app| {
        app.process_persistence_events();
        app.focused_media().is_some()
    });
    check_tab(&restarted);
    assert_eq!(restarted.capture_session(), Some(captured));

    let mut old = serde_json::to_value(restarted.capture_session().unwrap()).unwrap();
    old.as_object_mut().unwrap().remove("content_descriptors");
    let session = serde_json::from_value::<crate::persistence::PersistedSession>(old).unwrap();
    assert!(session.content_descriptors.is_empty());
}

#[test]
fn resized_view_keeps_pixels_and_only_hints_after_300_ms() {
    let mut session = TestSession::new(crate::config::load_bundled_config());
    let app = session.application_mut();
    let path = app.state.workspace_root.join("photo.png");
    png(&path);
    let buffer = app.open_media(path, MediaKind::Image, 100, true).unwrap();
    settle(app, |app| app.ui.media[&buffer].picture.is_some());
    // Hold a real previous picture, but withhold the resize reply to exercise the
    // frame drawn while a worker is still busy. Use the harness clock, not sleeps.
    let app = session.application_mut();
    app.media.views.get_mut(&buffer).unwrap().hold_resize();
    session.resize(90, 25);
    session.application_mut().process_media();
    session.advance_input(Duration::from_millis(299));
    session.application_mut().process_media();
    let frame = session.frame();
    assert!(
        (0..frame.grid.height()).any(|y| (0..frame.grid.width()).any(|x| {
            frame
                .grid
                .get(x, y)
                .is_some_and(|cell| matches!(cell.style, Style::Terminal(_)))
        }))
    );
    assert_eq!(session.application().ui.media[&buffer].hint, None);
    session.advance_input(Duration::from_millis(1));
    session.application_mut().process_media();
    let frame = session.frame();
    assert!((0..frame.grid.height()).any(|y| frame.grid.row_text(y).contains("Loading…")));
}

#[test]
fn space_toggles_playback_with_a_fake_sound_output() {
    let mut session = TestSession::new(crate::config::load_bundled_config());
    let app = session.application_mut();
    let path = app.state.workspace_root.join("sound.wav");
    let buffer = app.open_media(path, MediaKind::Audio, 0, true).unwrap();
    app.media.views.get_mut(&buffer).unwrap().use_fake_audio();
    app.reconcile_editor_windows();
    session.key("space");
    assert!(session.application().media.views[&buffer].playing);
    session.key("space");
    assert!(!session.application().media.views[&buffer].playing);
}
