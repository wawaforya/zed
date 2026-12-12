pub use crate::commit_context_menu::{CopyCommitSha, CopyCommitTag, OpenCommitView};
use crate::{
    commit_tooltip::CommitAvatar, commit_view::CommitView, git_graph_next_search::DiffSearch,
    git_status_icon,
};
use collections::{BTreeMap, HashMap, IndexSet};
use editor::Editor;
use file_icons::FileIcons;
use git::{
    GitHostingProviderRegistry, GitRemote, Oid, parse_git_remote_url,
    repository::{InitialGraphCommitData, LogOrder, LogSource, RepoPath, SearchCommitArgs},
    status::{FileStatus, StatusCode, TrackedStatus},
};
use gpui::{
    Action, Anchor, AnyElement, App, Bounds, ClickEvent, ClipboardItem, DefiniteLength,
    DismissEvent, DragMoveEvent, ElementId, Empty, Entity, EventEmitter, FocusHandle, Focusable,
    Hsla, MouseButton, MouseDownEvent, PathBuilder, Pixels, Point, ScrollHandle, ScrollStrategy,
    SharedString, Subscription, Task, TextStyleRefinement, UniformListScrollHandle, WeakEntity,
    Window, actions, anchored, deferred, point, prelude::*, px, uniform_list,
};
use language::line_diff;
use markdown::{Markdown, MarkdownElement};
use menu::{Cancel, SelectFirst, SelectLast, SelectNext, SelectPrevious};
use picker::{Picker, PickerDelegate};
use project::{
    ProjectPath,
    git_store::{
        CommitDataState, CommitDiff, CommitFile, GitGraphEvent, GitStore, GitStoreEvent,
        GraphDataResponse, Repository, RepositoryEvent, RepositoryId,
    },
};
use settings::Settings as _;
use smallvec::{SmallVec, smallvec};
use std::{
    cell::Cell,
    ops::Range,
    rc::Rc,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};
use zed_actions::{
    buffer_search,
    search::{SelectNextMatch, SelectPreviousMatch, ToggleCaseSensitive},
};

use theme::AccentColors;
use time::{OffsetDateTime, UtcOffset, format_description::BorrowedFormatItem};
use ui::{
    Chip, ColumnWidthConfig, CommonAnimationExt as _, ContextMenu, DiffStat, Divider,
    HeaderResizeInfo, HighlightedLabel, IndentGuideColors, ListItem, ListItemSpacing,
    RedistributableColumnsState, ScrollableHandle, Table, TableInteractionState,
    TableRenderContext, TableResizeBehavior, Tooltip, WithScrollbar, bind_redistributable_columns,
    prelude::*, redistribute_hidden_fractions, redistribute_hidden_widths,
    render_redistributable_columns_resize_handles, render_table_header, table_row::TableRow,
};
use util::{ResultExt, debug_panic};
use workspace::{
    ModalView, Workspace,
    item::{Item, ItemEvent, TabTooltipContent},
};

const COMMIT_CIRCLE_RADIUS: Pixels = px(3.5);
const COMMIT_CIRCLE_STROKE_WIDTH: Pixels = px(1.5);
const LANE_WIDTH: Pixels = px(16.0);
const LEFT_PADDING: Pixels = px(12.0);
const LINE_WIDTH: Pixels = px(1.5);
const RESIZE_HANDLE_WIDTH: f32 = 8.0;
const COPIED_STATE_DURATION: Duration = Duration::from_secs(2);
const COMMIT_TAG_LIST_WIDTH_IN_REMS: Rems = rems(10.);
const TREE_INDENT: f32 = 20.0;
const TABLE_COLUMN_COUNT: usize = 4;
const ROW_VERTICAL_PADDING: Pixels = px(4.0);

struct CopiedState {
    copied_at: Option<Instant>,
}

impl CopiedState {
    fn new(_window: &mut Window, _cx: &mut Context<Self>) -> Self {
        Self { copied_at: None }
    }

    fn is_copied(&self) -> bool {
        self.copied_at
            .map(|t| t.elapsed() < COPIED_STATE_DURATION)
            .unwrap_or(false)
    }

    fn mark_copied(&mut self) {
        self.copied_at = Some(Instant::now());
    }
}

#[derive(Default)]
struct CommitSelection {
    commits: IndexSet<Oid>,
    anchor: Option<Oid>,
    focused: Option<Oid>,
}

impl CommitSelection {
    fn select(&mut self, sha: Oid) {
        self.commits.clear();
        self.commits.insert(sha);
        self.anchor = Some(sha);
        self.focused = Some(sha);
    }

    fn toggle(&mut self, sha: Oid) {
        if !self.commits.shift_remove(&sha) {
            self.commits.insert(sha);
        }
        self.anchor = Some(sha);
        self.focused = Some(sha);
    }

    fn select_range(&mut self, sha: Oid, commits: &[Oid]) {
        let Some(target_index) = commits.iter().position(|commit| *commit == sha) else {
            return;
        };
        let anchor_index = self
            .anchor
            .and_then(|anchor| commits.iter().position(|commit| *commit == anchor))
            .unwrap_or(target_index);
        let Some(&anchor) = commits.get(anchor_index) else {
            return;
        };
        self.commits.clear();
        self.commits.insert(anchor);
        self.commits.extend(
            commits
                .iter()
                .copied()
                .skip(anchor_index.min(target_index))
                .take(anchor_index.abs_diff(target_index) + 1),
        );
        self.anchor = Some(anchor);
        self.focused = Some(sha);
    }

    fn comparison(&self) -> Option<(Oid, Oid)> {
        if self.commits.len() != 2 {
            return None;
        }
        let mut commits = self.commits.iter().copied();
        Some((commits.next()?, commits.next()?))
    }
}

enum CommitPreview {
    Single,
    CompareFrom(Oid),
    CompareToBranch { name: SharedString, target: Oid },
}

#[derive(Clone, Copy)]
enum CommitCopyFormat {
    Sha,
    ShaAndSubject,
    Message,
}

struct DraggedGraphDetailSplitHandle;
struct DraggedDetailContentSplitHandle;

struct CommitTagPicker {
    picker: Entity<Picker<CommitTagPickerDelegate>>,
}

impl CommitTagPicker {
    fn new(tag_names: Vec<SharedString>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let delegate = CommitTagPickerDelegate {
            picker: cx.entity().downgrade(),
            tag_names,
            selected_index: 0,
        };
        let picker = cx.new(|cx| {
            Picker::nonsearchable_uniform_list(delegate, window, cx)
                .initial_width(COMMIT_TAG_LIST_WIDTH_IN_REMS)
        });
        Self { picker }
    }
}

impl EventEmitter<DismissEvent> for CommitTagPicker {}
impl ModalView for CommitTagPicker {}

impl Focusable for CommitTagPicker {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl Render for CommitTagPicker {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        v_flex().child(self.picker.clone())
    }
}

struct CommitTagPickerDelegate {
    picker: WeakEntity<CommitTagPicker>,
    tag_names: Vec<SharedString>,
    selected_index: usize,
}

impl PickerDelegate for CommitTagPickerDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "commit-tag"
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        "Copy Tag".into()
    }

    fn match_count(&self) -> usize {
        self.tag_names.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(
        &mut self,
        ix: usize,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) {
        self.selected_index = ix;
    }

    fn update_matches(
        &mut self,
        _query: String,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        Task::ready(())
    }

    fn confirm(&mut self, _secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        if let Some(tag_name) = self.tag_names.get(self.selected_index) {
            cx.write_to_clipboard(ClipboardItem::new_string(tag_name.to_string()));
        }
        self.dismissed(window, cx);
    }

    fn dismissed(&mut self, _window: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.picker
            .update(cx, |_this, cx| cx.emit(DismissEvent))
            .ok();
    }

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        Some(
            ListItem::new(ix)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .child(Label::new(self.tag_names.get(ix)?.clone())),
        )
    }
}

struct AuthorFilterDelegate {
    graph: WeakEntity<GitGraphNext>,
    query: SharedString,
    selected_index: usize,
}

impl PickerDelegate for AuthorFilterDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "git-graph-next-author-filter"
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        "Filter by author name or email…".into()
    }

    fn match_count(&self) -> usize {
        1 + usize::from(!self.query.is_empty())
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(
        &mut self,
        index: usize,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) {
        self.selected_index = index;
    }

    fn update_matches(
        &mut self,
        query: String,
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        self.query = query.trim().to_string().into();
        self.selected_index = 0;
        cx.notify();
        Task::ready(())
    }

    fn confirm(&mut self, _secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let query =
            (!self.query.is_empty() && self.selected_index == 0).then(|| self.query.clone());
        self.graph
            .update(cx, |graph, cx| graph.set_author_filter(query, cx))
            .log_err();
        self.dismissed(window, cx);
    }

    fn dismissed(&mut self, _window: &mut Window, cx: &mut Context<Picker<Self>>) {
        cx.emit(DismissEvent);
    }

    fn render_match(
        &self,
        index: usize,
        selected: bool,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> Option<ListItem> {
        if index >= self.match_count() {
            return None;
        }
        let label = if !self.query.is_empty() && index == 0 {
            format!("Author contains: {}", self.query)
        } else {
            "All Authors".to_string()
        };
        Some(
            ListItem::new(index)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .child(
                    div()
                        .debug_selector(move || format!("git-graph-author-option-{index}"))
                        .child(Label::new(label).truncate()),
                ),
        )
    }
}

#[derive(Clone)]
struct ChangedFileEntry {
    status: FileStatus,
    file_name: SharedString,
    dir_path: SharedString,
    repo_path: RepoPath,
    diff_stats: Option<(usize, usize)>,
}

impl ChangedFileEntry {
    fn from_commit_file(file: &CommitFile, _cx: &App) -> Self {
        let file_name: SharedString = file
            .path
            .file_name()
            .map(|n| n.to_string())
            .unwrap_or_default()
            .into();
        let dir_path: SharedString = file
            .path
            .parent()
            .map(|p| p.as_unix_str().to_string())
            .unwrap_or_default()
            .into();

        let status_code = match (&file.old_text, &file.new_text) {
            (None, Some(_)) => StatusCode::Added,
            (Some(_), None) => StatusCode::Deleted,
            _ => StatusCode::Modified,
        };

        let status = FileStatus::Tracked(TrackedStatus {
            index_status: status_code,
            worktree_status: StatusCode::Unmodified,
        });

        Self {
            status,
            file_name,
            dir_path,
            repo_path: file.path.clone(),
            diff_stats: (!file.is_binary).then(|| compute_file_diff_stats(file)),
        }
    }

    fn open_in_commit_view(
        &self,
        commit_sha: &SharedString,
        repository: &WeakEntity<Repository>,
        workspace: &WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut App,
    ) {
        CommitView::open(
            commit_sha.to_string(),
            repository.clone(),
            workspace.clone(),
            crate::commit_view::CommitViewOptions {
                file_filter: Some(self.repo_path.clone()),
                ..Default::default()
            },
            window,
            cx,
        );
    }

    fn render(
        &self,
        ix: usize,
        depth: usize,
        directory_label: Option<SharedString>,
        commit_sha: SharedString,
        repository: WeakEntity<Repository>,
        workspace: WeakEntity<Workspace>,
        git_graph: WeakEntity<GitGraphNext>,
        selected: bool,
        _cx: &App,
    ) -> AnyElement {
        ListItem::new(("changed-file", ix))
            .spacing(ListItemSpacing::Sparse)
            .toggle_state(selected)
            .indent_level(depth)
            .indent_step_size(px(TREE_INDENT))
            .start_slot(git_status_icon(self.status))
            .end_slot(match self.diff_stats {
                Some((added, removed)) => {
                    DiffStat::new(("changed-file-diff-stat", ix), added, removed)
                        .label_size(LabelSize::Small)
                        .into_any_element()
                }
                None => Label::new("Binary")
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                    .into_any_element(),
            })
            .child(
                Label::new(self.file_name.clone())
                    .size(LabelSize::Small)
                    .truncate(),
            )
            .when_some(directory_label, |this, directory_label| {
                this.child(
                    Label::new(directory_label)
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .truncate_start(),
                )
            })
            .on_secondary_mouse_down({
                let git_graph = git_graph.clone();
                let path = self.repo_path.clone();
                move |event, window, cx| {
                    cx.stop_propagation();
                    git_graph
                        .update(cx, |graph, cx| {
                            graph.deploy_changed_path_context_menu(
                                path.clone(),
                                false,
                                event.position,
                                window,
                                cx,
                            );
                        })
                        .log_err();
                }
            })
            .on_click({
                let entry = self.clone();
                move |event: &ClickEvent, window, cx| {
                    if event.click_count() >= 2
                        && git_graph
                            .read_with(cx, |graph, _| graph.active_comparison.is_none())
                            .log_err()
                            .unwrap_or(false)
                    {
                        entry.open_in_commit_view(&commit_sha, &repository, &workspace, window, cx);
                    } else {
                        git_graph
                            .update(cx, |git_graph, cx| {
                                git_graph.select_changed_file(entry.repo_path.clone(), window, cx);
                            })
                            .ok();
                    }
                }
            })
            .into_any_element()
    }
}

enum ChangedFileTreeEntry {
    Directory(ChangedFileDirectoryEntry),
    File(ChangedFileTreeStatusEntry),
}

struct ChangedFileTreeStatusEntry {
    entry: ChangedFileEntry,
    depth: usize,
}

impl ChangedFileTreeEntry {
    fn depth(&self) -> usize {
        match self {
            Self::Directory(entry) => entry.depth,
            Self::File(entry) => entry.depth,
        }
    }
}

#[derive(Clone)]
struct ChangedFileStickyCandidate {
    index: usize,
    depth: usize,
}

impl ui::StickyCandidate for ChangedFileStickyCandidate {
    fn depth(&self) -> usize {
        self.depth
    }
}

fn changed_file_parent_indices(entries: &[ChangedFileTreeEntry]) -> Vec<Option<usize>> {
    let mut ancestors = Vec::new();
    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            ancestors.truncate(entry.depth());
            let parent = ancestors.last().copied();
            if matches!(entry, ChangedFileTreeEntry::Directory(_)) {
                ancestors.push(index);
            }
            parent
        })
        .collect()
}

fn changed_file_ancestor_indices(parents: &[Option<usize>], index: usize) -> Vec<usize> {
    let mut ancestors = Vec::new();
    let mut parent = parents.get(index).copied().flatten();
    while let Some(index) = parent {
        ancestors.push(index);
        parent = parents.get(index).copied().flatten();
    }
    ancestors.reverse();
    ancestors
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ChangedFilesViewMode {
    Flat,
    #[default]
    Tree,
}

impl ChangedFilesViewMode {
    fn toggled(self) -> Self {
        match self {
            Self::Flat => Self::Tree,
            Self::Tree => Self::Flat,
        }
    }

    fn is_tree(self) -> bool {
        matches!(self, Self::Tree)
    }
}

struct ChangedFileDirectoryEntry {
    path: RepoPath,
    name: SharedString,
    depth: usize,
    expanded: bool,
}

impl ChangedFileDirectoryEntry {
    fn render(&self, ix: usize, git_graph: WeakEntity<GitGraphNext>, cx: &App) -> AnyElement {
        self.render_with_sticky_index(ix, None, git_graph, cx)
    }

    fn render_with_sticky_index(
        &self,
        ix: usize,
        sticky_index: Option<usize>,
        git_graph: WeakEntity<GitGraphNext>,
        cx: &App,
    ) -> AnyElement {
        let path = self.path.clone();
        let expanded = self.expanded;
        let folder_icon = FileIcons::get_folder_icon(expanded, path.as_std_path(), cx)
            .map(|icon| {
                Icon::from_path(icon)
                    .size(IconSize::Small)
                    .color(Color::Muted)
            })
            .unwrap_or_else(|| {
                let icon = if expanded {
                    IconName::FolderOpen
                } else {
                    IconName::Folder
                };
                Icon::new(icon).size(IconSize::Small).color(Color::Muted)
            });

        let row = ListItem::new((
            if sticky_index.is_some() {
                "changed-file-sticky-dir"
            } else {
                "changed-file-dir"
            },
            ix,
        ))
        .spacing(ListItemSpacing::Sparse)
        .indent_level(self.depth)
        .indent_step_size(px(TREE_INDENT))
        .start_slot(folder_icon)
        .child(
            Label::new(self.name.clone())
                .size(LabelSize::Small)
                .color(Color::Muted)
                .truncate(),
        )
        .on_click(move |_, _, cx| {
            git_graph
                .update(cx, |git_graph, cx| {
                    git_graph
                        .changed_files_expanded_dirs
                        .insert(path.clone(), !expanded);
                    cx.notify();
                })
                .log_err();
        });
        if sticky_index.is_some() {
            div()
                .size_full()
                .bg(cx.theme().colors().editor_background)
                .block_mouse_except_scroll()
                .child(row)
                .into_any_element()
        } else {
            row.into_any_element()
        }
    }
}

fn changed_paths_in_directory(files: &[ChangedFileEntry], directory: &RepoPath) -> Vec<RepoPath> {
    let mut paths = files
        .iter()
        .filter(|file| file.repo_path.starts_with(directory))
        .map(|file| file.repo_path.clone())
        .collect::<Vec<_>>();
    paths.sort();
    paths
}

fn set_changed_directory_expanded(
    files: &[ChangedFileEntry],
    expanded_dirs: &mut HashMap<RepoPath, bool>,
    directory: &RepoPath,
    expanded: bool,
    recursive: bool,
) {
    expanded_dirs.insert(directory.clone(), expanded);
    if recursive {
        for path in changed_paths_in_directory(files, directory) {
            let mut parent = path.parent();
            while let Some(path) = parent {
                if !path.starts_with(directory) {
                    break;
                }
                expanded_dirs.insert(RepoPath::from_rel_path(path), expanded);
                parent = path.parent();
            }
        }
    }
}

#[derive(Default)]
struct ChangedFileTreeNode {
    name: SharedString,
    path: Option<RepoPath>,
    children: BTreeMap<SharedString, ChangedFileTreeNode>,
    files: Vec<ChangedFileEntry>,
}

#[derive(Default)]
struct ChangedFileTree {
    entries: Vec<ChangedFileTreeEntry>,
    can_expand: bool,
    can_collapse: bool,
}

fn build_changed_file_tree(
    mut files: Vec<ChangedFileEntry>,
    expanded_dirs: &HashMap<RepoPath, bool>,
) -> ChangedFileTree {
    files.sort_by(|a, b| a.repo_path.cmp(&b.repo_path));

    let mut root = ChangedFileTreeNode::default();
    for file in files {
        let components: Vec<&str> = file.repo_path.components().collect();
        if components.is_empty() {
            root.files.push(file);
            continue;
        }

        let mut current = &mut root;
        let mut current_path = String::new();

        for (ix, component) in components.iter().enumerate() {
            if ix == components.len() - 1 {
                current.files.push(file.clone());
            } else {
                if !current_path.is_empty() {
                    current_path.push('/');
                }
                current_path.push_str(component);

                let Ok(dir_path) = RepoPath::new(&current_path) else {
                    continue;
                };
                let component = SharedString::from(component.to_string());

                current = current
                    .children
                    .entry(component.clone())
                    .or_insert_with(|| ChangedFileTreeNode {
                        name: component,
                        path: Some(dir_path),
                        ..Default::default()
                    });
            }
        }
    }

    let mut tree = ChangedFileTree::default();
    flatten_changed_file_tree(&root, 0, true, expanded_dirs, &mut tree);
    tree
}

fn flatten_changed_file_tree(
    node: &ChangedFileTreeNode,
    depth: usize,
    visible: bool,
    expanded_dirs: &HashMap<RepoPath, bool>,
    tree: &mut ChangedFileTree,
) {
    for child in node.children.values() {
        let (terminal, name) = compact_changed_file_directory_chain(child);
        let Some(path) = terminal.path.clone().or_else(|| child.path.clone()) else {
            continue;
        };
        let expanded = *expanded_dirs.get(&path).unwrap_or(&true);
        // Hidden descendants still affect what a recursive expand or collapse would change.
        tree.can_expand |= !expanded;
        tree.can_collapse |= expanded;
        if visible {
            let directory = ChangedFileDirectoryEntry {
                path,
                name,
                depth,
                expanded,
            };
            tree.entries
                .push(ChangedFileTreeEntry::Directory(directory));
        }
        flatten_changed_file_tree(
            terminal,
            depth + 1,
            visible && expanded,
            expanded_dirs,
            tree,
        );
    }

    if visible {
        tree.entries.extend(
            node.files.iter().cloned().map(|entry| {
                ChangedFileTreeEntry::File(ChangedFileTreeStatusEntry { entry, depth })
            }),
        );
    }
}

fn compact_changed_file_directory_chain(
    mut node: &ChangedFileTreeNode,
) -> (&ChangedFileTreeNode, SharedString) {
    let mut parts = vec![node.name.clone()];
    while node.files.is_empty() && node.children.len() == 1 {
        let Some(child) = node.children.values().next() else {
            continue;
        };
        if child.path.is_none() {
            break;
        }
        parts.push(child.name.clone());
        node = child;
    }
    (node, SharedString::from(parts.join("/")))
}

enum QueryState {
    Pending(SharedString),
    Confirmed((SharedString, Task<()>)),
    Empty,
}

impl QueryState {
    fn next_state(&mut self) {
        match self {
            Self::Confirmed((query, _)) => *self = Self::Pending(std::mem::take(query)),
            _ => {}
        };
    }
}

struct SearchState {
    case_sensitive: bool,
    editor: Entity<Editor>,
    state: QueryState,
    matches: IndexSet<Oid>,
    selected_index: Option<usize>,
}

struct GraphDetailSessionRatio(f32);

impl gpui::Global for GraphDetailSessionRatio {}

struct GraphDetailSplitState {
    top_ratio: f32,
    visible_top_ratio: f32,
}

impl GraphDetailSplitState {
    fn new() -> Self {
        Self {
            top_ratio: 0.25,
            visible_top_ratio: 0.25,
        }
    }

    fn from_session(cx: &App) -> Self {
        let mut state = Self::new();
        if let Some(ratio) = cx.try_global::<GraphDetailSessionRatio>() {
            state.restore_ratio(ratio.0 as f64);
        }
        state
    }

    fn restore_ratio(&mut self, ratio: f64) {
        let ratio = ratio as f32;
        if ratio.is_finite() {
            self.top_ratio = ratio.clamp(0.2, 0.8);
            self.visible_top_ratio = self.top_ratio;
        }
    }

    fn visible_top_ratio(&self) -> f32 {
        self.visible_top_ratio
    }

    fn bottom_ratio(&self) -> f32 {
        1.0 - self.visible_top_ratio
    }

    fn on_drag_move(
        &mut self,
        drag_event: &DragMoveEvent<DraggedGraphDetailSplitHandle>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let bounds = drag_event.bounds;
        let bounds_height = bounds.bottom() - bounds.top();
        if bounds_height <= px(0.) {
            return;
        }

        let new_ratio = (drag_event.event.position.y - bounds.top()) / bounds_height;
        self.visible_top_ratio = new_ratio.clamp(0.2, 0.8);
        // The resize handle can occlude its parent's drop hitbox, so persist while dragging.
        self.commit_ratio(cx);
    }

    fn commit_ratio(&mut self, cx: &mut App) {
        self.top_ratio = self.visible_top_ratio;
        cx.set_global(GraphDetailSessionRatio(self.top_ratio));
    }

    fn on_double_click(&mut self, cx: &mut App) {
        self.top_ratio = 0.25;
        self.visible_top_ratio = 0.25;
        self.commit_ratio(cx);
    }
}

struct DetailContentSplitState {
    left_ratio: f32,
    visible_left_ratio: f32,
}

impl DetailContentSplitState {
    fn new() -> Self {
        Self {
            left_ratio: 0.2,
            visible_left_ratio: 0.2,
        }
    }

    fn set_visible_ratio(&mut self, ratio: f32) {
        self.visible_left_ratio = ratio.clamp(0.15, 0.6);
    }

    fn visible_left_ratio(&self) -> f32 {
        self.visible_left_ratio
    }

    fn right_ratio(&self) -> f32 {
        1.0 - self.visible_left_ratio
    }

    fn on_drag_move(
        &mut self,
        drag_event: &DragMoveEvent<DraggedDetailContentSplitHandle>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        let bounds = drag_event.bounds;
        let bounds_width = bounds.right() - bounds.left();
        if bounds_width <= px(0.) {
            return;
        }

        let new_ratio = (drag_event.event.position.x - bounds.left()) / bounds_width;
        self.set_visible_ratio(new_ratio);
    }

    fn commit_ratio(&mut self) {
        self.left_ratio = self.visible_left_ratio;
    }

    fn on_double_click(&mut self) {
        self.left_ratio = 0.2;
        self.visible_left_ratio = 0.2;
    }
}

actions!(
    git_graph_next,
    [
        /// Focuses the search field.
        FocusSearch,
        /// Focuses the next git graph tab stop.
        FocusNextTabStop,
        /// Focuses the previous git graph tab stop.
        FocusPreviousTabStop,
        /// Selects a commit half a page above the current selection.
        ScrollUp,
        /// Selects a commit half a page below the current selection.
        ScrollDown,
        /// Toggles the selected commit's changed files between flat and tree views.
        ToggleChangedFilesView,
    ]
);

fn timestamp_format() -> &'static [BorrowedFormatItem<'static>] {
    static FORMAT: OnceLock<Vec<BorrowedFormatItem<'static>>> = OnceLock::new();
    FORMAT.get_or_init(|| {
        time::format_description::parse("[day] [month repr:short] [year] [hour]:[minute]")
            .unwrap_or_default()
    })
}

fn format_timestamp(timestamp: i64, cx: &App) -> String {
    let Ok(datetime) = OffsetDateTime::from_unix_timestamp(timestamp) else {
        return "Unknown".to_string();
    };

    if crate::git_graph::GitGraphSettings::get_global(cx).date_style
        == settings::GitDateStyle::Relative
    {
        return crate::git_timestamp::format_git_timestamp(
            datetime,
            time_format::TimestampFormat::Relative,
            cx,
        );
    }
    let local_offset = UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC);
    let local_datetime = datetime.to_offset(local_offset);

    project::project_settings::ProjectSettings::get_global(cx)
        .git
        .date_format
        .format(local_datetime)
        .unwrap_or_else(|| {
            local_datetime
                .format(timestamp_format())
                .unwrap_or_default()
        })
}

fn accent_colors_count(accents: &AccentColors) -> usize {
    accents.0.len()
}

#[derive(Copy, Clone, Debug)]
struct BranchColor(u8);

#[derive(Debug)]
enum LaneState {
    Empty,
    Active {
        color: Option<BranchColor>,
        starting_row: usize,
        starting_col: usize,
        destination_column: Option<usize>,
        segments: SmallVec<[CommitLineSegment; 1]>,
    },
}

impl LaneState {
    fn to_commit_lines(
        &mut self,
        ending_row: usize,
        lane_column: usize,
        parent_column: usize,
        parent_color: BranchColor,
    ) -> Option<CommitLine> {
        let state = std::mem::replace(self, LaneState::Empty);

        match state {
            LaneState::Active {
                color,
                starting_row,
                starting_col,
                destination_column,
                mut segments,
            } => {
                let final_destination = destination_column.unwrap_or(parent_column);
                let final_color = color.unwrap_or(parent_color);

                Some(CommitLine {
                    child_column: starting_col,
                    full_interval: starting_row..ending_row,
                    color_idx: final_color.0 as usize,
                    segments: {
                        match segments.last_mut() {
                            Some(CommitLineSegment::Straight { to_row })
                                if *to_row == usize::MAX =>
                            {
                                if final_destination != lane_column {
                                    *to_row = ending_row - 1;

                                    let curved_line = CommitLineSegment::Curve {
                                        to_column: final_destination,
                                        on_row: ending_row,
                                        curve_kind: CurveKind::Checkout,
                                    };

                                    if *to_row == starting_row {
                                        let last_index = segments.len() - 1;
                                        segments[last_index] = curved_line;
                                    } else {
                                        segments.push(curved_line);
                                    }
                                } else {
                                    *to_row = ending_row;
                                }
                            }
                            Some(CommitLineSegment::Curve {
                                on_row,
                                to_column,
                                curve_kind,
                            }) if *on_row == usize::MAX => {
                                if *to_column == usize::MAX {
                                    *to_column = final_destination;
                                }
                                if matches!(curve_kind, CurveKind::Merge) {
                                    *on_row = starting_row + 1;
                                    if *on_row < ending_row {
                                        if *to_column != final_destination {
                                            segments.push(CommitLineSegment::Straight {
                                                to_row: ending_row - 1,
                                            });
                                            segments.push(CommitLineSegment::Curve {
                                                to_column: final_destination,
                                                on_row: ending_row,
                                                curve_kind: CurveKind::Checkout,
                                            });
                                        } else {
                                            segments.push(CommitLineSegment::Straight {
                                                to_row: ending_row,
                                            });
                                        }
                                    } else if *to_column != final_destination {
                                        segments.push(CommitLineSegment::Curve {
                                            to_column: final_destination,
                                            on_row: ending_row,
                                            curve_kind: CurveKind::Checkout,
                                        });
                                    }
                                } else {
                                    *on_row = ending_row;
                                    if *to_column != final_destination {
                                        segments.push(CommitLineSegment::Straight {
                                            to_row: ending_row,
                                        });
                                        segments.push(CommitLineSegment::Curve {
                                            to_column: final_destination,
                                            on_row: ending_row,
                                            curve_kind: CurveKind::Checkout,
                                        });
                                    }
                                }
                            }
                            Some(CommitLineSegment::Curve {
                                on_row, to_column, ..
                            }) => {
                                if *on_row < ending_row {
                                    if *to_column != final_destination {
                                        segments.push(CommitLineSegment::Straight {
                                            to_row: ending_row - 1,
                                        });
                                        segments.push(CommitLineSegment::Curve {
                                            to_column: final_destination,
                                            on_row: ending_row,
                                            curve_kind: CurveKind::Checkout,
                                        });
                                    } else {
                                        segments.push(CommitLineSegment::Straight {
                                            to_row: ending_row,
                                        });
                                    }
                                } else if *to_column != final_destination {
                                    segments.push(CommitLineSegment::Curve {
                                        to_column: final_destination,
                                        on_row: ending_row,
                                        curve_kind: CurveKind::Checkout,
                                    });
                                }
                            }
                            _ => {}
                        }

                        segments
                    },
                })
            }
            LaneState::Empty => None,
        }
    }

    fn is_empty(&self) -> bool {
        match self {
            LaneState::Empty => true,
            LaneState::Active { .. } => false,
        }
    }
}

struct CommitEntry {
    data: Arc<InitialGraphCommitData>,
    lane: usize,
    color_idx: usize,
}

type ActiveLaneIdx = usize;

enum AllCommitCount {
    NotLoaded,
    Loading(usize),
    FullyLoaded(usize),
}

#[derive(Debug)]
enum CurveKind {
    Merge,
    Checkout,
}

#[derive(Debug)]
enum CommitLineSegment {
    Straight {
        to_row: usize,
    },
    Curve {
        to_column: usize,
        on_row: usize,
        curve_kind: CurveKind,
    },
}

#[derive(Debug)]
struct CommitLine {
    child_column: usize,
    full_interval: Range<usize>,
    color_idx: usize,
    segments: SmallVec<[CommitLineSegment; 1]>,
}

impl CommitLine {
    fn get_first_visible_segment_idx(&self, first_visible_row: usize) -> Option<(usize, usize)> {
        if first_visible_row > self.full_interval.end {
            return None;
        } else if first_visible_row <= self.full_interval.start {
            return Some((0, self.child_column));
        }

        let mut current_column = self.child_column;

        for (idx, segment) in self.segments.iter().enumerate() {
            match segment {
                CommitLineSegment::Straight { to_row } => {
                    if *to_row >= first_visible_row {
                        return Some((idx, current_column));
                    }
                }
                CommitLineSegment::Curve {
                    to_column, on_row, ..
                } => {
                    if *on_row >= first_visible_row {
                        return Some((idx, current_column));
                    }
                    current_column = *to_column;
                }
            }
        }

        None
    }
}

struct GraphData {
    lane_states: SmallVec<[LaneState; 8]>,
    lane_colors: HashMap<ActiveLaneIdx, BranchColor>,
    parent_to_lanes: HashMap<Oid, SmallVec<[usize; 1]>>,
    next_color: BranchColor,
    accent_colors_count: usize,
    commits: Vec<Rc<CommitEntry>>,
    max_commit_count: AllCommitCount,
    max_lanes: usize,
    lines: Vec<Rc<CommitLine>>,
}

impl GraphData {
    fn new(accent_colors_count: usize) -> Self {
        GraphData {
            lane_states: SmallVec::default(),
            lane_colors: HashMap::default(),
            parent_to_lanes: HashMap::default(),
            next_color: BranchColor(0),
            accent_colors_count,
            commits: Vec::default(),
            max_commit_count: AllCommitCount::NotLoaded,
            max_lanes: 0,
            lines: Vec::default(),
        }
    }

    fn clear(&mut self) {
        self.lane_states.clear();
        self.lane_colors.clear();
        self.parent_to_lanes.clear();
        self.commits.clear();
        self.lines.clear();
        self.next_color = BranchColor(0);
        self.max_commit_count = AllCommitCount::NotLoaded;
        self.max_lanes = 0;
    }

    fn first_empty_lane_idx(&mut self) -> ActiveLaneIdx {
        self.lane_states
            .iter()
            .position(LaneState::is_empty)
            .unwrap_or_else(|| {
                self.lane_states.push(LaneState::Empty);
                self.lane_states.len() - 1
            })
    }

    fn get_lane_color(&mut self, lane_idx: ActiveLaneIdx) -> BranchColor {
        let accent_colors_count = self.accent_colors_count;
        *self.lane_colors.entry(lane_idx).or_insert_with(|| {
            let color_idx = self.next_color;
            self.next_color = BranchColor((self.next_color.0 + 1) % accent_colors_count as u8);
            color_idx
        })
    }

    fn add_commits(&mut self, commits: &[Arc<InitialGraphCommitData>]) {
        self.commits.reserve(commits.len());
        self.lines.reserve(commits.len() / 2);

        for commit in commits.iter() {
            let commit_row = self.commits.len();

            let commit_lane = self
                .parent_to_lanes
                .get(&commit.sha)
                .and_then(|lanes| lanes.iter().min().copied());

            let commit_lane = commit_lane.unwrap_or_else(|| self.first_empty_lane_idx());

            let commit_color = self.get_lane_color(commit_lane);

            if let Some(lanes) = self.parent_to_lanes.remove(&commit.sha) {
                for lane_column in lanes {
                    let state = &mut self.lane_states[lane_column];

                    if let LaneState::Active {
                        starting_row,
                        segments,
                        ..
                    } = state
                    {
                        if let Some(CommitLineSegment::Curve {
                            to_column,
                            curve_kind: CurveKind::Merge,
                            ..
                        }) = segments.first_mut()
                        {
                            let curve_row = *starting_row + 1;
                            let would_overlap =
                                if lane_column != commit_lane && curve_row < commit_row {
                                    self.commits[curve_row..commit_row]
                                        .iter()
                                        .any(|c| c.lane == commit_lane)
                                } else {
                                    false
                                };

                            if would_overlap {
                                *to_column = lane_column;
                            }
                        }
                    }

                    if let Some(commit_line) =
                        state.to_commit_lines(commit_row, lane_column, commit_lane, commit_color)
                    {
                        self.lines.push(Rc::new(commit_line));
                    }
                }
            }

            commit
                .parents
                .iter()
                .enumerate()
                .for_each(|(parent_idx, parent)| {
                    if parent_idx == 0 {
                        self.lane_states[commit_lane] = LaneState::Active {
                            color: Some(commit_color),
                            starting_col: commit_lane,
                            starting_row: commit_row,
                            destination_column: None,
                            segments: smallvec![CommitLineSegment::Straight { to_row: usize::MAX }],
                        };

                        self.parent_to_lanes
                            .entry(*parent)
                            .or_default()
                            .push(commit_lane);
                    } else {
                        let new_lane = self.first_empty_lane_idx();

                        self.lane_states[new_lane] = LaneState::Active {
                            color: None,
                            starting_col: commit_lane,
                            starting_row: commit_row,
                            destination_column: None,
                            segments: smallvec![CommitLineSegment::Curve {
                                to_column: usize::MAX,
                                on_row: usize::MAX,
                                curve_kind: CurveKind::Merge,
                            },],
                        };

                        self.parent_to_lanes
                            .entry(*parent)
                            .or_default()
                            .push(new_lane);
                    }
                });

            self.max_lanes = self.max_lanes.max(self.lane_states.len());

            self.commits.push(Rc::new(CommitEntry {
                data: commit.clone(),
                lane: commit_lane,
                color_idx: commit_color.0 as usize,
            }));
        }

        self.max_commit_count = AllCommitCount::Loading(self.commits.len());
    }
}

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut workspace::Workspace, _, _| {
        workspace.register_action_renderer(|div, workspace, _window, cx| {
            div.when(
                workspace.project().read(cx).active_repository(cx).is_some(),
                |div| {
                    let workspace = workspace.weak_handle();
                    div.on_action(move |_: &zed_actions::git_graph_next::Open, window, cx| {
                        workspace
                            .update(cx, |workspace, cx| {
                                let Some(repository) =
                                    workspace.project().read(cx).active_repository(cx)
                                else {
                                    return;
                                };
                                let repository_snapshot = repository.read(cx);
                                let repository_id = repository_snapshot.id;
                                let log_source = if repository_snapshot.head_commit.is_some() {
                                    LogSource::Branch("HEAD".into())
                                } else {
                                    LogSource::All
                                };
                                let git_store = workspace.project().read(cx).git_store().clone();
                                open_or_reuse_graph_next(
                                    workspace,
                                    repository_id,
                                    git_store,
                                    log_source,
                                    None,
                                    window,
                                    cx,
                                );
                            })
                            .ok();
                    })
                },
            )
        });
    })
    .detach();
}

pub fn open_or_reuse_graph_next(
    workspace: &mut Workspace,
    repo_id: RepositoryId,
    git_store: Entity<GitStore>,
    log_source: LogSource,
    sha: Option<String>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let existing = workspace.items_of_type::<GitGraphNext>(cx).find(|graph| {
        let graph = graph.read(cx);
        graph.repo_id == repo_id && graph.log_source == log_source
    });

    let git_graph = if let Some(existing) = existing {
        workspace.activate_item(&existing, true, true, window, cx);
        existing
    } else {
        let workspace_handle = workspace.weak_handle();
        let project = workspace.project().clone();
        let git_graph = cx.new(|cx| {
            GitGraphNext::new(
                repo_id,
                git_store,
                project,
                workspace_handle,
                Some(log_source),
                window,
                cx,
            )
        });
        workspace.add_item_to_active_pane(Box::new(git_graph.clone()), None, true, window, cx);
        git_graph
    };

    if let Some(sha) = sha {
        cx.defer(move |cx| {
            git_graph.update(cx, |graph, cx| {
                graph.select_commit_by_sha(sha.as_str(), cx);
            });
        });
    }
}

fn lane_center_x(bounds: Bounds<Pixels>, lane: f32) -> Pixels {
    bounds.origin.x + LEFT_PADDING + lane * LANE_WIDTH + LANE_WIDTH / 2.0
}

fn to_row_center(
    to_row: usize,
    row_height: Pixels,
    scroll_offset: Pixels,
    bounds: Bounds<Pixels>,
) -> Pixels {
    bounds.origin.y + to_row as f32 * row_height + row_height / 2.0 - scroll_offset
}

fn draw_commit_circle(center_x: Pixels, center_y: Pixels, color: Hsla, window: &mut Window) {
    let radius = COMMIT_CIRCLE_RADIUS;

    let mut builder = PathBuilder::fill();

    // Start at the rightmost point of the circle
    builder.move_to(point(center_x + radius, center_y));

    // Draw the circle using two arc_to calls (top half, then bottom half)
    builder.arc_to(
        point(radius, radius),
        px(0.),
        false,
        true,
        point(center_x - radius, center_y),
    );
    builder.arc_to(
        point(radius, radius),
        px(0.),
        false,
        true,
        point(center_x + radius, center_y),
    );
    builder.close();

    if let Ok(path) = builder.build() {
        window.paint_path(path, color);
    }
}

fn compute_file_diff_stats(file: &CommitFile) -> (usize, usize) {
    let old_text = file.old_text.as_deref().unwrap_or("");
    let new_text = file.new_text.as_deref().unwrap_or("");
    line_diff(old_text, new_text)
        .iter()
        .fold((0, 0), |(added, removed), (old_range, new_range)| {
            (
                added + (new_range.end - new_range.start) as usize,
                removed + (old_range.end - old_range.start) as usize,
            )
        })
}

fn preferred_changed_file(diff: &CommitDiff, log_source: &LogSource) -> Option<RepoPath> {
    match log_source {
        LogSource::Path(path) => {
            let path = diff.history_path.as_ref().unwrap_or(path);
            diff.files
                .iter()
                .find(|file| &file.path == path)
                .map(|file| file.path.clone())
        }
        _ => diff.files.first().map(|file| file.path.clone()),
    }
}

struct GitGraphContextMenu {
    menu: Entity<ContextMenu>,
    position: Point<Pixels>,
    target_entry_index: Option<usize>,
    _subscription: Subscription,
}

struct DetailPanelCommitMessage {
    sha: Oid,
    message: Entity<Markdown>,
    scroll_handle: ScrollHandle,
}

#[derive(Clone, Copy)]
enum GitGraphNextFocus {
    Graph,
    Table,
    Diff,
}

pub struct GitGraphNext {
    focus_handle: FocusHandle,
    last_focused_region: GitGraphNextFocus,
    search_state: SearchState,
    graph_data: GraphData,
    git_store: Entity<GitStore>,
    workspace: WeakEntity<Workspace>,
    context_menu: Option<GitGraphContextMenu>,
    table_interaction_state: Entity<TableInteractionState>,
    column_widths: Entity<RedistributableColumnsState>,
    /// Per-column visibility mask owned by the view (not the resize state) so columns can be
    /// hidden regardless of whether the table is resizable. `true` means the column is hidden.
    column_visibility: TableRow<bool>,
    selected_entry_idx: Option<usize>,
    commit_selection: CommitSelection,
    _copy_commits_task: Option<Task<()>>,
    comparison: Option<(Oid, Oid)>,
    active_comparison: Option<(Oid, Oid)>,
    comparison_branch: Option<SharedString>,
    hovered_entry_idx: Option<usize>,
    graph_canvas_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    log_source: LogSource,
    author_filter: Option<SharedString>,
    log_order: LogOrder,
    selected_commit_files: Vec<ChangedFileEntry>,
    selected_commit_diff_stats: Option<(usize, usize)>,
    selected_commit_diff_error: Option<SharedString>,
    selected_commit_diff: Option<CommitDiff>,
    selected_commit_view: Option<Entity<crate::git_graph_next_diff::GitGraphNextDiff>>,
    diff_view: Option<Entity<crate::git_graph_next_diff::GitGraphNextDiff>>,
    diff_search: Option<Entity<DiffSearch>>,
    pending_commit_view: Option<(Option<Oid>, Oid, CommitDiff)>,
    selected_changed_file: Option<RepoPath>,
    pending_reveal_changed_file: Cell<bool>,
    history_paths: HashMap<Oid, RepoPath>,
    showing_all_diff_lines: bool,
    _commit_diff_task: Option<Task<()>>,
    selected_commit_message: Option<DetailPanelCommitMessage>,
    _selected_commit_message_task: Option<Task<()>>,
    commit_details_message_collapsed: bool,
    graph_detail_split_state: Entity<GraphDetailSplitState>,
    detail_content_split_state: Entity<DetailContentSplitState>,
    repo_id: RepositoryId,
    changed_files_scroll_handle: UniformListScrollHandle,
    changed_files_view_mode: ChangedFilesViewMode,
    changed_files_expanded_dirs: HashMap<RepoPath, bool>,
    pending_select_sha: Option<Oid>,
}

impl GitGraphNext {
    fn invalidate_state(&mut self, cx: &mut Context<Self>) {
        self.clear_diff(cx);
        self.commit_selection = CommitSelection::default();
        self._copy_commits_task = None;
        self.comparison = None;
        self.active_comparison = None;
        self.selected_entry_idx = None;
        self.selected_commit_diff = None;
        self.selected_commit_files.clear();
        self.graph_data.clear();
        self.history_paths.clear();
        self.search_state.matches.clear();
        self.search_state.selected_index = None;
        self.search_state.state.next_state();
        self.context_menu = None;
        cx.emit(ItemEvent::Edit);
        cx.notify();
    }

    /// Computes the height of a single commit row in the git graph.
    ///
    /// The returned value is snapped to the nearest physical pixel. This is
    /// required so that the canvas's float math and the `uniform_list` layout
    /// (which snaps to device pixels) agree on row positions; otherwise rows
    /// drift apart as the user scrolls when `ui_font_size` is fractional.
    fn row_height(window: &Window, _cx: &App) -> Pixels {
        let rem_size = window.rem_size();
        let line_height = window.text_style().line_height_in_pixels(rem_size);
        let raw = line_height + ROW_VERTICAL_PADDING;
        let scale = window.scale_factor();

        (raw * scale).round() / scale
    }

    fn visible_row_count(&self, window: &Window, cx: &App) -> usize {
        let row_height = Self::row_height(window, cx);
        let viewport_height = self
            .table_interaction_state
            .read(cx)
            .scroll_handle
            .0
            .borrow()
            .last_item_size
            .map_or(window.viewport_size().height, |size| size.item.height);

        ((viewport_height / row_height).ceil() as usize).min(self.graph_data.commits.len())
    }

    fn graph_canvas_content_width(&self) -> Pixels {
        (LANE_WIDTH * self.graph_data.max_lanes.max(6) as f32) + LEFT_PADDING * 2.0
    }

    fn preview_column_fractions(&self, window: &Window, cx: &App) -> [f32; 5] {
        let raw = self
            .column_widths
            .read(cx)
            .preview_fractions(window.rem_size());
        let fractions = redistribute_hidden_fractions(&raw, Some(&self.column_visibility));

        // Hidden columns occupy no space in the layout, so report them as zero here even though
        // the shared redistribution helper preserves their stored width for when they return.
        let value = |idx: usize| {
            if self.column_visibility.get(idx).copied().unwrap_or(false) {
                0.0
            } else {
                fractions[idx]
            }
        };

        let is_path_history = matches!(self.log_source, LogSource::Path(_));
        let graph_fraction = if is_path_history { 0.0 } else { value(0) };
        let offset = if is_path_history { 0 } else { 1 };

        [
            graph_fraction,
            value(offset),
            value(offset + 1),
            value(offset + 2),
            value(offset + 3),
        ]
    }

    fn table_column_width_config(&self, window: &Window, cx: &App) -> ColumnWidthConfig {
        let [_, description, date, author, commit] = self.preview_column_fractions(window, cx);
        let table_total = description + date + author + commit;

        let widths = if table_total > 0.0 {
            vec![
                DefiniteLength::Fraction(description / table_total),
                DefiniteLength::Fraction(date / table_total),
                DefiniteLength::Fraction(author / table_total),
                DefiniteLength::Fraction(commit / table_total),
            ]
        } else {
            vec![
                DefiniteLength::Fraction(0.25),
                DefiniteLength::Fraction(0.25),
                DefiniteLength::Fraction(0.25),
                DefiniteLength::Fraction(0.25),
            ]
        };

        ColumnWidthConfig::explicit(widths)
    }

    fn graph_viewport_width(&self, window: &Window, cx: &App) -> Pixels {
        let container = self.column_widths.read(cx).cached_container_width();
        let graph_fraction = self.preview_column_fractions(window, cx)[0];
        if container > px(0.) && graph_fraction > 0.0 {
            container * graph_fraction
        } else {
            self.graph_canvas_content_width()
        }
    }

    pub fn new(
        repo_id: RepositoryId,
        git_store: Entity<GitStore>,
        project: Entity<project::Project>,
        workspace: WeakEntity<Workspace>,
        log_source: Option<LogSource>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        cx.on_focus(&focus_handle, window, |this, _, cx| {
            this.last_focused_region = GitGraphNextFocus::Graph;
            cx.notify();
        })
        .detach();

        let accent_colors = cx.theme().accents();
        let graph = GraphData::new(accent_colors_count(accent_colors));
        let log_source = log_source.unwrap_or_default();
        let log_order = LogOrder::default();

        cx.subscribe(&git_store, |this, _, event, cx| match event {
            GitStoreEvent::RepositoryUpdated(updated_repo_id, repo_event, _) => {
                if this.repo_id == *updated_repo_id {
                    if let Some(repository) = this.get_repository(cx) {
                        this.on_repository_event(repository, repo_event, cx);
                    }
                }
            }
            _ => {}
        })
        .detach();

        cx.subscribe(&project, |this, _, event, cx| {
            if let project::Event::WorktreeUpdatedEntries(worktree_id, changes) = event
                && let Some(path) = &this.selected_changed_file
                && let Some(repository) = this.get_repository(cx)
                && let Some(path) = repository.read(cx).repo_path_to_project_path(path, cx)
                && path.worktree_id == *worktree_id
                && changes.iter().any(|(changed, _, _)| *changed == path.path)
            {
                cx.notify();
            }
        })
        .detach();

        let search_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Search commits…", window, cx);
            editor
        });

        cx.on_focus(&search_editor.focus_handle(cx), window, |this, _, _| {
            this.last_focused_region = GitGraphNextFocus::Graph;
        })
        .detach();

        let table_interaction_state = cx.new(|cx| {
            let mut state = TableInteractionState::new(cx);
            state.focus_handle = state.focus_handle.tab_index(1).tab_stop(true);
            state
        });

        let table_focus_handle = table_interaction_state.read(cx).focus_handle.clone();
        cx.on_focus(&table_focus_handle, window, |this, _, _| {
            this.last_focused_region = GitGraphNextFocus::Table
        })
        .detach();

        let column_widths = if matches!(log_source, LogSource::Path(_)) {
            cx.new(|_cx| {
                RedistributableColumnsState::new(
                    4,
                    vec![
                        DefiniteLength::Fraction(0.72),
                        DefiniteLength::Fraction(0.12),
                        DefiniteLength::Fraction(0.1),
                        DefiniteLength::Fraction(0.06),
                    ],
                    vec![
                        TableResizeBehavior::Resizable,
                        TableResizeBehavior::Resizable,
                        TableResizeBehavior::Resizable,
                        TableResizeBehavior::Resizable,
                    ],
                )
            })
        } else {
            cx.new(|_cx| {
                RedistributableColumnsState::new(
                    5,
                    vec![
                        DefiniteLength::Fraction(0.14),
                        DefiniteLength::Fraction(0.6192),
                        DefiniteLength::Fraction(0.1032),
                        DefiniteLength::Fraction(0.086),
                        DefiniteLength::Fraction(0.0516),
                    ],
                    vec![
                        TableResizeBehavior::Resizable,
                        TableResizeBehavior::Resizable,
                        TableResizeBehavior::Resizable,
                        TableResizeBehavior::Resizable,
                        TableResizeBehavior::Resizable,
                    ],
                )
            })
        };
        let mut column_visibility = TableRow::from_element(
            false,
            if matches!(log_source, LogSource::Path(_)) {
                TABLE_COLUMN_COUNT
            } else {
                TABLE_COLUMN_COUNT + 1
            },
        );
        if !matches!(log_source, LogSource::Path(_)) {
            column_visibility.as_mut_slice()[0] = true;
        }
        let mut row_height = Self::row_height(window, cx);
        let mut was_date_style = crate::git_graph::GitGraphSettings::get_global(cx).date_style;
        let mut was_date_format = project::project_settings::ProjectSettings::get_global(cx)
            .git
            .date_format
            .clone();

        cx.observe_global_in::<settings::SettingsStore>(window, move |this, window, cx| {
            let date_style = crate::git_graph::GitGraphSettings::get_global(cx).date_style;
            let date_format = &project::project_settings::ProjectSettings::get_global(cx)
                .git
                .date_format;
            if date_style != was_date_style || *date_format != was_date_format {
                was_date_style = date_style;
                was_date_format = date_format.clone();
                cx.notify();
            }
            let new_row_height = Self::row_height(window, cx);
            if new_row_height != row_height {
                // The `uniform_list` powering the table caches the item size
                // from its last layout; invalidate it so it re-measures with
                // the new row height on the next frame.
                this.table_interaction_state.update(cx, |state, _cx| {
                    state.scroll_handle.0.borrow_mut().last_item_size = None;
                });
                row_height = new_row_height;
                cx.notify();
            }
        })
        .detach();

        let diff_view = workspace.upgrade().map(|workspace| {
            let diff_view = cx.new(|cx| {
                crate::git_graph_next_diff::GitGraphNextDiff::new(project, workspace, window, cx)
            });
            cx.observe(&diff_view, |_, _, cx| cx.notify()).detach();
            // TabSwitcher takes focus before deactivating the item, so remember
            // the region when focus enters it rather than when the tab changes.
            cx.subscribe(
                &diff_view.read(cx).editor(),
                |this, _, event: &editor::EditorEvent, _| {
                    if matches!(event, editor::EditorEvent::FocusedIn) {
                        this.last_focused_region = GitGraphNextFocus::Diff;
                    }
                },
            )
            .detach();
            diff_view
        });

        let diff_search = diff_view.as_ref().map(|view| {
            let editor = view.read(cx).editor();
            let search = cx.new(|cx| DiffSearch::new(editor, window, cx));
            cx.on_focus(&search.focus_handle(cx), window, |this, _, _| {
                this.last_focused_region = GitGraphNextFocus::Diff;
            })
            .detach();
            search
        });

        let mut this = GitGraphNext {
            focus_handle,
            last_focused_region: GitGraphNextFocus::Graph,
            git_store,
            search_state: SearchState {
                case_sensitive: false,
                editor: search_editor,
                matches: IndexSet::default(),
                selected_index: None,
                state: QueryState::Empty,
            },
            workspace,
            graph_data: graph,
            _commit_diff_task: None,
            context_menu: None,
            table_interaction_state,
            column_widths,
            column_visibility,
            selected_entry_idx: None,
            commit_selection: CommitSelection::default(),
            _copy_commits_task: None,
            comparison: None,
            active_comparison: None,
            comparison_branch: None,
            hovered_entry_idx: None,
            graph_canvas_bounds: Rc::new(Cell::new(None)),
            selected_commit_files: Vec::new(),
            selected_commit_diff_stats: None,
            selected_commit_diff_error: None,
            selected_commit_diff: None,
            selected_commit_view: None,
            diff_view,
            diff_search,
            pending_commit_view: None,
            selected_changed_file: None,
            pending_reveal_changed_file: Cell::new(false),
            history_paths: HashMap::default(),
            showing_all_diff_lines: false,
            selected_commit_message: None,
            _selected_commit_message_task: None,
            commit_details_message_collapsed: true,
            log_source,
            author_filter: None,
            log_order,
            graph_detail_split_state: cx.new(|cx| GraphDetailSplitState::from_session(cx)),
            detail_content_split_state: cx.new(|_cx| DetailContentSplitState::new()),
            repo_id,
            changed_files_scroll_handle: UniformListScrollHandle::new(),
            changed_files_view_mode: ChangedFilesViewMode::default(),
            changed_files_expanded_dirs: HashMap::default(),
            pending_select_sha: None,
        };

        this.fetch_initial_graph_data(cx);
        this
    }

    fn on_repository_event(
        &mut self,
        repository: Entity<Repository>,
        event: &RepositoryEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            RepositoryEvent::GraphEvent((source, order), event)
                if source == &self.filtered_log_source() && order == &self.log_order =>
            {
                match event {
                    GitGraphEvent::FullyLoaded => {
                        if let Some(pending_sha_index) =
                            self.pending_select_sha.take().and_then(|oid| {
                                repository
                                    .read(cx)
                                    .get_graph_data(source.clone(), *order)
                                    .and_then(|data| data.commit_oid_to_index.get(&oid).copied())
                            })
                        {
                            self.select_entry(pending_sha_index, ScrollStrategy::Nearest, cx);
                        }
                        let count = match self.graph_data.max_commit_count {
                            AllCommitCount::FullyLoaded(count) | AllCommitCount::Loading(count) => {
                                count
                            }
                            AllCommitCount::NotLoaded => 0,
                        };
                        self.graph_data.max_commit_count = AllCommitCount::FullyLoaded(count);
                        cx.notify();
                    }
                    GitGraphEvent::LoadingError => {
                        cx.notify();
                    }
                    GitGraphEvent::CountUpdated(commit_count) => {
                        let old_count = self.graph_data.commits.len();

                        if let Some(pending_selection_index) =
                            repository.update(cx, |repository, cx| {
                                let GraphDataResponse {
                                    commits,
                                    is_loading,
                                    error: _,
                                } = repository.graph_data(
                                    source.clone(),
                                    *order,
                                    old_count..*commit_count,
                                    cx,
                                );
                                self.graph_data.add_commits(commits);

                                let pending_sha_index = self.pending_select_sha.and_then(|oid| {
                                    repository.get_graph_data(source.clone(), *order).and_then(
                                        |data| data.commit_oid_to_index.get(&oid).copied(),
                                    )
                                });

                                if !is_loading && pending_sha_index.is_none() {
                                    self.pending_select_sha.take();
                                }

                                pending_sha_index
                            })
                        {
                            self.select_entry(pending_selection_index, ScrollStrategy::Nearest, cx);
                            self.pending_select_sha.take();
                        }

                        cx.notify();
                    }
                }
            }
            RepositoryEvent::TagsChanged => {
                self.pending_select_sha = None;
                self.invalidate_state(cx);
            }
            RepositoryEvent::HeadChanged | RepositoryEvent::BranchListChanged => {
                // Only invalidate if we scanned atleast once,
                // meaning we are not inside the initial repo loading state
                // NOTE: this fixes an loading performance regression
                if repository.read(cx).scan_id > 1 {
                    self.pending_select_sha = None;
                    self.invalidate_state(cx);
                }
            }
            RepositoryEvent::StashEntriesChanged if self.log_source == LogSource::All => {
                // Stash entries initial's scan id is 2, so we don't want to invalidate the graph before that
                if repository.read(cx).scan_id > 2 {
                    self.pending_select_sha = None;
                    self.invalidate_state(cx);
                }
            }
            RepositoryEvent::StashEntriesChanged => cx.notify(),
            RepositoryEvent::GraphEvent(_, _) => {}
            _ => {}
        }
    }

    fn fetch_initial_graph_data(&mut self, cx: &mut App) {
        if let Some(repository) = self.get_repository(cx) {
            repository.update(cx, |repository, cx| {
                let commits = repository
                    .graph_data(
                        self.filtered_log_source(),
                        self.log_order,
                        0..usize::MAX,
                        cx,
                    )
                    .commits;
                self.graph_data.add_commits(commits);
            });
        }
    }

    fn filtered_log_source(&self) -> LogSource {
        match &self.author_filter {
            Some(query) => LogSource::Author {
                source: Box::new(self.log_source.clone()),
                query: query.clone(),
            },
            None => self.log_source.clone(),
        }
    }

    fn set_author_filter(&mut self, query: Option<SharedString>, cx: &mut Context<Self>) {
        if self.author_filter == query {
            return;
        }
        self.author_filter = query;
        self.pending_select_sha = None;
        self._commit_diff_task = None;
        self._selected_commit_message_task = None;
        self.selected_commit_message = None;
        self.selected_commit_diff_stats = None;
        self.selected_commit_diff_error = None;
        self.selected_commit_view = None;
        self.pending_commit_view = None;
        self.selected_changed_file = None;
        self.changed_files_expanded_dirs.clear();
        self.invalidate_state(cx);
    }

    fn get_repository(&self, cx: &App) -> Option<Entity<Repository>> {
        let git_store = self.git_store.read(cx);
        git_store.repositories().get(&self.repo_id).cloned()
    }

    /// Checks whether a ref name from git's `%D` decoration
    ///  format refers to the currently checked-out branch.
    fn is_head_ref(ref_name: &str, head_branch_name: &Option<SharedString>) -> bool {
        head_branch_name.as_ref().is_some_and(|head| {
            ref_name == head.as_ref() || ref_name.strip_prefix("HEAD -> ") == Some(head.as_ref())
        })
    }

    fn render_chip(
        &self,
        name: &SharedString,
        accent_color: gpui::Hsla,
        is_head: bool,
    ) -> impl IntoElement {
        Chip::new(name.clone())
            .label_size(LabelSize::Small)
            .truncate()
            .tooltip({
                let name = name.clone();
                move |_, cx| Tooltip::simple(name.clone(), cx)
            })
            .map(|chip| {
                if is_head {
                    chip.icon(IconName::Check)
                        .bg_color(accent_color.opacity(0.25))
                        .border_color(accent_color.opacity(0.5))
                } else {
                    chip.bg_color(accent_color.opacity(0.08))
                        .border_color(accent_color.opacity(0.25))
                }
            })
    }

    fn render_table_rows(
        &mut self,
        range: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Vec<AnyElement>> {
        let repository = self.get_repository(cx);

        let head_branch_name: Option<SharedString> = repository.as_ref().and_then(|repo| {
            repo.read(cx)
                .snapshot()
                .branch
                .as_ref()
                .map(|branch| SharedString::from(branch.name().to_string()))
        });

        let row_height = Self::row_height(window, cx);

        // We fetch data outside the visible viewport to avoid loading entries when
        // users scroll through the git graph
        if let Some(repository) = repository.as_ref() {
            const FETCH_RANGE: usize = 100;
            repository.update(cx, |repository, cx| {
                self.graph_data.commits[range.start.saturating_sub(FETCH_RANGE)
                    ..(range.end + FETCH_RANGE)
                        .min(self.graph_data.commits.len().saturating_sub(1))]
                    .iter()
                    .for_each(|commit| {
                        repository.fetch_commit_data(commit.data.sha, false, cx);
                    });
            });
        }

        range
            .map(|idx| {
                let Some((commit, repository)) =
                    self.graph_data.commits.get(idx).zip(repository.as_ref())
                else {
                    return vec![
                        div().h(row_height).into_any_element(),
                        div().h(row_height).into_any_element(),
                        div().h(row_height).into_any_element(),
                        div().h(row_height).into_any_element(),
                    ];
                };

                let data = repository.update(cx, |repository, cx| {
                    repository
                        .fetch_commit_data(commit.data.sha, false, cx)
                        .clone()
                });

                let short_sha = commit.data.sha.display_short();
                let mut formatted_time = String::new();
                let subject: SharedString;
                let author_name: SharedString;

                if let CommitDataState::Loaded(ref data) = data {
                    subject = data.subject.clone();
                    author_name = data.author_name.clone();
                    formatted_time = format_timestamp(data.commit_timestamp, cx);
                } else {
                    subject = "Loading…".into();
                    author_name = "".into();
                }

                let accent_colors = cx.theme().accents();
                let accent_color = accent_colors
                    .0
                    .get(commit.color_idx)
                    .copied()
                    .unwrap_or_else(|| accent_colors.0.first().copied().unwrap_or_default());

                let comparison_role = self.comparison.and_then(|(base, target)| {
                    if commit.data.sha == base {
                        Some("Base")
                    } else if commit.data.sha == target {
                        Some("Target")
                    } else {
                        None
                    }
                });
                let is_selected = self.commit_selection.commits.contains(&commit.data.sha);
                let is_matched = self.search_state.matches.contains(&commit.data.sha);
                let column_label = |label: SharedString| {
                    Label::new(label)
                        .when(!is_selected, |c| c.color(Color::Muted))
                        .truncate()
                        .into_any_element()
                };

                let subject_label = if is_matched {
                    let query = match &self.search_state.state {
                        QueryState::Confirmed((query, _)) => Some(query.clone()),
                        _ => None,
                    };
                    let highlight_ranges = query
                        .and_then(|q| {
                            let ranges = if self.search_state.case_sensitive {
                                subject
                                    .match_indices(q.as_str())
                                    .map(|(start, matched)| start..start + matched.len())
                                    .collect::<Vec<_>>()
                            } else {
                                let q = q.to_lowercase();
                                let subject_lower = subject.to_lowercase();

                                subject_lower
                                    .match_indices(&q)
                                    .filter_map(|(start, matched)| {
                                        let end = start + matched.len();
                                        subject.is_char_boundary(start).then_some(()).and_then(
                                            |_| subject.is_char_boundary(end).then_some(start..end),
                                        )
                                    })
                                    .collect::<Vec<_>>()
                            };

                            (!ranges.is_empty()).then_some(ranges)
                        })
                        .unwrap_or_default();
                    HighlightedLabel::from_ranges(subject, highlight_ranges)
                        .when(!is_selected, |c| c.color(Color::Muted))
                        .truncate()
                        .into_any_element()
                } else {
                    column_label(subject)
                };

                vec![
                    div()
                        .id(ElementId::NamedInteger("commit-subject".into(), idx as u64))
                        .overflow_hidden()
                        .child(
                            h_flex()
                                .gap_2()
                                .overflow_hidden()
                                .children((!commit.data.ref_names.is_empty()).then(|| {
                                    h_flex().gap_1().children(commit.data.ref_names.iter().map(
                                        |name| {
                                            let is_head =
                                                Self::is_head_ref(name.as_ref(), &head_branch_name);
                                            div()
                                                .min_w_0()
                                                .debug_selector(|| {
                                                    format!("git-graph-ref-{idx}-{name}")
                                                })
                                                .child(self.render_chip(
                                                    name,
                                                    accent_color,
                                                    is_head,
                                                ))
                                        },
                                    ))
                                }))
                                .children(comparison_role.map(|role| {
                                    Label::new(role).size(LabelSize::Small).color(Color::Accent)
                                }))
                                .child(subject_label),
                        )
                        .into_any_element(),
                    column_label(formatted_time.into()),
                    column_label(author_name),
                    column_label(short_sha.into()),
                ]
            })
            .collect()
    }

    fn diff_is_focused(&self, window: &Window, cx: &App) -> bool {
        if self
            .diff_search
            .as_ref()
            .is_some_and(|search| search.focus_handle(cx).is_focused(window))
        {
            return true;
        }
        self.diff_view.as_ref().is_some_and(|view| {
            let editor = view.read(cx).editor();
            let editor = editor.read(cx);
            editor
                .rhs_editor()
                .focus_handle(cx)
                .contains_focused(window, cx)
                || editor
                    .lhs_editor()
                    .is_some_and(|editor| editor.focus_handle(cx).contains_focused(window, cx))
        })
    }

    fn clear_diff(&mut self, cx: &mut Context<Self>) {
        self.comparison_branch = None;
        self._commit_diff_task = None;
        self.pending_commit_view = None;
        self.selected_commit_view = None;
        if let Some(view) = &self.diff_view {
            view.update(cx, |view, cx| view.clear(cx));
        }
    }

    fn cancel(&mut self, _: &Cancel, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .search_state
            .editor
            .focus_handle(cx)
            .contains_focused(window, cx)
        {
            self.focus_handle.focus(window, cx);
            return;
        }
        if self.diff_is_focused(window, cx) {
            cx.propagate();
            return;
        }
        self.clear_diff(cx);
        self.commit_selection = CommitSelection::default();
        self.comparison = None;
        self.active_comparison = None;
        self.selected_entry_idx = None;
        self.selected_commit_files.clear();
        self.selected_commit_diff_stats = None;
        self.selected_commit_diff_error = None;
        self.selected_commit_diff = None;
        self.selected_commit_view = None;
        self.pending_commit_view = None;
        self.selected_changed_file = None;
        self.changed_files_expanded_dirs.clear();
        cx.emit(ItemEvent::Edit);
        cx.notify();
    }

    fn select_first(&mut self, _: &SelectFirst, _window: &mut Window, cx: &mut Context<Self>) {
        self.select_entry(0, ScrollStrategy::Nearest, cx);
    }

    fn select_prev(&mut self, _: &SelectPrevious, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(selected_entry_idx) = self.focused_entry_index() {
            self.select_entry(
                selected_entry_idx.saturating_sub(1),
                ScrollStrategy::Nearest,
                cx,
            );
        } else {
            self.select_first(&SelectFirst, window, cx);
        }
    }

    fn select_next(&mut self, _: &SelectNext, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(selected_entry_idx) = self.focused_entry_index() {
            self.select_entry(
                selected_entry_idx
                    .saturating_add(1)
                    .min(self.graph_data.commits.len().saturating_sub(1)),
                ScrollStrategy::Nearest,
                cx,
            );
        } else {
            self.select_prev(&SelectPrevious, window, cx);
        }
    }

    fn select_last(&mut self, _: &SelectLast, _window: &mut Window, cx: &mut Context<Self>) {
        self.select_entry(
            self.graph_data.commits.len().saturating_sub(1),
            ScrollStrategy::Nearest,
            cx,
        );
    }

    fn scroll_up(&mut self, _: &ScrollUp, window: &mut Window, cx: &mut Context<Self>) {
        let step = (self.visible_row_count(window, cx) / 2).max(1);
        let target_idx = self.focused_entry_index().unwrap_or(0).saturating_sub(step);

        self.select_entry(target_idx, ScrollStrategy::Nearest, cx);
    }

    fn scroll_down(&mut self, _: &ScrollDown, window: &mut Window, cx: &mut Context<Self>) {
        let Some(last_entry_idx) = self.graph_data.commits.len().checked_sub(1) else {
            return;
        };

        let step = (self.visible_row_count(window, cx) / 2).max(1);
        let target_idx = self
            .focused_entry_index()
            .unwrap_or(0)
            .saturating_add(step)
            .min(last_entry_idx);

        self.select_entry(target_idx, ScrollStrategy::Nearest, cx);
    }

    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        if self.diff_is_focused(window, cx) {
            cx.propagate();
            return;
        }
        self.open_focused_commit_view(window, cx);
    }

    fn expand_all_changed_directories(&mut self, cx: &mut Context<Self>) {
        self.changed_files_expanded_dirs.clear();
        self.pending_reveal_changed_file.set(true);
        cx.notify();
    }

    fn collapse_all_changed_directories(&mut self, cx: &mut Context<Self>) {
        let directories = &mut self.changed_files_expanded_dirs;
        directories.clear();
        for file in &self.selected_commit_files {
            for directory in file.repo_path.ancestors().skip(1) {
                if directory.is_empty() {
                    break;
                }
                let path = RepoPath::from_rel_path(directory);
                if directories.insert(path, false).is_some() {
                    break;
                }
            }
        }
        self.pending_reveal_changed_file.set(false);
        self.changed_files_scroll_handle
            .scroll_to_item(0, ScrollStrategy::Top);
        cx.notify();
    }

    fn toggle_changed_files_view(
        &mut self,
        _: &ToggleChangedFilesView,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.changed_files_view_mode = self.changed_files_view_mode.toggled();
        self.changed_files_scroll_handle
            .scroll_to_item(0, ScrollStrategy::Top);
        cx.notify();
    }

    fn search(&mut self, query: SharedString, cx: &mut Context<Self>) {
        let Some(repo) = self.get_repository(cx) else {
            return;
        };

        self.search_state.matches.clear();
        self.search_state.selected_index = None;
        self.search_state.editor.update(cx, |editor, _cx| {
            editor.set_text_style_refinement(Default::default());
        });

        if query.as_str().is_empty() {
            self.search_state.state = QueryState::Empty;
            cx.notify();
            return;
        }

        let (request_tx, request_rx) = async_channel::unbounded::<Oid>();

        repo.update(cx, |repo, cx| {
            repo.search_commits(
                self.filtered_log_source(),
                SearchCommitArgs {
                    query: query.clone(),
                    case_sensitive: self.search_state.case_sensitive,
                },
                request_tx,
                cx,
            );
        });

        let search_task = cx.spawn(async move |this, cx| {
            while let Ok(first_oid) = request_rx.recv().await {
                let mut pending_oids = vec![first_oid];
                while let Ok(oid) = request_rx.try_recv() {
                    pending_oids.push(oid);
                }

                this.update(cx, |this, cx| {
                    if this.search_state.selected_index.is_none() {
                        this.search_state.selected_index = Some(0);
                        this.select_commit_by_sha(first_oid, cx);
                    }

                    this.search_state.matches.extend(pending_oids);
                    cx.notify();
                })
                .ok();
            }

            this.update(cx, |this, cx| {
                if this.search_state.matches.is_empty() {
                    this.search_state.editor.update(cx, |editor, cx| {
                        editor.set_text_style_refinement(TextStyleRefinement {
                            color: Some(Color::Error.color(cx)),
                            ..Default::default()
                        });
                    });
                }
            })
            .ok();
        });

        self.search_state.state = QueryState::Confirmed((query, search_task));
        cx.emit(ItemEvent::Edit);
    }

    fn confirm_search(&mut self, _: &menu::Confirm, _window: &mut Window, cx: &mut Context<Self>) {
        let query = self.search_state.editor.read(cx).text(cx).into();
        self.search(query, cx);
    }

    fn activate_search_editor_if_focused(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_state.editor.update(cx, |editor, cx| {
            if editor.is_focused(window) {
                editor.select_all(&Default::default(), window, cx);
                editor.show_cursor(cx);
            }
        });
    }

    fn focus_next_tab_stop(
        &mut self,
        _: &FocusNextTabStop,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus_next(cx);
        self.activate_search_editor_if_focused(window, cx);
        cx.stop_propagation();
        cx.notify();
    }

    fn focus_previous_tab_stop(
        &mut self,
        _: &FocusPreviousTabStop,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus_prev(cx);
        self.activate_search_editor_if_focused(window, cx);
        cx.stop_propagation();
        cx.notify();
    }

    fn select_entry(
        &mut self,
        idx: usize,
        scroll_strategy: ScrollStrategy,
        cx: &mut Context<Self>,
    ) {
        let Some(commit) = self.graph_data.commits.get(idx) else {
            return;
        };
        self.commit_selection.select(commit.data.sha);
        self.context_menu = None;
        self.preview_entry(idx, scroll_strategy, CommitPreview::Single, cx);
    }

    fn preview_sha(&self) -> Option<Oid> {
        // A branch tip need not be in the filtered or currently loaded history. The
        // selected row stays on the base while the detail panel follows the target.
        let row = self.graph_data.commits.get(self.selected_entry_idx?)?;
        Some(
            self.active_comparison
                .map_or(row.data.sha, |(_, target)| target),
        )
    }

    fn preview_entry(
        &mut self,
        idx: usize,
        scroll_strategy: ScrollStrategy,
        preview: CommitPreview,
        cx: &mut Context<Self>,
    ) {
        let Some(row_sha) = self
            .graph_data
            .commits
            .get(idx)
            .map(|commit| commit.data.sha)
        else {
            return;
        };
        let (base, target, branch) = match preview {
            CommitPreview::Single => (None, row_sha, None),
            CommitPreview::CompareFrom(base) => (Some(base), row_sha, None),
            CommitPreview::CompareToBranch { name, target } => (Some(row_sha), target, Some(name)),
        };
        let comparison = base.map(|base| (base, target));
        self.comparison = comparison.filter(|_| branch.is_none());
        cx.notify();
        if self.selected_entry_idx == Some(idx)
            && self.active_comparison == comparison
            && self.comparison_branch == branch
            && self.selected_commit_diff_error.is_none()
        {
            return;
        }

        self.clear_diff(cx);
        self.active_comparison = comparison;
        self.comparison_branch = branch;
        self.context_menu = None;
        self.selected_entry_idx = Some(idx);
        self.selected_commit_files.clear();
        self.selected_commit_diff_stats = None;
        self.selected_commit_diff_error = None;
        self.selected_commit_diff = None;
        self.selected_commit_view = None;
        self.pending_commit_view = None;
        self.selected_changed_file = None;
        self.selected_commit_message = None;
        self._selected_commit_message_task = None;
        self.changed_files_expanded_dirs.clear();
        self.changed_files_scroll_handle
            .scroll_to_item(0, ScrollStrategy::Top);
        self.table_interaction_state.update(cx, |state, cx| {
            state.scroll_handle.scroll_to_item(idx, scroll_strategy);
            cx.notify();
        });

        let Some(repository) = self.get_repository(cx) else {
            return;
        };

        self.load_selected_commit_message(cx, &target, &repository);

        let repository_id = self.repo_id;
        let log_source = self.log_source.clone();
        let history_path = match &log_source {
            LogSource::Path(path) if base.is_none() => {
                Some(self.history_paths.get(&target).unwrap_or(path).clone())
            }
            _ => None,
        };
        let diff_receiver = repository.update(cx, |repo, cx| {
            repo.load_commit_diff_with_base(
                target.to_string(),
                base.map(|sha| sha.to_string()),
                false,
                history_path,
                cx,
            )
        });

        self._commit_diff_task = Some(cx.spawn(async move |this, cx| {
            let diff = diff_receiver.await;
            this.update(cx, |this, cx| {
                let is_still_selected = this
                    .selected_entry_idx
                    .and_then(|idx| this.graph_data.commits.get(idx))
                    .is_some_and(|commit| commit.data.sha == row_sha);
                if !is_still_selected
                    || this.active_comparison != comparison
                    || this.repo_id != repository_id
                    || this.log_source != log_source
                {
                    return;
                }

                match diff {
                    Ok(diff) => {
                        if let Some(path) = diff.history_path.as_ref() {
                            this.history_paths.insert(target, path.clone());
                        }
                        this.selected_commit_files = diff
                            .files
                            .iter()
                            .map(|file| ChangedFileEntry::from_commit_file(file, cx))
                            .collect();
                        this.selected_commit_diff_stats = Some(
                            this.selected_commit_files
                                .iter()
                                .filter_map(|file| file.diff_stats)
                                .fold((0, 0), |(added, removed), (file_added, file_removed)| {
                                    (added + file_added, removed + file_removed)
                                }),
                        );
                        this.selected_changed_file = preferred_changed_file(&diff, &log_source)
                            .or_else(|| {
                                comparison
                                    .and_then(|_| diff.files.first().map(|file| file.path.clone()))
                            });
                        this.pending_reveal_changed_file.set(true);
                        this.selected_commit_diff = Some(diff);
                        if this.selected_changed_file.is_some() {
                            this.queue_selected_commit_view(target, cx);
                        }
                    }
                    Err(error) => {
                        this.selected_commit_diff_error = Some(error.to_string().into());
                    }
                }
                cx.notify();
            })
            .ok();
        }));

        cx.emit(ItemEvent::Edit);
        cx.notify();
    }

    fn load_selected_commit_message(
        &mut self,
        cx: &mut Context<'_, Self>,
        sha: &Oid,
        repository: &Entity<Repository>,
    ) {
        if self
            .selected_commit_message
            .as_ref()
            .is_some_and(|old| old.sha == *sha)
        {
            return;
        }

        self._selected_commit_message_task = None;
        match repository.update(cx, |repo, cx| {
            repo.fetch_commit_data(*sha, true, cx).clone()
        }) {
            CommitDataState::Loaded(commit_data) => {
                self.set_selected_commit_message(cx, commit_data.sha, commit_data.message.clone());
            }
            CommitDataState::Loading(Some(receiver)) => {
                self._selected_commit_message_task = Some(cx.spawn(async move |this, cx| {
                    if let Ok(commit_data) = receiver.await {
                        this.update(cx, |this, cx| {
                            this.set_selected_commit_message(
                                cx,
                                commit_data.sha,
                                commit_data.message.clone(),
                            );
                        })
                        .log_err();
                    }
                }))
            }
            _ => {
                debug_panic!(
                    "Fetched commit data asynchronously, but was not given a listener or cached commit data."
                );
            }
        };
    }

    fn set_selected_commit_message(
        &mut self,
        cx: &mut Context<'_, GitGraphNext>,
        sha: Oid,
        message: SharedString,
    ) {
        let languages = self
            .workspace
            .read_with(cx, |workspace, cx| {
                workspace.project().read(cx).languages().clone()
            })
            .log_err();
        self.selected_commit_message = Some(DetailPanelCommitMessage {
            sha,
            message: cx.new(|cx| Markdown::new(message, languages, None, cx)),
            scroll_handle: ScrollHandle::new(),
        });
        self._selected_commit_message_task = None;
        cx.notify();
    }

    fn select_previous_match(&mut self, cx: &mut Context<Self>) {
        if self.search_state.matches.is_empty() {
            return;
        }

        let mut prev_selection = self.search_state.selected_index.unwrap_or_default();

        if prev_selection == 0 {
            prev_selection = self.search_state.matches.len() - 1;
        } else {
            prev_selection -= 1;
        }

        let Some(&oid) = self.search_state.matches.get_index(prev_selection) else {
            return;
        };

        self.search_state.selected_index = Some(prev_selection);
        self.select_commit_by_sha(oid, cx);
    }

    fn select_next_match(&mut self, cx: &mut Context<Self>) {
        if self.search_state.matches.is_empty() {
            return;
        }

        let mut next_selection = self
            .search_state
            .selected_index
            .map(|index| index + 1)
            .unwrap_or_default();

        if next_selection >= self.search_state.matches.len() {
            next_selection = 0;
        }

        let Some(&oid) = self.search_state.matches.get_index(next_selection) else {
            return;
        };

        self.search_state.selected_index = Some(next_selection);
        self.select_commit_by_sha(oid, cx);
    }

    fn set_log_source(&mut self, log_source: LogSource, cx: &mut Context<Self>) {
        if self.log_source == log_source {
            return;
        }

        self.clear_diff(cx);
        self.comparison = None;
        self.active_comparison = None;
        self.selected_entry_idx = None;
        self.selected_commit_files.clear();
        self.selected_commit_diff_stats = None;
        self.selected_commit_diff_error = None;
        self.selected_commit_diff = None;
        self.selected_commit_view = None;
        self.pending_commit_view = None;
        self.selected_changed_file = None;
        self.selected_commit_message = None;
        self._selected_commit_message_task = None;
        self._commit_diff_task = None;
        self.changed_files_expanded_dirs.clear();
        self.pending_select_sha = None;
        self.log_source = log_source;

        if self.column_visibility.cols() == TABLE_COLUMN_COUNT + 1
            && let Some(graph_column) = self.column_visibility.as_mut_slice().first_mut()
        {
            *graph_column = matches!(self.log_source, LogSource::Branch(_));
        }

        self.invalidate_state(cx);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn log_source_for_test(&self) -> &LogSource {
        &self.log_source
    }

    pub fn set_repo_id(&mut self, repo_id: RepositoryId, cx: &mut Context<Self>) {
        if repo_id != self.repo_id
            && self
                .git_store
                .read(cx)
                .repositories()
                .contains_key(&repo_id)
        {
            self.repo_id = repo_id;
            self.invalidate_state(cx);
        }
    }

    pub fn select_commit_by_sha(&mut self, sha: impl TryInto<Oid>, cx: &mut Context<Self>) {
        fn inner(this: &mut GitGraphNext, oid: Oid, cx: &mut Context<GitGraphNext>) {
            let Some(selected_repository) = this.get_repository(cx) else {
                return;
            };

            let Some(index) = selected_repository
                .read(cx)
                .get_graph_data(this.filtered_log_source(), this.log_order)
                .and_then(|data| data.commit_oid_to_index.get(&oid))
                .copied()
            else {
                this.pending_select_sha = Some(oid);
                return;
            };

            this.pending_select_sha = None;
            this.select_entry(index, ScrollStrategy::Center, cx);
        }

        if let Ok(oid) = sha.try_into() {
            inner(self, oid, cx);
        }
    }

    fn queue_selected_commit_view(&mut self, sha: Oid, cx: &mut Context<Self>) {
        let Some(path) = self.selected_changed_file.as_ref() else {
            return;
        };
        let Some(file) = self
            .selected_commit_diff
            .as_ref()
            .and_then(|diff| diff.files.iter().find(|file| &file.path == path))
        else {
            return;
        };

        self.selected_commit_view = None;
        self.pending_commit_view = Some((
            self.active_comparison.map(|(base, _)| base),
            sha,
            CommitDiff {
                files: vec![CommitFile {
                    path: file.path.clone(),
                    old_text: file.old_text.clone(),
                    new_text: file.new_text.clone(),
                    is_binary: file.is_binary,
                }],
                is_shallow_boundary: self
                    .selected_commit_diff
                    .as_ref()
                    .is_some_and(|diff| diff.is_shallow_boundary),
                history_path: None,
            },
        ));
        if let Some(view) = &self.diff_view {
            view.update(cx, |view, cx| view.clear(cx));
        }
    }

    fn select_changed_file(
        &mut self,
        repo_path: RepoPath,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selected_changed_file = Some(repo_path);
        if let Some(sha) = self.preview_sha() {
            self.queue_selected_commit_view(sha, cx);
        }
        cx.notify();
    }

    fn source_file_path(&self, path: &RepoPath, cx: &App) -> Option<ProjectPath> {
        let path = self
            .get_repository(cx)?
            .read(cx)
            .repo_path_to_project_path(path, cx)?;
        self.workspace
            .upgrade()?
            .read(cx)
            .project()
            .read(cx)
            .entry_for_path(&path, cx)?
            .is_file()
            .then_some(path)
    }

    fn open_source_file(&self, path: &RepoPath, window: &mut Window, cx: &mut App) {
        let Some(path) = self.source_file_path(path, cx) else {
            return;
        };
        self.workspace
            .update(cx, |workspace, cx| {
                let task = workspace.open_path(path, None, true, window, cx);
                workspace::notifications::NotifyTaskExt::detach_and_notify_err(
                    task,
                    self.workspace.clone(),
                    window,
                    cx,
                );
            })
            .log_err();
    }

    fn deploy_changed_path_context_menu(
        &mut self,
        path: RepoPath,
        is_directory: bool,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(sha) = self
            .selected_entry_idx
            .and_then(|index| self.graph_data.commits.get(index))
            .map(|commit| commit.data.sha)
        else {
            return;
        };
        let Some(repository) = self.get_repository(cx) else {
            return;
        };
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        if !is_directory {
            self.select_changed_file(path.clone(), window, cx);
        }
        let repository_id = self.repo_id;
        let project = workspace.read(cx).project().clone();
        let project_path = repository.read(cx).repo_path_to_project_path(&path, cx);
        let entry_id = project_path.as_ref().and_then(|path| {
            project
                .read(cx)
                .entry_for_path(path, cx)
                .and_then(|entry| (entry.is_dir() == is_directory).then_some(entry.id))
        });
        let absolute_path = repository
            .read(cx)
            .repo_path_to_abs_path(&path)
            .to_string_lossy()
            .into_owned();
        let relative_path = path.as_unix_str().to_owned();
        let graph = cx.weak_entity();
        let context_menu = ContextMenu::build(window, cx, |menu, _, _| {
            let mut menu = menu.context(self.focus_handle.clone());
            if is_directory {
                let expanded = self
                    .changed_files_expanded_dirs
                    .get(&path)
                    .copied()
                    .unwrap_or(true);
                for (label, expanded, recursive) in [
                    (
                        if expanded {
                            "Collapse Folder"
                        } else {
                            "Expand Folder"
                        },
                        !expanded,
                        false,
                    ),
                    ("Expand Recursively", true, true),
                    ("Collapse Recursively", false, true),
                ] {
                    let graph = graph.clone();
                    let path = path.clone();
                    menu = menu.entry(label, None, move |_, cx| {
                        graph
                            .update(cx, |graph, cx| {
                                if graph.repo_id != repository_id
                                    || !graph
                                        .selected_entry_idx
                                        .and_then(|index| graph.graph_data.commits.get(index))
                                        .is_some_and(|commit| commit.data.sha == sha)
                                {
                                    return;
                                }
                                set_changed_directory_expanded(
                                    &graph.selected_commit_files,
                                    &mut graph.changed_files_expanded_dirs,
                                    &path,
                                    expanded,
                                    recursive,
                                );
                                cx.notify();
                            })
                            .log_err();
                    });
                }
                menu = menu.separator();
            }
            menu = menu.item(
                ui::ContextMenuEntry::new("Reveal In Project Panel")
                    .disabled(entry_id.is_none())
                    .handler(move |_, cx| {
                        if let Some(entry_id) = entry_id {
                            project.update(cx, |_, cx| {
                                cx.emit(project::Event::RevealInProjectPanel(entry_id));
                            });
                        }
                    }),
            );
            if !is_directory {
                menu = menu.item(
                    ui::ContextMenuEntry::new("Open Source File")
                        .disabled(entry_id.is_none())
                        .handler({
                            let graph = graph.clone();
                            let path = path.clone();
                            move |window, cx| {
                                graph
                                    .update(cx, |graph, cx| {
                                        graph.open_source_file(&path, window, cx)
                                    })
                                    .log_err();
                            }
                        }),
                );
            }
            if !is_directory {
                menu = menu.entry("View File History", None, {
                    let workspace = workspace.downgrade();
                    let git_store = self.git_store.clone();
                    let path = path.clone();
                    move |window, cx| {
                        workspace
                            .update(cx, |workspace, cx| {
                                open_or_reuse_graph_next(
                                    workspace,
                                    repository_id,
                                    git_store.clone(),
                                    LogSource::Path(path.clone()),
                                    Some(sha.to_string()),
                                    window,
                                    cx,
                                );
                            })
                            .log_err();
                    }
                });
            }
            menu = menu
                .separator()
                .entry("Copy Path", None, move |_, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(absolute_path.clone()));
                })
                .entry("Copy Relative Path", None, move |_, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(relative_path.clone()));
                });
            if is_directory {
                let paths = changed_paths_in_directory(&self.selected_commit_files, &path)
                    .iter()
                    .map(|path| path.as_unix_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                menu = menu.entry("Copy Changed File Paths", None, move |_, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(paths.clone()));
                });
            }
            menu
        });
        self.set_context_menu(context_menu, position, None, window, cx);
    }

    fn toggle_showing_all_diff_lines(&mut self, cx: &mut Context<Self>) {
        self.showing_all_diff_lines = !self.showing_all_diff_lines;
        if let Some(view) = &self.diff_view {
            view.update(cx, |view, cx| {
                view.set_showing_all_lines(self.showing_all_diff_lines, cx)
            });
        }
        cx.notify();
    }

    fn open_focused_commit_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(index) = self.focused_entry_index() {
            self.open_commit_view(index, window, cx);
        }
    }

    fn open_selected_commit_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_comparison.is_some() {
            return;
        }
        let Some(selected_entry_index) = self.selected_entry_idx else {
            return;
        };

        self.open_commit_view(selected_entry_index, window, cx);
    }

    fn open_commit_view(
        &mut self,
        entry_index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(commit_entry) = self.graph_data.commits.get(entry_index) else {
            return;
        };

        let Some(repository) = self.get_repository(cx) else {
            return;
        };

        CommitView::open(
            commit_entry.data.sha.to_string(),
            repository.downgrade(),
            self.workspace.clone(),
            Default::default(),
            window,
            cx,
        );
    }

    fn selected_commit_shas(&self) -> Vec<Oid> {
        if self.commit_selection.commits.len() <= 1 {
            return self.commit_selection.commits.iter().copied().collect();
        }
        self.graph_data
            .commits
            .iter()
            .filter(|commit| self.commit_selection.commits.contains(&commit.data.sha))
            .map(|commit| commit.data.sha)
            .collect()
    }

    fn selected_entry_indices(&self) -> collections::HashSet<usize> {
        if self.commit_selection.commits.len() <= 1 {
            let indices: collections::HashSet<usize> = self
                .selected_entry_idx
                .into_iter()
                .filter(|index| {
                    self.graph_data.commits.get(*index).is_some_and(|commit| {
                        self.commit_selection.commits.contains(&commit.data.sha)
                    })
                })
                .collect();
            // A single selection may differ from the commit currently previewed.
            if !indices.is_empty() || self.commit_selection.commits.is_empty() {
                return indices;
            }
        }
        self.graph_data
            .commits
            .iter()
            .enumerate()
            .filter_map(|(index, commit)| {
                self.commit_selection
                    .commits
                    .contains(&commit.data.sha)
                    .then_some(index)
            })
            .collect()
    }

    fn focused_entry_index(&self) -> Option<usize> {
        self.commit_selection
            .focused
            .and_then(|sha| {
                self.graph_data
                    .commits
                    .iter()
                    .position(|commit| commit.data.sha == sha)
            })
            .or(self.selected_entry_idx)
    }

    fn copy_commits(&mut self, shas: Vec<Oid>, format: CommitCopyFormat, cx: &mut Context<Self>) {
        self._copy_commits_task = None;
        if shas.is_empty() {
            return;
        }
        let format_entry: fn(&git::repository::CommitData) -> String = match format {
            CommitCopyFormat::Sha => {
                let text = shas
                    .iter()
                    .map(Oid::display_short)
                    .collect::<Vec<_>>()
                    .join("\n");
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                return;
            }
            CommitCopyFormat::ShaAndSubject => {
                |data| format!("{} {}", data.sha.display_short(), data.subject)
            }
            CommitCopyFormat::Message => |data| data.message.to_string(),
        };
        let Some(repository) = self.get_repository(cx) else {
            return;
        };
        let requests = repository.update(cx, |repository, cx| {
            shas.into_iter()
                .map(|sha| (sha, repository.fetch_commit_data(sha, true, cx).clone()))
                .collect::<Vec<_>>()
        });
        self._copy_commits_task = Some(cx.spawn(async move |this, cx| {
            let result: anyhow::Result<String> = async {
                let mut entries = Vec::with_capacity(requests.len());
                for (sha, state) in requests {
                    let data = match state {
                        CommitDataState::Loaded(data) => data,
                        CommitDataState::Loading(Some(receiver)) => {
                            receiver.await.map_err(|error| {
                                anyhow::anyhow!("Failed to load commit {sha}: {error}")
                            })?
                        }
                        CommitDataState::Loading(None) => {
                            anyhow::bail!("Failed to load commit {sha}")
                        }
                    };
                    anyhow::ensure!(data.sha == sha, "Unexpected data for commit {sha}");
                    entries.push(format_entry(&data));
                }
                Ok(entries.join("\n"))
            }
            .await;
            this.update(cx, |this, cx| match result {
                Ok(text) => cx.write_to_clipboard(ClipboardItem::new_string(text)),
                Err(error) => {
                    if let Some(workspace) = this.workspace.upgrade() {
                        git_ui_core::notifications::show_error_toast(
                            workspace,
                            "copy commits",
                            error,
                            cx,
                        );
                    } else {
                        log::error!("Failed to copy commits: {error:#}");
                    }
                }
            })
            .log_err();
        }));
    }

    fn copy_selected_commit_sha(
        &mut self,
        _: &CopyCommitSha,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.copy_commits(self.selected_commit_shas(), CommitCopyFormat::Sha, cx);
    }

    fn copy_commit_tag(&mut self, entry_index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(commit) = self.graph_data.commits.get(entry_index) else {
            return;
        };

        let tag_names = commit
            .data
            .tag_names()
            .into_iter()
            .map(|tag_name| SharedString::from(tag_name.to_string()))
            .collect::<Vec<_>>();

        match tag_names.as_slice() {
            [] => {}
            [tag_name] => cx.write_to_clipboard(ClipboardItem::new_string(tag_name.to_string())),
            _ => {
                self.workspace
                    .update(cx, |workspace, cx| {
                        workspace.toggle_modal(window, cx, |window, cx| {
                            CommitTagPicker::new(tag_names, window, cx)
                        });
                    })
                    .ok();
            }
        }
    }

    fn copy_selected_commit_tag(
        &mut self,
        _: &CopyCommitTag,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let index = if self.diff_is_focused(window, cx) {
            self.selected_entry_idx
        } else {
            self.focused_entry_index()
        };
        if let Some(index) = index {
            self.copy_commit_tag(index, window, cx);
        }
    }

    fn compare_with_branch(&self, base: Oid, window: &mut Window, cx: &mut Context<Self>) {
        let Some(repository) = self.get_repository(cx) else {
            return;
        };
        let repository_id = self.repo_id;
        let graph = cx.weak_entity();
        let workspace = self.workspace.clone();
        let on_select: crate::branch_picker::SelectBranchCallback =
            Arc::new(move |branch, _, cx| {
                graph
                    .update(cx, |graph, cx| {
                        if graph.repo_id != repository_id || graph.selected_commit_shas() != [base]
                        {
                            return;
                        }
                        let Some(index) = graph
                            .graph_data
                            .commits
                            .iter()
                            .position(|commit| commit.data.sha == base)
                        else {
                            return;
                        };
                        let Some(target) = branch
                            .most_recent_commit
                            .as_ref()
                            .and_then(|commit| commit.sha.parse::<Oid>().ok())
                        else {
                            if let Some(workspace) = graph.workspace.upgrade() {
                                git_ui_core::notifications::show_error_toast(
                                    workspace,
                                    "compare with branch",
                                    anyhow::anyhow!("No commit found for {}", branch.name()),
                                    cx,
                                );
                            }
                            return;
                        };
                        graph.preview_entry(
                            index,
                            ScrollStrategy::Nearest,
                            CommitPreview::CompareToBranch {
                                name: branch.name().to_owned().into(),
                                target,
                            },
                            cx,
                        );
                    })
                    .log_err();
            });
        window.defer(cx, move |window, cx| {
            workspace
                .update(cx, |workspace, cx| {
                    let handle = cx.weak_entity();
                    workspace.toggle_modal(window, cx, |window, cx| {
                        crate::branch_picker::select_modal(
                            handle,
                            Some(repository),
                            None,
                            on_select,
                            window,
                            cx,
                        )
                    });
                })
                .log_err();
        });
    }

    fn deploy_entry_context_menu(
        &mut self,
        position: Point<Pixels>,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(sha) = self
            .graph_data
            .commits
            .get(index)
            .map(|commit| commit.data.sha)
        else {
            return;
        };
        self._copy_commits_task = None;
        if !self.commit_selection.commits.contains(&sha) {
            self.commit_selection.select(sha);
            self.comparison = None;
        }
        let shas = self.selected_commit_shas();
        let repository_id = self.repo_id;
        let graph = cx.weak_entity();
        let context_menu = ContextMenu::build(window, cx, |menu, _, _| {
            let mut menu = menu.context(self.focus_handle.clone());
            let copy = |format| {
                let graph = graph.clone();
                let shas = shas.clone();
                move |_: &mut Window, cx: &mut App| {
                    graph
                        .update(cx, |graph, cx| {
                            if graph.repo_id != repository_id {
                                return;
                            }
                            let selected = graph.selected_commit_shas();
                            if selected == shas {
                                graph.copy_commits(selected, format, cx);
                            }
                        })
                        .log_err();
                }
            };
            if shas.len() == 1 {
                return menu
                    .entry("View Diff", Some(OpenCommitView.boxed_clone()), {
                        let graph = graph.clone();
                        move |window, cx| {
                            graph
                                .update(cx, |graph, cx| {
                                    if graph.repo_id == repository_id
                                        && graph
                                            .graph_data
                                            .commits
                                            .get(index)
                                            .is_some_and(|commit| commit.data.sha == sha)
                                    {
                                        graph.open_commit_view(index, window, cx);
                                    }
                                })
                                .log_err();
                        }
                    })
                    .entry(
                        "Copy SHA",
                        Some(CopyCommitSha.boxed_clone()),
                        copy(CommitCopyFormat::Sha),
                    )
                    .entry("Copy Message", None, copy(CommitCopyFormat::Message))
                    .separator()
                    .entry("Compare with Branch...", None, move |window, cx| {
                        graph
                            .update(cx, |graph, cx| {
                                if graph.repo_id == repository_id
                                    && graph.selected_commit_shas() == [sha]
                                {
                                    graph.compare_with_branch(sha, window, cx);
                                }
                            })
                            .log_err();
                    });
            }
            if let Some((base, target)) = self.comparison {
                for (label, from, to) in [
                    ("Compare Base <-> Target", base, target),
                    ("Compare Target <-> Base", target, base),
                ] {
                    let graph = graph.clone();
                    menu = menu.entry(label, None, move |_, cx| {
                        graph
                            .update(cx, |graph, cx| {
                                if graph.repo_id == repository_id
                                    && graph.comparison == Some((base, target))
                                    && let Some(index) = graph
                                        .graph_data
                                        .commits
                                        .iter()
                                        .position(|commit| commit.data.sha == to)
                                {
                                    graph.preview_entry(
                                        index,
                                        ScrollStrategy::Nearest,
                                        CommitPreview::CompareFrom(from),
                                        cx,
                                    );
                                }
                            })
                            .log_err();
                    });
                }
                menu = menu.separator();
            }
            menu.entry(
                "Copy SHAs",
                Some(CopyCommitSha.boxed_clone()),
                copy(CommitCopyFormat::Sha),
            )
            .entry(
                "Copy SHAs and Titles",
                None,
                copy(CommitCopyFormat::ShaAndSubject),
            )
        });
        self.set_context_menu(context_menu, position, Some(index), window, cx);
    }

    fn set_context_menu(
        &mut self,
        context_menu: Entity<ContextMenu>,
        position: Point<Pixels>,
        target_entry_index: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&context_menu.focus_handle(cx), cx);

        let subscription = cx.subscribe_in(
            &context_menu,
            window,
            |this, _, _: &DismissEvent, window, cx| {
                if this.context_menu.as_ref().is_some_and(|context_menu| {
                    context_menu
                        .menu
                        .focus_handle(cx)
                        .contains_focused(window, cx)
                }) {
                    cx.focus_self(window);
                }
                this.context_menu.take();
                cx.notify();
            },
        );
        self.context_menu = Some(GitGraphContextMenu {
            menu: context_menu,
            position,
            target_entry_index,
            _subscription: subscription,
        });
        cx.notify();
    }

    fn toggle_column_visibility(&mut self, col_idx: usize, cx: &mut Context<Self>) {
        if col_idx == 0 && matches!(self.log_source, LogSource::Branch(_)) {
            return;
        }
        if let Some(slot) = self.column_visibility.as_mut_slice().get_mut(col_idx) {
            *slot = !*slot;
            // Column visibility is persisted per item, so schedule a workspace serialization.
            cx.emit(ItemEvent::Edit);
        }
    }

    fn deploy_header_context_menu(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_path_history = matches!(self.log_source, LogSource::Path(_));
        let is_branch_filtered = matches!(self.log_source, LogSource::Branch(_));
        let columns: &[&str] = if is_path_history {
            &["Description", "Date", "Author", "Commit"]
        } else {
            &["Graph", "Description", "Date", "Author", "Commit"]
        };

        let filter = self.column_visibility.clone();
        let visible_count = filter
            .as_slice()
            .iter()
            .filter(|filtered| !**filtered)
            .count();

        let focus_handle = self.focus_handle.clone();
        let git_graph = cx.entity();
        let context_menu = ContextMenu::build(window, cx, |mut context_menu, _window, _cx| {
            context_menu = context_menu.context(focus_handle).header("Columns");
            for (col_idx, label) in columns.iter().enumerate() {
                let is_visible = !filter.get(col_idx).copied().unwrap_or(false);
                // Disable hiding the last remaining visible column and showing the graph while
                // a branch filter is active.
                let can_toggle =
                    (!is_visible || visible_count > 1) && !(is_branch_filtered && col_idx == 0);
                let git_graph = git_graph.clone();
                context_menu = context_menu.toggleable_entry_disabled_when(
                    label.to_string(),
                    is_visible,
                    !can_toggle,
                    IconPosition::End,
                    None,
                    move |_window, cx| {
                        git_graph.update(cx, |this, cx| {
                            this.toggle_column_visibility(col_idx, cx);
                            cx.notify();
                        });
                    },
                );
            }
            context_menu
        });

        self.set_context_menu(context_menu, position, None, window, cx);
    }

    fn render_branch_filter(&self, cx: &mut Context<Self>) -> AnyElement {
        if matches!(self.log_source, LogSource::Path(_)) {
            return Empty.into_any_element();
        }

        let repository = self.get_repository(cx);
        let selected_branch = match &self.log_source {
            LogSource::Branch(branch) => Some(branch.clone()),
            _ => None,
        };
        let label = selected_branch
            .as_ref()
            .and_then(|selected| {
                repository.as_ref().and_then(|repository| {
                    if selected.as_ref() == "HEAD" {
                        let repository = repository.read(cx);
                        return Some(match &repository.branch {
                            Some(branch) => format!("Current · {}", branch.name()).into(),
                            None => repository.head_commit.as_ref().map_or_else(
                                || "Current · HEAD".into(),
                                |commit| {
                                    format!(
                                        "Current · {}",
                                        commit
                                            .sha
                                            .chars()
                                            .take(git::SHORT_SHA_LENGTH)
                                            .collect::<String>()
                                    )
                                    .into()
                                },
                            ),
                        });
                    }
                    repository
                        .read(cx)
                        .branch_list
                        .iter()
                        .find(|branch| branch.ref_name == *selected)
                        .map(|branch| SharedString::from(branch.name().to_string()))
                })
            })
            .or_else(|| {
                selected_branch.as_ref().map(|branch| {
                    if branch.as_ref() == "HEAD"
                        && let Some(commit) = repository
                            .as_ref()
                            .and_then(|repository| repository.read(cx).head_commit.as_ref())
                    {
                        return format!(
                            "HEAD · {}",
                            commit
                                .sha
                                .chars()
                                .take(git::SHORT_SHA_LENGTH)
                                .collect::<String>()
                        )
                        .into();
                    }
                    SharedString::from(
                        branch
                            .strip_prefix("refs/heads/")
                            .or_else(|| branch.strip_prefix("refs/remotes/"))
                            .unwrap_or(branch)
                            .to_string(),
                    )
                })
            })
            .unwrap_or_else(|| "All Branches".into());
        let workspace = self.workspace.clone();
        let graph = cx.weak_entity();
        let selected_source = self.log_source.clone();

        h_flex()
            .gap_0p5()
            .child(
                ui::PopoverMenu::new("git-graph-branch-filter")
                    .menu(move |window, cx| {
                        let graph = graph.clone();
                        let on_select = std::sync::Arc::new(
                            move |source: LogSource, _window: &mut Window, cx: &mut App| {
                                graph
                                    .update(cx, |graph, cx| graph.set_log_source(source, cx))
                                    .log_err();
                            },
                        );
                        Some(crate::branch_picker::select_log_source_popover(
                            workspace.clone(),
                            repository.clone(),
                            selected_source.clone(),
                            on_select,
                            window,
                            cx,
                        ))
                    })
                    .trigger_with_tooltip(
                        Button::new("git-graph-branch-filter-trigger", label)
                            .start_icon(
                                Icon::new(IconName::GitBranch)
                                    .size(IconSize::Small)
                                    .color(Color::Muted),
                            )
                            .end_icon(
                                Icon::new(IconName::ChevronDown)
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted),
                            ),
                        Tooltip::text("Filter Commits by Branch"),
                    ),
            )
            .into_any_element()
    }

    fn render_author_filter(&self, cx: &mut Context<Self>) -> AnyElement {
        let graph = cx.weak_entity();
        let query = self.author_filter.clone().unwrap_or_default();
        let label: SharedString = self.author_filter.as_ref().map_or_else(
            || "All Authors".into(),
            |query| format!("Author: {query}").into(),
        );
        div()
            .max_w(rems(16.))
            .debug_selector(|| "git-graph-author-filter".into())
            .child(
                ui::PopoverMenu::new("git-graph-author-filter-menu")
                    .menu(move |window, cx| {
                        let picker = cx.new(|cx| {
                            Picker::uniform_list(
                                AuthorFilterDelegate {
                                    graph: graph.clone(),
                                    query: query.clone(),
                                    selected_index: 0,
                                },
                                window,
                                cx,
                            )
                            .initial_width(rems(24.))
                            .popover()
                            .reopenable(false, cx)
                        });
                        picker.update(cx, |picker, cx| {
                            picker.set_query(&query, window, cx);
                            picker.select_query(window, cx);
                        });
                        Some(picker)
                    })
                    .trigger_with_tooltip(
                        Button::new("git-graph-author-filter-trigger", label)
                            .start_icon(
                                Icon::new(IconName::Person)
                                    .size(IconSize::Small)
                                    .color(Color::Muted),
                            )
                            .truncate(true)
                            .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall)),
                        Tooltip::text("Filter by Author Name or Email (Case Insensitive)"),
                    ),
            )
            .into_any_element()
    }

    fn render_search_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let branch_filter = self.render_branch_filter(cx);
        let author_filter = self.render_author_filter(cx);
        let stash_count = self
            .get_repository(cx)
            .map(|repository| repository.read(cx).cached_stash().entries.len());
        let color = cx.theme().colors();
        let query_focus_handle = self
            .search_state
            .editor
            .focus_handle(cx)
            .tab_index(1)
            .tab_stop(true);

        h_flex()
            .key_context("GitGraphSearchBar")
            .tab_index(1)
            .tab_group()
            .tab_stop(false)
            .w_full()
            .p_1p5()
            .gap_1p5()
            .border_b_1()
            .border_color(color.border_variant)
            .child(branch_filter)
            .child(author_filter)
            .when(self.commit_selection.commits.len() > 1, |this| {
                this.child(
                    Label::new(format!(
                        "{} commits selected",
                        self.commit_selection.commits.len()
                    ))
                    .size(LabelSize::Small)
                    .color(Color::Accent),
                )
            })
            .child(
                Button::new(
                    "git-graph-view-stashes",
                    format!("Stashes ({})", stash_count.unwrap_or(0)),
                )
                .start_icon(
                    Icon::new(IconName::BoxOpen)
                        .size(IconSize::Small)
                        .color(Color::Muted),
                )
                .disabled(stash_count.is_none())
                .tooltip(Tooltip::text("View Stashes"))
                .on_click(cx.listener(|this, _, window, cx| {
                    if let Some(repository) = this.get_repository(cx) {
                        this.workspace
                            .update(cx, |workspace, cx| {
                                crate::stash_picker::open_for_viewing(
                                    workspace, repository, window, cx,
                                );
                            })
                            .log_err();
                    }
                })),
            )
            .child(
                h_flex()
                    .h_8()
                    .flex_1()
                    .min_w_0()
                    .px_1p5()
                    .gap_1()
                    .track_focus(&query_focus_handle)
                    .border_1()
                    .border_color(color.border_variant)
                    .rounded_md()
                    .bg(color.toolbar_background)
                    .on_action(cx.listener(Self::confirm_search))
                    .on_action(
                        cx.listener(|this, _: &editor::actions::Cancel, window, cx| {
                            this.focus_handle.focus(window, cx);
                        }),
                    )
                    .child(self.search_state.editor.clone())
                    .child({
                        let focus_handle = query_focus_handle.clone();
                        IconButton::new("git-graph-search-case-sensitive", IconName::CaseSensitive)
                            .shape(ui::IconButtonShape::Square)
                            .toggle_state(self.search_state.case_sensitive)
                            .on_click({
                                let focus_handle = query_focus_handle.clone();
                                move |_, window, cx| {
                                    if !focus_handle.is_focused(window) {
                                        window.focus(&focus_handle, cx);
                                    }
                                    window.dispatch_action(ToggleCaseSensitive.boxed_clone(), cx);
                                }
                            })
                            .tooltip(move |_window, cx| {
                                Tooltip::for_action_in(
                                    "Match Case Sensitivity",
                                    &ToggleCaseSensitive,
                                    &focus_handle,
                                    cx,
                                )
                            })
                    }),
            )
            .child(
                h_flex()
                    .min_w_64()
                    .gap_1()
                    .child({
                        let focus_handle = self.focus_handle.clone();
                        IconButton::new("git-graph-search-prev", IconName::ChevronLeft)
                            .shape(ui::IconButtonShape::Square)
                            .icon_size(IconSize::Small)
                            .tooltip(move |_, cx| {
                                Tooltip::for_action_in(
                                    "Select Previous Match",
                                    &SelectPreviousMatch,
                                    &focus_handle,
                                    cx,
                                )
                            })
                            .map(|this| {
                                if self.search_state.matches.is_empty() {
                                    this.disabled(true)
                                } else {
                                    this.disabled(false).on_click(cx.listener(|this, _, _, cx| {
                                        this.select_previous_match(cx);
                                    }))
                                }
                            })
                    })
                    .child({
                        let focus_handle = self.focus_handle.clone();
                        IconButton::new("git-graph-search-next", IconName::ChevronRight)
                            .shape(ui::IconButtonShape::Square)
                            .icon_size(IconSize::Small)
                            .tooltip(move |_, cx| {
                                Tooltip::for_action_in(
                                    "Select Next Match",
                                    &SelectNextMatch,
                                    &focus_handle,
                                    cx,
                                )
                            })
                            .map(|this| {
                                if self.search_state.matches.is_empty() {
                                    this.disabled(true)
                                } else {
                                    this.disabled(false).on_click(cx.listener(|this, _, _, cx| {
                                        this.select_next_match(cx);
                                    }))
                                }
                            })
                    })
                    .child(
                        h_flex()
                            .gap_1p5()
                            .child(
                                Label::new(format!(
                                    "{}/{}",
                                    self.search_state
                                        .selected_index
                                        .map(|index| index + 1)
                                        .unwrap_or(0),
                                    self.search_state.matches.len()
                                ))
                                .size(LabelSize::Small)
                                .when(self.search_state.matches.is_empty(), |this| {
                                    this.color(Color::Disabled)
                                }),
                            )
                            .when(
                                matches!(
                                    &self.search_state.state,
                                    QueryState::Confirmed((_, task)) if !task.is_ready()
                                ),
                                |this| {
                                    this.child(
                                        Icon::new(IconName::ArrowCircle)
                                            .color(Color::Accent)
                                            .size(IconSize::Small)
                                            .with_rotate_animation(2)
                                            .into_any_element(),
                                    )
                                },
                            ),
                    ),
            )
    }

    fn render_loading_spinner(&self, cx: &App) -> AnyElement {
        let rems = TextSize::Large.rems(cx);
        Icon::new(IconName::LoadCircle)
            .size(IconSize::Custom(rems))
            .color(Color::Accent)
            .with_rotate_animation(3)
            .into_any_element()
    }

    fn initialize_pending_commit_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((base, sha, diff)) = self.pending_commit_view.take() else {
            return;
        };
        if self.preview_sha() != Some(sha) || self.active_comparison != base.map(|base| (base, sha))
        {
            return;
        }

        let Some(repository) = self.get_repository(cx) else {
            return;
        };
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let project = workspace.read(cx).project().clone();
        let Some(diff_view) = self.diff_view.clone() else {
            return;
        };
        diff_view.update(cx, |view, cx| {
            view.load(
                sha,
                diff,
                self.showing_all_diff_lines,
                repository,
                project,
                window,
                cx,
            );
        });
        self.selected_commit_view = Some(diff_view);
    }

    fn render_commit_detail_panel(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Some(preview_sha) = self.preview_sha() else {
            return Empty.into_any_element();
        };

        let Some(repository) = self.get_repository(cx) else {
            return Empty.into_any_element();
        };

        let data = repository.update(cx, |repository, cx| {
            repository.fetch_commit_data(preview_sha, false, cx).clone()
        });

        let selection_matches_detail = match self.active_comparison {
            Some((base, _)) if self.comparison_branch.is_some() => {
                self.commit_selection.commits.len() == 1
                    && self.commit_selection.commits.contains(&base)
            }
            Some((base, target)) => {
                self.commit_selection.commits.len() == 2
                    && self.commit_selection.commits.contains(&base)
                    && self.commit_selection.commits.contains(&target)
            }
            None => {
                self.commit_selection.commits.len() == 1
                    && self.commit_selection.commits.contains(&preview_sha)
            }
        };
        let full_sha: SharedString = preview_sha.to_string().into();

        let (author_name, author_email, commit_timestamp) = match &data {
            CommitDataState::Loaded(data) => (
                data.author_name.clone(),
                data.author_email.clone(),
                Some(data.commit_timestamp),
            ),
            CommitDataState::Loading(_) => ("Loading…".into(), "".into(), None),
        };

        let date_string = commit_timestamp
            .and_then(|ts| OffsetDateTime::from_unix_timestamp(ts).ok())
            .map(|datetime| {
                let local_offset = UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC);
                let local_datetime = datetime.to_offset(local_offset);
                let format = time::format_description::parse(
                    "[month repr:short] [day], [year] [hour]:[minute]:[second]",
                )
                .ok();
                format
                    .and_then(|f| local_datetime.format(&f).ok())
                    .unwrap_or_default()
            })
            .unwrap_or_default();

        let remote = repository.update(cx, |repo, cx| {
            let remote_url = repo.default_remote_url()?;
            let provider_registry = GitHostingProviderRegistry::default_global(cx);
            let (provider, parsed) = parse_git_remote_url(provider_registry, &remote_url)?;
            Some(GitRemote {
                host: provider,
                owner: parsed.owner.into(),
                repo: parsed.repo.into(),
            })
        });

        let avatar = {
            let author_email_for_avatar = if author_email.is_empty() {
                None
            } else {
                Some(author_email.clone())
            };

            CommitAvatar::new(&full_sha, author_email_for_avatar, remote.as_ref())
                .size(px(32.))
                .render(window, cx)
        };

        let changed_files_count = self.selected_commit_files.len();

        let (total_lines_added, total_lines_removed) =
            self.selected_commit_diff_stats.unwrap_or((0, 0));

        let mut changed_file_entries = self.selected_commit_files.clone();
        if !self.changed_files_view_mode.is_tree() {
            changed_file_entries.sort_by_key(|file| match file.status {
                FileStatus::Tracked(TrackedStatus {
                    index_status: StatusCode::Added,
                    ..
                }) => 0,
                FileStatus::Tracked(TrackedStatus {
                    index_status: StatusCode::Deleted,
                    ..
                }) => 2,
                _ => 1,
            });
        }
        let changed_file_entries = Rc::new(changed_file_entries);
        let is_tree_view = self.changed_files_view_mode.is_tree();
        let tree = if is_tree_view {
            build_changed_file_tree(
                changed_file_entries.as_ref().clone(),
                &self.changed_files_expanded_dirs,
            )
        } else {
            ChangedFileTree::default()
        };
        let tree_entries = Rc::new(tree.entries);

        if self.pending_reveal_changed_file.replace(false) {
            let selected_index = self.selected_changed_file.as_ref().and_then(|path| {
                if self.changed_files_view_mode.is_tree() {
                    tree_entries.iter().position(|entry| {
                        matches!(entry, ChangedFileTreeEntry::File(file) if &file.entry.repo_path == path)
                    })
                } else {
                    changed_file_entries.iter().position(|file| &file.repo_path == path)
                }
            });
            if let Some(index) = selected_index {
                let sticky_rows = tree_entries
                    .get(index)
                    .map_or(0, ChangedFileTreeEntry::depth);
                self.changed_files_scroll_handle.scroll_to_item_with_offset(
                    index,
                    ScrollStrategy::Nearest,
                    sticky_rows,
                );
            }
        }

        let author_email_button = (!author_email.is_empty()).then(|| {
            let copied_state: Entity<CopiedState> =
                window.use_keyed_state("author-email-copy", cx, CopiedState::new);
            let tooltip_label = if copied_state.read(cx).is_copied() {
                "Email Copied!"
            } else {
                "Copy Email"
            };
            let tooltip_email = author_email.clone();
            Button::new("author-email-copy", format!("({author_email})"))
                .label_size(LabelSize::Small)
                .truncate(true)
                .color(Color::Muted)
                .tooltip(move |_, cx| {
                    Tooltip::with_meta(tooltip_label, None, tooltip_email.clone(), cx)
                })
                .on_click(move |_, _, cx| {
                    copied_state.update(cx, |state, cx| {
                        state.mark_copied();
                        cx.notify();
                    });
                    cx.write_to_clipboard(ClipboardItem::new_string(author_email.to_string()));
                    let state_id = copied_state.entity_id();
                    cx.spawn(async move |cx| {
                        cx.background_executor().timer(COPIED_STATE_DURATION).await;
                        cx.update(|cx| cx.notify(state_id))
                    })
                    .detach();
                })
        });

        let view_toggle = IconButton::new("toggle-changed-files-view", IconName::ListTree)
            .icon_size(IconSize::Small)
            .toggle_state(is_tree_view)
            .tooltip({
                let tooltip = if is_tree_view {
                    "Show Flat View"
                } else {
                    "Show Tree View"
                };
                move |_, cx| Tooltip::for_action(tooltip, &ToggleChangedFilesView, cx)
            })
            .on_click(cx.listener(|this, _, _window, cx| {
                this.changed_files_view_mode = this.changed_files_view_mode.toggled();
                this.changed_files_scroll_handle
                    .scroll_to_item(0, ScrollStrategy::Top);
                cx.notify();
            }));

        let tree_controls = is_tree_view.then(|| {
            let expand = IconButton::new("expand-all-changed-files", IconName::ExpandVertical)
                .icon_size(IconSize::Small)
                .tooltip(Tooltip::text("Expand All"))
                .disabled(!tree.can_expand)
                .on_click(cx.listener(|this, _, _, cx| this.expand_all_changed_directories(cx)));
            let collapse = IconButton::new("collapse-all-changed-files", IconName::FoldVertical)
                .icon_size(IconSize::Small)
                .tooltip(Tooltip::text("Collapse All"))
                .disabled(!tree.can_collapse)
                .on_click(cx.listener(|this, _, _, cx| this.collapse_all_changed_directories(cx)));
            [expand, collapse]
        });

        v_flex()
            .min_w(px(240.))
            .min_h_0()
            .h_full()
            .bg(cx.theme().colors().editor_background)
            .flex_basis(DefiniteLength::Fraction(
                self.detail_content_split_state
                    .read(cx)
                    .visible_left_ratio(),
            ))
            .child(
                v_flex()
                    .relative()
                    .w_full()
                    .p_2()
                    .gap_2()
                    .when(!selection_matches_detail, |this| {
                        this.child(
                            Label::new("Selection does not automatically change the diff")
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                    })
                    .children(
                        (!selection_matches_detail && self.active_comparison.is_none()).then(
                            || {
                                Label::new(format!(
                                    "Showing commit {}",
                                    preview_sha.display_short()
                                ))
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                            },
                        ),
                    )
                    .children(self.active_comparison.map(|(base, target)| {
                        v_flex()
                            .pr_6()
                            .child(Label::new("Comparing snapshots").color(Color::Accent))
                            .child(Label::new(format!(
                                "{} → {}",
                                base.display_short(),
                                target.display_short()
                            )))
                            .child(
                                Label::new(self.comparison_branch.as_ref().map_or_else(
                                    || SharedString::from("Target commit"),
                                    |name| format!("Target branch: {name}").into(),
                                ))
                                .truncate()
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                            )
                    }))
                    .child(
                        div().absolute().top_2().right_2().child(
                            IconButton::new("close-detail", IconName::Close)
                                .icon_size(IconSize::Small)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.clear_diff(cx);
                                    this.commit_selection = CommitSelection::default();
                                    this.comparison = None;
                                    this.active_comparison = None;
                                    this.selected_entry_idx = None;
                                    this.selected_commit_files.clear();
                                    this.selected_commit_diff_stats = None;
                                    this.selected_commit_diff_error = None;
                                    this.selected_commit_diff = None;
                                    this.selected_commit_view = None;
                                    this.pending_commit_view = None;
                                    this.selected_changed_file = None;
                                    this.selected_commit_message = None;
                                    this._selected_commit_message_task = None;
                                    this.changed_files_expanded_dirs.clear();
                                    this._commit_diff_task = None;
                                    cx.notify();
                                })),
                        ),
                    )
                    .child(
                        h_flex().py_1().pr_6().w_full().gap_2().child(avatar).child(
                            v_flex()
                                .min_w_0()
                                .child(
                                    h_flex()
                                        .min_w_0()
                                        .gap_1()
                                        .child(Label::new(author_name).truncate())
                                        .children(author_email_button),
                                )
                                .child(
                                    Label::new(date_string)
                                        .color(Color::Muted)
                                        .size(LabelSize::Small),
                                ),
                        ),
                    ),
            )
            .child(Divider::horizontal())
            .child(self.render_commit_message(window, cx))
            .child(Divider::horizontal())
            .child(
                v_flex()
                    .min_w_0()
                    .flex_1()
                    .overflow_hidden()
                    .child(
                        h_flex()
                            .p_2()
                            .pr_3()
                            .pb_1()
                            .gap_1()
                            .w_full()
                            .when(is_tree_view, |header| header.flex_wrap())
                            .justify_between()
                            .child(
                                h_flex()
                                    .gap_1()
                                    .child(
                                        Label::new(format!(
                                            "{} Changed {}",
                                            changed_files_count,
                                            if changed_files_count == 1 {
                                                "File"
                                            } else {
                                                "Files"
                                            }
                                        ))
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                    )
                                    .child(Divider::vertical())
                                    .child(view_toggle)
                                    .children(tree_controls.into_iter().flatten()),
                            )
                            .child(DiffStat::new(
                                "commit-diff-stat",
                                total_lines_added,
                                total_lines_removed,
                            )),
                    )
                    .child(
                        div()
                            .id("changed-files-container")
                            .flex_1()
                            .min_h_0()
                            .child({
                                let flat_entries = changed_file_entries;

                                let entry_count = if is_tree_view {
                                    tree_entries.len()
                                } else {
                                    flat_entries.len()
                                };
                                let commit_sha = full_sha.clone();
                                let repository = repository.downgrade();
                                let workspace = self.workspace.clone();
                                let git_graph = cx.weak_entity();
                                let selected_changed_file = self.selected_changed_file.clone();
                                let indent_tree_entries = tree_entries.clone();
                                let sticky_tree_entries = tree_entries.clone();

                                uniform_list(
                                    "changed-files-list",
                                    entry_count,
                                    move |range, _window, cx| {
                                        range
                                            .map(|ix| {
                                                if is_tree_view {
                                                    match &tree_entries[ix] {
                                                        ChangedFileTreeEntry::Directory(entry) => {
                                                            entry.render(ix, git_graph.clone(), cx)
                                                        }
                                                        ChangedFileTreeEntry::File(entry) => {
                                                            entry.entry.render(
                                                                ix,
                                                                entry.depth,
                                                                None,
                                                                commit_sha.clone(),
                                                                repository.clone(),
                                                                workspace.clone(),
                                                                git_graph.clone(),
                                                                selected_changed_file.as_ref()
                                                                    == Some(&entry.entry.repo_path),
                                                                cx,
                                                            )
                                                        }
                                                    }
                                                } else {
                                                    let directory_label = (!flat_entries[ix]
                                                        .dir_path
                                                        .is_empty())
                                                    .then(|| flat_entries[ix].dir_path.clone());
                                                    flat_entries[ix].render(
                                                        ix,
                                                        0,
                                                        directory_label,
                                                        commit_sha.clone(),
                                                        repository.clone(),
                                                        workspace.clone(),
                                                        git_graph.clone(),
                                                        selected_changed_file.as_ref()
                                                            == Some(&flat_entries[ix].repo_path),
                                                        cx,
                                                    )
                                                }
                                            })
                                            .collect()
                                    },
                                )
                                .when(is_tree_view, |list| {
                                    list.with_decoration(
                                        ui::indent_guides(
                                            px(TREE_INDENT),
                                            IndentGuideColors::panel(cx),
                                        )
                                        .with_left_offset(
                                            ui::LIST_ITEM_INDENT_GUIDE_LEFT_OFFSET - px(2.),
                                        )
                                        .with_compute_indents_fn(
                                            cx.entity(),
                                            move |_, range, _window, _cx| {
                                                range
                                                    .map(|ix| match indent_tree_entries.get(ix) {
                                                        Some(ChangedFileTreeEntry::Directory(
                                                            entry,
                                                        )) => entry.depth,
                                                        Some(ChangedFileTreeEntry::File(entry)) => {
                                                            entry.depth
                                                        }
                                                        None => 0,
                                                    })
                                                    .collect()
                                            },
                                        ),
                                    )
                                })
                                .when(is_tree_view, |list| {
                                    let candidates = sticky_tree_entries.clone();
                                    let parents = changed_file_parent_indices(&sticky_tree_entries);
                                    list.with_decoration(
                                        ui::sticky_items(
                                            cx.entity(),
                                            move |_, range, _, _| {
                                                range
                                                    .filter_map(|index| {
                                                        candidates.get(index).map(|entry| {
                                                            ChangedFileStickyCandidate {
                                                                index,
                                                                depth: entry.depth(),
                                                            }
                                                        })
                                                    })
                                                    .collect()
                                            },
                                            move |_, candidate, _, cx| {
                                                changed_file_ancestor_indices(
                                                    &parents,
                                                    candidate.index,
                                                )
                                                .into_iter()
                                                .enumerate()
                                                .filter_map(|(sticky_index, index)| {
                                                    match sticky_tree_entries.get(index)? {
                                                        ChangedFileTreeEntry::Directory(entry) => {
                                                            Some(entry.render_with_sticky_index(
                                                                index,
                                                                Some(sticky_index),
                                                                cx.weak_entity(),
                                                                cx,
                                                            ))
                                                        }
                                                        ChangedFileTreeEntry::File(_) => None,
                                                    }
                                                })
                                                .collect()
                                            },
                                        )
                                        .with_decoration(
                                            ui::indent_guides(
                                                px(TREE_INDENT),
                                                IndentGuideColors::panel(cx),
                                            )
                                            .with_left_offset(
                                                ui::LIST_ITEM_INDENT_GUIDE_LEFT_OFFSET - px(2.),
                                            ),
                                        ),
                                    )
                                })
                                .size_full()
                                .track_scroll(&self.changed_files_scroll_handle)
                            })
                            .vertical_scrollbar_for(&self.changed_files_scroll_handle, window, cx),
                    ),
            )
            .child(Divider::horizontal())
            .child(
                h_flex().p_1p5().w_full().child(
                    Button::new("view-commit", "View Commit")
                        .disabled(self.active_comparison.is_some())
                        .full_width()
                        .start_icon(
                            Icon::new(IconName::GitCommit)
                                .size(IconSize::Small)
                                .color(Color::Muted),
                        )
                        .style(ButtonStyle::OutlinedGhost)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_selected_commit_view(window, cx);
                        })),
                ),
            )
            .into_any_element()
    }

    fn render_graph_canvas(
        &self,
        window: &Window,
        cx: &mut Context<GitGraphNext>,
    ) -> impl IntoElement {
        let row_height = Self::row_height(window, cx);
        let visible_row_count = self.visible_row_count(window, cx);
        let table_state = self.table_interaction_state.read(cx);
        let viewport_height = table_state
            .scroll_handle
            .0
            .borrow()
            .last_item_size
            .map(|size| size.item.height)
            .unwrap_or(window.viewport_size().height);
        let loaded_commit_count = self.graph_data.commits.len();

        let content_height = row_height * loaded_commit_count;
        let max_scroll = (content_height - viewport_height).max(px(0.));
        let scroll_offset_y = (-table_state.scroll_offset().y).clamp(px(0.), max_scroll);

        let first_visible_row = (scroll_offset_y / row_height).floor() as usize;
        let vertical_scroll_offset = scroll_offset_y - (first_visible_row as f32 * row_height);

        let graph_viewport_width = self.graph_viewport_width(window, cx);
        let graph_width = if self.graph_canvas_content_width() > graph_viewport_width {
            self.graph_canvas_content_width()
        } else {
            graph_viewport_width
        };
        let last_visible_row = first_visible_row + visible_row_count + 1;

        let viewport_range = first_visible_row.min(loaded_commit_count.saturating_sub(1))
            ..(last_visible_row).min(loaded_commit_count);
        let rows = self.graph_data.commits[viewport_range.clone()].to_vec();
        let commit_lines: Vec<_> = self
            .graph_data
            .lines
            .iter()
            .filter(|line| {
                line.full_interval.start <= viewport_range.end
                    && line.full_interval.end >= viewport_range.start
            })
            .cloned()
            .collect();

        let mut lines: BTreeMap<usize, Vec<_>> = BTreeMap::new();

        let hovered_entry_idx = self.hovered_entry_idx;
        let selected_indices = self.selected_entry_indices();
        let context_menu_target_index = self
            .context_menu
            .as_ref()
            .and_then(|menu| menu.target_entry_index);
        let is_focused = self.focus_handle.is_focused(window);
        let graph_canvas_bounds = self.graph_canvas_bounds.clone();

        gpui::canvas(
            move |_bounds, _window, _cx| {},
            move |bounds: Bounds<Pixels>, _: (), window: &mut Window, cx: &mut App| {
                graph_canvas_bounds.set(Some(bounds));

                window.paint_layer(|window| {
                    let accent_colors = cx.theme().accents();

                    let hover_bg = cx.theme().colors().element_hover.opacity(0.6);
                    let selected_bg = if is_focused {
                        cx.theme().colors().element_selected
                    } else {
                        cx.theme().colors().element_hover
                    };

                    for visible_row_idx in 0..rows.len() {
                        let absolute_row_idx = first_visible_row + visible_row_idx;
                        let is_hovered = hovered_entry_idx == Some(absolute_row_idx);
                        let is_selected = selected_indices.contains(&absolute_row_idx);
                        let is_context_menu_target =
                            context_menu_target_index == Some(absolute_row_idx);

                        if is_hovered || is_selected || is_context_menu_target {
                            let row_y = bounds.origin.y + visible_row_idx as f32 * row_height
                                - vertical_scroll_offset;

                            let row_bounds = Bounds::new(
                                point(bounds.origin.x, row_y),
                                gpui::Size {
                                    width: bounds.size.width,
                                    height: row_height,
                                },
                            );

                            let bg_color = if is_selected || is_context_menu_target {
                                selected_bg
                            } else {
                                hover_bg
                            };
                            window.paint_quad(gpui::fill(row_bounds, bg_color));
                        }
                    }

                    for (row_idx, row) in rows.into_iter().enumerate() {
                        let row_color = accent_colors.color_for_index(row.color_idx as u32);
                        let row_y_center =
                            bounds.origin.y + row_idx as f32 * row_height + row_height / 2.0
                                - vertical_scroll_offset;

                        let commit_x = lane_center_x(bounds, row.lane as f32);

                        draw_commit_circle(commit_x, row_y_center, row_color, window);
                    }

                    for line in commit_lines {
                        let Some((start_segment_idx, start_column)) =
                            line.get_first_visible_segment_idx(first_visible_row)
                        else {
                            continue;
                        };

                        let line_x = lane_center_x(bounds, start_column as f32);

                        let start_row = line.full_interval.start as i32 - first_visible_row as i32;

                        let from_y =
                            bounds.origin.y + start_row as f32 * row_height + row_height / 2.0
                                - vertical_scroll_offset
                                + COMMIT_CIRCLE_RADIUS;

                        let mut current_row = from_y;
                        let mut current_column = line_x;

                        let mut builder = PathBuilder::stroke(LINE_WIDTH);
                        builder.move_to(point(line_x, from_y));

                        let segments = &line.segments[start_segment_idx..];
                        let desired_curve_height = row_height / 3.0;
                        let desired_curve_width = LANE_WIDTH / 3.0;

                        for (segment_idx, segment) in segments.iter().enumerate() {
                            let is_last = segment_idx + 1 == segments.len();

                            match segment {
                                CommitLineSegment::Straight { to_row } => {
                                    let mut dest_row = to_row_center(
                                        to_row - first_visible_row,
                                        row_height,
                                        vertical_scroll_offset,
                                        bounds,
                                    );
                                    if is_last {
                                        dest_row -= COMMIT_CIRCLE_RADIUS;
                                    }

                                    let dest_point = point(current_column, dest_row);

                                    current_row = dest_point.y;
                                    builder.line_to(dest_point);
                                    builder.move_to(dest_point);
                                }
                                CommitLineSegment::Curve {
                                    to_column,
                                    on_row,
                                    curve_kind,
                                } => {
                                    let mut to_column = lane_center_x(bounds, *to_column as f32);

                                    let mut to_row = to_row_center(
                                        *on_row - first_visible_row,
                                        row_height,
                                        vertical_scroll_offset,
                                        bounds,
                                    );

                                    // This means that this branch was a checkout
                                    let going_right = to_column > current_column;
                                    let column_shift = if going_right {
                                        COMMIT_CIRCLE_RADIUS + COMMIT_CIRCLE_STROKE_WIDTH
                                    } else {
                                        -COMMIT_CIRCLE_RADIUS - COMMIT_CIRCLE_STROKE_WIDTH
                                    };

                                    match curve_kind {
                                        CurveKind::Checkout => {
                                            if is_last {
                                                to_column -= column_shift;
                                            }

                                            let available_curve_width =
                                                (to_column - current_column).abs();
                                            let available_curve_height =
                                                (to_row - current_row).abs();
                                            let curve_width =
                                                desired_curve_width.min(available_curve_width);
                                            let curve_height =
                                                desired_curve_height.min(available_curve_height);
                                            let signed_curve_width = if going_right {
                                                curve_width
                                            } else {
                                                -curve_width
                                            };
                                            let curve_start =
                                                point(current_column, to_row - curve_height);
                                            let curve_end =
                                                point(current_column + signed_curve_width, to_row);
                                            let curve_control = point(current_column, to_row);

                                            builder.move_to(point(current_column, current_row));
                                            builder.line_to(curve_start);
                                            builder.move_to(curve_start);
                                            builder.curve_to(curve_end, curve_control);
                                            builder.move_to(curve_end);
                                            builder.line_to(point(to_column, to_row));
                                        }
                                        CurveKind::Merge => {
                                            if is_last {
                                                to_row -= COMMIT_CIRCLE_RADIUS;
                                            }

                                            let merge_start = point(
                                                current_column + column_shift,
                                                current_row - COMMIT_CIRCLE_RADIUS,
                                            );
                                            let available_curve_width =
                                                (to_column - merge_start.x).abs();
                                            let available_curve_height =
                                                (to_row - merge_start.y).abs();
                                            let curve_width =
                                                desired_curve_width.min(available_curve_width);
                                            let curve_height =
                                                desired_curve_height.min(available_curve_height);
                                            let signed_curve_width = if going_right {
                                                curve_width
                                            } else {
                                                -curve_width
                                            };
                                            let curve_start = point(
                                                to_column - signed_curve_width,
                                                merge_start.y,
                                            );
                                            let curve_end =
                                                point(to_column, merge_start.y + curve_height);
                                            let curve_control = point(to_column, merge_start.y);

                                            builder.move_to(merge_start);
                                            builder.line_to(curve_start);
                                            builder.move_to(curve_start);
                                            builder.curve_to(curve_end, curve_control);
                                            builder.move_to(curve_end);
                                            builder.line_to(point(to_column, to_row));
                                        }
                                    }
                                    current_row = to_row;
                                    current_column = to_column;
                                    builder.move_to(point(current_column, current_row));
                                }
                            }
                        }

                        builder.close();
                        lines.entry(line.color_idx).or_default().push(builder);
                    }

                    for (color_idx, builders) in lines {
                        let line_color = accent_colors.color_for_index(color_idx as u32);

                        for builder in builders {
                            if let Ok(path) = builder.build() {
                                // we paint each color on it's own layer to stop overlapping lines
                                // of different colors changing the color of a line
                                window.paint_layer(|window| {
                                    window.paint_path(path, line_color);
                                });
                            }
                        }
                    }
                })
            },
        )
        .w(graph_width)
        .h_full()
    }

    fn row_at_position(
        &self,
        position_y: Pixels,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<usize> {
        let canvas_bounds = self.graph_canvas_bounds.get()?;
        let table_state = self.table_interaction_state.read(cx);
        let scroll_offset_y = -table_state.scroll_offset().y;

        let local_y = position_y - canvas_bounds.origin.y;

        if local_y >= px(0.) && local_y < canvas_bounds.size.height {
            let absolute_y = local_y + scroll_offset_y;
            let row_height = Self::row_height(window, cx);
            let absolute_row = (absolute_y / row_height).floor() as usize;

            if absolute_row < self.graph_data.commits.len() {
                return Some(absolute_row);
            }
        }

        None
    }

    fn handle_graph_mouse_move(
        &mut self,
        event: &gpui::MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(row) = self.row_at_position(event.position.y, window, cx) {
            if self.hovered_entry_idx != Some(row) {
                self.hovered_entry_idx = Some(row);
                cx.notify();
            }
        } else if self.hovered_entry_idx.is_some() {
            self.hovered_entry_idx = None;
            cx.notify();
        }
    }

    #[cfg(test)]
    fn comparison_indices(&self) -> [Option<usize>; 2] {
        self.comparison.map_or([None, None], |(base, target)| {
            [base, target].map(|sha| {
                self.graph_data
                    .commits
                    .iter()
                    .position(|commit| commit.data.sha == sha)
            })
        })
    }

    fn handle_entry_click(
        &mut self,
        entry_idx: usize,
        event: &ClickEvent,
        scroll_strategy: ScrollStrategy,
        focus_handle: Option<&FocusHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Right-clicks open the context menu, not the details panel.
        if event.is_right_click() {
            return;
        }

        focus_handle.unwrap_or(&self.focus_handle).focus(window, cx);

        let modifiers = event.modifiers();
        if modifiers.control || modifiers.platform || modifiers.shift {
            let Some(target) = self
                .graph_data
                .commits
                .get(entry_idx)
                .map(|commit| commit.data.sha)
            else {
                return;
            };
            if modifiers.shift {
                let commits = self
                    .graph_data
                    .commits
                    .iter()
                    .map(|commit| commit.data.sha)
                    .collect::<Vec<_>>();
                self.commit_selection.select_range(target, &commits);
            } else {
                self.commit_selection.toggle(target);
            }
            self.comparison = self.commit_selection.comparison();
            self.context_menu = None;
            cx.notify();
            return;
        }
        self.select_entry(entry_idx, scroll_strategy, cx);

        if event.click_count() >= 2 {
            self.open_commit_view(entry_idx, window, cx);
        }
    }

    fn handle_graph_click(
        &mut self,
        event: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(row) = self.row_at_position(event.position().y, window, cx) {
            self.handle_entry_click(row, event, ScrollStrategy::Nearest, None, window, cx);
        }
    }

    fn handle_entry_secondary_mouse_down(
        &mut self,
        entry_idx: usize,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.deploy_entry_context_menu(event.position, entry_idx, window, cx);
        cx.stop_propagation();
    }

    fn handle_graph_secondary_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(row) = self.row_at_position(event.position.y, window, cx) else {
            return;
        };

        self.handle_entry_secondary_mouse_down(row, event, window, cx);
    }

    fn handle_graph_scroll(
        &mut self,
        event: &gpui::ScrollEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let line_height = window.line_height();
        let delta = event.delta.pixel_delta(line_height);

        let table_state = self.table_interaction_state.read(cx);
        let current_offset = table_state.scroll_offset();

        let viewport_height = table_state.scroll_handle.viewport().size.height;

        let commit_count = match self.graph_data.max_commit_count {
            AllCommitCount::Loading(count) => count,
            AllCommitCount::FullyLoaded(count) => count,
            AllCommitCount::NotLoaded => self.graph_data.commits.len(),
        };
        let content_height = Self::row_height(window, cx) * commit_count;
        let max_vertical_scroll = (viewport_height - content_height).min(px(0.));

        let new_y = (current_offset.y + delta.y).clamp(max_vertical_scroll, px(0.));
        let new_offset = Point::new(current_offset.x, new_y);

        if new_offset != current_offset {
            table_state.set_scroll_offset(new_offset);
            cx.notify();
        }
    }

    fn commit_count_and_loading_state(&mut self, cx: &mut Context<Self>) -> (usize, bool) {
        match self.graph_data.max_commit_count {
            AllCommitCount::FullyLoaded(count) => (count, false),
            AllCommitCount::Loading(count) => {
                let is_loading = self
                    .get_repository(cx)
                    .map(|repository| {
                        repository.update(cx, |repository, cx| {
                            repository
                                .graph_data(self.filtered_log_source(), self.log_order, 0..0, cx)
                                .is_loading
                        })
                    })
                    .unwrap_or(false);

                (count, is_loading)
            }
            AllCommitCount::NotLoaded => {
                let (commit_count, is_loading) = if let Some(repository) = self.get_repository(cx) {
                    repository.update(cx, |repository, cx| {
                        // Start loading the graph data if we haven't started already
                        let GraphDataResponse {
                            commits,
                            is_loading,
                            error: _,
                        } = repository.graph_data(
                            self.filtered_log_source(),
                            self.log_order,
                            0..usize::MAX,
                            cx,
                        );
                        self.graph_data.add_commits(commits);
                        (commits.len(), is_loading)
                    })
                } else {
                    (0, false)
                };

                (commit_count, is_loading)
            }
        }
    }

    fn render_graph_detail_resize_handle(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .id("git-graph-detail-resize-container")
            .relative()
            .w_full()
            .flex_shrink_0()
            .h(px(1.))
            .bg(cx.theme().colors().border_variant)
            .child(
                div()
                    .id("git-graph-detail-resize-handle")
                    .debug_selector(|| "git-graph-detail-resize-handle".into())
                    .absolute()
                    .top(px(-RESIZE_HANDLE_WIDTH / 2.0))
                    .w_full()
                    .h(px(RESIZE_HANDLE_WIDTH))
                    .cursor_row_resize()
                    .block_mouse_except_scroll()
                    .on_click(cx.listener(|this, event: &ClickEvent, _window, cx| {
                        if event.click_count() >= 2 {
                            this.graph_detail_split_state.update(cx, |state, cx| {
                                state.on_double_click(cx);
                            });
                            cx.emit(ItemEvent::Edit);
                            cx.notify();
                        }
                        cx.stop_propagation();
                    }))
                    .on_drag(DraggedGraphDetailSplitHandle, |_, _, _, cx| {
                        cx.new(|_| gpui::Empty)
                    }),
            )
            .into_any_element()
    }

    fn render_detail_content_resize_handle(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .id("git-graph-detail-content-resize-container")
            .relative()
            .h_full()
            .flex_shrink_0()
            .w(px(1.))
            .bg(cx.theme().colors().border_variant)
            .child(
                div()
                    .id("git-graph-detail-content-resize-handle")
                    .absolute()
                    .left(px(-RESIZE_HANDLE_WIDTH / 2.0))
                    .w(px(RESIZE_HANDLE_WIDTH))
                    .h_full()
                    .cursor_col_resize()
                    .block_mouse_except_scroll()
                    .on_click(cx.listener(|this, event: &ClickEvent, _window, cx| {
                        if event.click_count() >= 2 {
                            this.detail_content_split_state.update(cx, |state, _| {
                                state.on_double_click();
                            });
                            cx.emit(ItemEvent::Edit);
                            cx.notify();
                        }
                        cx.stop_propagation();
                    }))
                    .on_drag(DraggedDetailContentSplitHandle, |_, _, _, cx| {
                        cx.new(|_| gpui::Empty)
                    }),
            )
            .into_any_element()
    }

    fn render_commit_diff_panel(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let error = self.selected_commit_diff_error.clone().or_else(|| {
            self.selected_commit_view
                .as_ref()
                .and_then(|diff_view| diff_view.read(cx).load_error())
        });
        let editor = self
            .selected_commit_view
            .as_ref()
            .filter(|_| error.is_none())
            .map(|diff_view| diff_view.read(cx).editor());
        let has_no_changes = self.selected_commit_diff.is_some()
            && self.selected_commit_files.is_empty()
            && error.is_none();
        let selected_file = self.selected_changed_file.as_ref().and_then(|path| {
            self.selected_commit_files
                .iter()
                .find(|entry| &entry.repo_path == path)
                .cloned()
        });
        let search = self.diff_search.as_ref().filter(|_| {
            editor.is_some()
                && selected_file
                    .as_ref()
                    .is_some_and(|file| file.diff_stats.is_some())
        });
        let can_open_file = selected_file
            .as_ref()
            .is_some_and(|file| self.source_file_path(&file.repo_path, cx).is_some());
        let selected_file_heading = if let Some(file) = selected_file {
            let path: SharedString = file.repo_path.as_unix_str().to_string().into();
            let tooltip_path = path.clone();
            h_flex()
                .id("git-graph-selected-file-heading")
                .min_w_0()
                .flex_1()
                .gap_1()
                .child(git_status_icon(file.status))
                .child(Label::new(path).size(LabelSize::Small).truncate())
                .tooltip(move |_, cx| {
                    Tooltip::with_meta("Current File", None, tooltip_path.clone(), cx)
                })
                .into_any_element()
        } else {
            Label::new("Changes")
                .size(LabelSize::Small)
                .into_any_element()
        };
        let (excerpt_icon, excerpt_tooltip) = if self.showing_all_diff_lines {
            (IconName::ChevronDownUp, "Show Changes Only")
        } else {
            (IconName::ChevronUpDown, "Show All Lines")
        };

        v_flex()
            .when_some(search, |panel, search| DiffSearch::bind(panel, search, window))
            .min_w_0()
            .min_h_0()
            .h_full()
            .flex_basis(DefiniteLength::Fraction(
                self.detail_content_split_state.read(cx).right_ratio(),
            ))
            .child(
                h_flex()
                    .id("git-graph-diff-header")
                    .overflow_x_scroll()
                    .h(px(34.))
                    .debug_selector(|| "git-graph-diff-header".into())
                    .px_2()
                    .flex_shrink_0()
                    .justify_between()
                    .border_b_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(
                        div()
                            .min_w_48()
                            .flex_1()
                            .debug_selector(|| "git-graph-diff-path".into())
                            .child(selected_file_heading),
                    )
                    .children(search.cloned())
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_64()
                            .justify_end()
                            .debug_selector(|| "git-graph-diff-actions".into())
                            .gap_1()
                            .child(
                                IconButton::new("git-graph-find-in-diff", IconName::MagnifyingGlass)
                                    .icon_size(IconSize::Small)
                                    .disabled(search.is_none())
                                    .tooltip(Tooltip::text("Search in File"))
                                    .when_some(search, |button, search| {
                                        button.on_click(window.listener_for(search, |search, _, window, cx| search.open(window, cx)))
                                    }),
                            )
                            .child(
                                IconButton::new("git-graph-toggle-diff-excerpts", excerpt_icon)
                                    .icon_size(IconSize::Small)
                                    .disabled(editor.is_none())
                                    .tooltip(Tooltip::text(excerpt_tooltip))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_showing_all_diff_lines(cx);
                                    })),
                            )
                            .child(
                                IconButton::new("git-graph-previous-diff-hunk", IconName::ArrowUp)
                                    .icon_size(IconSize::Small)
                                    .disabled(editor.is_none())
                                    .tooltip(Tooltip::text("Go to Previous Hunk"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        if let Some(commit_view) =
                                            this.selected_commit_view.as_ref()
                                        {
                                            commit_view.update(cx, |commit_view, cx| {
                                                commit_view.go_to_previous_hunk(window, cx);
                                            });
                                        }
                                    })),
                            )
                            .child(
                                IconButton::new("git-graph-next-diff-hunk", IconName::ArrowDown)
                                    .icon_size(IconSize::Small)
                                    .disabled(editor.is_none())
                                    .tooltip(Tooltip::text("Go to Next Hunk"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        if let Some(commit_view) =
                                            this.selected_commit_view.as_ref()
                                        {
                                            commit_view.update(cx, |commit_view, cx| {
                                                commit_view.go_to_next_hunk(window, cx);
                                            });
                                        }
                                    })),
                            )
                            .child(
                                IconButton::new(
                                    "git-graph-toggle-diff-soft-wrap",
                                    IconName::TextWrap,
                                )
                                .icon_size(IconSize::Small)
                                .disabled(editor.is_none())
                                .tooltip(Tooltip::text("Toggle Soft Wrap"))
                                .on_click(cx.listener(
                                    |this, _, window, cx| {
                                        if let Some(commit_view) =
                                            this.selected_commit_view.as_ref()
                                        {
                                            commit_view.update(cx, |commit_view, cx| {
                                                commit_view.toggle_soft_wrap(window, cx);
                                            });
                                        }
                                    },
                                )),
                            )
                            .child(
                                IconButton::new("git-graph-open-file", IconName::File)
                                    .icon_size(IconSize::Small)
                                    .disabled(!can_open_file)
                                    .tooltip(Tooltip::text("Open File"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        if let Some(path) = &this.selected_changed_file {
                                            this.open_source_file(path, window, cx);
                                        }
                                    })),
                            )
                            .children(editor.clone().map(editor::DiffStyleControls::new))
                            .child(
                                IconButton::new("open-commit-in-tab", IconName::ArrowUpRight)
                                    .icon_size(IconSize::Small)
                                    .disabled(self.active_comparison.is_some())
                                    .tooltip(Tooltip::text("Open Commit in Tab"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_selected_commit_view(window, cx);
                                    })),
                            ),
                    ),
            )
            .child(div().flex_1().min_h_0().overflow_hidden().map(|this| {
                if let Some(editor) = editor {
                    this.child(editor)
                } else if let Some(error) = error {
                    this.child(
                        h_flex()
                            .size_full()
                            .justify_center()
                            .child(Label::new(error).color(Color::Error)),
                    )
                } else if has_no_changes {
                    this.child(
                        h_flex()
                            .size_full()
                            .justify_center()
                            .child(Label::new("No changes").color(Color::Muted)),
                    )
                } else if self.selected_commit_diff.is_some()
                    && self.selected_changed_file.is_none()
                {
                    this.child(
                        h_flex()
                            .size_full()
                            .justify_center()
                            .child(
                                Label::new("History file not found in this commit. Select a file to view changes.")
                                    .color(Color::Muted),
                            ),
                    )
                } else {
                    this.child(
                        h_flex()
                            .size_full()
                            .gap_1()
                            .justify_center()
                            .child(Label::new("Loading changes…").color(Color::Muted))
                            .child(self.render_loading_spinner(cx)),
                    )
                }
            }))
            .into_any_element()
    }

    fn render_commit_detail_content(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        h_flex()
            .size_full()
            .min_h_0()
            .on_drag_move::<DraggedDetailContentSplitHandle>(cx.listener(
                |this, event, window, cx| {
                    this.detail_content_split_state.update(cx, |state, cx| {
                        state.on_drag_move(event, window, cx);
                    });
                },
            ))
            .on_drop::<DraggedDetailContentSplitHandle>(cx.listener(|this, _event, _window, cx| {
                this.detail_content_split_state.update(cx, |state, _cx| {
                    state.commit_ratio();
                });
                cx.emit(ItemEvent::Edit);
                cx.notify();
            }))
            .child(self.render_commit_detail_panel(window, cx))
            .child(self.render_detail_content_resize_handle(cx))
            .child(self.render_commit_diff_panel(window, cx))
            .into_any_element()
    }

    fn render_commit_message(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Some(DetailPanelCommitMessage {
            sha,
            message,
            scroll_handle,
        }) = self.selected_commit_message.as_ref()
        else {
            return Empty.into_any_element();
        };

        let copy_sha = *sha;
        let full_sha: SharedString = sha.to_string().into();
        let copied_state: Entity<CopiedState> =
            window.use_keyed_state("sha-copy", cx, CopiedState::new);
        let is_copied = copied_state.read(cx).is_copied();
        let tooltip_label = if is_copied {
            "Commit SHA Copied!"
        } else {
            "Copy Commit SHA"
        };
        let sha_button = Button::new("sha-button", format!("({})", sha.display_short()))
            .label_size(LabelSize::Small)
            .truncate(true)
            .color(if is_copied {
                Color::Success
            } else {
                Color::Muted
            })
            .tooltip(move |_, cx| Tooltip::with_meta(tooltip_label, None, full_sha.clone(), cx))
            .on_click(move |_, _, cx| {
                copied_state.update(cx, |state, cx| {
                    state.mark_copied();
                    cx.notify();
                });
                cx.write_to_clipboard(ClipboardItem::new_string(copy_sha.to_string()));
                let state_id = copied_state.entity_id();
                cx.spawn(async move |cx| {
                    cx.background_executor().timer(COPIED_STATE_DURATION).await;
                    cx.update(|cx| cx.notify(state_id))
                })
                .detach();
            });

        let collapsed = self.commit_details_message_collapsed;
        let message_style = editor::hover_markdown_style(window, cx);
        let rem_size = window.rem_size();
        let line_height = message_style
            .base_text_style
            .line_height_in_pixels(rem_size);

        div()
            // Using grid over flexbox because the structure of this side
            // panel prvents taffy from calculating a concrete width correctly,
            // which causes problems with text reflow when using flexbox.
            // grid, on the other hand, doesn't appear to give taffy the same
            // problems.
            .w_full()
            .py_2()
            .pl_2()
            .grid()
            .grid_cols(1)
            .gap_1()
            .child(
                h_flex()
                    .w_full()
                    .gap_1()
                    .child(
                        div()
                            .debug_selector(|| "git-graph-message-toggle".into())
                            .child(
                                ui::Disclosure::new("toggle-commit-message", !collapsed).on_click(
                                    cx.listener(|this, _, _, cx| {
                                        this.commit_details_message_collapsed =
                                            !this.commit_details_message_collapsed;
                                        cx.notify();
                                    }),
                                ),
                            ),
                    )
                    .child(
                        Label::new("Message")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .debug_selector(|| "git-graph-message-sha".into())
                            .child(sha_button),
                    ),
            )
            .when(!collapsed, |this| {
                this.child(
                    div()
                        .relative()
                        .w_full()
                        .child(
                            div()
                                .id("commit-message")
                                .debug_selector(|| "git-graph-message-body".into())
                                .text_sm()
                                .w_full()
                                .max_h(line_height * 12.)
                                .overflow_y_scroll()
                                .track_scroll(scroll_handle)
                                .child(MarkdownElement::new(message.clone(), message_style)),
                        )
                        .vertical_scrollbar_for(scroll_handle, window, cx),
                )
            })
            .into_any_element()
    }
}

impl Render for GitGraphNext {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // This happens when we changed branches, we should refresh our search as well
        if let QueryState::Pending(query) = &mut self.search_state.state {
            let query = std::mem::take(query);
            self.search_state.state = QueryState::Empty;
            self.search(query, cx);
        }
        self.initialize_pending_commit_view(window, cx);
        let (commit_count, is_loading) = self.commit_count_and_loading_state(cx);

        let error = self.get_repository(cx).and_then(|repo| {
            repo.read(cx)
                .get_graph_data(self.filtered_log_source(), self.log_order)
                .and_then(|data| data.error.clone())
        });

        let content = if commit_count == 0 {
            let message = if let Some(error) = &error {
                format!("Error loading: {}", error)
            } else if is_loading {
                "Loading".to_string()
            } else {
                "No commits found".to_string()
            };
            let label = Label::new(message)
                .color(Color::Muted)
                .size(LabelSize::Large);

            h_flex()
                .size_full()
                .gap_1()
                .justify_center()
                .child(label)
                .when(is_loading && error.is_none(), |this| {
                    this.child(self.render_loading_spinner(cx))
                })
        } else {
            let is_path_history = matches!(self.log_source, LogSource::Path(_));
            let header_resize_info =
                HeaderResizeInfo::from_redistributable(&self.column_widths, cx);

            let column_filter = self.column_visibility.clone();

            // The graph column (index 0) only exists in the non-path-history layout and is
            // rendered as a separate canvas outside the table.
            let graph_visible =
                is_path_history || !column_filter.get(0usize).copied().unwrap_or(false);

            let table_offset = if is_path_history { 0 } else { 1 };
            let table_filter = column_filter
                .as_slice()
                .get(table_offset..table_offset + TABLE_COLUMN_COUNT)
                .map(|slice| TableRow::from_vec(slice.to_vec(), TABLE_COLUMN_COUNT))
                .unwrap_or_else(|| TableRow::from_element(false, TABLE_COLUMN_COUNT));
            let header_widths = redistribute_hidden_widths(
                &self.column_widths.read(cx).widths_to_render(),
                Some(&column_filter),
            );
            let header_context = TableRenderContext::for_column_widths(Some(header_widths), true)
                .with_column_filter(Some(column_filter));

            let [
                graph_fraction,
                description_fraction,
                date_fraction,
                author_fraction,
                commit_fraction,
            ] = self.preview_column_fractions(window, cx);
            let table_fraction =
                description_fraction + date_fraction + author_fraction + commit_fraction;
            let table_width_config = self.table_column_width_config(window, cx);

            let table_collapsed = table_fraction <= f32::EPSILON;
            let graph_content_width = self.graph_canvas_content_width();

            let has_detail = self.selected_entry_idx.is_some();
            let top_ratio = self.graph_detail_split_state.read(cx).visible_top_ratio();
            let bottom_ratio = self.graph_detail_split_state.read(cx).bottom_ratio();

            v_flex()
                .size_full()
                .debug_selector(|| "git-graph-detail-split".into())
                .on_drag_move::<DraggedGraphDetailSplitHandle>(cx.listener(
                    |this, event, window, cx| {
                        this.graph_detail_split_state.update(cx, |state, cx| {
                            state.on_drag_move(event, window, cx);
                        });
                    },
                ))
                .on_drop::<DraggedGraphDetailSplitHandle>(cx.listener(
                    |this, _event, _window, cx| {
                        this.graph_detail_split_state.update(cx, |state, cx| {
                            state.commit_ratio(cx);
                        });
                        cx.emit(ItemEvent::Edit);
                        cx.notify();
                    },
                ))
                .child(
                    v_flex()
                        .w_full()
                        .min_w_0()
                        .min_h_0()
                        .when(has_detail, |this| {
                            this.flex_basis(DefiniteLength::Fraction(top_ratio))
                        })
                        .when(!has_detail, |this| this.flex_1())
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .on_mouse_down(
                                    MouseButton::Right,
                                    cx.listener(|this, event: &MouseDownEvent, window, cx| {
                                        this.deploy_header_context_menu(event.position, window, cx);
                                        cx.stop_propagation();
                                    }),
                                )
                                .child(render_table_header(
                                    if !is_path_history {
                                        TableRow::from_vec(
                                            vec![
                                                Label::new("Graph")
                                                    .color(Color::Muted)
                                                    .truncate()
                                                    .into_any_element(),
                                                Label::new("Description")
                                                    .color(Color::Muted)
                                                    .into_any_element(),
                                                Label::new("Date")
                                                    .color(Color::Muted)
                                                    .into_any_element(),
                                                Label::new("Author")
                                                    .color(Color::Muted)
                                                    .into_any_element(),
                                                Label::new("Commit")
                                                    .color(Color::Muted)
                                                    .into_any_element(),
                                            ],
                                            5,
                                        )
                                    } else {
                                        TableRow::from_vec(
                                            vec![
                                                Label::new("Description")
                                                    .color(Color::Muted)
                                                    .into_any_element(),
                                                Label::new("Date")
                                                    .color(Color::Muted)
                                                    .into_any_element(),
                                                Label::new("Author")
                                                    .color(Color::Muted)
                                                    .into_any_element(),
                                                Label::new("Commit")
                                                    .color(Color::Muted)
                                                    .into_any_element(),
                                            ],
                                            4,
                                        )
                                    },
                                    header_context,
                                    Some(header_resize_info),
                                    Some(self.column_widths.entity_id()),
                                    cx,
                                )),
                        )
                        .child({
                            let row_height = Self::row_height(window, cx);
                            let selected_indices = self.selected_entry_indices();
                            let hovered_entry_idx = self.hovered_entry_idx;
                            let context_menu_target_index = self
                                .context_menu
                                .as_ref()
                                .and_then(|menu| menu.target_entry_index);
                            let weak_self = cx.weak_entity();
                            let focus_handle = self.focus_handle.clone();
                            let table_focus_handle =
                                self.table_interaction_state.read(cx).focus_handle.clone();

                            let graph_canvas = div()
                                .id("graph-canvas")
                                .debug_selector(|| "git-graph-commit-canvas".into())
                                .size_full()
                                .overflow_hidden()
                                .cursor_pointer()
                                .child(
                                    div()
                                        .size_full()
                                        .child(self.render_graph_canvas(window, cx)),
                                )
                                .on_scroll(cx.listener(Self::handle_graph_scroll))
                                .on_mouse_move(cx.listener(Self::handle_graph_mouse_move))
                                .on_click(cx.listener(Self::handle_graph_click))
                                .on_mouse_down(
                                    MouseButton::Right,
                                    cx.listener(Self::handle_graph_secondary_mouse_down),
                                )
                                .on_hover(cx.listener(|this, &is_hovered: &bool, _, cx| {
                                    if !is_hovered && this.hovered_entry_idx.is_some() {
                                        this.hovered_entry_idx = None;
                                        cx.notify();
                                    }
                                }));

                            let commits_table = Table::new(4)
                                .interactable(&self.table_interaction_state)
                                .hide_row_borders()
                                .hide_row_hover()
                                .width_config(table_width_config)
                                .column_filter(table_filter)
                                .map_row(move |(index, row), window, cx| {
                                    let is_selected = selected_indices.contains(&index);
                                    let is_hovered = hovered_entry_idx == Some(index);
                                    let is_context_menu_target =
                                        context_menu_target_index == Some(index);
                                    let table_focus_handle = table_focus_handle.clone();
                                    let is_focused = focus_handle.is_focused(window)
                                        || table_focus_handle.is_focused(window);
                                    let weak = weak_self.clone();
                                    let weak_for_hover = weak.clone();
                                    let weak_for_context_menu = weak.clone();

                                    let hover_bg = cx.theme().colors().element_hover.opacity(0.6);
                                    let selected_bg = if is_focused {
                                        cx.theme().colors().element_selected
                                    } else {
                                        cx.theme().colors().element_hover
                                    };

                                    row.h(row_height)
                                        .debug_selector(move || {
                                            format!("git-graph-commit-row-{index}")
                                        })
                                        .cursor_pointer()
                                        .when(is_selected || is_context_menu_target, |row| {
                                            row.bg(selected_bg)
                                        })
                                        .when(
                                            is_hovered && !is_selected && !is_context_menu_target,
                                            |row| row.bg(hover_bg),
                                        )
                                        .on_hover(move |&is_hovered, _, cx| {
                                            weak_for_hover
                                                .update(cx, |this, cx| {
                                                    if is_hovered {
                                                        if this.hovered_entry_idx != Some(index) {
                                                            this.hovered_entry_idx = Some(index);
                                                            cx.notify();
                                                        }
                                                    } else if this.hovered_entry_idx == Some(index)
                                                    {
                                                        this.hovered_entry_idx = None;
                                                        cx.notify();
                                                    }
                                                })
                                                .ok();
                                        })
                                        .on_click(move |event, window, cx| {
                                            weak.update(cx, |this, cx| {
                                                this.handle_entry_click(
                                                    index,
                                                    event,
                                                    ScrollStrategy::Center,
                                                    Some(&table_focus_handle),
                                                    window,
                                                    cx,
                                                );
                                            })
                                            .ok();
                                        })
                                        .on_mouse_down(
                                            MouseButton::Right,
                                            move |event: &MouseDownEvent, window, cx| {
                                                weak_for_context_menu
                                                    .update(cx, |this, cx| {
                                                        this.handle_entry_secondary_mouse_down(
                                                            index, event, window, cx,
                                                        );
                                                    })
                                                    .ok();
                                            },
                                        )
                                        .into_any_element()
                                })
                                .uniform_list(
                                    "git-graph-commits",
                                    commit_count,
                                    cx.processor(Self::render_table_rows),
                                );

                            bind_redistributable_columns(
                                div()
                                    .relative()
                                    .flex_1()
                                    .w_full()
                                    .overflow_hidden()
                                    .child(
                                        h_flex()
                                            .size_full()
                                            .when(!is_path_history && graph_visible, |this| {
                                                this.child(
                                                    div()
                                                        .map(|this| {
                                                            if table_collapsed {
                                                                this.w(graph_content_width)
                                                            } else {
                                                                this.w(DefiniteLength::Fraction(
                                                                    graph_fraction,
                                                                ))
                                                            }
                                                        })
                                                        .h_full()
                                                        .min_w_0()
                                                        .overflow_hidden()
                                                        .child(graph_canvas),
                                                )
                                            })
                                            .child(
                                                div()
                                                    .tab_index(2)
                                                    .tab_group()
                                                    .tab_stop(false)
                                                    .map(|this| {
                                                        if table_collapsed {
                                                            this.flex_1()
                                                        } else {
                                                            this.w(DefiniteLength::Fraction(
                                                                table_fraction,
                                                            ))
                                                        }
                                                    })
                                                    .h_full()
                                                    .min_w_0()
                                                    .child(commits_table),
                                            ),
                                    )
                                    .child(render_redistributable_columns_resize_handles(
                                        &self.column_widths,
                                        Some(&self.column_visibility),
                                        window,
                                        cx,
                                    )),
                                self.column_widths.clone(),
                                Some(self.column_visibility.clone()),
                            )
                        }),
                )
                .when(has_detail, |this| {
                    this.child(self.render_graph_detail_resize_handle(cx))
                        .child(
                            div()
                                .w_full()
                                .min_h_0()
                                .flex_basis(DefiniteLength::Fraction(bottom_ratio))
                                .child(self.render_commit_detail_content(window, cx)),
                        )
                })
        };

        div()
            .key_context("GitGraph")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .on_action(cx.listener(|this, _: &OpenCommitView, window, cx| {
                if this.diff_is_focused(window, cx) {
                    this.open_selected_commit_view(window, cx);
                } else {
                    this.open_focused_commit_view(window, cx);
                }
            }))
            .on_action(cx.listener(Self::copy_selected_commit_sha))
            .on_action(cx.listener(Self::copy_selected_commit_tag))
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(|this, _: &FocusSearch, window, cx| {
                this.search_state
                    .editor
                    .update(cx, |editor, cx| editor.focus_handle(cx).focus(window, cx));
                this.activate_search_editor_if_focused(window, cx);
            }))
            .on_action(cx.listener(Self::select_first))
            .on_action(cx.listener(Self::select_prev))
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_last))
            .on_action(cx.listener(Self::scroll_up))
            .on_action(cx.listener(Self::scroll_down))
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::toggle_changed_files_view))
            .on_action(cx.listener(Self::focus_next_tab_stop))
            .on_action(cx.listener(Self::focus_previous_tab_stop))
            .on_action(
                cx.listener(|this, _: &crate::git_graph::FocusNextTabStop, window, cx| {
                    window.focus_next(cx);
                    this.activate_search_editor_if_focused(window, cx);
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .on_action(cx.listener(
                |this, _: &crate::git_graph::FocusPreviousTabStop, window, cx| {
                    window.focus_prev(cx);
                    this.activate_search_editor_if_focused(window, cx);
                    cx.stop_propagation();
                    cx.notify();
                },
            ))
            .on_action(cx.listener(|this, _: &SelectNextMatch, window, cx| {
                if this.diff_is_focused(window, cx) {
                    cx.propagate();
                } else {
                    this.select_next_match(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SelectPreviousMatch, window, cx| {
                if this.diff_is_focused(window, cx) {
                    cx.propagate();
                } else {
                    this.select_previous_match(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleCaseSensitive, window, cx| {
                if this.diff_is_focused(window, cx) {
                    cx.propagate();
                    return;
                }
                this.search_state.case_sensitive = !this.search_state.case_sensitive;
                this.search_state.state.next_state();
                cx.emit(ItemEvent::Edit);
                cx.notify();
            }))
            .child(
                v_flex()
                    .size_full()
                    .child(self.render_search_bar(cx))
                    .child(div().flex_1().child(content)),
            )
            .children(self.context_menu.as_ref().map(|context_menu| {
                deferred(
                    anchored()
                        .position(context_menu.position)
                        .anchor(Anchor::TopLeft)
                        .child(context_menu.menu.clone()),
                )
                .with_priority(1)
            }))
            .on_action(cx.listener(|this, _: &buffer_search::Deploy, window, cx| {
                if this.diff_is_focused(window, cx) {
                    cx.propagate();
                } else {
                    window.dispatch_action(Box::new(FocusSearch), cx);
                    cx.stop_propagation();
                }
            }))
    }
}

impl EventEmitter<ItemEvent> for GitGraphNext {}

impl Focusable for GitGraphNext {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        if !self.graph_data.commits.is_empty() {
            match self.last_focused_region {
                GitGraphNextFocus::Table => {
                    return self.table_interaction_state.read(cx).focus_handle.clone();
                }
                GitGraphNextFocus::Diff => {
                    if self.selected_entry_idx.is_some()
                        && self.selected_commit_diff_error.is_none()
                        && let Some(view) = &self.selected_commit_view
                        && view.read(cx).load_error().is_none()
                    {
                        return view.read(cx).editor().focus_handle(cx);
                    }
                }
                GitGraphNextFocus::Graph => {}
            }
        }
        self.focus_handle.clone()
    }
}

impl Item for GitGraphNext {
    type Event = ItemEvent;

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::new(IconName::GitGraph))
    }

    fn tab_tooltip_content(&self, cx: &App) -> Option<TabTooltipContent> {
        let repo_name = self.get_repository(cx).and_then(|repo| {
            repo.read(cx)
                .work_directory_abs_path
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
        });
        let path_history_path = match &self.log_source {
            LogSource::Path(path) => Some(path.as_unix_str().to_string()),
            _ => None,
        };

        Some(TabTooltipContent::Custom(Box::new(Tooltip::element({
            move |_, _| {
                v_flex()
                    .child(Label::new(if path_history_path.is_some() {
                        "Path History"
                    } else {
                        "Git Graph Next"
                    }))
                    .when_some(path_history_path.clone(), |this, path| {
                        this.child(Label::new(path).color(Color::Muted).size(LabelSize::Small))
                    })
                    .when_some(repo_name.clone(), |this, name| {
                        this.child(Label::new(name).color(Color::Muted).size(LabelSize::Small))
                    })
                    .into_any_element()
            }
        }))))
    }

    fn tab_content_text(&self, _detail: usize, cx: &App) -> SharedString {
        if let LogSource::Path(path) = &self.log_source {
            return path
                .as_ref()
                .file_name()
                .map(|name| SharedString::from(name.to_string()))
                .unwrap_or_else(|| SharedString::from(path.as_unix_str().to_string()));
        }

        self.get_repository(cx)
            .and_then(|repo| {
                repo.read(cx)
                    .work_directory_abs_path
                    .file_name()
                    .map(|name| name.to_string_lossy().to_string())
            })
            .map_or_else(|| "Git Graph Next".into(), |name| SharedString::from(name))
    }

    fn show_toolbar(&self) -> bool {
        false
    }

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        f(*event)
    }
}

#[cfg(test)]
mod tests {
    #[gpui::test]
    fn test_graph_next_dates_use_upstream_settings(cx: &mut gpui::App) {
        use gpui::BorrowAppContext as _;

        let store = settings::SettingsStore::test(cx);
        cx.set_global(store);
        <project::project_settings::ProjectSettings as settings::Settings>::register(cx);
        <crate::git_graph::GitGraphSettings as settings::Settings>::register(cx);
        cx.update_global::<settings::SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |content| {
                content.git.get_or_insert_default().date_format = Some("%Y".into());
                content.git_graph.get_or_insert_default().date_style =
                    Some(settings::GitDateStyle::Absolute);
            });
        });
        let timestamp = time::macros::datetime!(2024-06-08 12:34 UTC).unix_timestamp();
        assert_eq!(super::format_timestamp(timestamp, cx), "2024");
        cx.update_global::<settings::SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |content| {
                content.git_graph.get_or_insert_default().date_style =
                    Some(settings::GitDateStyle::Relative);
            });
        });
        assert!(super::format_timestamp(timestamp, cx).ends_with(" ago"));
    }

    fn click_commit(
        graph: &gpui::Entity<super::GitGraphNext>,
        index: usize,
        modifiers: gpui::Modifiers,
        cx: &mut gpui::VisualTestContext,
    ) {
        graph.update_in(cx, |graph, window, cx| {
            let event = gpui::ClickEvent::Mouse(gpui::MouseClickEvent {
                down: gpui::MouseDownEvent {
                    button: gpui::MouseButton::Left,
                    ..Default::default()
                },
                up: gpui::MouseUpEvent {
                    button: gpui::MouseButton::Left,
                    modifiers,
                    ..Default::default()
                },
            });
            graph.handle_entry_click(
                index,
                &event,
                gpui::ScrollStrategy::Nearest,
                None,
                window,
                cx,
            );
        });
    }

    #[test]
    fn commit_selection_toggles_and_extends_from_a_stable_anchor() {
        let commits = [1, 2, 3, 4].map(|byte| git::Oid::from_bytes(&[byte; 20]).expect("SHA"));
        let mut selection = super::CommitSelection::default();
        selection.select(commits[0]);
        selection.toggle(commits[3]);
        assert_eq!(selection.comparison(), Some((commits[0], commits[3])));
        selection.toggle(commits[1]);
        assert_eq!(selection.commits.len(), 3);
        assert_eq!(selection.comparison(), None);
        selection.toggle(commits[1]);
        assert_eq!(selection.comparison(), Some((commits[0], commits[3])));
        assert_eq!(selection.anchor, Some(commits[1]));
        assert_eq!(selection.focused, Some(commits[1]));

        selection.select_range(commits[3], &commits);
        assert_eq!(
            selection.commits.iter().copied().collect::<Vec<_>>(),
            commits[1..]
        );
        selection.select_range(commits[2], &commits);
        assert_eq!(selection.comparison(), Some((commits[1], commits[2])));
        selection.select_range(commits[0], &commits);
        assert_eq!(selection.comparison(), Some((commits[1], commits[0])));
        selection.select_range(commits[1], &commits);
        assert_eq!(selection.commits.len(), 1);
        selection.toggle(commits[1]);
        assert!(selection.commits.is_empty());
    }

    #[gpui::test]
    async fn author_filter_applies_to_full_history_and_preserves_branch(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            language_model::init(cx);
            editor::init(cx);
            crate::init(cx);
        });
        let fs = fs::FakeFs::new(cx.executor());
        let root = std::path::Path::new(util::path!("/project"));
        fs.insert_tree(root, serde_json::json!({".git": {}})).await;
        let shas = (0u32..600)
            .map(|index| {
                let mut bytes = [0; 20];
                bytes[..4].copy_from_slice(&index.to_be_bytes());
                git::Oid::from_bytes(&bytes).expect("SHA")
            })
            .collect::<Vec<_>>();
        fs.set_graph_commits(
            &root.join(".git"),
            shas.iter()
                .map(|sha| {
                    std::sync::Arc::new(git::repository::InitialGraphCommitData {
                        sha: *sha,
                        parents: Default::default(),
                        ref_names: Vec::new(),
                    })
                })
                .collect(),
        );
        fs.set_commit_data(
            &root.join(".git"),
            shas.iter().enumerate().map(|(index, sha)| {
                let (name, email) = if index == 0 || index == 599 {
                    ("Alice [Bot]", "alice+bot@example.com")
                } else {
                    ("Bob", "bob@example.com")
                };
                (
                    git::repository::CommitData {
                        sha: *sha,
                        parents: Default::default(),
                        author_name: name.into(),
                        author_email: email.into(),
                        commit_timestamp: 1_700_000_000,
                        subject: "Subject".into(),
                        message: "Subject".into(),
                    },
                    false,
                )
            }),
        );
        let project = project::Project::test(fs, [root], cx).await;
        cx.run_until_parked();
        let repository = project.read_with(cx, |project, cx| {
            project.active_repository(cx).expect("repository")
        });
        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        cx.simulate_resize(gpui::size(gpui::px(1600.), gpui::px(1000.)));
        let workspace = multi_workspace.read_with(cx, |multi, _| multi.workspace().clone());
        let graph = workspace.update_in(cx, |workspace, window, cx| {
            super::open_or_reuse_graph_next(
                workspace,
                repository.read(cx).id,
                project.read(cx).git_store().clone(),
                git::repository::LogSource::Branch("HEAD".into()),
                None,
                window,
                cx,
            );
            workspace
                .active_item_as::<super::GitGraphNext>(cx)
                .expect("graph")
        });
        cx.run_until_parked();
        cx.refresh().expect("render graph");
        cx.run_until_parked();
        assert!(!repository.read_with(cx, |repo, _| {
            repo.loaded_commit_data_for_test().contains_key(&shas[599])
        }));
        let open_filter = |cx: &mut gpui::VisualTestContext| {
            cx.refresh().expect("render author filter");
            let bounds = cx
                .debug_bounds("git-graph-author-filter")
                .expect("author filter");
            cx.simulate_click(bounds.center(), Default::default());
            for _ in 0..2 {
                cx.refresh().expect("render deferred author picker");
                cx.update(|window, cx| window.simulate_next_frame(cx));
            }
            cx.run_until_parked();
        };
        open_filter(cx);
        assert!(
            cx.debug_bounds("git-graph-author-option-0").is_some(),
            "picker must be open",
        );
        cx.simulate_input("  [bOt]  ");
        cx.refresh().expect("render author query");
        assert!(
            cx.debug_bounds("git-graph-author-option-1").is_some(),
            "typed query must offer a filter and All Authors",
        );
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        cx.refresh().expect("render filtered history");
        cx.run_until_parked();
        graph.read_with(cx, |graph, _| {
            assert_eq!(graph.author_filter.as_deref(), Some("[bOt]"));
            assert_eq!(
                graph.log_source,
                git::repository::LogSource::Branch("HEAD".into()),
            );
            assert_eq!(
                graph
                    .graph_data
                    .commits
                    .iter()
                    .map(|commit| commit.data.sha)
                    .collect::<Vec<_>>(),
                vec![shas[0], shas[599]],
            );
        });
        open_filter(cx);
        cx.simulate_input("Bob");
        cx.dispatch_action(menu::Cancel);
        assert_eq!(
            graph
                .read_with(cx, |graph, _| graph.author_filter.clone())
                .as_deref(),
            Some("[bOt]"),
        );
        graph.update(cx, |graph, cx| {
            graph.set_log_source(git::repository::LogSource::All, cx);
        });
        cx.refresh().expect("change branch scope");
        cx.run_until_parked();
        graph.update(cx, |graph, cx| {
            assert_eq!(graph.author_filter.as_deref(), Some("[bOt]"));
            assert_eq!(graph.graph_data.commits.len(), 2);
            graph.search("subject".into(), cx);
        });
        cx.run_until_parked();
        graph.update(cx, |graph, cx| {
            assert_eq!(graph.search_state.matches.len(), 2);
            assert!(graph.search_state.matches.contains(&shas[599]));
            graph.search_state.case_sensitive = true;
            graph.search("subject".into(), cx);
        });
        cx.run_until_parked();
        graph.update(cx, |graph, cx| {
            assert!(graph.search_state.matches.is_empty());
            graph.search("".into(), cx);
        });
        open_filter(cx);
        cx.simulate_input("ALICE+BOT@");
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        assert_eq!(
            graph.read_with(cx, |graph, _| graph.graph_data.commits.len()),
            2,
        );
        graph.update(cx, |graph, cx| {
            graph.set_author_filter(Some("Bob".into()), cx);
            graph.commit_count_and_loading_state(cx);
            graph.set_author_filter(Some("missing author".into()), cx);
            graph.commit_count_and_loading_state(cx);
        });
        cx.run_until_parked();
        graph.read_with(cx, |graph, _| {
            assert!(graph.graph_data.commits.is_empty());
            assert!(graph.commit_selection.commits.is_empty());
            assert!(graph.selected_entry_idx.is_none());
        });
        open_filter(cx);
        cx.dispatch_action(menu::SelectLast);
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        graph.read_with(cx, |graph, _| {
            assert!(graph.author_filter.is_none());
            assert_eq!(graph.log_source, git::repository::LogSource::All);
            assert_eq!(graph.graph_data.commits.len(), 600);
        });
    }

    #[gpui::test]
    async fn batch_copy_loads_messages_atomically_and_cancels_older_requests(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            language_model::init(cx);
            editor::init(cx);
            crate::init(cx);
        });
        let fs = fs::FakeFs::new(cx.executor());
        let root = std::path::Path::new(util::path!("/project"));
        fs.insert_tree(root, serde_json::json!({".git": {}})).await;
        let shas = [10, 11, 12].map(|byte| git::Oid::from_bytes(&[byte; 20]).expect("SHA"));
        let data = shas.map(|sha| git::repository::CommitData {
            sha,
            parents: Default::default(),
            author_name: "Author".into(),
            author_email: "author@example.com".into(),
            commit_timestamp: 1_700_000_000,
            subject: "Fix [selection] *state*".into(),
            message: format!("Title {sha}\n\nBody with 中文\nSecond line\n").into(),
        });
        fs.set_commit_data(
            &root.join(".git"),
            data.iter()
                .enumerate()
                .map(|(index, data)| (data.clone(), index == 2)),
        );
        let project = project::Project::test(fs, [root], cx).await;
        cx.run_until_parked();
        let repository = project.read_with(cx, |project, cx| {
            project.active_repository(cx).expect("repository")
        });
        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        let workspace = multi_workspace.read_with(cx, |multi, _| multi.workspace().clone());
        let graph = workspace.update_in(cx, |_, window, cx| {
            gpui::AppContext::new(cx, |cx| {
                super::GitGraphNext::new(
                    repository.read(cx).id,
                    project.read(cx).git_store().clone(),
                    project.clone(),
                    workspace.downgrade(),
                    Some(git::repository::LogSource::All),
                    window,
                    cx,
                )
            })
        });
        assert!(repository.read_with(cx, |repository, _| {
            repository.loaded_commit_data_for_test().is_empty()
        }));
        graph.update(cx, |graph, cx| {
            graph.copy_commits(vec![shas[1]], super::CommitCopyFormat::Message, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some(data[1].message.to_string()),
        );
        graph.update(cx, |graph, cx| {
            graph.copy_commits(
                vec![shas[1], shas[0]],
                super::CommitCopyFormat::ShaAndSubject,
                cx,
            );
        });
        cx.run_until_parked();
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some(
                [&data[1], &data[0]]
                    .iter()
                    .map(|data| format!("{} {}", data.sha.display_short(), data.subject))
                    .collect::<Vec<_>>()
                    .join("\n")
            ),
        );
        let previous = cx.read_from_clipboard().and_then(|item| item.text());
        graph.update(cx, |graph, cx| {
            graph.copy_commits(
                vec![shas[0], shas[2]],
                super::CommitCopyFormat::ShaAndSubject,
                cx,
            );
        });
        cx.run_until_parked();
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(11));
        cx.run_until_parked();
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            previous
        );

        graph.update(cx, |graph, cx| {
            graph.copy_commits(
                vec![shas[0], shas[1]],
                super::CommitCopyFormat::ShaAndSubject,
                cx,
            );
            graph.copy_commits(vec![shas[1]], super::CommitCopyFormat::Sha, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some(shas[1].display_short())
        );
    }

    fn changed_file(path: &str) -> super::ChangedFileEntry {
        super::ChangedFileEntry {
            status: git::status::FileStatus::Tracked(git::status::TrackedStatus {
                index_status: git::status::StatusCode::Modified,
                worktree_status: git::status::StatusCode::Unmodified,
            }),
            file_name: path
                .rsplit('/')
                .next()
                .expect("file name")
                .to_owned()
                .into(),
            dir_path: "".into(),
            repo_path: git::repository::RepoPath::new(path).expect("valid repository path"),
            diff_stats: Some((1, 1)),
        }
    }

    #[test]
    fn sticky_ancestors_follow_compacted_visible_tree() {
        let files = vec![
            changed_file("src/a.rs"),
            changed_file("src/nested/deep/one.rs"),
            changed_file("src/nested/deep/two.rs"),
            changed_file("src/sibling/three.rs"),
            changed_file("tests/test.rs"),
            changed_file("root.rs"),
        ];
        let entries = super::build_changed_file_tree(files.clone(), &Default::default()).entries;
        let parents = super::changed_file_parent_indices(&entries);
        for (index, entry) in entries.iter().enumerate() {
            let ancestors = super::changed_file_ancestor_indices(&parents, index);
            assert_eq!(ancestors.len(), entry.depth());
            assert!(ancestors.iter().all(|parent| *parent < index));
            let paths = ancestors
                .iter()
                .map(|parent| match &entries[*parent] {
                    super::ChangedFileTreeEntry::Directory(directory) => {
                        directory.path.as_unix_str()
                    }
                    _ => panic!("sticky ancestors must be directories"),
                })
                .collect::<Vec<_>>();
            if let super::ChangedFileTreeEntry::File(file) = entry {
                match file.entry.repo_path.as_unix_str() {
                    "src/nested/deep/one.rs" | "src/nested/deep/two.rs" => {
                        assert_eq!(paths, vec!["src", "src/nested/deep"]);
                    }
                    "src/sibling/three.rs" => assert_eq!(paths, vec!["src", "src/sibling"]),
                    "src/a.rs" => assert_eq!(paths, vec!["src"]),
                    "tests/test.rs" => assert_eq!(paths, vec!["tests"]),
                    "root.rs" => assert!(paths.is_empty()),
                    _ => panic!("unexpected file"),
                }
            }
        }
        let mut expanded = collections::HashMap::default();
        expanded.insert(
            git::repository::RepoPath::new("src/nested/deep").expect("path"),
            false,
        );
        let collapsed = super::build_changed_file_tree(files, &expanded).entries;
        let parents = super::changed_file_parent_indices(&collapsed);
        for (index, entry) in collapsed.iter().enumerate() {
            assert_eq!(
                super::changed_file_ancestor_indices(&parents, index).len(),
                entry.depth()
            );
        }
        assert!(super::changed_file_ancestor_indices(&parents, collapsed.len()).is_empty());
        assert!(super::changed_file_parent_indices(&[]).is_empty());
    }

    fn off_graph_branch_tip() -> git::Oid {
        git::Oid::from_bytes(&[5; 20]).expect("branch tip")
    }

    #[gpui::test]
    async fn compare_commit_with_branch_uses_the_selected_commit_as_base(
        cx: &mut gpui::TestAppContext,
    ) {
        use git::repository::{Branch, CommitSummary, RepoPath};
        let (graph, workspace, commits, cx) = graph_with_commits(cx).await;
        let base = commits[1];
        let target = off_graph_branch_tip();
        let repository = graph.read_with(cx, |graph, cx| {
            graph.get_repository(cx).expect("repository")
        });
        let fs = workspace.read_with(cx, |workspace, cx| {
            workspace.project().read(cx).fs().clone()
        });
        let path = RepoPath::new("first.rs").expect("file path");
        let other = RepoPath::new("second.rs").expect("second file");
        fs.as_fake()
            .with_git_state(
                std::path::Path::new(util::path!("/project/.git")),
                false,
                |state| {
                    for (sha, text) in [(base, "before"), (commits[0], "local"), (target, "remote")]
                    {
                        state.commit_history.push(fs::FakeCommitSnapshot {
                            sha: sha.to_string(),
                            head_contents: [
                                (path.clone(), text.as_bytes().to_vec()),
                                (other.clone(), text.as_bytes().to_vec()),
                            ]
                            .into_iter()
                            .collect(),
                            index_contents: Default::default(),
                        });
                    }
                },
            )
            .expect("commit snapshots");
        let branch = |name: &'static str, sha: git::Oid| Branch {
            ref_name: name.into(),
            is_head: sha == commits[0],
            upstream: None,
            most_recent_commit: Some(CommitSummary {
                sha: sha.to_string().into(),
                subject: "Subject".into(),
                author_name: "Author".into(),
                commit_timestamp: 1_700_000_000,
                has_parent: true,
            }),
        };
        repository.update(cx, |repository, cx| {
            repository.set_branch_list_for_test(
                vec![
                    branch("refs/heads/develop", commits[0]),
                    branch("refs/heads/baseline", base),
                    branch("refs/remotes/origin/develop", target),
                ],
                cx,
            )
        });
        cx.run_until_parked();
        click_commit(&graph, 0, Default::default(), cx);
        cx.run_until_parked();
        let choose = |query: Option<&str>, cx: &mut gpui::VisualTestContext| {
            graph.update_in(cx, |graph, window, cx| {
                graph.deploy_entry_context_menu(
                    gpui::point(gpui::px(50.), gpui::px(50.)),
                    1,
                    window,
                    cx,
                );
            });
            cx.refresh().expect("render commit menu");
            let entry = cx
                .debug_bounds("MENU_ITEM-Compare with Branch...")
                .expect("branch comparison");
            assert!(
                entry.center().y
                    > cx.debug_bounds("MENU_ITEM-Copy Message")
                        .expect("copy message")
                        .center()
                        .y
            );
            cx.simulate_click(entry.center(), Default::default());
            cx.run_until_parked();
            let picker = workspace.read_with(cx, |workspace, cx| {
                workspace
                    .active_modal::<crate::branch_picker::BranchList>(cx)
                    .expect("branch modal")
                    .read(cx)
                    .picker
                    .clone()
            });
            if let Some(query) = query {
                picker.update_in(cx, |picker, window, cx| picker.set_query(query, window, cx));
                cx.run_until_parked();
                cx.dispatch_action(menu::Confirm);
            } else {
                cx.dispatch_action(menu::Cancel);
            }
            cx.run_until_parked();
            cx.refresh().expect("render branch comparison");
        };
        choose(None, cx);
        assert_eq!(
            graph.read_with(cx, |graph, _| graph.preview_sha()),
            Some(commits[0])
        );
        choose(Some("origin/develop"), cx);
        graph.update_in(cx, |graph, window, cx| {
            assert_eq!(graph.selected_commit_shas(), [base]);
            assert_eq!(graph.comparison, None);
            assert_eq!(graph.active_comparison, Some((base, target)));
            assert_eq!(graph.comparison_branch.as_deref(), Some("origin/develop"));
            assert_eq!(graph.log_source, git::repository::LogSource::All);
            assert!(
                !graph
                    .graph_data
                    .commits
                    .iter()
                    .any(|entry| entry.data.sha == target)
            );
            assert_eq!(
                graph
                    .selected_commit_message
                    .as_ref()
                    .expect("target message")
                    .sha,
                target
            );
            let diff = graph.selected_commit_diff.as_ref().expect("branch diff");
            assert_eq!(diff.files.len(), 2);
            let file = diff.files.first().expect("first change");
            assert_eq!(file.old_text.as_deref(), Some("before"));
            assert_eq!(file.new_text.as_deref(), Some("remote"));
            graph.select_changed_file(other, window, cx);
            assert_eq!(
                graph
                    .pending_commit_view
                    .as_ref()
                    .map(|(from, to, _)| (*from, *to)),
                Some((Some(base), target))
            );
        });
        cx.run_until_parked();
        cx.refresh().expect("render other file");
        assert!(graph.read_with(cx, |graph, _| graph.selected_commit_view.is_some()));
        choose(Some("baseline"), cx);
        graph.read_with(cx, |graph, _| {
            assert_eq!(graph.active_comparison, Some((base, base)));
            assert!(
                graph
                    .selected_commit_diff
                    .as_ref()
                    .expect("same snapshot")
                    .files
                    .is_empty()
            );
        });
        click_commit(&graph, 1, Default::default(), cx);
        graph.read_with(cx, |graph, _| {
            assert_eq!(graph.active_comparison, None);
            assert_eq!(graph.comparison_branch, None);
            assert_eq!(graph.preview_sha(), Some(base));
        });
        assert_eq!(
            workspace.read_with(cx, |workspace, cx| workspace.items(cx).count()),
            1
        );
    }

    #[gpui::test]
    async fn selection_only_clicks_preserve_details_and_list_position(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            language_model::init(cx);
            editor::init(cx);
            crate::init(cx);
        });
        let fs = fs::FakeFs::new(cx.executor());
        let root = std::path::Path::new(util::path!("/project"));
        fs.insert_tree(root, serde_json::json!({".git": {}, "file.rs": "new\n"}))
            .await;
        let commits = (0..60)
            .map(|byte| git::Oid::from_bytes(&[byte; 20]).expect("SHA"))
            .collect::<Vec<_>>();
        fs.set_graph_commits(
            &root.join(".git"),
            commits
                .iter()
                .enumerate()
                .map(|(index, sha)| {
                    std::sync::Arc::new(git::repository::InitialGraphCommitData {
                        sha: *sha,
                        parents: Default::default(),
                        ref_names: vec![format!("tag: tag-{index}").into()],
                    })
                })
                .collect(),
        );
        fs.set_commit_data(
            &root.join(".git"),
            commits.iter().enumerate().map(|(index, sha)| {
                (
                    git::repository::CommitData {
                        sha: *sha,
                        parents: Default::default(),
                        author_name: "Author".into(),
                        author_email: "author@example.com".into(),
                        commit_timestamp: 1_700_000_000,
                        subject: "Subject".into(),
                        message: format!("Subject\n\nBody {index}\nSecond line").into(),
                    },
                    false,
                )
            }),
        );
        let project = project::Project::test(fs, [root], cx).await;
        cx.run_until_parked();
        let repository = project.read_with(cx, |project, cx| {
            project.active_repository(cx).expect("repository")
        });
        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        cx.simulate_resize(gpui::size(gpui::px(1600.), gpui::px(1400.)));
        let workspace = multi_workspace.read_with(cx, |multi, _| multi.workspace().clone());
        let graph = workspace.update_in(cx, |workspace, window, cx| {
            super::open_or_reuse_graph_next(
                workspace,
                repository.read(cx).id,
                project.read(cx).git_store().clone(),
                git::repository::LogSource::All,
                None,
                window,
                cx,
            );
            workspace
                .active_item_as::<super::GitGraphNext>(cx)
                .expect("graph")
        });
        cx.run_until_parked();
        graph.update(cx, |graph, cx| graph.toggle_column_visibility(0, cx));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
            cx.update(|window, _| window.refresh());
        };
        let click = |row: &'static str,
                     canvas: bool,
                     right: bool,
                     modifiers,
                     cx: &mut gpui::VisualTestContext| {
            draw(cx);
            let bounds = cx.debug_bounds(row).expect("visible commit row");
            let position = if canvas {
                let canvas = cx
                    .debug_bounds("git-graph-commit-canvas")
                    .expect("graph canvas");
                gpui::point(canvas.center().x, bounds.center().y)
            } else {
                bounds.center()
            };
            if right {
                cx.simulate_mouse_down(position, gpui::MouseButton::Right, modifiers);
                cx.simulate_mouse_up(position, gpui::MouseButton::Right, modifiers);
            } else {
                cx.simulate_click(position, modifiers);
            }
            draw(cx);
        };
        let geometry = |cx: &mut gpui::VisualTestContext| {
            draw(cx);
            (
                cx.debug_bounds("git-graph-commit-row-6")
                    .expect("anchor row"),
                cx.debug_bounds("git-graph-commit-canvas").expect("canvas"),
                graph.read_with(cx, |graph, cx| {
                    graph.table_interaction_state.read(cx).scroll_offset()
                }),
            )
        };
        let control = gpui::Modifiers {
            control: true,
            ..Default::default()
        };
        let shift = gpui::Modifiers {
            shift: true,
            ..Default::default()
        };
        let default = gpui::Modifiers::default();
        let copy_text = |indices: &[usize]| {
            indices
                .iter()
                .map(|index| commits[*index].display_short())
                .collect::<Vec<_>>()
                .join("\n")
        };

        for show_details in [false, true] {
            if show_details {
                click("git-graph-commit-row-5", false, false, default, cx);
                graph.update_in(cx, |graph, window, cx| {
                    assert_eq!(graph.selected_entry_idx, Some(5));
                    graph._commit_diff_task = None;
                    let file = project::git_store::CommitFile {
                        path: git::repository::RepoPath::new("file.rs").expect("path"),
                        old_text: Some("old\n".into()),
                        new_text: Some("new\n".into()),
                        is_binary: false,
                    };
                    graph.selected_commit_files =
                        vec![super::ChangedFileEntry::from_commit_file(&file, cx)];
                    let path = file.path.clone();
                    graph.selected_commit_diff = Some(project::git_store::CommitDiff {
                        files: vec![file],
                        is_shallow_boundary: false,
                        history_path: None,
                    });
                    graph.select_changed_file(path, window, cx);
                    graph.initialize_pending_commit_view(window, cx);
                    graph.commit_selection = super::CommitSelection::default();
                });
            }
            draw(cx);
            let scroll = graph.read_with(cx, |graph, _| graph.table_interaction_state.clone());
            let row_height = cx.update(|window, cx| super::GitGraphNext::row_height(window, cx));
            scroll.update(cx, |state, cx| {
                state.set_scroll_offset(gpui::point(gpui::px(0.), -row_height * 4.));
                cx.notify();
            });
            let baseline = geometry(cx);
            let preview = graph.read_with(cx, |graph, _| {
                graph
                    .selected_commit_view
                    .as_ref()
                    .map(|view| view.entity_id())
            });
            assert_eq!(preview.is_some(), show_details);
            let verify = |indices: &[usize], cx: &mut gpui::VisualTestContext| {
                assert_eq!(geometry(cx), baseline, "selection must not move the list");
                assert_eq!(
                    cx.debug_bounds("git-graph-detail-resize-handle").is_some(),
                    show_details,
                );
                graph.read_with(cx, |graph, _| {
                    assert_eq!(
                        graph.selected_commit_shas(),
                        indices
                            .iter()
                            .map(|index| commits[*index])
                            .collect::<Vec<_>>(),
                    );
                    let selected = graph.selected_entry_indices();
                    assert_eq!(selected.len(), indices.len());
                    assert!(indices.iter().all(|index| selected.contains(index)));
                    assert_eq!(graph.selected_entry_idx, show_details.then_some(5));
                    assert_eq!(
                        graph
                            .selected_commit_view
                            .as_ref()
                            .map(|view| view.entity_id()),
                        preview,
                    );
                    assert!(graph._commit_diff_task.is_none());
                    if show_details {
                        assert_eq!(
                            graph.selected_commit_message.as_ref().expect("message").sha,
                            commits[5],
                        );
                        assert_eq!(
                            graph
                                .selected_changed_file
                                .as_ref()
                                .map(|path| path.as_unix_str()),
                            Some("file.rs"),
                        );
                    }
                });
            };

            click("git-graph-commit-row-6", true, false, shift, cx);
            verify(&[6], cx);
            click("git-graph-commit-row-6", true, false, control, cx);
            verify(&[], cx);
            click("git-graph-commit-row-5", false, true, default, cx);
            verify(&[5], cx);
            cx.dispatch_action(menu::SelectFirst);
            cx.dispatch_action(menu::SelectNext);
            cx.dispatch_action(menu::Confirm);
            assert_eq!(
                cx.read_from_clipboard().and_then(|item| item.text()),
                Some(copy_text(&[5])),
            );
            verify(&[5], cx);
            click("git-graph-commit-row-5", false, false, control, cx);
            verify(&[], cx);
            click("git-graph-commit-row-9", false, false, control, cx);
            verify(&[9], cx);
            click("git-graph-commit-row-5", true, false, control, cx);
            click("git-graph-commit-row-7", false, false, control, cx);
            verify(&[5, 7, 9], cx);
            for canvas in [true, false] {
                click("git-graph-ref-7-tag: tag-7", canvas, true, default, cx);
                verify(&[5, 7, 9], cx);
                assert!(
                    cx.debug_bounds("MENU_ITEM-Compare with Branch...")
                        .is_none()
                );
                assert!(cx.debug_bounds("MENU_ITEM-Copy SHAs").is_some());
                assert!(cx.debug_bounds("MENU_ITEM-Copy SHAs and Titles").is_some());
                assert!(
                    cx.debug_bounds("MENU_ITEM-Compare Base <-> Target")
                        .is_none()
                );
                assert!(cx.debug_bounds("MENU_ITEM-Copy Markdown List").is_none());
                cx.dispatch_action(menu::SelectFirst);
                if !canvas {
                    cx.dispatch_action(menu::SelectNext);
                }
                cx.dispatch_action(menu::Confirm);
                cx.run_until_parked();
                let expected = if canvas {
                    copy_text(&[5, 7, 9])
                } else {
                    copy_text(&[5, 7, 9])
                        .lines()
                        .map(|sha| format!("{sha} Subject"))
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                assert_eq!(
                    cx.read_from_clipboard().and_then(|item| item.text()),
                    Some(expected),
                );
                verify(&[5, 7, 9], cx);
            }
            click("git-graph-commit-row-6", false, false, shift, cx);
            verify(&[6, 7], cx);
            click("git-graph-commit-row-5", true, false, shift, cx);
            verify(&[5, 6, 7], cx);
            for (row, remaining) in [
                ("git-graph-commit-row-6", vec![5, 7]),
                ("git-graph-commit-row-5", vec![7]),
                ("git-graph-commit-row-7", vec![]),
            ] {
                click(row, false, false, control, cx);
                verify(&remaining, cx);
            }
            click("git-graph-commit-row-4", true, true, default, cx);
            verify(&[4], cx);
            cx.dispatch_action(menu::Cancel);
            verify(&[4], cx);
            click("git-graph-ref-4-tag: tag-4", false, true, default, cx);
            verify(&[4], cx);
            assert!(cx.debug_bounds("MENU_ITEM-View Diff").is_some());
            assert!(cx.debug_bounds("MENU_ITEM-Copy SHA").is_some());
            assert!(cx.debug_bounds("MENU_ITEM-Copy Message").is_some());
            assert!(cx.debug_bounds("MENU_ITEM-Copy Ref Name").is_none());
            assert!(cx.debug_bounds("MENU_ITEM-Create Tag…").is_none());
            assert!(
                cx.debug_bounds("MENU_ITEM-Compare with Branch...")
                    .is_some()
            );
            cx.dispatch_action(menu::SelectLast);
            cx.dispatch_action(menu::SelectPrevious);
            cx.dispatch_action(menu::Confirm);
            cx.run_until_parked();
            assert_eq!(
                cx.read_from_clipboard().and_then(|item| item.text()),
                Some("Subject\n\nBody 4\nSecond line".to_string()),
            );
            verify(&[4], cx);
            cx.dispatch_action(super::CopyCommitTag);
            assert_eq!(
                cx.read_from_clipboard().and_then(|item| item.text()),
                Some("tag-4".into()),
            );

            if show_details {
                click("git-graph-commit-row-4", false, true, default, cx);
                cx.dispatch_action(menu::SelectFirst);
                cx.dispatch_action(menu::Confirm);
            } else {
                cx.dispatch_action(menu::Confirm);
            }
            cx.run_until_parked();
            workspace.read_with(cx, |workspace, cx| {
                let view = workspace
                    .active_item_as::<crate::commit_view::CommitView>(cx)
                    .expect("focused commit opens in a tab");
                assert!(
                    workspace::item::Item::tab_content_text(view.read(cx), 0, cx)
                        .starts_with(&commits[4].to_string()[..7]),
                );
            });
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.add_item_to_active_pane(Box::new(graph.clone()), None, true, window, cx);
            });
            verify(&[4], cx);
            if show_details {
                graph.update_in(cx, |graph, window, cx| {
                    graph.open_selected_commit_view(window, cx);
                });
                cx.run_until_parked();
                workspace.read_with(cx, |workspace, cx| {
                    let view = workspace
                        .active_item_as::<crate::commit_view::CommitView>(cx)
                        .expect("preview commit opens in a tab");
                    assert!(
                        workspace::item::Item::tab_content_text(view.read(cx), 0, cx)
                            .starts_with(&commits[5].to_string()[..7]),
                    );
                });
            }
        }
    }

    async fn graph_with_commits(
        cx: &mut gpui::TestAppContext,
    ) -> (
        gpui::Entity<super::GitGraphNext>,
        gpui::Entity<workspace::Workspace>,
        [git::Oid; 4],
        &mut gpui::VisualTestContext,
    ) {
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            language_model::init(cx);
            editor::init(cx);
            crate::init(cx);
            tab_switcher::init(cx);
            search::buffer_search::init(cx);
            vim::init(cx);
        });
        let fs = fs::FakeFs::new(cx.executor());
        let root = std::path::Path::new(util::path!("/project"));
        fs.insert_tree(
            root,
            serde_json::json!({".git": {}, "first.rs": "working tree"}),
        )
        .await;
        let commits = [1, 2, 3, 4].map(|byte| git::Oid::from_bytes(&[byte; 20]).expect("SHA"));
        fs.set_graph_commits(
            &root.join(".git"),
            commits
                .iter()
                .map(|sha| {
                    std::sync::Arc::new(git::repository::InitialGraphCommitData {
                        sha: *sha,
                        parents: Default::default(),
                        ref_names: Vec::new(),
                    })
                })
                .collect(),
        );
        fs.set_commit_data(
            &root.join(".git"),
            commits.iter().chain([&off_graph_branch_tip()]).map(|sha| {
                (
                    git::repository::CommitData {
                        sha: *sha,
                        parents: Default::default(),
                        author_name: "Author".into(),
                        author_email: "author@example.com".into(),
                        commit_timestamp: 1_700_000_000,
                        subject: "Subject".into(),
                        message: "Message".into(),
                    },
                    false,
                )
            }),
        );
        let project = project::Project::test(fs, [root], cx).await;
        cx.run_until_parked();
        let repository = project.read_with(cx, |project, cx| {
            project.active_repository(cx).expect("repository")
        });
        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        cx.simulate_resize(gpui::size(gpui::px(1600.), gpui::px(1000.)));
        let workspace = multi_workspace.read_with(cx, |multi, _| multi.workspace().clone());
        let graph = workspace.update_in(cx, |workspace, window, cx| {
            super::open_or_reuse_graph_next(
                workspace,
                repository.read(cx).id,
                project.read(cx).git_store().clone(),
                git::repository::LogSource::All,
                None,
                window,
                cx,
            );
            workspace
                .active_item_as::<super::GitGraphNext>(cx)
                .expect("graph item")
        });
        cx.run_until_parked();
        (graph, workspace, commits, cx)
    }

    #[gpui::test]
    async fn diff_search_is_local_and_tracks_visible_content(cx: &mut gpui::TestAppContext) {
        use gpui::Focusable as _;
        use workspace::searchable::SearchableItem as _;

        let (graph, workspace, _, cx) = graph_with_commits(cx).await;
        let pane_bar = workspace.update_in(cx, |workspace, window, cx| {
            let bar =
                gpui::AppContext::new(cx, |cx| search::BufferSearchBar::new(None, window, cx));
            workspace
                .active_pane()
                .read(cx)
                .toolbar()
                .clone()
                .update(cx, |toolbar, cx| {
                    toolbar.add_item(bar.clone(), window, cx);
                });
            bar
        });
        let context = "context\n".repeat(30);
        let first = git::repository::repo_path("first.rs");
        let second = git::repository::repo_path("second.rs");
        let (search, editor) = graph.update_in(cx, |graph, window, cx| {
            graph.select_entry(0, gpui::ScrollStrategy::Nearest, cx);
            graph._commit_diff_task = None;
            let files = vec![
                project::git_store::CommitFile {
                    path: first.clone(),
                    old_text: Some(format!("outside\n{context}oldneedle\n")),
                    new_text: Some(format!("outside\n{context}Needle needle newneedle\n")),
                    is_binary: false,
                },
                project::git_store::CommitFile {
                    path: second.clone(),
                    old_text: Some("before\n".into()),
                    new_text: Some("second\nsecond\n".into()),
                    is_binary: false,
                },
            ];
            graph.selected_commit_files = files
                .iter()
                .map(|file| super::ChangedFileEntry::from_commit_file(file, cx))
                .collect();
            graph.selected_commit_diff = Some(project::git_store::CommitDiff {
                files,
                is_shallow_boundary: false,
                history_path: None,
            });
            graph.select_changed_file(first.clone(), window, cx);
            graph.initialize_pending_commit_view(window, cx);
            (
                graph.diff_search.clone().expect("search"),
                graph.diff_view.as_ref().expect("diff").read(cx).editor(),
            )
        });
        cx.run_until_parked();
        let focus_side = |left: bool, cx: &mut gpui::VisualTestContext| {
            editor.update_in(cx, |editor, window, cx| {
                let side = if left {
                    editor.lhs_editor().expect("split")
                } else {
                    editor.rhs_editor()
                };
                side.focus_handle(cx).focus(window, cx);
            });
            cx.refresh()
                .expect("deliver focus to the selected diff side");
            cx.run_until_parked();
        };
        let results = |cx: &mut gpui::VisualTestContext| {
            cx.run_until_parked();
            search.read_with(cx, |search, _| search.results())
        };
        let input = |text: &str, cx: &mut gpui::VisualTestContext| {
            cx.update(|window, cx| assert!(search.focus_handle(cx).is_focused(window)));
            cx.dispatch_action(editor::actions::SelectAll);
            cx.simulate_input(text);
            cx.run_until_parked();
        };
        editor.update_in(cx, |editor, window, cx| {
            if editor.is_split() {
                editor.toggle_split(&editor::ToggleSplitDiff, window, cx);
            }
        });
        cx.update(|_, cx| {
            cx.bind_keys(
                settings::KeymapFile::load_asset_allow_partial_failure(
                    "keymaps/default-windows.json",
                    cx,
                )
                .expect("default bindings"),
            );
        });
        focus_side(false, cx);
        cx.simulate_keystrokes("ctrl-f");
        input("needle", cx);
        let initial = results(cx).0.expect("match near cursor");
        assert_eq!(results(cx).1, 4);
        cx.refresh().expect("inline search");
        let bar = cx
            .debug_bounds("git-graph-diff-search")
            .expect("search bar");
        let header = cx.debug_bounds("git-graph-diff-header").expect("header");
        assert_eq!(bar.size.width, gpui::px(480.));
        assert!((bar.center().x - header.center().x).abs() <= gpui::px(1.));
        assert!(
            cx.debug_bounds("git-graph-diff-path")
                .expect("path")
                .right()
                < bar.left()
        );
        assert!(
            bar.right()
                < cx.debug_bounds("git-graph-diff-actions")
                    .expect("actions")
                    .left()
        );
        assert!(cx.debug_bounds("pane-toolbar").is_none());
        cx.simulate_keystrokes("enter");
        assert_eq!(results(cx), (Some((initial + 1) % 4), 4, false));
        cx.simulate_keystrokes("shift-enter");
        assert_eq!(results(cx), (Some(initial), 4, false));
        cx.simulate_keystrokes("alt-w");
        assert_eq!(results(cx).1, 2);
        cx.simulate_keystrokes("alt-c");
        assert_eq!(results(cx).1, 1);
        graph.read_with(cx, |graph, cx| {
            assert!(!graph.search_state.case_sensitive);
            assert!(graph.search_state.editor.read(cx).text(cx).is_empty());
            assert_eq!(graph.selected_entry_idx, Some(0));
        });
        cx.simulate_keystrokes("alt-w alt-c alt-r");
        input("[", cx);
        assert_eq!(results(cx), (None, 0, true));
        input("(old|new)needle", cx);
        assert_eq!(results(cx).1, 2);
        cx.simulate_keystrokes("alt-r");
        input("e", cx);
        let (_, total, _) = results(cx);
        assert!(total > 1);
        let mut visited = collections::HashSet::default();
        for _ in 0..total {
            assert!(visited.insert(results(cx).0.expect("active match")));
            cx.simulate_keystrokes("enter");
        }
        input("outside", cx);
        assert_eq!(results(cx).1, 0);
        for count in [1, 0] {
            graph.update(cx, |graph, cx| graph.toggle_showing_all_diff_lines(cx));
            assert_eq!(results(cx).1, count);
        }
        input("oldneedle", cx);
        assert_eq!(results(cx).1, 1);
        editor.update_in(cx, |editor, window, cx| {
            editor.toggle_split(&editor::ToggleSplitDiff, window, cx)
        });
        cx.refresh()
            .expect("render both sides before focusing the left editor");
        assert_eq!(results(cx).1, 0);
        focus_side(true, cx);
        editor.read_with(cx, |editor, cx| {
            assert_eq!(Some(editor.focused_editor()), editor.lhs_editor());
            assert!(
                editor
                    .focused_editor()
                    .read(cx)
                    .text(cx)
                    .contains("oldneedle")
            );
        });
        assert_eq!(results(cx).1, 1);
        focus_side(false, cx);
        assert_eq!(results(cx).1, 0);
        cx.simulate_keystrokes("ctrl-f");
        input("second", cx);
        graph.update_in(cx, |graph, window, cx| {
            for path in [second.clone(), first, second] {
                graph.select_changed_file(path, window, cx);
                graph.initialize_pending_commit_view(window, cx);
            }
        });
        assert_eq!(results(cx).1, 2);
        cx.simulate_keystrokes("escape");
        cx.refresh().expect("dismiss search");
        assert!(cx.debug_bounds("git-graph-diff-search").is_none());
        cx.update(|window, cx| assert!(editor.focus_handle(cx).is_focused(window)));
        editor.update_in(cx, |editor, window, cx| {
            for side in std::iter::once(editor.rhs_editor()).chain(editor.lhs_editor()) {
                assert!(side.update(cx, |editor, cx| editor.get_matches(window, cx).0.is_empty()));
            }
        });
        let button = cx
            .debug_bounds("ICON-MagnifyingGlass")
            .expect("search button");
        cx.simulate_click(button.center(), Default::default());
        input("second", cx);
        assert_eq!(results(cx).1, 2);
        cx.simulate_keystrokes("tab");
        cx.update(|window, cx| assert!(editor.focus_handle(cx).is_focused(window)));
        let before_next = results(cx).0;
        cx.simulate_keystrokes("f3");
        assert_ne!(results(cx).0, before_next);
        cx.simulate_keystrokes("shift-f3");
        assert_eq!(results(cx).0, before_next);
        cx.simulate_keystrokes("ctrl-f escape");
        cx.update(|_, cx| {
            gpui::BorrowAppContext::update_global(cx, |store: &mut settings::SettingsStore, cx| {
                store.update_user_settings(cx, |settings| settings.vim_mode = Some(true));
            });
            cx.bind_keys(
                settings::KeymapFile::load_asset_allow_partial_failure("keymaps/vim.json", cx)
                    .expect("vim bindings"),
            );
        });
        cx.run_until_parked();
        focus_side(false, cx);
        cx.simulate_keystrokes("/");
        cx.run_until_parked();
        cx.update(|window, cx| assert!(search.focus_handle(cx).is_focused(window)));
        cx.simulate_keystrokes("j k");
        assert_eq!(results(cx).1, 0);
        input("second", cx);
        cx.simulate_keystrokes("enter");
        cx.update(|window, cx| assert!(editor.focus_handle(cx).is_focused(window)));
        let current = results(cx).0;
        cx.simulate_keystrokes("n");
        assert_ne!(results(cx).0, current);
        cx.simulate_keystrokes("shift-n");
        assert_eq!(results(cx).0, current);
        cx.simulate_keystrokes("? enter");
        cx.update(|window, cx| assert!(editor.focus_handle(cx).is_focused(window)));
        assert_ne!(results(cx).0, current);
        cx.update(|_, cx| {
            gpui::BorrowAppContext::update_global(cx, |store: &mut settings::SettingsStore, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.vim_mode = Some(false);
                    settings.helix_mode = Some(true);
                });
            });
        });
        focus_side(false, cx);
        cx.simulate_keystrokes("/");
        input("second", cx);
        cx.simulate_keystrokes("enter");
        let current = results(cx).0.expect("Helix search");
        cx.simulate_keystrokes("n");
        assert_ne!(results(cx).0, Some(current));
        cx.simulate_keystrokes("shift-n");
        assert_eq!(results(cx).0, Some(current));
        pane_bar.read_with(cx, |bar, cx| {
            assert!(bar.is_dismissed());
            assert!(bar.query(cx).is_empty());
        });
        workspace.update_in(cx, |workspace, window, cx| {
            let other = gpui::AppContext::new(cx, |cx| editor::Editor::single_line(window, cx));
            workspace.add_item_to_active_pane(Box::new(other), None, true, window, cx);
        });
        cx.dispatch_action(zed_actions::buffer_search::Deploy::find());
        cx.simulate_input("standalone");
        pane_bar.read_with(cx, |bar, cx| {
            assert!(!bar.is_dismissed());
            assert_eq!(bar.query(cx), "standalone");
        });
        assert_eq!(results(cx).1, 2);
    }

    #[gpui::test]
    async fn graph_focus_comparison_and_open_file(cx: &mut gpui::TestAppContext) {
        let (graph, workspace, commits, cx) = graph_with_commits(cx).await;
        graph.update_in(cx, |graph, window, cx| {
            assert!(graph.focus_handle.is_focused(window));
            assert!(
                !gpui::Focusable::focus_handle(&graph.search_state.editor, cx).is_focused(window)
            );
            assert!(workspace::item::Item::as_searchable(graph, &cx.entity(), cx).is_none());
            graph.select_entry(0, gpui::ScrollStrategy::Nearest, cx);
            gpui::Focusable::focus_handle(&graph.search_state.editor, cx).focus(window, cx);
        });
        cx.run_until_parked();
        cx.dispatch_action(editor::actions::Cancel);
        graph.update_in(cx, |graph, window, _| {
            assert!(graph.focus_handle.is_focused(window));
            assert_eq!(graph.selected_entry_idx, Some(0));
        });

        cx.refresh().expect("render commit details");
        assert!(graph.read_with(cx, |graph, _| graph.commit_details_message_collapsed));
        assert!(cx.debug_bounds("git-graph-message-body").is_none());
        let click_message_control = |selector: &'static str, cx: &mut gpui::VisualTestContext| {
            let bounds = cx.debug_bounds(selector).expect("message control");
            cx.simulate_click(bounds.center(), Default::default());
            cx.refresh().expect("render message interaction");
        };
        click_message_control("git-graph-message-sha", cx);
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some(commits[0].to_string())
        );
        assert!(graph.read_with(cx, |graph, _| graph.commit_details_message_collapsed));
        click_message_control("git-graph-message-toggle", cx);
        assert!(cx.debug_bounds("git-graph-message-body").is_some());
        graph.update(cx, |graph, cx| {
            graph.select_entry(1, gpui::ScrollStrategy::Nearest, cx);
        });
        cx.run_until_parked();
        cx.refresh().expect("render next commit message");
        assert!(!graph.read_with(cx, |graph, _| graph.commit_details_message_collapsed));
        assert!(cx.debug_bounds("git-graph-message-body").is_some());
        click_message_control("git-graph-message-sha", cx);
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some(commits[1].to_string())
        );
        click_message_control("git-graph-message-toggle", cx);
        assert!(cx.debug_bounds("git-graph-message-body").is_none());
        graph.update(cx, |graph, cx| {
            graph.select_entry(0, gpui::ScrollStrategy::Nearest, cx);
        });
        cx.run_until_parked();
        assert!(graph.read_with(cx, |graph, _| graph.commit_details_message_collapsed));

        for modifiers in [
            gpui::Modifiers {
                control: true,
                ..Default::default()
            },
            gpui::Modifiers {
                shift: true,
                ..Default::default()
            },
        ] {
            graph.update_in(cx, |graph, window, cx| {
                let event = gpui::ClickEvent::Mouse(gpui::MouseClickEvent {
                    down: gpui::MouseDownEvent {
                        button: gpui::MouseButton::Left,
                        ..Default::default()
                    },
                    up: gpui::MouseUpEvent {
                        button: gpui::MouseButton::Left,
                        modifiers,
                        ..Default::default()
                    },
                });
                graph.handle_entry_click(
                    1,
                    &event,
                    gpui::ScrollStrategy::Nearest,
                    None,
                    window,
                    cx,
                );
                assert_eq!(graph.comparison, Some((commits[0], commits[1])));
                assert_eq!(graph.comparison_indices(), [Some(0), Some(1)]);
                graph.deploy_entry_context_menu(
                    gpui::point(gpui::px(0.), gpui::px(0.)),
                    1,
                    window,
                    cx,
                );
                assert!(graph.context_menu.is_some());
                assert_eq!(graph.comparison, Some((commits[0], commits[1])));
            });
            cx.refresh().expect("render comparison menu");
            for label in [
                "MENU_ITEM-Compare Base <-> Target",
                "MENU_ITEM-Compare Target <-> Base",
                "MENU_ITEM-Copy SHAs",
                "MENU_ITEM-Copy SHAs and Titles",
            ] {
                assert!(cx.debug_bounds(label).is_some(), "missing {label}");
            }
            assert!(cx.debug_bounds("MENU_ITEM-Copy Markdown List").is_none());
            assert!(
                cx.debug_bounds("MENU_ITEM-Compare with Branch...")
                    .is_none()
            );
            cx.dispatch_action(menu::SelectFirst);
            cx.dispatch_action(menu::Confirm);
            graph.update_in(cx, |graph, _, cx| {
                assert_eq!(graph.active_comparison, Some((commits[0], commits[1])));
                graph.select_entry(0, gpui::ScrollStrategy::Nearest, cx);
                assert_eq!(graph.comparison, None);
                assert_eq!(graph.active_comparison, None);
            });
        }
        cx.run_until_parked();

        let control = gpui::Modifiers {
            control: true,
            ..Default::default()
        };
        let shift = gpui::Modifiers {
            shift: true,
            ..Default::default()
        };
        click_commit(&graph, 3, control, cx);
        click_commit(&graph, 1, control, cx);
        graph.update_in(cx, |graph, window, cx| {
            assert_eq!(
                graph.selected_commit_shas(),
                vec![commits[0], commits[1], commits[3]]
            );
            assert_eq!(graph.comparison, None);
            assert_eq!(graph.active_comparison, None);
            assert_eq!(graph.selected_entry_indices().len(), 3);
            graph.deploy_entry_context_menu(gpui::point(gpui::px(0.), gpui::px(0.)), 1, window, cx);
        });
        cx.dispatch_action(menu::SelectFirst);
        cx.dispatch_action(menu::Confirm);
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some(
                [commits[0], commits[1], commits[3]]
                    .iter()
                    .map(git::Oid::display_short)
                    .collect::<Vec<_>>()
                    .join("\n")
            ),
        );
        click_commit(&graph, 1, control, cx);
        graph.read_with(cx, |graph, _| {
            assert_eq!(graph.comparison, Some((commits[0], commits[3])));
        });
        click_commit(&graph, 3, gpui::Modifiers::default(), cx);
        click_commit(&graph, 0, shift, cx);
        graph.read_with(cx, |graph, _| {
            assert_eq!(graph.selected_commit_shas(), commits);
            assert_eq!(graph.comparison, None);
            assert_eq!(graph.focused_entry_index(), Some(0));
        });
        click_commit(&graph, 2, shift, cx);
        graph.update_in(cx, |graph, window, cx| {
            assert_eq!(graph.comparison, Some((commits[3], commits[2])));
            graph.deploy_entry_context_menu(gpui::point(gpui::px(0.), gpui::px(0.)), 2, window, cx);
        });
        cx.dispatch_action(menu::SelectFirst);
        cx.dispatch_action(menu::SelectNext);
        cx.dispatch_action(menu::Confirm);
        graph.read_with(cx, |graph, _| {
            assert_eq!(graph.active_comparison, Some((commits[2], commits[3])));
            assert_eq!(graph.selected_commit_shas(), vec![commits[2], commits[3]]);
        });
        click_commit(&graph, 2, control, cx);
        click_commit(&graph, 3, control, cx);
        graph.update_in(cx, |graph, window, cx| {
            assert!(graph.commit_selection.commits.is_empty());
            assert_eq!(graph.selected_entry_idx, Some(3));
            assert_eq!(graph.active_comparison, Some((commits[2], commits[3])));
            assert_eq!(graph.comparison, None);
            graph.deploy_entry_context_menu(gpui::point(gpui::px(0.), gpui::px(0.)), 0, window, cx);
            assert_eq!(graph.selected_commit_shas(), vec![commits[0]]);
        });
        cx.dispatch_action(menu::Cancel);
        click_commit(&graph, 1, control, cx);
        graph.update_in(cx, |graph, window, cx| {
            graph.copy_commits(vec![commits[0]], super::CommitCopyFormat::Message, cx);
            graph.deploy_entry_context_menu(gpui::point(gpui::px(0.), gpui::px(0.)), 3, window, cx);
            assert_eq!(graph.selected_commit_shas(), vec![commits[3]]);
            assert_eq!(graph.comparison, None);
        });
        cx.dispatch_action(menu::SelectFirst);
        cx.dispatch_action(menu::SelectNext);
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some(commits[3].display_short())
        );
        click_commit(&graph, 0, gpui::Modifiers::default(), cx);
        cx.run_until_parked();

        let split_editor = graph.read_with(cx, |graph, cx| {
            graph
                .diff_view
                .as_ref()
                .expect("stable diff")
                .read(cx)
                .editor()
        });
        let context = "unchanged\n".repeat(40);
        let files = [
            (
                "first.rs",
                format!("outside_hunks\n{context}oldneedle\n"),
                format!("outside_hunks\n{context}newneedle\n"),
            ),
            (
                "second.rs",
                "before\n".to_string(),
                "secondneedle\nsecondneedle\n".to_string(),
            ),
        ]
        .map(|(path, old, new)| project::git_store::CommitFile {
            path: git::repository::RepoPath::new(path).expect("file path"),
            old_text: Some(old),
            new_text: Some(new),
            is_binary: false,
        });
        graph.update_in(cx, |graph, window, cx| {
            graph._commit_diff_task = None;
            graph.selected_commit_files = files
                .iter()
                .map(|file| super::ChangedFileEntry::from_commit_file(file, cx))
                .collect();
            graph.selected_commit_diff = Some(project::git_store::CommitDiff {
                files: files
                    .iter()
                    .map(|file| project::git_store::CommitFile {
                        path: file.path.clone(),
                        old_text: file.old_text.clone(),
                        new_text: file.new_text.clone(),
                        is_binary: file.is_binary,
                    })
                    .collect(),
                is_shallow_boundary: false,
                history_path: None,
            });
            graph.select_changed_file(files[0].path.clone(), window, cx);
            graph.initialize_pending_commit_view(window, cx);
        });
        cx.run_until_parked();
        cx.refresh().expect("render diff");
        split_editor.update_in(cx, |editor, window, cx| {
            if editor.diff_view_style() != editor::DiffViewStyle::Unified {
                editor.toggle_split(&editor::ToggleSplitDiff, window, cx);
            }
            gpui::Focusable::focus_handle(editor.rhs_editor(), cx).focus(window, cx);
        });
        let open_file = cx.debug_bounds("ICON-File").expect("Open File");
        let soft_wrap = cx.debug_bounds("ICON-TextWrap").expect("Toggle Soft Wrap");
        assert!(open_file.left() >= soft_wrap.right());
        cx.simulate_click(open_file.center(), Default::default());
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, window, cx| {
            let path = workspace
                .active_item(cx)
                .and_then(|item| item.project_path(cx));
            assert_eq!(path.expect("source file").path.as_unix_str(), "first.rs");
            workspace.activate_item(&graph, true, true, window, cx);
        });
        cx.simulate_resize(gpui::size(gpui::px(480.), gpui::px(1000.)));
        cx.refresh().expect("narrow file header");
        let header = cx
            .debug_bounds("git-graph-diff-header")
            .expect("file header");
        cx.simulate_event(gpui::ScrollEvent {
            position: header.center(),
            delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(-2000.), gpui::px(0.))),
            modifiers: Default::default(),
            touch_phase: gpui::TouchPhase::Moved,
            source: gpui::ScrollSource::Pointer,
        });
        cx.refresh().expect("scroll to file actions");
        let actions = cx
            .debug_bounds("git-graph-diff-actions")
            .expect("file actions");
        assert!(actions.right() <= header.right());
        cx.simulate_resize(gpui::size(gpui::px(1600.), gpui::px(1000.)));
        cx.refresh().expect("restore header width");
        graph.update_in(cx, |graph, window, cx| {
            graph.select_changed_file(files[1].path.clone(), window, cx);
            graph.initialize_pending_commit_view(window, cx);
            graph.toggle_showing_all_diff_lines(cx);
        });
        cx.run_until_parked();
        graph.read_with(cx, |graph, cx| {
            assert_eq!(
                graph
                    .selected_commit_view
                    .as_ref()
                    .expect("current diff")
                    .read(cx)
                    .editor(),
                split_editor
            );
        });
        graph.update_in(cx, |graph, window, cx| {
            graph.select_changed_file(files[0].path.clone(), window, cx);
            graph.initialize_pending_commit_view(window, cx);
            graph.select_changed_file(files[1].path.clone(), window, cx);
            graph.initialize_pending_commit_view(window, cx);
        });
        cx.run_until_parked();
        split_editor.read_with(cx, |editor, cx| {
            let text = editor.rhs_editor().read(cx).text(cx);
            assert!(text.contains("secondneedle"));
            assert!(!text.contains("newneedle"));
        });
        cx.refresh().expect("render missing file");
        let open_file = cx.debug_bounds("ICON-File").expect("Open File");
        cx.simulate_click(open_file.center(), Default::default());
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(
                workspace.active_item_as::<super::GitGraphNext>(cx),
                Some(graph.clone())
            );
        });
        let other = workspace.update_in(cx, |workspace, window, cx| {
            let other = gpui::AppContext::new(cx, |cx| editor::Editor::single_line(window, cx));
            workspace.add_item_to_active_pane(Box::new(other.clone()), None, true, window, cx);
            workspace.activate_item(&graph, true, true, window, cx);
            other
        });
        let switch_away_and_back =
            |cx: &mut gpui::VisualTestContext, expected: &gpui::FocusHandle| {
                cx.dispatch_action(tab_switcher::Toggle::default());
                workspace.read_with(cx, |workspace, cx| {
                    assert!(
                        workspace
                            .active_modal::<tab_switcher::TabSwitcher>(cx)
                            .is_some()
                    );
                });
                cx.dispatch_action(menu::Confirm);
                workspace.read_with(cx, |workspace, cx| {
                    assert_eq!(
                        workspace.active_item_as::<editor::Editor>(cx),
                        Some(other.clone())
                    );
                });
                cx.refresh().expect("render ordinary editor");
                cx.dispatch_action(tab_switcher::Toggle::default());
                cx.dispatch_action(menu::Confirm);
                workspace.read_with(cx, |workspace, cx| {
                    assert_eq!(
                        workspace.active_item_as::<super::GitGraphNext>(cx),
                        Some(graph.clone())
                    );
                });
                cx.refresh().expect("restore graph header");
                assert!(cx.debug_bounds("pane-toolbar").is_none());
                cx.update(|window, _| assert!(expected.is_focused(window)));
            };
        for split in [false, true] {
            split_editor.update_in(cx, |editor, window, cx| {
                if (editor.diff_view_style() == editor::DiffViewStyle::Split) != split {
                    editor.toggle_split(&editor::ToggleSplitDiff, window, cx);
                }
            });
            cx.refresh().expect("render diff style");
            for left in [false, true].into_iter().filter(|left| !left || split) {
                let focus = split_editor.read_with(cx, |editor, cx| {
                    let editor = if left {
                        editor.lhs_editor().expect("left editor")
                    } else {
                        editor.rhs_editor()
                    };
                    gpui::Focusable::focus_handle(editor, cx)
                });
                cx.update(|window, cx| focus.focus(window, cx));
                switch_away_and_back(cx, &focus);
            }
        }

        let (root_focus, table_focus, search_focus) = graph.read_with(cx, |graph, cx| {
            (
                graph.focus_handle.clone(),
                graph.table_interaction_state.read(cx).focus_handle.clone(),
                gpui::Focusable::focus_handle(&graph.search_state.editor, cx),
            )
        });
        for focus in [&root_focus, &table_focus] {
            cx.update(|window, cx| focus.focus(window, cx));
            switch_away_and_back(cx, focus);
        }
        cx.update(|window, cx| search_focus.focus(window, cx));
        switch_away_and_back(cx, &root_focus);

        let diff_focus = split_editor.read_with(cx, |editor, cx| {
            gpui::Focusable::focus_handle(editor.rhs_editor(), cx)
        });
        cx.update(|window, cx| diff_focus.focus(window, cx));
        graph.update_in(cx, |graph, window, cx| {
            graph.deploy_header_context_menu(gpui::point(gpui::px(0.), gpui::px(0.)), window, cx);
        });
        cx.dispatch_action(menu::Cancel);
        cx.update(|window, _| assert!(diff_focus.is_focused(window)));
        switch_away_and_back(cx, &diff_focus);

        cx.update(|_, cx| {
            cx.bind_keys([
                gpui::KeyBinding::new(
                    "space space",
                    workspace::SendKeystrokes("ctrl-tab Enter".into()),
                    Some("GitGraph || Editor"),
                ),
                gpui::KeyBinding::new(
                    "ctrl-tab",
                    tab_switcher::Toggle::default(),
                    Some("Workspace"),
                ),
                gpui::KeyBinding::new("enter", menu::Confirm, Some("TabSwitcher")),
            ]);
        });
        cx.simulate_keystrokes("space space");
        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(
                workspace.active_item_as::<editor::Editor>(cx),
                Some(other.clone())
            );
        });
        cx.simulate_keystrokes("space space");
        cx.update(|window, _| assert!(diff_focus.is_focused(window)));

        cx.dispatch_action(tab_switcher::Toggle::default());
        cx.dispatch_action(menu::Confirm);
        graph.update(cx, |graph, cx| graph.clear_diff(cx));
        cx.dispatch_action(tab_switcher::Toggle::default());
        cx.dispatch_action(menu::Confirm);
        cx.update(|window, _| assert!(root_focus.is_focused(window)));
    }

    #[gpui::test]
    async fn changed_file_tree_controls_preserve_diff_and_reveal_selection(
        cx: &mut gpui::TestAppContext,
    ) {
        use git::repository::repo_path;

        let (graph, _, _, cx) = graph_with_commits(cx).await;
        let selected = repo_path("src/nested/deep/099.rs");
        let (scroll, diff) = graph.update_in(cx, |graph, window, cx| {
            graph.select_entry(0, gpui::ScrollStrategy::Nearest, cx);
            graph._commit_diff_task = None;
            let files: Vec<_> = (0..100)
                .map(|index| repo_path(&format!("src/nested/deep/{index:03}.rs")))
                .chain([repo_path("src/lib.rs"), repo_path("root.rs")])
                .map(|path| project::git_store::CommitFile {
                    path,
                    old_text: Some("before\n".into()),
                    new_text: Some("after\n".into()),
                    is_binary: false,
                })
                .collect();
            graph.selected_commit_files = files
                .iter()
                .map(|file| super::ChangedFileEntry::from_commit_file(file, cx))
                .collect();
            graph.selected_commit_diff = Some(project::git_store::CommitDiff {
                files,
                is_shallow_boundary: false,
                history_path: None,
            });
            graph.select_changed_file(selected.clone(), window, cx);
            graph.initialize_pending_commit_view(window, cx);
            (
                graph.changed_files_scroll_handle.clone(),
                graph.selected_commit_view.clone().expect("diff"),
            )
        });
        cx.run_until_parked();
        cx.refresh().expect("render changed files");
        let click = |selector: &'static str, cx: &mut gpui::VisualTestContext| {
            let bounds = cx.debug_bounds(selector).expect("file tree control");
            cx.simulate_click(bounds.center(), Default::default());
            cx.run_until_parked();
            cx.refresh().expect("render file tree");
        };
        let tree = |cx: &mut gpui::VisualTestContext| {
            graph.read_with(cx, |graph, _| {
                assert_eq!(graph.selected_changed_file.as_ref(), Some(&selected));
                assert_eq!(graph.selected_commit_view.as_ref(), Some(&diff));
                super::build_changed_file_tree(
                    graph.selected_commit_files.clone(),
                    &graph.changed_files_expanded_dirs,
                )
            })
        };
        let expanded = tree(cx);
        assert!(!expanded.can_expand && expanded.can_collapse);
        click("ICON-ExpandVertical", cx);
        assert_eq!(ui::ScrollableHandle::offset(&scroll).y, gpui::px(0.));
        graph.update(cx, |graph, cx| {
            graph
                .changed_files_expanded_dirs
                .insert(repo_path("src"), false);
            cx.notify();
        });
        cx.refresh().expect("collapse parent only");
        let mixed = tree(cx);
        assert!(mixed.can_expand && mixed.can_collapse);
        click("ICON-FoldVertical", cx);
        let collapsed = tree(cx);
        assert!(collapsed.can_expand && !collapsed.can_collapse);
        assert!(matches!(
            collapsed.entries.as_slice(),
            [super::ChangedFileTreeEntry::Directory(directory), super::ChangedFileTreeEntry::File(file)]
                if directory.path == repo_path("src") && file.entry.repo_path == repo_path("root.rs")
        ));
        click("ICON-ListTree", cx);
        assert!(cx.debug_bounds("ICON-ExpandVertical").is_none());
        assert!(cx.debug_bounds("ICON-FoldVertical").is_none());
        click("ICON-ListTree", cx);
        assert!(!tree(cx).can_collapse);
        click("ICON-ExpandVertical", cx);
        let restored = tree(cx);
        assert!(!restored.can_expand && restored.can_collapse);
        assert_eq!(restored.entries.len(), expanded.entries.len());
        assert!(ui::ScrollableHandle::offset(&scroll).y < gpui::px(0.));
        click("ICON-FoldVertical", cx);
        assert_eq!(ui::ScrollableHandle::offset(&scroll).y, gpui::px(0.));
        graph.update(cx, |graph, cx| {
            graph.select_entry(1, gpui::ScrollStrategy::Nearest, cx);
            assert!(graph.changed_files_expanded_dirs.is_empty());
        });
    }

    #[gpui::test]
    async fn sticky_file_reveal_reserves_ancestor_rows(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            language_model::init(cx);
            crate::init(cx);
        });
        let fs = fs::FakeFs::new(cx.executor());
        let root = std::path::Path::new(util::path!("/project"));
        let git_directory = root.join(".git");
        fs.insert_tree(
            root,
            serde_json::json!({ ".git": {}, "root.rs": "content" }),
        )
        .await;
        let sha = git::Oid::from_bytes(&[1; 20]).expect("commit SHA");
        fs.set_graph_commits(
            &git_directory,
            vec![std::sync::Arc::new(
                git::repository::InitialGraphCommitData {
                    sha,
                    parents: Default::default(),
                    ref_names: vec!["HEAD -> main".into()],
                },
            )],
        );
        fs.set_commit_data(
            &git_directory,
            [(
                git::repository::CommitData {
                    sha,
                    parents: Default::default(),
                    author_name: "Author".into(),
                    author_email: "author@example.com".into(),
                    commit_timestamp: 1_700_000_000,
                    subject: "Test sticky files".into(),
                    message: "Test sticky files".into(),
                },
                false,
            )],
        );
        let project = project::Project::test(fs, [root], cx).await;
        cx.run_until_parked();
        let repository = project.read_with(cx, |project, cx| {
            project.active_repository(cx).expect("repository")
        });
        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        let workspace = multi_workspace.read_with(cx, |multi, _| multi.workspace().clone());
        let graph = gpui::VisualContext::new_window_entity(cx, |window, cx| {
            super::GitGraphNext::new(
                repository.read(cx).id,
                project.read(cx).git_store().clone(),
                project.clone(),
                workspace.downgrade(),
                None,
                window,
                cx,
            )
        });
        cx.run_until_parked();
        graph.update_in(cx, |graph, _, cx| {
            graph.select_entry(0, gpui::ScrollStrategy::Top, cx)
        });
        cx.run_until_parked();
        graph.update(cx, |graph, _| {
            graph.selected_commit_files = (0..100)
                .map(|index| changed_file(&format!("src/nested/{index:03}.rs")))
                .chain([changed_file("src/root.rs")])
                .collect();
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(graph.clone()), None, true, window, cx);
        });
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.refresh().expect("refresh window");
            cx.run_until_parked();
        };
        draw(cx);
        let scroll = graph.read_with(cx, |graph, _| graph.changed_files_scroll_handle.clone());
        let entry_count = graph.read_with(cx, |graph, _| {
            super::build_changed_file_tree(
                graph.selected_commit_files.clone(),
                &graph.changed_files_expanded_dirs,
            )
            .entries
            .len()
        });
        let row_height = scroll
            .0
            .borrow()
            .last_item_size
            .expect("measured rows")
            .contents
            .height
            / entry_count as f32;
        // Place the target at the viewport top, where its two sticky ancestors would cover it.
        ui::ScrollableHandle::set_offset(&scroll, gpui::point(gpui::px(0.), -row_height * 52.));
        graph.update(cx, |graph, _| {
            graph.selected_changed_file =
                Some(git::repository::RepoPath::new("src/nested/050.rs").expect("path"));
            graph.pending_reveal_changed_file.set(true);
        });
        draw(cx);
        assert_eq!(ui::ScrollableHandle::offset(&scroll).y, -row_height * 50.);
        let bounds = scroll.0.borrow().base_handle.bounds();
        let sticky_position = gpui::point(bounds.center().x, bounds.top() + row_height / 2.);
        cx.simulate_event(gpui::ScrollEvent {
            position: sticky_position,
            delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.), -row_height * 2.)),
            modifiers: Default::default(),
            touch_phase: gpui::TouchPhase::Moved,
            source: gpui::ScrollSource::Pointer,
        });
        draw(cx);
        assert!(ui::ScrollableHandle::offset(&scroll).y < -row_height * 50.);
        for (depth, path, collapsed_count) in [(0, "src", 1), (1, "src/nested", 3)] {
            ui::ScrollableHandle::set_offset(&scroll, gpui::point(gpui::px(0.), -row_height * 52.));
            draw(cx);
            let directory = git::repository::RepoPath::new(path).expect("directory path");
            let position = gpui::point(
                bounds.center().x,
                bounds.top() + row_height * (depth as f32 + 0.5),
            );
            cx.simulate_click(position, Default::default());
            draw(cx);
            graph.read_with(cx, |graph, _| {
                assert_eq!(
                    graph.changed_files_expanded_dirs.get(&directory),
                    Some(&false),
                );
                assert_eq!(
                    super::build_changed_file_tree(
                        graph.selected_commit_files.clone(),
                        &graph.changed_files_expanded_dirs,
                    )
                    .entries
                    .len(),
                    collapsed_count,
                );
                assert_eq!(
                    graph
                        .selected_changed_file
                        .as_ref()
                        .map(|path| path.as_unix_str()),
                    Some("src/nested/050.rs"),
                );
            });
            assert_eq!(ui::ScrollableHandle::offset(&scroll).y, gpui::px(0.));
            cx.simulate_click(position, Default::default());
            draw(cx);
            graph.read_with(cx, |graph, _| {
                assert_eq!(
                    graph.changed_files_expanded_dirs.get(&directory),
                    Some(&true),
                );
                assert_eq!(
                    super::build_changed_file_tree(
                        graph.selected_commit_files.clone(),
                        &graph.changed_files_expanded_dirs,
                    )
                    .entries
                    .len(),
                    entry_count,
                );
            });
        }
        graph.update(cx, |graph, _| {
            graph.changed_files_view_mode = super::ChangedFilesViewMode::Flat;
            graph.pending_reveal_changed_file.set(true);
        });
        ui::ScrollableHandle::set_offset(&scroll, gpui::point(gpui::px(0.), -row_height * 50.));
        draw(cx);
        assert_eq!(ui::ScrollableHandle::offset(&scroll).y, -row_height * 50.);
        graph.update(cx, |graph, _| {
            graph.changed_files_view_mode = super::ChangedFilesViewMode::Tree;
            graph.selected_commit_files = vec![changed_file("other/file.rs")];
        });
        draw(cx);
        assert_eq!(ui::ScrollableHandle::offset(&scroll).y, gpui::px(0.));
    }

    #[test]
    fn changed_file_tree_controls_ignore_files_without_directories() {
        for files in [Vec::new(), vec![changed_file("root.rs")]] {
            let tree = super::build_changed_file_tree(files, &Default::default());
            assert!(!tree.can_expand && !tree.can_collapse);
        }
    }

    #[test]
    fn directory_actions_include_hidden_descendants_but_not_sibling_prefixes() {
        let directory = git::repository::RepoPath::new("src").expect("valid directory");
        let nested = git::repository::RepoPath::new("src/nested/deep").expect("valid directory");
        let sibling = git::repository::RepoPath::new("src-other").expect("valid directory");
        let files = vec![
            changed_file("src/z.rs"),
            changed_file("src-other/other.rs"),
            changed_file("src/nested/deep/a.rs"),
            changed_file("root.rs"),
        ];
        let mut expanded_dirs = collections::HashMap::default();
        expanded_dirs.insert(sibling.clone(), true);
        super::set_changed_directory_expanded(&files, &mut expanded_dirs, &directory, false, true);
        assert_eq!(expanded_dirs.get(&directory), Some(&false));
        assert_eq!(expanded_dirs.get(&nested), Some(&false));
        assert_eq!(expanded_dirs.get(&sibling), Some(&true));
        assert_eq!(
            super::changed_paths_in_directory(&files, &directory)
                .iter()
                .map(|path| path.as_unix_str())
                .collect::<Vec<_>>(),
            vec!["src/nested/deep/a.rs", "src/z.rs"],
        );

        super::set_changed_directory_expanded(&files, &mut expanded_dirs, &directory, true, false);
        assert_eq!(expanded_dirs.get(&directory), Some(&true));
        assert_eq!(expanded_dirs.get(&nested), Some(&false));
        let collapsed_tree = super::build_changed_file_tree(files.clone(), &expanded_dirs).entries;
        assert!(!collapsed_tree.iter().any(|entry| {
            matches!(entry, super::ChangedFileTreeEntry::File(file)
                if file.entry.repo_path.as_unix_str() == "src/nested/deep/a.rs")
        }));

        super::set_changed_directory_expanded(&files, &mut expanded_dirs, &directory, true, true);
        assert_eq!(expanded_dirs.get(&nested), Some(&true));
        let expanded_tree = super::build_changed_file_tree(files, &expanded_dirs).entries;
        assert!(expanded_tree.iter().any(|entry| {
            matches!(entry, super::ChangedFileTreeEntry::File(file)
                if file.entry.repo_path.as_unix_str() == "src/nested/deep/a.rs")
        }));
    }

    #[test]
    fn file_history_selects_target_instead_of_first_changed_file() {
        let target = git::repository::RepoPath::new("src/nested/target.rs").unwrap();
        let other = git::repository::RepoPath::new("other.rs").unwrap();
        let mut diff = project::git_store::CommitDiff {
            files: vec![
                project::git_store::CommitFile {
                    path: other.clone(),
                    old_text: None,
                    new_text: Some("other".into()),
                    is_binary: false,
                },
                project::git_store::CommitFile {
                    path: target.clone(),
                    old_text: Some("target".into()),
                    new_text: None,
                    is_binary: false,
                },
            ],
            is_shallow_boundary: false,
            history_path: None,
        };
        let source = git::repository::LogSource::Path(target.clone());
        assert_eq!(super::preferred_changed_file(&diff, &source), Some(target));
        assert_eq!(
            super::preferred_changed_file(&diff, &git::repository::LogSource::All),
            Some(other),
        );

        let renamed = git::repository::RepoPath::new("old/target.rs").unwrap();
        diff.files[1].path = renamed.clone();
        assert_eq!(super::preferred_changed_file(&diff, &source), None);
        diff.history_path = Some(renamed.clone());
        assert_eq!(
            super::preferred_changed_file(&diff, &source),
            Some(renamed.clone())
        );

        diff.files[1].is_binary = true;
        assert_eq!(super::preferred_changed_file(&diff, &source), Some(renamed));
        diff.files.clear();
        assert_eq!(super::preferred_changed_file(&diff, &source), None);
    }

    #[gpui::test]
    async fn graph_detail_drag_survives_closing_and_reopening_tab(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            language_model::init(cx);
            editor::init(cx);
            crate::init(cx);
        });
        let fs = fs::FakeFs::new(cx.executor());
        let root = std::path::Path::new(util::path!("/project"));
        fs.insert_tree(root, serde_json::json!({".git": {}})).await;
        let sha = git::Oid::from_bytes(&[1; 20]).expect("SHA");
        fs.set_graph_commits(
            &root.join(".git"),
            vec![std::sync::Arc::new(
                git::repository::InitialGraphCommitData {
                    sha,
                    parents: Default::default(),
                    ref_names: Vec::new(),
                },
            )],
        );
        fs.set_commit_data(
            &root.join(".git"),
            [(
                git::repository::CommitData {
                    sha,
                    parents: Default::default(),
                    author_name: "Author".into(),
                    author_email: "author@example.com".into(),
                    commit_timestamp: 1_700_000_000,
                    subject: "Subject".into(),
                    message: "Message".into(),
                },
                false,
            )],
        );
        let project = project::Project::test(fs, [root], cx).await;
        cx.run_until_parked();
        let repository = project.read_with(cx, |project, cx| {
            project.active_repository(cx).expect("repository")
        });
        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        cx.simulate_resize(gpui::size(gpui::px(1600.), gpui::px(1000.)));
        let workspace = multi_workspace.read_with(cx, |multi, _| multi.workspace().clone());
        let open_graph = |cx: &mut gpui::VisualTestContext| {
            workspace.update_in(cx, |workspace, window, cx| {
                super::open_or_reuse_graph_next(
                    workspace,
                    repository.read(cx).id,
                    project.read(cx).git_store().clone(),
                    git::repository::LogSource::All,
                    None,
                    window,
                    cx,
                );
                workspace
                    .active_item_as::<super::GitGraphNext>(cx)
                    .expect("graph tab")
            })
        };
        let mut graph = open_graph(cx);
        for (ratio, release_outside) in [(0.6, false), (0.4, true)] {
            cx.run_until_parked();
            graph.update(cx, |graph, cx| {
                graph.select_entry(0, gpui::ScrollStrategy::Nearest, cx)
            });
            cx.run_until_parked();
            cx.refresh().expect("render graph details");
            let bounds = cx
                .debug_bounds("git-graph-detail-split")
                .expect("split bounds");
            let handle = cx
                .debug_bounds("git-graph-detail-resize-handle")
                .expect("resize handle");
            let start = handle.center();
            let target = gpui::point(start.x, bounds.top() + bounds.size.height * ratio);
            cx.simulate_mouse_down(start, gpui::MouseButton::Left, Default::default());
            cx.simulate_mouse_move(
                start + gpui::point(gpui::px(0.), gpui::px(12.)),
                gpui::MouseButton::Left,
                Default::default(),
            );
            cx.simulate_mouse_move(target, gpui::MouseButton::Left, Default::default());
            cx.refresh().expect("render resized details");
            cx.simulate_mouse_up(
                if release_outside {
                    gpui::point(gpui::px(-10.), gpui::px(-10.))
                } else {
                    target
                },
                gpui::MouseButton::Left,
                Default::default(),
            );
            let visible_ratio = graph.read_with(cx, |graph, cx| {
                graph.graph_detail_split_state.read(cx).visible_top_ratio()
            });
            assert!(
                (visible_ratio - ratio).abs() < 0.001,
                "drag should resize the graph"
            );
            let old_id = graph.entity_id();
            workspace
                .update_in(cx, |workspace, window, cx| {
                    workspace.active_pane().update(cx, |pane, cx| {
                        pane.close_item_by_id(old_id, workspace::SaveIntent::Close, window, cx)
                    })
                })
                .await
                .expect("close graph tab");
            drop(graph);
            cx.run_until_parked();
            graph = open_graph(cx);
            assert_ne!(graph.entity_id(), old_id);
            graph.read_with(cx, |graph, cx| {
                assert_eq!(
                    graph.graph_detail_split_state.read(cx).visible_top_ratio(),
                    visible_ratio
                );
            });
        }
    }

    #[gpui::test]
    fn graph_detail_ratio_is_remembered_only_for_session(cx: &mut gpui::TestAppContext) {
        let state = gpui::AppContext::new(cx, |cx| super::GraphDetailSplitState::from_session(cx));
        state.update(cx, |state, cx| {
            assert_eq!(state.visible_top_ratio(), 0.25);
            state.visible_top_ratio = 0.6;
            state.commit_ratio(cx);
        });
        drop(state);

        let reopened =
            gpui::AppContext::new(cx, |cx| super::GraphDetailSplitState::from_session(cx));
        reopened.update(cx, |state, cx| {
            assert_eq!(state.visible_top_ratio(), 0.6);
            assert_eq!(state.top_ratio, 0.6);
            state.visible_top_ratio = 0.4;
            assert_eq!(
                super::GraphDetailSplitState::from_session(cx).top_ratio,
                0.6
            );
        });

        let fresh_session = cx.new_app();
        fresh_session.update(|cx| {
            assert_eq!(
                super::GraphDetailSplitState::from_session(cx).top_ratio,
                0.25
            );
        });

        reopened.update(cx, |state, cx| state.on_double_click(cx));
        drop(reopened);
        cx.update(|cx| {
            let state = super::GraphDetailSplitState::from_session(cx);
            assert_eq!(state.visible_top_ratio(), 0.25);
            assert_eq!(state.bottom_ratio(), 0.75);
        });
    }

    #[gpui::test]
    fn split_ratios_restore_and_clamp(cx: &mut gpui::App) {
        let mut graph_detail = super::GraphDetailSplitState::new();
        assert_eq!(graph_detail.visible_top_ratio(), 0.25);
        assert_eq!(graph_detail.bottom_ratio(), 0.75);

        graph_detail.restore_ratio(0.95);
        assert_eq!(graph_detail.visible_top_ratio(), 0.8);
        graph_detail.on_double_click(cx);
        assert_eq!(graph_detail.visible_top_ratio(), 0.25);

        let mut detail_content = super::DetailContentSplitState::new();
        assert_eq!(detail_content.visible_left_ratio(), 0.2);
        assert_eq!(detail_content.right_ratio(), 0.8);

        detail_content.set_visible_ratio(0.05);
        assert_eq!(detail_content.visible_left_ratio(), 0.15);
        detail_content.on_double_click();
        assert_eq!(detail_content.visible_left_ratio(), 0.2);
    }
}
