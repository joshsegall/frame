//! Three-way merge of a track or the inbox against a concurrent write.
//!
//! # Why this exists
//!
//! A TUI save can fail — most often because another `fr` process holds
//! `frame/.lock` past the five-second timeout. The edit stays in memory and
//! reaches no file. That process then *writes* the track, the watcher fires, and
//! the reload finds two versions with no common file between them: ours, which
//! exists only in memory, and theirs, which exists only on disk.
//!
//! `ed273b2` stopped that reload from silently replacing ours, which was
//! destroying work outright. But keeping ours means discarding theirs, and with
//! several sessions writing to one project — the agent workflow in
//! `doc/agent-setup.md` — an agent's write is exactly as real as a human's, and
//! the agent has no way to notice it vanished. Picking a winner is a floor, not
//! an answer.
//!
//! # Why frame's data merges well
//!
//! Tasks carry stable IDs, so the two sides can be matched by identity rather
//! than by position or by diffing text. And `source_text` already holds a task's
//! *own* lines excluding its subtasks (the "selective rewrite" design), so a
//! task is a natural comparison unit and subtasks recurse independently.
//!
//! That makes the common concurrent case merge cleanly rather than conflict. An
//! agent's realistic workload is adding tasks and changing state on tasks the
//! TUI is not touching: additions land on fresh IDs and both sides survive, and
//! a state change to a task we did not edit is taken. A conflict is left only
//! where both sides edited the *same* task differently — which is where no
//! automatic answer is right.
//!
//! # What it does not attempt
//!
//! Ordering. A task's position within its section follows whichever side it came
//! from, and a task only they added is appended to its section. Ordering is the
//! least valuable thing to be precise about here and by far the most expensive:
//! there is no stable anchor to merge positions against once both sides have
//! inserted.
//!
//! Reparenting a subtask. A subtask's ID extends its parent's, so it cannot
//! change parents without being renumbered into a different ID — at which point
//! it is an addition and a deletion, which is handled.
//!
//! # On conflict
//!
//! Ours is kept and theirs is returned in [`Reconciled::conflicts`] for the
//! caller to write to the recovery log. Nothing is dropped on either side; the
//! merge only ever narrows how often that fallback is needed.
//!
//! # The inbox works differently, deliberately
//!
//! Inbox items have no IDs, so identity-matching has nothing to stand on.
//! [`reconcile_inbox`] merges by content as a multiset instead, which fits what
//! the inbox is for — captures and removals — and which resolves a double edit
//! by keeping both versions rather than setting one aside. See its own docs for
//! why that is the right answer there and the wrong one for tracks.

use std::collections::HashMap;

use indexmap::IndexMap;

use crate::model::config::{ProjectConfig, TrackConfig};
use crate::model::inbox::{Inbox, InboxItem};
use crate::model::task::{Metadata, Task};
use crate::model::track::{SectionKind, Track, TrackNode};

/// The conflict key for the text *around* a file's tasks — see
/// [`ConflictReason::SurroundingTextDiverged`].
///
/// Deliberately carries no `#`/`~` sigil. Those mark a task key, and both the
/// driver's report and [`crate::ops::merge_files`] decide what to say, and
/// whether a `conflict:` marker can be written at all, by looking for one. A
/// conflict that names no task must not be able to pass for one that does.
pub const SURROUNDING_TEXT_KEY: &str = "the text around the tasks";

/// The conflict key for [`ConflictReason::UnaccountedLoss`]. Sigil-less for the
/// same reason as [`SURROUNDING_TEXT_KEY`], and named for what it is: the merge
/// cannot say which task, or which part of the file, the missing lines belonged
/// to — if it could, it would not have lost them.
pub const UNACCOUNTED_KEY: &str = "text that went missing";

/// A task the merge could not decide, kept as ours with theirs preserved.
#[derive(Debug, Clone)]
pub struct Conflict {
    /// The task's ID, or its title when it has none — or one of the two keys
    /// above, for a conflict that is not about a task.
    pub key: String,
    pub reason: ConflictReason,
    /// Their version, as markdown lines, for the recovery log.
    pub theirs: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictReason {
    /// Both sides changed the same task, differently.
    BothEdited,
    /// We changed it; they removed it.
    EditedAndDeleted,
    /// We removed it; they changed it. Theirs is taken — a change is more
    /// specific evidence of intent than an absence, and a delete is trivially
    /// repeatable while an edit is not.
    DeletedAndEdited,
    /// Two tasks share a title and neither has an ID, so identity is ambiguous.
    AmbiguousTitle,
    /// Both sides changed the text *around* the tasks differently — the `# Title`
    /// line, the `> description`, a `##` heading frame does not model, or prose
    /// between sections. Kept ours.
    ///
    /// The one conflict that names no task, and therefore the one that leaves no
    /// `conflict:` marker behind: there is nothing in the file to hang it on.
    /// The non-zero exit carries the decision instead, the same way it does for
    /// an archive. Keyed [`SURROUNDING_TEXT_KEY`].
    SurroundingTextDiverged,
    /// Lines that exist only on their side, and only since the ancestor, did not
    /// reach the merged file — and no conflict explains it.
    ///
    /// **This one is a defect report, not a merge outcome.** Every other reason
    /// here names a decision the merge made on purpose; this one says the merge
    /// dropped something without deciding to. It is unreachable when the merge
    /// is correct, which is exactly why it is checked — the two silent losses
    /// this driver has shipped were both invisible for the same reason, that
    /// nothing ever asked whether the result still held what it was given.
    /// Keyed [`UNACCOUNTED_KEY`].
    UnaccountedLoss,
}

impl ConflictReason {
    /// A phrase for a human reading a conflict report, stating what happened and
    /// which side the merge kept — the two things someone has to know before
    /// they can resolve it.
    /// A stable identifier for the reason, for the `conflict:` metadata a merge
    /// leaves in the file. Kept separate from [`Self::describe`] so the wording
    /// of a message can change without rewriting what is committed to files.
    pub fn slug(self) -> &'static str {
        match self {
            ConflictReason::BothEdited => "both-edited",
            ConflictReason::EditedAndDeleted => "edited-and-deleted",
            ConflictReason::DeletedAndEdited => "deleted-and-edited",
            ConflictReason::AmbiguousTitle => "ambiguous-title",
            ConflictReason::SurroundingTextDiverged => "surrounding-text",
            ConflictReason::UnaccountedLoss => "unaccounted-loss",
        }
    }

    pub fn describe(self) -> &'static str {
        match self {
            ConflictReason::BothEdited => "both sides edited it differently; kept ours",
            ConflictReason::EditedAndDeleted => "we edited it, they removed it; kept ours",
            ConflictReason::DeletedAndEdited => "we removed it, they edited it; took theirs",
            ConflictReason::AmbiguousTitle => {
                "two untitled-ID tasks share a title, so identity is ambiguous; kept ours"
            }
            ConflictReason::SurroundingTextDiverged => {
                "both sides changed it differently; kept ours"
            }
            ConflictReason::UnaccountedLoss => {
                "lines only they added did not reach the merged file; this is a bug in fr merge"
            }
        }
    }
}

/// What a merge accumulates besides tasks: what it could not decide, and what it
/// decided *about* in a way a line-level reading cannot see.
///
/// Threaded through the recursion the way `conflicts` alone used to be, because
/// the two facts are produced at the same points and separating them is how one
/// of them comes to be forgotten at a call site.
#[derive(Debug, Default)]
pub struct Trace {
    pub conflicts: Vec<Conflict>,
    /// Lines of the *other* side that a field-level merge deliberately replaced.
    ///
    /// [`crate::ops::merge_files`]'s audit reads a merge at the level of lines
    /// and asks whether an addition of theirs vanished **without a decision
    /// behind it**. A field-merged task breaks that reading through no fault of
    /// either: its task line is synthesized from both sides, so theirs' version
    /// of that line is legitimately absent from the result, and the audit would
    /// report a correct merge as a defect. These are exactly the lines a
    /// decision was made about.
    ///
    /// It is not an escape hatch, and the thing that stops it becoming one is in
    /// [`merge_fields`]: it destructures a `Task` exhaustively, so it decides
    /// about every field or fails the build. A field merge that reached this
    /// list decided about all of them or it would have conflicted instead.
    pub superseded: Vec<String>,
}

/// The result of merging one track.
#[derive(Debug)]
pub struct Reconciled {
    pub track: Track,
    pub conflicts: Vec<Conflict>,
    /// See [`Trace::superseded`].
    pub superseded: Vec<String>,
    /// Tasks whose version came from the other writer.
    pub took_theirs: usize,
    /// Tasks removed because both sides agree they are gone.
    pub deleted: usize,
    /// Whether the text around the tasks came from the other writer. Counted
    /// separately from [`Self::took_theirs`] because it is not a task, and the
    /// messages that report it say so — a merge announcing "1 task" for a track
    /// somebody retitled would be wrong in the one direction that matters.
    pub took_their_shell: bool,
}

impl Reconciled {
    /// Whether the merge took anything from them, which is what makes the result
    /// differ from what we already had.
    pub fn changed_anything(&self) -> bool {
        self.took_theirs > 0 || self.deleted > 0 || self.took_their_shell
    }
}

/// Every line of a track that is *not* part of a task, in file order: the
/// `# Title` line, the `> description`, every literal block — which is where a
/// `##` heading frame does not model, and any prose at all, ends up — and each
/// section's header and trailing lines.
///
/// # Why this has to exist
///
/// `parse_track` puts every line of the file in exactly one of two places: a
/// task, or one of the nodes this walks. So tasks plus shell is the *whole
/// file*, and a merge that handles both handles everything. A merge that
/// handles only tasks silently keeps one side of everything else — which is
/// what [`rebuild`] did, by starting from `ours.clone()` and refilling nothing
/// but `Section.tasks`.
///
/// That is not a hypothetical gap. It is the same shape as the archive bug
/// (`doc/architecture.md` § Merging Under Version Control): the driver returned
/// our file verbatim, exited 0, and said nothing. There the trigger was a file
/// whose tasks the merge could not see; here it was a heading it could not name.
/// Both come back to the same missing question — *did the result still hold
/// what we were given?*
fn track_shell(track: &Track) -> Vec<String> {
    let mut lines = Vec::new();
    for node in &track.nodes {
        match node {
            TrackNode::Literal(literal) => lines.extend(literal.iter().cloned()),
            TrackNode::Section {
                header_lines,
                trailing_lines,
                ..
            } => {
                lines.extend(header_lines.iter().cloned());
                lines.extend(trailing_lines.iter().cloned());
            }
        }
    }
    lines
}

/// A shell reduced to what a *change* to it would have to mean.
///
/// Blank lines come out, and trailing whitespace with them. Neither is content,
/// and — the part that matters — **tasks move blank lines around**. Adding the
/// first task under a bare `## Done` pulls the blank line after the header into
/// that section's `header_lines`, so comparing shells verbatim would read every
/// such addition as somebody rewriting the text around the tasks, and conflict
/// two writers who were only adding tasks.
pub(crate) fn shell_signature(shell: &[String]) -> Vec<String> {
    shell
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.trim_end().to_string())
        .collect()
}

/// Which side's non-task text the merged file keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShellChoice {
    Ours,
    Theirs,
    /// Both sides changed it, differently. Ours is kept and theirs is set aside,
    /// the same way a doubly-edited task is.
    Diverged,
}

/// The three-way rule for a region the merge cannot take apart: whoever changed
/// it wins, and if both did they have to agree.
///
/// The same rule [`reconcile_inbox`] applies to the inbox header, and the one a
/// comment there has claimed the track applied since before the track did.
pub(crate) fn decide_shell(base: &[String], ours: &[String], theirs: &[String]) -> ShellChoice {
    if ours == theirs {
        ShellChoice::Ours
    } else if ours == base {
        ShellChoice::Theirs
    } else if theirs == base {
        ShellChoice::Ours
    } else {
        ShellChoice::Diverged
    }
}

/// Merge `ours` and `theirs` over their common ancestor `base`.
///
/// `base` is the last content known to be on disk — what we loaded, or what we
/// last successfully wrote.
pub fn reconcile_track(base: &Track, ours: &Track, theirs: &Track) -> Reconciled {
    let bi = index(base);
    let oi = index(ours);
    let ti = index(theirs);

    let ambiguous = ambiguous_keys(&[base, ours, theirs]);

    // Every key any side knows about. Ours first, in our order, so a task we
    // already had keeps its position; then theirs, so their additions follow.
    let mut keys: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for k in oi
        .order
        .iter()
        .chain(ti.order.iter())
        .chain(bi.order.iter())
    {
        if seen.insert(k.clone()) {
            keys.push(k.clone());
        }
    }

    let mut trace = Trace::default();
    let mut took_theirs = 0usize;
    let mut deleted = 0usize;
    // Resolved tasks, grouped by the section they belong in.
    let mut resolved: Vec<(SectionKind, Task)> = Vec::new();

    for key in &keys {
        let b = bi.entries.get(key);
        let o = oi.entries.get(key);
        let t = ti.entries.get(key);

        // An ambiguous title cannot be matched across sides with any
        // confidence, so the merge declines rather than guesses.
        if ambiguous.contains(key) {
            match (o, t) {
                (Some(o), t) => {
                    resolved.push((o.section, o.task.clone()));
                    if let Some(t) = t {
                        trace.conflicts.push(Conflict {
                            key: key.clone(),
                            reason: ConflictReason::AmbiguousTitle,
                            theirs: own_lines(&t.task),
                        });
                    }
                }
                // Nothing of ours to keep, so there is no pairing to get wrong
                // and theirs is taken whole. It used to fall out here — dropped
                // from the result, with no conflict to say so and nothing in the
                // recovery log, because the arm only ran `if let Some(o) = o`.
                (None, Some(t)) => {
                    took_theirs += 1;
                    resolved.push((t.section, t.task.clone()));
                }
                (None, None) => {}
            }
            continue;
        }

        let outcome = decide(b, o, t);

        match outcome {
            Outcome::Delete => {
                deleted += 1;
            }
            Outcome::Ours => {
                let o = o.expect("Outcome::Ours requires our side");
                resolved.push((
                    section_for(b, Some(o), t),
                    merged_task(&o.task, b.map(|e| &e.task), t.map(|e| &e.task), &mut trace),
                ));
            }
            Outcome::Theirs => {
                let t = t.expect("Outcome::Theirs requires their side");
                took_theirs += 1;
                resolved.push((
                    section_for(b, o, Some(t)),
                    merged_task(&t.task, b.map(|e| &e.task), o.map(|e| &e.task), &mut trace),
                ));
            }
            Outcome::Merged(task) => {
                let o = o.expect("Outcome::Merged requires our side");
                let t = t.expect("Outcome::Merged requires their side");
                // Counted as taken from them, because it was: something of
                // theirs is in this task that was not in ours. The message this
                // drives says a task came across, which is the fact a reader
                // needs — that it arrived a field at a time rather than whole is
                // not a distinction worth a second counter.
                took_theirs += 1;
                trace.superseded.extend(own_lines(&t.task));
                resolved.push((
                    section_for(b, Some(o), Some(t)),
                    merged_task(&task, b.map(|e| &e.task), Some(&t.task), &mut trace),
                ));
            }
            Outcome::Conflict(reason) => {
                // Keep ours where we have it; otherwise the conflict is
                // deleted-by-us versus edited-by-them, and theirs is taken.
                match (o, t) {
                    (Some(o), Some(t)) => {
                        trace.conflicts.push(Conflict {
                            key: key.clone(),
                            reason,
                            theirs: own_lines(&t.task),
                        });
                        resolved.push((
                            section_for(b, Some(o), Some(t)),
                            merged_task(&o.task, b.map(|e| &e.task), Some(&t.task), &mut trace),
                        ));
                    }
                    (Some(o), None) => {
                        trace.conflicts.push(Conflict {
                            key: key.clone(),
                            reason,
                            theirs: Vec::new(),
                        });
                        resolved.push((o.section, o.task.clone()));
                    }
                    (None, Some(t)) => {
                        took_theirs += 1;
                        resolved.push((t.section, t.task.clone()));
                    }
                    (None, None) => {}
                }
            }
        }
    }

    // The text around the tasks is merged as one region, by the same rule the
    // tasks get: whoever changed it wins, and if both did they have to agree.
    // Whichever side wins supplies the *structure* the tasks are rebuilt into,
    // which is how their version reaches the file without a second serializer.
    let base_shell = shell_signature(&track_shell(base));
    let our_shell = shell_signature(&track_shell(ours));
    let their_shell = shell_signature(&track_shell(theirs));
    let choice = decide_shell(&base_shell, &our_shell, &their_shell);
    if choice == ShellChoice::Diverged {
        trace.conflicts.push(Conflict {
            key: SURROUNDING_TEXT_KEY.to_string(),
            reason: ConflictReason::SurroundingTextDiverged,
            theirs: track_shell(theirs),
        });
    }
    let structure = if choice == ShellChoice::Theirs {
        theirs
    } else {
        ours
    };

    let mut track = rebuild(structure, theirs, resolved);
    // The line ending is ours whichever way the text went: it is a property of
    // the file we are writing, not of the content that went into it, and a CRLF
    // track has to come out of a merge CRLF.
    track.eol = ours.eol;

    Reconciled {
        track,
        conflicts: trace.conflicts,
        superseded: trace.superseded,
        took_theirs,
        deleted,
        took_their_shell: choice == ShellChoice::Theirs,
    }
}

// ---------------------------------------------------------------------------
// Inbox
// ---------------------------------------------------------------------------

/// The result of merging the inbox.
#[derive(Debug)]
pub struct ReconciledInbox {
    pub inbox: Inbox,
    /// Items that came from the other writer.
    pub took_theirs: usize,
    /// Items removed because both sides agree they are gone.
    pub deleted: usize,
}

impl ReconciledInbox {
    pub fn changed_anything(&self) -> bool {
        self.took_theirs > 0 || self.deleted > 0
    }
}

/// Merge the inbox by content, as a multiset.
///
/// # Why this is not the track algorithm
///
/// Inbox items have **no IDs**. There is nothing stable to match on, so the
/// track merge's central move — pair the two sides up by identity, then ask who
/// changed what — has no foundation here.
///
/// What the inbox actually gets is captures and removals: `fr capture` appends,
/// triage takes an item away. Both are exactly expressible as multiset
/// arithmetic on content, and the standard three-way count
/// (`ours + theirs - base`, floored at zero) handles them without needing
/// identity at all.
///
/// An *edit* then reads as a removal plus a capture, and that turns out to be
/// the right reading rather than a compromise. If we edited an item and they did
/// not, the old text is gone from our side and the new text is new: the old
/// falls out, the new stays. Same in reverse. And if **both** sides edited the
/// same item differently, both versions survive as two items — which for a
/// quick-capture list is the better answer. A duplicate here costs one triage
/// keystroke; a dropped capture is a thought the user cannot get back.
///
/// That is why this reports no conflicts and writes nothing to the recovery log:
/// there is no case where it sets a side's content aside. Tracks cannot work
/// this way — duplicating a task means duplicating an ID, which is damage
/// `fr check` reports as an error.
pub fn reconcile_inbox(base: &Inbox, ours: &Inbox, theirs: &Inbox) -> ReconciledInbox {
    let base_counts = counts(&base.items);
    let our_counts = counts(&ours.items);
    let their_counts = counts(&theirs.items);

    // How many of each item the merged inbox should hold.
    let mut wanted: HashMap<String, usize> = HashMap::new();
    for key in our_counts
        .keys()
        .chain(their_counts.keys())
        .chain(base_counts.keys())
    {
        if wanted.contains_key(key) {
            continue;
        }
        let b = *base_counts.get(key).unwrap_or(&0) as isize;
        let o = *our_counts.get(key).unwrap_or(&0) as isize;
        let t = *their_counts.get(key).unwrap_or(&0) as isize;
        wanted.insert(key.clone(), (o + t - b).max(0) as usize);
    }

    // Ours first, in our order, so what the user is looking at does not jump
    // around; then whatever they added that we have not accounted for.
    let mut remaining = wanted.clone();
    let mut items: Vec<InboxItem> = Vec::new();
    let mut deleted = 0usize;

    // A run of stranded lines whose anchor the merge is dropping, waiting to be
    // re-anchored. Same rule as `Inbox::take_item`: content frame carries but
    // does not model never travels with the item that happened to sit above it,
    // and never disappears because that item did.
    let mut orphaned: Vec<String> = Vec::new();

    for item in &ours.items {
        let key = item_key(item);
        match remaining.get_mut(&key) {
            Some(n) if *n > 0 => {
                *n -= 1;
                let mut kept = item.clone();
                if !orphaned.is_empty() {
                    // The run sat *above* this item, so it goes on the one
                    // before it — which is where `orphaned` came from — unless
                    // there is no such item, handled after the loop.
                    let mut prefix = std::mem::take(&mut orphaned);
                    prefix.extend(kept.trailing_lines);
                    kept.trailing_lines = prefix;
                }
                items.push(kept);
            }
            _ => {
                deleted += 1;
                orphaned.extend(item.trailing_lines.iter().cloned());
            }
        }
    }

    // Re-anchor onto the last surviving item, or fall through to the header
    // below when the merge kept nothing of ours.
    if !orphaned.is_empty()
        && let Some(last) = items.last_mut()
    {
        last.trailing_lines.extend(std::mem::take(&mut orphaned));
    }

    let mut took_theirs = 0usize;
    for item in &theirs.items {
        let key = item_key(item);
        if let Some(n) = remaining.get_mut(&key)
            && *n > 0
        {
            *n -= 1;
            items.push(item.clone());
            took_theirs += 1;
        }
    }

    // Header follows the same rule as a track's shell: take theirs only when we
    // did not touch it ourselves.
    let mut header_lines = if ours.header_lines == base.header_lines {
        theirs.header_lines.clone()
    } else {
        ours.header_lines.clone()
    };
    // ...and then, because this is the inbox, a line the *losing* side added and
    // the ancestor never had is carried rather than dropped. A track conflicts
    // here and hands the loser to the recovery log; the inbox has no such move —
    // it reports no conflicts by construction — so the choice above, alone, was
    // the one place in this merge where a side's content could go nowhere at
    // all. Multiset arithmetic is what the items get and it is what this gets.
    for line in &theirs.header_lines {
        if !line.trim().is_empty()
            && !base.header_lines.contains(line)
            && !header_lines.contains(line)
        {
            header_lines.push(line.clone());
        }
    }
    // Nothing of ours survived to carry it, so it lands where it now sits:
    // straight after the header.
    header_lines.extend(orphaned);

    ReconciledInbox {
        inbox: Inbox {
            header_lines,
            items,
            // Ours: the merge keeps our file's shape and merges their content
            // into it.
            eol: ours.eol,
        },
        took_theirs,
        deleted,
    }
}

// ---------------------------------------------------------------------------
// The config

/// A config entry the merge could not honour on both sides.
#[derive(Debug, Clone)]
pub struct ConfigConflict {
    /// What it is about, phrased for a human: `track "api"`, `prefix "api"`.
    pub key: String,
    pub reason: ConfigConflictReason,
    /// The version that did not survive into the file, for the recovery log.
    pub set_aside: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigConflictReason {
    /// Both sides changed the same entry, differently.
    BothEdited,
    /// Both sides added the same key with different content.
    BothAdded,
    /// We removed it; they changed it. Our removal stands — the TUI unlinks or
    /// archives the file under the lock as part of the same operation, so a row
    /// kept alive here would point at nothing.
    RemovedAndEdited,
    /// We changed it; they removed it. **Theirs stands and ours is the version
    /// set aside** — the opposite of [`ConflictReason::EditedAndDeleted`] for a
    /// track, because re-adding the row would resurrect a reference to a file
    /// they have already moved or deleted.
    EditedAndRemoved,
    /// Both sides changed a track's `state`, and **theirs is the change that
    /// moved the file**. Theirs stands and ours is set aside, for the same
    /// reason as [`Self::EditedAndRemoved`] and [`Self::RemovedAndEdited`]: a
    /// row is a pointer, and the pointer has to agree with where the content
    /// went.
    ///
    /// See [`state_moves_the_file`] for which changes those are.
    EditedAndMoved,
}

impl ConfigConflictReason {
    pub fn slug(self) -> &'static str {
        match self {
            ConfigConflictReason::BothEdited => "both-edited",
            ConfigConflictReason::BothAdded => "both-added",
            ConfigConflictReason::RemovedAndEdited => "removed-and-edited",
            ConfigConflictReason::EditedAndRemoved => "edited-and-removed",
            ConfigConflictReason::EditedAndMoved => "edited-and-moved",
        }
    }

    pub fn describe(self) -> &'static str {
        match self {
            ConfigConflictReason::BothEdited => "both sides changed it differently; kept ours",
            ConfigConflictReason::BothAdded => "both sides added it; kept ours",
            ConfigConflictReason::RemovedAndEdited => "we removed it, they changed it; kept ours",
            ConfigConflictReason::EditedAndRemoved => {
                "we changed it, they removed it; kept the version on disk"
            }
            ConfigConflictReason::EditedAndMoved => {
                "both sides changed it, and theirs moved the file; kept the version on disk"
            }
        }
    }

    /// Whether *our* change is the one that did not survive.
    ///
    /// The status line has to say so in a different voice: a merge that took
    /// their work as well as ours is news, but a keystroke that did not do what
    /// it looked like it did is not something to report in the same breath.
    pub fn ours_lost(self) -> bool {
        matches!(
            self,
            ConfigConflictReason::EditedAndRemoved | ConfigConflictReason::EditedAndMoved
        )
    }
}

/// Whether a change of a track's `state` moves its file on disk.
///
/// `archived` is the one state that says the content is in `archive/_tracks/`
/// rather than under `tracks/` — an archived row still *names* `tracks/<id>.md`
/// while the file is elsewhere, so the state is what decides where to look. So
/// crossing into or out of `archived` is a rename on disk, performed under the
/// lock as part of the same operation that set the state; `active` ↔ `shelved`
/// moves nothing.
///
/// That asymmetry is why `state` cannot be merged as though it were a label.
/// Keeping our `shelved` over their `archived` leaves the row naming a file
/// that is not there, and `load_project` skips a configured track whose file is
/// absent — so the track and every task in it leave the project, which is
/// strictly worse than either writer intended. P8 reaches this in eight events.
fn state_moves_the_file(from: &str, to: &str) -> bool {
    (from == "archived") != (to == "archived")
}

/// The result of merging the config.
#[derive(Debug, Default)]
pub struct ReconciledConfig {
    pub conflicts: Vec<ConfigConflict>,
    /// Entries whose version came from the other writer.
    pub took_theirs: usize,
}

impl ReconciledConfig {
    /// The conflicts where our own edit is what was dropped.
    pub fn rejected(&self) -> impl Iterator<Item = &ConfigConflict> {
        self.conflicts.iter().filter(|c| c.reason.ours_lost())
    }
}

/// Merge our config changes into the document that is on disk.
///
/// # Why this one edits a document rather than returning a value
///
/// The other two merges build a merged `Track` or `Inbox` and hand it back. This
/// one applies our `base → ours` delta onto **their** `toml_edit` document, in
/// place, and the caller writes that document.
///
/// The reason is that `project.toml` is a file a person writes and reads. The
/// shipped template is 107 lines of which 56 are comments explaining what the
/// settings do, and `ProjectConfig` models none of that — nor any key a future
/// frame adds, nor any key a user invents. Serializing a merged struct would
/// produce a correct config and destroy the file. Editing the document keeps
/// every comment, every unmodelled key, and every formatting choice, and the
/// merged struct comes back out by re-parsing what was written.
///
/// # What it covers, and why that is all
///
/// The TUI can change exactly four regions: `tracks`, `ids.prefixes`,
/// `agent.cc_focus`, and `ui.tag_colors`. No delta is computed for anything
/// else, so `project.name`, `clean`, `recovery` and the rest of `ui` are
/// whatever is on disk. That is not the merge cutting corners — it is the merge
/// being honest about who writes what.
///
/// # The base
///
/// `base` is the config as it was on disk when we last agreed with it: what the
/// session loaded, or what it last wrote. The delta from there to `ours` is
/// exactly the operation the user just performed, which is what makes this
/// possible without rewriting every call site to edit a document directly.
pub fn reconcile_config(
    base: &ProjectConfig,
    ours: &ProjectConfig,
    theirs: &ProjectConfig,
    doc: &mut toml_edit::DocumentMut,
) -> ReconciledConfig {
    let mut out = ReconciledConfig::default();

    reconcile_track_entries(base, ours, theirs, doc, &mut out);

    reconcile_string_map(
        "prefix",
        &["ids", "prefixes"],
        &base.ids.prefixes,
        &ours.ids.prefixes,
        &theirs.ids.prefixes,
        doc,
        crate::io::config_io::set_prefix,
        crate::io::config_io::remove_prefix,
        &mut out,
    );

    reconcile_string_map(
        "tag colour",
        &["ui", "tag_colors"],
        &base.ui.tag_colors,
        &ours.ui.tag_colors,
        &theirs.ui.tag_colors,
        doc,
        crate::io::config_io::set_tag_color,
        crate::io::config_io::clear_tag_color,
        &mut out,
    );

    reconcile_cc_focus(base, ours, theirs, doc, &mut out);

    out
}

/// `[[tracks]]`, matched on id.
fn reconcile_track_entries(
    base: &ProjectConfig,
    ours: &ProjectConfig,
    theirs: &ProjectConfig,
    doc: &mut toml_edit::DocumentMut,
    out: &mut ReconciledConfig,
) {
    let by_id = |c: &ProjectConfig| -> HashMap<String, TrackConfig> {
        c.tracks.iter().map(|t| (t.id.clone(), t.clone())).collect()
    };
    let (bi, oi, ti) = (by_id(base), by_id(ours), by_id(theirs));

    for id in union_keys(
        ours.tracks.iter().map(|t| &t.id),
        base.tracks.iter().map(|t| &t.id),
        theirs.tracks.iter().map(|t| &t.id),
    ) {
        let (b, o, t) = (bi.get(&id), oi.get(&id), ti.get(&id));
        match (b, o) {
            // We added it.
            (None, Some(o)) => match t {
                None => {
                    let index = ours.tracks.iter().position(|t| t.id == id).unwrap_or(0);
                    crate::io::config_io::insert_track_in_config(doc, o, index);
                }
                Some(t) if t == o => {}
                Some(t) => {
                    out.conflicts.push(ConfigConflict {
                        key: format!("track {id:?}"),
                        reason: ConfigConflictReason::BothAdded,
                        set_aside: fragment(t),
                    });
                    apply_track_fields(doc, &id, o);
                }
            },
            // We removed it.
            (Some(b), None) => match t {
                None => {}
                Some(t) => {
                    if t != b {
                        out.conflicts.push(ConfigConflict {
                            key: format!("track {id:?}"),
                            reason: ConfigConflictReason::RemovedAndEdited,
                            set_aside: fragment(t),
                        });
                    }
                    crate::io::config_io::remove_track_from_config(doc, &id);
                }
            },
            // It was there before and it is there now.
            (Some(b), Some(o)) => {
                if o == b {
                    // We did not touch it, so whatever they did stands.
                    match t {
                        None => out.took_theirs += 1,
                        Some(t) if t != b => out.took_theirs += 1,
                        Some(_) => {}
                    }
                    continue;
                }
                let Some(t) = t else {
                    out.conflicts.push(ConfigConflict {
                        key: format!("track {id:?}"),
                        reason: ConfigConflictReason::EditedAndRemoved,
                        set_aside: fragment(o),
                    });
                    continue;
                };
                for (field, bv, ov, tv) in [
                    ("name", &b.name, &o.name, &t.name),
                    ("state", &b.state, &o.state, &t.state),
                    ("file", &b.file, &o.file, &t.file),
                ] {
                    if ov == bv {
                        if tv != bv {
                            out.took_theirs += 1;
                        }
                        continue;
                    }
                    if tv == ov {
                        continue;
                    }
                    if tv != bv {
                        // Both changed it. Keeping ours is the rule for a name
                        // or a file, and the wrong rule for a `state` change
                        // that moved the content: their rename has already
                        // happened, under the lock, and our value would leave
                        // the row pointing at nothing. Ours yields only when
                        // theirs moved the file and ours did not — if we are
                        // the ones who moved it, or if both did, ours still
                        // stands and there is nothing better to do.
                        if field == "state"
                            && state_moves_the_file(bv, tv)
                            && !state_moves_the_file(bv, ov)
                        {
                            out.conflicts.push(ConfigConflict {
                                key: format!("track {id:?} {field}"),
                                reason: ConfigConflictReason::EditedAndMoved,
                                set_aside: format!("{field} = {ov:?}"),
                            });
                            out.took_theirs += 1;
                            continue;
                        }
                        out.conflicts.push(ConfigConflict {
                            key: format!("track {id:?} {field}"),
                            reason: ConfigConflictReason::BothEdited,
                            set_aside: format!("{field} = {tv:?}"),
                        });
                    }
                    crate::io::config_io::set_track_field(doc, &id, field, ov);
                }
            }
            // Only they have it.
            (None, None) => out.took_theirs += 1,
        }
    }

    if we_reordered(base, ours) {
        let mut order: Vec<String> = ours.tracks.iter().map(|t| t.id.clone()).collect();
        for t in &theirs.tracks {
            if !oi.contains_key(&t.id) && !bi.contains_key(&t.id) {
                order.push(t.id.clone());
            }
        }
        crate::io::config_io::set_track_order(doc, &order);
    }
}

/// Whether our side moved a track, as opposed to merely adding one at the end.
///
/// Asked separately from the per-entry merge because a reorder has to be
/// applied to the whole array at once, and because *not* asking would mean a
/// shelve in the TUI silently undoing another process's `fr track mv`: rewriting
/// the order unconditionally would push our stale sequence over theirs.
fn we_reordered(base: &ProjectConfig, ours: &ProjectConfig) -> bool {
    let base_ids: Vec<&String> = base.tracks.iter().map(|t| &t.id).collect();
    let common_in_base: Vec<&String> = base_ids
        .iter()
        .copied()
        .filter(|id| ours.tracks.iter().any(|t| &t.id == *id))
        .collect();
    let common_in_ours: Vec<&String> = ours
        .tracks
        .iter()
        .map(|t| &t.id)
        .filter(|id| base_ids.contains(id))
        .collect();
    if common_in_base != common_in_ours {
        return true;
    }
    // An addition anywhere but the end is a placement, and placement is
    // ordering — `p`/`-` in the TUI put a new track among the active ones.
    ours.tracks
        .iter()
        .enumerate()
        .filter(|(_, t)| !base_ids.contains(&&t.id))
        .any(|(i, _)| i + 1 < ours.tracks.len())
}

/// `[ids.prefixes]` and `[ui.tag_colors]`: a flat map of strings, keyed by name.
#[allow(clippy::too_many_arguments)]
fn reconcile_string_map(
    label: &str,
    path: &[&str],
    base: &IndexMap<String, String>,
    ours: &IndexMap<String, String>,
    theirs: &IndexMap<String, String>,
    doc: &mut toml_edit::DocumentMut,
    set: fn(&mut toml_edit::DocumentMut, &str, &str),
    clear: fn(&mut toml_edit::DocumentMut, &str),
    out: &mut ReconciledConfig,
) {
    // Whether we created a key that does not belong at the end, which is where
    // `set` can only put it. Asked so the reorder below runs when it is needed
    // and not otherwise — rewriting the order unconditionally would push our
    // stale sequence over theirs, the hazard `we_reordered` guards for tracks.
    let mut placed_a_key = false;

    for key in union_keys(ours.keys(), base.keys(), theirs.keys()) {
        let (b, o, t) = (base.get(&key), ours.get(&key), theirs.get(&key));
        if o == b {
            if t != b {
                out.took_theirs += 1;
            }
            continue;
        }
        if t == o {
            continue;
        }
        if t != b {
            let (reason, set_aside) = match (o, t) {
                (Some(o), None) => (ConfigConflictReason::EditedAndRemoved, o.clone()),
                (None, Some(t)) => (ConfigConflictReason::RemovedAndEdited, t.clone()),
                (Some(_), Some(t)) if b.is_none() => (ConfigConflictReason::BothAdded, t.clone()),
                (_, t) => (
                    ConfigConflictReason::BothEdited,
                    t.cloned().unwrap_or_default(),
                ),
            };
            let ours_lost = reason.ours_lost();
            out.conflicts.push(ConfigConflict {
                key: format!("{label} {key:?}"),
                reason,
                set_aside,
            });
            // Their removal stands, so there is nothing to write.
            if ours_lost {
                continue;
            }
        }
        match o {
            Some(v) => {
                if b.is_none() && t.is_none() {
                    let index = ours.get_index_of(&key);
                    placed_a_key |= index.is_some_and(|i| i + 1 < ours.len());
                }
                set(doc, &key, v);
            }
            None => clear(doc, &key),
        }
    }

    if placed_a_key {
        let mut order: Vec<String> = ours.keys().cloned().collect();
        for key in theirs.keys() {
            if !ours.contains_key(key) && !base.contains_key(key) {
                order.push(key.clone());
            }
        }
        crate::io::config_io::set_map_order(doc, path, &order);
    }
}

/// `agent.cc_focus`: one scalar, and the only one either side can point at a
/// track that no longer exists.
fn reconcile_cc_focus(
    base: &ProjectConfig,
    ours: &ProjectConfig,
    theirs: &ProjectConfig,
    doc: &mut toml_edit::DocumentMut,
    out: &mut ReconciledConfig,
) {
    let (b, o, t) = (
        base.agent.cc_focus.as_deref(),
        ours.agent.cc_focus.as_deref(),
        theirs.agent.cc_focus.as_deref(),
    );
    if o == b {
        if t != b {
            out.took_theirs += 1;
        }
        return;
    }
    if t == o {
        return;
    }
    if t != b {
        out.conflicts.push(ConfigConflict {
            key: "cc_focus".to_string(),
            reason: ConfigConflictReason::BothEdited,
            set_aside: format!("cc_focus = {:?}", t.unwrap_or("")),
        });
    }
    match o {
        Some(v) => crate::io::config_io::set_cc_focus(doc, v),
        None => crate::io::config_io::clear_cc_focus(doc),
    }
}

/// Every key any of the three sides has, ours first so the walk is
/// deterministic and reads in the order the user's own file does.
fn union_keys<'a>(
    ours: impl Iterator<Item = &'a String>,
    base: impl Iterator<Item = &'a String>,
    theirs: impl Iterator<Item = &'a String>,
) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    for key in ours.chain(base).chain(theirs) {
        if !seen.contains(key) {
            seen.push(key.clone());
        }
    }
    seen
}

/// A track entry as TOML, for the recovery log.
fn fragment(t: &TrackConfig) -> String {
    format!(
        "[[tracks]]\nid = {:?}\nname = {:?}\nstate = {:?}\nfile = {:?}",
        t.id, t.name, t.state, t.file
    )
}

/// Write every field of a track's row, for the case where the row exists on
/// both sides but with content only ours should keep.
fn apply_track_fields(doc: &mut toml_edit::DocumentMut, id: &str, t: &TrackConfig) {
    for (field, value) in [("name", &t.name), ("state", &t.state), ("file", &t.file)] {
        crate::io::config_io::set_track_field(doc, id, field, value);
    }
}

fn counts(items: &[InboxItem]) -> HashMap<String, usize> {
    let mut out: HashMap<String, usize> = HashMap::new();
    for item in items {
        *out.entry(item_key(item)).or_default() += 1;
    }
    out
}

/// An inbox item's content, as its identity.
///
/// Built by hand rather than using the derived `PartialEq`, which also compares
/// `source_text` and `dirty` — two items with identical content would otherwise
/// compare unequal purely because one had been through an edit.
fn item_key(item: &InboxItem) -> String {
    format!(
        "{}\u{1}{}\u{1}{}",
        item.title,
        item.tags.join(","),
        item.body.as_deref().unwrap_or("")
    )
}

// ---------------------------------------------------------------------------
// Decisions
// ---------------------------------------------------------------------------

enum Outcome {
    Ours,
    Theirs,
    Delete,
    /// Both sides changed the task, and the changes **composed**: no field was
    /// changed divergently by both. Carries the merged task, which is neither
    /// side's — see [`merge_fields`].
    ///
    /// Boxed because a `Task` is large and every other variant is a word; an
    /// un-boxed one makes the whole enum the size of a task, on a value returned
    /// once per key per merge.
    Merged(Box<Task>),
    Conflict(ConflictReason),
}

fn decide(b: Option<&Entry>, o: Option<&Entry>, t: Option<&Entry>) -> Outcome {
    match (b, o, t) {
        // Neither side has it. Only reachable via the base's key list.
        (_, None, None) => Outcome::Delete,

        // An addition by one side only.
        (None, Some(_), None) => Outcome::Ours,
        (None, None, Some(_)) => Outcome::Theirs,

        // Both added it independently.
        (None, Some(o), Some(t)) => {
            if same(o, t) {
                Outcome::Ours
            } else {
                Outcome::Conflict(ConflictReason::BothEdited)
            }
        }

        // They removed something that was there before.
        (Some(b), Some(o), None) => {
            if same(b, o) {
                Outcome::Delete
            } else {
                Outcome::Conflict(ConflictReason::EditedAndDeleted)
            }
        }

        // We removed something that was there before.
        (Some(b), None, Some(t)) => {
            if same(b, t) {
                Outcome::Delete
            } else {
                Outcome::Conflict(ConflictReason::DeletedAndEdited)
            }
        }

        // Present all round: whoever changed it wins, and if both did, the two
        // edits have to compose field by field.
        (Some(b), Some(o), Some(t)) => match (!same(b, o), !same(b, t)) {
            (false, false) => Outcome::Ours,
            (true, false) => Outcome::Ours,
            (false, true) => Outcome::Theirs,
            (true, true) => {
                if same(o, t) {
                    return Outcome::Ours;
                }
                // Both changed it. That is not yet a conflict: a task is a
                // record of independent fields, and two writers who touched
                // different ones have not disagreed about anything.
                let merged = merge_fields(&b.task, &o.task, &t.task);
                // The section is a field too, decided separately by
                // `section_for` — which prefers ours when both moved the task.
                // Without this, two sides moving one task to *different*
                // sections would compose silently into ours.
                let section_diverged =
                    o.section != b.section && t.section != b.section && o.section != t.section;
                if merged.conflicted.is_empty() && !section_diverged {
                    Outcome::Merged(Box::new(merged.task))
                } else {
                    Outcome::Conflict(ConflictReason::BothEdited)
                }
            }
        },
    }
}

// ---------------------------------------------------------------------------
// Merging one task, field by field
// ---------------------------------------------------------------------------

/// One task merged three ways, and what could not be decided.
struct FieldMerge {
    /// Ours, with every field only they changed taken from them, and every
    /// set-valued field unioned. Marked dirty: it is neither side's text, so it
    /// cannot be re-emitted from either side's stored source lines.
    task: Task,
    /// The fields both sides changed, differently. Empty means the two edits
    /// composed and [`Self::task`] holds both of them.
    conflicted: Vec<&'static str>,
}

/// Merge two versions of one task **field by field**.
///
/// # Why a task is not the unit of conflict
///
/// It used to be. [`same_content`] compared state, title, tags, the whole
/// metadata vec and the stranded-line fields as one value, so any two divergent
/// edits to one task conflicted however unrelated they were — a state change on
/// one side and a `ref:` on the other, a note appended by them and a `resolved:`
/// filled by us. In a sample of real conflicts from a project running several
/// concurrent writers, two thirds were of exactly that shape, and the merge had
/// nothing to adjudicate in any of them.
///
/// A task is a record of independent fields. Each gets the ordinary three-way
/// rule on its own: changed on one side only, take that side; changed
/// identically on both, take it; changed divergently, conflict. Only a field
/// that actually diverged makes the *task* conflict.
///
/// This is not a new idea in this module — [`reconcile_config`] has merged
/// `project.toml` per field since it was written. The two halves of one file
/// simply disagreed about what a merge unit is.
///
/// # `ref:` and `spec:` are sets, and so never conflict
///
/// Both are documented as comma-separated file paths and nothing else, and are
/// already `Vec<String>` in the model. Two sides each adding paths is a union,
/// not a disagreement; a removal is honoured against the other side's additions.
/// There is no "edit an element" for a set — an edit is a removal and an
/// addition — so there is no divergence left for these two to have. That alone
/// resolves conflicts where both sides made the *identical* edit, which is what
/// a shared investigation graduating to a new path looks like from two clones.
///
/// A side effect worth knowing: a task carrying two `ref:` lines comes out of a
/// merged field with one. Frame's own writes never produce two, the serializer
/// emits the field as a single line either way, and the alternative is matching
/// paths to lines they were never attached to.
///
/// # `note:` is still one opaque value
///
/// It is the field both sides touch most, and merging it properly means a
/// three-way merge of its *lines* — a different piece of work, with a different
/// failure mode (text nobody wrote, landing mid-rebase). Until then a note both
/// sides changed differently conflicts, exactly as it did before, and the rest
/// of the task still merges around it.
///
/// # A key can name more than one entry
///
/// A task with two `- note:` lines parses to two [`Metadata::Note`] entries, so
/// the whole run of a key is treated as one field rather than paired off by
/// position — position is not identity, and two notes that happen to be second
/// on each side are not the same note. Conservative in the right direction: it
/// can conflict where a finer rule would have merged, never the reverse.
fn merge_fields(base: &Task, ours: &Task, theirs: &Task) -> FieldMerge {
    // Destructured rather than read field by field, and the bindings are then
    // ignored: this is a **build-time guard**, not code. A field merge is only
    // safe to report as clean because it decided about every field of the task —
    // that is the whole basis on which `Trace::superseded` may subtract lines
    // from the merge's own audit. A new field on `Task` that nobody thought
    // about here would be silently taken from ours and the audit would be told
    // to look away from the evidence. So adding one fails the build instead.
    //
    // The four that are deliberately not fields of the merge:
    // `subtasks` recurse in their own right through `merged_task`; `depth` is
    // positional and follows the task; `source_text` and `dirty` are carried
    // source rather than content, and this task gets neither of them anyway.
    let Task {
        state: _,
        id: _,
        title: _,
        tags: _,
        metadata: _,
        subtasks: _,
        depth: _,
        leading_lines: _,
        trailing_lines: _,
        source_text: _,
        dirty: _,
    } = ours;

    let mut task = ours.clone();
    let mut conflicted: Vec<&'static str> = Vec::new();

    macro_rules! scalar {
        ($name:literal, $field:ident) => {
            match pick(&base.$field, &ours.$field, &theirs.$field) {
                Some(value) => task.$field = value,
                None => conflicted.push($name),
            }
        };
    }

    scalar!("state", state);
    // Invariant in practice — the two sides were matched *by* id, so a `#` key
    // has the same one on both and a `~` key has none on either. Merged anyway
    // rather than assumed, because the assumption is the kind that stops being
    // true when the key scheme changes and says nothing when it does.
    scalar!("id", id);
    scalar!("title", title);
    // A set in spirit, and merged as one only once the machinery below has a
    // second customer for that rule. Today two sides tagging one task
    // differently conflicts, as it always has.
    scalar!("tags", tags);
    scalar!("leading_lines", leading_lines);
    scalar!("trailing_lines", trailing_lines);

    let (metadata, mut metadata_conflicts) =
        merge_metadata(&base.metadata, &ours.metadata, &theirs.metadata);
    task.metadata = metadata;
    conflicted.append(&mut metadata_conflicts);

    // Neither side's stored source lines describe this task any more, so it has
    // to be re-emitted from the model. The serializer writes a dirty task in
    // canonical field order, which is why a field-merged task can differ from
    // both sides in spacing and field order as well as in content.
    task.dirty = true;
    task.source_text = None;

    FieldMerge { task, conflicted }
}

/// The ordinary three-way rule for one scalar field. `None` is a divergence.
fn pick<T: PartialEq + Clone>(base: &T, ours: &T, theirs: &T) -> Option<T> {
    if ours == theirs {
        Some(ours.clone())
    } else if ours == base {
        Some(theirs.clone())
    } else if theirs == base {
        Some(ours.clone())
    } else {
        None
    }
}

/// Merge a task's metadata, one key at a time.
///
/// Entries are grouped by [`Metadata::key`] and the whole run of a key is one
/// field, so a task holding two `- note:` lines merges them together rather than
/// pairing them off by position — position is not identity, and two notes that
/// happen to be second on each side are not the same note.
///
/// Key order follows ours, with keys only the other two carry appended. It
/// barely matters: a merged task is dirty, and the serializer emits a dirty
/// task's fields in `Metadata::rank` order regardless. What it does preserve is
/// the relative order of entries *sharing* a key, which is text somebody wrote.
fn merge_metadata(
    base: &[Metadata],
    ours: &[Metadata],
    theirs: &[Metadata],
) -> (Vec<Metadata>, Vec<&'static str>) {
    let bg = group_metadata(base);
    let og = group_metadata(ours);
    let tg = group_metadata(theirs);

    let mut out = Vec::new();
    let mut conflicted = Vec::new();

    let empty: Vec<Metadata> = Vec::new();
    // Ours' key order, then theirs' new keys, then — last — a key only the
    // ancestor had, which is one both sides deleted. Walking that one keeps the
    // deletion a decision rather than an omission.
    let mut keys: Vec<&'static str> = Vec::new();
    for key in og.keys().chain(tg.keys()).chain(bg.keys()) {
        if !keys.contains(key) {
            keys.push(key);
        }
    }

    for key in keys {
        let b = bg.get(key).unwrap_or(&empty);
        let o = og.get(key).unwrap_or(&empty);
        let t = tg.get(key).unwrap_or(&empty);

        if key == "ref" || key == "spec" {
            let merged = merge_path_field(key, b, o, t);
            out.extend(merged);
            continue;
        }

        if key == "note"
            && let Some(merged) = merge_note_field(b, o, t)
        {
            out.push(Metadata::Note(merged));
            continue;
        }

        match pick(b, o, t) {
            Some(entries) => out.extend(entries),
            None => {
                conflicted.push(key);
                // Ours is kept for the conflicted field, matching what the
                // task-level conflict has always done — the caller turns this
                // into a `Conflict` and puts theirs in the recovery log.
                out.extend(o.iter().cloned());
            }
        }
    }

    (out, conflicted)
}

/// The union rule for `ref:` / `spec:`.
///
/// Ours in ours' order, minus anything the ancestor had that they removed, plus
/// their additions in theirs' order. Never conflicts; see [`merge_fields`].
fn merge_path_field(
    key: &'static str,
    base: &[Metadata],
    ours: &[Metadata],
    theirs: &[Metadata],
) -> Option<Metadata> {
    let flatten = |entries: &[Metadata]| -> Vec<String> {
        let mut paths: Vec<String> = Vec::new();
        for entry in entries {
            for path in path_values(entry) {
                if !paths.contains(path) {
                    paths.push(path.clone());
                }
            }
        }
        paths
    };

    let b = flatten(base);
    let o = flatten(ours);
    let t = flatten(theirs);

    let mut merged: Vec<String> = o
        .iter()
        .filter(|p| !(b.contains(p) && !t.contains(p)))
        .cloned()
        .collect();
    for path in &t {
        if !b.contains(path) && !merged.contains(path) {
            merged.push(path.clone());
        }
    }

    if merged.is_empty() {
        return None;
    }
    Some(match key {
        "ref" => Metadata::Ref(merged),
        _ => Metadata::Spec(merged),
    })
}

/// Merge a `note:` three ways **by its lines**, or `None` to fall back to the
/// ordinary whole-value rule.
///
/// # Why the note gets its own rule
///
/// It is the field two writers touch most, and notes are append-structured by
/// convention: dated episodes accumulate at the tail while earlier sections stay
/// where they are. So the dominant shape of a note both sides changed is *append
/// at the end* against *edit far above* — two changes that do not overlap and
/// have nothing to disagree about. Treating the note as one opaque value made
/// every one of those a conflict, and they are the residue field-level merging
/// left behind: of the six real conflicts this work started from, two were
/// exactly this.
///
/// # Conflict means the changed line ranges actually overlap
///
/// Nothing else. Two sides appending different text at the same point is a
/// genuine disagreement and still conflicts; two sides editing lines forty apart
/// is not, and no longer does.
///
/// # No markers reach the file, structurally
///
/// `similar` can render conflicts with `<<<<<<<`, and a note carrying those
/// would make the file unparseable — which is the one thing the whole
/// no-conflict-markers design exists to prevent. So the marker path is never
/// called: the merged text is assembled here from the resolved regions, and a
/// conflicted merge returns `None` before any rendering happens. The invariant
/// is held by the shape of the code rather than by a setting.
///
/// # When it declines
///
/// Unless **both** sides carry exactly one note, this returns `None` and the
/// caller applies the whole-value rule. A task with two `- note:` lines has two
/// of them, and line-merging one against the other would splice text that was
/// never the same text. An absent ancestor is treated as an empty note, which is
/// right: with nothing in common, two independently written notes overlap from
/// their first line and conflict, as they should.
fn merge_note_field(base: &[Metadata], ours: &[Metadata], theirs: &[Metadata]) -> Option<String> {
    let only_note = |entries: &[Metadata]| match entries {
        [Metadata::Note(text)] => Some(text.clone()),
        _ => None,
    };
    let ours = only_note(ours)?;
    let theirs = only_note(theirs)?;
    // An empty ancestor group is a note neither side had; more than one entry is
    // a shape this cannot pair up.
    let base = match base {
        [] => String::new(),
        _ => only_note(base)?,
    };
    merge_lines(&base, &ours, &theirs)
}

/// The three-way line merge itself. `None` when any region conflicts.
///
/// Lines are pulled from the side each resolved region names, so every line of
/// the result is a line one of the two writers actually wrote — the merge never
/// invents text. That is what keeps it transparent to
/// [`crate::ops::merge_files`]'s audit: a merged note holds both sides' added
/// lines verbatim, so nothing has to be excused for it.
pub(crate) fn merge_lines(base: &str, ours: &str, theirs: &str) -> Option<String> {
    // **Each side is terminated first, and it is not cosmetic.** The differ
    // splits lines keeping their terminators, and a note is stored without a
    // trailing one — so the moment either side appends, the ancestor's last line
    // (`"tail"`) and that side's copy of it (`"tail\n"`) stop being equal. The
    // append is then read as a *rewrite of the last line*, which widens its
    // region, and any edit the other side made near the end collides with a
    // change that never happened. Measured on the reported case: an append at
    // the tail against a rename two lines above it conflicted, and had no reason
    // to.
    let terminated = |text: &str| format!("{text}\n");
    let (base, ours, theirs) = (terminated(base), terminated(ours), terminated(theirs));

    let merge = similar::TextMerge::from_lines(base.as_str(), ours.as_str(), theirs.as_str());
    if merge.is_conflicted() {
        return None;
    }

    let mut lines: Vec<&str> = Vec::new();
    for region in merge.regions() {
        match region.resolution() {
            similar::MergeResolution::Theirs => {
                for i in region.theirs_range() {
                    lines.push(merge.theirs_line(i)?);
                }
            }
            // `Both` means the two sides made the same change, so either side
            // serves and ours is the one already on disk.
            _ => {
                for i in region.ours_range() {
                    lines.push(merge.ours_line(i)?);
                }
            }
        }
    }
    // `from_lines` keeps each line's terminator, and a note is stored without
    // one. Trim per line and rejoin so the result is in the model's shape rather
    // than the differ's.
    Some(
        lines
            .iter()
            .map(|line| line.trim_end_matches(['\n', '\r']))
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

fn path_values(entry: &Metadata) -> &[String] {
    match entry {
        Metadata::Ref(paths) | Metadata::Spec(paths) => paths,
        _ => &[],
    }
}

/// A task's metadata grouped by key, in first-seen order.
fn group_metadata(entries: &[Metadata]) -> IndexMap<&'static str, Vec<Metadata>> {
    let mut groups: IndexMap<&'static str, Vec<Metadata>> = IndexMap::new();
    for entry in entries {
        groups.entry(entry.key()).or_default().push(entry.clone());
    }
    groups
}

/// Which section the task ends up in.
///
/// Decided separately from its content, so a state change by them and a title
/// edit by us both survive. A move by them is taken only when we did not move it
/// ourselves.
fn section_for(b: Option<&Entry>, o: Option<&Entry>, t: Option<&Entry>) -> SectionKind {
    match (b, o, t) {
        (Some(b), Some(o), Some(t)) if o.section == b.section && t.section != b.section => {
            t.section
        }
        (_, Some(o), _) => o.section,
        (_, None, Some(t)) => t.section,
        (Some(b), None, None) => b.section,
        (None, None, None) => SectionKind::Backlog,
    }
}

/// Build the winning task, merging its subtasks against the other side.
///
/// The task's own lines come from `winner`; its subtasks are reconciled in their
/// own right, so an edit to a parent on one side and to its child on the other
/// both land.
fn merged_task(
    winner: &Task,
    base: Option<&Task>,
    other: Option<&Task>,
    trace: &mut Trace,
) -> Task {
    let mut out = winner.clone();
    let Some(other) = other else {
        return out;
    };

    let empty: Vec<Task> = Vec::new();
    let base_subs = base.map(|t| &t.subtasks).unwrap_or(&empty);

    // `winner` and `other` may be either side; reconcile is symmetric enough
    // here because the winner's own lines are already chosen and only the
    // subtask lists are being merged.
    let (subs, mut sub_trace) = reconcile_task_lists(base_subs, &winner.subtasks, &other.subtasks);
    // The parent's own lines can stay verbatim: `serialize_task` recurses into
    // subtasks regardless of the dirty flag, so a changed child is re-emitted
    // without the parent needing to be marked dirty.
    out.subtasks = subs;
    trace.conflicts.append(&mut sub_trace.conflicts);
    trace.superseded.append(&mut sub_trace.superseded);
    out
}

/// The same merge over a flat list of sibling tasks, with no sections involved.
///
/// Used for a task's subtasks, and — through [`reconcile_archive_tasks`] — for a
/// done archive, which *is* a flat task list and nothing else.
///
/// No ambiguous-title guard: two ID-less siblings sharing a title collide on one
/// key and the second is dropped, which is the behaviour this has always had for
/// subtasks. [`reconcile_archive_tasks`] passes a guard instead of inheriting
/// that; see its docs for why the two differ.
pub(crate) fn reconcile_task_lists(
    base: &[Task],
    ours: &[Task],
    theirs: &[Task],
) -> (Vec<Task>, Trace) {
    reconcile_flat(base, ours, theirs, &std::collections::HashSet::new())
}

/// The flat merge for a **done archive**: the same identity merge, plus the
/// ambiguous-title guard that [`reconcile_track`] applies and
/// [`reconcile_task_lists`] does not.
///
/// The guard matters more here than it does for subtasks. An archive is a file
/// people hand-edit and that `fr clean` appends to over years, so two ID-less
/// tasks sharing a title is reachable — and silently dropping one would be the
/// same class of loss this whole path exists to stop. Subtask behaviour is left
/// exactly as it was: changing it would change `reconcile_track`, which this fix
/// deliberately does not touch.
pub(crate) fn reconcile_archive_tasks(
    base: &[Task],
    ours: &[Task],
    theirs: &[Task],
) -> (Vec<Task>, Trace) {
    let ambiguous = ambiguous_in_lists(&[base, ours, theirs]);
    reconcile_flat(base, ours, theirs, &ambiguous)
}

/// The shared body. `ambiguous` names keys no side may be matched on, each of
/// which keeps ours and reports theirs rather than guessing.
fn reconcile_flat(
    base: &[Task],
    ours: &[Task],
    theirs: &[Task],
    ambiguous: &std::collections::HashSet<String>,
) -> (Vec<Task>, Trace) {
    let bi = index_tasks(base, SectionKind::Backlog);
    let oi = index_tasks(ours, SectionKind::Backlog);
    let ti = index_tasks(theirs, SectionKind::Backlog);

    let mut keys: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for k in oi
        .order
        .iter()
        .chain(ti.order.iter())
        .chain(bi.order.iter())
    {
        if seen.insert(k.clone()) {
            keys.push(k.clone());
        }
    }

    let mut out = Vec::new();
    let mut trace = Trace::default();

    for key in &keys {
        let b = bi.entries.get(key);
        let o = oi.entries.get(key);
        let t = ti.entries.get(key);

        // Same policy as `reconcile_track`: an ambiguous key cannot be matched
        // across sides with any confidence, so the merge declines rather than
        // guesses. Empty for the subtask path, so that stays as it was.
        if ambiguous.contains(key) {
            if let Some(o) = o {
                out.push(o.task.clone());
                if let Some(t) = t {
                    trace.conflicts.push(Conflict {
                        key: key.clone(),
                        reason: ConflictReason::AmbiguousTitle,
                        theirs: own_lines(&t.task),
                    });
                }
            }
            continue;
        }

        match decide(b, o, t) {
            Outcome::Delete => {}
            Outcome::Ours => {
                if let Some(o) = o {
                    out.push(merged_task(
                        &o.task,
                        b.map(|e| &e.task),
                        t.map(|e| &e.task),
                        &mut trace,
                    ));
                }
            }
            Outcome::Theirs => {
                if let Some(t) = t {
                    out.push(merged_task(
                        &t.task,
                        b.map(|e| &e.task),
                        o.map(|e| &e.task),
                        &mut trace,
                    ));
                }
            }
            Outcome::Merged(task) => {
                if let Some(t) = t {
                    trace.superseded.extend(own_lines(&t.task));
                }
                out.push(merged_task(
                    &task,
                    b.map(|e| &e.task),
                    t.map(|e| &e.task),
                    &mut trace,
                ));
            }
            Outcome::Conflict(reason) => match (o, t) {
                (Some(o), t) => {
                    trace.conflicts.push(Conflict {
                        key: key.clone(),
                        reason,
                        theirs: t.map(|e| own_lines(&e.task)).unwrap_or_default(),
                    });
                    out.push(merged_task(
                        &o.task,
                        b.map(|e| &e.task),
                        t.map(|e| &e.task),
                        &mut trace,
                    ));
                }
                (None, Some(t)) => out.push(t.task.clone()),
                (None, None) => {}
            },
        }
    }

    (out, trace)
}

// ---------------------------------------------------------------------------
// Indexing
// ---------------------------------------------------------------------------

struct Entry {
    section: SectionKind,
    task: Task,
}

struct Index {
    entries: HashMap<String, Entry>,
    /// Keys in the order they appear in the file.
    order: Vec<String>,
}

fn index(track: &Track) -> Index {
    let mut entries = HashMap::new();
    let mut order = Vec::new();
    for node in &track.nodes {
        if let TrackNode::Section { kind, tasks, .. } = node {
            for task in tasks {
                let key = task_key(task);
                if entries
                    .insert(
                        key.clone(),
                        Entry {
                            section: *kind,
                            task: task.clone(),
                        },
                    )
                    .is_none()
                {
                    order.push(key);
                }
            }
        }
    }
    Index { entries, order }
}

fn index_tasks(tasks: &[Task], section: SectionKind) -> Index {
    let mut entries = HashMap::new();
    let mut order = Vec::new();
    for task in tasks {
        let key = task_key(task);
        if entries
            .insert(
                key.clone(),
                Entry {
                    section,
                    task: task.clone(),
                },
            )
            .is_none()
        {
            order.push(key);
        }
    }
    Index { entries, order }
}

/// A task's identity across sides: its ID, or its title when it has none.
///
/// The `#` prefix keeps an untitled-but-IDed task from ever colliding with a
/// title that happens to look like an ID.
pub fn task_key(task: &Task) -> String {
    match &task.id {
        Some(id) => format!("#{id}"),
        None => format!("~{}", task.title),
    }
}

/// Title-keyed tasks whose title is not unique on some side.
///
/// Without an ID there is nothing else to match on, so a repeated title makes
/// identity a guess. The merge declines those rather than pairing the wrong two.
fn ambiguous_keys(tracks: &[&Track]) -> std::collections::HashSet<String> {
    let mut ambiguous = std::collections::HashSet::new();
    for track in tracks {
        note_ambiguous(
            track.nodes.iter().filter_map(|node| match node {
                TrackNode::Section { tasks, .. } => Some(tasks.iter()),
                TrackNode::Literal(_) => None,
            }),
            &mut ambiguous,
        );
    }
    ambiguous
}

/// The same count over flat task lists, one per side.
///
/// A key is ambiguous when *any one side* carries it more than once: it is that
/// side's own list the merge would have to pick from, and it cannot.
fn ambiguous_in_lists(lists: &[&[Task]]) -> std::collections::HashSet<String> {
    let mut ambiguous = std::collections::HashSet::new();
    for tasks in lists {
        note_ambiguous(std::iter::once(tasks.iter()), &mut ambiguous);
    }
    ambiguous
}

/// Add the keys **one side** carries more than once. Counted per side and by
/// reference — a track's tasks can each hold a long note, and this runs on every
/// merge.
fn note_ambiguous<'a>(
    groups: impl Iterator<Item = std::slice::Iter<'a, Task>>,
    ambiguous: &mut std::collections::HashSet<String>,
) {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for group in groups {
        for task in group {
            if task.id.is_none() {
                *counts.entry(task_key(task)).or_default() += 1;
            }
        }
    }
    for (key, n) in counts {
        if n > 1 {
            ambiguous.insert(key);
        }
    }
}

/// A task's own markdown lines, excluding subtasks.
fn own_lines(task: &Task) -> Vec<String> {
    let mut bare = task.clone();
    bare.subtasks.clear();
    crate::parse::serialize_tasks(std::slice::from_ref(&bare), 0)
}

/// Whether two entries are the same task in the same place.
///
/// Compares the semantic fields rather than serialized text: a task that has
/// been through a canonical rewrite is not a change, and comparing text would
/// report it as one.
fn same(a: &Entry, b: &Entry) -> bool {
    a.section == b.section && same_content(&a.task, &b.task)
}

fn same_content(a: &Task, b: &Task) -> bool {
    a.state == b.state
        && a.title == b.title
        && a.tags == b.tags
        && a.metadata == b.metadata
        && a.leading_lines == b.leading_lines
        && a.trailing_lines == b.trailing_lines
        && a.id.as_ref().map(|i| i.to_string()) == b.id.as_ref().map(|i| i.to_string())
}

// ---------------------------------------------------------------------------
// Rebuilding
// ---------------------------------------------------------------------------

/// Put the resolved tasks back into a track, using `structure` for everything
/// that is not a task.
///
/// `structure` is whichever side won the shell — ours unless only they changed
/// it, see [`decide_shell`]. It supplies the headers, literal blocks and section
/// order. A section that exists only in `theirs` is appended, so a task they
/// moved into a section it does not have still lands.
///
/// **This used to take `ours` and nothing else, and that was the defect.** Every
/// literal block, every section header, the title and the description came from
/// our side unconditionally, so a merge whose only change was on their side of
/// one of those returned our file verbatim and exited 0. `structure` is the
/// whole fix; the body below is unchanged.
fn rebuild(structure: &Track, theirs: &Track, resolved: Vec<(SectionKind, Task)>) -> Track {
    let mut track = structure.clone();

    let mut by_section: HashMap<SectionKind, Vec<Task>> = HashMap::new();
    for (kind, task) in resolved {
        by_section.entry(kind).or_default().push(task);
    }

    // Any section holding resolved tasks must exist before it can be filled.
    for kind in [SectionKind::Backlog, SectionKind::Parked, SectionKind::Done] {
        if by_section.contains_key(&kind) && track.section_tasks_mut(kind).is_none() {
            // Prefer their header lines when we never had this section.
            track.ensure_section(kind);
            if let Some(their_header) = section_header(theirs, kind)
                && let Some(node) = track
                    .nodes
                    .iter_mut()
                    .find(|n| matches!(n, TrackNode::Section { kind: k, .. } if *k == kind))
                && let TrackNode::Section { header_lines, .. } = node
            {
                *header_lines = their_header;
            }
        }
    }

    for node in &mut track.nodes {
        if let TrackNode::Section { kind, tasks, .. } = node {
            *tasks = by_section.remove(kind).unwrap_or_default();
        }
    }

    track
}

fn section_header(track: &Track, kind: SectionKind) -> Option<Vec<String>> {
    track.nodes.iter().find_map(|n| match n {
        TrackNode::Section {
            kind: k,
            header_lines,
            ..
        } if *k == kind => Some(header_lines.clone()),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::{parse_track, serialize_track};

    fn t(text: &str) -> Track {
        parse_track(text)
    }

    const BASE: &str = "\
# A

## Backlog

- [ ] `A-001` One
- [ ] `A-002` Two

## Done
";

    /// The case the whole merge exists for: an agent adds a task while the TUI
    /// edits a different one. Neither side should have to lose.
    #[test]
    fn independent_additions_both_survive() {
        let base = t(BASE);
        let ours = t(
            "# A\n\n## Backlog\n\n- [ ] `A-001` One, edited here\n- [ ] `A-002` Two\n\n## Done\n",
        );
        let theirs = t(
            "# A\n\n## Backlog\n\n- [ ] `A-001` One\n- [ ] `A-002` Two\n- [ ] `A-003` Three\n\n## Done\n",
        );

        let r = reconcile_track(&base, &ours, &theirs);
        let out = serialize_track(&r.track);

        assert!(out.contains("One, edited here"), "our edit: {out}");
        assert!(out.contains("A-003` Three"), "their addition: {out}");
        assert!(r.conflicts.is_empty(), "{:?}", r.conflicts);
    }

    /// A state change by them to a task we did not touch is taken, including the
    /// section move that goes with marking something done.
    #[test]
    fn their_state_change_to_an_untouched_task_is_taken() {
        let base = t(BASE);
        let ours = t(
            "# A\n\n## Backlog\n\n- [ ] `A-001` One, edited here\n- [ ] `A-002` Two\n\n## Done\n",
        );
        let theirs = t("# A\n\n## Backlog\n\n- [ ] `A-001` One\n\n## Done\n\n- [x] `A-002` Two\n");

        let r = reconcile_track(&base, &ours, &theirs);
        let out = serialize_track(&r.track);

        assert!(out.contains("One, edited here"), "{out}");
        let done = r.track.done();
        assert_eq!(done.len(), 1, "their move to Done should land: {out}");
        assert_eq!(done[0].title, "Two");
        assert!(r.conflicts.is_empty(), "{:?}", r.conflicts);
    }

    #[test]
    fn our_edit_wins_over_an_untouched_task_on_their_side() {
        let base = t(BASE);
        let ours = t("# A\n\n## Backlog\n\n- [ ] `A-001` Ours\n- [ ] `A-002` Two\n\n## Done\n");
        let theirs = t(BASE);

        let r = reconcile_track(&base, &ours, &theirs);
        assert!(serialize_track(&r.track).contains("Ours"));
        assert_eq!(r.took_theirs, 0);
    }

    /// Both edited the same task differently — the one case with no right
    /// answer. Ours is kept and theirs is handed back for the recovery log.
    #[test]
    fn a_genuine_conflict_keeps_ours_and_reports_theirs() {
        let base = t(BASE);
        let ours = t("# A\n\n## Backlog\n\n- [ ] `A-001` Ours\n- [ ] `A-002` Two\n\n## Done\n");
        let theirs = t("# A\n\n## Backlog\n\n- [ ] `A-001` Theirs\n- [ ] `A-002` Two\n\n## Done\n");

        let r = reconcile_track(&base, &ours, &theirs);
        assert!(serialize_track(&r.track).contains("Ours"));
        assert_eq!(r.conflicts.len(), 1);
        assert_eq!(r.conflicts[0].reason, ConflictReason::BothEdited);
        assert!(
            r.conflicts[0].theirs.join("\n").contains("Theirs"),
            "their version must be preserved for the log: {:?}",
            r.conflicts[0].theirs
        );
    }

    #[test]
    fn a_deletion_both_sides_agree_on_is_applied() {
        let base = t(BASE);
        let ours = t(BASE);
        let theirs = t("# A\n\n## Backlog\n\n- [ ] `A-001` One\n\n## Done\n");

        let r = reconcile_track(&base, &ours, &theirs);
        let out = serialize_track(&r.track);
        assert!(!out.contains("A-002"), "their deletion should apply: {out}");
        assert_eq!(r.deleted, 1);
    }

    /// A delete is trivially repeatable; an edit is not. So an edit beats a
    /// delete, in both directions — kept as ours here.
    #[test]
    fn our_edit_beats_their_delete() {
        let base = t(BASE);
        let ours =
            t("# A\n\n## Backlog\n\n- [ ] `A-001` One\n- [ ] `A-002` Two, edited\n\n## Done\n");
        let theirs = t("# A\n\n## Backlog\n\n- [ ] `A-001` One\n\n## Done\n");

        let r = reconcile_track(&base, &ours, &theirs);
        let out = serialize_track(&r.track);
        assert!(out.contains("Two, edited"), "{out}");
        assert_eq!(r.conflicts[0].reason, ConflictReason::EditedAndDeleted);
    }

    #[test]
    fn their_edit_beats_our_delete() {
        let base = t(BASE);
        let ours = t("# A\n\n## Backlog\n\n- [ ] `A-001` One\n\n## Done\n");
        let theirs =
            t("# A\n\n## Backlog\n\n- [ ] `A-001` One\n- [ ] `A-002` Two, edited\n\n## Done\n");

        let r = reconcile_track(&base, &ours, &theirs);
        let out = serialize_track(&r.track);
        assert!(out.contains("Two, edited"), "{out}");
    }

    /// Subtasks merge in their own right, so a parent edit on one side and a
    /// child edit on the other both land.
    #[test]
    fn subtasks_merge_independently_of_their_parent() {
        let base =
            t("# A\n\n## Backlog\n\n- [ ] `A-001` Parent\n  - [ ] `A-001.1` Child\n\n## Done\n");
        let ours = t(
            "# A\n\n## Backlog\n\n- [ ] `A-001` Parent, ours\n  - [ ] `A-001.1` Child\n\n## Done\n",
        );
        let theirs = t(
            "# A\n\n## Backlog\n\n- [ ] `A-001` Parent\n  - [ ] `A-001.1` Child\n  - [ ] `A-001.2` Second child\n\n## Done\n",
        );

        let r = reconcile_track(&base, &ours, &theirs);
        let out = serialize_track(&r.track);
        assert!(out.contains("Parent, ours"), "{out}");
        assert!(out.contains("A-001.2` Second child"), "{out}");
        assert!(r.conflicts.is_empty(), "{:?}", r.conflicts);
    }

    /// Merging a side against itself must be a no-op, whatever is in it —
    /// otherwise every reload would rewrite the file.
    #[test]
    fn merging_identical_sides_changes_nothing() {
        let base = t(BASE);
        let r = reconcile_track(&base, &base.clone(), &base.clone());
        assert_eq!(serialize_track(&r.track), serialize_track(&base));
        assert!(!r.changed_anything());
        assert!(r.conflicts.is_empty());
    }

    /// Taking their whole file when we changed nothing must reproduce it
    /// exactly — the ordinary reload case, expressed as a merge.
    #[test]
    fn taking_their_side_wholesale_reproduces_it() {
        let base = t(BASE);
        let theirs = t(
            "# A\n\n## Backlog\n\n- [ ] `A-001` One\n- [ ] `A-002` Two\n- [ ] `A-003` Three\n\n## Done\n",
        );
        let r = reconcile_track(&base, &base.clone(), &theirs);
        assert_eq!(serialize_track(&r.track), serialize_track(&theirs));
    }

    /// Without an ID there is nothing to match on but the title, so a repeated
    /// title is declined rather than paired up wrongly.
    #[test]
    fn a_repeated_untitled_task_is_not_guessed_at() {
        let base = t("# A\n\n## Backlog\n\n- [ ] Same\n- [ ] Same\n\n## Done\n");
        let ours = t("# A\n\n## Backlog\n\n- [ ] Same\n- [ ] Same\n\n## Done\n");
        let theirs = t("# A\n\n## Backlog\n\n- [ ] Same\n- [ ] Different\n\n## Done\n");

        let r = reconcile_track(&base, &ours, &theirs);
        // Ours is kept intact rather than half-merged into an unrecognisable
        // shape.
        assert!(serialize_track(&r.track).contains("Same"));
    }

    // ---- Inbox -----------------------------------------------------------

    fn ib(text: &str) -> Inbox {
        crate::parse::parse_inbox(text).0
    }

    fn titles(inbox: &Inbox) -> Vec<&str> {
        inbox.items.iter().map(|i| i.title.as_str()).collect()
    }

    const INBOX_BASE: &str = "# Inbox\n\n- one\n- two\n";

    /// The common case by far: two writers capturing into the inbox at once.
    #[test]
    fn captures_on_both_sides_survive() {
        let base = ib(INBOX_BASE);
        let ours = ib("# Inbox\n\n- one\n- two\n- ours\n");
        let theirs = ib("# Inbox\n\n- one\n- two\n- theirs\n");

        let r = reconcile_inbox(&base, &ours, &theirs);
        assert_eq!(titles(&r.inbox), vec!["one", "two", "ours", "theirs"]);
        assert_eq!(r.took_theirs, 1);
    }

    /// Triage on the other side removes an item; we should not resurrect it.
    #[test]
    fn their_removal_is_applied() {
        let base = ib(INBOX_BASE);
        let ours = ib(INBOX_BASE);
        let theirs = ib("# Inbox\n\n- one\n");

        let r = reconcile_inbox(&base, &ours, &theirs);
        assert_eq!(titles(&r.inbox), vec!["one"]);
        assert_eq!(r.deleted, 1);
    }

    #[test]
    fn our_removal_is_kept_when_they_did_not_touch_it() {
        let base = ib(INBOX_BASE);
        let ours = ib("# Inbox\n\n- one\n");
        let theirs = ib(INBOX_BASE);

        let r = reconcile_inbox(&base, &ours, &theirs);
        assert_eq!(titles(&r.inbox), vec!["one"]);
    }

    /// An edit is a removal plus a capture, and reads correctly as one: the old
    /// text falls out on our side, the new text is new, and their untouched copy
    /// does not drag the original back.
    #[test]
    fn our_edit_does_not_resurrect_the_original() {
        let base = ib(INBOX_BASE);
        let ours = ib("# Inbox\n\n- one, edited\n- two\n");
        let theirs = ib(INBOX_BASE);

        let r = reconcile_inbox(&base, &ours, &theirs);
        assert_eq!(titles(&r.inbox), vec!["one, edited", "two"]);
    }

    #[test]
    fn their_edit_is_taken() {
        let base = ib(INBOX_BASE);
        let ours = ib(INBOX_BASE);
        let theirs = ib("# Inbox\n\n- one, theirs\n- two\n");

        let r = reconcile_inbox(&base, &ours, &theirs);
        assert_eq!(titles(&r.inbox), vec!["two", "one, theirs"]);
    }

    /// Both edited the same item. Keeping both is the deliberate answer: a
    /// duplicate in a capture list costs one triage keystroke, a dropped capture
    /// is a thought the user cannot get back.
    #[test]
    fn a_double_edit_keeps_both_rather_than_choosing() {
        let base = ib(INBOX_BASE);
        let ours = ib("# Inbox\n\n- one, ours\n- two\n");
        let theirs = ib("# Inbox\n\n- one, theirs\n- two\n");

        let r = reconcile_inbox(&base, &ours, &theirs);
        let t = titles(&r.inbox);
        assert!(t.contains(&"one, ours"), "{t:?}");
        assert!(t.contains(&"one, theirs"), "{t:?}");
    }

    /// Genuinely duplicated captures are counted, not collapsed — otherwise
    /// merging would silently delete one of two identical notes.
    #[test]
    fn identical_items_are_counted_not_deduplicated() {
        let base = ib("# Inbox\n\n- same\n");
        let ours = ib("# Inbox\n\n- same\n");
        let theirs = ib("# Inbox\n\n- same\n- same\n");

        let r = reconcile_inbox(&base, &ours, &theirs);
        assert_eq!(
            titles(&r.inbox),
            vec!["same", "same"],
            "their capture lands"
        );
    }

    /// Tags and body are part of an item's identity, so changing either is an
    /// edit rather than a coincidental match.
    #[test]
    fn tags_distinguish_two_items_with_the_same_title() {
        let base = ib("# Inbox\n\n- note #a\n");
        let ours = ib("# Inbox\n\n- note #a\n");
        let theirs = ib("# Inbox\n\n- note #b\n");

        let r = reconcile_inbox(&base, &ours, &theirs);
        assert_eq!(r.inbox.items.len(), 1);
        assert_eq!(r.inbox.items[0].tags, vec!["b".to_string()]);
    }

    /// Content frame carries but does not model survives a merge that drops the
    /// item it was anchored to. The same rule as `Inbox::take_item`: the run is
    /// re-anchored to whatever still stands above it, and never leaves the file
    /// because its neighbour did.
    #[test]
    fn a_stranded_run_survives_their_deletion_of_its_anchor() {
        let base = ib("# Inbox\n\n- one\n\nSTRANDED\n\n- two\n");
        let ours = base.clone();
        let theirs = ib("# Inbox\n\n- two\n");

        let r = reconcile_inbox(&base, &ours, &theirs);
        let out = crate::parse::serialize_inbox(&r.inbox);
        assert!(out.contains("STRANDED"), "{out}");
        assert!(!out.contains("- one"), "their delete still applies: {out}");
        // Still stranded rather than absorbed as the surviving item's body.
        let (reread, _) = crate::parse::parse_inbox(&out);
        assert_eq!(reread.items.len(), 1);
        assert_eq!(reread.items[0].body, None, "not body: {out}");
    }

    /// And when the merge keeps nothing of ours at all, it lands after the
    /// header — which is where it then sits.
    #[test]
    fn a_stranded_run_falls_back_to_the_header() {
        let base = ib("# Inbox\n\n- one\n\nSTRANDED\n");
        let ours = base.clone();
        let theirs = ib("# Inbox\n");

        let r = reconcile_inbox(&base, &ours, &theirs);
        let out = crate::parse::serialize_inbox(&r.inbox);
        assert!(out.contains("STRANDED"), "{out}");
    }

    #[test]
    fn merging_identical_inboxes_changes_nothing() {
        let base = ib(INBOX_BASE);
        let r = reconcile_inbox(&base, &base.clone(), &base.clone());
        assert_eq!(titles(&r.inbox), vec!["one", "two"]);
        assert!(!r.changed_anything());
    }

    #[test]
    fn an_inbox_we_did_not_touch_takes_their_side_wholesale() {
        let base = ib(INBOX_BASE);
        let theirs = ib("# Inbox\n\n- one\n- two\n- three\n");
        let r = reconcile_inbox(&base, &base.clone(), &theirs);
        assert_eq!(titles(&r.inbox), vec!["one", "two", "three"]);
    }

    #[test]
    fn a_task_only_we_have_is_kept() {
        let base = t(BASE);
        let ours = t(
            "# A\n\n## Backlog\n\n- [ ] `A-001` One\n- [ ] `A-002` Two\n- [ ] `A-009` Ours only\n\n## Done\n",
        );
        let theirs = t(BASE);

        let r = reconcile_track(&base, &ours, &theirs);
        assert!(serialize_track(&r.track).contains("Ours only"));
    }

    // -----------------------------------------------------------------------
    // The config

    /// The text around the tasks, merged.
    ///
    /// Every case here was silent loss before: `rebuild` cloned ours and refilled
    /// nothing but `Section.tasks`, so their side of any of this was read, never
    /// compared, and dropped — with `conflicts` empty and the caller told the
    /// merge was clean. Fixed cases rather than seeds, because they are the
    /// regression and a `.proptest-regressions` line cannot be one.
    mod surrounding_text {
        use super::*;

        /// The reported case: they repaired a heading frame does not model while
        /// we added a different one. Neither side may vanish without a word.
        #[test]
        fn a_heading_frame_does_not_model_is_not_ours_to_discard() {
            let base = t(BASE);
            let ours = t(&BASE.replace(
                "## Backlog",
                "## OPEN:\n\n- what happens to the reds?\n\n## Backlog",
            ));
            let theirs = t(&BASE.replace(
                "## Backlog",
                "## Notes\n\nThe `_rejected` bucket (was `_reds`) is now authoritative.\n\n## Backlog",
            ));

            let r = reconcile_track(&base, &ours, &theirs);
            let out = serialize_track(&r.track);

            assert!(out.contains("## OPEN:"), "ours is kept: {out}");
            assert_eq!(r.conflicts.len(), 1, "and theirs is not silently dropped");
            assert_eq!(
                r.conflicts[0].reason,
                ConflictReason::SurroundingTextDiverged
            );
            assert_eq!(r.conflicts[0].key, SURROUNDING_TEXT_KEY);
            assert!(
                r.conflicts[0].theirs.join("\n").contains("_rejected"),
                "their version has to reach the recovery log: {:?}",
                r.conflicts[0].theirs
            );
        }

        /// Only they touched it, so it is theirs — the same rule a task gets.
        #[test]
        fn their_change_is_taken_when_we_did_not_touch_it() {
            let base = t(BASE);
            let theirs = t(&BASE.replace(
                "## Backlog",
                "## Notes\n\nThe `_rejected` bucket is authoritative.\n\n## Backlog",
            ));

            let r = reconcile_track(&base, &base, &theirs);
            let out = serialize_track(&r.track);

            assert!(out.contains("_rejected"), "{out}");
            assert!(r.conflicts.is_empty(), "{:?}", r.conflicts);
            assert!(
                r.took_their_shell,
                "and the caller is told, so it can say so"
            );
        }

        /// The title line and the description live in a literal block, so they
        /// went the same way and come back the same way.
        #[test]
        fn a_title_and_a_description_are_content_too() {
            let base = t("# A\n\n> the a track\n\n## Backlog\n\n- [ ] `A-001` One\n");
            let theirs = t("# Alpha\n\n> the alpha track\n\n## Backlog\n\n- [ ] `A-001` One\n");

            let r = reconcile_track(&base, &base, &theirs);
            assert_eq!(r.track.title, "Alpha");
            assert_eq!(r.track.description.as_deref(), Some("the alpha track"));
        }

        /// A note under the last task is below every section, so it is trailing
        /// literal content, and it was going missing too.
        #[test]
        fn text_below_the_last_section_survives() {
            let base = t(BASE);
            let theirs = t(&format!("{BASE}\n<!-- generated by upstream tooling -->\n"));

            let r = reconcile_track(&base, &base, &theirs);
            assert!(
                serialize_track(&r.track).contains("upstream tooling"),
                "{}",
                serialize_track(&r.track)
            );
        }

        /// We changed it, they did not: ours stands, and nothing is reported.
        #[test]
        fn our_change_stands_over_an_untouched_side() {
            let base = t(BASE);
            let ours = t(&BASE.replace("# A", "# Alpha"));

            let r = reconcile_track(&base, &ours, &base);
            assert_eq!(r.track.title, "Alpha");
            assert!(!r.took_their_shell);
            assert!(r.conflicts.is_empty(), "{:?}", r.conflicts);
        }

        /// **The trap this rule has to survive.** Adding the first task under a
        /// bare `## Done` pulls the blank line beneath the header into that
        /// section's `header_lines` — so the shell text changes on both sides
        /// whenever two writers each add a task, and comparing it verbatim would
        /// conflict them for doing the one thing the merge exists to allow.
        #[test]
        fn two_writers_adding_tasks_have_not_touched_the_text() {
            let base = t(BASE);
            let ours = t(
                "# A\n\n## Backlog\n\n- [ ] `A-001` One\n- [ ] `A-002` Two\n\n## Done\n\n- [x] `A-004` Ours\n",
            );
            let theirs = t(
                "# A\n\n## Backlog\n\n- [ ] `A-001` One\n- [ ] `A-002` Two\n\n## Done\n\n- [x] `A-005` Theirs\n",
            );

            let r = reconcile_track(&base, &ours, &theirs);
            let out = serialize_track(&r.track);

            assert!(r.conflicts.is_empty(), "{:?}: {out}", r.conflicts);
            assert!(out.contains("A-004"), "{out}");
            assert!(out.contains("A-005"), "{out}");
        }

        /// The line ending belongs to the file being written, not to whichever
        /// side won the text inside it.
        #[test]
        fn a_crlf_track_comes_out_crlf_even_when_their_text_wins() {
            let base = t(&BASE.replace('\n', "\r\n"));
            let theirs = t(&BASE.replace("# A", "# Alpha").replace('\n', "\r\n"));
            let ours = base.clone();

            let r = reconcile_track(&base, &ours, &theirs);
            assert_eq!(r.track.eol, crate::parse::LineEnding::Crlf);
            assert!(serialize_track(&r.track).contains("\r\n"));
        }
    }

    /// A title-ambiguous task that exists **only on their side** used to fall
    /// out of the merge entirely: the arm ran `if let Some(o) = o`, so with
    /// nothing of ours there was nothing to push and no conflict to say so.
    /// There is no pairing to get wrong when only one side has it.
    #[test]
    fn an_ambiguous_title_only_they_have_is_taken_not_dropped() {
        let base = t("# A\n\n## Backlog\n\n- [ ] `A-001` One\n");
        let ours = base.clone();
        let theirs =
            t("# A\n\n## Backlog\n\n- [ ] `A-001` One\n- [ ] Fix it\n\n## Done\n\n- [x] Fix it\n");

        let r = reconcile_track(&base, &ours, &theirs);
        let out = serialize_track(&r.track);
        assert!(out.contains("Fix it"), "their task must survive: {out}");
    }

    /// The inbox never sets a side aside, and its header was the one place that
    /// could: the losing side's lines went nowhere at all. Multiset arithmetic
    /// is what its items get, and now what it gets.
    #[test]
    fn an_inbox_header_line_only_they_added_is_carried() {
        let base = crate::parse::parse_inbox("# Inbox\n\n- a\n").0;
        let ours = crate::parse::parse_inbox("# Inbox\n> ours\n\n- a\n").0;
        let theirs = crate::parse::parse_inbox("# Inbox\n> theirs\n\n- a\n").0;

        let r = reconcile_inbox(&base, &ours, &theirs);
        let out = crate::parse::serialize_inbox(&r.inbox);
        assert!(out.contains("> ours"), "{out}");
        assert!(out.contains("> theirs"), "{out}");
    }

    mod config {
        use super::*;

        const CFG: &str = r#"# Frame project configuration

[project]
name = "test"

[agent]
cc_focus = ""                # which track `fr ready --cc` looks at

# Tracks
# ------
# Each entry defines a workstream.

[[tracks]]
id = "api"
name = "API"
state = "active"
file = "tracks/api.md"

[[tracks]]
id = "ui"
name = "UI"
state = "active"
file = "tracks/ui.md"

[ids.prefixes]
api = "API"
ui = "UI"
"#;

        fn cfg(text: &str) -> (ProjectConfig, toml_edit::DocumentMut) {
            (toml::from_str(text).unwrap(), text.parse().unwrap())
        }

        /// Merge `ours` (as TOML) into `theirs` (as TOML) over `base`, and
        /// return what the document says afterwards, both ways.
        fn merge(
            base: &str,
            ours: &str,
            theirs: &str,
        ) -> (ReconciledConfig, String, ProjectConfig) {
            let (base, _) = cfg(base);
            let (ours, _) = cfg(ours);
            let (theirs, mut doc) = cfg(theirs);
            let r = reconcile_config(&base, &ours, &theirs, &mut doc);
            let text = doc.to_string();
            let parsed = toml::from_str(&text).unwrap();
            (r, text, parsed)
        }

        fn ids(c: &ProjectConfig) -> Vec<&str> {
            c.tracks.iter().map(|t| t.id.as_str()).collect()
        }

        fn with_track(text: &str, id: &str, name: &str) -> String {
            format!(
                "{text}\n[[tracks]]\nid = {id:?}\nname = {name:?}\nstate = \"active\"\nfile = \"tracks/{id}.md\"\n"
            )
        }

        /// D1, at the merge. A track another process added while we were not
        /// looking survives our unrelated config write, and comes back out of
        /// the document so the session can adopt it.
        #[test]
        fn a_track_only_they_added_survives_our_write() {
            let theirs = with_track(CFG, "docs", "Docs");
            let ours = CFG.replace(r#"name = "UI""#, r#"name = "Interface""#);
            let (r, _, merged) = merge(CFG, &ours, &theirs);

            assert_eq!(ids(&merged), vec!["api", "ui", "docs"]);
            assert_eq!(merged.tracks[1].name, "Interface");
            assert_eq!(r.took_theirs, 1);
            assert!(r.conflicts.is_empty());
        }

        /// D2. The file is a document a person reads, and a merge is not a
        /// licence to rewrite it.
        #[test]
        fn comments_and_unmodelled_keys_survive_a_merge() {
            let base = format!("{CFG}\n[experimental]\nnot_in_the_struct = true\n");
            let ours = with_track(&base, "docs", "Docs");
            let (_, text, _) = merge(&base, &ours, &base);

            assert!(text.contains("# Frame project configuration"));
            assert!(text.contains("# Each entry defines a workstream."));
            assert!(text.contains("# which track `fr ready --cc` looks at"));
            assert!(text.contains("not_in_the_struct = true"));
            assert!(text.contains(r#"id = "docs""#));
        }

        #[test]
        fn our_add_and_our_removal_both_apply() {
            let ours = with_track(CFG, "docs", "Docs").replace(
                "[[tracks]]\nid = \"ui\"\nname = \"UI\"\nstate = \"active\"\nfile = \"tracks/ui.md\"\n",
                "",
            );
            let (r, _, merged) = merge(CFG, &ours, CFG);
            assert_eq!(ids(&merged), vec!["api", "docs"]);
            assert!(r.conflicts.is_empty());
        }

        /// Ours wins, reversed from the first draft of the design: by the time
        /// the merge runs, `tracks/docs.md` is ours, and a row that disagreed
        /// with the file would be the worst of both.
        #[test]
        fn both_added_the_same_id_keeps_ours() {
            let ours = with_track(CFG, "docs", "Our Docs");
            let theirs = with_track(CFG, "docs", "Their Docs");
            let (r, _, merged) = merge(CFG, &ours, &theirs);

            assert_eq!(merged.tracks[2].name, "Our Docs");
            assert_eq!(r.conflicts.len(), 1);
            assert_eq!(r.conflicts[0].reason, ConfigConflictReason::BothAdded);
            assert!(r.conflicts[0].set_aside.contains("Their Docs"));
            assert_eq!(r.rejected().count(), 0);
        }

        /// The one case where our edit is the loser, and the one the status
        /// line has to report differently.
        #[test]
        fn we_renamed_a_track_they_removed_and_ours_is_the_loser() {
            let ours = CFG.replace(r#"name = "UI""#, r#"name = "Interface""#);
            let theirs = CFG.replace(
                "[[tracks]]\nid = \"ui\"\nname = \"UI\"\nstate = \"active\"\nfile = \"tracks/ui.md\"\n",
                "",
            );
            let (r, _, merged) = merge(CFG, &ours, &theirs);

            assert_eq!(ids(&merged), vec!["api"]);
            assert_eq!(r.rejected().count(), 1);
            assert_eq!(
                r.conflicts[0].reason,
                ConfigConflictReason::EditedAndRemoved
            );
            assert!(r.conflicts[0].set_aside.contains("Interface"));
        }

        /// We removed it under the lock, having archived or unlinked its file
        /// in the same operation. A row kept alive here points at nothing.
        #[test]
        fn we_removed_a_track_they_edited_and_the_removal_stands() {
            let ours = CFG.replace(
                "[[tracks]]\nid = \"ui\"\nname = \"UI\"\nstate = \"active\"\nfile = \"tracks/ui.md\"\n",
                "",
            );
            let theirs = CFG.replace(r#"name = "UI""#, r#"name = "Theirs""#);
            let (r, _, merged) = merge(CFG, &ours, &theirs);

            assert_eq!(ids(&merged), vec!["api"]);
            assert_eq!(
                r.conflicts[0].reason,
                ConfigConflictReason::RemovedAndEdited
            );
            assert!(r.conflicts[0].set_aside.contains("Theirs"));
            assert_eq!(r.rejected().count(), 0);
        }

        /// The point of merging field by field rather than row by row.
        #[test]
        fn we_renamed_and_they_shelved_the_same_track() {
            let ours = CFG.replace(r#"name = "UI""#, r#"name = "Interface""#);
            let theirs = CFG.replace(
                "id = \"ui\"\nname = \"UI\"\nstate = \"active\"",
                "id = \"ui\"\nname = \"UI\"\nstate = \"shelved\"",
            );
            let (r, _, merged) = merge(CFG, &ours, &theirs);

            assert_eq!(merged.tracks[1].name, "Interface");
            assert_eq!(merged.tracks[1].state, "shelved");
            assert!(r.conflicts.is_empty());
            assert_eq!(r.took_theirs, 1);
        }

        /// Set one track's `state` in a config's TOML text, leaving every other
        /// track's alone.
        fn with_state(text: &str, id: &str, state: &str) -> String {
            let block = text
                .find(&format!("id = {id:?}\n"))
                .expect("the track is in the config");
            let line = block
                + text[block..]
                    .find("state = ")
                    .expect("the track has a state line");
            let end = line + text[line..].find('\n').expect("the line ends");
            format!("{}state = {state:?}{}", &text[..line], &text[end..])
        }

        /// **A state that moved the file wins over one that did not.**
        ///
        /// We shelved a track — a config-only change — while another process
        /// archived it, which moved `tracks/ui.md` into `archive/_tracks/`
        /// under the lock. Keeping our `shelved` would leave the row naming a
        /// file that is not there, and `load_project` skips a configured track
        /// whose file is missing: the track and every task in it would leave
        /// the project, which is worse than either writer asked for.
        ///
        /// Found by P8 in eight events
        /// (`a_shelve_that_did_not_see_the_archive_does_not_undo_it`), and the
        /// same doctrine `RemovedAndEdited` and `EditedAndRemoved` already
        /// follow: a row is a pointer, so the side that moved the content
        /// decides what it points at.
        #[test]
        fn their_archive_beats_our_shelve() {
            let ours = with_state(CFG, "ui", "shelved");
            let theirs = with_state(CFG, "ui", "archived");
            let (r, _, merged) = merge(CFG, &ours, &theirs);

            assert_eq!(merged.tracks[1].state, "archived");
            assert_eq!(r.conflicts.len(), 1);
            assert_eq!(
                r.conflicts[0].reason,
                ConfigConflictReason::EditedAndMoved,
                "ours is the version set aside, so the status line has to say so"
            );
            assert!(r.conflicts[0].set_aside.contains("shelved"));
            assert!(r.conflicts[0].reason.ours_lost());
        }

        /// **The rule is not "archived wins".** Reverse the sides and ours
        /// stands: we are the ones who archived, so we are the ones who moved
        /// `tracks/ui.md` while holding the lock, and their `shelved` is the
        /// value that would leave the row pointing at nothing.
        ///
        /// A merge that simply preferred the word `archived` would pass the
        /// test above and strand the row here.
        #[test]
        fn our_archive_beats_their_shelve() {
            let ours = with_state(CFG, "ui", "archived");
            let theirs = with_state(CFG, "ui", "shelved");
            let (r, _, merged) = merge(CFG, &ours, &theirs);

            assert_eq!(merged.tracks[1].state, "archived");
            assert_eq!(r.conflicts[0].reason, ConfigConflictReason::BothEdited);
            assert!(r.conflicts[0].set_aside.contains("shelved"));
        }

        /// When **both** sides moved the file there is nothing better to do
        /// than the ordinary rule, and saying so is the point: we unarchived to
        /// `active`, they unarchived to `shelved`, and whichever rename landed
        /// second is what is on disk. Ours stands, the conflict is recorded,
        /// and `fr check` is what reconciles a row with a file after that.
        #[test]
        fn both_crossing_the_archive_boundary_keeps_ours() {
            let base = with_state(CFG, "ui", "archived");
            let ours = with_state(CFG, "ui", "active");
            let theirs = with_state(CFG, "ui", "shelved");
            let (r, _, merged) = merge(&base, &ours, &theirs);

            assert_eq!(merged.tracks[1].state, "active");
            assert_eq!(r.conflicts[0].reason, ConfigConflictReason::BothEdited);
        }

        #[test]
        fn both_renamed_the_same_track_keeps_ours() {
            let ours = CFG.replace(r#"name = "UI""#, r#"name = "Ours""#);
            let theirs = CFG.replace(r#"name = "UI""#, r#"name = "Theirs""#);
            let (r, _, merged) = merge(CFG, &ours, &theirs);

            assert_eq!(merged.tracks[1].name, "Ours");
            assert_eq!(r.conflicts[0].reason, ConfigConflictReason::BothEdited);
            assert!(r.conflicts[0].set_aside.contains("Theirs"));
        }

        #[test]
        fn a_reorder_we_made_is_applied_and_their_new_track_is_kept() {
            let ours = CFG
                .replace(
                    "[[tracks]]\nid = \"api\"\nname = \"API\"\nstate = \"active\"\nfile = \"tracks/api.md\"\n\n",
                    "",
                )
                .replace(
                    "[ids.prefixes]",
                    "[[tracks]]\nid = \"api\"\nname = \"API\"\nstate = \"active\"\nfile = \"tracks/api.md\"\n\n[ids.prefixes]",
                );
            assert_eq!(ids(&cfg(&ours).0), vec!["ui", "api"]);

            let theirs = with_track(CFG, "docs", "Docs");
            let (_, _, merged) = merge(CFG, &ours, &theirs);
            assert_eq!(ids(&merged), vec!["ui", "api", "docs"]);
        }

        /// A shelve in the TUI must not silently undo another process's
        /// `fr track mv` — which is what rewriting the order unconditionally
        /// would do, since our sequence is the stale one.
        #[test]
        fn a_reorder_only_they_made_is_left_alone() {
            let ours = CFG.replace(
                r#"state = "active"
file = "tracks/ui.md""#,
                r#"state = "shelved"
file = "tracks/ui.md""#,
            );
            let theirs = CFG
                .replace(
                    "[[tracks]]\nid = \"api\"\nname = \"API\"\nstate = \"active\"\nfile = \"tracks/api.md\"\n\n",
                    "",
                )
                .replace(
                    "[ids.prefixes]",
                    "[[tracks]]\nid = \"api\"\nname = \"API\"\nstate = \"active\"\nfile = \"tracks/api.md\"\n\n[ids.prefixes]",
                );
            let (_, _, merged) = merge(CFG, &ours, &theirs);

            assert_eq!(ids(&merged), vec!["ui", "api"]);
            assert_eq!(merged.tracks[0].state, "shelved");
        }

        #[test]
        fn prefixes_merge_by_key() {
            let ours = CFG.replace("api = \"API\"", "api = \"AP\"");
            let theirs = format!("{CFG}docs = \"DOC\"\n");
            let (r, _, merged) = merge(CFG, &ours, &theirs);

            assert_eq!(merged.ids.prefixes.get("api").unwrap(), "AP");
            assert_eq!(merged.ids.prefixes.get("docs").unwrap(), "DOC");
            assert!(r.conflicts.is_empty());
        }

        #[test]
        fn a_tag_colour_only_they_set_survives() {
            let theirs = format!("{CFG}\n[ui.tag_colors]\nbug = \"#FF4444\"\n");
            let ours = CFG.replace(r#"name = "UI""#, r#"name = "Interface""#);
            let (_, _, merged) = merge(CFG, &ours, &theirs);

            assert_eq!(merged.ui.tag_colors.get("bug").unwrap(), "#FF4444");
            assert_eq!(merged.tracks[1].name, "Interface");
        }

        #[test]
        fn cc_focus_is_ours_when_we_changed_it_and_theirs_when_we_did_not() {
            let ours = CFG.replace(r#"cc_focus = """#, r#"cc_focus = "api""#);
            let (_, _, merged) = merge(CFG, &ours, CFG);
            assert_eq!(merged.agent.cc_focus.as_deref(), Some("api"));

            let theirs = CFG.replace(r#"cc_focus = """#, r#"cc_focus = "ui""#);
            let (r, _, merged) = merge(CFG, CFG, &theirs);
            assert_eq!(merged.agent.cc_focus.as_deref(), Some("ui"));
            assert_eq!(r.took_theirs, 1);
        }

        /// Nobody wrote anything: the document must come back byte for byte.
        #[test]
        fn an_empty_delta_changes_nothing() {
            let (r, text, _) = merge(CFG, CFG, CFG);
            assert_eq!(text, CFG);
            assert_eq!(r.took_theirs, 0);
            assert!(r.conflicts.is_empty());
        }
    }
}
