//! Reading and writing notes in the external layout.
//!
//! **The in-memory model does not change between layouts.** A task has a note
//! as [`Metadata::Note`] whether it came from the track file or a bucket.
//! Everything here happens at the file boundary:
//!
//! - **On load** ([`attach`]) a track or archive's tasks get their notes from
//!   the buckets, and the file records what it found as its
//!   [`NotesBase`].
//! - **On save** ([`save_file`]) the file is written without notes and every
//!   bucket its tasks touch is brought to what memory holds, merged section by
//!   section against that base. A bucket is written only when its bytes change
//!   and deleted when its last note goes.
//!
//! So every path that re-keys, moves or deletes a task moves its note without
//! knowing buckets exist: the note follows the task in memory, and the save
//! derives the buckets from where the tasks now are.
//!
//! **Inline projects never reach this module's write path.** Every entry point
//! returns early for [`NotesSettings::Inline`], so a project that never
//! converts is byte-for-byte what it was.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::model::config::{NotesSettings, ProjectConfig};
use crate::model::notes::{BucketKey, NOTES_DIR, NotesBase};
use crate::model::task::{Metadata, Task};
use crate::model::task_id::TaskId;
use crate::parse::LineEnding;
use crate::parse::bucket::{Bucket, is_empty_note, normalize_note, parse_bucket, serialize_bucket};

/// The project's notes settings, read from `project.toml`.
///
/// Read fresh rather than threaded through, because the save paths that need
/// it are called from dozens of places holding only a frame directory — and
/// because a layout change made by another process must be seen by the next
/// write, not the next restart.
pub fn settings(frame_dir: &Path) -> Result<NotesSettings, String> {
    let path = frame_dir.join("project.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        // No config declares no layout: nothing can have converted it.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(NotesSettings::Inline),
        Err(e) => return Err(format!("could not read {}: {}", path.display(), e)),
    };
    let config: ProjectConfig =
        toml::from_str(&text).map_err(|e| format!("could not parse project.toml: {}", e))?;
    Ok(config.notes.effective())
}

/// [`settings`], treating an unreadable config as the inline layout. For read
/// paths only: a reader that cannot see the config attaches nothing and shows
/// tasks without notes, which is visible and harmless. A writer must use
/// [`settings`] and refuse instead.
pub fn settings_or_inline(frame_dir: &Path) -> NotesSettings {
    settings(frame_dir).unwrap_or(NotesSettings::Inline)
}

/// The note a task carries, if it carries exactly one. `Err` for a task with
/// two `note:` fields, which has no single value to put in a bucket.
fn single_note(task: &Task) -> Result<Option<&str>, ()> {
    let mut found = None;
    for m in &task.metadata {
        if let Metadata::Note(n) = m {
            if found.is_some() {
                return Err(());
            }
            found = Some(n.as_str());
        }
    }
    Ok(found)
}

/// The value a note is stored as. Trailing blank lines are not part of a note
/// in either layout — the task parser trims them inline, and a bucket body
/// cannot end blank — so comparisons are made on this form.
fn stored(note: &str) -> Option<String> {
    (!is_empty_note(note)).then(|| normalize_note(note))
}

/// Every task in a tree, parents before children.
pub fn walk<'a>(tasks: &'a [Task], out: &mut Vec<&'a Task>) {
    for t in tasks {
        out.push(t);
        walk(&t.subtasks, out);
    }
}

fn walk_mut(tasks: &mut [Task], f: &mut dyn FnMut(&mut Task)) {
    for t in tasks {
        f(t);
        walk_mut(&mut t.subtasks, f);
    }
}

/// The bucket key for a task, if it has a structured ID.
fn key_of(task: &Task, width: u32) -> Option<(String, BucketKey)> {
    let id = task.id.as_ref()?;
    let key = BucketKey::for_id(id, width)?;
    Some((id.as_str().to_string(), key))
}

/// Buckets read during one load or save, each read at most once.
pub struct BucketCache {
    frame_dir: PathBuf,
    loaded: HashMap<BucketKey, Option<Bucket>>,
}

impl BucketCache {
    pub fn new(frame_dir: &Path) -> Self {
        BucketCache {
            frame_dir: frame_dir.to_path_buf(),
            loaded: HashMap::new(),
        }
    }

    /// The bucket at `key`, or `None` if there is no such file.
    pub fn get(&mut self, key: &BucketKey) -> Option<&Bucket> {
        let frame_dir = &self.frame_dir;
        self.loaded
            .entry(key.clone())
            .or_insert_with(|| {
                std::fs::read_to_string(frame_dir.join(key.rel_path()))
                    .ok()
                    .map(|text| parse_bucket(&text))
            })
            .as_ref()
    }

    /// The note held for `id` in `key`'s bucket: the first section naming it.
    pub fn section(&mut self, key: &BucketKey, id: &str) -> Option<String> {
        self.get(key)?
            .sections
            .iter()
            .find(|s| s.id == id)
            .map(|s| s.body.clone())
    }
}

/// Attach notes from the buckets to `tasks`, returning what was found.
///
/// A task that already carries an inline note — a file written by an older
/// binary, or merged in from a branch that predates the conversion — is
/// settled by the duplicate rule: identical, or one a prefix of the other,
/// keeps the longer in memory, and the next save moves it into the bucket.
/// Anything else is left exactly as found and recorded in
/// [`NotesBase::blocked`], so no save can choose between them.
pub fn attach(frame_dir: &Path, width: u32, tasks: &mut [Task]) -> NotesBase {
    let mut cache = BucketCache::new(frame_dir);
    attach_with(&mut cache, width, tasks)
}

/// [`attach`] sharing a cache, for a caller loading several files at once.
pub fn attach_with(cache: &mut BucketCache, width: u32, tasks: &mut [Task]) -> NotesBase {
    let mut base = NotesBase::default();
    walk_mut(tasks, &mut |task| {
        let Some((id, key)) = key_of(task, width) else {
            return;
        };
        let section = cache.section(&key, &id);
        if let Some(s) = &section {
            base.notes.insert(id.clone(), s.clone());
        }
        let inline = match single_note(task) {
            Ok(n) => n.map(str::to_string),
            Err(()) => {
                base.blocked.insert(id);
                return;
            }
        };
        match (inline, section) {
            (None, None) => {}
            (None, Some(s)) => {
                if !is_empty_note(&s) {
                    task.metadata.push(Metadata::Note(s));
                }
            }
            (Some(_), None) => {}
            (Some(inline), Some(s)) => {
                let a = normalize_note(&inline);
                if a == s || s.starts_with(&a) {
                    set_note(task, s);
                } else if a.starts_with(&s) {
                    // Inline is the longer: memory keeps it as it is.
                } else {
                    base.blocked.insert(id);
                }
            }
        }
    });
    base
}

/// Attach notes from an in-memory map rather than the buckets: the ancestor
/// side of a merge, rebuilt from a [`NotesBase`].
pub fn attach_from_map(track: &mut crate::model::track::Track, notes: &BTreeMap<String, String>) {
    for node in track.nodes.iter_mut() {
        if let crate::model::track::TrackNode::Section { tasks, .. } = node {
            walk_mut(tasks, &mut |task| {
                if single_note(task) != Ok(None) {
                    return;
                }
                if let Some(id) = &task.id
                    && let Some(n) = notes.get(id.as_str())
                    && !is_empty_note(n)
                {
                    task.metadata.push(Metadata::Note(n.clone()));
                }
            });
        }
    }
}

fn set_note(task: &mut Task, value: String) {
    for m in task.metadata.iter_mut() {
        if let Metadata::Note(n) = m {
            if *n != value {
                *n = value;
                task.dirty = true;
            }
            return;
        }
    }
    task.metadata.push(Metadata::Note(value));
}

/// Whether a task's own source lines hold a `note:` field — an inline note in
/// the file, as opposed to one attached from a bucket.
fn source_has_note(task: &Task) -> bool {
    task.source_text.as_ref().is_some_and(|lines| {
        lines
            .iter()
            .skip(1)
            .any(|l| l.trim_start().starts_with("- note:"))
    })
}

/// A copy of `tasks` with every note removed, ready to write to a track or
/// archive file in the external layout. A task whose note was in the file
/// itself is marked dirty so it is rewritten without it; one whose note came
/// from a bucket stays clean and is written verbatim. Notes in `blocked` stay
/// where they are.
pub fn strip(tasks: &[Task], blocked: &BTreeSet<String>) -> Vec<Task> {
    let mut out = tasks.to_vec();
    walk_mut(&mut out, &mut |task| {
        if let Some(id) = &task.id
            && blocked.contains(id.as_str())
        {
            return;
        }
        let before = task.metadata.len();
        task.metadata.retain(|m| !matches!(m, Metadata::Note(_)));
        if task.metadata.len() != before && source_has_note(task) {
            task.dirty = true;
        }
    });
    out
}

/// A task subtree as inline markdown, notes included whichever file they came
/// from: the form the recovery log keeps a deleted task in, so the record holds
/// everything the task held. A task whose note was attached from a bucket is
/// written in canonical form, since its source lines do not carry the note.
pub fn serialize_with_notes(task: &Task) -> String {
    let mut copy = task.clone();
    walk_mut(std::slice::from_mut(&mut copy), &mut |t| {
        if single_note(t) != Ok(None) && !source_has_note(t) {
            t.dirty = true;
        }
    });
    crate::parse::serialize_tasks(std::slice::from_ref(&copy), 0).join("\n")
}

/// A note this save could not write because the bucket changed on disk since
/// the file was loaded and memory changed it too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoteConflict {
    pub id: String,
    /// What memory held, which did not reach the bucket.
    pub ours: Option<String>,
    /// What the bucket holds, which was kept.
    pub theirs: Option<String>,
    pub bucket: String,
}

/// What a save did to the buckets.
#[derive(Debug, Clone, Default)]
pub struct SaveReport {
    /// Buckets written, relative to `frame/`.
    pub written: Vec<String>,
    /// Buckets deleted because their last note went.
    pub removed: Vec<String>,
    /// Sections changed both on disk and in memory. The disk version is kept;
    /// the caller sends memory's to the recovery log.
    pub conflicts: Vec<NoteConflict>,
    /// The file's base after the save: what the buckets now hold for its IDs.
    pub new_base: NotesBase,
}

/// One section's resolution.
enum Decision {
    Write(String),
    Remove,
    Keep,
}

/// Write a track or archive file and bring the buckets its tasks use into line.
///
/// `tasks` are the file's tasks as memory holds them, notes included.
/// `write_file` writes the file itself, without notes — the caller owns its
/// format. Order, so an interruption can leave an extra note but never lose
/// one: new and changed sections first, then the file, then sections removed.
///
/// Each section is a three-way merge: memory against the bucket on disk, with
/// `base` as the ancestor. A side that did not change gives way to one that
/// did; both changing to different text is a [`NoteConflict`], and the bucket
/// is left as it is. With no base — a file loaded without its notes — only a
/// note memory holds and the bucket does not is written, and nothing is
/// removed.
///
/// A removal for an ID that left this file is skipped while any track or
/// archive on disk still holds that ID: the task moved, it was not deleted.
pub fn save_file<E>(
    frame_dir: &Path,
    width: u32,
    tasks: &[Task],
    base: Option<&NotesBase>,
    write_file: impl FnOnce() -> Result<(), E>,
) -> Result<SaveReport, E>
where
    E: From<std::io::Error>,
{
    let mut all = Vec::new();
    walk(tasks, &mut all);

    let blocked: BTreeSet<String> = base.map(|b| b.blocked.clone()).unwrap_or_default();
    // Memory's view: every ID this file holds, with its note.
    let mut ours: BTreeMap<String, (BucketKey, Option<String>)> = BTreeMap::new();
    for task in &all {
        let Some((id, key)) = key_of(task, width) else {
            continue;
        };
        if blocked.contains(&id) || ours.contains_key(&id) {
            continue;
        }
        let note = match single_note(task) {
            Ok(n) => n.and_then(stored),
            Err(()) => continue,
        };
        ours.insert(id, (key, note));
    }

    let mut cache = BucketCache::new(frame_dir);
    let mut decisions: BTreeMap<BucketKey, Vec<(String, Decision)>> = BTreeMap::new();
    let mut report = SaveReport::default();
    let mut departed: Vec<(String, BucketKey)> = Vec::new();

    for (id, (key, note)) in &ours {
        let theirs = cache.section(key, id);
        let ancestor = base.and_then(|b| b.notes.get(id).cloned());
        let decision = if *note == theirs {
            Decision::Keep
        } else if base.is_none() {
            match (note, &theirs) {
                (Some(n), None) => Decision::Write(n.clone()),
                _ => Decision::Keep,
            }
        } else if theirs == ancestor {
            match note {
                Some(n) => Decision::Write(n.clone()),
                None => Decision::Remove,
            }
        } else if *note == ancestor {
            Decision::Keep
        } else {
            report.conflicts.push(NoteConflict {
                id: id.clone(),
                ours: note.clone(),
                theirs: theirs.clone(),
                bucket: key.rel_path(),
            });
            Decision::Keep
        };
        decisions
            .entry(key.clone())
            .or_default()
            .push((id.clone(), decision));
    }

    // IDs the file held when loaded and no longer does: removed, re-keyed or
    // moved elsewhere. Their sections go only if unchanged since the load.
    if let Some(base) = base {
        for (id, ancestor) in &base.notes {
            if ours.contains_key(id) || base.blocked.contains(id) {
                continue;
            }
            let Some(key) = BucketKey::for_id(&TaskId::parse(id), width) else {
                continue;
            };
            if cache.section(&key, id).as_ref() == Some(ancestor) {
                departed.push((id.clone(), key));
            }
        }
    }

    // Phase 1: additions and changes, removals held back.
    let mut pending_removals: BTreeMap<BucketKey, Vec<String>> = BTreeMap::new();
    for (key, items) in &decisions {
        let mut changed = false;
        let mut sections = current_sections(&mut cache, key);
        for (id, decision) in items {
            match decision {
                Decision::Write(body) => {
                    upsert(&mut sections, id, body);
                    changed = true;
                }
                Decision::Remove => pending_removals
                    .entry(key.clone())
                    .or_default()
                    .push(id.clone()),
                Decision::Keep => {}
            }
        }
        if changed {
            write_bucket(frame_dir, &mut cache, key, &sections, &mut report)?;
        }
    }

    write_file()?;

    // Phase 3: removals, now that the file no longer names them. An ID that
    // left this file for another one keeps its section.
    if !departed.is_empty() {
        let present = ids_on_disk(frame_dir);
        for (id, key) in departed {
            if !present.contains(&id) {
                pending_removals.entry(key).or_default().push(id);
            }
        }
    }
    for (key, ids) in &pending_removals {
        let mut sections = current_sections(&mut cache, key);
        let before = sections.len();
        sections.retain(|(id, _)| !ids.contains(id));
        if sections.len() != before {
            write_bucket(frame_dir, &mut cache, key, &sections, &mut report)?;
        }
    }

    // The base the file now has: whatever the buckets hold for its IDs.
    for (id, (key, _)) in &ours {
        if let Some(s) = cache.section(key, id) {
            report.new_base.notes.insert(id.clone(), s);
        }
    }
    report.new_base.blocked = blocked;
    Ok(report)
}

fn current_sections(cache: &mut BucketCache, key: &BucketKey) -> Vec<(String, String)> {
    cache
        .get(key)
        .map(|b| {
            b.sections
                .iter()
                .map(|s| (s.id.clone(), s.body.clone()))
                .collect()
        })
        .unwrap_or_default()
}

fn upsert(sections: &mut Vec<(String, String)>, id: &str, body: &str) {
    match sections.iter_mut().find(|(sid, _)| sid == id) {
        Some(slot) => slot.1 = body.to_string(),
        None => sections.push((id.to_string(), body.to_string())),
    }
}

/// Write `sections` as `key`'s bucket in canonical form — or delete the file
/// if none are left — and refresh the cache to match.
///
/// A bucket that holds text before its first section, other than the header,
/// is refused: the canonical form has nowhere to put it, and it is not frame's
/// to drop.
fn write_bucket(
    frame_dir: &Path,
    cache: &mut BucketCache,
    key: &BucketKey,
    sections: &[(String, String)],
    report: &mut SaveReport,
) -> std::io::Result<()> {
    let existing = cache.get(key).cloned();
    if let Some(b) = &existing
        && !b.preamble.is_empty()
    {
        return Err(std::io::Error::other(format!(
            "{} has text before its first section; fix it by hand (see `fr check`) before \
             frame writes to it",
            key.rel_path()
        )));
    }
    let eol = existing
        .as_ref()
        .map(|b| b.eol)
        .unwrap_or_else(|| project_eol(frame_dir));
    let path = frame_dir.join(key.rel_path());
    match serialize_bucket(sections, eol) {
        Some(text) => {
            let on_disk = std::fs::read_to_string(&path).ok();
            if on_disk.as_deref() != Some(text.as_str()) {
                if let Some(dir) = path.parent() {
                    crate::io::dryrun::create_dir_all(dir)?;
                }
                crate::io::recovery::atomic_write(&path, text.as_bytes())?;
                report.written.push(key.rel_path());
            }
            cache.loaded.insert(key.clone(), Some(parse_bucket(&text)));
        }
        None => {
            if path.exists() {
                remove_bucket(&path)?;
                report.removed.push(key.rel_path());
            }
            cache.loaded.insert(key.clone(), None);
        }
    }
    Ok(())
}

/// Delete a bucket file, and its prefix folder if that leaves it empty.
fn remove_bucket(path: &Path) -> std::io::Result<()> {
    crate::io::fault::maybe_fail(path)?;
    crate::io::dryrun::remove_file(path)?;
    if crate::io::dryrun::is_active() {
        return Ok(());
    }
    if let Some(dir) = path.parent()
        && std::fs::read_dir(dir).is_ok_and(|mut d| d.next().is_none())
    {
        let _ = std::fs::remove_dir(dir);
    }
    Ok(())
}

/// The line ending a new bucket takes: the one the project's track files use.
fn project_eol(frame_dir: &Path) -> LineEnding {
    let Ok(entries) = std::fs::read_dir(frame_dir.join("tracks")) else {
        return LineEnding::default();
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    paths
        .iter()
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("md"))
        .find_map(|p| std::fs::read_to_string(p).ok())
        .map(|t| LineEnding::detect(&t))
        .unwrap_or_default()
}

/// Every track and archive file under `frame/`, relative to it: the files a
/// task can live in. Config-listed track files, then whatever else is in
/// `tracks/`, `archive/` and `archive/_tracks/`.
pub fn task_files(frame_dir: &Path) -> Vec<(String, FileShape)> {
    let mut out: Vec<(String, FileShape)> = Vec::new();
    let mut seen = HashSet::new();
    if let Ok(text) = std::fs::read_to_string(frame_dir.join("project.toml"))
        && let Ok(config) = toml::from_str::<ProjectConfig>(&text)
    {
        for tc in &config.tracks {
            if seen.insert(tc.file.clone()) {
                out.push((tc.file.clone(), FileShape::Track));
            }
        }
    }
    for (dir, shape) in [
        ("tracks", FileShape::Track),
        ("archive", FileShape::Archive),
        ("archive/_tracks", FileShape::Track),
    ] {
        let Ok(entries) = std::fs::read_dir(frame_dir.join(dir)) else {
            continue;
        };
        let mut names: Vec<String> = entries
            .flatten()
            .filter(|e| e.path().is_file())
            .filter_map(|e| e.file_name().to_str().map(str::to_string))
            .filter(|n| n.ends_with(".md"))
            .collect();
        names.sort();
        for n in names {
            let rel = format!("{}/{}", dir, n);
            if seen.insert(rel.clone()) {
                out.push((rel, shape));
            }
        }
    }
    out
}

/// Which parser a task file needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileShape {
    Track,
    Archive,
}

/// Parse a task file's tasks without attaching notes.
pub fn read_tasks(frame_dir: &Path, rel: &str, shape: FileShape) -> Option<Vec<Task>> {
    let text = std::fs::read_to_string(frame_dir.join(rel)).ok()?;
    Some(match shape {
        FileShape::Archive => crate::parse::parse_archive(&text).tasks,
        FileShape::Track => crate::parse::parse_track(&text)
            .nodes
            .into_iter()
            .filter_map(|n| match n {
                crate::model::track::TrackNode::Section { tasks, .. } => Some(tasks),
                _ => None,
            })
            .flatten()
            .collect(),
    })
}

/// Every task ID any track or archive file on disk holds.
pub fn ids_on_disk(frame_dir: &Path) -> HashSet<String> {
    let mut out = HashSet::new();
    for (rel, shape) in task_files(frame_dir) {
        if let Some(tasks) = read_tasks(frame_dir, &rel, shape) {
            let mut all = Vec::new();
            walk(&tasks, &mut all);
            out.extend(
                all.iter()
                    .filter_map(|t| t.id.as_ref().map(|i| i.to_string())),
            );
        }
    }
    out
}

/// Every bucket file under `frame/notes/`, as `(prefix folder, file name)`.
/// Includes files that do not fit the bucket rule — that is for the caller to
/// judge.
pub fn bucket_files(frame_dir: &Path) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let Ok(prefixes) = std::fs::read_dir(frame_dir.join(NOTES_DIR)) else {
        return out;
    };
    let mut dirs: Vec<_> = prefixes.flatten().collect();
    dirs.sort_by_key(|e| e.file_name());
    for d in dirs {
        let name = d.file_name().to_string_lossy().to_string();
        if !d.path().is_dir() {
            out.push((String::new(), name));
            continue;
        }
        let Ok(files) = std::fs::read_dir(d.path()) else {
            continue;
        };
        let mut names: Vec<String> = files
            .flatten()
            .map(|f| f.file_name().to_string_lossy().to_string())
            .collect();
        names.sort();
        for f in names {
            out.push((name.clone(), f));
        }
    }
    out
}

/// The bucket file a task's note is in, relative to `frame/`, when the project
/// is external and the task has a note there.
pub fn bucket_for(frame_dir: &Path, task: &Task) -> Option<String> {
    let NotesSettings::External { width } = settings_or_inline(frame_dir) else {
        return None;
    };
    let note = single_note(task).ok().flatten()?;
    if is_empty_note(note) {
        return None;
    }
    let key = BucketKey::for_id(task.id.as_ref()?, width)?;
    Some(key.rel_path())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::task::TaskState;

    fn task(id: &str, note: Option<&str>) -> Task {
        let mut t = Task::new(TaskState::Todo, Some(TaskId::parse(id)), format!("t {id}"));
        if let Some(n) = note {
            t.metadata.push(Metadata::Note(n.to_string()));
        }
        t
    }

    fn frame() -> tempfile::TempDir {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join("tracks")).unwrap();
        tmp
    }

    fn save(dir: &Path, tasks: &[Task], base: Option<&NotesBase>) -> SaveReport {
        save_file::<std::io::Error>(dir, 50, tasks, base, || Ok(())).unwrap()
    }

    fn bucket(dir: &Path, rel: &str) -> Option<String> {
        std::fs::read_to_string(dir.join(rel)).ok()
    }

    #[test]
    fn a_note_lands_in_its_bucket_and_attaches_back() {
        let tmp = frame();
        let tasks = vec![task("BAC-b230", Some("hello")), task("BAC-7", None)];
        let r = save(tmp.path(), &tasks, Some(&NotesBase::default()));
        assert_eq!(r.written, vec!["notes/BAC/b-0200.md".to_string()]);
        let mut back = vec![task("BAC-b230", None), task("BAC-7", None)];
        let base = attach(tmp.path(), 50, &mut back);
        assert_eq!(back, tasks);
        assert_eq!(
            base.notes.get("BAC-b230").map(String::as_str),
            Some("hello")
        );
    }

    #[test]
    fn an_unchanged_save_writes_nothing() {
        let tmp = frame();
        let tasks = vec![task("BAC-1", Some("x"))];
        let r = save(tmp.path(), &tasks, Some(&NotesBase::default()));
        let r2 = save(tmp.path(), &tasks, Some(&r.new_base));
        assert!(r2.written.is_empty() && r2.removed.is_empty());
    }

    #[test]
    fn a_rekeyed_note_moves_and_its_empty_bucket_goes() {
        let tmp = frame();
        let r = save(
            tmp.path(),
            &[task("BAC-1", Some("x"))],
            Some(&NotesBase::default()),
        );
        let r2 = save(tmp.path(), &[task("BAC-60", Some("x"))], Some(&r.new_base));
        assert_eq!(r2.written, vec!["notes/BAC/0050.md".to_string()]);
        assert_eq!(r2.removed, vec!["notes/BAC/0000.md".to_string()]);
        assert!(bucket(tmp.path(), "notes/BAC/0000.md").is_none());
    }

    #[test]
    fn a_change_on_disk_alone_is_kept() {
        let tmp = frame();
        let r = save(
            tmp.path(),
            &[task("BAC-1", Some("x")), task("BAC-2", Some("y"))],
            Some(&NotesBase::default()),
        );
        // Someone else changes BAC-2; memory changes BAC-1.
        let path = tmp.path().join("notes/BAC/0000.md");
        let text = std::fs::read_to_string(&path)
            .unwrap()
            .replace("\ny\n", "\ny2\n");
        std::fs::write(&path, text).unwrap();
        let r2 = save(
            tmp.path(),
            &[task("BAC-1", Some("x1")), task("BAC-2", Some("y"))],
            Some(&r.new_base),
        );
        assert!(r2.conflicts.is_empty());
        let mut back = vec![task("BAC-1", None), task("BAC-2", None)];
        attach(tmp.path(), 50, &mut back);
        assert_eq!(
            back,
            vec![task("BAC-1", Some("x1")), task("BAC-2", Some("y2"))]
        );
    }

    #[test]
    fn the_same_section_changed_on_both_sides_is_a_conflict_and_disk_is_kept() {
        let tmp = frame();
        let r = save(
            tmp.path(),
            &[task("BAC-1", Some("x"))],
            Some(&NotesBase::default()),
        );
        let path = tmp.path().join("notes/BAC/0000.md");
        let text = std::fs::read_to_string(&path)
            .unwrap()
            .replace("\nx\n", "\ntheirs\n");
        std::fs::write(&path, text).unwrap();
        let r2 = save(
            tmp.path(),
            &[task("BAC-1", Some("ours"))],
            Some(&r.new_base),
        );
        assert_eq!(r2.conflicts.len(), 1);
        assert_eq!(r2.conflicts[0].ours.as_deref(), Some("ours"));
        assert!(
            bucket(tmp.path(), "notes/BAC/0000.md")
                .unwrap()
                .contains("theirs")
        );
    }

    #[test]
    fn without_a_base_nothing_on_disk_is_removed_or_overwritten() {
        let tmp = frame();
        save(
            tmp.path(),
            &[task("BAC-1", Some("x"))],
            Some(&NotesBase::default()),
        );
        let r = save(
            tmp.path(),
            &[task("BAC-1", None), task("BAC-2", Some("new"))],
            None,
        );
        assert!(r.removed.is_empty());
        let text = bucket(tmp.path(), "notes/BAC/0000.md").unwrap();
        assert!(text.contains("## BAC-1") && text.contains("## BAC-2"));
    }

    #[test]
    fn a_note_whose_task_moved_to_another_file_is_not_removed() {
        let tmp = frame();
        let r = save(
            tmp.path(),
            &[task("BAC-1", Some("x"))],
            Some(&NotesBase::default()),
        );
        // The task now lives in an archive file on disk.
        std::fs::create_dir_all(tmp.path().join("archive")).unwrap();
        std::fs::write(
            tmp.path().join("archive/a.md"),
            "# Archive — a\n\n- [x] `BAC-1` t\n",
        )
        .unwrap();
        let r2 = save(tmp.path(), &[], Some(&r.new_base));
        assert!(r2.removed.is_empty());
        assert!(bucket(tmp.path(), "notes/BAC/0000.md").is_some());
    }

    #[test]
    fn strip_rewrites_only_tasks_whose_note_was_inline() {
        let parsed = crate::parse::parse_archive(
            "# A\n\n- [x] `BAC-1` a\n  - note: inline\n- [x] `BAC-2` b\n",
        );
        let mut tasks = parsed.tasks;
        tasks[1].metadata.push(Metadata::Note("attached".into()));
        let out = strip(&tasks, &BTreeSet::new());
        assert!(out[0].dirty, "inline note must be rewritten out");
        assert!(!out[1].dirty, "attached note leaves the line verbatim");
        assert!(out.iter().all(|t| single_note(t) == Ok(None)));
    }

    #[test]
    fn a_diverging_inline_note_is_blocked_and_left_alone() {
        let tmp = frame();
        save(
            tmp.path(),
            &[task("BAC-1", Some("bucket text"))],
            Some(&NotesBase::default()),
        );
        let mut tasks = vec![task("BAC-1", Some("inline text"))];
        let base = attach(tmp.path(), 50, &mut tasks);
        assert!(base.blocked.contains("BAC-1"));
        let stripped = strip(&tasks, &base.blocked);
        assert_eq!(single_note(&stripped[0]), Ok(Some("inline text")));
        save(tmp.path(), &tasks, Some(&base));
        assert!(
            bucket(tmp.path(), "notes/BAC/0000.md")
                .unwrap()
                .contains("bucket text")
        );
    }
}
