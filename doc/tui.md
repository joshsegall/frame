# TUI Reference

Launch the TUI by running `fr` with no arguments.

## Views

### Track View

The default view. Shows a single track's tasks as an indented tree with expand/collapse. Switch between tracks with `1`-`9` or `Tab`/`Shift+Tab`.

### Tracks View

Overview of all tracks grouped by state (active, shelved, archived) with task count statistics. Switch to it with `0` or `` ` ``.

The header line shows the project name followed by up to two compact dim suffixes.

**`· worktree: BRANCH`** appears when this session is in a linked git worktree, naming the branch it has checked out (or the directory name when detached). It is absent in the clone's main working tree, where there is nothing to distinguish. This exists because `project.toml` is committed, so every worktree of a clone reports the *same* project name — without it, two sessions on two worktrees look identical. The terminal window title carries it too, as `frame · NAME (BRANCH)`, which is what tells two tabs apart.

**`· actor: a`** is this clone's actor token — the literal token, `· actor: primary` for the null/primary clone, or `· actor: unclaimed` when no token is set. A read-only indicator (it never claims a token); see `fr info` and `fr actor` for the full surface.

On a narrow terminal the actor segment is dropped first and the worktree segment second: a token is bookkeeping, while mistaking which working copy you are looking at means editing the wrong tree.

### Board View

A kanban-style cross-track view showing tasks in three columns: Ready, In Progress, and Done. Switch to it with `K`.

**Columns:**
- **Ready**: Todo tasks that are not blocked and have all deps resolved
- **In Progress**: Active tasks
- **Done**: Tasks completed within the last N days (configured by `board_done_days`, default 7)

**CC/All mode:** By default the board shows only `#cc`-tagged tasks. Press `c` to toggle between CC mode and All mode. The mode is shown in the Ready column header and persists across sessions.

**Layout:** Three equal columns when width >= 80. Below 80 columns, the Done column is hidden. Below 50 columns, single-column mode shows only the focused column.

### Inbox View

Shows inbox items with numbered indices and tags. Switch to it with `i`.

### Recent View

Done tasks grouped by resolved date, with a tree structure for subtasks. Switch to it with `r`. It lists done tasks from every loaded track, [shelved](concepts.md#tracks) ones included, so the Detail view opened from here (`Enter`) can sit on a shelved track. The state keys there do what `fr state` does: every transition is allowed except marking a task active, which is refused with a status message until the track is re-activated.

### Search View

Project-wide search results grouped by source (active tracks, inbox, archive). Open with `S` from any view. Supports cursor navigation, section jumping with `Alt+Up/Down`, and `Enter` to jump to a result in its original view. `Esc` returns to the search results; pressing `Esc` again restores the pre-search view.

### Detail View

Full view of a single task showing all fields as navigable regions: Title, Tags, Conflict, Added, Resolved, Deps, Spec, Refs, Note, Subtasks. Open with `Enter` on a task in Track view or Recent view.

Conflict, Added and Resolved are read-only, and each appears only when the task carries that field — so Resolved shows on a done task and is absent everywhere else. The metadata regions follow the same fixed order as `fr show`, `--json` and the markdown: short fields first, the unbounded note last. That matters most for Resolved, which is added when a task is completed and so used to land after the note, dozens of lines below the fold.

Conflict leads because `fr merge` writes no conflict markers into the file — this row is the only place in the TUI that says a task's other version was set aside into the recovery log. Clear it with `fr merge --resolve <ID>`. A breadcrumb trail always shows the origin (track prefix or "Recent") and any parent tasks when drilling into subtasks.

## Modes

| Mode | Description |
|------|-------------|
| Navigate | Normal browsing, keybindings dispatch actions |
| Search | Typing a search query (`/` to enter, `Enter` to execute, `Esc` to cancel) |
| Edit | Inline text editing (task titles, tags, fields) |
| Move | Reordering tasks/tracks with `j`/`k`, confirm with `Enter`, cancel with `Esc` |
| Triage | Moving inbox items to tracks (select track, then position) |
| Confirm | Yes/no prompt (e.g., delete inbox item, archive track) |
| Select | Multi-select mode for bulk operations on tasks |
| Command | Command palette fuzzy search (`>` to open) |

## Keybindings

### Global (All Views, Navigate Mode)

| Key | Action |
|-----|--------|
| `1`-`9` | Switch to track by number |
| `0`, `` ` `` | Switch to Tracks view |
| `K` | Switch to Board view |
| `i` | Switch to Inbox view |
| `r` | Switch to Recent view |
| `Tab` | Next view |
| `Shift+Tab` | Previous view |
| `QQ` | Quit (press `Q` twice) |
| `Ctrl+Q` | Quit immediately |
| `?` | Toggle help overlay |
| `/` | Enter search mode |
| `n` | Next search match |
| `N` | Previous search match |
| `>` | Open command palette |
| `T` | Open tag color editor |
| `P` | Open project picker |
| `J` | Jump to task by ID |
| `S` | Project-wide search (across all tracks, inbox, and archives) |
| `z`, `u`, `Ctrl+Z`, `Super+Z` | Undo |
| `Z`, `Ctrl+Y`, `Ctrl+Shift+Z`, `Super+Shift+Z` | Redo |
| `R` | Retry outstanding saves now (bound only while a save is outstanding) |

### Saving

Saves happen automatically as you work. A save can fail — most often because
another `fr` process is holding the project lock — and when it does, the edit
stays in memory and frame keeps re-attempting it in the background. Backoff
doubles from one second up to a minute per file, and one success writes
everything that accumulated in the meantime.

If a failure persists past the first retry, the rule under the tab bar shows
`unsaved: main.md - retry in 4s` — the file name when there is one, a count when
there are more, and the countdown to the next attempt. It is visible in every
view and every mode, and stays up until every outstanding file has saved. A
failure that the next retry clears is never shown at all.

An error retrying cannot clear (a read-only filesystem, permission denied, no
space) is not retried on the timer; `R`, or the palette's "Retry saving N files",
tries it anyway and resets the backoff. `R` waits briefly for the project lock
where the timer does not — the timer runs on the event tick and cannot afford to
block, while you have asked and are waiting. If another `fr` holds the lock
throughout, `R` says so rather than repeating what the files failed with last
time, which it has not rechecked.

While a file is outstanding, an external change to it is **merged** rather than
allowed to overwrite the unsaved version — see
[architecture.md](architecture.md#file-watching--conflict-resolution).

**Archiving or deleting a track asks `project.toml` on disk first**, and refuses
when another `fr` has already archived that track or removed it. Neither
operation is a save, so neither is protected by the merge: both act on
`tracks/<file>`, and once the other process has moved it, the session's copy
would be written back to that path and — for an archive — renamed over the copy
now in `archive/_tracks/`. A rename does not consult what it lands on, so
nothing would be merged and nothing would reach the recovery log. The status
line says which of the two happened, nothing is changed, and the session takes
the config it has just read, so the track leaves the tracks view as it would
have on the next reload.

If `frame/` is not writable when the TUI starts, the rule says `frame/ not
writable` straight away rather than letting you find out at the first save.

Quitting with anything still unsaved copies it into `frame/.rescue/`, prints what
could not be saved and where the copies went, and exits non-zero. The copy is
best-effort — the cause of the failed save may stop it too.

**The report says which files have a copy and which do not, one by one.** A file
that got no copy is marked `[NO RESCUE COPY — this one is gone]` on its own line,
and the summary says how many of the listed files were actually written. A rescue
that saves some files and not others is the case worth being precise about: it is
the one where a reassuring message would send you to a directory expecting to find
work that is not in it.

**`fr check` keeps saying so** until the directory is dealt with. The exit message
names `frame/.rescue/` once, on a terminal that is often closed straight after —
so the copies would otherwise sit there being the only version of that work with
nobody looking. Compare each against the live file, then move it into place or
delete it; there is no automatic repair, because which version wins is exactly the
judgement a machine cannot make.

The directory stays in the working copy rather than being shared across worktrees
like the [recovery log](concepts.md#recovery), deliberately: a rescue copy is read
within minutes of the crash that produced it or not at all, and `frame/.rescue/`
next to the files it shadows is where someone will actually look.

### Track View — Navigate Mode

**Cursor movement:**

| Key | Action |
|-----|--------|
| `j`, `Down` | Move cursor down |
| `k`, `Up` | Move cursor up |
| `g`, `Home` | Jump to top |
| `G`, `End` | Jump to bottom |
| `Alt+Up` | Jump to previous top-level task |
| `Alt+Down` | Jump to next top-level task |

**Expand/collapse:**

| Key | Action |
|-----|--------|
| `l`, `Right` | Expand task |
| `h`, `Left` | Collapse task / go to parent |

**State changes:**

| Key | Action |
|-----|--------|
| `Space` | Cycle state: todo -> active -> done -> todo |
| `o` | Set todo |
| `x` | Set done |
| `b` | Toggle blocked |
| `~` | Toggle parked |
| `c` | Toggle `#cc` tag |

**Task creation:**

| Key | Action |
|-----|--------|
| `a` | Add task at bottom of backlog |
| `=` | Append to end of group (top-level = bottom; subtask = end of siblings) |
| `-` | Insert after cursor (sibling at same level; type `-` again to outdent) |
| `p` | Add task at top of backlog |
| `A` | Add subtask under cursor |

**Insert behavior by cursor position:**

| Key | On top-level | On child | On sub-child |
|---|---|---|---|
| `a` | Append to end of backlog | ← same | ← same |
| `p` | Prepend to top of backlog | ← same | ← same |
| `-` | Insert top-level after current | Insert sibling after current | Insert sibling after current |
| `- -` | *(already top)* | Promote to top-level | Promote to child level |
| `- - -` | | *(already top)* | Promote to top-level |
| `=` | Same as `a` | Append to end of parent's children | Append to end of parent's children |
| `A` | Add child | Add sub-child | *(max depth)* |

**Editing & actions:**

| Key | Action |
|-----|--------|
| `e` | Edit task title |
| `t` | Edit task tags |
| `E` | Edit the whole task in `$VISUAL`/`$EDITOR` (see below) |
| `Enter` | Open detail view |
| `m` | Enter move mode |
| `M` | Cross-track move |
| `C` | Set/clear cc-focus |
| `D` | Open dependency popup |
| `.` | Repeat last action |

**Filtering (prefix key `f`):**

| Key | Action |
|-----|--------|
| `fa` | Filter: active tasks |
| `fo` | Filter: todo tasks |
| `fb` | Filter: blocked tasks |
| `fp` | Filter: parked tasks |
| `fr` | Filter: ready tasks (todo/active, all deps resolved) |
| `ft` | Filter by tag (opens tag autocomplete) |
| `f Space` | Clear state filter |
| `ff` | Clear all filters |

**Multi-select:**

| Key | Action |
|-----|--------|
| `v` | Toggle selection on current task |
| `V` | Range select (from anchor to cursor) |
| `Ctrl+A` | Select all visible tasks |

With selection active (Select mode):

| Key | Action |
|-----|--------|
| `Space` | Cycle state on all selected |
| `x` | Set selected to done |
| `o` | Set selected to todo |
| `b` | Toggle blocked on selected |
| `~` | Toggle parked on selected |
| `t` | Bulk edit tags (`+tag -tag` syntax) |
| `d` | Bulk edit deps (`+ID -ID` syntax) |
| `m` | Bulk move selected tasks |
| `M` | Bulk cross-track move |
| `N` | Clear selection |
| `Esc` | Clear selection, return to Navigate |

### Board View — Navigate Mode

| Key | Action |
|-----|--------|
| `h`, `Left` | Move to previous column |
| `l`, `Right` | Move to next column |
| `j`, `Down` | Move cursor down within column |
| `k`, `Up` | Move cursor up within column |
| `g`, `Home` | Jump to top of column |
| `G`, `End` | Jump to bottom of column |
| `Enter` | Open detail view for selected task |
| `Esc` | Back / close |
| `c` | Toggle CC/All mode |
| `Space` | Cycle task state |
| `o` | Set todo |
| `x` | Mark done |
| `b` | Toggle blocked |
| `~` | Toggle parked |
| `e` | Edit task title |
| `t` | Edit task tags |
| `E` | Edit the whole task in `$VISUAL`/`$EDITOR` (see below) |
| `M` | Cross-track move |
| `D` | Show dependency graph |
| `ft` | Filter by tag |
| `ff` | Clear all filters |
| `.` | Repeat last action |

### Tracks View — Navigate Mode

| Key | Action |
|-----|--------|
| `j`, `Down` | Move cursor down |
| `k`, `Up` | Move cursor up |
| `g`, `Home` | Jump to top |
| `G`, `End` | Jump to bottom |
| `Enter` | Open track in Track view |
| `a`, `=` | Add new track (bottom of active list) |
| `-` | Insert new track after cursor |
| `p` | Add new track (top of active list) |
| `e` | Edit track name |
| `s` | Toggle shelve/activate |
| `C` | Set cc-focus |
| `m` | Reorder track (enter move mode) |

### Inbox View — Navigate Mode

| Key | Action |
|-----|--------|
| `j`, `Down` | Move cursor down |
| `k`, `Up` | Move cursor up |
| `g`, `Home` | Jump to top |
| `G`, `End` | Jump to bottom |
| `a`, `=` | Add new inbox item (bottom) |
| `-` | Insert item after cursor |
| `p` | Add new inbox item (top) |
| `e` | Edit item title |
| `t` | Edit item tags |
| `n` | Edit item note, cursor at end (inline multi-line editor) |
| `N` | Edit item note, cursor at start (inline multi-line editor) |
| `x` | Delete item (with confirmation) |
| `m` | Reorder item (enter move mode) |
| `Enter` | Triage item to a track |

### Recent View — Navigate Mode

| Key | Action |
|-----|--------|
| `j`, `Down` | Move cursor down |
| `k`, `Up` | Move cursor up |
| `g`, `Home` | Jump to top |
| `G`, `End` | Jump to bottom |
| `Enter` | Open detail view |
| `l`, `Right` | Expand subtask tree |
| `h`, `Left` | Collapse subtask tree |
| `Space` | Reopen task (5s grace period, press again to cancel) |

### Search View — Navigate Mode

| Key | Action |
|-----|--------|
| `j`, `Down` | Move cursor down |
| `k`, `Up` | Move cursor up |
| `g` | Jump to top |
| `G` | Jump to bottom |
| `Alt+Up` | Jump to previous group |
| `Alt+Down` | Jump to next group |
| `n` | Next result |
| `N` | Previous result |
| `Enter` | Jump to task in its original view |
| `Esc` | Close search results and return to pre-search view |
| `S` | Start a new project search |

**Notes:**
- View search (`/`) is independent from project search (`S`). They do not interact.
- After jumping to a task with `Enter`, pressing `Esc` returns to the search results.
- View-switching keys (`1`-`9`, `Tab`, `i`, `r`, `0`) dismiss search results.
- Archive results are displayed dimmed; `Enter` on an archive result opens it in the [archived task view](#archived-task-view).

### Archived Task View

A task `fr clean` moved to `frame/archive/<track>.md`, or one in a track archived whole under `frame/archive/_tracks/`, opens read-only: from `Enter` on an archive result in project search, or from `J` when no live task has the ID. It is the detail view's layout with a breadcrumb naming the archive, `archive: <track> (frame/archive/<track>.md) · read-only`.

Only reading is bound. `▲▼`/`jk` move between regions, `g`/`G` go to the top and bottom, and `Esc` returns to the view it was opened from, including a live detail view with its breadcrumbs. `J`, `S`, `?`, `QQ` and the view-switching keys work as they do anywhere else. Every other key, edits and state changes included, does nothing except say the task is read-only. What is on screen is the archive as read when the view opened; a live task that reuses the ID is never shown or touched from here.

### Detail View — Navigate Mode

**Region navigation:**

| Key | Action |
|-----|--------|
| `j`, `Down` | Next region / next subtask |
| `k`, `Up` | Previous region / previous subtask |
| `Tab` | Jump to next editable region |
| `Shift+Tab` | Jump to previous editable region |
| `g` | Jump to first region |
| `G` | Jump to last region |

**Editing:**

| Key | Action |
|-----|--------|
| `e`, `Enter` | Edit current region |
| `t` | Jump to Tags and edit |
| `@` | Jump to Refs and edit |
| `d` | Jump to Deps and edit |
| `E` | Edit the whole task in `$VISUAL`/`$EDITOR` (see below) |
| `n` | Jump to Note and edit, cursor at end |
| `N` | Jump to Note and edit, cursor at start |

**Editing in an external editor (`E`):**

`E` opens the task in `$VISUAL`, then `$EDITOR`, then `vi`. The file has a
header of `key: value` lines (`title`, `tags`, `deps`, `spec`, `refs`) between
two `---` lines, and the note below the second `---`. Lines starting with `#`
in the header are hints and are removed. An empty value removes that attribute.

- If the file does not parse, the editor opens again on your text, with the
  error on the first line.
- To cancel, exit the editor with a non-zero status (`:cq` in Vim), or save
  the file unchanged or empty.
- A `#tag` typed into the title is moved to the tags.
- Set `[ui] editor_hints = false` to leave out the `#` hint lines.
- One `u` undoes the whole edit.
- If the task was deleted while the editor was open, the edit is kept in the
  temp file, and the status line names it.

**State changes (same as Track view):**

| Key | Action |
|-----|--------|
| `Space` | Cycle state |
| `o` | Set todo |
| `x` | Set done |
| `b` | Toggle blocked |
| `~` | Toggle parked |
| `c` | Toggle cc tag |
| `M` | Cross-track move |

**Other:**

| Key | Action |
|-----|--------|
| `w` | Toggle note wrap |
| `y` | Copy task markdown to clipboard |
| `D` | Open dependency popup |
| `.` | Repeat last action |
| `Esc`, `Backspace` | Return to origin view (Track or Recent) |

### Edit Mode

| Key | Action |
|-----|--------|
| Characters | Insert text |
| `Left`, `Right` | Move cursor |
| `Alt+Left`, `Alt+Right` | Move by word |
| `Alt+b`, `Alt+f` | Move by word (readline) |
| `Home`, `Ctrl+A` | Jump to start of line |
| `Ctrl+E`, `End` | Jump to end of line |
| `Backspace` | Delete backward |
| `Alt+Backspace`, `Ctrl+Backspace` | Delete word backward |
| `Ctrl+U` | Kill to start of line |
| `Shift+Left/Right` | Extend selection |
| `Ctrl+C`, `Super+C` | Copy selection |
| `Ctrl+X`, `Super+X` | Cut selection |
| `Ctrl+V`, `Super+V` | Paste |
| `Ctrl+Z`, `Super+Z` | Inline undo |
| `Ctrl+Y`, `Ctrl+Shift+Z`, `Super+Shift+Z` | Inline redo |
| `Enter` | Confirm edit |
| `Esc` | Cancel edit |

**With autocomplete dropdown visible:**

| Key | Action |
|-----|--------|
| `Up`, `Down` | Navigate suggestions |
| `Tab` | Accept suggestion |
| `Enter` | Accept suggestion and confirm edit |
| `Esc` | Dismiss dropdown |

**Multi-line note editing (Detail view, Inbox view):**

| Key | Action |
|-----|--------|
| `Enter` | Insert newline |
| `Tab` | Insert 4 spaces |
| `Up`, `Down` | Move between lines |
| `Alt+Up`, `Alt+Down` | Jump between paragraphs |
| `Alt+w` | Toggle note wrap |
| `Cmd+J`, `Ctrl+J` | Join current line with next (vim-style) |
| `Esc` | Save and exit edit |

### Move Mode

| Key | Action |
|-----|--------|
| `j`, `Down` | Move item down (same depth, crosses parent boundaries) |
| `k`, `Up` | Move item up (same depth, crosses parent boundaries) |
| `h`, `Left` | Outdent: promote to parent's level |
| `l`, `Right` | Indent: make child of sibling above |
| `g`, `Home` | Move to top |
| `G`, `End` | Move to bottom |
| `Enter` | Confirm position (re-keys IDs if depth/parent changed) |
| `Esc` | Cancel and restore |

### Search Mode

| Key | Action |
|-----|--------|
| Characters | Type search query (regex) |
| `Enter` | Execute search |
| `Esc` | Cancel search |
| `Up` | Previous search history |
| `Down` | Next search history |

After confirming a search with `Enter`, clear the active search with `Esc` in most views. In Detail view, use `Backspace` instead (since `Esc` navigates back).

Like filters, an active search is session-only — not persisted to `.state.json`, cleared on restart and when switching projects. The search *history* (`Up`/`Down` in the prompt) does persist.

### Triage Mode

**Step 1 — Select track:**

| Key | Action |
|-----|--------|
| Characters | Filter track list |
| `Up`, `Down` | Navigate tracks |
| `Enter` | Select track |
| `Esc` | Cancel triage |

**Step 2 — Select position:**

| Key | Action |
|-----|--------|
| `t` | Insert at top |
| `b`, `Enter` | Insert at bottom |
| `Up`, `Down` | Navigate options |
| `Esc` | Cancel |

### Confirm Mode

| Key | Action |
|-----|--------|
| `y` | Confirm action |
| `n`, `Esc` | Cancel |

### Command Palette

| Key | Action |
|-----|--------|
| Characters | Filter actions |
| `Up`, `Down` | Navigate actions |
| `Enter` | Execute selected action |
| `Backspace` | Delete filter char (or close if empty) |
| `Esc` | Close palette |

Actions are context-sensitive — the available set depends on the current view (Track, Detail, Tracks, Inbox, Recent). Uses fuzzy matching: type any part of an action name to filter. Each action shows its keyboard shortcut, making the palette useful for discovering keybindings.

Some actions are **palette-only** (no direct key binding):

| Action | View | Description |
|--------|------|-------------|
| Mark done (#wontdo) | Track | Add `#wontdo` tag and mark task done |
| Mark done (#duplicate) | Track | Add `#duplicate` tag and mark task done |
| Collapse all | Track | Collapse all expanded tasks |
| Expand all | Track | Expand all tasks with children |
| Delete task | Track, Detail, Recent | Permanently delete a task (supports bulk with multi-select) |
| Import tasks | Track | Import tasks from a markdown file into the current track |
| Archive track | Tracks | Archive a non-empty track (refused when another process has already archived or removed it) |
| Delete track | Tracks | Delete an empty track (a track with tasks must be archived instead; refused when another process has archived or removed it) |
| Unarchive track | Tracks | Restore an archived track to active |
| Rename track prefix | Tracks | Rename a track's ID prefix (refused on an archived track — unarchive it first) |
| Check project | Global | Run project integrity check and display results |
| Preview clean | Global | Preview what `fr clean` would do |
| Prune recovery | Global | Remove old entries from the recovery log |
| View recovery log | Global | Open recovery log overlay showing recent entries |

## Overlays

### Help Overlay (`?`)

Context-sensitive keybinding reference. Scrollable with `j`/`k`, `g`/`G` to jump. Close with `?` or `Esc`.

The frame version and repo link are pinned to the bottom of the overlay and do not scroll — only the bindings above them move, and the `▲`/`▼` border indicators refer to those.

### Recovery Log Overlay

Shows the most recent recovery log entries. Open from the command palette ("View recovery log").

- `j`/`k` or `Up`/`Down` — scroll
- `Alt+Up`/`Alt+Down` — jump to previous/next log entry
- `g`/`G` — jump to top/bottom
- `PageUp`/`PageDown` — scroll by page
- `Esc` or `q` — close

### Results Overlay

Displays structured results from "Check project" and "Preview clean" palette actions. Open from the command palette.

- `j`/`k` or `Up`/`Down` — scroll
- `g`/`G` — jump to top/bottom
- `PageUp`/`PageDown` — scroll by page
- `Esc` — close

### Tag Color Editor (`T`)

Popup for assigning colors to tags from a 10-swatch palette.

- `j`/`k` — navigate tags
- `Enter` — open color picker
- `Backspace` — clear tag color
- `Esc` — close

In the color picker:
- `h`/`l` — navigate swatches
- `Enter` — assign color
- `Backspace` — clear color
- `Esc` — close picker

### Dependency Popup (`D`)

Shows upstream (blocked by) and downstream (blocking) dependencies in an expandable tree.

- `j`/`k` — navigate entries
- `h`/`l` — collapse/expand
- `g`/`G` — jump to first/last
- `Enter` — jump to task (cross-track)
- `Esc` — close

The popup has two sections: **Blocked by** (tasks this task depends on) and **Blocking** (tasks that depend on this task). When a section has 1-2 entries, they are auto-expanded one level. With 3+ entries, they start collapsed. Empty sections show "(nothing)".

Circular dependencies marked with `↻`. Missing deps shown as `[?]`.

A dep whose task has been **archived** is not missing: it shows as the done task it is, with its title, and the right-hand column reads `<track> · archived` instead of the track name alone. Archives hold finished work, so the dependency is satisfied — the same reading `fr deps` and `fr check` take. Without the marker the row would look like an ordinary done task sitting in a file it is no longer in.

### Project Picker (`P`)

Switch between registered frame projects without leaving the TUI. If `fr` is launched outside any project, the picker opens automatically.

- `j`/`k` — navigate project list
- `Enter` — switch to selected project
- `s` — toggle sort (recent vs. alphabetical)
- `X` — remove project from registry (press twice to confirm)
- `Esc` — close

Projects are listed with their name and abbreviated path. The current project is highlighted. Missing projects (directory no longer exists) are shown dimmed with "(not found)".

**Git worktrees appear indented under the project they belong to**, labelled by the branch they have checked out rather than by the project name every worktree of a clone shares. They sort with their project rather than among the projects, and a worktree whose entry is dead — the worktree has been removed — is retired when the picker opens, so the list is what exists. See [`fr projects`](cli.md#fr-projects) for what makes that safe.

**The picker is also where a deleted project lands you.** If the `frame/` directory of the open project disappears mid-session — a `git worktree remove` on the worktree you were looking at, an `rm -rf` elsewhere — the session drops to the picker with a line naming what went away. A brief disappearance does not count: `git checkout`, `stash` and rebase can remove `frame/` on their way to putting a different version there, so the directory has to stay missing, and a git operation in progress suppresses it entirely.

A deleted project gets **no exit writes**: no `.state.json`, and no `.rescue/` copies of work that never reached disk. Both would write into the directory that just went away, and a rescue copy of a project someone deleted on purpose reinstates exactly what the deletion meant to remove — at whatever size the project was. So the session is wound up as though nothing were outstanding, whether or not something was; the notice says how many files went with it rather than leaving that to be discovered later.

### Prefix Rename (via Command Palette)

3-step flow for renaming a track's ID prefix (e.g., `EFF` to `FX`):

1. **Edit**: Inline editor opens pre-filled with the current prefix, text selected. Type the new prefix (auto-uppercased). Live validation shows errors for empty, non-alphanumeric, or duplicate prefixes. `Enter` to proceed, `Esc` to cancel.
2. **Confirm**: Popup shows old/new prefix, blast radius (task ID count, dep references across tracks), and a warning that the operation cannot be undone. `Enter` to confirm, `Esc` to go back to editing.
3. **Execute**: Renames all task IDs and subtask IDs in the track, updates dep references across all other tracks, renames IDs in the archive file, and updates `project.toml`. Inserts an undo sync marker (no undo — use git to revert).

### Conflict Popup

Appears when an external file change conflicts with an in-progress edit. Shows the orphaned text. `Esc` to dismiss.

### Notes Layout Changes

When another process changes where the project keeps notes — `fr layout notes` run in a shell, or `git pull`/`checkout` bringing in a converted `project.toml` — the TUI stops saving at once and shows a dialog naming the old and new layout. Its only action is `Enter` (or `r`) to reload; `Ctrl+Q` quits. Every other key does nothing. There is no way to keep working in the old layout.

Before every save the TUI re-reads the layout with the project lock held, so no write can land in the old layout even if the file watcher has not caught up. Anything the session had not yet saved — a file a save failed for, the text being edited — goes to the recovery log (`fr recovery`), not `.rescue/`, and the dialog names it: a rescued track file copied back over the converted project would undo the conversion. Reload loads the project from disk in the new layout and keeps the view, cursor and expanded state where they still apply. If the layout command was interrupted, the dialog names it and Reload waits until a write command in a shell has finished it.

## Features

### Autocomplete

Activates automatically during editing:

- **Tag editing** — suggests tags from config `tag_colors`, `ui.default_tags`, and all existing tags
- **Dep editing** — suggests task IDs from all tracks
- **Spec/Ref editing** — suggests file paths from the project (up to 3 levels deep, filtered by `ref_extensions` and `ref_paths` config)

The dropdown appears immediately when entering edit mode on an eligible field — no keypress is needed to trigger it. It also activates during inline tag editing (`t` in Track view), filter tag selection (`ft`), and jump-to-task (`J`).

Filtering is case-insensitive substring matching. Word extraction depends on the field: tag autocomplete matches the word after the last space; dep autocomplete matches after the last comma or space; file path autocomplete matches after the last **comma**, since a `ref:` or `spec:` value may contain spaces.

**Ref and spec fields are comma-separated when you edit them**, matching the file format — accepting a completion inserts the `, ` for you. Splitting them on whitespace as well would make `doc/design notes.md` into two refs.

A ref or spec path **renders in the error colour when it will not do what it says** — there is no file behind it, or the file is one only this working copy can see: an absolute path, one that escapes the project root, or one git is ignoring. The first is the stale ref whose file moved; the others resolve here and nowhere else, which is exactly why nothing but the colour would ever tell you. `fr check` reports the same three, as one error and two warnings.

**Editing still accepts anything you type.** The CLI refuses the last three outright, and the editor deliberately does not: there is no `--force` to offer, and discarding what you just typed is worse than storing it and colouring it. A location suffix (`#anchor`, `:807`, `:807-820`) is never validated.

What the editor *does* do is **fold `.` and `..` away** on save, exactly as `fr ref add` stores them, so `./sub/../real.md` becomes `real.md` on both surfaces. That also makes the field's duplicate-collapsing work by file rather than by string: two spellings of one path entered together become one entry.

`Tab` accepts the selected suggestion and stays in edit mode. `Enter` accepts and confirms the edit. `Esc` dismisses the dropdown but stays in edit mode.

### Undo/Redo

Full undo/redo stack for all TUI mutations: state changes, title edits, task creation, moves, field edits, inbox operations, track management, and section moves.

- `z`, `u`, or `Ctrl+Z` — undo
- `Z`, `Ctrl+Y`, or `Ctrl+Shift+Z` — redo

Undo navigates to the affected item — switching views and tracks if needed — and briefly highlights it.

External file changes insert a sync marker that blocks undo across the boundary. The undo stack starts empty on each launch, so there is nothing to undo from a previous session. When a sync marker is inserted, the redo stack is cleared permanently.

Undo of a track deletion restores the track file as it was, byte for byte — the undo entry carries the file's content, because deleting a track unlinks it and no copy goes to the archive or the recovery log. Since the stack does not survive a restart, deleting a track is only reversible within the session that did it; the emptiness rule is what keeps that from mattering.

Inline edit undo (`Ctrl+Z`/`Ctrl+Y` in Edit mode) operates within the current editing session separately from the main undo stack.

### File Watching

The TUI watches `frame/` for `.md` and `.toml` changes, note buckets under `frame/notes/` included. Self-writes are detected and ignored. External changes trigger a reload; if an edit is in progress, the reload is queued until the edit completes.

In the external notes layout a change to a bucket re-reads every track the session has nothing unsaved in, so another writer's note edits appear. A track with unsaved work keeps it, and its save merges note by note with the bucket on disk: a note changed only there is kept, one changed only here is written, and one changed in both keeps the disk version and sends the session's to the recovery log, with a status message saying so.

Reload is deferred during both Edit and Move modes, applied when the mode exits. After reload, if `auto_clean` is enabled (default: true), frame automatically assigns missing IDs/dates and archives excess done tasks. This can cause visible changes to the file that weren't made by the user. Each reload inserts an undo sync marker, which clears the redo stack.

**The status line names the tracks it wrote** — `Auto-cleaned: 5 fixes — wrote main, backend`. This is a write nobody asked for: the reload that triggered it may have been someone else's `git pull`, and the files it rewrote turn up in `git status` attached to whatever the session is actually doing. A fix count alone left the reader guessing which files those were.

**Auto-clean stands down for git.** Cleaning after a reload exists to normalise *human* edits — ticking a checkbox in an editor gets its `resolved:` date filled in silently. But the watcher only reports that a file changed, and git rewriting a track file looks exactly like a hand edit. Cleaning then fights the git operation: every done task a checkout restores without a `resolved:` is stamped with today, the next `git restore` removes it, and the watcher fires again. So the reload still happens — the TUI shows what is on disk — but the clean is skipped, and the status bar says why, when either:

- a multi-step git operation is unfinished (rebase, merge, cherry-pick, revert, bisect, am), so more rewrites are still coming; or
- a changed file is byte-identical to the git index, which is what `git restore`, `git checkout` and `git stash` leave behind and an editor save does not. This is what catches a bare `git restore`, which sets no marker file of its own.

The clean is skipped outright rather than computed and left unsaved, so what the TUI displays keeps matching what is on disk. Untracked files are never treated as git-written, and outside a git repository neither rule applies. Run `fr clean` when the git work is done to pick up whatever was deferred.

### Filtering

Track view filtering via the `f` prefix key:

- `fa` active, `fo` todo, `fb` blocked, `fp` parked, `fr` ready
- `ft` filter by tag (with autocomplete)
- `f Space` clear state filter, `ff` clear all

State and tag filters are independent — you can have both active simultaneously. Both must match (AND logic). `f Space` clears only the state filter (tag stays). `ff` clears both.

The filter applies globally across all tracks, not per-track. Switching tracks keeps the same filter active. Filters are session-only — not persisted to `.state.json`, cleared on restart.

"Ready" means: state is todo or active, AND all dependency tasks are done.

When a filter removes the task under the cursor, the cursor moves to the nearest matching task. Ancestor context rows appear when a nested task matches but its parent doesn't — the parent is shown dimmed to preserve tree context. Context rows are skipped during cursor navigation. When no tasks match, the track shows "no matching tasks".

The active filter indicator appears right-aligned in the tab separator (e.g., "filter: ready #bug"). Filters have no undo — they are view-only, not mutations.

Project search (`S`) ignores view filters — it always searches all tasks regardless of any active state or tag filter.

### Multi-Select

`v` toggles individual task selection, `V` range-selects, `Ctrl+A` selects all. With tasks selected, bulk operations apply to all selected: state changes, tag/dep edits, move, cross-track move.

First `v` press enters Select mode and toggles the current task. Subsequent `v` presses toggle without mode change. `V` sets an anchor at the current position; moving the cursor and pressing `V` again selects all tasks in the range. Context rows (from filtering) and section separators are excluded from selection.

Selection persists when opening Detail view (`Enter`) and returning (`Esc`). Selection is cleared when switching to a different view (Inbox, Recent, Tracks). Multi-select is only available in Track view. If the last selected task is deselected via `v`, the mode returns to Navigate automatically.

### Jump to Task (`J`)

Opens an ID search prompt with autocomplete showing all live task IDs and titles. Enter jumps to the matching task, switching tracks if needed. Enter resolves what is typed in this order:

1. **A full live ID** jumps to that task (case-insensitive), even when the highlighted suggestion is a different task whose title mentions it.
2. **The start of a live ID** completes to the highlighted suggestion. The exception is a typed ID that is itself an archived task (`BAC-b425` archived, `BAC-b4251` live), which opens the archived task.
3. **Anything else shaped like an ID** (`PREFIX-…`) is looked up in the archives and opens in the [archived task view](#archived-task-view). The hint reads `Enter look in archives` when this is what Enter will do. Archive files are read only in this case.
4. **Anything else** takes the highlighted suggestion, so the prompt still works as a title search.

### Repeat Action (`.`)

Repeats the last repeatable action (state change, tag toggle, etc.) on the current task.

### Grace Period Moves

When a task is marked done or parked in the TUI, it stays in Backlog for 5 seconds before moving to its target section (Done or Parked). During this period, undo cancels the move. Un-parking a task in the Parked section and reopening a task in the Recent view (`Space`) have a similar grace period in reverse (task moves back to Backlog).

The 5-second timer only counts down in Navigate mode. Entering Search, Edit, or Move mode pauses it. Switching views (e.g., Track to Inbox) or quitting immediately flushes all pending moves — tasks move to their target section without waiting.

The entire subtask tree moves as a unit. Subtasks cannot be moved between sections independently — only top-level tasks trigger section moves.

### Clipboard

In Edit mode: `Ctrl+C`/`Super+C` copies, `Ctrl+X`/`Super+X` cuts, `Ctrl+V`/`Super+V` pastes. Text selection via `Shift+arrows`.

## Keyboard Protocol

Frame uses the Kitty keyboard protocol by default for unambiguous key event reporting. This matters most for modified keys like `Ctrl+Shift+Z` (redo) and distinguishing `Tab` from `Ctrl+I`. If your terminal doesn't support it, frame falls back gracefully — most keybindings still work, but a few modified-key combos may not register. Set `kitty_keyboard = false` in `project.toml` if you see input issues.

## Configuration

UI-relevant settings in `project.toml`:

```toml
[ui]
kitty_keyboard = true      # enhanced keyboard protocol (disable if terminal has issues)
note_wrap = true           # soft word wrap for note editing (toggle with w / Alt+w)
board_done_days = 7        # days of done tasks to show on board (0 = hide done column)
ref_extensions = ["md"]    # file types for ref/spec autocomplete
ref_paths = ["doc"]        # directories for ref/spec autocomplete
editor_hints = true        # hint comments in the external editor (E) template

[ui.tag_colors]
bug = "#FF4444"
design = "#44DDFF"

[ui.colors]
# state/UI color overrides
```

The TUI persists cursor positions, scroll offsets, expanded task state, and note wrap preference in `frame/.state.json` (auto-saved, not meant for manual editing).
