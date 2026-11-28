//! `fr layout notes`: converting a project between the inline and external
//! notes layouts, and rebucketing an external one at a new width.
//!
//! # Gather everything, then write the target
//!
//! The conversion does not care which layout the project claims to be in. It
//! reads every note from everywhere it can be — `note:` fields in every track
//! and archive file, and every section of every file under `frame/notes/`,
//! whatever width wrote it — settles duplicates by one rule, and then writes
//! the target layout in canonical form. Width is irrelevant on the read side
//! because sections are keyed by ID, not by file.
//!
//! That is what makes it safe to interrupt: running it again from any
//! intermediate state gathers the same notes and writes the same result. The
//! `frame/.inflight` marker records the target, and the next write command
//! simply runs it again ([`crate::ops::recover`]).
//!
//! # Order
//!
//! An interruption may leave an extra copy of a note, never no copy:
//!
//! - to external: new buckets, then track and archive files (notes removed),
//!   then the settings, then buckets that are no longer wanted;
//! - to inline: track and archive files (notes added), then the settings, then
//!   every bucket.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::io::notes::{FileShape, task_files, walk};
use crate::model::archive::Archive;
use crate::model::config::{FORMAT_EXTERNAL_NOTES, NotesSettings};
use crate::model::notes::{BucketKey, NOTES_DIR};
use crate::model::task::{Metadata, Task};
use crate::model::track::{Track, TrackNode};
use crate::parse::LineEnding;
use crate::parse::bucket::{is_empty_note, normalize_note, parse_bucket, serialize_bucket};

/// A task file as read for the conversion, notes unattached.
enum Parsed {
    Track(Track),
    Archive(Archive),
}

impl Parsed {
    fn tasks(&self) -> Vec<&Task> {
        let mut out = Vec::new();
        match self {
            Parsed::Track(t) => {
                for node in &t.nodes {
                    if let TrackNode::Section { tasks, .. } = node {
                        walk(tasks, &mut out);
                    }
                }
            }
            Parsed::Archive(a) => walk(&a.tasks, &mut out),
        }
        out
    }

    fn for_each_task_mut(&mut self, f: &mut dyn FnMut(&mut Task)) {
        fn rec(tasks: &mut [Task], f: &mut dyn FnMut(&mut Task)) {
            for t in tasks {
                f(t);
                rec(&mut t.subtasks, f);
            }
        }
        match self {
            Parsed::Track(t) => {
                for node in t.nodes.iter_mut() {
                    if let TrackNode::Section { tasks, .. } = node {
                        rec(tasks, f);
                    }
                }
            }
            Parsed::Archive(a) => rec(&mut a.tasks, f),
        }
    }

    fn serialize(&self) -> String {
        match self {
            Parsed::Track(t) => crate::parse::serialize_track(t),
            Parsed::Archive(a) => crate::parse::serialize_archive(a),
        }
    }
}

/// Every note in the project, wherever it was found.
pub struct Census {
    files: Vec<(String, Parsed, String)>,
    /// One value per ID, after the duplicate rule.
    pub notes: BTreeMap<String, String>,
    /// Bucket files read, relative to `frame/`.
    pub bucket_files: Vec<String>,
    /// Why the project cannot be converted as it stands. Empty when it can.
    pub blockers: Vec<String>,
    /// Inline notes with nothing in them, which have no section and are dropped.
    pub empty_notes: usize,
    /// Tasks carrying a note whose own lines are not what frame writes, so a
    /// round trip will not give back the same bytes for them.
    pub non_canonical: Vec<String>,
    /// IDs with a note that no task holds.
    pub orphans: Vec<String>,
    /// Tasks that had two or more `note:` fields, joined into one.
    pub joined: Vec<String>,
}

/// The duplicate rule: identical keeps one, a prefix keeps the longer, anything
/// else diverges and needs a person.
pub fn merge_duplicate(a: &str, b: &str) -> Option<String> {
    let (a, b) = (normalize_note(a), normalize_note(b));
    if a == b || b.starts_with(&a) {
        Some(b)
    } else if a.starts_with(&b) {
        Some(a)
    } else {
        None
    }
}

/// The note a task carries inline: `Ok(None)` for none, `Err` for two.
fn inline_note(task: &Task) -> Result<Option<&str>, ()> {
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

/// Every `note:` value a task carries, in file order.
fn all_notes(task: &Task) -> Vec<String> {
    task.metadata
        .iter()
        .filter_map(|m| match m {
            Metadata::Note(n) => Some(normalize_note(n)),
            _ => None,
        })
        .filter(|n| !is_empty_note(n))
        .collect()
}

/// A task's own lines as the serializer writes them in canonical form.
fn canonical_lines(task: &Task) -> Vec<String> {
    let mut t = task.clone();
    t.subtasks.clear();
    t.leading_lines.clear();
    t.trailing_lines.clear();
    t.dirty = true;
    crate::parse::serialize_tasks(&[t], task.depth * 2)
}

/// Read every note from every place one can be. Never writes.
pub fn census(frame_dir: &Path, target: NotesSettings) -> Census {
    let mut c = Census {
        files: Vec::new(),
        notes: BTreeMap::new(),
        bucket_files: Vec::new(),
        blockers: Vec::new(),
        empty_notes: 0,
        non_canonical: Vec::new(),
        orphans: Vec::new(),
        joined: Vec::new(),
    };

    let mut seen_ids: BTreeMap<String, usize> = BTreeMap::new();
    let mut diverged: BTreeSet<String> = BTreeSet::new();
    for (rel, shape) in task_files(frame_dir) {
        let Ok(text) = std::fs::read_to_string(frame_dir.join(&rel)) else {
            continue;
        };
        let parsed = match shape {
            FileShape::Track => Parsed::Track(crate::parse::parse_track(&text)),
            FileShape::Archive => Parsed::Archive(crate::parse::parse_archive(&text)),
        };
        for task in parsed.tasks() {
            if let Some(id) = &task.id {
                *seen_ids.entry(id.to_string()).or_default() += 1;
            }
            let joined;
            let note = match inline_note(task) {
                Ok(n) => n,
                // Two `note:` fields are joined the way `fr note` appends:
                // a blank line between them. Nothing is lost, and the task is
                // named in the report.
                Err(()) => {
                    joined = all_notes(task).join("\n\n");
                    if let Some(id) = &task.id {
                        c.joined.push(id.to_string());
                    }
                    Some(joined.as_str())
                }
            };
            let Some(note) = note else { continue };
            if is_empty_note(note) {
                c.empty_notes += 1;
                continue;
            }
            if target.is_external() && task.id.as_ref().is_none_or(|id| !id.is_structured()) {
                c.blockers.push(format!(
                    "{} in {} has a note but {}; {}",
                    label(task),
                    rel,
                    if task.id.is_none() {
                        "no ID"
                    } else {
                        "an ID frame cannot bucket"
                    },
                    if task.id.is_none() {
                        "run `fr clean` to assign one"
                    } else {
                        "give it an ID of the form PREFIX-123"
                    }
                ));
                continue;
            }
            if let Some(source) = &task.source_text
                && *source != canonical_lines(task)
                && let Some(id) = &task.id
            {
                c.non_canonical.push(id.to_string());
            }
            if let Some(id) = &task.id {
                add_note(&mut c.notes, &mut diverged, id.as_str(), note);
            }
        }
        c.files.push((rel, parsed, text));
    }

    for (id, n) in &seen_ids {
        if *n > 1 {
            c.blockers.push(format!(
                "{id} appears {n} times; run `fr check --fix` or fix it by hand"
            ));
        }
    }

    for (prefix, name) in crate::io::notes::bucket_files(frame_dir) {
        let rel = if prefix.is_empty() {
            format!("{NOTES_DIR}/{name}")
        } else {
            format!("{NOTES_DIR}/{prefix}/{name}")
        };
        if prefix.is_empty() || BucketKey::from_file(&prefix, &name, 1).is_none() {
            c.blockers.push(format!(
                "{rel} is not a note bucket; move it out of frame/{NOTES_DIR}/"
            ));
            continue;
        }
        let Ok(text) = std::fs::read_to_string(frame_dir.join(&rel)) else {
            c.blockers.push(format!("{rel} could not be read"));
            continue;
        };
        let bucket = parse_bucket(&text);
        if !bucket.preamble.is_empty() {
            c.blockers.push(format!(
                "{rel} has text before its first section; move it into a note or delete it"
            ));
        }
        for s in &bucket.sections {
            if !is_empty_note(&s.body) {
                add_note(&mut c.notes, &mut diverged, &s.id, &s.body);
            }
        }
        c.bucket_files.push(rel);
    }

    for id in &diverged {
        c.blockers.push(format!(
            "{id} has two different notes (inline and in a bucket, or in two buckets); \
             keep one by hand, or see `fr check`"
        ));
    }
    for id in c.notes.keys() {
        if !seen_ids.contains_key(id) {
            c.orphans.push(id.clone());
        }
    }
    if !target.is_external() {
        for id in &c.orphans {
            c.blockers.push(format!(
                "a note for {id} matches no task, and the inline layout has nowhere to put it"
            ));
        }
    }
    c
}

fn add_note(
    notes: &mut BTreeMap<String, String>,
    diverged: &mut BTreeSet<String>,
    id: &str,
    note: &str,
) {
    match notes.get(id) {
        None => {
            notes.insert(id.to_string(), normalize_note(note));
        }
        Some(existing) => match merge_duplicate(existing, note) {
            Some(m) => {
                notes.insert(id.to_string(), m);
            }
            None => {
                diverged.insert(id.to_string());
            }
        },
    }
}

fn label(task: &Task) -> String {
    match &task.id {
        Some(id) => id.to_string(),
        None => format!("\"{}\"", task.title),
    }
}

/// What a conversion did.
#[derive(Debug, Default)]
pub struct LayoutReport {
    pub from: String,
    pub to: String,
    pub notes: usize,
    pub files_written: Vec<String>,
    pub buckets_created: Vec<String>,
    pub buckets_removed: Vec<String>,
    /// The largest bucket written and its size in bytes.
    pub largest_bucket: Option<(String, usize)>,
    /// Buckets over the size threshold.
    pub oversized: Vec<(String, usize)>,
    pub empty_notes_dropped: usize,
    pub non_canonical: Vec<String>,
    pub orphans: Vec<String>,
    pub joined: Vec<String>,
    /// Nothing to do: the project was already in the target layout and form.
    pub unchanged: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum LayoutError {
    #[error("{0}")]
    Refused(String),
    #[error(transparent)]
    Project(#[from] crate::io::project_io::ProjectError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Why the project cannot be converted right now, before anything is read
/// for the conversion itself: a pending operation, or uncommitted changes.
pub fn check_working_copy(frame_dir: &Path) -> Result<(), LayoutError> {
    if let Some(marker) = crate::io::inflight::read(frame_dir) {
        return Err(LayoutError::Refused(format!(
            "an interrupted `fr {}` is still pending; run any write command (or `fr check`) to \
             finish it first",
            marker.operation.name()
        )));
    }
    if let Some(changed) = crate::io::git::uncommitted_under(frame_dir) {
        let local: BTreeSet<&str> = crate::io::project_io::LOCAL_ONLY_FRAME_FILES
            .iter()
            .copied()
            .collect();
        let changed: Vec<String> = changed
            .into_iter()
            .filter(|p| {
                let name = p.rsplit('/').next().unwrap_or(p);
                !local.contains(name) && !p.contains(&format!("/{}/", crate::tui::app::RESCUE_DIR))
            })
            .collect();
        if !changed.is_empty() {
            return Err(LayoutError::Refused(format!(
                "uncommitted changes under frame/ — commit them first, so the conversion is one \
                 commit you can undo:\n  {}",
                changed.join("\n  ")
            )));
        }
    }
    Ok(())
}

/// Convert the project to `target`. The caller holds the project lock.
///
/// Refuses, writing nothing, while [`Census::blockers`] is not empty. With
/// `marker` the conversion is recorded in `frame/.inflight` so an interruption
/// is completed by the next write command; recovery itself passes `false`,
/// since it runs under the marker it is completing.
pub fn convert(
    frame_dir: &Path,
    target: NotesSettings,
    marker: bool,
    size_threshold: u64,
) -> Result<LayoutReport, LayoutError> {
    let (config, mut doc) = crate::io::config_io::read_config(frame_dir)?;
    let from = config.notes.effective();
    let c = census(frame_dir, target);
    if !c.blockers.is_empty() {
        return Err(LayoutError::Refused(format!(
            "cannot convert the notes layout:\n  {}",
            c.blockers.join("\n  ")
        )));
    }

    let mut report = LayoutReport {
        from: from.to_string(),
        to: target.to_string(),
        notes: c.notes.len(),
        empty_notes_dropped: if target.is_external() {
            c.empty_notes
        } else {
            0
        },
        non_canonical: c.non_canonical.clone(),
        orphans: c.orphans.clone(),
        joined: c.joined.clone(),
        ..Default::default()
    };

    let guard = if marker {
        Some(crate::io::inflight::InFlight::begin(
            frame_dir,
            crate::io::inflight::Operation::NotesLayout {
                layout: match target {
                    NotesSettings::Inline => "inline".to_string(),
                    NotesSettings::External { .. } => "external".to_string(),
                },
                width: match target {
                    NotesSettings::Inline => None,
                    NotesSettings::External { width } => Some(width),
                },
            },
            &match target {
                NotesSettings::Inline => "fr layout notes inline".to_string(),
                NotesSettings::External { width } => {
                    format!("fr layout notes external --width {width}")
                }
            },
        )?)
    } else {
        None
    };

    let mut files = c.files;
    let wanted: BTreeMap<String, String> = match target {
        NotesSettings::External { width } => {
            let eol = project_eol(&files);
            let mut grouped: BTreeMap<BucketKey, Vec<(String, String)>> = BTreeMap::new();
            for (id, note) in &c.notes {
                if let Some(key) =
                    BucketKey::for_id(&crate::model::task_id::TaskId::parse(id), width)
                {
                    grouped
                        .entry(key)
                        .or_default()
                        .push((id.clone(), note.clone()));
                }
            }
            grouped
                .into_iter()
                .filter_map(|(key, notes)| {
                    let existing_eol = std::fs::read_to_string(frame_dir.join(key.rel_path()))
                        .ok()
                        .map(|t| LineEnding::detect(&t))
                        .unwrap_or(eol);
                    serialize_bucket(&notes, existing_eol).map(|text| (key.rel_path(), text))
                })
                .collect()
        }
        NotesSettings::Inline => BTreeMap::new(),
    };

    // 1. New and changed buckets.
    for (rel, text) in &wanted {
        let path = frame_dir.join(rel);
        let existing = std::fs::read_to_string(&path).ok();
        if existing.as_deref() != Some(text.as_str()) {
            if let Some(dir) = path.parent() {
                crate::io::dryrun::create_dir_all(dir)?;
            }
            crate::io::recovery::atomic_write(&path, text.as_bytes())?;
            if existing.is_none() {
                report.buckets_created.push(rel.clone());
            } else {
                report.files_written.push(rel.clone());
            }
        }
        let size = text.len();
        if report
            .largest_bucket
            .as_ref()
            .is_none_or(|(_, s)| size > *s)
        {
            report.largest_bucket = Some((rel.clone(), size));
        }
        if size as u64 > size_threshold {
            report.oversized.push((rel.clone(), size));
        }
    }

    // 2. Track and archive files.
    for (rel, parsed, original) in files.iter_mut() {
        match target {
            NotesSettings::External { .. } => {
                parsed.for_each_task_mut(&mut |task| {
                    let before = task.metadata.len();
                    task.metadata.retain(|m| !matches!(m, Metadata::Note(_)));
                    if task.metadata.len() != before {
                        task.dirty = true;
                    }
                });
            }
            NotesSettings::Inline => {
                parsed.for_each_task_mut(&mut |task| {
                    let Some(id) = &task.id else { return };
                    let Some(note) = c.notes.get(id.as_str()) else {
                        return;
                    };
                    let current = inline_note(task).ok().flatten().map(normalize_note);
                    if current.as_deref() == Some(note.as_str()) {
                        return;
                    }
                    task.metadata.retain(|m| !matches!(m, Metadata::Note(_)));
                    task.metadata.push(Metadata::Note(note.clone()));
                    task.dirty = true;
                });
            }
        }
        let text = parsed.serialize();
        if text != *original {
            crate::io::recovery::atomic_write(&frame_dir.join(rel.as_str()), text.as_bytes())?;
            report.files_written.push(rel.clone());
        }
    }

    // 3. Settings.
    let settings_changed = set_settings(&mut doc, target);
    if settings_changed {
        crate::io::config_io::write_config(frame_dir, &doc)?;
        report.files_written.push("project.toml".to_string());
    }

    // 4. Buckets no longer wanted.
    for rel in &c.bucket_files {
        if wanted.contains_key(rel) {
            continue;
        }
        let path = frame_dir.join(rel);
        crate::io::fault::maybe_fail(&path)?;
        crate::io::dryrun::remove_file(&path)?;
        report.buckets_removed.push(rel.clone());
    }
    if !crate::io::dryrun::is_active() {
        remove_empty_dirs(&frame_dir.join(NOTES_DIR));
    }

    report.unchanged = report.files_written.is_empty()
        && report.buckets_created.is_empty()
        && report.buckets_removed.is_empty();
    if let Some(g) = guard {
        g.commit();
    }
    Ok(report)
}

/// Write the notes settings for `target` into the config document. Returns
/// whether anything changed. Converting back to inline removes the keys, so a
/// round trip leaves `project.toml` as it was.
fn set_settings(doc: &mut toml_edit::DocumentMut, target: NotesSettings) -> bool {
    let before = doc.to_string();
    match target {
        NotesSettings::External { width } => {
            doc["format"] = toml_edit::value(FORMAT_EXTERNAL_NOTES as i64);
            if !doc.contains_table("notes") {
                doc["notes"] = toml_edit::table();
            }
            doc["notes"]["layout"] = toml_edit::value("external");
            doc["notes"]["bucket_width"] = toml_edit::value(width as i64);
        }
        NotesSettings::Inline => {
            doc.remove("notes");
            doc.remove("format");
        }
    }
    doc.to_string() != before
}

fn project_eol(files: &[(String, Parsed, String)]) -> LineEnding {
    files
        .iter()
        .find(|(rel, _, _)| rel.starts_with("tracks/"))
        .map(|(_, _, text)| LineEnding::detect(text))
        .unwrap_or_default()
}

fn remove_empty_dirs(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        if e.path().is_dir() {
            remove_empty_dirs(&e.path());
        }
    }
    if std::fs::read_dir(dir).is_ok_and(|mut d| d.next().is_none()) {
        let _ = std::fs::remove_dir(dir);
    }
}

/// What [`settle`] did.
#[derive(Debug, Default)]
pub struct SettleReport {
    /// Buckets written or created, relative to `frame/`.
    pub buckets_written: Vec<String>,
    /// Buckets deleted because nothing was left in them.
    pub buckets_removed: Vec<String>,
    /// Track and archive files rewritten without inline notes.
    pub files_written: Vec<String>,
    /// IDs whose notes could not be settled — copies that diverge — and were
    /// left exactly as they were.
    pub diverged: Vec<String>,
}

/// `fr check --fix` for notes in the external layout: put every note that can
/// be settled where the bucket rule says, in canonical form, once.
///
/// For each ID, every copy — an inline `note:` field, and every section in any
/// bucket — is merged by the duplicate rule. A settled note is written to its
/// bucket and removed from everywhere else; copies that diverge are left
/// exactly where they are, for a person. A section whose ID no task holds is
/// dropped only when another task's note has exactly its text (an interrupted
/// re-key); any other such note is kept, in its proper bucket.
///
/// Never discards text: anything replaced or dropped goes to the recovery log
/// first. Buckets with text before their first section, and files that are not
/// buckets, are not touched. Idempotent: a second run finds nothing to do.
pub fn settle(frame_dir: &Path, width: u32) -> Result<SettleReport, String> {
    let mut report = SettleReport::default();

    // Task files and their inline notes.
    let mut files: Vec<(String, Parsed, String)> = Vec::new();
    let mut ids: BTreeSet<String> = BTreeSet::new();
    let mut copies: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (rel, shape) in task_files(frame_dir) {
        let Ok(text) = std::fs::read_to_string(frame_dir.join(&rel)) else {
            continue;
        };
        let parsed = match shape {
            FileShape::Track => Parsed::Track(crate::parse::parse_track(&text)),
            FileShape::Archive => Parsed::Archive(crate::parse::parse_archive(&text)),
        };
        for task in parsed.tasks() {
            let Some(id) = &task.id else { continue };
            ids.insert(id.to_string());
            if !id.is_structured() {
                continue;
            }
            if let Ok(Some(note)) = inline_note(task)
                && !is_empty_note(note)
            {
                copies
                    .entry(id.to_string())
                    .or_default()
                    .push(normalize_note(note));
            }
        }
        files.push((rel, parsed, text));
    }

    // Every section of every bucket frame can write.
    let mut buckets: BTreeMap<String, (LineEnding, Vec<(String, String)>)> = BTreeMap::new();
    for (prefix, name) in crate::io::notes::bucket_files(frame_dir) {
        if prefix.is_empty() || BucketKey::from_file(&prefix, &name, width).is_none() {
            continue;
        }
        let rel = format!("{NOTES_DIR}/{prefix}/{name}");
        let Ok(text) = std::fs::read_to_string(frame_dir.join(&rel)) else {
            continue;
        };
        let bucket = parse_bucket(&text);
        if !bucket.preamble.is_empty() {
            continue;
        }
        for s in &bucket.sections {
            if !is_empty_note(&s.body) {
                copies.entry(s.id.clone()).or_default().push(s.body.clone());
            }
        }
        buckets.insert(
            rel,
            (
                bucket.eol,
                bucket
                    .sections
                    .iter()
                    .map(|s| (s.id.clone(), s.body.clone()))
                    .collect(),
            ),
        );
    }

    // Settle each ID.
    let mut settled: BTreeMap<String, String> = BTreeMap::new();
    let mut dropped: Vec<(String, String, String)> = Vec::new();
    for (id, texts) in &copies {
        let mut value: Option<String> = None;
        let mut ok = true;
        for t in texts {
            let next = match &value {
                None => Some(t.clone()),
                Some(v) => merge_duplicate(v, t),
            };
            match next {
                Some(m) => value = Some(m),
                None => {
                    ok = false;
                    break;
                }
            }
        }
        if !ok {
            report.diverged.push(id.clone());
            continue;
        }
        let value = value.unwrap_or_default();
        for t in texts {
            if *t != value {
                dropped.push((
                    id.clone(),
                    t.clone(),
                    format!("shorter copy of {id}'s note"),
                ));
            }
        }
        settled.insert(id.clone(), value);
    }
    // An orphan that repeats a live note is the leftover of an interrupted
    // re-key.
    let orphans: Vec<String> = settled
        .keys()
        .filter(|id| !ids.contains(*id))
        .cloned()
        .collect();
    for id in orphans {
        let text = settled[&id].clone();
        if let Some(other) = settled
            .iter()
            .find(|(o, v)| ids.contains(*o) && **v == text)
            .map(|(o, _)| o.clone())
        {
            settled.remove(&id);
            dropped.push((
                id.clone(),
                text,
                format!("note for {id}, which no task holds, repeats {other}'s"),
            ));
        }
    }

    // The buckets as they should be: settled notes where the rule puts them,
    // anything unsettled left in the bucket it was found in.
    let eol = project_eol(&files);
    let mut wanted: BTreeMap<String, (LineEnding, Vec<(String, String)>)> = BTreeMap::new();
    for (rel, (e, sections)) in &buckets {
        let keep: Vec<(String, String)> = sections
            .iter()
            .filter(|(id, _)| report.diverged.contains(id))
            .cloned()
            .collect();
        wanted.insert(rel.clone(), (*e, keep));
    }
    for (id, value) in &settled {
        let Some(key) = BucketKey::for_id(&crate::model::task_id::TaskId::parse(id), width) else {
            continue;
        };
        wanted
            .entry(key.rel_path())
            .or_insert_with(|| (eol, Vec::new()))
            .1
            .push((id.clone(), value.clone()));
    }

    for (id, text, why) in &dropped {
        crate::io::recovery::log_recovery(
            frame_dir,
            crate::io::recovery::RecoveryEntry {
                timestamp: chrono::Utc::now(),
                category: crate::io::recovery::RecoveryCategory::Delete,
                description: format!("fr check --fix: {why}"),
                fields: vec![("Task".to_string(), id.clone())],
                body: text.clone(),
            },
        );
    }

    let write = |path: &Path, text: &str| -> Result<(), String> {
        if let Some(dir) = path.parent() {
            crate::io::dryrun::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        crate::io::recovery::atomic_write(path, text.as_bytes())
            .map_err(|e| format!("could not write {}: {e}", path.display()))
    };

    // 1. Buckets that gain or keep content.
    let mut emptied = Vec::new();
    for (rel, (e, sections)) in &wanted {
        let path = frame_dir.join(rel);
        match serialize_bucket(sections, *e) {
            Some(text) => {
                if std::fs::read_to_string(&path).ok().as_deref() != Some(text.as_str()) {
                    write(&path, &text)?;
                    report.buckets_written.push(rel.clone());
                }
            }
            None => emptied.push(rel.clone()),
        }
    }

    // 2. Inline notes that are now in a bucket.
    for (rel, parsed, original) in files.iter_mut() {
        parsed.for_each_task_mut(&mut |task| {
            let Some(id) = &task.id else { return };
            if !settled.contains_key(id.as_str()) {
                return;
            }
            let before = task.metadata.len();
            task.metadata.retain(|m| !matches!(m, Metadata::Note(_)));
            if task.metadata.len() != before {
                task.dirty = true;
            }
        });
        let text = parsed.serialize();
        if text != *original {
            write(&frame_dir.join(rel.as_str()), &text)?;
            report.files_written.push(rel.clone());
        }
    }

    // 3. Buckets left with nothing.
    for rel in emptied {
        let path = frame_dir.join(&rel);
        if path.exists() {
            crate::io::fault::maybe_fail(&path).map_err(|e| e.to_string())?;
            crate::io::dryrun::remove_file(&path).map_err(|e| e.to_string())?;
            report.buckets_removed.push(rel);
        }
    }
    if !crate::io::dryrun::is_active() {
        remove_empty_dirs(&frame_dir.join(NOTES_DIR));
    }
    Ok(report)
}
