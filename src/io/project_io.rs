use std::fs;
use std::path::{Path, PathBuf};

use crate::model::archive::Archive;
use crate::model::config::{NotesSettings, ProjectConfig};
use crate::model::inbox::Inbox;
use crate::model::project::Project;
use crate::model::task::Task;
use crate::model::track::Track;
use crate::parse::{parse_inbox, parse_track};

/// Files inside `frame/` that belong to a **single working copy** and must never
/// be committed: per-worktree UI state, the advisory lock, the append-only
/// recovery log, this working copy's actor token, and the ID frontier store with
/// its lock (which only land here for a project outside git — inside git the
/// frontier lives under `.git/`, see [`crate::io::ids`]). Committing any of them
/// leaks machine-local state into shared history (and the append-only log
/// conflicts on every merge).
///
/// `fr check` verifies these against git from this one list. `.gitignore`
/// coverage is a single pattern rather than an entry each — see
/// [`gitignore_pattern_for`].
pub const LOCAL_ONLY_FRAME_FILES: [&str; 9] = [
    ".state.json",
    ".lock",
    ".recovery.log",
    crate::io::recovery::RECOVERY_LOCK,
    ".actor",
    crate::io::inflight::MARKER_FILE,
    crate::io::ids::LOCAL_STORE,
    crate::io::ids::LOCAL_LOCK,
    crate::tui::app::RESCUE_DIR,
];

/// The `.gitignore` pattern covering every working-copy-local file, for a frame
/// directory at `frame_rel` relative to the repo root (usually just `frame`).
///
/// One blanket pattern rather than an entry per file, because enumeration cannot
/// cover a file that does not exist yet: a project created before an entry was
/// added to [`LOCAL_ONLY_FRAME_FILES`] never got that line, and had to be told
/// about it after the fact. `frame/.*` covers the next one automatically.
///
/// **The rule this depends on: nothing under `frame/` that needs to be committed
/// may start with a dot.** That is already the convention — `actors.toml` is the
/// one deliberately shared machine-relevant file and is deliberately not a
/// dotfile. If a committed dotfile ever becomes necessary, a `!frame/.foo` line
/// placed after this one is the escape hatch.
///
/// Matches dotfiles *directly* inside the frame directory, not nested ones
/// (`frame/archive/.x` is not covered). Every local-only file lives at the top
/// level, and keeping it that way is part of the same rule.
pub fn gitignore_pattern_for(frame_rel: &str) -> String {
    format!("{}/.*", frame_rel.trim_end_matches('/'))
}

/// The pattern for a conventional project, whose frame directory is `frame/` at
/// the repo root.
pub fn gitignore_pattern() -> String {
    gitignore_pattern_for("frame")
}

/// Whether `<root>/.gitignore` already covers working-copy-local files, i.e.
/// whether [`gitignore_pattern`] is present.
///
/// `false` for a project outside git — there is nothing to leak into, and writing
/// a `.gitignore` where no repo exists would be surprising.
pub fn gitignore_pattern_present(root: &Path) -> bool {
    if !root.join(".git").exists() {
        return true;
    }
    let pattern = gitignore_pattern();
    fs::read_to_string(root.join(".gitignore"))
        .unwrap_or_default()
        .lines()
        .any(|line| line.trim() == pattern)
}

/// Append one entry to `<root>/.gitignore`, creating the file if needed.
///
/// Idempotent: an entry already present is a no-op, so re-running `--fix` after a
/// partial run cannot duplicate lines.
pub fn append_gitignore_entry(root: &Path, entry: &str) -> Result<(), std::io::Error> {
    let path = root.join(".gitignore");
    let existing = fs::read_to_string(&path).unwrap_or_default();
    if existing.lines().any(|line| line.trim() == entry) {
        return Ok(());
    }
    let mut content = existing;
    if !content.is_empty() && !content.ends_with('\n') {
        content.push('\n');
    }
    content.push_str(entry);
    content.push('\n');
    crate::io::dryrun::write(&path, content)
}

/// Error type for project I/O operations
#[derive(Debug, thiserror::Error)]
pub enum ProjectError {
    #[error("not a frame project: no frame/ directory found")]
    NotAProject,
    /// A path that was *named* as a project and is not one.
    ///
    /// Separate from [`ProjectError::NotAProject`] because the two have
    /// different fixes and only the caller of `-C` can tell them apart once the
    /// path is gone: the bare case means "you are not in a project", this one
    /// means "the project you named is not there".
    #[error("not a frame project: {} has no frame/ directory{}", path.display(), enclosing_hint(enclosing))]
    NotAProjectAt {
        path: PathBuf,
        /// The project this path *would* have resolved to under an upward
        /// search — the one a silent resolution used to operate on.
        enclosing: Option<PathBuf>,
    },
    #[error("could not read {path}: {source}")]
    ReadError {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("could not parse project.toml: {0}")]
    ConfigParseError(#[from] toml::de::Error),
    #[error("could not serialize project.toml: {0}")]
    ConfigSerializeError(#[from] toml::ser::Error),
    #[error("io error: {0}")]
    IoError(#[from] std::io::Error),
}

/// The trailer on [`ProjectError::NotAProjectAt`], naming the project an upward
/// search would have found.
///
/// The whole point of refusing the upward search is that the enclosing project
/// is a plausible thing to have meant and a catastrophic thing to hit by
/// accident, so the refusal names it rather than leaving it to be guessed.
fn enclosing_hint(enclosing: &Option<PathBuf>) -> String {
    match enclosing {
        Some(root) => format!(
            "\n  (an enclosing project exists at {} — use `-C {}` to operate on it)",
            root.display(),
            root.display()
        ),
        None => String::new(),
    }
}

/// Resolve a project root that was named outright, with no upward search.
///
/// `-C <path>` names a project; it does not name a place to start looking for
/// one. Searching upward from it made a path *inside* a project resolve to that
/// project — so a `-C` at a scratch copy that had never been populated, or at a
/// typo, silently read and wrote the enclosing real project and reported
/// success. There was no signal separating that from having operated on the
/// directory named.
pub fn project_at(path: &Path) -> Result<PathBuf, ProjectError> {
    let frame_dir = path.join("frame");
    if frame_dir.is_dir() && frame_dir.join("project.toml").exists() {
        return Ok(path.to_path_buf());
    }
    Err(ProjectError::NotAProjectAt {
        path: path.to_path_buf(),
        // From the parent: `path` is already known not to be a project, and a
        // search that started there would report itself.
        enclosing: path.parent().and_then(|p| discover_project(p).ok()),
    })
}

/// Discover the Frame project by walking up from the given directory,
/// looking for a `frame/` subdirectory.
pub fn discover_project(start: &Path) -> Result<PathBuf, ProjectError> {
    let mut current = start.to_path_buf();
    loop {
        let frame_dir = current.join("frame");
        if frame_dir.is_dir() && frame_dir.join("project.toml").exists() {
            return Ok(current);
        }
        if !current.pop() {
            return Err(ProjectError::NotAProject);
        }
    }
}

/// Load a complete Frame project from the given root directory.
pub fn load_project(root: &Path) -> Result<Project, ProjectError> {
    let frame_dir = root.join("frame");
    if !frame_dir.is_dir() {
        return Err(ProjectError::NotAProject);
    }

    // Read and parse project.toml
    let config_path = frame_dir.join("project.toml");
    let config_text = fs::read_to_string(&config_path).map_err(|e| ProjectError::ReadError {
        path: config_path.clone(),
        source: e,
    })?;
    let config: ProjectConfig = toml::from_str(&config_text)?;

    // Load tracks
    let notes = config.notes.effective();
    let mut cache = crate::io::notes::BucketCache::new(&frame_dir);
    let mut tracks = Vec::new();
    for track_config in &config.tracks {
        let track_path = frame_dir.join(&track_config.file);
        if track_path.exists() {
            let track_text =
                fs::read_to_string(&track_path).map_err(|e| ProjectError::ReadError {
                    path: track_path.clone(),
                    source: e,
                })?;
            let mut track = parse_track(&track_text);
            attach_track_with(&mut cache, notes, &mut track);
            tracks.push((track_config.id.clone(), track));
        }
    }

    // Load inbox
    let inbox_path = frame_dir.join("inbox.md");
    let inbox = if inbox_path.exists() {
        let inbox_text = fs::read_to_string(&inbox_path).map_err(|e| ProjectError::ReadError {
            path: inbox_path.clone(),
            source: e,
        })?;
        let (inbox, dropped) = parse_inbox(&inbox_text);
        if !dropped.is_empty() {
            crate::io::recovery::log_recovery(
                &frame_dir,
                crate::io::recovery::RecoveryEntry {
                    timestamp: chrono::Utc::now(),
                    category: crate::io::recovery::RecoveryCategory::Parser,
                    description: "dropped lines".to_string(),
                    fields: vec![("Source".to_string(), "inbox.md".to_string())],
                    body: dropped.join("\n"),
                },
            );
        }
        Some(inbox)
    } else {
        None
    };

    Ok(Project {
        root: root.to_path_buf(),
        frame_dir,
        config,
        tracks,
        inbox,
    })
}

/// Load archived tasks from `frame/archive/*.md` files.
///
/// Returns a list of `(track_id, tasks)` pairs, **sorted by track id**. The track
/// ID is derived from the archive filename stem (e.g., `archive/main.md` →
/// `"main"`). Skips the `_tracks/` subdirectory (which holds archived
/// whole-track files).
///
/// Sorted because `read_dir` order is whatever the filesystem says, and two
/// callers now resolve a task id against this list in order: `fr show`'s
/// fallback, which must pick the same archive twice running, and `fr search`,
/// whose archive groups would otherwise come back shuffled.
pub fn load_archives(
    frame_dir: &Path,
) -> Result<Vec<(String, Vec<crate::model::task::Task>)>, ProjectError> {
    let archive_dir = frame_dir.join("archive");
    if !archive_dir.is_dir() {
        return Ok(Vec::new());
    }

    let notes = crate::io::notes::settings_or_inline(frame_dir);
    let mut cache = crate::io::notes::BucketCache::new(frame_dir);
    let mut archives = Vec::new();
    let entries = fs::read_dir(&archive_dir).map_err(|e| ProjectError::ReadError {
        path: archive_dir.clone(),
        source: e,
    })?;

    for entry in entries {
        let entry = entry?;
        let path = entry.path();

        // Skip directories (e.g., _tracks/)
        if path.is_dir() {
            continue;
        }

        // Only process .md files
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }

        let track_id = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();

        let content = fs::read_to_string(&path).map_err(|e| ProjectError::ReadError {
            path: path.clone(),
            source: e,
        })?;

        let mut tasks = crate::parse::parse_archive(&content).tasks;
        if !tasks.is_empty() {
            if let NotesSettings::External { width } = notes {
                crate::io::notes::attach_with(&mut cache, width, &mut tasks);
            }
            archives.push((track_id, tasks));
        }
    }

    archives.sort_by(|(a, _), (b, _)| a.cmp(b));
    Ok(archives)
}

/// One list of archived tasks, and where it came from.
///
/// Two file shapes end up here and a reader almost always wants both:
/// `archive/<track>.md`, the done tasks `fr clean` moved out of a live track,
/// and `archive/_tracks/<track>.md`, a whole track that `fr track archive` moved
/// intact. Together they are exactly the tasks a project still holds that
/// [`load_project`] does not return — the second shape because an archived
/// track's config `file` field still reads `tracks/<id>.md` and that file is
/// gone, so the row is skipped on load.
pub struct ArchivedTasks {
    /// The track the tasks were archived from, derived from the filename stem.
    pub track_id: String,
    /// Path relative to `frame/` — the convention `TrackConfig::file` uses.
    /// `archive/<track>.md` or `archive/_tracks/<track>.md`, which is also what
    /// distinguishes the two shapes to a caller that cares.
    pub file: String,
    /// For a done-task archive, the archive's flat task list; for a whole
    /// archived track, every task in every section of it.
    pub tasks: Vec<Task>,
}

/// Every archived task list, done-task archives first and each group sorted by
/// track id. Unreadable files contribute nothing — this is a fallback path for
/// readers, and a project whose archive directory is damaged should still answer
/// what it can rather than fail the command that asked.
pub fn archived_task_lists(frame_dir: &Path) -> Vec<ArchivedTasks> {
    let mut out = Vec::new();

    if let Ok(archives) = load_archives(frame_dir) {
        for (track_id, tasks) in archives {
            out.push(ArchivedTasks {
                file: format!("archive/{}.md", track_id),
                track_id,
                tasks,
            });
        }
    }

    let notes = crate::io::notes::settings_or_inline(frame_dir);
    let mut cache = crate::io::notes::BucketCache::new(frame_dir);
    let mut whole = Vec::new();
    if let Ok(entries) = fs::read_dir(frame_dir.join("archive").join("_tracks")) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("md") {
                continue;
            }
            let Ok(content) = fs::read_to_string(&path) else {
                continue;
            };
            let Some(track_id) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let mut track = parse_track(&content);
            attach_track_with(&mut cache, notes, &mut track);
            let mut tasks = Vec::new();
            for node in &track.nodes {
                if let crate::model::track::TrackNode::Section { tasks: section, .. } = node {
                    tasks.extend(section.iter().cloned());
                }
            }
            whole.push(ArchivedTasks {
                track_id: track_id.to_string(),
                file: format!("archive/_tracks/{}.md", track_id),
                tasks,
            });
        }
    }
    whole.sort_by(|a, b| a.track_id.cmp(&b.track_id));
    out.extend(whole);

    out
}

/// Attach notes from the buckets to every task in `track`, recording what was
/// found as its base. A no-op in the inline layout.
pub fn attach_track_with(
    cache: &mut crate::io::notes::BucketCache,
    notes: NotesSettings,
    track: &mut Track,
) {
    let NotesSettings::External { width } = notes else {
        return;
    };
    let mut base = crate::model::notes::NotesBase::default();
    for node in track.nodes.iter_mut() {
        if let crate::model::track::TrackNode::Section { tasks, .. } = node {
            let found = crate::io::notes::attach_with(cache, width, tasks);
            base.notes.extend(found.notes);
            base.blocked.extend(found.blocked);
        }
    }
    track.notes_base = Some(base);
}

/// [`attach_track_with`] for one track read on its own.
pub fn attach_track(frame_dir: &Path, track: &mut Track) {
    let mut cache = crate::io::notes::BucketCache::new(frame_dir);
    attach_track_with(
        &mut cache,
        crate::io::notes::settings_or_inline(frame_dir),
        track,
    );
}

/// Attach notes to an archive's tasks, recording what was found as its base.
pub fn attach_archive(frame_dir: &Path, archive: &mut Archive) {
    if let NotesSettings::External { width } = crate::io::notes::settings_or_inline(frame_dir) {
        archive.notes_base = Some(crate::io::notes::attach(
            frame_dir,
            width,
            &mut archive.tasks,
        ));
    }
}

/// Read and parse a track file with its notes attached. `None` if it cannot be
/// read.
pub fn read_track(frame_dir: &Path, file_path: &str) -> Option<Track> {
    let text = fs::read_to_string(frame_dir.join(file_path)).ok()?;
    let mut track = parse_track(&text);
    attach_track(frame_dir, &mut track);
    Some(track)
}

/// Read and parse an archive file with its notes attached. `None` if it cannot
/// be read.
pub fn read_archive(frame_dir: &Path, file_path: &str) -> Option<Archive> {
    let text = fs::read_to_string(frame_dir.join(file_path)).ok()?;
    let mut archive = crate::parse::parse_archive(&text);
    attach_archive(frame_dir, &mut archive);
    Some(archive)
}

/// The notes settings a write must honour. An unreadable config is an error,
/// never a silent fall back to inline: writing notes into a track file of an
/// external project is exactly the damage this layout exists to avoid.
fn write_settings(frame_dir: &Path) -> Result<NotesSettings, ProjectError> {
    crate::io::notes::settings(frame_dir)
        .map_err(|e| ProjectError::IoError(std::io::Error::other(e)))
}

/// Send each note a save could not write to the recovery log. The bucket kept
/// the version on disk, which changed since this copy was loaded.
fn log_note_conflicts(frame_dir: &Path, file_path: &str, report: &crate::io::notes::SaveReport) {
    for c in &report.conflicts {
        crate::io::recovery::log_recovery(
            frame_dir,
            crate::io::recovery::RecoveryEntry {
                timestamp: chrono::Utc::now(),
                category: crate::io::recovery::RecoveryCategory::Conflict,
                description: format!("note for {} changed on disk and here", c.id),
                fields: vec![
                    ("Task".to_string(), c.id.clone()),
                    ("Bucket".to_string(), c.bucket.clone()),
                    ("Source".to_string(), file_path.to_string()),
                ],
                body: c.ours.clone().unwrap_or_default(),
            },
        );
    }
}

/// Write `content` to `file_path`, logging it to the recovery log if the write
/// fails.
fn write_task_file(
    frame_dir: &Path,
    file_path: &str,
    what: &str,
    content: String,
) -> Result<(), ProjectError> {
    let full_path = frame_dir.join(file_path);
    if let Err(e) = crate::io::recovery::atomic_write(&full_path, content.as_bytes()) {
        crate::io::recovery::log_recovery(
            frame_dir,
            crate::io::recovery::RecoveryEntry {
                timestamp: chrono::Utc::now(),
                category: crate::io::recovery::RecoveryCategory::Write,
                description: format!("{what} write failed"),
                fields: vec![
                    ("Target".to_string(), file_path.to_string()),
                    ("Error".to_string(), e.to_string()),
                ],
                body: content,
            },
        );
        return Err(ProjectError::ReadError {
            path: full_path,
            source: e,
        });
    }
    Ok(())
}

/// Save a track file back to disk
pub fn save_track(frame_dir: &Path, file_path: &str, track: &Track) -> Result<(), ProjectError> {
    save_track_reporting(frame_dir, file_path, track).map(|_| ())
}

/// [`save_track`], returning what it did to the note buckets. A session that
/// keeps the track in memory sets the report's `new_base` on it.
pub fn save_track_reporting(
    frame_dir: &Path,
    file_path: &str,
    track: &Track,
) -> Result<crate::io::notes::SaveReport, ProjectError> {
    // A track carrying two sections of one kind is healed on its way out, by
    // whatever write happens to come next.
    //
    // **Here and not in `serialize_track`**, which stays a pure function of the
    // model so the parse/serialize pair keeps round-tripping — the property
    // suites test that pair, and a repair hidden inside it would mean a damaged
    // fixture no longer survives parse → serialize. **Here and not at parse**,
    // so `fr check` still sees, and can report, what is actually on disk.
    //
    // The clone is paid only by a damaged track; the check is a walk of the
    // node list.
    let healed;
    let track = if track.has_duplicate_sections() {
        let mut copy = track.clone();
        copy.merge_duplicate_sections();
        healed = copy;
        &healed
    } else {
        track
    };
    let NotesSettings::External { width } = write_settings(frame_dir)? else {
        let content = crate::parse::serialize_track(track);
        write_task_file(frame_dir, file_path, "track", content)?;
        return Ok(crate::io::notes::SaveReport::default());
    };

    let blocked = track
        .notes_base
        .as_ref()
        .map(|b| b.blocked.clone())
        .unwrap_or_default();
    let mut stripped = track.clone();
    let mut all_tasks = Vec::new();
    for node in stripped.nodes.iter_mut() {
        if let crate::model::track::TrackNode::Section { tasks, .. } = node {
            all_tasks.extend(tasks.iter().cloned());
            *tasks = crate::io::notes::strip(tasks, &blocked);
        }
    }
    let content = crate::parse::serialize_track(&stripped);
    let report = crate::io::notes::save_file(
        frame_dir,
        width,
        &all_tasks,
        track.notes_base.as_ref(),
        || write_task_file(frame_dir, file_path, "track", content),
    )?;
    log_note_conflicts(frame_dir, file_path, &report);
    Ok(report)
}

/// Save an archive file (`archive/<track>.md`) back to disk, notes and all.
///
/// Every archive write goes through here, so the external layout cannot be
/// bypassed by a caller that formats the file itself.
pub fn save_archive(
    frame_dir: &Path,
    file_path: &str,
    archive: &Archive,
) -> Result<crate::io::notes::SaveReport, ProjectError> {
    let NotesSettings::External { width } = write_settings(frame_dir)? else {
        let content = crate::parse::serialize_archive(archive);
        write_task_file(frame_dir, file_path, "archive", content)?;
        return Ok(crate::io::notes::SaveReport::default());
    };
    let blocked = archive
        .notes_base
        .as_ref()
        .map(|b| b.blocked.clone())
        .unwrap_or_default();
    let mut stripped = archive.clone();
    stripped.tasks = crate::io::notes::strip(&archive.tasks, &blocked);
    let content = crate::parse::serialize_archive(&stripped);
    let report = crate::io::notes::save_file(
        frame_dir,
        width,
        &archive.tasks,
        archive.notes_base.as_ref(),
        || write_task_file(frame_dir, file_path, "archive", content),
    )?;
    log_note_conflicts(frame_dir, file_path, &report);
    Ok(report)
}

/// Save the inbox file back to disk
pub fn save_inbox(frame_dir: &Path, inbox: &Inbox) -> Result<(), ProjectError> {
    let inbox_path = frame_dir.join("inbox.md");
    let content = crate::parse::serialize_inbox(inbox);
    if let Err(e) = crate::io::recovery::atomic_write(&inbox_path, content.as_bytes()) {
        crate::io::recovery::log_recovery(
            frame_dir,
            crate::io::recovery::RecoveryEntry {
                timestamp: chrono::Utc::now(),
                category: crate::io::recovery::RecoveryCategory::Write,
                description: "inbox write failed".to_string(),
                fields: vec![
                    ("Target".to_string(), "inbox.md".to_string()),
                    ("Error".to_string(), e.to_string()),
                ],
                body: content,
            },
        );
        return Err(ProjectError::ReadError {
            path: inbox_path,
            source: e,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn create_test_project(dir: &Path) {
        let frame_dir = dir.join("frame");
        fs::create_dir_all(frame_dir.join("tracks")).unwrap();

        fs::write(
            frame_dir.join("project.toml"),
            r#"
[project]
name = "test"

[[tracks]]
id = "main"
name = "Main Track"
state = "active"
file = "tracks/main.md"
"#,
        )
        .unwrap();

        fs::write(
            frame_dir.join("tracks/main.md"),
            "\
# Main Track

## Backlog

- [ ] `M-001` First task

## Done
",
        )
        .unwrap();

        fs::write(
            frame_dir.join("inbox.md"),
            "\
# Inbox

- A quick note #bug
",
        )
        .unwrap();
    }

    #[test]
    fn test_discover_project() {
        let tmp = TempDir::new().unwrap();
        create_test_project(tmp.path());

        // Discover from root
        let root = discover_project(tmp.path()).unwrap();
        assert_eq!(root, tmp.path());

        // Discover from subdirectory
        let sub = tmp.path().join("frame/tracks");
        let root = discover_project(&sub).unwrap();
        assert_eq!(root, tmp.path());
    }

    #[test]
    fn test_discover_project_not_found() {
        let tmp = TempDir::new().unwrap();
        assert!(discover_project(tmp.path()).is_err());
    }

    /// `project_at` accepts a root and nothing else — where `discover_project`
    /// from the same subdirectory resolves upward to that root.
    #[test]
    fn test_project_at_does_not_search_upward() {
        let tmp = TempDir::new().unwrap();
        create_test_project(tmp.path());

        assert_eq!(project_at(tmp.path()).unwrap(), tmp.path());

        let sub = tmp.path().join("frame/tracks");
        assert_eq!(discover_project(&sub).unwrap(), tmp.path());
        let err = project_at(&sub).expect_err("resolved upward");
        // The enclosing project is carried, so the refusal can name it.
        match err {
            ProjectError::NotAProjectAt { enclosing, .. } => {
                assert_eq!(enclosing.as_deref(), Some(tmp.path()));
            }
            other => panic!("wrong error: {other}"),
        }
    }

    /// Outside any project there is nothing to point at, and the message says
    /// only that the named path is not a project.
    #[test]
    fn test_project_at_outside_any_project_has_no_enclosing() {
        let tmp = TempDir::new().unwrap();
        let err = project_at(tmp.path()).expect_err("not a project");
        assert!(
            !err.to_string().contains("enclosing"),
            "unexpected hint: {err}"
        );
    }

    #[test]
    fn test_load_project() {
        let tmp = TempDir::new().unwrap();
        create_test_project(tmp.path());

        let project = load_project(tmp.path()).unwrap();
        assert_eq!(project.config.project.name, "test");
        assert_eq!(project.tracks.len(), 1);
        assert_eq!(project.tracks[0].0, "main");
        assert_eq!(project.tracks[0].1.backlog().len(), 1);
        assert!(project.inbox.is_some());
        assert_eq!(project.inbox.as_ref().unwrap().items.len(), 1);
    }
}
