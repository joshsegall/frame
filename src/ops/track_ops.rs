use std::fs;
use std::path::Path;

use crate::io::config_io;
use crate::io::project_io::ProjectError;
use crate::model::config::{ProjectConfig, TrackConfig};
use crate::model::track::{SectionKind, Track, TrackNode};

/// Error type for track operations
#[derive(Debug, thiserror::Error)]
pub enum TrackError {
    #[error("track not found: {0}")]
    NotFound(String),
    #[error("track ID already exists: {0}")]
    AlreadyExists(String),
    #[error("a track file already exists at {0} — it has no entry in project.toml")]
    FileExists(String),
    #[error("invalid state transition: {0}")]
    InvalidTransition(String),
    #[error("invalid position: {0}")]
    InvalidPosition(String),
    #[error("track is not empty: {0}")]
    NotEmpty(String),
    #[error("prefix collision: {0}")]
    PrefixCollision(String),
    #[error("project error: {0}")]
    ProjectError(#[from] ProjectError),
}

/// Result summary for a prefix rename operation
#[derive(Debug, Default)]
pub struct RenameResult {
    pub tasks_renamed: usize,
    pub deps_updated: usize,
    pub tracks_affected: usize,
}

/// Create a new track: creates the .md file and adds it to config.
pub fn new_track(
    frame_dir: &Path,
    doc: &mut toml_edit::DocumentMut,
    config: &mut ProjectConfig,
    track_id: &str,
    name: &str,
) -> Result<Track, TrackError> {
    // Check for duplicate
    if config.tracks.iter().any(|t| t.id == track_id) {
        return Err(TrackError::AlreadyExists(track_id.to_string()));
    }

    let file_path = format!("tracks/{}.md", track_id);

    // And for a file with no entry pointing at it. Frame will not load such a
    // file, so the config check above cannot see it — but the write below is
    // unconditional, and it is somebody's content. It is what an interrupted
    // `fr track new` leaves behind, and what a hand-edited `project.toml` that
    // dropped a row leaves behind, and in both cases the tasks are still in it.
    //
    // Refusing rather than adopting the file: adopting would mean inventing a
    // config row for content this command never saw, under a name the caller
    // chose for a *new* track. `fr check` reports the orphan and can say more
    // about it than a create can.
    if frame_dir.join(&file_path).exists() {
        return Err(TrackError::FileExists(file_path));
    }

    let track_config = TrackConfig {
        id: track_id.to_string(),
        name: name.to_string(),
        state: "active".to_string(),
        file: file_path.clone(),
    };

    // Create the track file
    let full_path = frame_dir.join(&file_path);
    if let Some(parent) = full_path.parent() {
        crate::io::dryrun::create_dir_all(parent).map_err(ProjectError::IoError)?;
    }
    let content = format!("# {}\n\n## Backlog\n\n## Parked\n\n## Done\n", name);
    crate::io::recovery::atomic_write(&full_path, content.as_bytes())
        .map_err(ProjectError::IoError)?;

    // Generate prefix and update config
    let existing_prefixes: Vec<String> = config.ids.prefixes.values().cloned().collect();
    let prefix = generate_prefix(track_id, &existing_prefixes);

    config_io::add_track_to_config(doc, &track_config);
    config_io::set_prefix(doc, track_id, &prefix);
    config.tracks.push(track_config);
    config.ids.prefixes.insert(track_id.to_string(), prefix);

    let mut track = crate::parse::parse_track(&content);
    crate::io::project_io::attach_track(frame_dir, &mut track);
    Ok(track)
}

/// Whether a track accepts new tasks.
///
/// A shelved track is paused work and an archived one is closed; neither should
/// receive a task by add, triage, import, or cross-track move. A stale target
/// is the common cause, which is why this is an error rather than a silent
/// write.
///
/// One predicate, three consumers: the CLI's `reject_add_to_shelved`, and both
/// of the TUI's cross-track-move target lists. Those lists used to filter on
/// `state != "archived"`, so the TUI offered shelved tracks and completed a move
/// the CLI refuses — `tests/parity.rs` caught it, and `7071675` is the same
/// disagreement with the surfaces the other way round.
pub fn accepts_new_tasks(state: &str) -> bool {
    state == "active"
}

/// Whether a track's tasks may be *in progress*.
///
/// A shelved track is paused work, so nothing in it is being worked on. This is
/// the companion to [`accepts_new_tasks`] and a separate question: shelving
/// keeps new tasks out, and this keeps the existing ones from being started
/// where nobody is looking — a `[>]` task in a shelved track is invisible to
/// `fr ready`, which is exactly where an in-progress task should show up.
///
/// One predicate, two consumers: the CLI's `cmd_state` and the TUI's
/// `task_state_action`. The CLI refused first and the TUI did not, and the
/// Recent view is what made that reachable — it lists done tasks from every
/// loaded track, shelved ones included, so opening one leaves a shelved track
/// in `View::Detail`, which is where the TUI reads the track to write to.
pub fn accepts_active_tasks(state: &str) -> bool {
    state == "active"
}

/// Whether a track's content appears in the views that are asked for by
/// default.
///
/// The third question about a shelved track, and the one that is not a refusal.
/// [`accepts_new_tasks`] keeps new work out and [`accepts_active_tasks`] keeps
/// the existing work from claiming to be underway; shelving is otherwise
/// *paused, not frozen*, so a task already there can still be retitled, tagged,
/// re-deped, closed out or annotated. Those writes are supported and stay
/// supported — but every one of them lands somewhere `fr list`, `fr ready` and
/// `fr search` all skip (each filters `state == "active"`), and the result line
/// alone cannot be told apart from the same write to a live track.
///
/// So this gates an advisory rather than an error: the one consumer is
/// `report_task_change_with`, the chokepoint every write to an *existing* task
/// reports through, which appends one warning naming the track and how to get
/// it back. Refusing instead would draw a line five sibling commands do not
/// respect, and would cost three writes — activate, note, shelve — to record
/// one sentence about why the work is paused, which is the sentence a shelved
/// track most wants to carry.
pub fn shows_in_default_views(state: &str) -> bool {
    state == "active"
}

/// Whether a track can be renamed — its name, its id, or its ID prefix.
///
/// **An archived track is frozen**, which is what every other mutation already
/// means by archived: [`shelve_track`], [`reorder_tracks`] and [`set_cc_focus`]
/// all refuse one, and [`accepts_new_tasks`] keeps tasks out. Rename was the
/// only exception, and it did not refuse so much as fail to work:
/// `--name` rewrote `project.toml` and silently skipped the file's `# Title`,
/// because `file` still says `tracks/<id>.md` for a track whose file the archive
/// moved to `archive/_tracks/`; `--new-id` moved the done-task archive, left the
/// track file where it was, and reported success on a project `fr check` then
/// called an error; `--prefix` refused with `track not found`, which is false —
/// the track exists, `load_project` just never loaded it.
///
/// Renaming one *properly* would mean writing under `archive/`, and for
/// `--prefix` it would mean loading the archived file into a roster that
/// `project.tracks` excludes by construction. The way out already exists and
/// costs two commands: `fr track activate`, rename, `fr track archive`. That
/// round trip lands `fr check` valid, which is why this refuses rather than
/// inventing a second way to rewrite a file the archive owns.
///
/// One predicate, three consumers: the CLI's `cmd_track_rename` and both of the
/// TUI's rename entry points. The TUI's name rename already refused on its own;
/// its prefix rename did not, and reached `rename_archive_prefix` — rewriting
/// the ids in `archive/<id>.md` before the call that fails, leaving them on a
/// prefix no track owns while the status bar said the rename had failed.
pub fn accepts_rename(state: &str) -> bool {
    state != "archived"
}

/// Change a track's state to shelved.
pub fn shelve_track(
    doc: &mut toml_edit::DocumentMut,
    config: &mut ProjectConfig,
    track_id: &str,
) -> Result<(), TrackError> {
    let tc = config
        .tracks
        .iter_mut()
        .find(|t| t.id == track_id)
        .ok_or_else(|| TrackError::NotFound(track_id.to_string()))?;

    if tc.state == "archived" {
        return Err(TrackError::InvalidTransition(
            "cannot shelve an archived track".into(),
        ));
    }
    tc.state = "shelved".to_string();
    config_io::update_track_state(doc, track_id, "shelved");
    Ok(())
}

/// Change a track's state to active.
pub fn activate_track(
    doc: &mut toml_edit::DocumentMut,
    config: &mut ProjectConfig,
    track_id: &str,
) -> Result<(), TrackError> {
    let tc = config
        .tracks
        .iter_mut()
        .find(|t| t.id == track_id)
        .ok_or_else(|| TrackError::NotFound(track_id.to_string()))?;

    tc.state = "active".to_string();
    config_io::update_track_state(doc, track_id, "active");
    Ok(())
}

/// Change a track's state to archived.
pub fn archive_track(
    doc: &mut toml_edit::DocumentMut,
    config: &mut ProjectConfig,
    track_id: &str,
) -> Result<(), TrackError> {
    let tc = config
        .tracks
        .iter_mut()
        .find(|t| t.id == track_id)
        .ok_or_else(|| TrackError::NotFound(track_id.to_string()))?;

    tc.state = "archived".to_string();
    config_io::update_track_state(doc, track_id, "archived");
    Ok(())
}

/// Reorder active tracks: move `track_id` to `new_position` (0-indexed among
/// active tracks only).
pub fn reorder_tracks(
    config: &mut ProjectConfig,
    track_id: &str,
    new_position: usize,
) -> Result<(), TrackError> {
    // Find the track's current index in the full list
    let current_idx = config
        .tracks
        .iter()
        .position(|t| t.id == track_id)
        .ok_or_else(|| TrackError::NotFound(track_id.to_string()))?;

    if config.tracks[current_idx].state != "active" {
        return Err(TrackError::InvalidTransition(
            "can only reorder active tracks".into(),
        ));
    }

    // The config slots the active tracks occupy. Everything else — shelved and
    // archived rows — stays exactly where it is, and the reorder permutes only
    // who sits in these.
    let slots: Vec<usize> = config
        .tracks
        .iter()
        .enumerate()
        .filter(|(_, t)| t.state == "active")
        .map(|(i, _)| i)
        .collect();

    if new_position >= slots.len() {
        return Err(TrackError::InvalidPosition(format!(
            "position {} out of range (0..{})",
            new_position,
            slots.len()
        )));
    }

    // Permuting fixed slots rather than removing from the array and reinserting
    // is what makes this **its own inverse**, and that is the point rather than
    // a nicety. Positions here are indices among *active* tracks, so with an
    // inactive row sitting between two active ones, a remove-and-reinsert lets
    // the moved track cross it — and the return trip cannot put it back, because
    // "before the track now at active position 0" no longer names the slot it
    // came from. Moving a track down past an archived one and undoing left the
    // two active tracks swapped; P9 found it.
    //
    // Pinning the slots also reads better: reordering the tracks you can see
    // should not shuffle an archived one you cannot.
    let mut active: Vec<TrackConfig> = slots.iter().map(|&i| config.tracks[i].clone()).collect();
    let current_position = slots
        .iter()
        .position(|&i| i == current_idx)
        .expect("the track was found active above");
    let tc = active.remove(current_position);
    active.insert(new_position, tc);
    for (slot, tc) in slots.iter().zip(active) {
        config.tracks[*slot] = tc;
    }
    Ok(())
}

/// Set the cc-focus track.
pub fn set_cc_focus(
    doc: &mut toml_edit::DocumentMut,
    config: &mut ProjectConfig,
    track_id: &str,
) -> Result<(), TrackError> {
    // Validate track exists and is active
    let tc = config
        .tracks
        .iter()
        .find(|t| t.id == track_id)
        .ok_or_else(|| TrackError::NotFound(track_id.to_string()))?;

    if tc.state != "active" {
        return Err(TrackError::InvalidTransition(
            "cc-focus must be an active track".into(),
        ));
    }

    config.agent.cc_focus = Some(track_id.to_string());
    config_io::set_cc_focus(doc, track_id);
    Ok(())
}

/// Clear the cc-focus track.
pub fn clear_cc_focus(doc: &mut toml_edit::DocumentMut, config: &mut ProjectConfig) {
    config.agent.cc_focus = None;
    config_io::clear_cc_focus(doc);
}

/// Generate an uppercase prefix for a track ID.
///
/// Rules:
/// 1. Take the last hyphen-separated segment of the track ID
/// 2. Uppercase the first 3 characters
/// 3. If the segment is shorter than 3 chars, use what's available
/// 4. If the result collides with an existing prefix, prepend characters
///    from earlier segments until unique
pub fn generate_prefix(track_id: &str, existing: &[String]) -> String {
    let segments: Vec<&str> = track_id.split('-').collect();
    let last = segments.last().unwrap_or(&track_id);
    let base: String = last.chars().take(3).collect::<String>().to_uppercase();

    if !existing.contains(&base) {
        return base;
    }

    // Collision — prepend chars from earlier segments to disambiguate.
    // Build a pool of chars from all segments except the last, in order.
    let earlier: String = segments[..segments.len().saturating_sub(1)]
        .iter()
        .flat_map(|s| s.chars())
        .collect();

    for i in 1..=earlier.len() {
        let prefix_chars: String = earlier[..i].chars().collect();
        let candidate: String = format!("{}{}", prefix_chars, last)
            .chars()
            .take(3)
            .collect::<String>()
            .to_uppercase();
        if !existing.contains(&candidate) {
            return candidate;
        }
    }

    // Fallback: use full track_id chars (shouldn't happen in practice)
    track_id
        .replace('-', "")
        .chars()
        .take(3)
        .collect::<String>()
        .to_uppercase()
}

/// Get all tasks from a track (backlog + parked), for counting/stats.
pub fn task_counts(track: &Track) -> TrackStats {
    let mut stats = TrackStats::default();
    for node in &track.nodes {
        if let TrackNode::Section { kind, tasks, .. } = node {
            count_tasks(tasks, &mut stats, *kind);
        }
    }
    stats
}

#[derive(Debug, Default)]
pub struct TrackStats {
    pub active: usize,
    pub blocked: usize,
    pub todo: usize,
    pub parked: usize,
    pub done: usize,
}

fn count_tasks(tasks: &[crate::model::Task], stats: &mut TrackStats, _section: SectionKind) {
    for task in tasks {
        match task.state {
            crate::model::TaskState::Active => stats.active += 1,
            crate::model::TaskState::Blocked => stats.blocked += 1,
            crate::model::TaskState::Todo => stats.todo += 1,
            crate::model::TaskState::Parked => stats.parked += 1,
            crate::model::TaskState::Done => stats.done += 1,
        }
        count_tasks(&task.subtasks, stats, _section);
    }
}

/// Check if a track has zero tasks and no archive file
pub fn is_track_empty(frame_dir: &Path, track: &Track) -> bool {
    // Check all sections for any tasks
    for node in &track.nodes {
        if let TrackNode::Section { tasks, .. } = node
            && !tasks.is_empty()
        {
            return false;
        }
    }
    // Check for archive file
    let tc_id = track.title.to_lowercase().replace(' ', "-");
    let archive_path = frame_dir.join("archive").join(format!("{}.md", tc_id));
    !archive_path.exists()
}

/// Check if a track has zero tasks and no archive file (by track id)
pub fn is_track_empty_by_id(frame_dir: &Path, track: &Track, track_id: &str) -> bool {
    // Check all sections for any tasks
    for node in &track.nodes {
        if let TrackNode::Section { tasks, .. } = node
            && !tasks.is_empty()
        {
            return false;
        }
    }
    // Check for archive file
    let archive_path = frame_dir.join("archive").join(format!("{}.md", track_id));
    !archive_path.exists()
}

/// Delete a track entirely. Only works if the track is empty (no tasks, no archive file).
pub fn delete_track(
    frame_dir: &Path,
    doc: &mut toml_edit::DocumentMut,
    config: &mut ProjectConfig,
    track_id: &str,
) -> Result<(), TrackError> {
    let tc = config
        .tracks
        .iter()
        .find(|t| t.id == track_id)
        .ok_or_else(|| TrackError::NotFound(track_id.to_string()))?;

    let track_file = frame_dir.join(&tc.file);

    // Remove the track file
    if track_file.exists() {
        crate::io::dryrun::remove_file(&track_file).map_err(ProjectError::IoError)?;
    }

    // Remove from config
    config_io::remove_track_from_config(doc, track_id);
    config_io::remove_prefix(doc, track_id);
    config.tracks.retain(|t| t.id != track_id);
    config.ids.prefixes.shift_remove(track_id);

    Ok(())
}

/// Move a track file to archive/_tracks/ directory
///
/// **The config's `file` field is not updated, and for an archived track it is
/// therefore fiction** — it still reads `tracks/<id>.md` while the file is here.
/// Every reader that wants an archived track's path derives
/// `archive/_tracks/<id>.md` from the id instead: `check_track_roster`,
/// [`restore_track_file`]'s counterpart in `fr track activate`, and this
/// function's own destination. Rewriting the field on archive would change what
/// unarchive reads back, so it stays as it is.
///
/// What makes deriving-from-id *safe* rather than lucky is that nothing can
/// change an archived track's id: [`accepts_rename`] refuses. Before it did,
/// `--new-id` moved the row to a new id and left this file under the old one,
/// which `fr check` now reports as an unclaimed archived track file.
pub fn archive_track_file(
    frame_dir: &Path,
    track_id: &str,
    file_path: &str,
) -> Result<(), TrackError> {
    let source = frame_dir.join(file_path);
    let archive_dir = frame_dir.join("archive").join("_tracks");
    crate::io::dryrun::create_dir_all(&archive_dir).map_err(ProjectError::IoError)?;
    let dest = archive_dir.join(format!("{}.md", track_id));

    // Already moved is success, not failure. Recovery of an interrupted archive
    // completes the move, and the command the user then runs would otherwise
    // fail on a job that is already done.
    if !source.exists() && dest.exists() {
        return Ok(());
    }
    // The only project write that isn't an `atomic_write`, so it needs the fault
    // hook of its own — archiving a track is a two-step sequence (config, then
    // this) and this is its second step.
    crate::io::fault::maybe_fail(&source).map_err(ProjectError::IoError)?;
    crate::io::dryrun::rename(&source, &dest).map_err(ProjectError::IoError)?;
    Ok(())
}

/// Restore a track file from archive/_tracks/ back to tracks/
pub fn restore_track_file(
    frame_dir: &Path,
    track_id: &str,
    file_path: &str,
) -> Result<(), TrackError> {
    let archive_path = frame_dir
        .join("archive")
        .join("_tracks")
        .join(format!("{}.md", track_id));
    let dest = frame_dir.join(file_path);
    if let Some(parent) = dest.parent() {
        crate::io::dryrun::create_dir_all(parent).map_err(ProjectError::IoError)?;
    }

    // Already moved is success, not failure — the same rule `archive_track_file`
    // states, and needed for the same two reasons: recovery re-runs this after
    // an interruption, and a user re-running the command that was interrupted
    // should not be told it failed on a job that is already done.
    if !archive_path.exists() && dest.exists() {
        return Ok(());
    }

    // The other half of `archive_track_file`, and it gets the same hook for the
    // same reason: a rename is not an `atomic_write`, so nothing else can cut it.
    crate::io::fault::maybe_fail(&archive_path).map_err(ProjectError::IoError)?;
    crate::io::dryrun::rename(&archive_path, &dest).map_err(ProjectError::IoError)?;
    Ok(())
}

/// Rename a track's display name in config and in the track file's # Title header
pub fn rename_track_name(
    frame_dir: &Path,
    doc: &mut toml_edit::DocumentMut,
    config: &mut ProjectConfig,
    track_id: &str,
    new_name: &str,
) -> Result<(), TrackError> {
    let tc = config
        .tracks
        .iter_mut()
        .find(|t| t.id == track_id)
        .ok_or_else(|| TrackError::NotFound(track_id.to_string()))?;

    tc.name = new_name.to_string();
    config_io::update_track_name(doc, track_id, new_name);

    // Update the # Title line in the track file
    let track_path = frame_dir.join(&tc.file);
    if track_path.exists() {
        let content = fs::read_to_string(&track_path).map_err(ProjectError::IoError)?;
        let new_content = if let Some(first_line_end) = content.find('\n') {
            format!("# {}{}", new_name, &content[first_line_end..])
        } else {
            format!("# {}", new_name)
        };
        crate::io::recovery::atomic_write(&track_path, new_content.as_bytes())
            .map_err(ProjectError::IoError)?;
    }

    Ok(())
}

/// Rename a track's ID: updates config, moves track file, moves archive file if exists, updates prefix key
pub fn rename_track_id(
    frame_dir: &Path,
    doc: &mut toml_edit::DocumentMut,
    config: &mut ProjectConfig,
    old_id: &str,
    new_id: &str,
) -> Result<(), TrackError> {
    // Check for collision
    if config.tracks.iter().any(|t| t.id == new_id) {
        return Err(TrackError::AlreadyExists(new_id.to_string()));
    }

    let tc = config
        .tracks
        .iter_mut()
        .find(|t| t.id == old_id)
        .ok_or_else(|| TrackError::NotFound(old_id.to_string()))?;

    let old_file = tc.file.clone();
    let new_file = format!("tracks/{}.md", new_id);

    // Move track file. Renames, not `atomic_write`, so they need the fault hook
    // of their own — the same reason `archive_track_file` carries one. This is a
    // three-step sequence (track file, archive, config) and these are its first
    // two; an interruption here leaves the config naming a file that is gone.
    let old_path = frame_dir.join(&old_file);
    let new_path = frame_dir.join(&new_file);
    if old_path.exists() {
        crate::io::fault::maybe_fail(&old_path).map_err(ProjectError::IoError)?;
        crate::io::dryrun::rename(&old_path, &new_path).map_err(ProjectError::IoError)?;
    }

    // Move archive file if exists
    let old_archive = frame_dir.join("archive").join(format!("{}.md", old_id));
    if old_archive.exists() {
        let new_archive = frame_dir.join("archive").join(format!("{}.md", new_id));
        crate::io::fault::maybe_fail(&old_archive).map_err(ProjectError::IoError)?;
        crate::io::dryrun::rename(&old_archive, &new_archive).map_err(ProjectError::IoError)?;
    }

    // Update config
    tc.id = new_id.to_string();
    tc.file = new_file;

    config_io::update_track_id(doc, old_id, new_id);
    config_io::rename_prefix_key(doc, old_id, new_id);

    // Update in-memory prefix map
    if let Some(prefix) = config.ids.prefixes.shift_remove(old_id) {
        config.ids.prefixes.insert(new_id.to_string(), prefix);
    }

    // Update cc_focus if it pointed to the old id
    if config.agent.cc_focus.as_deref() == Some(old_id) {
        config.agent.cc_focus = Some(new_id.to_string());
        config_io::set_cc_focus(doc, new_id);
    }

    Ok(())
}

/// Rename a track's prefix: bulk-rewrites all task IDs in the track and dep references across all tracks.
/// Returns a summary of changes. Does NOT write to disk — caller must save all affected tracks/config.
pub fn rename_track_prefix(
    config: &mut ProjectConfig,
    project_tracks: &mut [(String, Track)],
    track_id: &str,
    old_prefix: &str,
    new_prefix: &str,
) -> Result<RenameResult, TrackError> {
    // Check for prefix collision
    for (tid, prefix) in &config.ids.prefixes {
        if tid != track_id && prefix.eq_ignore_ascii_case(new_prefix) {
            return Err(TrackError::PrefixCollision(new_prefix.to_string()));
        }
    }

    let mut result = RenameResult::default();

    // Rewrite task IDs in the target track
    let track = project_tracks
        .iter_mut()
        .find(|(id, _)| id == track_id)
        .map(|(_, t)| t)
        .ok_or_else(|| TrackError::NotFound(track_id.to_string()))?;

    for node in &mut track.nodes {
        if let TrackNode::Section { tasks, .. } = node {
            result.tasks_renamed += rename_task_ids(tasks, old_prefix, new_prefix);
        }
    }

    // Update dep references across ALL tracks (including the target track itself)
    let mut affected_tracks = std::collections::HashSet::new();
    for (tid, track) in project_tracks.iter_mut() {
        let count = rename_dep_references(track, old_prefix, new_prefix);
        if count > 0 {
            result.deps_updated += count;
            if tid != track_id {
                affected_tracks.insert(tid.clone());
            }
        }
    }
    result.tracks_affected = affected_tracks.len();

    // Update config prefix
    config
        .ids
        .prefixes
        .insert(track_id.to_string(), new_prefix.to_string());

    Ok(result)
}

/// Rename task IDs in a track's done-task archive on disk. Reads the archive,
/// renames matching IDs, writes it back. Returns the number of IDs renamed, or 0
/// if the file doesn't exist.
///
/// **An archive is not a track**, and this function is why that sentence keeps
/// getting written down. It walked `TrackNode::Section` over a file that has no
/// `## Section` headers, so it found nothing, renamed nothing and wrote nothing
/// — and `prefix_rename_impact` counted the same way, so the "N archived task
/// IDs" line never printed either. `fr track rename --prefix` reported success
/// while leaving every archived id on the old prefix, pointing at a prefix no
/// track owns, which is a collision waiting for that prefix to be reassigned.
pub fn rename_archive_prefix(
    frame_dir: &Path,
    track_id: &str,
    old_prefix: &str,
    new_prefix: &str,
) -> Result<usize, TrackError> {
    let archive_path = frame_dir.join("archive").join(format!("{}.md", track_id));
    if !archive_path.exists() {
        return Ok(0);
    }
    let rel = format!("archive/{}.md", track_id);
    let mut archive = crate::io::project_io::read_archive(frame_dir, &rel).ok_or_else(|| {
        ProjectError::IoError(std::io::Error::other(format!("could not read {rel}")))
    })?;
    let count = rename_task_ids(&mut archive.tasks, old_prefix, new_prefix);
    if count > 0 {
        crate::io::project_io::save_archive(frame_dir, &rel, &archive)?;
    }
    Ok(count)
}

/// Rename task IDs in a list of tasks (recursive). Returns count of tasks renamed.
pub fn rename_task_ids(
    tasks: &mut [crate::model::Task],
    old_prefix: &str,
    new_prefix: &str,
) -> usize {
    let mut count = 0;
    for task in tasks.iter_mut() {
        let renamed = task.id.as_ref().and_then(|id| {
            id.strip_prefix(old_prefix)
                .filter(|rest| rest.starts_with('-'))
                .map(|rest| {
                    crate::model::task_id::TaskId::parse(&format!("{}{}", new_prefix, rest))
                })
        });
        if let Some(new_id) = renamed {
            task.id = Some(new_id);
            task.mark_dirty();
            count += 1;
        }
        count += rename_task_ids(&mut task.subtasks, old_prefix, new_prefix);
    }
    count
}

/// Rename dep references in a track. Returns count of deps renamed.
fn rename_dep_references(track: &mut Track, old_prefix: &str, new_prefix: &str) -> usize {
    let mut count = 0;
    for node in &mut track.nodes {
        if let TrackNode::Section { tasks, .. } = node {
            count += rename_deps_in_tasks(tasks, old_prefix, new_prefix);
        }
    }
    count
}

/// Rename dep references in a list of tasks (recursive).
fn rename_deps_in_tasks(
    tasks: &mut [crate::model::Task],
    old_prefix: &str,
    new_prefix: &str,
) -> usize {
    let mut count = 0;
    for task in tasks.iter_mut() {
        for m in &mut task.metadata {
            if let crate::model::task::Metadata::Dep(deps) = m {
                for dep in deps.iter_mut() {
                    if let Some(rest) = dep.strip_prefix(old_prefix)
                        && rest.starts_with('-')
                    {
                        *dep = format!("{}{}", new_prefix, rest);
                        task.dirty = true;
                        count += 1;
                    }
                }
            }
        }
        count += rename_deps_in_tasks(&mut task.subtasks, old_prefix, new_prefix);
    }
    count
}

/// Generate a track ID from a display name by slugifying it:
/// lowercase, spaces to hyphens, strip non-alphanumeric/non-hyphen chars.
pub fn generate_track_id(name: &str) -> String {
    name.to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

/// Impact summary for a prefix rename (read-only, does not modify data)
#[derive(Debug, Default)]
pub struct PrefixRenameImpact {
    /// Number of task/subtask IDs carrying the old prefix in the target track
    pub task_id_count: usize,
    /// Number of dep references to old-prefix IDs across other tracks
    pub dep_ref_count: usize,
    /// Number of other tracks containing affected dep references
    pub affected_track_count: usize,
}

/// Compute the blast radius of renaming a track's prefix without modifying any data.
/// Scans the target track for task IDs with `old_prefix`, and all other tracks for
/// dep references pointing to old-prefix IDs. Also counts archived tasks if an
/// archive file exists.
pub fn prefix_rename_impact(
    project_tracks: &[(String, Track)],
    track_id: &str,
    old_prefix: &str,
    archive_dir: Option<&Path>,
) -> PrefixRenameImpact {
    let mut impact = PrefixRenameImpact::default();

    // Count task IDs in target track
    if let Some((_, track)) = project_tracks.iter().find(|(id, _)| id == track_id) {
        for node in &track.nodes {
            if let TrackNode::Section { tasks, .. } = node {
                impact.task_id_count += count_prefix_ids(tasks, old_prefix);
            }
        }
    }

    // Count archived tasks if archive file exists. Read as an archive, not as a
    // track: it has no `## Section` headers, so walking sections counted zero and
    // the preview said nothing was archived under the old prefix.
    if let Some(archive_dir) = archive_dir {
        let archive_path = archive_dir.join(format!("{}.md", track_id));
        if archive_path.exists()
            && let Ok(content) = fs::read_to_string(&archive_path)
        {
            let archive = crate::parse::parse_archive(&content);
            impact.task_id_count += count_prefix_ids(&archive.tasks, old_prefix);
        }
    }

    // Count dep references across ALL tracks (including the target track itself)
    let mut affected_tracks = std::collections::HashSet::new();
    for (tid, track) in project_tracks {
        let count = count_dep_references(track, old_prefix);
        if count > 0 {
            impact.dep_ref_count += count;
            if tid != track_id {
                affected_tracks.insert(tid.clone());
            }
        }
    }
    impact.affected_track_count = affected_tracks.len();

    impact
}

/// Count task IDs matching a prefix in a task list (recursive)
fn count_prefix_ids(tasks: &[crate::model::Task], prefix: &str) -> usize {
    let mut count = 0;
    for task in tasks {
        if let Some(ref id) = task.id
            && let Some(rest) = id.strip_prefix(prefix)
            && rest.starts_with('-')
        {
            count += 1;
        }
        count += count_prefix_ids(&task.subtasks, prefix);
    }
    count
}

/// Count dep references matching a prefix in a track (recursive)
fn count_dep_references(track: &Track, prefix: &str) -> usize {
    let mut count = 0;
    for node in &track.nodes {
        if let TrackNode::Section { tasks, .. } = node {
            count += count_deps_in_tasks(tasks, prefix);
        }
    }
    count
}

/// Count dep references matching a prefix in a task list (recursive)
fn count_deps_in_tasks(tasks: &[crate::model::Task], prefix: &str) -> usize {
    let mut count = 0;
    for task in tasks {
        for m in &task.metadata {
            if let crate::model::task::Metadata::Dep(deps) = m {
                for dep in deps {
                    if let Some(rest) = dep.strip_prefix(prefix)
                        && rest.starts_with('-')
                    {
                        count += 1;
                    }
                }
            }
        }
        count += count_deps_in_tasks(&task.subtasks, prefix);
    }
    count
}

/// Count the total number of tasks in a track (across all sections, including subtasks)
pub fn total_task_count(track: &Track) -> usize {
    let stats = task_counts(track);
    stats.active + stats.blocked + stats.todo + stats.parked + stats.done
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn setup_test_project() -> (
        TempDir,
        std::path::PathBuf,
        ProjectConfig,
        toml_edit::DocumentMut,
    ) {
        let tmp = TempDir::new().unwrap();
        let frame_dir = tmp.path().join("frame");
        fs::create_dir_all(frame_dir.join("tracks")).unwrap();

        let config_text = r#"[project]
name = "test"

[agent]
cc_focus = "main"

[[tracks]]
id = "main"
name = "Main"
state = "active"
file = "tracks/main.md"

[[tracks]]
id = "side"
name = "Side"
state = "active"
file = "tracks/side.md"

[[tracks]]
id = "old"
name = "Old"
state = "shelved"
file = "tracks/old.md"
"#;
        fs::write(frame_dir.join("project.toml"), config_text).unwrap();

        let config: ProjectConfig = toml::from_str(config_text).unwrap();
        let doc: toml_edit::DocumentMut = config_text.parse().unwrap();

        (tmp, frame_dir, config, doc)
    }

    #[test]
    fn test_new_track() {
        let (tmp, frame_dir, mut config, mut doc) = setup_test_project();
        let track = new_track(&frame_dir, &mut doc, &mut config, "feat", "Features").unwrap();
        assert_eq!(track.title, "Features");
        assert!(frame_dir.join("tracks/feat.md").exists());
        assert_eq!(config.tracks.len(), 4);
        assert_eq!(config.tracks[3].id, "feat");
        drop(tmp);
    }

    #[test]
    fn test_new_track_duplicate() {
        let (tmp, frame_dir, mut config, mut doc) = setup_test_project();
        let result = new_track(&frame_dir, &mut doc, &mut config, "main", "Main Again");
        assert!(result.is_err());
        drop(tmp);
    }

    /// A track file with no entry pointing at it is invisible to the config
    /// check, and the create writes its file unconditionally — so the tasks in
    /// it would be replaced by an empty template. The TUI got this guard when
    /// the same defect was fixed there; the CLI's check was id-only.
    #[test]
    fn test_new_track_refuses_to_land_on_an_orphaned_file() {
        let (tmp, frame_dir, mut config, mut doc) = setup_test_project();
        let orphan = frame_dir.join("tracks/feat.md");
        fs::write(
            &orphan,
            "# Features\n\n## Backlog\n\n- [ ] `F-001` Do not lose me\n\n## Done\n",
        )
        .unwrap();

        let result = new_track(&frame_dir, &mut doc, &mut config, "feat", "Features");

        assert!(matches!(result, Err(TrackError::FileExists(_))));
        assert!(
            fs::read_to_string(&orphan)
                .unwrap()
                .contains("Do not lose me"),
            "the orphaned track file was overwritten"
        );
        assert!(!config.tracks.iter().any(|t| t.id == "feat"));
        drop(tmp);
    }

    /// Reordering is its own inverse, and it leaves inactive rows alone.
    ///
    /// Positions are indices among *active* tracks, so an archived row sitting
    /// between two active ones used to be something the moved track could cross
    /// — and the return trip could not put it back. P9 found the asymmetry as
    /// "undo did not restore `project.toml`".
    #[test]
    fn test_reorder_is_its_own_inverse_across_an_inactive_track() {
        let (tmp, _frame_dir, mut config, _doc) = setup_test_project();
        // An inactive row *between* two active ones, which is the only shape
        // where the two coordinate systems disagree.
        config.tracks[1].state = "archived".to_string();
        config.tracks.push(TrackConfig {
            id: "feat".to_string(),
            name: "Features".to_string(),
            state: "active".to_string(),
            file: "tracks/feat.md".to_string(),
        });
        let before: Vec<(String, String)> = config
            .tracks
            .iter()
            .map(|t| (t.id.clone(), t.state.clone()))
            .collect();
        let first = config.tracks[0].id.clone();

        reorder_tracks(&mut config, &first, 1).unwrap();
        let moved: Vec<&str> = config.tracks.iter().map(|t| t.id.as_str()).collect();
        assert_ne!(
            moved,
            before.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(),
            "the move must actually move something"
        );
        // The archived row did not budge.
        assert_eq!(config.tracks[1].id, before[1].0);
        assert_eq!(config.tracks[1].state, "archived");

        reorder_tracks(&mut config, &first, 0).unwrap();
        let after: Vec<(String, String)> = config
            .tracks
            .iter()
            .map(|t| (t.id.clone(), t.state.clone()))
            .collect();
        assert_eq!(after, before, "moving back must restore the order exactly");
        drop(tmp);
    }

    #[test]
    fn test_shelve_track() {
        let (_tmp, _, mut config, mut doc) = setup_test_project();
        shelve_track(&mut doc, &mut config, "main").unwrap();
        assert_eq!(config.tracks[0].state, "shelved");
    }

    #[test]
    fn test_activate_track() {
        let (_tmp, _, mut config, mut doc) = setup_test_project();
        activate_track(&mut doc, &mut config, "old").unwrap();
        assert_eq!(config.tracks[2].state, "active");
    }

    #[test]
    fn test_archive_track() {
        let (_tmp, _, mut config, mut doc) = setup_test_project();
        archive_track(&mut doc, &mut config, "main").unwrap();
        assert_eq!(config.tracks[0].state, "archived");
    }

    #[test]
    fn test_shelve_archived_fails() {
        let (_tmp, _, mut config, mut doc) = setup_test_project();
        archive_track(&mut doc, &mut config, "main").unwrap();
        let result = shelve_track(&mut doc, &mut config, "main");
        assert!(result.is_err());
    }

    #[test]
    fn test_set_cc_focus() {
        let (_tmp, _, mut config, mut doc) = setup_test_project();
        set_cc_focus(&mut doc, &mut config, "side").unwrap();
        assert_eq!(config.agent.cc_focus.as_deref(), Some("side"));
    }

    #[test]
    fn test_set_cc_focus_inactive_fails() {
        let (_tmp, _, mut config, mut doc) = setup_test_project();
        let result = set_cc_focus(&mut doc, &mut config, "old");
        assert!(result.is_err());
    }

    #[test]
    fn test_reorder_tracks() {
        let (_tmp, _, mut config, _doc) = setup_test_project();
        // main is at active position 0, side at position 1
        reorder_tracks(&mut config, "side", 0).unwrap();
        let active: Vec<&str> = config
            .tracks
            .iter()
            .filter(|t| t.state == "active")
            .map(|t| t.id.as_str())
            .collect();
        assert_eq!(active, vec!["side", "main"]);
    }

    #[test]
    fn test_generate_prefix_basic() {
        let existing = vec![];
        assert_eq!(generate_prefix("effects", &existing), "EFF");
        assert_eq!(generate_prefix("core", &existing), "COR");
        assert_eq!(generate_prefix("modules", &existing), "MOD");
    }

    #[test]
    fn test_generate_prefix_hyphenated() {
        let existing = vec![];
        assert_eq!(generate_prefix("compiler-infra", &existing), "INF");
        assert_eq!(generate_prefix("unique-types", &existing), "TYP");
        assert_eq!(generate_prefix("error-handling", &existing), "HAN");
    }

    #[test]
    fn test_generate_prefix_short_segment() {
        let existing = vec![];
        assert_eq!(generate_prefix("ui", &existing), "UI");
    }

    #[test]
    fn test_generate_prefix_collision() {
        // type-inference → TYP, then unique-types would also be TYP
        let existing = vec!["TYP".to_string()];
        let result = generate_prefix("unique-types", &existing);
        assert_eq!(result, "UTY");
        assert_ne!(result, "TYP");
    }

    #[test]
    fn test_generate_prefix_no_collision_different_tracks() {
        let existing = vec!["EFF".to_string()];
        assert_eq!(generate_prefix("core", &existing), "COR");
    }

    #[test]
    fn test_generate_prefix_all_table_cases() {
        // Verify all cases from the spec table
        let mut existing = vec![];
        let cases = vec![
            ("effects", "EFF"),
            ("compiler-infra", "INF"),
            ("unique-types", "TYP"),
            ("core", "COR"),
            ("ui", "UI"),
            ("modules", "MOD"),
            ("error-handling", "HAN"),
        ];
        for (id, expected) in cases {
            let result = generate_prefix(id, &existing);
            assert_eq!(
                result, expected,
                "prefix for '{}' should be '{}'",
                id, expected
            );
            existing.push(result);
        }
    }

    #[test]
    fn test_task_counts() {
        let track = crate::parse::parse_track(
            "\
# Test

## Backlog

- [>] `T-001` Active task
- [-] `T-002` Blocked task
- [ ] `T-003` Todo task
  - [ ] `T-003.1` Sub todo

## Parked

- [~] `T-010` Parked

## Done

- [x] `T-000` Done task
",
        );
        let stats = task_counts(&track);
        assert_eq!(stats.active, 1);
        assert_eq!(stats.blocked, 1);
        assert_eq!(stats.todo, 2);
        assert_eq!(stats.parked, 1);
        assert_eq!(stats.done, 1);
    }

    #[test]
    fn test_generate_track_id() {
        assert_eq!(generate_track_id("Effect System"), "effect-system");
        assert_eq!(generate_track_id("My Cool Track!"), "my-cool-track");
        assert_eq!(generate_track_id("UI"), "ui");
        assert_eq!(generate_track_id("  spaces  "), "spaces");
    }

    #[test]
    fn test_is_track_empty_by_id() {
        let track = crate::parse::parse_track("# Empty\n\n## Backlog\n\n## Done\n");
        let tmp = TempDir::new().unwrap();
        let frame_dir = tmp.path().join("frame");
        fs::create_dir_all(&frame_dir).unwrap();
        assert!(is_track_empty_by_id(&frame_dir, &track, "empty"));
    }

    #[test]
    fn test_is_track_not_empty_with_tasks() {
        let track =
            crate::parse::parse_track("# Test\n\n## Backlog\n\n- [ ] `T-001` Task\n\n## Done\n");
        let tmp = TempDir::new().unwrap();
        let frame_dir = tmp.path().join("frame");
        fs::create_dir_all(&frame_dir).unwrap();
        assert!(!is_track_empty_by_id(&frame_dir, &track, "test"));
    }

    #[test]
    fn test_is_track_not_empty_with_archive() {
        let track = crate::parse::parse_track("# Test\n\n## Backlog\n\n## Done\n");
        let tmp = TempDir::new().unwrap();
        let frame_dir = tmp.path().join("frame");
        let archive_dir = frame_dir.join("archive");
        fs::create_dir_all(&archive_dir).unwrap();
        fs::write(archive_dir.join("test.md"), "archive content").unwrap();
        assert!(!is_track_empty_by_id(&frame_dir, &track, "test"));
    }

    #[test]
    fn test_delete_track() {
        let (tmp, frame_dir, mut config, mut doc) = setup_test_project();
        // Create the track file
        fs::write(
            frame_dir.join("tracks/main.md"),
            "# Main\n\n## Backlog\n\n## Done\n",
        )
        .unwrap();
        delete_track(&frame_dir, &mut doc, &mut config, "main").unwrap();
        assert!(!frame_dir.join("tracks/main.md").exists());
        assert_eq!(config.tracks.len(), 2);
        assert!(config.tracks.iter().all(|t| t.id != "main"));
        drop(tmp);
    }

    #[test]
    fn test_archive_track_file() {
        let tmp = TempDir::new().unwrap();
        let frame_dir = tmp.path().join("frame");
        fs::create_dir_all(frame_dir.join("tracks")).unwrap();
        fs::write(frame_dir.join("tracks/test.md"), "# Test\n").unwrap();

        archive_track_file(&frame_dir, "test", "tracks/test.md").unwrap();

        assert!(!frame_dir.join("tracks/test.md").exists());
        assert!(frame_dir.join("archive/_tracks/test.md").exists());
        drop(tmp);
    }

    #[test]
    fn test_restore_track_file() {
        let tmp = TempDir::new().unwrap();
        let frame_dir = tmp.path().join("frame");
        fs::create_dir_all(frame_dir.join("tracks")).unwrap();
        let archive_dir = frame_dir.join("archive/_tracks");
        fs::create_dir_all(&archive_dir).unwrap();
        fs::write(archive_dir.join("test.md"), "# Test\n").unwrap();

        restore_track_file(&frame_dir, "test", "tracks/test.md").unwrap();

        assert!(frame_dir.join("tracks/test.md").exists());
        assert!(!archive_dir.join("test.md").exists());
        drop(tmp);
    }

    #[test]
    fn test_rename_track_name() {
        let (tmp, frame_dir, mut config, mut doc) = setup_test_project();
        fs::write(
            frame_dir.join("tracks/main.md"),
            "# Main\n\n## Backlog\n\n## Done\n",
        )
        .unwrap();
        rename_track_name(&frame_dir, &mut doc, &mut config, "main", "Main Track").unwrap();
        assert_eq!(config.tracks[0].name, "Main Track");
        let content = fs::read_to_string(frame_dir.join("tracks/main.md")).unwrap();
        assert!(content.starts_with("# Main Track"));
        drop(tmp);
    }

    #[test]
    fn test_rename_track_id() {
        let (tmp, frame_dir, mut config, mut doc) = setup_test_project();
        fs::write(frame_dir.join("tracks/main.md"), "# Main\n").unwrap();
        rename_track_id(&frame_dir, &mut doc, &mut config, "main", "primary").unwrap();
        assert_eq!(config.tracks[0].id, "primary");
        assert_eq!(config.tracks[0].file, "tracks/primary.md");
        assert!(frame_dir.join("tracks/primary.md").exists());
        assert!(!frame_dir.join("tracks/main.md").exists());
        // cc_focus should have been updated
        assert_eq!(config.agent.cc_focus.as_deref(), Some("primary"));
        drop(tmp);
    }

    #[test]
    fn test_rename_track_id_collision() {
        let (_tmp, frame_dir, mut config, mut doc) = setup_test_project();
        let result = rename_track_id(&frame_dir, &mut doc, &mut config, "main", "side");
        assert!(matches!(result, Err(TrackError::AlreadyExists(_))));
    }

    #[test]
    fn test_rename_track_prefix() {
        let track_content = "\
# Effects

## Backlog

- [>] `EFF-001` First task
  - [ ] `EFF-001.1` Subtask
- [ ] `EFF-002` Second task
  - dep: EFF-001

## Done
";
        let other_track_content = "\
# Other

## Backlog

- [ ] `OTH-001` Other task
  - dep: EFF-001, EFF-002

## Done
";
        let mut config = ProjectConfig {
            project: crate::model::config::ProjectInfo {
                name: "test".into(),
            },
            agent: Default::default(),
            tracks: vec![],
            clean: Default::default(),
            ids: crate::model::config::IdConfig {
                prefixes: [
                    ("effects".into(), "EFF".into()),
                    ("other".into(), "OTH".into()),
                ]
                .into(),
            },
            ui: Default::default(),
            recovery: Default::default(),
            limits: Default::default(),
            notes: Default::default(),
            format: None,
        };

        let mut tracks = vec![
            (
                "effects".to_string(),
                crate::parse::parse_track(track_content),
            ),
            (
                "other".to_string(),
                crate::parse::parse_track(other_track_content),
            ),
        ];

        let result = rename_track_prefix(&mut config, &mut tracks, "effects", "EFF", "FX").unwrap();
        assert_eq!(result.tasks_renamed, 3); // EFF-001, EFF-001.1, EFF-002
        assert_eq!(result.deps_updated, 3); // EFF-001 in same track + EFF-001 and EFF-002 in other track
        assert_eq!(result.tracks_affected, 1); // other track (same track not counted)
        assert_eq!(config.ids.prefixes.get("effects").unwrap(), "FX");

        // Verify task IDs were renamed
        let effects = &tracks[0].1;
        let backlog = effects.backlog();
        assert_eq!(backlog[0].id.as_deref(), Some("FX-001"));
        assert_eq!(backlog[0].subtasks[0].id.as_deref(), Some("FX-001.1"));
        assert_eq!(backlog[1].id.as_deref(), Some("FX-002"));

        // Verify same-track dep was also renamed
        let has_renamed_dep = backlog[1].metadata.iter().any(|m| {
            matches!(m, crate::model::task::Metadata::Dep(deps) if deps.contains(&"FX-001".to_string()))
        });
        assert!(
            has_renamed_dep,
            "same-track dep EFF-001 should be renamed to FX-001"
        );
    }

    /// Prefix rename must replace only the prefix and preserve the token,
    /// number, and any `.child` suffix verbatim — across tasks, subtasks,
    /// cross-track dep refs, and the archive file on disk.
    #[test]
    fn test_rename_track_prefix_preserves_token() {
        let track_content = "\
# Effects

## Backlog

- [ ] `EFF-a14` Tokened task
  - [ ] `EFF-a14.b2` Tokened subtask
- [ ] `EFF-14` Null-namespace task
  - dep: EFF-a14

## Done
";
        let other_track_content = "\
# Other

## Backlog

- [ ] `OTH-001` Dependent
  - dep: EFF-a14, EFF-a14.b2, EFF-14

## Done
";
        let mut config = ProjectConfig {
            project: crate::model::config::ProjectInfo {
                name: "test".into(),
            },
            agent: Default::default(),
            tracks: vec![],
            clean: Default::default(),
            ids: crate::model::config::IdConfig {
                prefixes: [
                    ("effects".into(), "EFF".into()),
                    ("other".into(), "OTH".into()),
                ]
                .into(),
            },
            ui: Default::default(),
            recovery: Default::default(),
            limits: Default::default(),
            notes: Default::default(),
            format: None,
        };

        let mut tracks = vec![
            (
                "effects".to_string(),
                crate::parse::parse_track(track_content),
            ),
            (
                "other".to_string(),
                crate::parse::parse_track(other_track_content),
            ),
        ];

        let result = rename_track_prefix(&mut config, &mut tracks, "effects", "EFF", "FX").unwrap();
        assert_eq!(result.tasks_renamed, 3); // EFF-a14, EFF-a14.b2, EFF-14

        // Token, number, and child suffix preserved; only the prefix changed.
        let backlog = tracks[0].1.backlog();
        assert_eq!(backlog[0].id.as_deref(), Some("FX-a14"));
        assert_eq!(backlog[0].subtasks[0].id.as_deref(), Some("FX-a14.b2"));
        assert_eq!(backlog[1].id.as_deref(), Some("FX-14"));

        // Cross-track dep refs rewritten with tokens intact.
        let other_deps: Vec<String> = tracks[1].1.backlog()[0]
            .metadata
            .iter()
            .find_map(|m| match m {
                crate::model::task::Metadata::Dep(d) => Some(d.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            other_deps,
            vec![
                "FX-a14".to_string(),
                "FX-a14.b2".to_string(),
                "FX-14".to_string()
            ]
        );

        // Archive file on disk is rewritten with tokens preserved.
        let tmp = TempDir::new().unwrap();
        let archive_dir = tmp.path().join("frame").join("archive");
        fs::create_dir_all(&archive_dir).unwrap();
        fs::write(
            archive_dir.join("effects.md"),
            "\
# Effects

## Done

- [x] `EFF-a1` Archived tokened
  - [x] `EFF-a1.b1` Archived tokened subtask
- [x] `EFF-002` Archived null
",
        )
        .unwrap();

        let count =
            rename_archive_prefix(&tmp.path().join("frame"), "effects", "EFF", "FX").unwrap();
        assert_eq!(count, 3);
        let rewritten = fs::read_to_string(archive_dir.join("effects.md")).unwrap();
        assert!(rewritten.contains("`FX-a1`"));
        assert!(rewritten.contains("`FX-a1.b1`"));
        assert!(rewritten.contains("`FX-002`"));
        assert!(!rewritten.contains("EFF-"));
    }

    #[test]
    fn test_rename_track_prefix_collision() {
        let mut config = ProjectConfig {
            project: crate::model::config::ProjectInfo {
                name: "test".into(),
            },
            agent: Default::default(),
            tracks: vec![],
            clean: Default::default(),
            ids: crate::model::config::IdConfig {
                prefixes: [("a".into(), "AAA".into()), ("b".into(), "BBB".into())].into(),
            },
            ui: Default::default(),
            recovery: Default::default(),
            limits: Default::default(),
            notes: Default::default(),
            format: None,
        };

        let track_content = "# A\n\n## Backlog\n\n## Done\n";
        let mut tracks = vec![
            ("a".to_string(), crate::parse::parse_track(track_content)),
            ("b".to_string(), crate::parse::parse_track(track_content)),
        ];

        let result = rename_track_prefix(&mut config, &mut tracks, "a", "AAA", "BBB");
        assert!(matches!(result, Err(TrackError::PrefixCollision(_))));
    }

    #[test]
    fn test_total_task_count() {
        let track = crate::parse::parse_track(
            "# Test\n\n## Backlog\n\n- [ ] `T-001` A\n- [ ] `T-002` B\n\n## Done\n\n- [x] `T-003` C\n",
        );
        assert_eq!(total_task_count(&track), 3);
    }

    #[test]
    fn test_prefix_rename_impact_basic() {
        let track_content = "\
# Effects

## Backlog

- [>] `EFF-001` First task
  - [ ] `EFF-001.1` Subtask
- [ ] `EFF-002` Second task
  - dep: EFF-001

## Done
";
        let other_content = "\
# Other

## Backlog

- [ ] `OTH-001` Other task
  - dep: EFF-001, EFF-002

## Done
";
        let tracks = vec![
            (
                "effects".to_string(),
                crate::parse::parse_track(track_content),
            ),
            (
                "other".to_string(),
                crate::parse::parse_track(other_content),
            ),
        ];

        let impact = prefix_rename_impact(&tracks, "effects", "EFF", None);
        assert_eq!(impact.task_id_count, 3); // EFF-001, EFF-001.1, EFF-002
        assert_eq!(impact.dep_ref_count, 3); // EFF-001 in same track + EFF-001 and EFF-002 in other
        assert_eq!(impact.affected_track_count, 1); // other track (same track not counted)
    }

    #[test]
    fn test_prefix_rename_impact_no_tasks() {
        let empty_content = "# Empty\n\n## Backlog\n\n## Done\n";
        let tracks = vec![(
            "empty".to_string(),
            crate::parse::parse_track(empty_content),
        )];

        let impact = prefix_rename_impact(&tracks, "empty", "EMP", None);
        assert_eq!(impact.task_id_count, 0);
        assert_eq!(impact.dep_ref_count, 0);
        assert_eq!(impact.affected_track_count, 0);
    }

    #[test]
    fn test_prefix_rename_impact_cross_track_deps() {
        let track_a = "\
# A

## Backlog

- [ ] `AAA-001` Task A

## Done
";
        let track_b = "\
# B

## Backlog

- [ ] `BBB-001` Task B
  - dep: AAA-001

## Done
";
        let track_c = "\
# C

## Backlog

- [ ] `CCC-001` Task C
  - dep: AAA-001

## Done
";
        let tracks = vec![
            ("a".to_string(), crate::parse::parse_track(track_a)),
            ("b".to_string(), crate::parse::parse_track(track_b)),
            ("c".to_string(), crate::parse::parse_track(track_c)),
        ];

        let impact = prefix_rename_impact(&tracks, "a", "AAA", None);
        assert_eq!(impact.task_id_count, 1);
        assert_eq!(impact.dep_ref_count, 2);
        assert_eq!(impact.affected_track_count, 2);
    }

    #[test]
    fn test_prefix_rename_impact_with_archive() {
        let track_content = "\
# Effects

## Backlog

- [ ] `EFF-010` Task

## Done
";
        let tracks = vec![(
            "effects".to_string(),
            crate::parse::parse_track(track_content),
        )];

        let tmp = TempDir::new().unwrap();
        let archive_dir = tmp.path().join("archive");
        fs::create_dir_all(&archive_dir).unwrap();
        let archive_content = "\
# Effects

## Done

- [x] `EFF-001` Archived task 1
- [x] `EFF-002` Archived task 2
  - [x] `EFF-002.1` Archived subtask
";
        fs::write(archive_dir.join("effects.md"), archive_content).unwrap();

        let impact = prefix_rename_impact(&tracks, "effects", "EFF", Some(&archive_dir));
        assert_eq!(impact.task_id_count, 4); // 1 in track + 3 in archive
        assert_eq!(impact.dep_ref_count, 0);
        assert_eq!(impact.affected_track_count, 0);
    }
}
