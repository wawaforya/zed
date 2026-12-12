# Git Graph Next

## Goals

Git Graph Next is an isolated Git graph implementation with this layout:

```text
┌────────────────────────────────────────────────────┐
│ Search / Repository / Branch Filter                │
├────────────────────────────────────────────────────┤
│                                                    │
│                    Git Graph                       │
│                                                    │
├─────────────── draggable horizontal divider ────────┤
│                    │                               │
│ Commit information │                               │
│ Author, time       │             Diff              │
│ SHA and message     │                               │
│ Changed files       │                               │
│                    │                               │
└──────── draggable vertical divider ────────────────┘
```

The Title Bar graph button and File History actions open Git Graph Next. The Git Panel Open Git Graph button and other existing Git Graph entry points continue to open the official Git Graph.

## Entry points

The actions are kept separate:

```text
Title Bar graph button
  → zed_actions::git_graph_next::Open
  → GitGraphNext

File History actions
  → LogSource::Path
  → GitGraphNext

Git Panel Open Git Graph button
  → crate::git_graph::Open
  → GitGraph
```

File History from the Editor, Git Panel, Project Panel, and workspace paths opens Git Graph Next. Show in Git Graph, the Git Panel Open Git Graph button, and OpenAtCommit continue to use the official Git Graph.

## Title Bar button

The Title Bar Git controls contain the worktree picker, branch picker, and Git Graph Next button. The button uses the existing Title Bar button style and displays the Git Graph icon followed by the current HEAD's eight-character SHA and commit subject. Long subjects are truncated within a maximum width of 28 rems. The tooltip includes the full SHA and commit message. Repositories without a loaded HEAD display `No commits`.

The button is available whenever the current project has an active Git repository and Git integration is enabled. Its visibility does not depend on the project-name, worktree-name, or branch-name settings. The controls are arranged as follows:

```text
worktree / branch / [Graph icon] short SHA + commit subject
```

Separators are only rendered between controls that are present. If both the worktree and branch controls are hidden, the Graph button is displayed without a separator. Non-Git projects and projects with Git integration disabled do not display it.

The button uses the element ID `git_graph_next_trigger`, shows the `Open Git Graph Next` action tooltip, and dispatches `zed_actions::git_graph_next::Open`.

## Code structure

### `git_graph_next.rs`

Owns:

- `GitGraphNext` workspace item
- graph loading and lane calculation
- commit table, search, selection, and context menus
- commit metadata and changed-file list
- graph/detail and detail/diff split states
- `open_or_reuse_graph_next`
- Git Graph Next action registration

### `git_graph_next_diff.rs`

Owns the embedded read-only commit diff:

- `MultiBuffer` and `SplittableEditor`
- commit-file buffers and `BufferDiff` instances
- selected-file switching
- Show Changes Only and Show All Lines
- vertical scrollbar and diff markers
- previous/next hunk, soft wrap, and split/unified controls
- loading, error, empty, deleted-file, and binary-file states

Opening a commit or file in a separate tab continues to call the existing `CommitView::open` API. `CommitView` itself is not embedded or modified.

### `git_graph_next_search.rs`

Owns the inline `DiffSearch` input, options, match count, navigation, and pending searches. It uses the embedded `SplittableEditor` through `SearchableItem`, not the pane's `BufferSearchBar`. Each request targets the current editor side, split mode, and content revision. Changing the query cancels the previous request; switching sides or replacing excerpts also clears stale highlights and runs the current query again.

## Layout behavior

Opening from the Title Bar initially selects `Current`, which follows HEAD across branch checkouts and also works when detached. `Current · <branch>` and `All Branches` are pinned above concrete branches in the filter picker. Selecting a concrete branch fixes the history to that branch without checking it out. The Graph column starts hidden. Selecting `All Branches` in the picker shows all branches and restores the Graph column; there is no separate clear button. File History retains its path filter and has no Graph column. Empty repositories open without a branch filter.

The `All Authors` button opens a text filter for the code author's name or email (not the committer). Enter applies a case-insensitive literal substring match; punctuation is not interpreted as a regular expression. Choose `All Authors` in the popup to remove the author condition, or Escape to leave the current filter unchanged. Author and branch filters are independent and intersect: switching branches retains the author condition, and removing it retains the branch. Filtering covers the complete source history, including File History, and commit message/SHA searches use that same filtered source. Changing the author clears commit selection and the old diff. The author condition is local to the current graph tab and is not persisted to disk. Remote filtering requires a host that understands the author-filter log source; older hosts reject it rather than returning unfiltered history. File History keyword search retains Git's existing `--follow`/`--grep` limitation: commits before a rename can be omitted when the rename commit does not match the keyword, even without an author filter.

The `Stashes` button shows the stash count for the graph's repository and opens its stash picker. Enter views the selected stash in the official Commit View; Apply, Pop, and Drop remain explicit actions. Other stash picker entry points retain their existing default behavior.

Commit details display the author as `Name (email)`, with the email clickable to copy and its full value available in a tooltip. The local commit date and time (including seconds) appear below the author. Branch/tag chips are shown only in the commit list, not repeated in the details, and the details omit hosting-provider links such as `View on GitHub`. Message is collapsed by default and preserves its disclosure state when selecting another commit. Its header displays `Message (short SHA)`; clicking the SHA copies the full commit hash, which is also available in a tooltip, even while the message is collapsed.

Default split ratios:

- graph height: 25%
- detail height: 75%
- commit information width: 20%
- diff width: 80%

The graph ratio is clamped to 20%–80%. The information ratio is clamped to 15%–60%. Double-clicking either divider restores its default. The displayed graph/detail height ratio is remembered as it changes during dragging, without depending on a drop event reaching the parent container. It is shared across Git Graph Next tabs and windows for the current Zed session; newly opened tabs reuse it without changing already-open tabs. Double-clicking the horizontal divider also resets the remembered ratio. No ratio is written to disk, so restarting Zed restores the default. With no selected commit, the graph occupies all available space.

## Selection and loading

Previewing a commit with an ordinary click or normal keyboard navigation:

1. Selects and scrolls to the commit row.
2. Loads commit metadata and the commit diff.
3. Uses the same loaded diff for file statistics, the changed-file list, and the embedded diff.
4. Selects the first changed file in ordinary history. In File History, selects the history target on every commit switch and scrolls its row into view, including in the expanded directory tree.
5. Verifies the selected repository, log source, commit, and file before applying asynchronous results.

When the original File History path is absent from a commit's diff, the repository resolves its historical path with `git log --follow --name-status -z`. Resolved paths are cached in the view until history is invalidated. This also works through the remote commit-diff request. If the target cannot be found, the diff pane prompts the user to select a file instead of silently selecting an unrelated change.

Single-clicking a changed file displays it in the embedded diff. Double-clicking it opens the filtered official Commit View. Double-clicking a commit opens the complete official Commit View.

Clicking a directory toggles its expanded state, including sticky directory headers at the top of the changed-file tree. Collapsing a directory preserves the selected file and displayed diff. Scrolling over sticky headers continues to scroll the tree.

Tree View adds `Expand All` and `Collapse All` next to the view toggle. `Collapse All` closes every directory, including hidden descendants, and leaves top-level directories and root files visible. `Expand All` opens every directory and scrolls the selected file into view. Neither action changes the displayed diff. Each button is disabled when it would have no effect. Switching to Flat View hides both buttons without resetting the tree; selecting another commit starts with all directories expanded.

Ordinary clicking selects only that commit and previews it below. Ctrl-click (Cmd-click on macOS) toggles an individual commit. Shift-click selects the inclusive range in the current displayed list order, not Git ancestry. The range anchor is the most recent ordinary or Ctrl/Cmd click; repeated Shift-clicks keep that anchor so the range can grow or shrink. Without an existing anchor, Shift-click selects just the clicked commit and establishes an anchor. Right-clicking a selected row preserves the selection; right-clicking an unselected row selects only that commit. Right-click and modifier-click selection never open, close, replace, or reload the details, or scroll the clicked row into position, even when selecting the first commit or deselecting the last one. Branch and tag chips use the same context menu and selection rules as their commit row. Selection highlighting depends only on the selected SHAs, not on which commit is previewed. Selection is cleared when the graph is invalidated or its repository/filter changes.

For one selected commit, `Compare with Branch...` appears after a separator below `Copy Message`. The searchable, select-only picker offers local and remote-tracking branches. The selected commit is always the base and the chosen branch tip is the target, equivalent to `git diff <selected-commit> <branch-tip>`. The comparison uses the tip SHA from the branch list without fetching, checking out a branch, or changing the history filters. The base remains selected even if the target is not in the loaded rows. The detail panel identifies the target branch and shows its commit metadata. Canceling the picker preserves the current preview.

Exactly two selected commits enable bidirectional comparison, regardless of whether they were selected with Ctrl/Cmd or Shift. The first selected commit (the anchor for a Shift range) is Base and the other is Target. Both endpoints are highlighted and labeled Base/Target. The context menu offers `Compare Base <-> Target` and `Compare Target <-> Base` above a separator and the two batch copy commands. Comparing shows the net changes between snapshots, equivalent to `git diff BASE TARGET`; it excludes changes introduced by Base itself and does not use the merge base. Three or more selected commits offer batch operations instead of an ambiguous multi-commit diff.

Git Graph Next builds its own commit menus. For a single commit, `View Diff` opens the commit in a separate tab, `Copy SHA` copies the seven-character SHA, and `Copy Message` copies the complete subject and body without adding a commit header. For multiple commits, `Copy SHAs` and `Copy SHAs and Titles` produce one line per commit, in displayed order from top to bottom. Both use short SHAs, as does the Copy Commit SHA action. Unloaded metadata is fetched asynchronously; the clipboard is updated only when every requested commit is available, with failures reported rather than silently omitting commits. A newer copy request or opening another commit context menu cancels an unfinished copy.

The toolbar shows the multi-selection count. Selecting commits does not automatically compare them: details identify the commit or explicit comparison currently displayed, independently of whether zero, one, or multiple commits are selected. A differing selection is explained in the details header. Ordinary clicking returns to single-commit preview mode. Enter and Open Commit View from the list open its focused commit in a separate tab, without first changing the preview; the detail-panel buttons still open the previewed commit. During comparison, the detail-panel single-commit opening buttons are disabled and file double-clicks stay in the embedded diff. Remote comparison requires a host that supports the base-commit request field; older hosts report an error rather than displaying the target's single-commit diff.

## Focus and file actions

Opening the tab initially focuses the graph, not Search commits. Reactivating it restores the last focused graph/list or diff region, including the last focused side of a Split diff. Focus is remembered when entering a region, before TabSwitcher takes focus. Hidden or unavailable diff content falls back to the graph. Menus are not remembered as focus targets, and leaving Search commits restores the graph rather than the text field. The commit search field is focused explicitly; Escape returns to the graph without clearing the selected commit.

The embedded diff keeps a stable `SplittableEditor` for the lifetime of the graph. Switching files or commits replaces its contents. Pending content loads are cancelled and generation-checked before applying results. The graph does not bind its diff to the pane search bar.

File statistics appear in the changed-file list, not in the diff header. The Open File button next to Toggle Soft Wrap opens the working-tree file at the displayed path, not a historical snapshot. It is disabled when that path does not resolve to a file in the project.

## Search in File

With focus in a text diff, press Ctrl+F (Cmd+F on macOS) or click the magnifying glass. A single-line field appears between the path and the actions in the diff header. It has its own case, whole-word, and regex options, initialized from the editor search settings. The counter shows the current match and total, or an invalid expression indicator with an error tooltip. There is no replacement mode.

Enter and Shift+Enter navigate matches, Tab returns to the diff without dismissing the field, and Escape in the field closes it and clears highlights. In Vim and Helix normal mode, `/` and `?` start forward and backward searches. Enter confirms and returns to the diff; `n` and `N` repeat in the same or opposite direction while the search is open.

Unified searches include deleted text. Split searches follow the focused side. Show Changes Only limits matches to the displayed excerpts, including context; Show All Lines extends the search to the whole file. Neither the commit filter nor the pane search query is changed.

## Show All Lines

Show Changes Only sets the current file's excerpts to its diff hunk ranges with the configured context line count.

Show All Lines replaces those excerpts with the complete file range and zero additional context lines. Returning to Show Changes Only removes the full-file excerpts before rebuilding hunk excerpts, because incremental excerpt updates preserve overlapping context. Switching modes keeps the existing editor, buffers, and diff data and does not reload the Git commit diff.

The vertical scrollbar remains available in both modes. Git diff scrollbar markers are enabled in Show All Lines, where they represent positions in the complete file, and disabled in Show Changes Only, where excerpts compress file coordinates. The diff gutter remains visible in both modes.

Git Graph Next does not display a minimap.

## Isolation

The behavior of the official Git Graph, Git Panel, Commit View, Editor, and SplittableEditor remains unchanged. Author filtering is opt-in through a wrapped log source; shared repository caches and remote requests distinguish it from unfiltered history. Git Graph Next has a distinct item type and is reused only when its repository and log source match. Official and Next graph tabs can coexist.

The first version does not restore Git Graph Next tabs or split ratios after restarting the workspace. Persistence can be added later with a distinct serialized item kind and storage.

## Existing-file changes

- `crates/zed_actions/src/lib.rs`: add `git_graph_next::Open`
- `crates/git_ui/src/git_ui.rs`: declare and initialize the new modules and route the shared File History opener to Next
- `crates/git_ui/src/git_graph.rs`: route contextual File History actions to Next while preserving official Graph actions
- `crates/title_bar/src/title_bar.rs`: render the Git Graph Next button whenever Git controls are available and dispatch the Next action

The default keymaps scope the input bindings to `GitGraphNextDiffSearch`. Vim and Helix search bindings are scoped to editors in `GitGraphNextDiff`.

## Acceptance criteria

1. The Title Bar graph button opens only `GitGraphNext`.
2. File History actions open `GitGraphNext` with `LogSource::Path`.
3. The Git Panel Open Git Graph button opens only the official `GitGraph`.
4. Both graph types can be open simultaneously.
5. Reopening Next for the same repository and log source reuses its tab.
6. The graph is above the detail area; commit information is left of the diff.
7. Changed-file selection updates the embedded diff.
8. Show All Lines and Show Changes Only switch correctly without reloading the commit diff.
9. Show All Lines displays Git diff markers in the vertical scrollbar.
10. Stale asynchronous results cannot replace the currently selected commit or file.
11. Existing official Git Graph, Commit View, and Editor behavior remains unchanged.
12. Search in File follows the active diff side and excerpts without opening or changing the pane search bar.
