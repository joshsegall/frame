mod init;
pub use init::cmd_init;
mod merge;
pub use merge::{cmd_merge, cmd_merge_resolve};
mod git;
pub use git::cmd_git;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use regex::Regex;

/// Global override for project directory (set by -C flag)
static PROJECT_DIR_OVERRIDE: Mutex<Option<PathBuf>> = Mutex::new(None);

use crate::cli::commands::*;
use crate::cli::output::*;
use crate::io::actors;
use crate::io::config_io;
use crate::io::dryrun;
use crate::io::lock::FileLock;
use crate::io::project_io::{self, ProjectError};
use crate::io::registry;
use crate::model::inbox::Inbox;
use crate::model::project::Project;
use crate::model::task::{Metadata, Task, TaskState};
use crate::model::track::{Track, TrackNode};
use crate::ops::ids::Mint;
use crate::ops::task_ops::PathField;
use crate::ops::{
    actor_merge, check, clean, deps, fix, import, inbox_ops, refs, search, task_ops, track_ops,
};

// ---------------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------------

pub fn dispatch(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
    let json = cli.json;

    set_project_dir_override(cli.project_dir.as_deref())?;

    let result = dispatch_command(cli.command, json);

    // One trailer for every command, printed here rather than by each handler:
    // the handler's own output already says what the command would have done,
    // and this says only that it did not happen. Not on the `--json` path, where
    // the same two facts are fields in the document. Not after an error either —
    // a failed command has nothing to preview.
    if result.is_ok() && !json && dryrun::is_active() {
        print_dry_run_trailer();
    }
    result
}

fn dispatch_command(
    command: Option<Commands>,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    match command {
        None => {
            eprintln!("TUI not yet implemented. Use a subcommand (try `fr --help`).");
            Ok(())
        }
        Some(cmd) => match cmd {
            // Init is handled in main.rs before project discovery
            Commands::Init(args) => cmd_init(args, json),

            // `--resolve` writes to the project, so it takes the normal path.
            // The driver form never arrives here: `main.rs` matches it before
            // `dispatch` is reached, because it owns its exit status — and
            // because it must be handed the global flags directly rather than
            // through a path that has already discovered and registered a
            // project. Calling it here would be a second, differently-wired
            // entry point to the same driver, which is worth an error rather
            // than a duplicate.
            Commands::Merge(args) => {
                if args.resolve.is_empty() {
                    return Err("fr merge: the driver form is dispatched in main.rs".into());
                }
                cmd_merge_resolve(&args.resolve, json, args.dry_run)?;
                Ok(())
            }

            // Repo configuration, not project content
            Commands::Git(args) => cmd_git(args, json),
            Commands::Layout(args) => cmd_layout(args, json),

            // Project registry (doesn't require a project context)
            Commands::Projects(args) => cmd_projects(args, json),

            // Actor token management
            Commands::Actor(args) => cmd_actor(args, json),

            // Read commands
            Commands::List(args) => cmd_list(args, json),
            Commands::Show(args) => cmd_show(args, json),
            Commands::Ready(args) => cmd_ready(args, json),
            Commands::Blocked => cmd_blocked(json),
            Commands::Search(args) => cmd_search(args, json),
            Commands::Inbox(args) => {
                if args.text.is_some() {
                    cmd_inbox_add(args, json)
                } else {
                    cmd_inbox_list(json)
                }
            }
            Commands::Tracks => cmd_tracks(json),
            Commands::Stats(args) => cmd_stats(args, json),
            Commands::Recent(args) => cmd_recent(args, json),
            Commands::Deps(args) => cmd_deps(args, json),
            Commands::Check(args) => cmd_check(args, json),
            Commands::Info => cmd_info(json),

            // Write commands
            Commands::Add(args) => cmd_add(args, json),
            Commands::Push(args) => cmd_push(args, json),
            Commands::Sub(args) => cmd_sub(args, json),
            Commands::State(args) => cmd_state(args, json),
            Commands::Start(args) => cmd_start(args, json),
            Commands::Done(args) => cmd_done(args, json),
            Commands::Tag(args) => cmd_tag(args, json),
            Commands::Dep(args) => cmd_dep(args, json),
            Commands::Note(args) => cmd_note(args, json),
            Commands::Ref(args) => cmd_ref(args, json),
            Commands::Spec(args) => cmd_spec(args, json),
            Commands::Title(args) => cmd_title(args, json),
            Commands::Edit(args) => cmd_edit(args, json),
            Commands::Mv(args) => cmd_mv(args, json),
            Commands::Triage(args) => cmd_triage(args, json),

            // Track management
            Commands::Track(args) => cmd_track(args, json),

            // Maintenance
            Commands::Clean(args) => cmd_clean(args, json),
            Commands::Import(args) => cmd_import(args, json),
            Commands::Delete(args) => cmd_delete(args, json),

            // Recovery
            Commands::Recovery(args) => cmd_recovery(args, json),
        },
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn load_project_cwd() -> Result<Project, ProjectError> {
    load_project_at(&discover_project_root()?)
}

/// Load and register a project whose root is already known.
///
/// Split out so [`lock_and_load`] can discover the root, take the lock, and
/// only then read the files.
fn load_project_at(root: &Path) -> Result<Project, ProjectError> {
    let project = project_io::load_project(root)?;

    // Auto-register and touch CLI timestamp.
    //
    // Skipped under `--dry-run`, and skipped here rather than left to the write
    // barrier, so it stays out of the "would change" list. This touch is not an
    // effect of the command being previewed — *every* command makes it, `fr list`
    // included — so naming the global registry in the preview of an `fr mv` would
    // put the same irrelevant line at the top of every preview frame prints, and
    // teach people to stop reading the list. `fr projects add` registers through
    // its own call, which does report.
    if !dryrun::is_active() {
        registry::register_project(
            &project.config.project.name,
            &project.root,
            registry::Registration::Automatic,
        );
        registry::touch_cli(&project.root);
    }

    Ok(project)
}

/// Arm the `-C` override for this run, resolving it to an absolute path.
///
/// Called from [`dispatch`], and separately from `main` for `fr init`, which
/// runs before project discovery and so does not go through dispatch at all.
/// Canonicalizing here is also what makes `-C` at a path that does not exist an
/// error rather than a project created somewhere else.
pub fn set_project_dir_override(dir: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(dir) = dir {
        let abs = std::fs::canonicalize(dir)
            .map_err(|e| format!("cannot resolve -C path '{}': {}", dir, e))?;
        PROJECT_DIR_OVERRIDE.lock().unwrap().replace(abs);
    }
    Ok(())
}

/// The absolute `-C` path, if one was given.
fn project_dir_override() -> Option<PathBuf> {
    PROJECT_DIR_OVERRIDE.lock().unwrap().clone()
}

/// The project root, without loading or registering the project.
///
/// For commands that operate on a project's *surroundings* rather than its
/// contents — `fr git setup` configures a repo, and has to keep working when a
/// track file will not parse.
///
/// `-C` resolves exactly and the working directory resolves upward, which is
/// not an inconsistency: a directory you are standing in is where you started
/// looking, and a directory you named is what you meant. See
/// [`project_io::project_at`].
fn discover_project_root() -> Result<PathBuf, ProjectError> {
    match project_dir_override() {
        Some(dir) => project_io::project_at(&dir),
        None => {
            let cwd = std::env::current_dir().map_err(ProjectError::IoError)?;
            project_io::discover_project(&cwd)
        }
    }
}

/// Find the track config and prefix for a given track ID.
fn track_prefix<'a>(project: &'a Project, track_id: &str) -> Option<&'a str> {
    project
        .config
        .ids
        .prefixes
        .get(track_id)
        .map(|s| s.as_str())
}

/// Find a mutable track reference by ID in the project.
fn find_track_mut<'a>(project: &'a mut Project, track_id: &str) -> Option<&'a mut Track> {
    project
        .tracks
        .iter_mut()
        .find(|(id, _)| id == track_id)
        .map(|(_, track)| track)
}

/// Find an immutable track reference by ID.
fn find_track<'a>(project: &'a Project, track_id: &str) -> Option<&'a Track> {
    project
        .tracks
        .iter()
        .find(|(id, _)| id == track_id)
        .map(|(_, track)| track)
}

/// Return the configured state of a track ("active"/"shelved"/"archived"), if
/// the track exists in config.
fn track_state<'a>(project: &'a Project, track_id: &str) -> Option<&'a str> {
    project
        .config
        .tracks
        .iter()
        .find(|tc| tc.id == track_id)
        .map(|tc| tc.state.as_str())
}

/// Reject an operation that would add a task to a shelved track. A shelved
/// track is preserved for later, not receiving new work, so adding to it is
/// almost always a mistake (often a stale `--track` argument).
fn reject_add_to_shelved(
    project: &Project,
    track_id: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    match track_state(project, track_id) {
        Some(state) if !track_ops::accepts_new_tasks(state) => Err(format!(
            "track '{track_id}' is {state} and does not accept new tasks; \
             activate it first with `fr track activate {track_id}`"
        )
        .into()),
        _ => Ok(()),
    }
}

/// Get the file path for a track from config.
fn track_file<'a>(project: &'a Project, track_id: &str) -> Option<&'a str> {
    project
        .config
        .tracks
        .iter()
        .find(|tc| tc.id == track_id)
        .map(|tc| tc.file.as_str())
}

/// Save a track back to disk.
fn save_track(project: &Project, track_id: &str) -> Result<(), ProjectError> {
    let file = track_file(project, track_id).ok_or(ProjectError::NotAProject)?;
    let track = find_track(project, track_id).ok_or(ProjectError::NotAProject)?;
    project_io::save_track(&project.frame_dir, file, track)
}

/// Check if a task has unresolved (non-done) deps
fn has_unresolved_deps(task: &Task, project: &Project) -> bool {
    for m in &task.metadata {
        if let Metadata::Dep(deps) = m {
            for dep_id in deps {
                // Find the dep task and check if it's done
                for (_, track) in &project.tracks {
                    if let Some(dep_task) = task_ops::find_task_in_track(track, dep_id)
                        && dep_task.state != TaskState::Done
                    {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Find which track a task ID belongs to
fn find_task_track<'a>(project: &'a Project, task_id: &str) -> Option<&'a str> {
    for (track_id, track) in &project.tracks {
        if task_ops::find_task_in_track(track, task_id).is_some() {
            return Some(track_id.as_str());
        }
    }
    None
}

/// Get all done tasks with resolved dates across all tracks, sorted by date (newest first)
fn collect_recent_tasks(project: &Project) -> Vec<(String, &Task)> {
    let mut tasks = Vec::new();
    for (track_id, track) in &project.tracks {
        for node in &track.nodes {
            if let TrackNode::Section {
                tasks: section_tasks,
                ..
            } = node
            {
                collect_done_tasks(section_tasks, track_id, &mut tasks);
            }
        }
    }
    // Sort by resolved date, newest first
    tasks.sort_by(|a, b| {
        let date_a = resolved_date(a.1);
        let date_b = resolved_date(b.1);
        date_b.cmp(&date_a)
    });
    tasks
}

fn collect_done_tasks<'a>(tasks: &'a [Task], track_id: &str, result: &mut Vec<(String, &'a Task)>) {
    for task in tasks {
        if task.state == TaskState::Done {
            result.push((track_id.to_string(), task));
        }
        collect_done_tasks(&task.subtasks, track_id, result);
    }
}

fn resolved_date(task: &Task) -> String {
    for m in &task.metadata {
        if let Metadata::Resolved(d) = m {
            return d.clone();
        }
    }
    String::new()
}

// ---------------------------------------------------------------------------
// Read command handlers
// ---------------------------------------------------------------------------

fn cmd_list(args: ListArgs, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let project = load_project_cwd()?;
    let state_filter = args
        .state
        .as_deref()
        .map(parse_task_state)
        .transpose()
        .map_err(Box::<dyn std::error::Error>::from)?;
    let tag_filter = args.tag.as_deref();

    // Both surfaces walk the same tracks, in the same order, with the same
    // tasks selected from each. Only the rendering below differs.
    let listed: Vec<(&String, &Track)> = project
        .tracks
        .iter()
        .filter(|(track_id, _)| track_is_listed(&project, track_id, &args))
        .map(|(track_id, track)| (track_id, track))
        .collect();

    if json {
        let results: Vec<TaskListJson> = listed
            .iter()
            .map(|(track_id, track)| TaskListJson {
                track: (*track_id).clone(),
                tasks: select_tasks(track, state_filter, tag_filter)
                    .all()
                    .map(task_to_json)
                    .collect(),
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&results)?);
    } else {
        for (i, (track_id, track)) in listed.iter().enumerate() {
            if i > 0 {
                println!();
            }
            let tasks = select_tasks(track, state_filter, tag_filter);
            for line in format_track_listing(track_id, track, &tasks) {
                println!("{}", line);
            }
        }
    }
    Ok(())
}

/// Whether `fr list` shows this track: the one named by the positional
/// argument, or — with no argument and without `--all` — every active track.
fn track_is_listed(project: &Project, track_id: &str, args: &ListArgs) -> bool {
    match args.track {
        Some(ref only) => track_id == only,
        None => {
            args.all
                || project
                    .config
                    .tracks
                    .iter()
                    .any(|tc| tc.id == track_id && tc.state == "active")
        }
    }
}

/// `fr show ID`, resolving live tracks first and archives second.
///
/// **A live track wins over an archive holding the same id.** An interrupted
/// `fr clean` leaves the task in both, and the live copy is the one every other
/// command acts on — showing the archived one would describe a record no write
/// can reach. `fr check` reports the pair as `IdReissuedAfterArchive`.
///
/// Archives are read only when the live walk misses, so the common path costs
/// what it always did: the project is already in memory, the archive files are
/// not.
fn cmd_show(args: ShowArgs, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let project = load_project_cwd()?;

    for (_, track) in &project.tracks {
        if let Some(task) = task_ops::find_task_in_track(track, &args.id) {
            let ancestors: Vec<&Task> = collect_ancestor_ids(&args.id)
                .iter()
                .filter_map(|aid| task_ops::find_task_in_track(track, aid))
                .collect();
            return print_task_detail(&args, json, task, &ancestors, None);
        }
    }

    // `fr clean` moves a done task out of its track, and `fr track archive`
    // moves a whole track; either way the task is still in the project and
    // `fr show` reads it (as the TUI's read-only archived view does). Not
    // finding it here was the bug.
    if !args.no_archive {
        for list in project_io::archived_task_lists(&project.frame_dir) {
            if let Some(task) = find_task_by_id(&list.tasks, &args.id) {
                let origin = ArchivedIn::new(&list.track_id, &list.file);
                let ancestors: Vec<&Task> = collect_ancestor_ids(&args.id)
                    .iter()
                    .filter_map(|aid| find_task_by_id(&list.tasks, aid))
                    .collect();
                return print_task_detail(&args, json, task, &ancestors, Some(&origin));
            }
        }
    }

    Err(format!("task not found: {}", args.id).into())
}

/// Render one resolved task, live or archived, in whichever surface was asked
/// for. One function because the archive path must print what the live path
/// prints — plus the `archived:` line, which is the only difference between them.
///
/// `ancestors` are resolved by the caller, against the same container the task
/// came out of.
fn print_task_detail(
    args: &ShowArgs,
    json: bool,
    task: &Task,
    ancestors: &[&Task],
    archived: Option<&ArchivedIn>,
) -> Result<(), Box<dyn std::error::Error>> {
    // In the external notes layout, where the note is kept: the second file a
    // reader of this task may want to open.
    let note_file = discover_project_root()
        .ok()
        .and_then(|root| crate::io::notes::bucket_for(&root.join("frame"), task))
        .map(|rel| format!("frame/{rel}"));
    if json {
        let mut tj = task_to_json(task);
        tj.archived = archived.cloned();
        tj.note_file = note_file;
        // JSON always includes ancestors
        tj.ancestors = ancestors.iter().map(|a| task_to_json(a)).collect();
        println!("{}", serde_json::to_string_pretty(&tj)?);
    } else {
        let mut lines = if args.context {
            format_task_detail_with_context(ancestors, task, archived)
        } else {
            format_task_detail(task, archived)
        };
        if let Some(f) = note_file {
            // Under the task's own fields, above its subtasks.
            let at = lines
                .iter()
                .rposition(|l| l.trim() == "subtasks:")
                .map(|i| i.saturating_sub(1))
                .unwrap_or(lines.len());
            lines.insert(at, format!("note file: {f}"));
        }
        for line in lines {
            println!("{}", line);
        }
    }
    Ok(())
}

/// `task not found: ID` — and, when an archive holds that id, where it is.
///
/// A write command cannot act on an archived task and this does not pretend
/// otherwise; it answers the question the bare message provoked, which is "but I
/// can see it in the file". The archives are read only on the error path, so a
/// command that succeeds never pays for this.
fn task_not_found(frame_dir: &Path, id: &str) -> String {
    for list in project_io::archived_task_lists(frame_dir) {
        if find_task_by_id(&list.tasks, id).is_some() {
            return format!(
                "task not found: {id} (archived in {}, frame/{}; read it with `fr show {id}`)",
                list.track_id, list.file
            );
        }
    }
    format!("task not found: {}", id)
}

/// Collect ancestor task IDs from a dotted ID, root-first.
/// e.g. "FOO-001.1.2" → ["FOO-001", "FOO-001.1"]
fn collect_ancestor_ids(task_id: &str) -> Vec<String> {
    let mut ancestors = Vec::new();
    let mut id = task_id.to_string();
    while let Some(dot_pos) = id.rfind('.') {
        id = id[..dot_pos].to_string();
        ancestors.push(id.clone());
    }
    ancestors.reverse();
    ancestors
}

fn cmd_ready(args: ReadyArgs, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let project = load_project_cwd()?;
    let mut ready_tasks: Vec<(String, &Task)> = Vec::new();

    let target_tracks: Vec<&str> = if args.cc {
        // cc mode: all active tracks, focus track first
        let mut tracks: Vec<&str> = Vec::new();
        if let Some(ref focus) = project.config.agent.cc_focus {
            tracks.push(focus.as_str());
        }
        for tc in &project.config.tracks {
            if tc.state == "active" && project.config.agent.cc_focus.as_deref() != Some(&tc.id) {
                tracks.push(tc.id.as_str());
            }
        }
        tracks
    } else if let Some(ref track_id) = args.track {
        vec![track_id.as_str()]
    } else {
        // All active tracks
        project
            .config
            .tracks
            .iter()
            .filter(|tc| tc.state == "active")
            .map(|tc| tc.id.as_str())
            .collect()
    };

    for track_id in &target_tracks {
        if let Some(track) = find_track(&project, track_id) {
            let backlog = track.backlog();
            for task in backlog {
                collect_ready_tasks(task, track_id, &project, &args, &mut ready_tasks);
            }
        }
    }

    if json {
        let focus_track = if args.cc {
            project.config.agent.cc_focus.clone()
        } else {
            None
        };
        let cc_only = if args.cc {
            Some(project.config.agent.cc_only)
        } else {
            None
        };
        let output = ReadyJson {
            focus_track,
            cc_only,
            tasks: ready_tasks
                .iter()
                .map(|(tid, task)| TaskWithTrackJson {
                    track: tid.clone(),
                    task: task_to_json(task),
                })
                .collect(),
        };
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        for (track_id, task) in &ready_tasks {
            let line = format_task_line(task);
            println!("[{}] {}", track_id, line);
        }
    }
    Ok(())
}

fn collect_ready_tasks<'a>(
    task: &'a Task,
    track_id: &str,
    project: &'a Project,
    args: &ReadyArgs,
    result: &mut Vec<(String, &'a Task)>,
) {
    if task.state == TaskState::Todo && !has_unresolved_deps(task, project) {
        let mut include = true;
        if args.cc && !task.tags.iter().any(|t| t == "cc") {
            include = false;
        }
        if let Some(ref tag) = args.tag
            && !task.tags.iter().any(|t| t == tag)
        {
            include = false;
        }
        if include {
            result.push((track_id.to_string(), task));
        }
    }
    // Also check subtasks
    for sub in &task.subtasks {
        collect_ready_tasks(sub, track_id, project, args, result);
    }
}

fn cmd_blocked(json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let project = load_project_cwd()?;
    let mut blocked_tasks: Vec<(String, &Task)> = Vec::new();

    for (track_id, track) in &project.tracks {
        let is_active = project
            .config
            .tracks
            .iter()
            .any(|tc| tc.id == *track_id && tc.state == "active");
        if !is_active {
            continue;
        }
        for node in &track.nodes {
            if let TrackNode::Section { tasks, .. } = node {
                for task in tasks {
                    collect_blocked_tasks(task, track_id, &mut blocked_tasks);
                }
            }
        }
    }

    if json {
        let output: Vec<TaskWithTrackJson> = blocked_tasks
            .iter()
            .map(|(tid, task)| TaskWithTrackJson {
                track: tid.clone(),
                task: task_to_json(task),
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        for (track_id, task) in &blocked_tasks {
            let line = format_task_line(task);
            let deps = deps::task_deps(task);
            if deps.is_empty() {
                println!("[{}] {}", track_id, line);
            } else {
                println!("[{}] {} (blocked by: {})", track_id, line, deps.join(", "));
            }
        }
    }
    Ok(())
}

fn collect_blocked_tasks<'a>(task: &'a Task, track_id: &str, result: &mut Vec<(String, &'a Task)>) {
    if task.state == TaskState::Blocked {
        result.push((track_id.to_string(), task));
    }
    for sub in &task.subtasks {
        collect_blocked_tasks(sub, track_id, result);
    }
}

/// One task a search matched, with every field that matched it.
///
/// Collapsing per-field hits into one entry per task is what both surfaces
/// want: the human output prints one line per task, and `--json` reports the
/// full `matched_fields` list rather than whichever field the scan reached
/// first.
struct SearchTaskHit<'a> {
    track_id: String,
    task_id: String,
    /// `None` when the hit does not resolve back to a task, which is reachable
    /// for a task with no id — hits carry `""` for those.
    task: Option<&'a Task>,
    fields: Vec<&'static str>,
}

struct SearchInboxHit<'a> {
    index: usize,
    item: &'a crate::model::inbox::InboxItem,
    fields: Vec<&'static str>,
}

/// Group hits by task, preserving first-seen order and accumulating fields.
fn group_task_hits<'a>(
    hits: &[search::SearchHit],
    resolve: impl Fn(&str, &str) -> Option<&'a Task>,
) -> Vec<SearchTaskHit<'a>> {
    let mut out: Vec<SearchTaskHit<'a>> = Vec::new();
    let mut seen: std::collections::HashMap<(String, String), usize> =
        std::collections::HashMap::new();

    for hit in hits {
        let key = (hit.track_id.clone(), hit.task_id.clone());
        let name = hit.field.name();
        match seen.get(&key) {
            Some(&i) => {
                if !out[i].fields.contains(&name) {
                    out[i].fields.push(name);
                }
            }
            None => {
                seen.insert(key, out.len());
                out.push(SearchTaskHit {
                    track_id: hit.track_id.clone(),
                    task_id: hit.task_id.clone(),
                    task: resolve(&hit.track_id, &hit.task_id),
                    fields: vec![name],
                });
            }
        }
    }
    out
}

fn hits_to_json(hits: &[SearchTaskHit]) -> Vec<SearchHitJson> {
    hits.iter()
        .map(|hit| SearchHitJson {
            track: hit.track_id.clone(),
            task: hit.task.map(task_to_json),
            matched_fields: hit.fields.iter().map(|f| f.to_string()).collect(),
        })
        .collect()
}

/// `[track] [ ] ID Title` when the task resolves, and the field that matched
/// when it does not — the only case where the human surface names a field.
fn format_search_hits(hits: &[SearchTaskHit], prefix: &str) -> Vec<String> {
    hits.iter()
        .map(|hit| match hit.task {
            Some(task) => format!("[{}{}] {}", prefix, hit.track_id, format_task_line(task)),
            None => format!(
                "[{}{}] {} (in {})",
                prefix, hit.track_id, hit.task_id, hit.fields[0]
            ),
        })
        .collect()
}

fn cmd_search(args: SearchArgs, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let project = load_project_cwd()?;
    let re = Regex::new(&args.pattern)?;

    let live = group_task_hits(
        &search::search_tasks(&project, &re, args.track.as_deref()),
        |track_id, task_id| {
            find_track(&project, track_id)
                .and_then(|track| task_ops::find_task_in_track(track, task_id))
        },
    );

    // Archives are searched by default -- finding a task you completed last
    // month is a common reason to reach for search at all -- with --no-archive
    // to opt out on a project whose archives have grown noisy.
    let archives = if args.no_archive {
        Vec::new()
    } else {
        project_io::load_archives(&project.frame_dir)?
    };
    let archived = group_task_hits(
        &search::search_archive_tasks(&archives, &re, args.track.as_deref()),
        |track_id, task_id| {
            archives
                .iter()
                .find(|(tid, _)| tid == track_id)
                .and_then(|(_, tasks)| find_task_by_id(tasks, task_id))
        },
    );

    // The inbox belongs to no track, so a track filter excludes it entirely.
    let mut inbox_hits: Vec<SearchInboxHit> = Vec::new();
    if args.track.is_none()
        && let Some(ref inbox) = project.inbox
    {
        let mut seen: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
        for hit in &search::search_inbox(inbox, &re) {
            let name = hit.field.name();
            match seen.get(&hit.item_index) {
                Some(&i) => {
                    if !inbox_hits[i].fields.contains(&name) {
                        inbox_hits[i].fields.push(name);
                    }
                }
                None => {
                    if let Some(item) = inbox.items.get(hit.item_index) {
                        seen.insert(hit.item_index, inbox_hits.len());
                        inbox_hits.push(SearchInboxHit {
                            index: hit.item_index,
                            item,
                            fields: vec![name],
                        });
                    }
                }
            }
        }
    }

    if json {
        let output = SearchJson {
            pattern: args.pattern.clone(),
            tasks: hits_to_json(&live),
            archived: hits_to_json(&archived),
            inbox: inbox_hits
                .iter()
                .map(|hit| InboxSearchHitJson {
                    index: hit.index + 1,
                    title: hit.item.title.clone(),
                    tags: hit.item.tags.clone(),
                    body: hit.item.body.clone(),
                    matched_fields: hit.fields.iter().map(|f| f.to_string()).collect(),
                })
                .collect(),
        };
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        for line in format_search_hits(&live, "") {
            println!("{}", line);
        }
        for line in format_search_hits(&archived, "archive:") {
            println!("{}", line);
        }
        for hit in &inbox_hits {
            let tags = if hit.item.tags.is_empty() {
                String::new()
            } else {
                format!(
                    " {}",
                    hit.item
                        .tags
                        .iter()
                        .map(|t| format!("#{}", t))
                        .collect::<Vec<_>>()
                        .join(" ")
                )
            };
            println!("[inbox:{}] {}{}", hit.index + 1, hit.item.title, tags);
        }
    }

    Ok(())
}

/// Recursively find a task by ID in a flat list of tasks (with subtasks).
fn find_task_by_id<'a>(tasks: &'a [Task], id: &str) -> Option<&'a Task> {
    for task in tasks {
        if task.id.as_deref() == Some(id) {
            return Some(task);
        }
        if let Some(found) = find_task_by_id(&task.subtasks, id) {
            return Some(found);
        }
    }
    None
}

fn cmd_inbox_list(json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let project = load_project_cwd()?;
    let inbox = project.inbox.as_ref().ok_or("no inbox.md found")?;

    if json {
        let items: Vec<InboxItemJson> = inbox
            .items
            .iter()
            .enumerate()
            .map(|(i, item)| InboxItemJson {
                index: i + 1,
                title: item.title.clone(),
                tags: item.tags.clone(),
                body: item.body.clone(),
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&items)?);
    } else {
        if inbox.items.is_empty() {
            println!("(inbox is empty)");
        }
        for (i, item) in inbox.items.iter().enumerate() {
            let tags = if item.tags.is_empty() {
                String::new()
            } else {
                format!(
                    " {}",
                    item.tags
                        .iter()
                        .map(|t| format!("#{}", t))
                        .collect::<Vec<_>>()
                        .join(" ")
                )
            };
            println!("{:>3}  {}{}", i + 1, item.title, tags);
            if let Some(ref body) = item.body {
                for line in body.lines() {
                    println!("     {}", line);
                }
            }
        }
    }
    Ok(())
}

fn cmd_tracks(json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let project = load_project_cwd()?;

    if json {
        let mut infos = Vec::new();
        for tc in &project.config.tracks {
            let stats = find_track(&project, &tc.id)
                .map(track_ops::task_counts)
                .unwrap_or_default();
            let is_cc = project.config.agent.cc_focus.as_deref() == Some(&tc.id);
            infos.push(TrackInfoJson {
                id: tc.id.clone(),
                name: tc.name.clone(),
                state: tc.state.clone(),
                cc_focus: if is_cc { Some(true) } else { None },
                stats: stats_to_json(&stats),
            });
        }
        println!("{}", serde_json::to_string_pretty(&infos)?);
    } else {
        // Gather entries grouped by state
        let mut active_entries = Vec::new();
        let mut shelved_entries = Vec::new();
        let mut archived_entries = Vec::new();

        for tc in &project.config.tracks {
            let prefix = project
                .config
                .ids
                .prefixes
                .get(&tc.id)
                .cloned()
                .unwrap_or_default();
            let is_cc = project.config.agent.cc_focus.as_deref() == Some(&tc.id);
            let entry = (
                tc.id.clone(),
                tc.name.clone(),
                prefix,
                tc.file.clone(),
                is_cc,
            );
            match tc.state.as_str() {
                "active" => active_entries.push(entry),
                "shelved" => shelved_entries.push(entry),
                _ => archived_entries.push(entry),
            }
        }

        // Compute column widths across all entries
        let all_entries: Vec<_> = active_entries
            .iter()
            .chain(shelved_entries.iter())
            .chain(archived_entries.iter())
            .collect();
        let name_w = all_entries
            .iter()
            .map(|(_, name, _, _, _)| name.len())
            .max()
            .unwrap_or(0)
            .max(4); // "name"
        let id_w = all_entries
            .iter()
            .map(|(id, _, _, _, _)| id.len())
            .max()
            .unwrap_or(0)
            .max(2); // "id"
        let pfx_w = all_entries
            .iter()
            .map(|(_, _, pfx, _, _)| pfx.len())
            .max()
            .unwrap_or(0)
            .max(3); // "pfx"
        let file_w = all_entries
            .iter()
            .map(|(_, _, _, file, _)| file.len())
            .max()
            .unwrap_or(0)
            .max(4); // "file"

        let print_header = |label: &str| {
            println!(
                " {:<name_w$}  {:<id_w$}  {:<pfx_w$}  {:<file_w$}",
                label,
                "id",
                "pfx",
                "file",
                name_w = name_w,
                id_w = id_w,
                pfx_w = pfx_w,
                file_w = file_w,
            );
        };

        let print_row = |name: &str, id: &str, pfx: &str, file: &str, is_cc: bool| {
            let cc_str = if is_cc { "  cc" } else { "" };
            println!(
                " {:<name_w$}  {:<id_w$}  {:<pfx_w$}  {:<file_w$}{}",
                name,
                id,
                pfx,
                file,
                cc_str,
                name_w = name_w,
                id_w = id_w,
                pfx_w = pfx_w,
                file_w = file_w,
            );
        };

        if !active_entries.is_empty() {
            print_header("Active");
            for (id, name, pfx, file, is_cc) in &active_entries {
                print_row(name, id, pfx, file, *is_cc);
            }
        }

        if !shelved_entries.is_empty() {
            if !active_entries.is_empty() {
                println!();
            }
            print_header("Shelved");
            for (id, name, pfx, file, is_cc) in &shelved_entries {
                print_row(name, id, pfx, file, *is_cc);
            }
        }

        if !archived_entries.is_empty() {
            if !active_entries.is_empty() || !shelved_entries.is_empty() {
                println!();
            }
            print_header("Archived");
            for (id, name, pfx, file, is_cc) in &archived_entries {
                print_row(name, id, pfx, file, *is_cc);
            }
        }
    }
    Ok(())
}

/// Show project identity at a glance: version, name, frame dir, this clone's
/// actor token, and track counts. Read-only — never claims a token.
fn cmd_info(json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let project = load_project_cwd()?;
    let frame_dir = &project.frame_dir;
    // Non-claiming read of this clone's token.
    let token = actors::read_actor_token(frame_dir);

    let name = &project.config.project.name;
    let frame_dir_str = frame_dir.display().to_string();

    // Which working copy this is. The project name cannot say — it is committed,
    // so every worktree of a clone reports the same one — and `frame_dir` only
    // implies it, by being a path someone has to recognise. Reported outright,
    // with the main working tree named, because that is also where this clone's
    // shared state (actor token, ID frontier, recovery log) lives.
    let worktree = crate::io::git::linked_worktree(frame_dir);

    // The ID frontier this clone mints against, in its own namespace: what the
    // durable store has recorded, per track prefix. Read-only.
    // `"null"` (the primary) and an unclaimed clone both map to the null
    // namespace; a letter token maps to its own.
    let namespace = token
        .as_deref()
        .and_then(crate::model::task_id::actor_namespace);
    let frontier_health = crate::io::ids::health(frame_dir);
    let frontier = crate::io::ids::recorded_by_prefix(frame_dir, namespace.as_ref());

    let active = project
        .config
        .tracks
        .iter()
        .filter(|t| t.state == "active")
        .count();
    let shelved = project
        .config
        .tracks
        .iter()
        .filter(|t| t.state == "shelved")
        .count();
    let archived = project.config.tracks.len() - active - shelved;

    if json {
        #[derive(serde::Serialize)]
        struct FrontierJson {
            /// The durable store this clone mints against.
            path: String,
            /// `ok`, `absent`, or `unparsable`.
            state: &'static str,
            /// `null` for the primary/unclaimed namespace, else the token.
            namespace: String,
            /// Prefix → highest number handed out in that namespace.
            recorded: std::collections::BTreeMap<String, u32>,
        }
        #[derive(serde::Serialize)]
        struct InfoJson {
            /// Bare crate version, so consumers can parse it as-is. The build's
            /// commit is a separate field.
            version: String,
            /// Short commit this binary was built from, or `null` when it wasn't
            /// built from a git checkout.
            commit: Option<String>,
            project: String,
            frame_dir: String,
            /// The branch this linked git worktree has checked out (its directory
            /// name when detached), or `null` in the clone's main working tree and
            /// outside git.
            worktree: Option<String>,
            /// The clone's main working tree, when this is a linked worktree and
            /// there is one to name. `null` otherwise.
            main_worktree: Option<String>,
            /// Literal token (`"a"`), `"null"` for primary, or JSON `null` when
            /// unclaimed — so consumers can distinguish all three states.
            actor: Option<String>,
            tracks: usize,
            shelved_tracks: usize,
            archived_tracks: usize,
            id_frontier: FrontierJson,
        }
        let info = InfoJson {
            version: crate::version::VERSION.to_string(),
            commit: crate::version::COMMIT.map(str::to_string),
            project: name.clone(),
            frame_dir: frame_dir_str,
            worktree: worktree.as_ref().map(|w| w.label.clone()),
            main_worktree: worktree
                .as_ref()
                .and_then(|w| w.main_root.as_ref())
                .map(|root| root.display().to_string()),
            actor: token.clone(),
            tracks: active,
            shelved_tracks: shelved,
            archived_tracks: archived,
            id_frontier: FrontierJson {
                path: frontier_health.path.display().to_string(),
                state: match frontier_health.state {
                    crate::io::ids::StoreState::Ok => "ok",
                    crate::io::ids::StoreState::Absent => "absent",
                    crate::io::ids::StoreState::Unparsable(_) => "unparsable",
                },
                namespace: namespace
                    .as_ref()
                    .map_or_else(|| "null".to_string(), |t| t.as_str().to_string()),
                recorded: frontier,
            },
        };
        println!("{}", serde_json::to_string_pretty(&info)?);
        return Ok(());
    }

    println!("{:<10} {}", "version", crate::version::LONG);
    println!("{:<10} {}", "project", name);
    println!("{:<10} {}", "frame_dir", frame_dir_str);
    if let Some(w) = &worktree {
        match &w.main_root {
            Some(root) => println!(
                "{:<10} {}  (linked worktree; main tree {})",
                "worktree",
                w.label,
                root.display()
            ),
            None => println!("{:<10} {}  (linked worktree)", "worktree", w.label),
        }
    }
    println!("{:<10} {}", "actor", actors::actor_label(token.as_deref()));
    if shelved > 0 || archived > 0 {
        println!(
            "{:<10} {} active, {} shelved, {} archived",
            "tracks", active, shelved, archived
        );
    } else {
        println!("{:<10} {}", "tracks", active);
    }

    // The durable ID frontier: the last number handed out per prefix in this
    // clone's namespace. Normally invisible, and the thing to look at when a
    // minted ID isn't the number you expected.
    let summary = match &frontier_health.state {
        crate::io::ids::StoreState::Unparsable(_) => "unreadable".to_string(),
        _ if frontier.is_empty() => "none recorded".to_string(),
        _ => frontier
            .iter()
            .map(|(prefix, n)| format!("{} {}", prefix, n))
            .collect::<Vec<_>>()
            .join(", "),
    };
    println!(
        "{:<10} {}  ({})",
        "frontier",
        summary,
        frontier_health.path.display()
    );
    Ok(())
}

fn cmd_stats(args: StatsArgs, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let project = load_project_cwd()?;
    let mut active_entries = Vec::new();
    let mut shelved_entries = Vec::new();
    let mut totals = track_ops::TrackStats::default();

    for tc in &project.config.tracks {
        let is_active = tc.state == "active";
        if !is_active && !args.all {
            continue;
        }
        let stats = find_track(&project, &tc.id)
            .map(track_ops::task_counts)
            .unwrap_or_default();
        let prefix = project
            .config
            .ids
            .prefixes
            .get(&tc.id)
            .cloned()
            .unwrap_or_default();

        totals.active += stats.active;
        totals.blocked += stats.blocked;
        totals.todo += stats.todo;
        totals.parked += stats.parked;
        totals.done += stats.done;

        let entry = (tc.id.clone(), tc.name.clone(), prefix, stats);
        if is_active {
            active_entries.push(entry);
        } else {
            shelved_entries.push(entry);
        }
    }

    if json {
        let all_entries: Vec<_> = active_entries
            .iter()
            .chain(shelved_entries.iter())
            .collect();
        let output = StatsJson {
            tracks: all_entries
                .iter()
                .map(|(id, name, _, stats)| TrackStatsEntryJson {
                    id: id.clone(),
                    name: name.clone(),
                    stats: stats_to_json(stats),
                })
                .collect(),
            totals: stats_to_json(&totals),
        };
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        // Compute column widths across all entries
        let all_entries: Vec<_> = active_entries
            .iter()
            .chain(shelved_entries.iter())
            .collect();
        let name_w = all_entries
            .iter()
            .map(|(_, name, _, _)| name.len())
            .max()
            .unwrap_or(0)
            .max(5); // "Total"
        let pfx_w = all_entries
            .iter()
            .map(|(_, _, pfx, _)| pfx.len())
            .max()
            .unwrap_or(0)
            .max(3); // "pfx"

        let print_header = |label: &str| {
            println!(
                " {:<name_w$}  {:<pfx_w$}  {:>4}  {:>4}  {:>4}  {:>4}  {:>4}",
                label,
                "pfx",
                "[ ]",
                "[>]",
                "[-]",
                "[x]",
                "[~]",
                name_w = name_w,
                pfx_w = pfx_w,
            );
        };

        let print_row = |name: &str, pfx: &str, stats: &track_ops::TrackStats| {
            println!(
                " {:<name_w$}  {:<pfx_w$}  {:>4}  {:>4}  {:>4}  {:>4}  {:>4}",
                name,
                pfx,
                stats.todo,
                stats.active,
                stats.blocked,
                stats.done,
                stats.parked,
                name_w = name_w,
                pfx_w = pfx_w,
            );
        };

        if !active_entries.is_empty() {
            print_header("Active");
            for (_, name, pfx, stats) in &active_entries {
                print_row(name, pfx, stats);
            }
        }

        if !shelved_entries.is_empty() {
            if !active_entries.is_empty() {
                println!();
            }
            print_header("Shelved");
            for (_, name, pfx, stats) in &shelved_entries {
                print_row(name, pfx, stats);
            }
        }

        println!();
        println!(
            " {:<name_w$}  {:<pfx_w$}  {:>4}  {:>4}  {:>4}  {:>4}  {:>4}",
            "Total",
            "",
            totals.todo,
            totals.active,
            totals.blocked,
            totals.done,
            totals.parked,
            name_w = name_w,
            pfx_w = pfx_w,
        );
    }
    Ok(())
}

fn cmd_recent(args: RecentArgs, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let project = load_project_cwd()?;
    let recent = collect_recent_tasks(&project);
    let limited: Vec<_> = recent.into_iter().take(args.limit).collect();

    if json {
        let items: Vec<TaskWithTrackJson> = limited
            .iter()
            .map(|(tid, task)| TaskWithTrackJson {
                track: tid.clone(),
                task: task_to_json(task),
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&items)?);
    } else {
        let mut current_date = String::new();
        for (track_id, task) in &limited {
            let date = resolved_date(task);
            if date != current_date {
                if !current_date.is_empty() {
                    println!();
                }
                println!("{}", date);
                current_date = date;
            }
            let id_str = task.id.as_deref().unwrap_or("???");
            println!(
                "  [{}] {} {} ({})",
                task.state.checkbox_char(),
                id_str,
                task.title,
                track_id
            );
        }
    }
    Ok(())
}

fn cmd_deps(args: DepsArgs, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let project = load_project_cwd()?;

    let tree = deps::dep_tree(&project, &args.id);
    if matches!(
        tree.status,
        deps::DepStatus::Missing | deps::DepStatus::Archived
    ) {
        // An archived *dependency* resolves and prints as one. An archived
        // **root** does not: nothing expands an archived node, so a tree rooted
        // at one would be a single line claiming "(no dependencies)" about a
        // task whose deps are simply not being read. `task_not_found` already
        // says where the task went and which command reads it.
        return Err(task_not_found(&project.frame_dir, &args.id).into());
    }

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&dep_tree_to_json(&tree))?
        );
    } else {
        for line in format_dep_tree(&tree) {
            println!("{}", line);
        }
    }
    Ok(())
}

fn cmd_check(args: CheckArgs, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    // `fr check` with no flags stays read-only, on exactly the code it always
    // ran. The repair path is a separate function so that promise is visible
    // rather than asserted.
    if args.fix {
        return cmd_check_fix(args, json);
    }

    let project = load_project_cwd()?;
    let result = check::check_project(&project);

    if json {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else {
        if !result.errors.is_empty() {
            println!("Errors:");
            for err in &result.errors {
                match err {
                    e @ (check::CheckError::NoteMisplaced { .. }
                    | check::CheckError::InlineNoteInExternalLayout { .. }
                    | check::CheckError::DuplicateNoteSection { .. }
                    | check::CheckError::UnbucketableNote { .. }
                    | check::CheckError::OrphanNote { .. }
                    | check::CheckError::NoteBucketPreamble { .. }
                    | check::CheckError::StrayNotesFile { .. }
                    | check::CheckError::NotesInInlineLayout { .. }
                    | check::CheckError::MultipleNoteFields { .. }) => {
                        println!("{}", e.notes_message().unwrap_or_default());
                    }
                    check::CheckError::DuplicateSection {
                        track_id,
                        section,
                        count,
                        hidden_tasks,
                    } => {
                        println!(
                            "  [{}] {} '## {}' sections — the later {} {} {} from archiving and every section operation; the next write merges them",
                            track_id,
                            count,
                            section,
                            plural(count - 1, "one hides", "ones hide"),
                            hidden_tasks,
                            plural(*hidden_tasks, "task", "tasks"),
                        );
                    }
                    check::CheckError::UnknownSectionHeading {
                        track_id,
                        heading,
                        stranded_tasks,
                    } => {
                        if *stranded_tasks > 0 {
                            println!(
                                "  [{}] frame does not recognise '## {}' — the {} {} under it {} not tasks, only text",
                                track_id,
                                heading,
                                stranded_tasks,
                                plural(*stranded_tasks, "line", "lines"),
                                plural(*stranded_tasks, "is", "are"),
                            );
                        } else {
                            println!(
                                "  [{}] frame does not recognise '## {}' — anything written under it becomes text rather than a task",
                                track_id, heading,
                            );
                        }
                    }
                    check::CheckError::DanglingDep {
                        track_id,
                        task_id,
                        dep_id,
                    } => {
                        println!("  [{}] {} has dangling dep: {}", track_id, task_id, dep_id);
                    }
                    check::CheckError::BrokenRef {
                        track_id,
                        task_id,
                        path,
                    } => {
                        println!("  [{}] {} has broken ref: {}", track_id, task_id, path);
                    }
                    check::CheckError::UnresolvedMergeConflict {
                        track_id,
                        task_id,
                        detail,
                        evidence,
                    } => {
                        // Only point at the recovery log when the entry is
                        // actually here. The marker is committed and travels;
                        // the log is working-copy-local and does not.
                        let where_theirs = if *evidence {
                            format!(
                                "their version is in the recovery log (`fr recovery --for {task_id}`)"
                            )
                        } else {
                            "their version is NOT in this working copy's recovery log — the merge ran \
                             in another working copy, or the log was pruned; recover it from version \
                             control before clearing the marker"
                                .to_string()
                        };
                        println!(
                            "  [{}] {} has an unresolved merge conflict ({}) — {}; apply what is missing, then clear it with `fr merge --resolve {}`",
                            track_id, task_id, detail, where_theirs, task_id
                        );
                    }
                    check::CheckError::BrokenSpec {
                        track_id,
                        task_id,
                        path,
                    } => {
                        println!("  [{}] {} has broken spec: {}", track_id, task_id, path);
                    }
                    check::CheckError::TrackFileMissing {
                        track_id,
                        path,
                        state,
                    } => {
                        println!(
                            "  [{}] track file is missing: {} — the track and its tasks are absent from every view{}",
                            track_id,
                            path,
                            if state == "archived" {
                                " (archived track)"
                            } else {
                                ""
                            }
                        );
                    }
                    check::CheckError::TrackFileUnreferenced { path, title } => {
                        println!(
                            "  {} is not listed in project.toml — its tasks are invisible; add a [[tracks]] entry for it{}",
                            path,
                            title
                                .as_ref()
                                .map(|t| format!(" (titled \"{}\")", t))
                                .unwrap_or_default()
                        );
                    }
                    check::CheckError::DuplicateId { task_id, track_ids } => {
                        println!(
                            "  {} is duplicated in tracks: {}",
                            task_id,
                            track_ids.join(", ")
                        );
                    }
                    check::CheckError::NoteOverCap {
                        track_id,
                        task_id,
                        title,
                        note_bytes,
                        limit_bytes,
                    } => {
                        use crate::model::config::ByteSize;
                        let who = match task_id {
                            Some(id) => id.clone(),
                            None => format!("\"{}\"", title),
                        };
                        println!(
                            "  [{}] {} note is {}, past the {} cap (limits.note_max_bytes) — `fr show {}` and edit it down with `fr note --replace`",
                            track_id,
                            who,
                            ByteSize(*note_bytes as u64).human(),
                            ByteSize(*limit_bytes as u64).human(),
                            who,
                        );
                    }
                }
            }
        }
        if !result.warnings.is_empty() {
            if !result.errors.is_empty() {
                println!();
            }
            println!("Warnings:");
            for warn in &result.warnings {
                match warn {
                    check::CheckWarning::MissingId { track_id, title } => {
                        println!("  [{}] task missing ID: \"{}\"", track_id, title);
                    }
                    check::CheckWarning::MissingAddedDate { track_id, task_id } => {
                        println!("  [{}] {} missing added date", track_id, task_id);
                    }
                    check::CheckWarning::MissingResolvedDate { track_id, task_id } => {
                        println!("  [{}] {} (done) missing resolved date", track_id, task_id);
                    }
                    check::CheckWarning::TaskInWrongSection {
                        track_id,
                        task_id,
                        expected,
                        actual,
                    } => {
                        println!(
                            "  [{}] {} is in {} but its state belongs in {}",
                            track_id,
                            task_id,
                            fix::section_name(*actual),
                            fix::section_name(*expected)
                        );
                    }
                    check::CheckWarning::LostTask { track_id, task_id } => {
                        println!(
                            "  [{}] {} has #lost tag (recovery system)",
                            track_id, task_id
                        );
                    }
                    check::CheckWarning::ChildIdNotUnderParent {
                        track_id,
                        task_id,
                        parent_id,
                    } => {
                        println!(
                            "  [{}] {} is nested under {} but its id doesn't extend it — the id no longer says where the task lives, and {}'s child numbering can't see it. Repair with `fr check --fix`",
                            track_id, task_id, parent_id, parent_id
                        );
                    }
                    check::CheckWarning::ActorTokenUnregistered { token } => {
                        println!(
                            "  actor token '{}' (this clone's .actor) is missing from actors.toml — the next mint re-registers it, or run `fr actor set {}`",
                            token, token
                        );
                    }
                    check::CheckWarning::ActorTokenRetiredButHeld { token } => {
                        println!(
                            "  actor token '{}' (this clone's .actor) is retired in actors.toml — claim a fresh token (`fr actor claim`) or reactivate it (`fr actor set {}`)",
                            token, token
                        );
                    }
                    check::CheckWarning::ActorNameCollision { name, tokens } => {
                        println!(
                            "  {} active tokens share the name '{}': {} — likely one machine's worktrees. Collapse with `fr actor merge {} --into {}`",
                            tokens.len(),
                            name,
                            tokens.join(", "),
                            tokens[1..].join(" "),
                            tokens[0],
                        );
                    }
                    check::CheckWarning::MergeDriverUnregistered => {
                        println!(
                            "  frame's merge driver is not registered in this clone, so git will merge track files line by line — run `fr git setup`"
                        );
                    }
                    check::CheckWarning::MergeRoutingBroken { paths } => {
                        println!(
                            "  .gitattributes does not route {} to frame's merge driver ({}), so git will merge {} line by line — run `fr git setup`",
                            if paths.len() == 1 {
                                "a frame file"
                            } else {
                                "frame files"
                            },
                            paths.join(", "),
                            if paths.len() == 1 { "it" } else { "them" },
                        );
                    }
                    check::CheckWarning::LocalFileCommitted { path, tracked } => {
                        if *tracked {
                            // `git rm --cached` refuses a directory without
                            // `-r`, and some local-only entries are directories.
                            let flags = if project
                                .frame_dir
                                .join(std::path::Path::new(path).file_name().unwrap_or_default())
                                .is_dir()
                            {
                                "-r --cached"
                            } else {
                                "--cached"
                            };
                            println!(
                                "  {} is tracked by git, but it is local to this working copy — untrack it with `git rm {} {}`, then run `fr git setup`",
                                path, flags, path
                            );
                        } else {
                            println!(
                                "  {} is not covered by .gitignore, but it is local to this working copy — run `fr git setup` before it gets committed",
                                path
                            );
                        }
                    }
                    check::CheckWarning::OversizeTrack {
                        track_id,
                        live_bytes,
                        file_bytes,
                        limit_bytes,
                        suggest_external_notes,
                    } => {
                        use crate::model::config::ByteSize;
                        println!(
                            "  [{}] {} of open work exceeds the {} limit (file is {}) — {}",
                            track_id,
                            ByteSize(*live_bytes as u64).human(),
                            ByteSize(*limit_bytes as u64).human(),
                            ByteSize(*file_bytes as u64).human(),
                            if *suggest_external_notes {
                                "most of it is notes, which `fr layout notes external` moves out"
                            } else {
                                "consider splitting the track or closing work"
                            }
                        );
                    }
                    w @ (check::CheckWarning::NoteBucketNotCanonical { .. }
                    | check::CheckWarning::OversizeBucket { .. }
                    | check::CheckWarning::OversizeArchive { .. }) => {
                        println!("{}", w.notes_message().unwrap_or_default());
                    }
                    check::CheckWarning::OversizeNote {
                        track_id,
                        task_id,
                        title,
                        note_bytes,
                        limit_bytes,
                    } => {
                        use crate::model::config::ByteSize;
                        let who = match task_id {
                            Some(id) => id.clone(),
                            None => format!("\"{}\"", title),
                        };
                        println!(
                            "  [{}] {} note is {}, past the {} limit (limits.note_soft_max_bytes) — `fr show {}` and edit it down with `fr note --replace`",
                            track_id,
                            who,
                            ByteSize(*note_bytes as u64).human(),
                            ByteSize(*limit_bytes as u64).human(),
                            who,
                        );
                    }
                    check::CheckWarning::DuplicatedNoteText {
                        track_id,
                        task_id,
                        title,
                        repeated_bytes,
                        note_bytes,
                    } => {
                        use crate::model::config::ByteSize;
                        let who = match task_id {
                            Some(id) => id.clone(),
                            None => format!("\"{}\"", title),
                        };
                        println!(
                            "  [{}] {} note holds the same {} twice (note is {}) — an append that was meant to be a replacement; `fr show {}` and edit it down with `fr note --replace`",
                            track_id,
                            who,
                            ByteSize(*repeated_bytes as u64).human(),
                            ByteSize(*note_bytes as u64).human(),
                            who,
                        );
                    }
                    check::CheckWarning::UnclosedNoteFence {
                        track_id,
                        task_id,
                        title,
                        fence,
                    } => {
                        let who = match task_id {
                            Some(id) => id.clone(),
                            None => format!("\"{}\"", title),
                        };
                        println!(
                            "  [{}] {} note leaves a code fence open ({}) — frame parses it fine, but markdown renderers will treat the rest of the file as code",
                            track_id, who, fence
                        );
                    }
                    check::CheckWarning::StrandedLine {
                        track_id,
                        before_task_id,
                        before_title,
                        line,
                    } => {
                        let who = match before_task_id {
                            Some(id) => id.clone(),
                            None => format!("\"{}\"", before_title),
                        };
                        println!(
                            "  [{}] a line above {} belongs to no task: \"{}\" — kept as-is on every write; re-indent it under a task to make frame read it",
                            track_id, who, line
                        );
                    }
                    check::CheckWarning::StrandedLineUnder {
                        track_id,
                        under_task_id,
                        under_title,
                        line,
                    } => {
                        let who = match under_task_id {
                            Some(id) => id.clone(),
                            None => format!("\"{}\"", under_title),
                        };
                        println!(
                            "  [{}] a line under {}, past its metadata, belongs to no field: \"{}\" — kept as-is on every write; if it is a note, add a `- note:` line above it",
                            track_id, who, line
                        );
                    }
                    check::CheckWarning::UnclosedInboxFence {
                        index,
                        title,
                        fence,
                    } => {
                        println!(
                            "  inbox item {} (\"{}\") leaves a code fence open ({}) — frame parses it fine, but markdown renderers will treat the rest of the file as code",
                            index, title, fence
                        );
                    }
                    check::CheckWarning::IdReissuedAfterArchive {
                        task_id,
                        tracks,
                        archives,
                    } => {
                        println!(
                            "  {} is live in {} but is also archived in {} — the number was reissued after the original was archived. Renumber the live task by hand; `fr clean` only dedups live tracks",
                            task_id,
                            tracks.join(", "),
                            archives.join(", ")
                        );
                    }
                    check::CheckWarning::DuplicateArchivedId {
                        task_id,
                        total,
                        archives,
                    } => {
                        println!(
                            "  {} appears {} times in {} and in no live track — the same task was archived more than once, so its history is duplicated (a clean whose archive write landed while its track update was lost). Delete the extra copies; no number was reissued",
                            task_id,
                            total,
                            archives.join(", ")
                        );
                    }
                    check::CheckWarning::ArchivedPrefixStale {
                        archive,
                        found,
                        expected,
                        task_ids,
                        ..
                    } => {
                        println!(
                            "  {} archived id(s) in {} still use the prefix {}-, but the track uses {}- now ({}) — a prefix rename that did not reach the archive. Harmless until {}- is given to another track, which would then reissue these numbers",
                            task_ids.len(),
                            archive,
                            found,
                            expected,
                            task_ids.join(", "),
                            found
                        );
                    }
                    check::CheckWarning::IdFrontierUnreadable { path, detail } => {
                        println!(
                            "  the ID frontier at {} is unreadable ({}) — the next mint resets it and falls back to scanning, which can't see another worktree's uncommitted tasks. Fix or delete the file",
                            path, detail
                        );
                    }
                    check::CheckWarning::IdFrontierWasReset { path } => {
                        println!(
                            "  {} shows the ID frontier was reset after becoming unreadable — numbers minted in that window may have been reissued. Delete the file to clear this warning",
                            path
                        );
                    }
                    check::CheckWarning::UnclaimedRescueCopies { path, files } => {
                        println!(
                            "  {} rescue {} the TUI could not save are still waiting: {}",
                            files.len(),
                            if files.len() == 1 { "copy" } else { "copies" },
                            files.join(", ")
                        );
                        println!("  {path}");
                        println!(
                            "  compare each against the live file, then move it into place or delete it"
                        );
                    }
                    check::CheckWarning::InterruptedOperation {
                        operation,
                        command,
                        started,
                    } => {
                        println!(
                            "  `{}` started {} did not finish — the next write command completes it. If it keeps appearing, recovery could not act; see `fr recovery`",
                            command, started
                        );
                        let _ = operation;
                    }
                    check::CheckWarning::RefOutsideProject {
                        track_id,
                        task_id,
                        field,
                        path,
                        reason,
                    } => {
                        println!(
                            "  [{}] {} {}: {} {}",
                            track_id, task_id, field, path, reason
                        );
                    }
                    check::CheckWarning::RefGitignored {
                        track_id,
                        task_id,
                        field,
                        path,
                    } => {
                        println!(
                            "  [{}] {} {}: {} {}",
                            track_id,
                            task_id,
                            field,
                            path,
                            refs::PathRejection::Ignored.reason()
                        );
                    }
                    check::CheckWarning::ArchivedTrackFileUnclaimed { path, title, state } => {
                        let titled = title
                            .as_ref()
                            .map(|t| format!(" (titled \"{}\")", t))
                            .unwrap_or_default();
                        match state {
                            Some(state) => println!(
                                "  {} is archived content of a track project.toml lists as \
                                 {}{} — move it back to tracks/, or archive the track again",
                                path, state, titled
                            ),
                            None => println!(
                                "  {} is not claimed by any archived track in project.toml{} \
                                 — add a [[tracks]] entry for it, or move it to the id that \
                                 should own it",
                                path, titled
                            ),
                        }
                    }
                }
            }
        }
        if !result.info.is_empty() {
            if !result.errors.is_empty() || !result.warnings.is_empty() {
                println!();
            }
            for info in &result.info {
                match info {
                    check::CheckInfo::RecoveryLog {
                        entry_count,
                        oldest,
                        path,
                    } => {
                        println!(
                            "Recovery log: {} {} (oldest: {})",
                            entry_count,
                            if *entry_count == 1 {
                                "entry"
                            } else {
                                "entries"
                            },
                            oldest,
                        );
                        println!("  {path}");
                        println!("  view with: fr recovery");
                    }
                }
            }
        }
        if result.valid {
            println!("✓ project is valid");
        } else {
            println!("✗ project has errors");
        }
    }

    if !result.valid {
        check_failed();
    }
    Ok(())
}

/// Exit non-zero because the project has errors.
///
/// `exit` rather than an `Err`, for the same reason `fr merge` owns its status:
/// the report *is* the output, and returning an error would print an `error:`
/// line on top of it saying the command failed — which it did not. It ran, and
/// what it found is on stdout.
///
/// Warnings do not reach here. Only `result.errors` clears `valid`, so the
/// status answers "is this project sound", which is the question a pre-commit
/// hook or a CI step is asking. Skipping destructors is safe on this path:
/// check is read-only and holds no lock.
fn check_failed() -> ! {
    std::process::exit(1)
}

/// `fr check --fix`: apply the repairs check would otherwise only describe.
///
/// All-or-nothing. If any repair in the plan deletes bytes and `--yes` was not
/// given, the run asks once and cancels entirely on anything but `y` — the
/// additive repairs included. That is what `cancelled` already means in
/// `fr delete` and `fr track rename --prefix`, and it keeps a half-applied plan
/// from being a state anyone has to reason about.
fn cmd_check_fix(args: CheckArgs, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    dryrun::arm(args.dry_run);
    // A dry run only previews, so it takes no lock and runs no recovery — the
    // same split `fr clean` makes. A real run locks first, like every other
    // write path, so the plan is computed against a project that is neither
    // mid-operation nor a stale read of one another `fr` was writing.
    let (mut project, _lock) = if args.dry_run {
        (load_project_cwd()?, None)
    } else {
        let (project, lock) = lock_and_load()?;
        (project, Some(lock))
    };

    let before = check::check_project(&project);
    let plan = fix::plan(&before);

    if plan.is_empty() {
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&with_dry_run(serde_json::json!({
                    "planned": [],
                    "applied": [],
                    "skipped": [],
                    "dry_run": args.dry_run,
                })))?
            );
        } else {
            println!("nothing to repair");
        }
        // "Nothing to repair" is not "nothing wrong". Most errors have no
        // repair by design — a dangling dep, an unresolved merge conflict, a
        // track file nobody can find — so this is the *common* way a broken
        // project leaves `--fix`, and it has to report the same status bare
        // `check` would.
        if !before.valid {
            check_failed();
        }
        return Ok(());
    }

    if !json {
        println!("Repairs:");
        for repair in &plan {
            println!("  {}", repair.describe());
        }
    }

    if args.dry_run {
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&with_dry_run(serde_json::json!({
                    "planned": &plan,
                    "applied": [],
                    "skipped": [],
                    "dry_run": true,
                })))?
            );
        } else {
            println!("(dry run — no changes written)");
        }
        return Ok(());
    }

    let deleting = fix::destructive_count(&plan);
    if deleting > 0 && !args.yes {
        refuse_to_prompt(json, "repairs that delete data")?;
        eprint!("{deleting} of these delete data. Proceed? [y/n] ");
        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;
        if !input.trim().eq_ignore_ascii_case("y") {
            eprintln!("cancelled");
            return Ok(());
        }
    }

    let result = fix::apply(&mut project, &plan);

    for track_id in fix::tracks_touched(&result) {
        let Some(file) = track_file(&project, &track_id).map(|f| f.to_string()) else {
            continue;
        };
        let Some((_, track)) = project.tracks.iter().find(|(id, _)| *id == track_id) else {
            continue;
        };
        project_io::save_track(&project.frame_dir, &file, track)?;
    }
    if fix::inbox_touched(&result)
        && let Some(inbox) = &project.inbox
    {
        project_io::save_inbox(&project.frame_dir, inbox)?;
    }

    // Re-read from disk and re-check, so the closing report describes what is
    // actually on disk rather than what we believe we wrote.
    let after = check::check_project(&load_project_cwd()?);

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&with_dry_run(serde_json::json!({
                "planned": &plan,
                "applied": &result.applied,
                "skipped": &result.skipped,
                "dry_run": false,
                "remaining": &after,
            })))?
        );
    } else {
        println!();
        println!("Applied {} repair(s).", result.applied.len());
        for skipped in &result.skipped {
            println!(
                "  skipped: {} — {}",
                skipped.repair.describe(),
                skipped.reason
            );
        }
        println!(
            "{} error(s), {} warning(s) remain.",
            after.errors.len(),
            after.warnings.len()
        );
    }

    // Same rule as bare `fr check`, on the same re-read: `--fix` repairs what it
    // can, and errors it could not repair are still errors. A run that fixed
    // something and left an unresolved merge conflict behind has not made the
    // project sound, and a caller keying off the status should not be told it
    // has.
    if !after.valid {
        check_failed();
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Write command handlers
// ---------------------------------------------------------------------------

/// Take the project lock, then read the project under it.
///
/// Every write command goes through this, and the order is the point. Waiting
/// for the lock is the ordinary case, not an exotic one: another `fr` holds it
/// for as long as its own write takes, and we block up to five seconds for it.
/// A project read *before* that wait is a pre-write copy of files the other
/// process is about to change, so saving it back erases whatever landed —
/// silently, with no recovery entry, and precisely when contention is highest.
///
/// That is `ed273b2` from the CLI side. The TUI answered it with a baseline and
/// `ops::reconcile` because it holds state across many writes and cannot simply
/// re-read. A CLI command has no such constraint: it reads once and writes
/// once, so reading after the lock closes the window outright.
///
/// Returning the lock alongside the project is what keeps it closed. There is
/// no ordering left for a caller to get wrong.
///
/// A previous `fr` that died partway through a multi-file operation left a
/// marker (see [`crate::io::inflight`]); this is where the remaining steps get
/// finished, before the new command touches anything. The common case is one
/// `stat` that finds no marker. Recovery rewrites files, so the project is
/// re-read when it does anything — otherwise the command would undo the repair.
fn lock_and_load() -> Result<(Project, FileLock), Box<dyn std::error::Error>> {
    let root = discover_project_root()?;
    let lock = FileLock::acquire_default(&root.join("frame"))?;
    let mut project = load_project_at(&root)?;
    // A project written by a newer frame may hold files this one does not
    // know how to keep intact, so no write command touches it.
    if !project.config.format_is_writable() {
        return Err(format_refusal(&project).into());
    }
    recover_under_lock(&mut project)?;
    Ok((project, lock))
}

/// `fr layout notes external|inline [--width N]`.
fn cmd_layout(args: LayoutCmd, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let LayoutAction::Notes(args) = args.action;
    dryrun::arm(args.dry_run);
    let target = match args.layout {
        NotesLayoutArg::Inline => {
            if args.width.is_some() {
                return Err("--width applies only to `fr layout notes external`".into());
            }
            crate::model::config::NotesSettings::Inline
        }
        NotesLayoutArg::External => {
            let width = args
                .width
                .unwrap_or(crate::model::config::DEFAULT_BUCKET_WIDTH);
            if width == 0 {
                return Err("--width must be at least 1".into());
            }
            crate::model::config::NotesSettings::External { width }
        }
    };
    let (project, _lock) = lock_and_load()?;
    if !project.config.format_is_writable() {
        return Err(format_refusal(&project).into());
    }
    crate::ops::layout::check_working_copy(&project.frame_dir)?;
    let threshold = project
        .config
        .limits
        .track_warn_bytes
        .map(|b| b.0)
        .unwrap_or(512 * 1024);
    let report = crate::ops::layout::convert(&project.frame_dir, target, true, threshold)?;

    if json {
        let out = serde_json::json!({
            "from": report.from,
            "to": report.to,
            "notes": report.notes,
            "unchanged": report.unchanged,
            "files_written": report.files_written,
            "buckets_created": report.buckets_created,
            "buckets_removed": report.buckets_removed,
            "largest_bucket": report.largest_bucket.as_ref().map(|(p, s)| serde_json::json!({"path": p, "bytes": s})),
            "oversized_buckets": report.oversized.iter().map(|(p, s)| serde_json::json!({"path": p, "bytes": s})).collect::<Vec<_>>(),
            "empty_notes_dropped": report.empty_notes_dropped,
            "non_canonical": report.non_canonical,
            "orphan_notes": report.orphans,
            "joined_notes": report.joined,
        });
        println!("{}", serde_json::to_string_pretty(&with_dry_run(out))?);
        return Ok(());
    }

    if report.unchanged {
        println!("notes are already {} — nothing to do", report.to);
        return Ok(());
    }
    let would = if dryrun::is_active() {
        "would convert "
    } else {
        ""
    };
    println!("{would}notes: {} → {}", report.from, report.to);
    println!("  {} notes", report.notes);
    if !report.buckets_created.is_empty() {
        println!("  {} bucket files created", report.buckets_created.len());
    }
    if !report.buckets_removed.is_empty() {
        println!("  {} bucket files removed", report.buckets_removed.len());
    }
    let others: Vec<&String> = report
        .files_written
        .iter()
        .filter(|f| !f.starts_with("notes/"))
        .collect();
    if !others.is_empty() {
        println!("  rewrote:");
        for f in others {
            println!("    frame/{f}");
        }
    }
    if let Some((path, size)) = &report.largest_bucket {
        println!(
            "  largest bucket: frame/{path} ({})",
            human_bytes(*size as u64)
        );
    }
    for (path, size) in &report.oversized {
        println!(
            "  warning: frame/{path} is {} — consider a smaller --width before committing",
            human_bytes(*size as u64)
        );
    }
    if report.empty_notes_dropped > 0 {
        println!(
            "  dropped {} empty note: fields",
            report.empty_notes_dropped
        );
    }
    if !report.joined.is_empty() {
        println!(
            "  joined two or more note: fields into one, separated by a blank line: {}",
            report.joined.join(", ")
        );
    }
    if !report.non_canonical.is_empty() {
        println!(
            "  {} task(s) were not in canonical form and were rewritten, so converting back will not give the same bytes for them: {}",
            report.non_canonical.len(),
            report.non_canonical.join(", ")
        );
        println!("  (run `fr clean --normalize` first if you want an exact round trip)");
    }
    if !report.orphans.is_empty() {
        println!(
            "  {} note(s) match no task and were kept in their buckets: {} (see `fr check`)",
            report.orphans.len(),
            report.orphans.join(", ")
        );
    }
    if dryrun::is_active() {
        return Ok(());
    }
    println!();
    println!("Commit the result as a single commit. To undo, revert that commit.");
    println!("Merge or rebase other worktrees and branches onto it soon; `fr check` reports");
    println!("notes a branch from before the conversion brings back inline.");
    Ok(())
}

fn human_bytes(n: u64) -> String {
    if n >= 1024 * 1024 {
        format!("{:.1} MB", n as f64 / (1024.0 * 1024.0))
    } else if n >= 1024 {
        format!("{} KB", n / 1024)
    } else {
        format!("{n} bytes")
    }
}

/// Why this binary will not write a project whose `format` is newer than it.
fn format_refusal(project: &Project) -> String {
    format!(
        "this project uses format {} and this fr understands up to {}; upgrade fr before \
         changing it",
        project.config.format.unwrap_or(0),
        crate::model::config::FORMAT_SUPPORTED
    )
}

/// Complete any interrupted operation. The project lock must already be held.
///
/// **Skipped outright under `--dry-run`, rather than left to the write barrier.**
/// Recovery is not one write but a write and a re-read: `recover_pending` moves
/// files and then the project is reloaded from disk. With the writes suppressed
/// the reload returns the *un*-recovered project, silently dropping the repair
/// from the in-memory copy the preview is then computed against. Better to
/// decline, and say so — a preview against a half-finished operation is a preview
/// of something that is not going to happen.
fn recover_under_lock(project: &mut Project) -> Result<(), Box<dyn std::error::Error>> {
    if dryrun::is_active() {
        if crate::io::inflight::read(&project.frame_dir).is_some() {
            eprintln!(
                "warning: an interrupted operation is pending, and a dry run will not \
                 complete it.\n  This preview is against the project as it stands. \
                 Re-run without --dry-run to recover first."
            );
        }
        return Ok(());
    }
    if let Some(outcome) = crate::ops::recover::recover_pending(project) {
        match &outcome {
            crate::ops::recover::Outcome::AlreadyComplete { .. } => {}
            crate::ops::recover::Outcome::Completed { operation, steps } => {
                eprintln!("recovered an interrupted `fr {operation}`:");
                for step in steps {
                    eprintln!("  {step}");
                }
            }
            crate::ops::recover::Outcome::Indeterminate { operation, reason } => {
                eprintln!(
                    "warning: an interrupted `fr {operation}` could not be completed \
                     automatically:\n  {reason}\n  see `fr check` and `fr recovery`"
                );
            }
        }
        *project = project_io::load_project(&project.root)?;
    }

    Ok(())
}

/// Resolve this clone's minting namespace for a CLI mint command, auto-claiming
/// a token on first use and announcing it once to stderr (so stdout stays clean
/// for the minted ID). A frontier-empty error aborts the mint, creating nothing.
/// The project lock must already be held.
fn resolve_mint_namespace(
    frame_dir: &std::path::Path,
) -> Result<Option<crate::model::task_id::Token>, Box<dyn std::error::Error>> {
    let resolved = actors::resolve_actor_token(frame_dir)?;
    if let Some(msg) = resolved.announcement {
        // The claim itself is suppressed by the write barrier, so under a dry run
        // the announcement is describing something that has not happened.
        if dryrun::is_active() {
            eprintln!("would claim a token: {}", msg);
        } else {
            eprintln!("{}", msg);
        }
    }
    Ok(crate::model::task_id::actor_namespace(&resolved.token))
}

/// Report a task-writing command on whichever surface was asked for.
///
/// One helper rather than the fork written out in each of sixteen handlers —
/// `--json` on a write command is a category, not sixteen decisions, and writing
/// it sixteen times is how the surface drifted into a patchwork before
/// `JSON_SURFACE` existed to measure it.
///
/// `human` is a closure so the human line is still built where the handler knows
/// its own wording, and is not built at all under `--json`.
fn report_task_write(
    json: bool,
    command: &'static str,
    changed: bool,
    track: Option<&str>,
    tasks: Vec<&Task>,
    human: impl FnOnce(),
) -> Result<(), Box<dyn std::error::Error>> {
    report_task_write_with(
        json,
        command,
        changed,
        track,
        tasks,
        WriteNotice::default(),
        human,
    )
}

/// The advisory half of a write report: what the write cost, and what the
/// caller should notice about it. Fifteen of the sixteen write commands have
/// nothing to say here, which is why [`report_task_write`] keeps its shape and
/// this is the variant rather than the other way round.
#[derive(Default)]
struct WriteNotice {
    displaced_bytes: Option<usize>,
    warnings: Vec<String>,
}

/// [`report_task_write`], plus what the write destroyed on its way through.
///
/// The warnings go to **stderr, after the result line**, so that a human reads
/// what happened and then why to look at it, and a caller parsing stdout is
/// unaffected either way. Under `--json` they travel in the object instead —
/// a warning a program cannot see is one that only reaches the surface that
/// was already going to notice.
fn report_task_write_with(
    json: bool,
    command: &'static str,
    changed: bool,
    track: Option<&str>,
    tasks: Vec<&Task>,
    notice: WriteNotice,
    human: impl FnOnce(),
) -> Result<(), Box<dyn std::error::Error>> {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&TaskWriteJson {
                command,
                changed,
                dry_run: dryrun::is_active(),
                would_write: would_write_paths(),
                track: track.map(str::to_string),
                tasks: tasks.into_iter().map(task_to_json).collect(),
                displaced_bytes: notice.displaced_bytes,
                warnings: notice.warnings,
            })?
        );
    } else {
        human();
        for warning in &notice.warnings {
            eprintln!("warning: {}", warning);
        }
    }
    Ok(())
}

/// The same, one level up.
fn report_track_write(
    json: bool,
    command: &'static str,
    changed: bool,
    track: TrackInfoJson,
    human: impl FnOnce(),
) -> Result<(), Box<dyn std::error::Error>> {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&TrackWriteJson {
                command,
                changed,
                dry_run: dryrun::is_active(),
                would_write: would_write_paths(),
                track,
            })?
        );
    } else {
        human();
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// The `--dry-run` surface
// ---------------------------------------------------------------------------

/// The files this run changed, as a reader would name them.
///
/// Relative to the working directory where they are under it: the list is read
/// next to the command that produced it, and `frame/tracks/main.md` is the name
/// the reader already has for the file.
///
/// Under `-C` that name comes from the named project instead, which is the same
/// rule: the reader's frame of reference is the project the list is about, and
/// relativizing it against an unrelated working directory only produced absolute
/// paths.
///
/// **Drains the ledger**, so exactly one surface may call it per run.
fn changed_paths() -> Vec<String> {
    let base = project_dir_override().or_else(|| std::env::current_dir().ok());
    dryrun::changed()
        .iter()
        .map(|p| {
            let shown = base
                .as_ref()
                .and_then(|c| p.strip_prefix(c).ok())
                .unwrap_or(p.as_path());
            shown.display().to_string()
        })
        .collect()
}

/// The files a run changed that the reader is going to be **committing**.
///
/// Two exclusions, both from rules frame already keeps.
///
/// *Outside the project root* — the global registry at
/// `~/.config/frame/projects.toml`, which every command touches on its way past.
/// It is machine state about which projects exist, it is not in anyone's repo,
/// and telling a reader to commit it would be wrong.
///
/// *Anything under a dot-prefixed component* — `frame/.actor`, `frame/.ids.toml`,
/// the frontier and recovery log under `.git/`. This is the same rule
/// `.gitignore` coverage rests on ([`project_io::gitignore_pattern`]): every
/// working-copy-local frame file is a dotfile, and **nothing under `frame/` that
/// needs committing may start with a dot**. Testing the shape rather than
/// enumerating [`project_io::LOCAL_ONLY_FRAME_FILES`] means the next local file
/// added is covered before anyone remembers this list exists.
///
/// **Drains the ledger.** Same contract as [`would_write_paths`], and the two
/// must not both be called for one run.
fn committed_changed_paths(root: &Path) -> Vec<String> {
    dryrun::changed()
        .iter()
        .filter_map(|p| {
            let rel = p.strip_prefix(root).ok()?;
            let hidden = rel
                .components()
                .any(|c| c.as_os_str().to_string_lossy().starts_with('.'));
            (!hidden).then(|| rel.display().to_string())
        })
        .collect()
}

/// The `would_write` field: what a **preview** would have changed, and nothing
/// on a live run.
///
/// The ledger now records both, so this is where the field's documented meaning
/// is kept — `would_write` says what did not happen, and a real run's files are
/// reported by whoever is reporting them (see [`report_clean_files`]). Drains
/// either way, so a live run does not leave its files for the next reader.
///
/// `--json` calls this, embedding the list in its document; the human surface
/// leaves it for [`print_dry_run_trailer`] at the end of dispatch.
fn would_write_paths() -> Vec<String> {
    let paths = changed_paths();
    if dryrun::is_active() {
        paths
    } else {
        Vec::new()
    }
}

/// Close a human-surface dry run by saying what it did not do.
///
/// Printed once, from dispatch, rather than by each handler: the handler's own
/// output already says what the command would have done, and this says only that
/// it did not happen. Wording follows `fr git setup --dry-run`, which said it
/// first.
pub fn print_dry_run_trailer() {
    let paths = would_write_paths();
    println!();
    if paths.is_empty() {
        println!("dry run — nothing was written, and nothing would change.");
        return;
    }
    println!("dry run — nothing was written. Would change:");
    for path in &paths {
        println!("  {path}");
    }
    println!("Re-run without --dry-run to apply.");
}

/// Add the dry-run fields to a hand-built `--json` document.
///
/// The two shared shapes ([`TaskWriteJson`], [`TrackWriteJson`]) carry the fields
/// as typed members; the commands that build a document by hand get them here, so
/// every write command answers the same two questions in the same words.
fn with_dry_run(mut value: serde_json::Value) -> serde_json::Value {
    if let Some(map) = value.as_object_mut() {
        map.insert("dry_run".to_string(), dryrun::is_active().into());
        map.insert("would_write".to_string(), would_write_paths().into());
    }
    value
}

/// The project as it stands after a config write — re-read from disk, or, under
/// a dry run where the write did not land, the in-memory config carried across.
///
/// The three track commands that edit `project.toml` all reload afterwards,
/// because the change went through the document rather than their own copy. With
/// the write suppressed that reload returns the *old* config, and the command
/// would report the state it was about to change away from. This is the one place
/// the barrier is not transparent: a handler that reads back what it wrote has to
/// be told.
fn after_config_write(
    project: Project,
    config: crate::model::config::ProjectConfig,
) -> Result<Project, Box<dyn std::error::Error>> {
    if dryrun::is_active() {
        let mut previewed = project;
        previewed.config = config;
        return Ok(previewed);
    }
    Ok(load_project_cwd()?)
}

/// One track as `fr tracks --json` describes it.
///
/// Shared with the track-writing commands so `fr track shelve --json` reports a
/// track in the same shape a listing does, rather than a second track shape.
/// Returns `None` for a track the config no longer names — which is what
/// `fr track delete` leaves behind, and the caller reports as gone.
fn track_info_json(project: &Project, track_id: &str) -> Option<TrackInfoJson> {
    let tc = project.config.tracks.iter().find(|t| t.id == track_id)?;
    let stats = find_track(project, track_id)
        .map(track_ops::task_counts)
        .unwrap_or_default();
    Some(TrackInfoJson {
        id: tc.id.clone(),
        name: tc.name.clone(),
        state: tc.state.clone(),
        cc_focus: if project.config.agent.cc_focus.as_deref() == Some(track_id) {
            Some(true)
        } else {
            None
        },
        stats: stats_to_json(&stats),
    })
}

/// A task as it stands, so a handler can say afterwards whether it changed.
fn snapshot(project: &Project, track_id: &str, task_id: &str) -> Option<Task> {
    find_track(project, track_id)
        .and_then(|t| task_ops::find_task_in_track(t, task_id))
        .cloned()
}

/// Report a write that touched one task, comparing it against [`snapshot`].
///
/// The comparison is `Task`'s own `PartialEq`, which ignores `source_text` and
/// `dirty` — so it answers "does the project differ", not "did a byte move".
/// That is the question `changed` exists for: `fr tag T-1 add cc` on a task
/// already tagged `cc` succeeds and changes nothing, and a caller deciding
/// whether to commit needs those distinguished.
fn report_task_change(
    json: bool,
    command: &'static str,
    project: &Project,
    track_id: &str,
    task_id: &str,
    before: Option<Task>,
    human: impl FnOnce(),
) -> Result<(), Box<dyn std::error::Error>> {
    report_task_change_with(
        json,
        command,
        project,
        track_id,
        task_id,
        before,
        WriteNotice::default(),
        human,
    )
}

/// [`report_task_change`], carrying what the write destroyed. See
/// [`report_task_write_with`].
#[allow(clippy::too_many_arguments)]
fn report_task_change_with(
    json: bool,
    command: &'static str,
    project: &Project,
    track_id: &str,
    task_id: &str,
    before: Option<Task>,
    mut notice: WriteNotice,
    human: impl FnOnce(),
) -> Result<(), Box<dyn std::error::Error>> {
    let after =
        find_track(project, track_id).and_then(|t| task_ops::find_task_in_track(t, task_id));
    let changed = before.as_ref() != after;

    // Where the write landed, when that is somewhere nobody is looking. A
    // shelved track still takes every write to a task already in it — that is
    // `track_ops::shows_in_default_views`, not a refusal — but `fr list`,
    // `fr ready` and `fr search` all skip it, and `WOR-1 note updated` reads
    // exactly like the same line from a live track. Said here rather than in
    // each handler because the question is about the destination, which is a
    // property of this call's `track_id` and of nothing the seven commands
    // reporting through here disagree about.
    //
    // Stated as a location and not as an outcome, so it holds for the write
    // that changed nothing as well; `--dry-run` gets it too, since arriving
    // before the write is the whole point of an advisory.
    if let Some(state) = track_state(project, track_id)
        && !track_ops::shows_in_default_views(state)
    {
        notice.warnings.push(format!(
            "{task_id} is in {state} track '{track_id}' — `fr list`, `fr ready` \
             and `fr search` hide it until `fr track activate {track_id}`"
        ));
    }

    report_task_write_with(
        json,
        command,
        changed,
        Some(track_id),
        after.into_iter().collect(),
        notice,
        human,
    )
}

/// Refuse to prompt when nobody is there to answer.
///
/// `--json` says the caller is a program. A confirmation prompt then blocks on a
/// stdin that will never carry an answer, and auto-confirming instead would let
/// `--json` silently escalate a destructive command. Failing fast with the flag
/// that grants permission is the only option that is neither.
fn refuse_to_prompt(json: bool, what: &str) -> Result<(), Box<dyn std::error::Error>> {
    if json {
        return Err(format!("confirmation required for {what}: pass --yes with --json").into());
    }
    Ok(())
}

fn cmd_add(args: AddArgs, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    dryrun::arm(args.dry_run);
    let (mut project, _lock) = lock_and_load()?;

    reject_add_to_shelved(&project, &args.track)?;

    let prefix = track_prefix(&project, &args.track)
        .ok_or_else(|| format!("no ID prefix configured for track '{}'", args.track))?
        .to_string();
    let token = resolve_mint_namespace(&project.frame_dir)?;

    let position = if let Some(ref after_id) = args.after {
        task_ops::InsertPosition::After(after_id.clone())
    } else {
        task_ops::InsertPosition::Bottom
    };

    let frame_dir = project.frame_dir.clone();
    let limit = note_limit(&project);
    let track = find_track_mut(&mut project, &args.track)
        .ok_or_else(|| format!("track not found: {}", args.track))?;

    let mint = Mint::new(&frame_dir, &args.track, &prefix, token.as_ref());
    let id = task_ops::add_task(track, args.title.clone(), position, mint)?;

    // If --found-from, add a note
    if let Some(ref from_id) = args.found_from {
        task_ops::set_note(
            track,
            &id,
            format!("Found while working on {}", from_id),
            limit,
        )
        .map_err(explain_note_limit)?;
    }

    save_track(&project, &args.track)?;

    let created = find_track(&project, &args.track)
        .and_then(|t| task_ops::find_task_in_track(t, &id))
        .into_iter()
        .collect();
    report_task_write(json, "add", true, Some(&args.track), created, || {
        println!("{}", id)
    })
}

fn cmd_push(args: PushArgs, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    dryrun::arm(args.dry_run);
    let (mut project, _lock) = lock_and_load()?;

    reject_add_to_shelved(&project, &args.track)?;

    let prefix = track_prefix(&project, &args.track)
        .ok_or_else(|| format!("no ID prefix configured for track '{}'", args.track))?
        .to_string();
    let token = resolve_mint_namespace(&project.frame_dir)?;

    let frame_dir = project.frame_dir.clone();
    let track = find_track_mut(&mut project, &args.track)
        .ok_or_else(|| format!("track not found: {}", args.track))?;

    let id = task_ops::add_task(
        track,
        args.title.clone(),
        task_ops::InsertPosition::Top,
        Mint::new(&frame_dir, &args.track, &prefix, token.as_ref()),
    )?;

    save_track(&project, &args.track)?;

    let created = find_track(&project, &args.track)
        .and_then(|t| task_ops::find_task_in_track(t, &id))
        .into_iter()
        .collect();
    report_task_write(json, "push", true, Some(&args.track), created, || {
        println!("{}", id)
    })
}

fn cmd_sub(args: SubArgs, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    dryrun::arm(args.dry_run);
    let (mut project, _lock) = lock_and_load()?;

    // Find which track the parent task is in
    let track_id = find_task_track(&project, &args.id)
        .ok_or_else(|| task_not_found(&project.frame_dir, &args.id))?
        .to_string();
    reject_add_to_shelved(&project, &track_id)?;
    let token = resolve_mint_namespace(&project.frame_dir)?;

    let track = find_track_mut(&mut project, &track_id)
        .ok_or_else(|| format!("track not found: {}", track_id))?;

    let sub_id = task_ops::add_subtask(track, &args.id, args.title, token.as_ref())?;

    save_track(&project, &track_id)?;

    let created = find_track(&project, &track_id)
        .and_then(|t| task_ops::find_task_in_track(t, &sub_id))
        .into_iter()
        .collect();
    report_task_write(json, "sub", true, Some(&track_id), created, || {
        println!("{}", sub_id)
    })
}

fn cmd_inbox_add(args: InboxCmd, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    dryrun::arm(args.dry_run);
    let (mut project, _lock) = lock_and_load()?;

    let text = args.text.unwrap(); // We know it's Some from dispatch
    let inbox = project.inbox.get_or_insert_with(|| Inbox {
        header_lines: vec!["# Inbox".to_string(), String::new()],
        items: Vec::new(),
        // A file frame is creating, so frame picks: LF, like everything else
        // it writes from scratch.
        eol: crate::parse::LineEnding::default(),
    });

    inbox_ops::add_inbox_item(inbox, text.clone(), args.tag, args.note);

    project_io::save_inbox(&project.frame_dir, inbox)?;

    if json {
        // The item as `fr inbox --json` lists it, so the two agree. It went in
        // last, which is where `add_inbox_item` appends.
        let index = inbox.items.len();
        let item = inbox.items.last().map(|i| InboxItemJson {
            index,
            title: i.title.clone(),
            tags: i.tags.clone(),
            body: i.body.clone(),
        });
        println!("{}", serde_json::to_string_pretty(&item)?);
    } else {
        println!("added to inbox");
    }
    Ok(())
}

fn cmd_start(args: StartArgs, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    cmd_state(
        StateArgs {
            id: args.id,
            state: "active".to_string(),
            dry_run: args.dry_run,
        },
        json,
    )
}

fn cmd_done(args: DoneArgs, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    cmd_state(
        StateArgs {
            id: args.id,
            state: "done".to_string(),
            dry_run: args.dry_run,
        },
        json,
    )
}

fn cmd_state(args: StateArgs, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    dryrun::arm(args.dry_run);
    let (mut project, _lock) = lock_and_load()?;

    let new_state = parse_task_state(&args.state).map_err(Box::<dyn std::error::Error>::from)?;

    let track_id = find_task_track(&project, &args.id)
        .ok_or_else(|| task_not_found(&project.frame_dir, &args.id))?
        .to_string();

    // Taken before the write so the report can say whether anything changed.
    let before = snapshot(&project, &track_id, &args.id);

    // A shelved track is paused work — nothing in it should be marked active.
    // The same predicate the TUI asks, so both surfaces refuse the same thing.
    if new_state == TaskState::Active
        && let Some(state) = track_state(&project, &track_id)
        && !track_ops::accepts_active_tasks(state)
    {
        return Err(format!(
            "cannot mark '{}' active: its track '{track_id}' is {state}; \
             activate it first with `fr track activate {track_id}`",
            args.id
        )
        .into());
    }

    let track = find_track_mut(&mut project, &track_id)
        .ok_or_else(|| format!("track not found: {}", track_id))?;

    let task = task_ops::find_task_mut_in_track(track, &args.id)
        .ok_or_else(|| format!("task not found: {}", args.id))?;

    task_ops::set_state(task, new_state);

    // Put the task in the section its new state calls for. Asking where the
    // state belongs rather than listing `from → to` pairs is what makes this
    // total: the enumerated form here had no case for Done → Parked, so a
    // `[~]` task stayed sitting in `## Done`.
    {
        let track = find_track_mut(&mut project, &track_id)
            .ok_or_else(|| format!("track not found: {}", track_id))?;
        task_ops::reconcile_task_section(track, &args.id, new_state);
    }

    save_track(&project, &track_id)?;
    report_task_change(json, "state", &project, &track_id, &args.id, before, || {
        println!("{} → {}", args.id, args.state)
    })
}

fn cmd_tag(args: TagArgs, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    dryrun::arm(args.dry_run);
    let (mut project, _lock) = lock_and_load()?;

    let track_id = find_task_track(&project, &args.id)
        .ok_or_else(|| task_not_found(&project.frame_dir, &args.id))?
        .to_string();

    // Taken before the write so the report can say whether anything changed.
    let before = snapshot(&project, &track_id, &args.id);

    let track = find_track_mut(&mut project, &track_id)
        .ok_or_else(|| format!("track not found: {}", track_id))?;

    match args.action.as_str() {
        "add" => task_ops::add_tag(track, &args.id, &args.tag)?,
        "rm" => task_ops::remove_tag(track, &args.id, &args.tag)?,
        other => return Err(format!("unknown action '{}' (expected: add, rm)", other).into()),
    }

    save_track(&project, &track_id)?;
    report_task_change(json, "tag", &project, &track_id, &args.id, before, || {
        println!("{} tag {} {}", args.id, args.action, args.tag)
    })
}

fn cmd_dep(args: DepArgs, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    dryrun::arm(args.dry_run);
    let (mut project, _lock) = lock_and_load()?;

    let track_id = find_task_track(&project, &args.id)
        .ok_or_else(|| task_not_found(&project.frame_dir, &args.id))?
        .to_string();

    // Taken before the write so the report can say whether anything changed.
    let before = snapshot(&project, &track_id, &args.id);

    match args.action.as_str() {
        "add" => {
            let all_tracks_snapshot: Vec<_> = project.tracks.clone();
            let track = find_track_mut(&mut project, &track_id)
                .ok_or_else(|| format!("track not found: {}", track_id))?;
            task_ops::add_dep(track, &args.id, &args.dep_id, &all_tracks_snapshot)?;
        }
        "rm" => {
            let track = find_track_mut(&mut project, &track_id)
                .ok_or_else(|| format!("track not found: {}", track_id))?;
            task_ops::remove_dep(track, &args.id, &args.dep_id)?;
        }
        other => return Err(format!("unknown action '{}' (expected: add, rm)", other).into()),
    }

    save_track(&project, &track_id)?;
    report_task_change(json, "dep", &project, &track_id, &args.id, before, || {
        println!("{} dep {} {}", args.id, args.action, args.dep_id)
    })
}

fn cmd_note(args: NoteArgs, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    use crate::model::config::ByteSize;
    dryrun::arm(args.dry_run);

    // Resolved before the project is touched: every way this fails is a way the
    // caller did not supply note text, and none of them should take the lock.
    let text = note_text(&args)?;

    let (mut project, _lock) = lock_and_load()?;

    let track_id = find_task_track(&project, &args.id)
        .ok_or_else(|| task_not_found(&project.frame_dir, &args.id))?
        .to_string();

    // Taken before the write so the report can say whether anything changed.
    let before = snapshot(&project, &track_id, &args.id);
    let prior_note = before.as_ref().and_then(task_note).unwrap_or_default();

    let limit = note_limit(&project);
    let track = find_track_mut(&mut project, &track_id)
        .ok_or_else(|| format!("track not found: {}", track_id))?;

    if args.replace {
        task_ops::set_note(track, &args.id, text.clone(), limit).map_err(explain_note_limit)?;
    } else {
        task_ops::append_note(track, &args.id, text.clone(), limit).map_err(explain_note_limit)?;
    }

    save_track(&project, &track_id)?;

    // What the replacement cost. A note that survives verbatim inside the new
    // text displaced nothing — that is a read-modify-write, which is the shape
    // `--replace` is *supposed* to have — so the sizes are reported only when
    // content actually went away.
    let displaced = args.replace && !prior_note.is_empty() && !text.contains(&prior_note);
    let mut notice = if displaced {
        let (was, now) = (prior_note.len(), text.len());
        let mut warnings = Vec::new();
        if task_ops::looks_like_clobbered_note(was, now) {
            warnings.push(format!(
                "{} note replaced {} with {} — if that was meant as a flag or a \
                 filename rather than note text, the previous note is still in git",
                args.id,
                ByteSize(was as u64).human(),
                ByteSize(now as u64).human(),
            ));
        }
        WriteNotice {
            displaced_bytes: Some(was),
            warnings,
        }
    } else {
        WriteNotice::default()
    };

    // The soft limit, on every write that leaves the note past it — the write
    // itself is never refused for this. Read back off the task rather than
    // computed from `text`, because an append joins with a blank line and a
    // `--replace` does not, and this number has to be the one `fr check` will
    // later measure off disk. Fires under `--dry-run` too: the in-memory write
    // has happened, and the whole value of the warning is arriving before the
    // note is that size.
    //
    // It fires on a shrinking write as well, which is deliberate — a note over
    // the threshold is over it, and a curation done in stages should keep being
    // told there is more to do until there isn't.
    let resulting = snapshot(&project, &track_id, &args.id)
        .as_ref()
        .and_then(task_note)
        .map(|n| n.len())
        .unwrap_or(0);
    let soft_limit = project
        .config
        .limits
        .note_soft_max_bytes
        .map(|b| b.bytes() as usize);
    if task_ops::note_wants_curation(resulting, soft_limit) {
        notice.warnings.push(format!(
            "{} note is {}, past the {} soft limit (limits.note_soft_max_bytes) — \
             `fr check` reports it until it is edited down",
            args.id,
            ByteSize(resulting as u64).human(),
            ByteSize(soft_limit.unwrap_or(0) as u64).human(),
        ));
    }

    let human_line = if displaced {
        format!(
            "{} note replaced ({} → {})",
            args.id,
            ByteSize(prior_note.len() as u64).human(),
            ByteSize(text.len() as u64).human(),
        )
    } else {
        format!("{} note updated", args.id)
    };

    report_task_change_with(
        json,
        "note",
        &project,
        &track_id,
        &args.id,
        before,
        notice,
        || println!("{}", human_line),
    )
}

/// A task's note, if it has one.
fn task_note(task: &Task) -> Option<String> {
    task.metadata.iter().find_map(|m| match m {
        Metadata::Note(n) => Some(n.clone()),
        _ => None,
    })
}

/// The note text a `fr note` invocation is asking to write.
///
/// Either the argument or `--file`, never both — clap enforces that, and that
/// one of them is present.
fn note_text(args: &NoteArgs) -> Result<String, Box<dyn std::error::Error>> {
    let Some(path) = &args.file else {
        let text = args.text.clone().unwrap_or_default();
        reject_flag_as_note_text(&text)?;
        return Ok(text);
    };

    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("could not read {}: {}", path.display(), e))?;

    // One trailing newline, not all of them: every editor ends a file with one
    // and no note wants to begin its life with a blank line on the end, but a
    // note that deliberately ends in blank lines keeps the rest.
    let text = raw.strip_suffix('\n').unwrap_or(&raw);
    let text = text.strip_suffix('\r').unwrap_or(text);

    // A file with nothing in it is a step upstream that produced nothing, not a
    // request to blank the note — and under `--replace` the difference is the
    // whole note. Refusing costs a caller who really wants an empty note one
    // explicit `fr note ID "" --replace`.
    if text.trim().is_empty() {
        return Err(format!(
            "{} is empty — nothing was written. To clear a note, pass an empty \
             argument: fr note {} \"\" --replace",
            path.display(),
            args.id,
        )
        .into());
    }

    Ok(text.to_string())
}

/// Refuse note text that is one of this command's own flags.
///
/// Two spellings reach the text argument as ordinary values rather than being
/// rejected as unknown flags, and both are silent when they land: a bare `-`,
/// which every other tool reads as "stdin" and frame does not, and anything
/// after a `--` terminator, which swallows the flag that followed it — `fr note
/// ID -- --replace` stores the string `--replace` *and* appends rather than
/// replacing. Both have destroyed real notes.
///
/// Deliberately an exact-match list and not a "starts with `-`" rule: a note is
/// markdown, and a markdown bullet list starts with `-`. The rule that keeps
/// those out of the text argument is clap's own, and `--file` is the way past
/// it.
fn reject_flag_as_note_text(text: &str) -> Result<(), Box<dyn std::error::Error>> {
    const FLAG_SPELLINGS: &[&str] = &[
        "-",
        "--replace",
        "--file",
        "--dry-run",
        "--json",
        "--project-dir",
    ];
    if !FLAG_SPELLINGS.contains(&text) {
        return Ok(());
    }
    Err(format!(
        "\"{}\" is a flag, not note text — nothing was written.\n       \
         frame does not read notes from stdin; pass the text as an argument, or \
         `--file PATH` for anything multi-line or starting with `-`",
        text,
    )
    .into())
}

/// `[limits]`' note settings as the ops layer wants them.
fn note_limit(project: &crate::model::project::Project) -> task_ops::NoteLimits {
    let limits = &project.config.limits;
    task_ops::NoteLimits {
        max_bytes: limits.note_max_bytes.map(|b| b.bytes() as usize),
        repeat_bytes: limits.note_repeat_bytes.map(|b| b.bytes() as usize),
    }
}

/// Render a refused note write in the units a human reads.
///
/// The message says what the sizes are and which knob decided, and stops there.
/// It deliberately does not suggest where the text should go instead: what
/// belongs in a note is a project's own call, and an error string that proposes
/// a destination is one an agent will follow literally — moving the bloat
/// rather than not writing it.
fn explain_note_limit(err: task_ops::TaskError) -> Box<dyn std::error::Error> {
    use crate::model::config::ByteSize;
    match err {
        task_ops::TaskError::NoteRepeatsExisting {
            task_id,
            excerpt,
            repeated_bytes,
        } => format!(
            "{} note already contains this text ({}):\n         \"{}…\"\n       \
             nothing was written — `fr note` appends. Send only what is new; or \
             `--replace` to discard the whole note and write this in its place.",
            task_id,
            ByteSize(repeated_bytes as u64).human(),
            excerpt.replace('\n', " "),
        )
        .into(),
        task_ops::TaskError::NoteTooLarge {
            task_id,
            would_be,
            current,
            limit,
        } => {
            let mut msg = format!(
                "{} note would be {}; limit is {} (limits.note_max_bytes)\n       \
                 nothing was written — shorten what you were going to say and retry",
                task_id,
                ByteSize(would_be as u64).human(),
                ByteSize(limit as u64).human(),
            );
            // A note already past the limit is a different situation from one
            // arriving over it, and the way out is different too — say so,
            // rather than leaving `--replace` to be deduced from a bare number.
            if current > limit {
                msg.push_str(&format!(
                    "\n       this note is already {}, from before the limit: any write \
                     leaving it shorter\n       is allowed, so it can be edited down in \
                     stages. `--replace` discards it entirely.",
                    ByteSize(current as u64).human(),
                ));
            }
            msg.into()
        }
        other => Box::new(other),
    }
}

/// Refuse paths with no file behind them, naming every one.
///
/// `fr check` reports a broken ref as an *error*, so writing one without a word
/// would be frame creating work for itself: the typo is cheapest to fix at the
/// moment it is typed, and an agent piping this into a script sees a non-zero
/// exit rather than a warning scrolling past. `--force` is for the legitimate
/// case the check cannot tell apart — a reference to a file about to be written.
fn reject_missing_paths(
    project_root: &std::path::Path,
    paths: &[String],
    force: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    if force {
        return Ok(());
    }
    let missing: Vec<&String> = paths
        .iter()
        .filter(|p| !refs::exists(project_root, p))
        .collect();
    match missing.len() {
        0 => Ok(()),
        1 => Err(format!(
            "no such file: {}\n  (pass --force to add it anyway)",
            missing[0]
        )
        .into()),
        _ => {
            let list = missing
                .iter()
                .map(|p| format!("\n  {}", p))
                .collect::<String>();
            Err(format!(
                "no such files:{}\n  (pass --force to add them anyway)",
                list
            )
            .into())
        }
    }
}

/// Refuse paths the project cannot point at, naming every one and why.
///
/// Separate from [`reject_missing_paths`] and checked *before* it, because these
/// are the opposite failure: the file is there, and that is exactly what makes
/// the ref look fine until someone else clones the project. Reporting
/// `no such file` for `../typo.md` would name the lesser of its two problems.
fn reject_uncontained_paths(
    paths: &[String],
    force: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    if force {
        return Ok(());
    }
    let bad: Vec<(&String, refs::PathRejection)> = paths
        .iter()
        .filter_map(|p| refs::containment(p).map(|r| (p, r)))
        .collect();
    match bad.len() {
        0 => Ok(()),
        1 => Err(format!(
            "{} {}\n  (pass --force to add it anyway)",
            bad[0].0,
            bad[0].1.reason()
        )
        .into()),
        _ => {
            let list = bad
                .iter()
                .map(|(p, r)| format!("\n  {} {}", p, r.reason()))
                .collect::<String>();
            Err(format!(
                "these paths cannot be stored:{}\n  (pass --force to add them anyway)",
                list
            )
            .into())
        }
    }
}

/// Refuse paths git is ignoring, naming every one.
///
/// Checked last of the three, because it is the only one that needs the file to
/// be there: a path that does not resolve is already reported as missing, and
/// asking git about it would answer a different question. Outside a repo, or
/// with `git` unavailable, this is a no-op — frame cannot tell, so it does not
/// guess.
fn reject_ignored_paths(
    project_root: &std::path::Path,
    paths: &[String],
    force: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    if force {
        return Ok(());
    }
    let bad = refs::ignored(project_root, paths);
    let reason = refs::PathRejection::Ignored.reason();
    match bad.len() {
        0 => Ok(()),
        1 => Err(format!("{} {}\n  (pass --force to add it anyway)", bad[0], reason).into()),
        _ => {
            let list = bad
                .iter()
                .map(|p| format!("\n  {} {}", p, reason))
                .collect::<String>();
            Err(format!(
                "these paths cannot be stored:{}\n  (pass --force to add them anyway)",
                list
            )
            .into())
        }
    }
}

fn cmd_ref(args: PathFieldArgs, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    cmd_path_field(PathField::Ref, args, json)
}

fn cmd_spec(args: PathFieldArgs, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    cmd_path_field(PathField::Spec, args, json)
}

/// `fr ref` and `fr spec`, which differ only in the field they write.
///
/// The action is explicit — `add`, `rm` or `set` — matching `fr tag` and
/// `fr dep`, the other two list-valued fields. `add` is the safe default to
/// reach for: it needs no read of the current list, so two writers adding
/// different paths to one task do not clobber each other, and it cannot
/// silently discard a list the caller did not know was there.
fn cmd_path_field(
    field: PathField,
    args: PathFieldArgs,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    dryrun::arm(args.dry_run);
    let key = field.key();
    let (mut project, _lock) = lock_and_load()?;

    // `rm` deliberately skips both checks: a path is most worth removing
    // precisely when the file behind it is gone, and refusing to remove an
    // uncontained ref would trap it in the file forever. `rm` still normalizes,
    // so it reaches whichever spelling is stored.
    if matches!(args.action.as_str(), "add" | "set") {
        reject_uncontained_paths(&args.paths, args.force)?;
        reject_missing_paths(&project.root, &args.paths, args.force)?;
        reject_ignored_paths(&project.root, &args.paths, args.force)?;
    }

    let track_id = find_task_track(&project, &args.id)
        .ok_or_else(|| task_not_found(&project.frame_dir, &args.id))?
        .to_string();

    // Taken before the write so the report can say whether anything changed.
    let before = snapshot(&project, &track_id, &args.id);

    let track = find_track_mut(&mut project, &track_id)
        .ok_or_else(|| format!("track not found: {}", track_id))?;

    let message = match args.action.as_str() {
        "add" => {
            let added = task_ops::add_paths(track, &args.id, field, &args.paths)?;
            if added.is_empty() {
                format!("{} {} unchanged (already present)", args.id, key)
            } else {
                format!("{} {} added: {}", args.id, key, added.join(", "))
            }
        }
        "rm" => {
            let removed = task_ops::remove_paths(track, &args.id, field, &args.paths)?;
            if removed.is_empty() {
                format!("{} {} unchanged (not present)", args.id, key)
            } else {
                format!("{} {} removed: {}", args.id, key, removed.join(", "))
            }
        }
        "set" => {
            // Report what was stored, not what was asked for: normalization and
            // dedup can both make the two differ.
            let stored = task_ops::set_paths(track, &args.id, field, args.paths.clone())?;
            format!("{} {} set: {}", args.id, key, stored.join(", "))
        }
        other => {
            return Err(format!("unknown action '{}' (expected: add, rm, set)", other).into());
        }
    };

    save_track(&project, &track_id)?;
    report_task_change(json, key, &project, &track_id, &args.id, before, || {
        println!("{}", message)
    })
}

fn cmd_title(args: TitleArgs, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    dryrun::arm(args.dry_run);
    let (mut project, _lock) = lock_and_load()?;

    let track_id = find_task_track(&project, &args.id)
        .ok_or_else(|| task_not_found(&project.frame_dir, &args.id))?
        .to_string();

    // Taken before the write so the report can say whether anything changed.
    let before = snapshot(&project, &track_id, &args.id);

    let track = find_track_mut(&mut project, &track_id)
        .ok_or_else(|| format!("track not found: {}", track_id))?;

    task_ops::edit_title(track, &args.id, args.title.clone())?;

    save_track(&project, &track_id)?;
    report_task_change(json, "title", &project, &track_id, &args.id, before, || {
        println!("{} title updated", args.id)
    })
}

fn cmd_edit(args: EditArgs, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    use crate::io::editor::{self, Edited};
    use crate::tui::fields;

    dryrun::arm(args.dry_run);
    editor::require_terminal()?;
    // Read without the lock: the editor stays open as long as the user likes,
    // and holding the lock that long would stall every other writer.
    let project = load_project_cwd()?;
    let track_id = find_task_track(&project, &args.id)
        .ok_or_else(|| task_not_found(&project.frame_dir, &args.id))?
        .to_string();
    let task = snapshot(&project, &track_id, &args.id)
        .ok_or_else(|| task_not_found(&project.frame_dir, &args.id))?;
    let hints = project.config.ui.editor_hints.unwrap_or(true);
    let tags = if hints {
        let theme = crate::tui::theme::Theme::from_config(&project.config.ui);
        crate::tui::app::all_tags(&project, &theme)
    } else {
        Vec::new()
    };
    let template = fields::template_for_task(&task, hints, &tags);

    let (parsed, tmp) =
        match editor::edit_until_valid(&template, |run| run(), fields::parse_template)? {
            Edited::Saved(parsed, tmp) => (parsed, tmp),
            Edited::Unchanged => {
                return report_task_change(
                    json,
                    "edit",
                    &project,
                    &track_id,
                    &args.id,
                    Some(task),
                    || println!("{} unchanged", args.id),
                );
            }
            Edited::Cancelled => {
                return Err("edit cancelled: the editor exited non-zero; nothing was saved".into());
            }
        };
    // The temp file holds the only copy of the user's text once a step fails.
    let keep = |tmp: tempfile::NamedTempFile| {
        tmp.keep()
            .map(|(_, p)| p.display().to_string())
            .unwrap_or_else(|e| format!("nowhere ({e})"))
    };

    // Re-read under the lock, so anything written while the editor was open
    // stays, and the task is found wherever it is now.
    let (mut project, _lock) = lock_and_load()?;
    let Some(track_id) = find_task_track(&project, &args.id).map(str::to_string) else {
        let gone = task_not_found(&project.frame_dir, &args.id);
        return Err(format!("{gone}; your edit is kept in {}", keep(tmp)).into());
    };
    let before = snapshot(&project, &track_id, &args.id);
    let track = find_track_mut(&mut project, &track_id)
        .ok_or_else(|| format!("track not found: {}", track_id))?;
    let task = task_ops::find_task_mut_in_track(track, &args.id)
        .ok_or_else(|| format!("task not found: {}", args.id))?;
    if fields::apply_template(task, &parsed)
        && let Err(e) = save_track(&project, &track_id)
    {
        return Err(format!("{e}; your edit is kept in {}", keep(tmp)).into());
    }
    report_task_change(json, "edit", &project, &track_id, &args.id, before, || {
        println!("{} updated", args.id)
    })
}

fn cmd_mv(args: MvArgs, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    dryrun::arm(args.dry_run);
    let (mut project, _lock) = lock_and_load()?;
    // Taken before the tracks are borrowed mutably below.
    let frame_dir = project.frame_dir.clone();

    // Flag conflicts (`--track` against either reparent flag, and the two
    // reparent flags against each other) are declared on `MvArgs` and rejected
    // by clap before this runs.
    let source_track_id = find_task_track(&project, &args.id)
        .ok_or_else(|| task_not_found(&frame_dir, &args.id))?
        .to_string();

    // Handle --promote
    if args.promote {
        let prefix = track_prefix(&project, &source_track_id)
            .ok_or_else(|| format!("no ID prefix configured for track '{}'", source_track_id))?
            .to_string();
        // Promote re-mints the new top-level id in the mover's namespace.
        let token = resolve_mint_namespace(&project.frame_dir)?;

        let track_idx = project
            .tracks
            .iter()
            .position(|(id, _)| id == &source_track_id)
            .ok_or_else(|| format!("track not found: {}", source_track_id))?;

        // Verify the task is not already top-level
        let location =
            task_ops::find_task_location_any_section(&project.tracks[track_idx].1, &args.id)
                .ok_or_else(|| format!("task not found: {}", args.id))?;
        if location.parent_id.is_none() {
            return Err("task is already top-level".into());
        }

        // Determine placement: after the former parent, or use --top/--after.
        // The anchor is resolved in the section the task actually lives in —
        // promote works from any section, and the task is re-inserted into the
        // one it came from, so resolving against the Backlog would read the
        // wrong list for a Parked or Done subtask.
        let sibling_index = if args.top {
            0
        } else if let Some(ref after_id) = args.after {
            let siblings = project.tracks[track_idx].1.section_tasks(location.section);
            siblings
                .iter()
                .position(|t| t.id.as_deref() == Some(after_id.as_str()))
                .map(|i| i + 1)
                .ok_or_else(|| format!("after target not found: {}", after_id))?
        } else {
            // Default: insert after the former parent
            let parent_id = location.parent_id.as_ref().unwrap();
            let parent_loc =
                task_ops::find_task_location_any_section(&project.tracks[track_idx].1, parent_id)
                    .ok_or_else(|| format!("parent not found: {}", parent_id))?;
            parent_loc.sibling_index + 1
        };

        // Split tracks to get mutable track + other tracks for dep updates
        let (left, right) = project.tracks.split_at_mut(track_idx);
        let (track_entry, rest) = right.split_first_mut().unwrap();
        let mut other_tracks: Vec<(String, Track)> =
            left.iter().map(|(id, t)| (id.clone(), t.clone())).collect();
        other_tracks.extend(rest.iter().map(|(id, t)| (id.clone(), t.clone())));

        let result = task_ops::reparent_task(
            &mut track_entry.1,
            &args.id,
            None,
            sibling_index,
            Mint::new(&frame_dir, &source_track_id, &prefix, token.as_ref()),
            &mut other_tracks,
        )?;

        save_track(&project, &source_track_id)?;
        let moved = find_track(&project, &source_track_id)
            .and_then(|t| task_ops::find_task_in_track(t, &result.new_root_id))
            .into_iter()
            .collect();
        return report_task_write(json, "mv", true, Some(&source_track_id), moved, || {
            println!("{} → {} (promoted)", args.id, result.new_root_id)
        });
    }

    // Handle --parent
    if let Some(ref parent_id) = args.parent {
        let prefix = track_prefix(&project, &source_track_id)
            .ok_or_else(|| format!("no ID prefix configured for track '{}'", source_track_id))?
            .to_string();
        // Reparent re-mints the new child id in the mover's namespace.
        let token = resolve_mint_namespace(&project.frame_dir)?;

        let track_idx = project
            .tracks
            .iter()
            .position(|(id, _)| id == &source_track_id)
            .ok_or_else(|| format!("track not found: {}", source_track_id))?;

        // Placement among the new parent's children; with neither flag the task
        // is appended as the last child.
        //
        // The index is resolved here, against the tree as it stands, but
        // `reparent_task` applies it after removing the task. That is off by one
        // only in appearance: an anchor above the task keeps its index, and one
        // below it shifts down by exactly the `+ 1` added here, so the two
        // cancel. Out-of-range degrades to last child (`insert_task_subtree`
        // clamps), which is also the no-flag default.
        let sibling_index = if args.top {
            0
        } else if let Some(ref after_id) = args.after {
            let parent = task_ops::find_task_in_track(&project.tracks[track_idx].1, parent_id)
                .ok_or_else(|| format!("parent not found: {}", parent_id))?;
            parent
                .subtasks
                .iter()
                .position(|t| t.id.as_deref() == Some(after_id.as_str()))
                .map(|i| i + 1)
                .ok_or_else(|| {
                    format!("after target not found under {}: {}", parent_id, after_id)
                })?
        } else {
            usize::MAX
        };

        // Split tracks to get mutable track + other tracks for dep updates
        let (left, right) = project.tracks.split_at_mut(track_idx);
        let (track_entry, rest) = right.split_first_mut().unwrap();
        let mut other_tracks: Vec<(String, Track)> =
            left.iter().map(|(id, t)| (id.clone(), t.clone())).collect();
        other_tracks.extend(rest.iter().map(|(id, t)| (id.clone(), t.clone())));

        let result = task_ops::reparent_task(
            &mut track_entry.1,
            &args.id,
            Some(parent_id),
            sibling_index,
            Mint::new(&frame_dir, &source_track_id, &prefix, token.as_ref()),
            &mut other_tracks,
        )?;

        save_track(&project, &source_track_id)?;
        let moved = find_track(&project, &source_track_id)
            .and_then(|t| task_ops::find_task_in_track(t, &result.new_root_id))
            .into_iter()
            .collect();
        return report_task_write(json, "mv", true, Some(&source_track_id), moved, || {
            println!("{} → {} (under {})", args.id, result.new_root_id, parent_id)
        });
    }

    // `--track` naming the track the task is already in is not a cross-track
    // move, and must not be run as one. It would re-mint the id — a fresh number
    // in the same prefix, churning every `dep:` that pointed at it, for a move
    // that goes nowhere — and the split below indexes one half of the split with
    // the other half's index, which for a single track is out of bounds and
    // panics outright (`the len is 1 but the index is 1`).
    //
    // With a placement flag it is a reorder, which is exactly what the same-track
    // branch further down does. Without one, the request is already satisfied: it
    // succeeds and reports `changed: false`, the convention `fr tag` sets for an
    // operation whose effect is already in place.
    let cross_track = match args.track {
        Some(ref target) if *target == source_track_id => {
            if !args.top && args.after.is_none() && args.position.is_none() {
                let already = find_track(&project, &source_track_id)
                    .and_then(|t| task_ops::find_task_in_track(t, &args.id))
                    .into_iter()
                    .collect();
                return report_task_write(
                    json,
                    "mv",
                    false,
                    Some(&source_track_id),
                    already,
                    || println!("{} is already in {}", args.id, source_track_id),
                );
            }
            None
        }
        ref other => other.as_ref(),
    };

    if let Some(target_track_id) = cross_track {
        // Cross-track move
        reject_add_to_shelved(&project, target_track_id)?;
        let target_prefix = track_prefix(&project, target_track_id)
            .ok_or_else(|| format!("no ID prefix configured for track '{}'", target_track_id))?
            .to_string();
        // Re-mint the moved id (and its subtree) in the mover's namespace.
        // Resolved before any mutation so a frontier-empty abort changes nothing.
        let token = resolve_mint_namespace(&project.frame_dir)?;

        // Get mutable references to both tracks
        let (source_idx, target_idx) = {
            let si = project
                .tracks
                .iter()
                .position(|(id, _)| id == &source_track_id)
                .ok_or_else(|| format!("track not found: {}", source_track_id))?;
            let ti = project
                .tracks
                .iter()
                .position(|(id, _)| id == target_track_id)
                .ok_or_else(|| format!("track not found: {}", target_track_id))?;
            (si, ti)
        };

        let position = if args.top {
            task_ops::InsertPosition::Top
        } else if let Some(ref after_id) = args.after {
            task_ops::InsertPosition::After(after_id.clone())
        } else {
            task_ops::InsertPosition::Bottom
        };

        // Two mutable references into one Vec, so it has to be split — at
        // whichever index is higher, leaving the lower one on the left.
        //
        // **Both arms already yield (source, target).** Reading `left`/`right` as
        // if they were positional is what broke this: a second `if/else` used to
        // swap them back for `source_idx > target_idx`, on the reasoning that the
        // else arm returns "left, right" in the other order. It does not — it
        // names the source first in both arms, so the swap reversed them and
        // `move_task_to_track` searched the *destination* for the task, reporting
        // `task not found` on an id `fr show` resolves. Every backward move
        // failed; every forward one worked. The tests below pin both directions.
        let (source_track, target_track) = if source_idx < target_idx {
            let (left, right) = project.tracks.split_at_mut(target_idx);
            (&mut left[source_idx].1, &mut right[0].1)
        } else {
            let (left, right) = project.tracks.split_at_mut(source_idx);
            (&mut right[0].1, &mut left[target_idx].1)
        };

        let moved = task_ops::move_task_to_track(
            source_track,
            target_track,
            &args.id,
            position,
            Mint::new(&frame_dir, target_track_id, &target_prefix, token.as_ref()),
        )?;
        let new_id = moved.new_root_id;

        // Rewrite dep references across ALL tracks, now that the source/target
        // borrows have released — which is why the move hands the map back
        // rather than doing this itself. This also covers dependents in the
        // source and target tracks, and inside the moved subtree.
        //
        // **The whole map, not just the root.** A move renumbers every
        // descendant too, so a dep on a moved subtask points at an id that no
        // longer exists — including a dep from a sibling that travelled in the
        // same subtree. `fr check` reports those and `fr check --fix` will not
        // repair them, on the grounds that dropping a dep discards intent, so
        // getting it right here is the only chance there is.
        task_ops::apply_id_map_to_deps(&mut project.tracks, &moved.id_mappings);

        // **Target first, then source.** A cross-track move is two writes, and
        // whichever runs first decides what an interruption between them leaves
        // behind. Writing the source first removes the task before it exists
        // anywhere else, so a crash in the window loses it outright — and
        // nothing can detect that, because a task in neither track is
        // indistinguishable from a task that never existed.
        //
        // This is the ordering `fr clean` already documents for archival
        // ("append to the archive first, remove from the track second, so a
        // failure between the two writes can never lose a task") and that
        // `fr triage` uses for the inbox. `fr mv --track` was the outlier.
        //
        // The cost is that an interruption now leaves the task in *both*
        // tracks. Because the move re-mints into the mover's namespace, the two
        // copies carry different ids, so this is not a duplicate-id that
        // `fr check` reports and `fr clean` resolves — it is the same work
        // appearing twice, for a human to reconcile. Visible and recoverable
        // beats silent and not.
        // Record the intent before the first write. If this command dies between
        // the two saves, the next one finishes the move rather than leaving the
        // task in both tracks under different ids — a state nothing else can
        // detect.
        let marker = crate::io::inflight::InFlight::begin(
            &project.frame_dir,
            crate::io::inflight::Operation::CrossTrackMove {
                moves: vec![crate::io::inflight::MovedTask {
                    old_id: args.id.clone(),
                    new_id: new_id.clone(),
                }],
                source_track: source_track_id.clone(),
                target_track: target_track_id.clone(),
            },
            &format!("fr mv {} --track {}", args.id, target_track_id),
        )?;

        save_track(&project, target_track_id)?;
        if let Err(e) = save_track(&project, &source_track_id) {
            // Target holds the task under its new id; source still holds it
            // under the old one. Nothing is lost, so this is a warning about a
            // duplicate rather than a rescue of dropped data.
            let source_file = project
                .config
                .tracks
                .iter()
                .find(|tc| tc.id == source_track_id)
                .map(|tc| tc.file.as_str())
                .unwrap_or("unknown");
            crate::io::recovery::log_recovery(
                &project.frame_dir,
                crate::io::recovery::RecoveryEntry {
                    timestamp: chrono::Utc::now(),
                    category: crate::io::recovery::RecoveryCategory::Write,
                    description: format!(
                        "cross-track move: source write failed after {new_id} was written to \
                         the target — the task now exists in both tracks"
                    ),
                    fields: vec![
                        ("Source".to_string(), source_file.to_string()),
                        ("Target".to_string(), target_track_id.to_string()),
                        ("OldID".to_string(), args.id.clone()),
                        ("NewID".to_string(), new_id.clone()),
                        ("Error".to_string(), e.to_string()),
                    ],
                    body: format!(
                        "{} is in {} and {} is in {}. The in-flight marker is still in \
                         place, so the next write command completes the move by dropping \
                         {} from {}.",
                        args.id, source_file, new_id, target_track_id, args.id, source_file
                    ),
                },
            );
            // Deliberately not committed: the marker stays, and recovery finishes
            // the move on the next command.
            return Err(e.into());
        }
        // Persist any other track whose dep references were rewritten. The move
        // itself is already durable (source + target written), so a dangling dep
        // here is recoverable; saving the touched tracks makes the rewrite stick.
        for (other_id, other_track) in &project.tracks {
            if other_id == &source_track_id || other_id == target_track_id {
                continue;
            }
            if task_ops::track_has_dirty_task(other_track) {
                save_track(&project, other_id)?;
            }
        }
        marker.commit();
        let moved = find_track(&project, target_track_id)
            .and_then(|t| task_ops::find_task_in_track(t, &new_id))
            .into_iter()
            .collect();
        report_task_write(json, "mv", true, Some(target_track_id), moved, || {
            println!("{} → {} ({})", args.id, new_id, target_track_id)
        })
    } else {
        // Same-track reorder
        let position = if args.top {
            task_ops::InsertPosition::Top
        } else if let Some(ref after_id) = args.after {
            task_ops::InsertPosition::After(after_id.clone())
        } else if let Some(pos) = args.position {
            // Numeric position: convert to After or Top
            let track = find_track(&project, &source_track_id)
                .ok_or_else(|| format!("track not found: {}", source_track_id))?;
            let backlog = track.backlog();
            if pos == 0 {
                task_ops::InsertPosition::Top
            } else if pos >= backlog.len() {
                task_ops::InsertPosition::Bottom
            } else {
                // Insert after the task currently at position pos-1 (skipping self)
                let mut target_idx = pos;
                if let Some(self_pos) = backlog
                    .iter()
                    .position(|t| t.id.as_deref() == Some(&args.id))
                    && self_pos < pos
                {
                    // Moving down: the task at the target position shifts up after removal
                    // So we actually want to be after the task currently at `pos`
                    target_idx = pos;
                }
                if target_idx < backlog.len() {
                    if let Some(ref after_task_id) = backlog[target_idx].id {
                        task_ops::InsertPosition::After(after_task_id.to_string())
                    } else {
                        task_ops::InsertPosition::Bottom
                    }
                } else {
                    task_ops::InsertPosition::Bottom
                }
            }
        } else {
            return Err(
                "specify --top, --after <id>, --track <track>, or a numeric position".into(),
            );
        };

        let track = find_track_mut(&mut project, &source_track_id)
            .ok_or_else(|| format!("track not found: {}", source_track_id))?;

        task_ops::move_task(track, &args.id, position)?;
        save_track(&project, &source_track_id)?;
        let moved = find_track(&project, &source_track_id)
            .and_then(|t| task_ops::find_task_in_track(t, &args.id))
            .into_iter()
            .collect();
        report_task_write(json, "mv", true, Some(&source_track_id), moved, || {
            println!("{} moved", args.id)
        })
    }
}

fn cmd_triage(args: TriageArgs, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    dryrun::arm(args.dry_run);
    let (mut project, _lock) = lock_and_load()?;

    reject_add_to_shelved(&project, &args.track)?;

    let prefix = track_prefix(&project, &args.track)
        .ok_or_else(|| format!("no ID prefix configured for track '{}'", args.track))?
        .to_string();
    let token = resolve_mint_namespace(&project.frame_dir)?;

    let position = if args.top {
        task_ops::InsertPosition::Top
    } else if let Some(ref after_id) = args.after {
        task_ops::InsertPosition::After(after_id.clone())
    } else {
        task_ops::InsertPosition::Bottom
    };

    // Convert 1-based index to 0-based
    let index = args.index.checked_sub(1).ok_or("index must be >= 1")?;

    // Find track index to avoid double mutable borrow
    let track_idx = project
        .tracks
        .iter()
        .position(|(id, _)| id == &args.track)
        .ok_or_else(|| format!("track not found: {}", args.track))?;

    // Captured before the triage removes it, so recovery can confirm it is the
    // same item before dropping it from the inbox.
    let item_title = project
        .inbox
        .as_ref()
        .and_then(|i| i.items.get(index))
        .map(|i| i.title.clone())
        .ok_or_else(|| format!("inbox item {} not found", args.index))?;

    let frame_dir = project.frame_dir.clone();
    let inbox = project.inbox.as_mut().ok_or("no inbox.md found")?;
    let track = &mut project.tracks[track_idx].1;

    let mint = Mint::new(&frame_dir, &args.track, &prefix, token.as_ref());
    let task_id = inbox_ops::triage(inbox, index, track, position, mint)?;

    // Two writes: the task lands, then the inbox item goes. Interrupted between
    // them the item exists in both places, which nothing else detects.
    let marker = crate::io::inflight::InFlight::begin(
        &project.frame_dir,
        crate::io::inflight::Operation::Triage {
            index: args.index,
            title: item_title,
            track_id: args.track.clone(),
        },
        &format!("fr triage {} --track {}", args.index, args.track),
    )?;

    // Save track first (new data), then inbox (deletion)
    save_track(&project, &args.track)?;
    if let Some(ref inbox) = project.inbox {
        project_io::save_inbox(&project.frame_dir, inbox)?;
    }
    marker.commit();
    let created = find_track(&project, &args.track)
        .and_then(|t| task_ops::find_task_in_track(t, &task_id))
        .into_iter()
        .collect();
    report_task_write(json, "triage", true, Some(&args.track), created, || {
        println!("{}", task_id)
    })
}

// ---------------------------------------------------------------------------
// Track management handlers
// ---------------------------------------------------------------------------

fn cmd_track(args: TrackCmd, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    match args.action {
        TrackAction::New(a) => cmd_track_new(a, json),
        // The three state changes share a handler that takes an id rather than
        // an args struct, so the barrier is armed here instead of inside it.
        TrackAction::Shelve(a) => {
            dryrun::arm(a.dry_run);
            cmd_track_state_change(a.id, "shelve", json)
        }
        TrackAction::Activate(a) => {
            dryrun::arm(a.dry_run);
            cmd_track_state_change(a.id, "activate", json)
        }
        TrackAction::Archive(a) => {
            dryrun::arm(a.dry_run);
            cmd_track_state_change(a.id, "archive", json)
        }
        TrackAction::Delete(a) => {
            dryrun::arm(a.dry_run);
            cmd_track_delete(a.id, json)
        }
        TrackAction::Mv(a) => cmd_track_mv(a, json),
        TrackAction::CcFocus(a) => cmd_track_cc_focus(a, json),
        TrackAction::Rename(a) => cmd_track_rename(a, json),
    }
}

fn cmd_track_new(args: TrackNewArgs, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    dryrun::arm(args.dry_run);
    let (mut project, _lock) = lock_and_load()?;

    let (mut config, mut doc) = config_io::read_config(&project.frame_dir)?;

    let track = track_ops::new_track(
        &project.frame_dir,
        &mut doc,
        &mut config,
        &args.id,
        &args.name,
    )?;

    config_io::write_config(&project.frame_dir, &doc)?;
    project.config = config;
    project.tracks.push((args.id.clone(), track));

    let info = track_info_json(&project, &args.id)
        .ok_or_else(|| format!("track not found after creating it: {}", args.id))?;
    report_track_write(json, "track new", true, info, || {
        println!("created track: {} ({})", args.name, args.id)
    })
}

fn cmd_track_state_change(
    track_id: String,
    action: &'static str,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let (project, _lock) = lock_and_load()?;

    let (mut config, mut doc) = config_io::read_config(&project.frame_dir)?;

    // Capture the track's file path before state change (needed for archive file move)
    let track_file = config
        .tracks
        .iter()
        .find(|t| t.id == track_id)
        .map(|t| t.file.clone());

    // And the state it is coming *from*, because `activate` means two different
    // operations. From shelved it is a config edit and nothing else; from
    // archived it also has to bring the file back out of `archive/_tracks/`.
    let was_archived = config
        .tracks
        .iter()
        .find(|t| t.id == track_id)
        .is_some_and(|t| t.state == "archived");

    match action {
        "shelve" => track_ops::shelve_track(&mut doc, &mut config, &track_id)?,
        "activate" => track_ops::activate_track(&mut doc, &mut config, &track_id)?,
        "archive" => track_ops::archive_track(&mut doc, &mut config, &track_id)?,
        _ => unreachable!(),
    }

    // Archiving is two writes — config, then the file move — and interrupted in
    // between it leaves config claiming the track is archived while the file is
    // still in tracks/, which `fr check` reports as a perfectly valid project.
    // Record the intent so the next command finishes the move.
    // Un-archiving is the same two writes in the same order, so it records the
    // same way — and its interruption is the worse of the two, since it leaves
    // the config naming a file that is not there.
    let marker = match (action, &track_file) {
        ("archive", Some(file)) => Some(crate::io::inflight::InFlight::begin(
            &project.frame_dir,
            crate::io::inflight::Operation::TrackArchive {
                track_id: track_id.clone(),
                file: file.clone(),
            },
            &format!("fr track archive {track_id}"),
        )?),
        ("activate", Some(file)) if was_archived => Some(crate::io::inflight::InFlight::begin(
            &project.frame_dir,
            crate::io::inflight::Operation::TrackUnarchive {
                track_id: track_id.clone(),
                file: file.clone(),
            },
            &format!("fr track activate {track_id}"),
        )?),
        _ => None,
    };

    config_io::write_config(&project.frame_dir, &doc)?;

    // Move the track file to archive/_tracks/ after archiving
    if action == "archive"
        && let Some(file) = &track_file
    {
        track_ops::archive_track_file(&project.frame_dir, &track_id, file)?;
    }

    // And back out of it when un-archiving, which is the same two writes in the
    // same order. Without this the config says active while the file is still in
    // `archive/_tracks/` — and `load_project` skips a configured track whose
    // file is missing, so the track and every task in it leave the project while
    // the command reports success. The TUI's unarchive has always done this;
    // the CLI's `activate` did not.
    if action == "activate"
        && was_archived
        && let Some(file) = &track_file
    {
        track_ops::restore_track_file(&project.frame_dir, &track_id, file)?;
    }

    if let Some(marker) = marker {
        marker.commit();
    }

    // Re-read: the state change went through the config, not this copy.
    let project = after_config_write(project, config)?;
    let info = track_info_json(&project, &track_id)
        .ok_or_else(|| format!("track not found: {}", track_id))?;
    report_track_write(json, action, true, info, || {
        println!("{} → {}d", track_id, action)
    })
}

fn cmd_track_mv(args: TrackMvArgs, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    dryrun::arm(args.dry_run);
    let (mut project, _lock) = lock_and_load()?;

    track_ops::reorder_tracks(&mut project.config, &args.id, args.position)?;

    // `reorder_tracks` only moves entries in the in-memory config, so the new
    // order has to be applied to the document. It used to serialize the struct
    // instead, which is the one place in the CLI that did: on a project made by
    // `fr init` that turned 107 lines into 51, taking every comment the
    // template ships — and any key `ProjectConfig` does not model — with it.
    let (_, mut doc) = config_io::read_config(&project.frame_dir)?;
    let order: Vec<String> = project.config.tracks.iter().map(|t| t.id.clone()).collect();
    config_io::set_track_order(&mut doc, &order);
    config_io::write_config(&project.frame_dir, &doc)?;

    let config = project.config.clone();
    let project = after_config_write(project, config)?;
    let info = track_info_json(&project, &args.id)
        .ok_or_else(|| format!("track not found: {}", args.id))?;
    report_track_write(json, "track mv", true, info, || {
        println!("{} moved to position {}", args.id, args.position)
    })
}

fn cmd_track_cc_focus(args: CcFocusArgs, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    dryrun::arm(args.dry_run);
    if args.clear {
        let (project, _lock) = lock_and_load()?;
        let (mut config, mut doc) = config_io::read_config(&project.frame_dir)?;
        track_ops::clear_cc_focus(&mut doc, &mut config);
        config_io::write_config(&project.frame_dir, &doc)?;
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&with_dry_run(serde_json::json!({
                    "command": "track cc-focus",
                    "changed": true,
                    "cc_focus": serde_json::Value::Null,
                })))?
            );
        } else {
            println!("cc-focus cleared");
        }
        Ok(())
    } else if let Some(id) = args.id {
        let (project, _lock) = lock_and_load()?;
        let (mut config, mut doc) = config_io::read_config(&project.frame_dir)?;
        track_ops::set_cc_focus(&mut doc, &mut config, &id)?;
        config_io::write_config(&project.frame_dir, &doc)?;
        let project = after_config_write(project, config)?;
        let info =
            track_info_json(&project, &id).ok_or_else(|| format!("track not found: {}", id))?;
        report_track_write(json, "track cc-focus", true, info, || {
            println!("cc-focus → {}", id)
        })
    } else {
        Err("provide a track ID or use --clear".into())
    }
}

fn cmd_track_delete(track_id: String, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let (project, _lock) = lock_and_load()?;

    // `find_track` searches the tracks that *loaded*, and `load_project` skips a
    // configured track whose `file` is missing — which is every archived track,
    // since its file sits in `archive/_tracks/` while `file` still names
    // `tracks/`. So an archived track reached the not-found arm and was told it
    // does not exist. It does; deleting it is what is not on offer.
    let track = match find_track(&project, &track_id) {
        Some(track) => track,
        None => {
            let archived = track_state(&project, &track_id).is_some_and(|s| s == "archived");
            return Err(if archived {
                format!(
                    "track '{}' is archived — unarchive it first: `fr track activate {}`",
                    track_id, track_id
                )
            } else {
                format!("track not found: {}", track_id)
            }
            .into());
        }
    };

    if !track_ops::is_track_empty_by_id(&project.frame_dir, track, &track_id) {
        let count = track_ops::total_task_count(track);
        return Err(format!(
            "track \"{}\" has {} tasks. Use `fr track archive` instead.",
            track_id, count
        )
        .into());
    }

    let (mut config, mut doc) = config_io::read_config(&project.frame_dir)?;
    track_ops::delete_track(&project.frame_dir, &mut doc, &mut config, &track_id)?;
    config_io::write_config(&project.frame_dir, &doc)?;

    if json {
        // The track is gone, so there is nothing to describe in `TrackInfoJson`
        // shape — the id and the fact of its removal is the whole result.
        println!(
            "{}",
            serde_json::to_string_pretty(&with_dry_run(serde_json::json!({
                "command": "track delete",
                "changed": true,
                "deleted": track_id,
            })))?
        );
    } else {
        println!("deleted track \"{}\"", track_id);
    }
    Ok(())
}

fn cmd_track_rename(args: TrackRenameArgs, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    dryrun::arm(args.dry_run);
    let (mut project, _lock) = lock_and_load()?;

    if args.name.is_none() && args.new_id.is_none() && args.prefix.is_none() {
        return Err("specify at least one of --name, --id, or --prefix".into());
    }

    let (mut config, mut doc) = config_io::read_config(&project.frame_dir)?;

    // One gate for all three flags, before any of them writes anything.
    //
    // Resolving the row here is also what makes the refusals honest. Each flag
    // used to discover a missing track on its own and say something different
    // about it: `--new-id` and `--name` reported `track not found`, `--prefix`
    // reported `no prefix configured for track '<id>'`, and for an *archived*
    // track — which exists, but which `load_project` never loads — both of those
    // messages were simply false.
    let state = config
        .tracks
        .iter()
        .find(|t| t.id == args.id)
        .map(|t| t.state.clone())
        .ok_or_else(|| format!("track not found: {}", args.id))?;
    if !track_ops::accepts_rename(&state) {
        return Err(format!(
            "cannot rename archived track '{}' — unarchive it first: \
             `fr track activate {}`",
            args.id, args.id
        )
        .into());
    }

    // Handle --name
    if let Some(ref new_name) = args.name {
        track_ops::rename_track_name(
            &project.frame_dir,
            &mut doc,
            &mut config,
            &args.id,
            new_name,
        )?;
        if !json {
            println!("renamed \"{}\" → \"{}\"", args.id, new_name);
        }
    }

    // Handle --id (track ID rename)
    //
    // The files move here and the config lands at the end of this function,
    // with the whole `--prefix` block in between — a wide window, and an
    // interruption inside it leaves the config naming a file that is gone.
    // `load_project` skips such a track, so it and its tasks drop out of every
    // view. Record the intent so the next command finishes the rename.
    let rename_marker = if let Some(ref new_id) = args.new_id {
        let old_file = config
            .tracks
            .iter()
            .find(|t| t.id == args.id)
            .map(|t| t.file.clone())
            .ok_or_else(|| format!("track not found: {}", args.id))?;
        Some(crate::io::inflight::InFlight::begin(
            &project.frame_dir,
            crate::io::inflight::Operation::TrackRename {
                old_id: args.id.clone(),
                new_id: new_id.clone(),
                old_file,
                new_file: format!("tracks/{}.md", new_id),
            },
            &format!("fr track rename {} --new-id {}", args.id, new_id),
        )?)
    } else {
        None
    };

    let effective_id = if let Some(ref new_id) = args.new_id {
        track_ops::rename_track_id(&project.frame_dir, &mut doc, &mut config, &args.id, new_id)?;
        if !json {
            println!("id {} → {}", args.id, new_id);
        }
        new_id.clone()
    } else {
        args.id.clone()
    };

    // Handle --prefix (bulk rewrite)
    if let Some(ref new_prefix) = args.prefix {
        let old_prefix = config
            .ids
            .prefixes
            .get(&effective_id)
            .cloned()
            .ok_or_else(|| format!("no prefix configured for track '{}'", effective_id))?;

        // Reload tracks for in-memory mutation.
        //
        // From the project already discovered and locked, not from the working
        // directory. Re-discovering here reached straight past `-C`: the gate
        // above validated the named project, and then this loaded — and the
        // rewrite below wrote — whichever project the *caller's* directory was
        // in, renumbering every task ID in a project nobody had named while the
        // lock was still held on the one that was.
        let root = project.root.clone();
        project = project_io::load_project(&root)?;
        // Re-read config to get latest state after potential --name/--id changes
        let (latest_config, _) = config_io::read_config(&project.frame_dir)?;
        project.config = latest_config;

        let result = track_ops::rename_track_prefix(
            &mut project.config,
            &mut project.tracks,
            &effective_id,
            &old_prefix,
            new_prefix,
        )?;

        // Check for archived tasks. `prefix_rename_impact` counts them itself
        // when given the archive directory — this used to parse the archive as a
        // *track* and hand it back in as one, which found no sections and so
        // always reported zero archived ids.
        let archive_dir = project.frame_dir.join("archive");
        let archive_id_count = track_ops::prefix_rename_impact(
            &[],
            &effective_id,
            &old_prefix,
            Some(archive_dir.as_path()),
        )
        .task_id_count;

        if !json {
            println!("Renaming prefix {} → {}:", old_prefix, new_prefix);
        }
        if !json {
            println!("  {} tasks in {}", result.tasks_renamed, effective_id);
        }
        if archive_id_count > 0 && !json {
            println!("  {} archived task IDs", archive_id_count);
        }
        if result.deps_updated > 0 {
            println!(
                "  {} dep references across {} other tracks",
                result.deps_updated, result.tracks_affected
            );
        }

        if args.dry_run {
            println!("(dry run — no changes written)");
            return Ok(());
        }

        if !args.yes && result.tasks_renamed > 0 {
            refuse_to_prompt(json, "prefix rename")?;
            // Interactive confirmation
            eprint!("Proceed? [y/n] ");
            let mut input = String::new();
            std::io::stdin().read_line(&mut input)?;
            if !input.trim().eq_ignore_ascii_case("y") {
                println!("cancelled");
                return Ok(());
            }
        }

        // Rename IDs in archive file
        let archive_count = track_ops::rename_archive_prefix(
            &project.frame_dir,
            &effective_id,
            &old_prefix,
            new_prefix,
        )?;
        if archive_count > 0 && !json {
            println!("  {} archived task IDs renamed", archive_count);
        }

        // Save all affected tracks
        for (track_id, track) in &project.tracks {
            if let Some(file) = project
                .config
                .tracks
                .iter()
                .find(|tc| tc.id == *track_id)
                .map(|tc| tc.file.as_str())
            {
                project_io::save_track(&project.frame_dir, file, track)?;
            }
        }

        // Update prefix in config doc
        config_io::set_prefix(&mut doc, &effective_id, new_prefix);
    }

    config_io::write_config(&project.frame_dir, &doc)?;
    // The config is what makes the renamed track findable again, so the
    // operation is complete only now.
    if let Some(marker) = rename_marker {
        marker.commit();
    }

    // Re-read under whatever id the track now has: a `--id` rename moved it.
    let project = load_project_cwd()?;
    let info = track_info_json(&project, &effective_id)
        .ok_or_else(|| format!("track not found after rename: {}", effective_id))?;
    report_track_write(json, "track rename", true, info, || {})
}

// ---------------------------------------------------------------------------
// Maintenance handlers
// ---------------------------------------------------------------------------

/// Pick the singular or plural wording for `n`.
fn plural(n: usize, one: &'static str, many: &'static str) -> &'static str {
    if n == 1 { one } else { many }
}

fn cmd_clean(args: CleanArgs, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    dryrun::arm(args.dry_run);
    let mut project = load_project_cwd()?;

    // Both modes lock and both mint in this clone's namespace, auto-claiming a
    // token on first use. Neither is a concession under a dry run: the lock buys
    // a preview computed against a project nobody else is mid-write on, and the
    // claim and every id it hands out are suppressed by the write barrier, which
    // is *why* they can be asked for. The previous shape asked for neither and
    // built a live `Mint` anyway — so a dry run skipped the lock it wanted and
    // advanced the durable id frontier it claimed not to touch.
    let _lock = FileLock::acquire_default(&project.frame_dir)?;
    let token = resolve_mint_namespace(&project.frame_dir)?;

    let result = clean::clean_project_with(
        &mut project,
        actors::IdScope::Mint(token),
        if args.dry_run {
            clean::CleanMode::DryRun
        } else {
            clean::CleanMode::Apply
        },
    );

    // After clean, so a task clean has just edited is already in canonical order
    // and is not reported twice for the same rewrite.
    let normalized = if args.normalize {
        clean::normalize_project(&mut project)
    } else {
        clean::scan_field_order(&project)
    };

    if !json {
        report_clean(&args, &result, &normalized);
    }

    // Save all modified tracks. A clean task serializes verbatim, so saving one
    // clean did not touch rewrites nothing. Under a dry run these are suppressed
    // by the write barrier and recorded as files that would change.
    for (track_id, track) in &project.tracks {
        if let Some(file) = track_file(&project, track_id) {
            project_io::save_track(&project.frame_dir, file, track)?;
        }
    }

    // Read after the saves, so the list is what clean actually left on disk.
    //
    // `--json` takes it in both modes. The human surface takes it only on a live
    // run: under a preview [`print_dry_run_trailer`] prints this same list, from
    // this same ledger, at the end of dispatch, and draining it here would leave
    // that trailer saying nothing would change.
    let files = if json || !dryrun::is_active() {
        committed_changed_paths(&project.root)
    } else {
        Vec::new()
    };

    // Emitted after the save, so a document saying what changed is never printed
    // for a run whose write failed — the `?` above returns first.
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&CleanJson {
                dry_run: args.dry_run,
                normalize: args.normalize,
                result: &result,
                field_order: &normalized,
                files_changed: files,
            })?
        );
    } else {
        report_clean_files(&files);
    }

    Ok(())
}

/// Name the files a clean changed, and say what they are.
///
/// Clean is the one command that routinely rewrites files nobody named. It runs
/// unattended — `auto_clean` after every TUI reload — and `doc/agent-setup.md`
/// puts `fr clean` in the standard agent loop, so its diff lands in someone
/// else's working copy, attached to work that has nothing to do with it. The
/// report used to describe the change in task terms only: "28 tasks archived"
/// says nothing about which files moved, and a reader who then finds two
/// unexpected files in `git status` has to work out whether frame did something
/// wrong. Naming them, and saying they are routine, is the whole point.
///
/// Silent when nothing changed, which is the common case: a clean that finds
/// nothing to do writes nothing, because a task it did not touch serializes
/// verbatim and the ledger only records bytes that actually differ.
fn report_clean_files(files: &[String]) {
    if files.is_empty() {
        return;
    }
    println!("Files changed:");
    for file in files {
        println!("  {file}");
    }
    println!("Routine maintenance, not damage — commit these with your next change.");
}

/// The human surface for [`cmd_clean`].
fn report_clean(
    args: &CleanArgs,
    result: &clean::CleanResult,
    normalized: &clean::NormalizeResult,
) {
    if args.normalize {
        if !normalized.reordered.is_empty() {
            println!("Field order normalized:");
            for n in &normalized.reordered {
                println!(
                    "  [{}] {}: {} → {}",
                    n.track_id,
                    n.task,
                    n.was.join(", "),
                    n.now.join(", ")
                );
            }
        }
        if !normalized.skipped.is_empty() {
            println!("Field order left alone (stranded lines a note would absorb):");
            for n in &normalized.skipped {
                println!("  [{}] {}: {}", n.track_id, n.task, n.was.join(", "));
            }
        }
    } else if !normalized.reordered.is_empty() || !normalized.skipped.is_empty() {
        // Report-only, and a summary rather than a line per task: this is the
        // path a user runs to see what clean would do, and several hundred rows
        // about something clean is not going to touch would bury the rest.
        println!("Field order:");
        if !normalized.reordered.is_empty() {
            println!(
                "  {} {} fields out of canonical order — run `fr clean --normalize` to rewrite {}",
                normalized.reordered.len(),
                plural(normalized.reordered.len(), "task has", "tasks have"),
                plural(normalized.reordered.len(), "it", "them"),
            );
        }
        if !normalized.skipped.is_empty() {
            println!(
                "  {} {} be reordered — stranded lines a note would absorb",
                normalized.skipped.len(),
                plural(normalized.skipped.len(), "task cannot", "tasks cannot"),
            );
        }
    }

    // Report results
    if !result.ids_assigned.is_empty() {
        println!("IDs assigned:");
        for a in &result.ids_assigned {
            println!("  [{}] {} → \"{}\"", a.track_id, a.assigned_id, a.title);
        }
    }
    if !result.dates_assigned.is_empty() {
        println!("Dates assigned:");
        for d in &result.dates_assigned {
            println!(
                "  [{}] {} {}: {}",
                d.track_id,
                d.task_id,
                d.kind.key(),
                d.date
            );
        }
    }
    if !result.duplicates_resolved.is_empty() {
        println!("Duplicate IDs resolved:");
        for d in &result.duplicates_resolved {
            println!(
                "  [{}] {} → {} \"{}\"",
                d.track_id, d.original_id, d.new_id, d.title
            );
        }
    }
    if !result.sections_reconciled.is_empty() {
        println!("Sections reconciled:");
        for s in &result.sections_reconciled {
            println!(
                "  [{}] {} moved {} → {}",
                s.track_id, s.task_id, s.from, s.to
            );
        }
    }
    if !result.tasks_archived.is_empty() {
        use crate::model::config::ByteSize;
        println!(
            "{}:",
            if args.dry_run {
                "Tasks that would be archived"
            } else {
                "Tasks archived"
            }
        );
        // Per-track first, and always. Archiving is the one clean step that can
        // move a very large amount at once, and now that bytes can trigger it
        // the reader's first question is what set it off and whether it helped —
        // which a list of task IDs, however long, does not answer.
        for s in &result.archived_by_track {
            let trigger = match s.reason {
                clean::ArchiveReason::Count => "over the done-task count".to_string(),
                clean::ArchiveReason::Bytes | clean::ArchiveReason::Both => {
                    match s.done_bytes_threshold {
                        Some(t) => format!("over the {} budget", ByteSize(t as u64).human()),
                        None => "over budget".to_string(),
                    }
                }
            };
            println!(
                "  [{}] {} {}, Done {} → {} ({}) → {}",
                s.track_id,
                s.tasks,
                plural(s.tasks, "task", "tasks"),
                ByteSize(s.done_bytes_before as u64).human(),
                ByteSize(s.done_bytes_after as u64).human(),
                trigger,
                s.archive_path,
            );
            // The one case draining cannot fix: a single done task larger than
            // the whole retain budget. Said out loud, because otherwise every
            // later clean looks like it quietly did nothing.
            if s.done_bytes_threshold
                .is_some_and(|t| s.done_bytes_after > t)
            {
                println!(
                    "        still over budget afterwards — a retained task is larger than `done_bytes_retain`"
                );
            }
        }
        // The task-by-task list stays for a small archive, where it is the
        // useful part, and goes when it would be a wall.
        if result.tasks_archived.len() <= 10 {
            for a in &result.tasks_archived {
                println!("    [{}] {} \"{}\"", a.track_id, a.task_id, a.title);
            }
        }
    }
    if !result.dangling_deps.is_empty() {
        println!("Dangling dependencies:");
        for d in &result.dangling_deps {
            println!(
                "  [{}] {} → {} (not found)",
                d.track_id, d.task_id, d.dep_id
            );
        }
    }
    if !result.broken_refs.is_empty() {
        println!("Broken references:");
        for r in &result.broken_refs {
            println!("  [{}] {} → {} (not found)", r.track_id, r.task_id, r.path);
        }
    }
    if !result.suggestions.is_empty() {
        println!("Suggestions:");
        for s in &result.suggestions {
            let msg = match s.kind {
                clean::SuggestionKind::AllSubtasksDone => {
                    "all subtasks done — consider marking done"
                }
            };
            println!("  [{}] {} — {}", s.track_id, s.task_id, msg);
        }
    }

    if args.dry_run {
        println!("(dry run — no changes written)");
    } else {
        // Without `--normalize`, out-of-order fields were reported but not
        // changed — so they are not counted as changes, but they do mean the
        // project is not clean, the same way a dangling dep does.
        let total_changes = result.ids_assigned.len()
            + result.dates_assigned.len()
            + result.duplicates_resolved.len()
            + result.tasks_archived.len()
            + if args.normalize {
                normalized.reordered.len()
            } else {
                0
            };
        if total_changes == 0
            && result.dangling_deps.is_empty()
            && result.broken_refs.is_empty()
            && result.suggestions.is_empty()
            && normalized.reordered.is_empty()
            && normalized.skipped.is_empty()
        {
            println!("✓ project is clean");
        }
    }
}

// ---------------------------------------------------------------------------
// Project registry handlers
// ---------------------------------------------------------------------------

fn cmd_projects(args: ProjectsCmd, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    match args.action {
        None | Some(ProjectsAction::List) => cmd_projects_list(json),
        Some(ProjectsAction::Add(a)) => cmd_projects_add(a, json),
        Some(ProjectsAction::Remove(a)) => cmd_projects_remove(a, json),
        Some(ProjectsAction::Prune(a)) => cmd_projects_prune(a, json),
    }
}

fn cmd_projects_list(json: bool) -> Result<(), Box<dyn std::error::Error>> {
    // Listing is where a stale worktree row would be seen, so it is where the
    // row is retired — no separate command, and nothing to notice and clean up.
    let healed = registry::heal_worktrees();
    let mut entries = registry::read_registry().projects;
    // Ask git which of these are worktrees of which clone. This is what lets an
    // entry registered before frame recorded provenance group and, once it dies,
    // retire itself.
    let survey = registry::survey_worktrees(&registry::registry_path(), &mut entries);
    let mut rows = registry::arrange(entries, registry::ProjectSort::RecentCli);
    registry::label_branches(&mut rows, &survey);

    if json {
        #[derive(serde::Serialize)]
        struct ProjectJson {
            name: String,
            path: String,
            exists: bool,
            #[serde(skip_serializing_if = "Option::is_none")]
            last_accessed: Option<String>,
            /// The main working tree's root, when this is a linked git worktree.
            #[serde(skip_serializing_if = "Option::is_none")]
            worktree_of: Option<String>,
            /// The branch a worktree has checked out, when git could say.
            #[serde(skip_serializing_if = "Option::is_none")]
            branch: Option<String>,
        }
        let items: Vec<ProjectJson> = rows
            .iter()
            .map(|row| ProjectJson {
                name: row.entry.name.clone(),
                path: row.entry.path.clone(),
                exists: std::path::Path::new(&row.entry.path).join("frame").exists(),
                last_accessed: row.entry.last_accessed_cli.map(|dt| dt.to_rfc3339()),
                worktree_of: row.entry.worktree_of.clone(),
                branch: row.branch.clone(),
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&items)?);
        return Ok(());
    }

    if rows.is_empty() {
        println!("No projects registered.");
        println!();
        println!("Run `fr init` in a project directory to get started,");
        println!("or `fr projects add <path>` to register an existing project.");
        return Ok(());
    }

    // A worktree row is indented under its project, so its indent counts toward
    // the column the paths line up after.
    let labels: Vec<String> = rows
        .iter()
        .map(|row| {
            if row.nested {
                format!("  {}", row.label())
            } else {
                row.label()
            }
        })
        .collect();
    let name_w = labels
        .iter()
        .map(|l| l.chars().count())
        .max()
        .unwrap_or(0)
        .max(4);

    for (row, label) in rows.iter().zip(&labels) {
        let exists = std::path::Path::new(&row.entry.path).join("frame").exists();
        let path_display = if exists {
            registry::abbreviate_path(&row.entry.path)
        } else {
            "(not found)".to_string()
        };
        let time_str = match row.entry.last_accessed_cli {
            Some(dt) => registry::relative_time(&dt),
            None => String::new(),
        };
        println!(
            "  {:<width$}  {:<30}  {}",
            label,
            path_display,
            time_str,
            width = name_w
        );
    }

    if !healed.is_empty() {
        println!();
        println!(
            "Retired {} worktree {} whose worktree no longer exists.",
            healed.len(),
            if healed.len() == 1 {
                "entry"
            } else {
                "entries"
            }
        );
    }
    Ok(())
}

fn cmd_projects_add(args: ProjectsAddArgs, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    dryrun::arm(args.dry_run);
    let abs_path = std::fs::canonicalize(&args.path)
        .map_err(|e| format!("cannot resolve path '{}': {}", args.path, e))?;

    // Verify it contains a frame project
    let frame_dir = abs_path.join("frame");
    let config_path = frame_dir.join("project.toml");
    if !config_path.exists() {
        return Err(format!("no project.toml found at {}", frame_dir.display()).into());
    }

    // Read the project name
    let config_text = std::fs::read_to_string(&config_path)?;
    let config: crate::model::config::ProjectConfig = toml::from_str(&config_text)?;
    let name = config.project.name;

    // Explicit: somebody named this path, so it registers even under a temp
    // root. That is the escape hatch that makes an automatic decline cost one
    // command instead of being a wall.
    registry::register_project(&name, &abs_path, registry::Registration::Explicit);
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&with_dry_run(serde_json::json!({
                "command": "projects add",
                "changed": true,
                "name": name,
                "path": abs_path.display().to_string(),
            })))?
        );
    } else {
        println!("Added: {} ({})", name, abs_path.display());
    }
    Ok(())
}

fn cmd_projects_remove(
    args: ProjectsRemoveArgs,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    dryrun::arm(args.dry_run);
    match registry::remove_project(&args.name_or_path) {
        Ok(Some(entry)) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&with_dry_run(serde_json::json!({
                        "command": "projects remove",
                        "changed": true,
                        "name": entry.name,
                        "path": entry.path,
                    })))?
                );
            } else {
                println!("Removed: {}", entry.name);
            }
            Ok(())
        }
        Ok(None) => Err(format!("not found: {}", args.name_or_path).into()),
        Err(e) => Err(e.into()),
    }
}

fn cmd_projects_prune(
    args: ProjectsPruneArgs,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    dryrun::arm(args.dry_run);
    // One path in both modes: `prune_missing` computes the removals and then
    // writes the registry, and under a dry run the write barrier drops that write
    // while the removals still come back to be reported. The fork this replaces
    // recomputed the same list through a second filter, which is one more place
    // for the preview and the real run to disagree about what "prunable" means.
    let result = registry::prune_missing(args.ephemeral);

    if json {
        #[derive(serde::Serialize)]
        struct PrunedJson {
            name: String,
            path: String,
            /// `not-found` or `ephemeral`. Added when prune learned the second
            /// reason; a consumer that ignores it reads the array as before.
            reason: &'static str,
        }
        #[derive(serde::Serialize)]
        struct PruneReportJson {
            removed: Vec<PrunedJson>,
            /// Entries in a temporary directory that were **kept**, because
            /// `--ephemeral` was not passed. A consumer deciding whether the
            /// registry is tidy has to read this as well as `removed`.
            ephemeral_kept: Vec<PrunedJson>,
        }
        let row = |e: &registry::ProjectEntry, reason: registry::PruneReason| PrunedJson {
            name: e.name.clone(),
            path: e.path.clone(),
            reason: reason.slug(),
        };
        println!(
            "{}",
            serde_json::to_string_pretty(&PruneReportJson {
                removed: result
                    .removed
                    .iter()
                    .map(|(e, reason)| row(e, *reason))
                    .collect(),
                ephemeral_kept: result
                    .ephemeral_kept
                    .iter()
                    .map(|e| row(e, registry::PruneReason::Ephemeral))
                    .collect(),
            })?
        );
        return Ok(());
    }

    if !result.removed.is_empty() {
        // "Would remove" leads, and has to: `scripts/check-registry.sh` greps
        // the first word of this line to decide whether to warn at commit time.
        let verb = if args.dry_run {
            "Would remove"
        } else {
            "Removed"
        };
        println!(
            "{} {} project{}:",
            verb,
            result.removed.len(),
            if result.removed.len() == 1 { "" } else { "s" }
        );
        // Grouped by reason rather than listed flat. A destructive command that
        // covers two differently-shaped reasons has to say which rows it covered
        // for which, or `--dry-run` stops being something you can agree to
        // precisely.
        for reason in [
            registry::PruneReason::NotFound,
            registry::PruneReason::Ephemeral,
        ] {
            let group: Vec<_> = result
                .removed
                .iter()
                .filter(|(_, r)| *r == reason)
                .collect();
            if group.is_empty() {
                continue;
            }
            println!();
            println!("  {}:", reason.describe());
            for (entry, _) in group {
                println!("    {}  {}", entry.name, entry.path);
            }
        }
    } else {
        println!("Nothing to prune.");
    }

    // Said whether or not anything was removed: an otherwise-clean registry
    // holding four throwaway projects is exactly the state this is for, and
    // "Nothing to prune." on its own would be the wrong answer to it.
    if !result.ephemeral_kept.is_empty() {
        println!();
        println!(
            "{} project{} in a temporary directory, kept:",
            result.ephemeral_kept.len(),
            if result.ephemeral_kept.len() == 1 {
                ""
            } else {
                "s"
            }
        );
        for entry in &result.ephemeral_kept {
            println!("  {}  {}", entry.name, entry.path);
        }
        println!();
        println!("`fr projects prune --ephemeral` removes those too.");
    }

    if args.dry_run && !result.removed.is_empty() {
        println!();
        println!("Run `fr projects prune` to remove them.");
    }
    Ok(())
}

fn cmd_import(args: ImportArgs, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    dryrun::arm(args.dry_run);
    let (mut project, _lock) = lock_and_load()?;

    reject_add_to_shelved(&project, &args.track)?;

    let prefix = track_prefix(&project, &args.track)
        .ok_or_else(|| format!("no ID prefix configured for track '{}'", args.track))?
        .to_string();
    let token = resolve_mint_namespace(&project.frame_dir)?;

    let position = if args.top {
        task_ops::InsertPosition::Top
    } else if let Some(ref after_id) = args.after {
        task_ops::InsertPosition::After(after_id.clone())
    } else {
        task_ops::InsertPosition::Bottom
    };

    let markdown = std::fs::read_to_string(&args.file)
        .map_err(|e| format!("could not read {}: {}", args.file, e))?;

    let frame_dir = project.frame_dir.clone();
    let track = find_track_mut(&mut project, &args.track)
        .ok_or_else(|| format!("track not found: {}", args.track))?;

    let mint = Mint::new(&frame_dir, &args.track, &prefix, token.as_ref());
    let result = import::import_tasks(&markdown, track, position, mint)?;

    save_track(&project, &args.track)?;

    let imported: Vec<&Task> = find_track(&project, &args.track)
        .map(|t| {
            result
                .assigned_ids
                .iter()
                .filter_map(|id| task_ops::find_task_in_track(t, id))
                .collect()
        })
        .unwrap_or_default();
    report_task_write(json, "import", true, Some(&args.track), imported, || {
        println!(
            "imported {} tasks ({} including subtasks)",
            result.assigned_ids.len(),
            result.total_count
        );
        for id in &result.assigned_ids {
            println!("  {}", id);
        }
    })
}

fn cmd_delete(args: DeleteArgs, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    dryrun::arm(args.dry_run);
    use crate::io::recovery;

    let (mut project, _lock) = lock_and_load()?;

    // Resolve each ID to its track
    let mut to_delete: Vec<(String, String)> = Vec::new(); // (track_id, task_id)
    for task_id in &args.ids {
        let track_id = find_task_track(&project, task_id)
            .ok_or_else(|| task_not_found(&project.frame_dir, task_id))?
            .to_string();
        to_delete.push((track_id, task_id.clone()));
    }

    // The tasks as they stand — taken now because after the delete there is
    // nothing left to describe.
    let doomed: Vec<Task> = to_delete
        .iter()
        .filter_map(|(track_id, task_id)| snapshot(&project, track_id, task_id))
        .collect();

    // Show what will be deleted
    if !args.yes {
        refuse_to_prompt(json, "delete")?;
        for (track_id, task_id) in &to_delete {
            let track = find_track(&project, track_id)
                .ok_or_else(|| format!("track not found: {}", track_id))?;
            let task = task_ops::find_task_in_track(track, task_id)
                .ok_or_else(|| format!("task not found: {}", task_id))?;
            let subtree_size = task_ops::count_subtree_size(task);
            if subtree_size > 1 {
                eprintln!(
                    "  [{}] {} {} ({} subtasks)",
                    track_id,
                    task_id,
                    task.title,
                    subtree_size - 1
                );
            } else {
                eprintln!("  [{}] {} {}", track_id, task_id, task.title);
            }
        }
        eprint!("Delete {} task(s)? [y/n] ", to_delete.len());
        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;
        if !input.trim().eq_ignore_ascii_case("y") {
            eprintln!("cancelled");
            return Ok(());
        }
    }

    // Delete each task
    let mut tracks_to_save = std::collections::HashSet::new();
    for (track_id, task_id) in &to_delete {
        // Capture source text for recovery before deletion
        let track = find_track(&project, track_id)
            .ok_or_else(|| format!("track not found: {}", track_id))?;
        let task = task_ops::find_task_in_track(track, task_id)
            .ok_or_else(|| format!("task not found: {}", task_id))?;
        let source_text = crate::io::notes::serialize_with_notes(task);

        let track = find_track_mut(&mut project, track_id)
            .ok_or_else(|| format!("track not found: {}", track_id))?;
        task_ops::hard_delete_task(track, task_id, track_id)?;

        recovery::log_task_deletion(&project.frame_dir, task_id, track_id, &source_text);
        tracks_to_save.insert(track_id.clone());
    }

    // Save affected tracks
    for track_id in &tracks_to_save {
        save_track(&project, track_id)?;
    }

    report_task_write(json, "delete", true, None, doomed.iter().collect(), || {
        for (_, task_id) in &to_delete {
            println!("deleted {}", task_id);
        }
    })
}

// ---------------------------------------------------------------------------
// Actor token handlers
// ---------------------------------------------------------------------------

fn cmd_actor(args: ActorCmd, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    match args.action {
        None => cmd_actor_status(json),
        Some(ActorAction::Claim(a)) => cmd_actor_claim(a, json),
        Some(ActorAction::Set(a)) => cmd_actor_set(a, json),
        Some(ActorAction::Retire(a)) => cmd_actor_retire(a, json),
        Some(ActorAction::Merge(a)) => cmd_actor_merge(a, json),
        Some(ActorAction::List) => cmd_actor_list(json),
    }
}

/// Read registry + this clone's token, claim `token`, and persist both files.
///
/// A clone-wide (shared) claim also clears this working copy's local
/// `frame/.actor`, which would otherwise keep winning resolution and make the
/// claim look like a no-op. Returns the outcome and the cleared override's
/// token, if any.
fn finalize_claim(
    frame_dir: &std::path::Path,
    reg: &mut actors::ActorRegistry,
    token: &str,
    name: &str,
    scope: actors::TokenScope,
) -> Result<(actors::ClaimOutcome, Option<String>), Box<dyn std::error::Error>> {
    let current = actors::read_actor_token(frame_dir);
    let outcome = reg.claim(token, name, current.as_deref(), &actors::today())?;
    actors::write_actors(frame_dir, reg)?;
    actors::write_actor_token_scoped(frame_dir, token, scope)?;
    // Only when the shared file is a distinct path: a non-git project writes the
    // "shared" token *into* the local file, so clearing it would undo the claim.
    let cleared =
        if scope == actors::TokenScope::Shared && actors::shared_actor_path(frame_dir).is_some() {
            actors::clear_local_actor_token(frame_dir)?
        } else {
            None
        };
    Ok((outcome, cleared))
}

/// Warn, on stderr, about anything that keeps a just-written token from taking
/// effect where the user expects: a local override this claim removed, or a
/// local override in the *main* working tree that still shadows a clone-wide
/// claim made from a linked worktree.
fn report_claim_scope(
    frame_dir: &std::path::Path,
    token: &str,
    scope: actors::TokenScope,
    cleared_local: Option<String>,
) {
    if let Some(held) = cleared_local.filter(|h| h != token) {
        eprintln!(
            "note: removed this working copy's local frame/.actor (held '{}') so the \
             clone-wide token applies here.",
            held
        );
    }
    if scope != actors::TokenScope::Shared {
        return;
    }
    if let Some(main_frame) = crate::io::git::main_worktree_frame_dir(frame_dir)
        && let Some(main_token) = actors::read_local_actor_token(&main_frame)
        && main_token != token
    {
        let main_root = main_frame.parent().unwrap_or(&main_frame).display();
        eprintln!(
            "note: the main working tree ({}) has a local frame/.actor holding '{}', which \
             overrides the shared token there. Run `fr actor set {}` in it (or delete that \
             file) to put the whole clone on '{}'.",
            main_root, main_token, token, token
        );
    }
}

fn thin_frontier_notice(reg: &actors::ActorRegistry) {
    if reg.is_thin_frontier() {
        let remaining = reg.never_used_frontier().len();
        eprintln!(
            "note: only {} unused token(s) remain — explicit `fr actor set <token>` is recommended.",
            remaining
        );
    }
}

/// The `.md` files directly under `dir`, sorted. A missing directory is empty.
fn md_files_in(dir: &std::path::Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("md") {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

/// Done-task archives: `frame/archive/<track>.md`, an `# Archive — <track>`
/// header over a bare task list.
fn done_archive_files(frame_dir: &std::path::Path) -> Vec<PathBuf> {
    md_files_in(&frame_dir.join("archive"))
}

/// Archived whole-track files: `frame/archive/_tracks/<track>.md`, moved there
/// intact by `fr track archive`, so they still parse as tracks.
fn whole_track_archive_files(frame_dir: &std::path::Path) -> Vec<PathBuf> {
    md_files_in(&frame_dir.join("archive").join("_tracks"))
}

fn cmd_actor_merge(args: ActorMergeArgs, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    dryrun::arm(args.dry_run);
    use crate::model::archive::Archive;
    use crate::model::task_id::{TaskId, actor_namespace};
    use crate::ops::actor_merge::ProseHit;

    let mut project = load_project_cwd()?;
    let frame_dir = project.frame_dir.clone();
    let _lock = FileLock::acquire_default(&frame_dir)?;

    // Syntactic validation: token grammar, non-empty sources, no self-merge.
    actor_merge::validate_merge_request(&args.from, &args.into)?;

    let mut reg = actors::read_actors(&frame_dir)?;

    // The target must be an existing, active token.
    match reg.actors.get(&args.into) {
        Some(e) if e.is_retired() => {
            return Err(format!(
                "target token '{}' is retired — reactivate it with `fr actor set {}` before merging into it",
                args.into, args.into
            )
            .into());
        }
        Some(_) => {}
        None => {
            return Err(format!(
                "target token '{}' is not in the registry — claim it with `fr actor set {}` first",
                args.into, args.into
            )
            .into());
        }
    }

    // Source tokens that have a registry row get retired on apply; sources that
    // are pure id-drift (no row) are still renumbered.
    let retire: Vec<String> = args
        .from
        .iter()
        .filter(|t| matches!(reg.actors.get(*t), Some(e) if !e.is_retired()))
        .cloned()
        .collect();

    // Collect every id across tracks and archive files, then plan the remap.
    let mut all_ids: Vec<TaskId> = Vec::new();
    for (_, track) in &project.tracks {
        actor_merge::collect_ids_in_track(track, &mut all_ids);
    }
    // Two different shapes live under `frame/archive/`, and reading one as the
    // other loses data. A done-task archive is a `# Archive — <track>` header
    // followed by a bare task list (no `## Section` headers), which is what
    // `parse_archive` is for.
    let mut archives: Vec<(PathBuf, Archive)> = Vec::new();
    for path in done_archive_files(&frame_dir) {
        let content = std::fs::read_to_string(&path)?;
        let mut archive = crate::parse::parse_archive(&content);
        project_io::attach_archive(&frame_dir, &mut archive);
        actor_merge::collect_ids(&archive.tasks, &mut all_ids);
        archives.push((path, archive));
    }
    // An archived whole-track file under `_tracks/` still *is* a track — `fr
    // track archive` moved it there intact, sections and all. Read as a bare
    // task list it stops at the first `## Section` header after the tasks, and
    // the rewrite below would drop every section under that: this deleted a
    // whole `## Done` section, completed tasks included, and left the ids in it
    // out of the census that makes the remap collision-free.
    let mut track_archives: Vec<(PathBuf, Track)> = Vec::new();
    for path in whole_track_archive_files(&frame_dir) {
        let content = std::fs::read_to_string(&path)?;
        let mut track = crate::parse::parse_track(&content);
        project_io::attach_track(&frame_dir, &mut track);
        actor_merge::collect_ids_in_track(&track, &mut all_ids);
        track_archives.push((path, track));
    }

    let into_tok = actor_namespace(&args.into);
    let from_set: HashSet<String> = args.from.iter().cloned().collect();
    let pairs = actor_merge::build_merge_map(&all_ids, &from_set, into_tok.as_ref());

    if pairs.is_empty() && retire.is_empty() {
        return Err(format!(
            "nothing to merge: no ids in namespace(s) {} and no matching active registry row",
            args.from.join(", ")
        )
        .into());
    }

    let map: HashMap<String, TaskId> = pairs
        .iter()
        .map(|(o, n)| (o.as_str().to_string(), n.clone()))
        .collect();

    // Apply in memory (for both the preview and the real run), gathering the
    // prose occurrences and which files changed.
    let mut hits: Vec<(String, ProseHit)> = Vec::new();
    let mut changed_tracks: Vec<String> = Vec::new();
    for (id, track) in project.tracks.iter_mut() {
        let mut local: Vec<ProseHit> = Vec::new();
        if actor_merge::apply_map_to_track(track, &map, args.rewrite_notes, &mut local) {
            changed_tracks.push(id.clone());
        }
        for h in local {
            hits.push((format!("track:{}", id), h));
        }
    }
    let mut changed_archives: Vec<usize> = Vec::new();
    for (i, (path, archive)) in archives.iter_mut().enumerate() {
        let mut local: Vec<ProseHit> = Vec::new();
        let changed = actor_merge::apply_map_to_tasks(
            &mut archive.tasks,
            &map,
            args.rewrite_notes,
            &mut local,
        );
        let label = format!(
            "archive:{}",
            path.file_name().and_then(|s| s.to_str()).unwrap_or("")
        );
        if changed {
            changed_archives.push(i);
        }
        for h in local {
            hits.push((label.clone(), h));
        }
    }
    let mut changed_track_archives: Vec<usize> = Vec::new();
    for (i, (path, track)) in track_archives.iter_mut().enumerate() {
        let mut local: Vec<ProseHit> = Vec::new();
        let changed = actor_merge::apply_map_to_track(track, &map, args.rewrite_notes, &mut local);
        let label = format!(
            "archive:_tracks/{}",
            path.file_name().and_then(|s| s.to_str()).unwrap_or("")
        );
        if changed {
            changed_track_archives.push(i);
        }
        for h in local {
            hits.push((label.clone(), h));
        }
    }

    // Persist, unless this is a dry run.
    if !args.dry_run {
        // Tracks and archives are renumbered before the registry is written, so
        // an interruption leaves ids already remapped while the source tokens are
        // still active — silent, and a naive retry finds no source-namespace ids
        // to work from. The marker records which tokens still need retiring.
        let marker = crate::io::inflight::InFlight::begin(
            &project.frame_dir,
            crate::io::inflight::Operation::ActorMerge {
                sources: args.from.clone(),
                target: args.into.clone(),
            },
            &format!(
                "fr actor merge {} --into {}",
                args.from.join(" "),
                args.into
            ),
        )?;

        for tid in &changed_tracks {
            save_track(&project, tid)?;
        }
        let rel = |path: &Path| {
            path.strip_prefix(&frame_dir)
                .unwrap_or(path)
                .to_string_lossy()
                .to_string()
        };
        for &i in &changed_archives {
            let (path, archive) = &archives[i];
            project_io::save_archive(&frame_dir, &rel(path), archive)?;
        }
        for &i in &changed_track_archives {
            let (path, track) = &track_archives[i];
            project_io::save_track(&frame_dir, &rel(path), track)?;
        }
        for tok in &retire {
            reg.retire(tok, &actors::today())?;
        }
        actors::write_actors(&frame_dir, &reg)?;
        marker.commit();

        // The remap is collision-free by construction; verify against a reload.
        if let Ok(reloaded) = project_io::load_project(&project.root) {
            let dups = check::check_project(&reloaded)
                .errors
                .iter()
                .filter(|e| matches!(e, check::CheckError::DuplicateId { .. }))
                .count();
            if dups > 0 {
                eprintln!(
                    "warning: {} duplicate id(s) present after merge — run `fr check`",
                    dups
                );
            }
        }
    }

    if json {
        let renamed: Vec<_> = pairs
            .iter()
            .map(|(o, n)| serde_json::json!({ "old": o.as_str(), "new": n.as_str() }))
            .collect();
        let prose: Vec<_> = hits
            .iter()
            .map(|(src, h)| {
                serde_json::json!({
                    "source": src,
                    "old": h.old,
                    "new": h.new,
                    "is_citation": h.is_citation,
                    "rewritten": args.rewrite_notes && !h.is_citation,
                    "context": h.context,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&with_dry_run(serde_json::json!({
                "into": args.into,
                "from": args.from,
                "dry_run": args.dry_run,
                "applied": !args.dry_run,
                "renamed": renamed,
                "retired": retire,
                "prose_hits": prose,
            })))?
        );
        return Ok(());
    }

    if args.dry_run {
        println!("DRY RUN — no files written\n");
    }
    println!("Merge {} → {}", args.from.join(" + "), args.into);

    if pairs.is_empty() {
        println!("\n(no ids to renumber)");
    } else {
        println!("\n{} id(s) renumbered:", pairs.len());
        for (o, n) in &pairs {
            println!("  {:<18} → {}", o.as_str(), n.as_str());
        }
    }

    if !hits.is_empty() {
        println!("\nprose references ({}):", hits.len());
        for (src, h) in &hits {
            let tag = if h.is_citation {
                "  [git citation — NOT rewritten]"
            } else if args.rewrite_notes {
                "  [rewritten]"
            } else {
                "  [report only — pass --rewrite-notes to rewrite]"
            };
            println!("  [{}] {} → {}{}", src, h.old, h.new, tag);
            println!("      …{}…", h.context);
        }
    }

    let retire_verb = if args.dry_run {
        "would retire"
    } else {
        "retired"
    };
    if !retire.is_empty() {
        println!("\ntokens {}: {}", retire_verb, retire.join(", "));
    }

    if args.dry_run {
        println!("\nRe-run without --dry-run to apply.");
    } else {
        println!(
            "\nMerged into '{}'. Any working copy still holding {} must be re-pointed \
             (`fr actor set {}` there, or delete its `frame/.actor` to inherit the shared token).",
            args.into,
            args.from
                .iter()
                .map(|t| format!("'{}'", t))
                .collect::<Vec<_>>()
                .join("/"),
            args.into
        );
    }
    Ok(())
}

fn cmd_actor_status(json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let project = load_project_cwd()?;
    let frame_dir = &project.frame_dir;
    let reg = actors::read_actors(frame_dir)?;
    let local = actors::read_local_actor_token(frame_dir);
    let shared = actors::read_shared_actor_token(frame_dir);
    let (token, token_source) = actors::actor_token_with_source(frame_dir);
    let entry = token.as_ref().and_then(|t| reg.actors.get(t));
    let frontier_remaining = reg.never_used_frontier().len();
    // How this working copy resolved its token: a local override, the clone-wide
    // shared token, the main working tree's token (linked worktree), or nothing.
    let source = match token_source {
        actors::TokenSource::Local => "local",
        actors::TokenSource::Shared => "shared",
        actors::TokenSource::MainWorktree => "inherited",
        actors::TokenSource::None => "none",
    };

    if json {
        #[derive(serde::Serialize)]
        struct StatusJson {
            token: Option<String>,
            claimed: bool,
            primary: bool,
            in_registry: bool,
            state: Option<String>,
            name: Option<String>,
            source: String,
            frontier_remaining: usize,
            thin_frontier: bool,
        }
        let status = StatusJson {
            primary: token.as_deref() == Some("null"),
            in_registry: entry.is_some(),
            state: entry.map(|e| e.state.clone()),
            name: entry.map(|e| e.name.clone()),
            claimed: token.is_some(),
            token: token.clone(),
            source: source.to_string(),
            frontier_remaining,
            thin_frontier: reg.is_thin_frontier(),
        };
        println!("{}", serde_json::to_string_pretty(&status)?);
        return Ok(());
    }

    // A short note on where a tokened identity came from.
    let inherited_note = |main: Option<PathBuf>| match main.as_ref().and_then(|f| f.parent()) {
        Some(root) => format!(
            "  (inherited from the main working tree {})",
            root.display()
        ),
        None => "  (inherited from the main working tree)".to_string(),
    };
    let scope_note = match token_source {
        actors::TokenSource::Shared => "  (shared clone token, inherited by worktrees)".to_string(),
        actors::TokenSource::MainWorktree => {
            inherited_note(crate::io::git::main_worktree_frame_dir(frame_dir))
        }
        actors::TokenSource::Local if shared.is_some() && shared != local => {
            "  (local override; shared token differs)".to_string()
        }
        actors::TokenSource::Local => "  (local to this worktree)".to_string(),
        actors::TokenSource::None => String::new(),
    };

    match &token {
        None => {
            println!("This working copy is unclaimed (operating as primary / legacy, untokened).");
            if let crate::io::git::WorktreeKind::Linked { main_root } =
                crate::io::git::worktree_kind(frame_dir)
            {
                // A worktree can't auto-claim on first mint, so say so here
                // rather than letting the next `fr add` be the messenger.
                println!(
                    "This is a linked git worktree, so a mint here will not auto-claim a token."
                );
                println!(
                    "Run `fr actor claim` in the main working tree{} to claim one for the whole \
                     clone, or `fr actor claim --local` here to run this worktree as its own actor.",
                    match main_root {
                        Some(root) => format!(" ({})", root.display()),
                        None => String::new(),
                    }
                );
            } else {
                println!(
                    "Run `fr actor claim` to claim a token, or `fr actor set null` to record this clone as primary."
                );
            }
        }
        Some(tok) if tok == "null" => {
            println!("Token: null — primary (untokened){}", scope_note);
            if entry.is_none() {
                println!(
                    "warning: token 'null' is not in the registry (run `fr actor set null` to record it)"
                );
            }
        }
        Some(tok) => match entry {
            Some(e) => println!("Token: {} ({}) — {}{}", tok, e.state, e.name, scope_note),
            None => {
                println!("Token: {}{}", tok, scope_note);
                println!(
                    "warning: token '{}' is not in the registry (run `fr actor set {}` to record it)",
                    tok, tok
                );
            }
        },
    }

    thin_frontier_notice(&reg);
    Ok(())
}

fn cmd_actor_claim(args: ActorClaimArgs, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    dryrun::arm(args.dry_run);
    let project = load_project_cwd()?;
    let frame_dir = project.frame_dir.clone();
    let _lock = FileLock::acquire_default(&frame_dir)?;

    let mut reg = actors::read_actors(&frame_dir)?;
    let token = match reg.auto_pick() {
        Some(t) => t,
        None => {
            let hint = if reg.has_retired() {
                "no unused tokens remain. Reclaim a retired token with `fr actor set <retired-token>` (see `fr actor list`), or claim a custom multi-char token with `fr actor set <aa|foo|…>`."
            } else {
                "no unused tokens remain. Claim a custom multi-char token with `fr actor set <aa|foo|…>`."
            };
            return Err(hint.into());
        }
    };

    let name = args.name.unwrap_or_else(actors::default_name);
    let scope = if args.local {
        actors::TokenScope::Local
    } else {
        actors::TokenScope::Shared
    };
    let (_, cleared) = finalize_claim(&frame_dir, &mut reg, &token, &name, scope)?;
    report_claim_scope(&frame_dir, &token, scope, cleared);

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&with_dry_run(serde_json::json!({
                "token": token,
                "outcome": "created",
            })))?
        );
    } else {
        println!("claimed token '{}'", token);
        thin_frontier_notice(&reg);
    }
    Ok(())
}

fn cmd_actor_set(args: ActorSetArgs, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    dryrun::arm(args.dry_run);
    let project = load_project_cwd()?;
    let frame_dir = project.frame_dir.clone();
    let _lock = FileLock::acquire_default(&frame_dir)?;

    let warnings = actors::validate_token(&args.token)?;
    for w in &warnings {
        eprintln!("warning: {}", w);
    }

    let mut reg = actors::read_actors(&frame_dir)?;
    let name = args.name.unwrap_or_else(actors::default_name);
    // The null (primary) token is always local — the shared token is a real
    // letter that worktrees inherit, never null.
    let scope = if args.local || args.token == "null" {
        actors::TokenScope::Local
    } else {
        actors::TokenScope::Shared
    };
    let (outcome, cleared) = finalize_claim(&frame_dir, &mut reg, &args.token, &name, scope)?;
    report_claim_scope(&frame_dir, &args.token, scope, cleared);

    let outcome_str = match outcome {
        actors::ClaimOutcome::Created => "created",
        actors::ClaimOutcome::Reclaimed => "reclaimed",
        actors::ClaimOutcome::AlreadyOwned => "already_owned",
    };

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&with_dry_run(serde_json::json!({
                "token": args.token,
                "outcome": outcome_str,
            })))?
        );
        return Ok(());
    }

    match outcome {
        actors::ClaimOutcome::Created if args.token == "null" => {
            println!("claimed token 'null' (primary / untokened)");
        }
        actors::ClaimOutcome::Created => println!("claimed token '{}'", args.token),
        actors::ClaimOutcome::Reclaimed => {
            println!("reclaimed retired token '{}'", args.token)
        }
        actors::ClaimOutcome::AlreadyOwned => {
            println!(
                "token '{}' is already claimed by this working copy (no change)",
                args.token
            )
        }
    }
    thin_frontier_notice(&reg);
    Ok(())
}

fn cmd_actor_retire(args: ActorRetireArgs, json: bool) -> Result<(), Box<dyn std::error::Error>> {
    dryrun::arm(args.dry_run);
    let project = load_project_cwd()?;
    let frame_dir = project.frame_dir.clone();
    let _lock = FileLock::acquire_default(&frame_dir)?;

    let mut reg = actors::read_actors(&frame_dir)?;
    reg.retire(&args.token, &actors::today())?;
    actors::write_actors(&frame_dir, &reg)?;

    let is_own = actors::read_actor_token(&frame_dir).as_deref() == Some(args.token.as_str());

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&with_dry_run(serde_json::json!({
                "token": args.token,
                "outcome": "retired",
                "was_own": is_own,
            })))?
        );
        return Ok(());
    }

    println!("retired token '{}'", args.token);
    if is_own {
        eprintln!(
            "warning: this working copy's token ('{}') is now retired — run `fr actor claim` or `fr actor set <token>` to claim a new one.",
            args.token
        );
    }
    Ok(())
}

fn cmd_actor_list(json: bool) -> Result<(), Box<dyn std::error::Error>> {
    let project = load_project_cwd()?;
    let reg = actors::read_actors(&project.frame_dir)?;
    let current = actors::read_actor_token(&project.frame_dir);

    if json {
        #[derive(serde::Serialize)]
        struct RowJson {
            token: String,
            name: String,
            state: String,
            #[serde(skip_serializing_if = "Option::is_none")]
            claimed: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            retired: Option<String>,
            is_current: bool,
        }
        let rows: Vec<RowJson> = reg
            .actors
            .iter()
            .map(|(t, e)| RowJson {
                is_current: current.as_deref() == Some(t.as_str()),
                token: t.clone(),
                name: e.name.clone(),
                state: e.state.clone(),
                claimed: e.claimed.clone(),
                retired: e.retired.clone(),
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }

    if reg.actors.is_empty() {
        println!(
            "No actors registered (this project predates actor tokens; it operates as primary/legacy)."
        );
        return Ok(());
    }

    let token_w = reg.actors.keys().map(|t| t.len()).max().unwrap_or(5).max(5);
    for (tok, e) in &reg.actors {
        let marker = if current.as_deref() == Some(tok.as_str()) {
            "*"
        } else {
            " "
        };
        let date = match e.state.as_str() {
            "retired" => e.retired.as_deref().map(|d| format!("retired {}", d)),
            _ => e.claimed.as_deref().map(|d| format!("claimed {}", d)),
        }
        .unwrap_or_default();
        println!(
            "{} {:<token_w$}  {:<8}  {:<20}  {}",
            marker, tok, e.state, e.name, date
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Recovery handlers
// ---------------------------------------------------------------------------

fn cmd_recovery(args: RecoveryCmd, global_json: bool) -> Result<(), Box<dyn std::error::Error>> {
    use crate::io::recovery;

    match args.action {
        Some(RecoveryAction::Prune(prune_args)) => {
            dryrun::arm(prune_args.dry_run);
            let project = load_project_cwd()?;
            let before = if let Some(ref s) = prune_args.before {
                Some(
                    chrono::DateTime::parse_from_rfc3339(s)
                        .map_err(|e| format!("invalid timestamp '{}': {}", s, e))?
                        .with_timezone(&chrono::Utc),
                )
            } else {
                None
            };
            let count = recovery::prune_recovery(&project.frame_dir, before, prune_args.all)?;
            if args.json || global_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&with_dry_run(serde_json::json!({
                        "command": "recovery prune",
                        "changed": count > 0,
                        "pruned": count,
                    })))?
                );
            } else {
                println!("pruned {} entries", count);
            }
            Ok(())
        }
        Some(RecoveryAction::Path) => {
            let project = load_project_cwd()?;
            let path = recovery::recovery_log_path(&project.frame_dir);
            if args.json || global_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "command": "recovery path",
                        "path": path.display().to_string(),
                    }))?
                );
            } else {
                println!("{}", path.display());
            }
            Ok(())
        }
        None => {
            let project = load_project_cwd()?;
            let json = args.json || global_json;
            // `--for` names one task, so paging it makes no sense by default:
            // the whole point is to see every entry that mentions it.
            let limit = match (args.limit, args.for_id.is_some()) {
                (Some(n), _) => Some(n),
                (None, true) => None,
                (None, false) => Some(10),
            };
            let since = if let Some(ref s) = args.since {
                Some(
                    chrono::DateTime::parse_from_rfc3339(s)
                        .map_err(|e| format!("invalid timestamp '{}': {}", s, e))?
                        .with_timezone(&chrono::Utc),
                )
            } else {
                None
            };

            let listing = recovery::read_recovery_filtered(
                &project.frame_dir,
                limit,
                since,
                args.for_id.as_deref(),
                args.here,
            );

            if listing.entries.is_empty() {
                if json {
                    println!("[]");
                } else if let Some(id) = &args.for_id {
                    println!("No recovery log entries for {id}.");
                } else {
                    println!("No recovery log entries.");
                }
                return Ok(());
            }

            if json {
                let json_entries: Vec<serde_json::Value> =
                    listing.entries.iter().map(|e| e.to_json()).collect();
                println!("{}", serde_json::to_string_pretty(&json_entries)?);
            } else {
                for entry in &listing.entries {
                    print!("{}", entry.to_display_markdown());
                }
                // A silent truncation reads exactly like an empty tail, which is
                // how someone concluded an entry had never been written when it
                // was simply on the next page.
                let trees = listing.origins();
                if trees > 1 {
                    print!("{} entries from {} working trees", listing.matched, trees);
                    if listing.hidden() > 0 {
                        print!(
                            " — showing {}, see all with `fr recovery --limit {}`",
                            listing.entries.len(),
                            listing.matched
                        );
                    }
                    println!();
                } else if listing.hidden() > 0 {
                    println!(
                        "showing {} of {} — see all with `fr recovery --limit {}`",
                        listing.entries.len(),
                        listing.matched,
                        listing.matched
                    );
                }
            }
            Ok(())
        }
    }
}
