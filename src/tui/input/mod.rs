mod command;
mod common;
mod confirm;
mod edit;
mod ext_edit;
mod move_mode;
mod navigate;
mod popups;
mod recent;
mod search;
mod select;
mod tracks;
mod triage;

use crossterm::event::KeyModifiers;
use crossterm::event::{KeyCode, KeyEvent};

use super::app::{App, DetailRegion, Mode};

// Import all submodule functions into this module's namespace
// so that submodules can access cross-module functions via `use super::*;`
#[allow(unused_imports)]
use command::*;
#[allow(unused_imports)]
use common::*;
#[allow(unused_imports)]
use confirm::*;
#[allow(unused_imports)]
use edit::*;
use ext_edit::*;
#[allow(unused_imports)]
use move_mode::*;
#[allow(unused_imports)]
use navigate::*;
#[allow(unused_imports)]
use popups::*;
#[allow(unused_imports)]
use recent::*;
#[allow(unused_imports)]
use search::*;
#[allow(unused_imports)]
use select::*;
#[allow(unused_imports)]
use tracks::*;
#[allow(unused_imports)]
use triage::*;

// Re-export public items
pub use common::{multiline_selection_range, selection_cols_for_line};
pub use recent::{RecentEntry, build_recent_entries};

/// Handle a key event in the current mode
/// The layout-change dialog's keys: `Enter` or `r` reloads, `Ctrl+Q` quits,
/// and everything else does nothing. There is no way to keep working in the
/// old layout.
fn handle_layout_change_key(app: &mut App, key: KeyEvent) {
    match (key.code, key.modifiers) {
        (KeyCode::Char('q'), m) if m.contains(KeyModifiers::CONTROL) => {
            app.should_quit = true;
        }
        (KeyCode::Enter, _) | (KeyCode::Char('r'), _) | (KeyCode::Char('R'), _) => {
            app.reload_after_layout_change();
        }
        _ => {}
    }
}

pub fn handle_key(app: &mut App, key: KeyEvent) {
    // Ignore bare modifier key presses (Shift, Ctrl, Alt, etc.)
    if matches!(key.code, KeyCode::Modifier(_)) {
        return;
    }
    app.show_startup_hints = false;

    // The notes layout changed underneath the session: the dialog is the only
    // thing that takes input until the project is reloaded.
    if app.layout_change.is_some() {
        handle_layout_change_key(app, key);
        return;
    }

    // Recovery log overlay intercepts all input
    if app.show_recovery_log {
        handle_recovery_overlay(app, key);
        return;
    }

    // Results overlay intercepts all input
    if app.show_results_overlay {
        handle_results_overlay(app, key);
        return;
    }

    let key = normalize_key(key);
    match &app.mode {
        Mode::Navigate => handle_navigate(app, key),
        Mode::Search => handle_search(app, key),
        Mode::Edit => handle_edit(app, key),
        Mode::Move => handle_move(app, key),
        Mode::Triage => handle_triage(app, key),
        Mode::Confirm => handle_confirm(app, key),
        Mode::Select => handle_select(app, key),
        Mode::Command => handle_command(app, key),
    }
}

/// Handle a bracketed paste event (terminal sends pasted text as a single string).
/// Only active in Edit mode — inserts at cursor with a single undo snapshot.
/// A paste flattened for a one-line input: newlines become spaces, CRs go.
fn single_line(text: &str) -> String {
    text.replace('\n', " ").replace('\r', "")
}

pub fn handle_paste(app: &mut App, text: &str) {
    if text.is_empty() || app.layout_change.is_some() {
        return;
    }
    match app.mode {
        Mode::Edit => {}
        // The one-line prompts outside Edit take a paste as typed text. They
        // keep no cursor (typing appends), so a paste appends too, and the
        // live match count or filter is recomputed once rather than per char.
        Mode::Search => {
            search::paste_into_prompt(app, &single_line(text));
            return;
        }
        Mode::Command => {
            command::paste_into_palette(app, &single_line(text));
            return;
        }
        _ => return,
    }

    // Check if we're in multi-line note editing
    let is_detail_multiline = app
        .detail_state
        .as_ref()
        .is_some_and(|ds| ds.editing && ds.region == DetailRegion::Note)
        && app.edit_target.is_none();

    if is_detail_multiline {
        // A paste that would overrun `limits.note_max_bytes` is rejected whole
        // rather than truncated to fit: keeping the first 12 KB of a 47 KB paste
        // silently drops the tail, which is the data loss the limit exists to
        // avoid causing. The guard reverts and reports it.
        let guard = NoteCapGuard::before(app);
        // Capture current cursor into the undo stack before mutating.
        // Cursor movements don't create snapshots, so the last entry may
        // have a stale position. snapshot()'s dedup updates it in place.
        snapshot_multiline(app);
        // Multi-line: insert text as-is (preserving newlines)
        if let Some(ds) = &mut app.detail_state {
            delete_multiline_selection(ds);
            let offset =
                multiline_pos_to_offset(&ds.edit_buffer, ds.edit_cursor_line, ds.edit_cursor_col);
            ds.edit_buffer.insert_str(offset, text);
            let new_offset = offset + text.len();
            let (new_line, new_col) = offset_to_multiline_pos(&ds.edit_buffer, new_offset);
            ds.edit_cursor_line = new_line;
            ds.edit_cursor_col = new_col;
        }
        snapshot_multiline(app);
        if let Some(guard) = guard {
            guard.enforce(app);
        }
    } else {
        // Capture current cursor into the undo stack before mutating.
        // Cursor movements don't create snapshots, so the last entry may
        // have a stale position. snapshot()'s dedup updates it in place.
        if let Some(eh) = &mut app.edit_history {
            eh.snapshot(&app.edit_buffer, app.edit_cursor, 0);
        }
        // Single-line: replace newlines with spaces, insert at cursor
        let clean = single_line(text);
        app.delete_selection();
        app.edit_buffer.insert_str(app.edit_cursor, &clean);
        app.edit_cursor += clean.len();
        app.edit_selection_anchor = None;
        if let Some(eh) = &mut app.edit_history {
            eh.snapshot(&app.edit_buffer, app.edit_cursor, 0);
        }
        update_autocomplete_filter(app);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::app_on_disk;

    fn key(c: char) -> KeyEvent {
        KeyEvent::from(KeyCode::Char(c))
    }

    /// A paste into `/` used to be dropped: only Edit mode took one, and the
    /// search prompts are Search mode.
    #[test]
    fn a_paste_lands_in_the_slash_search_prompt() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut app = app_on_disk(tmp.path());
        handle_key(&mut app, key('/'));
        assert_eq!(app.mode, Mode::Search);

        handle_key(&mut app, key('x'));
        handle_paste(&mut app, "A-00\n1");

        assert_eq!(
            app.search_input, "xA-00 1",
            "appended, flattened to one line"
        );
        assert_eq!(
            app.search_match_count,
            Some(0),
            "match count follows the paste"
        );
        app.search_input.clear();
        handle_paste(&mut app, "A-001");
        assert_eq!(app.search_match_count, Some(1));
    }

    #[test]
    fn a_paste_lands_in_the_project_search_prompt() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut app = app_on_disk(tmp.path());
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('S'), KeyModifiers::SHIFT),
        );
        assert!(app.project_search_active);

        handle_paste(&mut app, "BAC-b425");

        assert_eq!(app.project_search_input, "BAC-b425");
        assert!(app.search_input.is_empty(), "not the `/` buffer");
    }

    #[test]
    fn a_paste_filters_the_command_palette() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut app = app_on_disk(tmp.path());
        handle_key(&mut app, key('>'));
        assert_eq!(app.mode, Mode::Command);

        handle_paste(&mut app, "undo");

        let cp = app.command_palette.as_ref().expect("palette still open");
        assert_eq!(cp.input, "undo");
        assert_eq!(cp.cursor, 4);
    }

    // --- archived tasks: viewing, and reaching them by `J` --------------

    use crate::tui::app::View;

    const ARCHIVE_A: &str = "# Archive — a\n\n- [x] `A-900` Old work\n  - added: 2026-01-01\n  - note:\n    done long ago\n";

    fn app_with_archive(dir: &std::path::Path) -> App {
        let app = app_on_disk(dir);
        let archive = app.project.frame_dir.join("archive");
        std::fs::create_dir_all(&archive).unwrap();
        std::fs::write(archive.join("a.md"), ARCHIVE_A).unwrap();
        app
    }

    fn jump(app: &mut App, typed: &str) {
        handle_key(app, KeyEvent::new(KeyCode::Char('J'), KeyModifiers::SHIFT));
        handle_paste(app, typed);
        handle_key(app, KeyEvent::from(KeyCode::Enter));
    }

    #[test]
    fn jump_opens_an_archived_task_read_only() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut app = app_with_archive(tmp.path());
        app.view = View::Track(0);

        jump(&mut app, "a-900");

        assert_eq!(app.view, View::ArchivedDetail);
        let a = app.archived_detail.as_ref().expect("archived task loaded");
        assert_eq!(a.task.id.as_deref(), Some("A-900"));
        assert_eq!(a.file, "archive/a.md");
        assert!(!app.status_is_error);
    }

    #[test]
    fn edit_and_state_keys_do_nothing_to_an_archived_task() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut app = app_with_archive(tmp.path());
        app.view = View::Track(0);
        jump(&mut app, "A-900");
        let before = std::fs::read_to_string(app.project.frame_dir.join("archive/a.md")).unwrap();

        for c in ['e', 'x', 'o', 'b', '~', ' ', 'n', 't', 'd', '@', 'a', 'm'] {
            handle_key(&mut app, key(c));
            assert_eq!(app.mode, Mode::Navigate, "{c:?} must not start an edit");
            assert_eq!(
                app.view,
                View::ArchivedDetail,
                "{c:?} must not leave the view"
            );
        }
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('D'), KeyModifiers::SHIFT),
        );
        assert!(app.dep_popup.is_none());

        assert_eq!(
            std::fs::read_to_string(app.project.frame_dir.join("archive/a.md")).unwrap(),
            before
        );
        assert!(
            app.status_message
                .as_deref()
                .unwrap_or("")
                .contains("read-only")
        );
    }

    #[test]
    fn esc_returns_to_the_view_the_archived_task_was_opened_from() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut app = app_with_archive(tmp.path());
        app.open_detail("a".into(), "A-001".into());
        let crumbs = app.detail_state.as_ref().unwrap().return_view.clone();

        jump(&mut app, "A-900");
        assert_eq!(app.view, View::ArchivedDetail);
        handle_key(&mut app, KeyEvent::from(KeyCode::Esc));

        assert_eq!(
            app.view,
            View::Detail {
                track_id: "a".into(),
                task_id: "A-001".into()
            }
        );
        assert_eq!(app.detail_state.as_ref().unwrap().return_view, crumbs);
        assert!(app.archived_detail.is_none());
    }

    /// The suggestions match titles too, so the highlighted one can be a task
    /// that merely mentions the typed ID. A full ID must win over that.
    #[test]
    fn a_typed_id_beats_a_suggestion_whose_title_mentions_it() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut app = app_with_archive(tmp.path());
        // A-000 sorts first and its title names both IDs.
        let track = "# A\n\n## Backlog\n\n- [ ] `A-000` follow-up to A-001 and A-900\n- [ ] `A-001` One\n\n## Done\n";
        std::fs::write(app.project.frame_dir.join("tracks/a.md"), track).unwrap();
        app.project.tracks = vec![("a".into(), crate::parse::parse_track(track))];
        app.view = View::Track(0);

        jump(&mut app, "A-001");
        assert_eq!(get_cursor_task_id(&mut app).as_deref(), Some("A-001"));

        jump(&mut app, "A-900");
        assert_eq!(app.view, View::ArchivedDetail, "the archive, not A-000");
    }

    #[test]
    fn a_partial_id_still_completes_to_a_live_task() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut app = app_with_archive(tmp.path());
        app.view = View::Track(0);

        jump(&mut app, "A-00");

        assert_eq!(app.view, View::Track(0));
        assert_eq!(get_cursor_task_id(&mut app).as_deref(), Some("A-001"));
    }

    #[test]
    fn an_id_in_no_track_or_archive_says_so() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut app = app_with_archive(tmp.path());
        app.view = View::Track(0);

        jump(&mut app, "A-777");

        assert_eq!(app.view, View::Track(0));
        assert!(app.status_is_error);
        assert!(
            app.status_message
                .as_deref()
                .unwrap()
                .contains("any track or archive")
        );
    }
}
